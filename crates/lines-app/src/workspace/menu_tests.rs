//! Menus and header lists on real GPUI windows (its test platform). Run with
//! `cargo test -p lines-app --features screenshot --lib menu_tests`.

use gpui::{Modifiers, TestAppContext, VisualTestContext, WindowHandle};

use super::undo::tests::{focus, open_app, run};
use super::*;

/// Within a chart header's row (one tab: no tab strip above it).
const HEADER_Y: f32 = 16.0;

fn press(w: WindowHandle<WindowView>, keys: &[&'static str], cx: &mut TestAppContext) {
    for k in keys {
        let k = gpui::Keystroke::parse(k).unwrap();
        w.update(cx, |wv, window, cx| {
            let ev = KeyDownEvent {
                keystroke: k,
                is_held: false,
                prefer_character_input: false,
            };
            wv.menu_key(&ev, window, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
}

/// The open menu's highlighted row, with its check.
fn at(w: WindowHandle<WindowView>, cx: &mut TestAppContext) -> Option<(String, bool)> {
    w.update(cx, |wv, _, _| {
        let m = wv.menu.as_ref()?;
        let i = if m.in_sub {
            m.sub_items().get(m.sub_selected)
        } else {
            m.items.get(m.selected)
        }?;
        Some((i.label.clone(), i.checked))
    })
    .unwrap()
}

fn go_to(w: WindowHandle<WindowView>, label: &str, cx: &mut TestAppContext) {
    for _ in 0..40 {
        if at(w, cx).is_some_and(|(l, _)| l == label) {
            return;
        }
        press(w, &["down"], cx);
    }
    panic!("no row {label}");
}

/// A switch flips in place, again and again, with the highlight on it; an action closes.
#[gpui::test]
fn switches_keep_the_menu_open(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    for (pane, sub, row) in [
        (1, "Show", "Price trail"),
        (1, "Columns", "Volume"),
        (2, "Columns", "Time"),
        (0, "Drawings", "Drawing toolbar"),
    ] {
        focus(w, pane, cx);
        run(w, Command::Menu, cx);
        go_to(w, sub, cx);
        press(w, &["right"], cx);
        go_to(w, row, cx);
        let was = at(w, cx).unwrap();
        press(w, &["enter"], cx);
        assert_eq!(at(w, cx), Some((row.to_owned(), !was.1)), "{sub} › {row}");
        press(w, &["space"], cx);
        assert_eq!(at(w, cx), Some(was));
        press(w, &["escape", "escape"], cx);
        assert_eq!(at(w, cx), None);
    }
    // One that hides a pane, which closes every other popover.
    for pane in 0..3 {
        focus(w, pane, cx);
        run(w, Command::SetLink(Some(0)), cx);
    }
    focus(w, 0, cx);
    run(w, Command::Menu, cx);
    go_to(w, "Pane", cx);
    press(w, &["right"], cx);
    go_to(w, "Chart only", cx);
    press(w, &["enter"], cx);
    assert_eq!(at(w, cx), Some(("Chart only".to_owned(), true)));
    press(w, &["enter", "escape", "escape"], cx);
    // An action closes it.
    focus(w, 1, cx);
    run(w, Command::Menu, cx);
    go_to(w, "Symbol…", cx);
    press(w, &["enter"], cx);
    assert_eq!(at(w, cx), None);
}

/// The Enter that opened a submenu, held, runs nothing in it.
#[gpui::test]
fn a_held_enter_runs_no_row(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    run(w, Command::Menu, cx);
    go_to(w, "Pane", cx);
    press(w, &["enter"], cx);
    let was = at(w, cx);
    w.update(cx, |wv, window, cx| {
        let ev = KeyDownEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
            is_held: true,
            prefer_character_input: false,
        };
        wv.menu_key(&ev, window, cx);
        assert_eq!(wv.tabs.len(), 1);
    })
    .unwrap();
    assert!(was.is_some() && at(w, cx) == was);
}

/// A replay's keys are an open list's while one is open.
#[gpui::test]
fn an_open_list_keeps_the_replays_keys(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    focus(w, 0, cx);
    let list_open = |w: WindowHandle<WindowView>, cx: &mut TestAppContext| {
        w.update(cx, |wv, _, cx| {
            wv.tab().focused_handle().unwrap().list_open(cx)
        })
        .unwrap()
    };
    assert!(!list_open(w, cx));
    run(w, Command::TimeframeMenu, cx);
    assert!(list_open(w, cx));
    use crate::commands::ReplayCmd;
    use crate::replay_bar::key_goes_to_pane;
    assert!(key_goes_to_pane(ReplayCmd::StepBack, true, true, false));
}

/// Change symbol opens the picker of whichever market pane has the keys.
#[gpui::test]
fn change_symbol_opens_the_focused_panes_picker(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    for pane in 0..3 {
        focus(w, pane, cx);
        run(w, Command::ChangeSymbol, cx);
        let open = w
            .update(cx, |wv, _, cx| {
                wv.tab().focused_handle().unwrap().picker_open(cx)
            })
            .unwrap();
        assert!(open, "pane {pane}");
    }
}

/// The header's symbol chip opens the picker, and its press never starts dragging the pane.
#[gpui::test]
fn the_symbol_chip_is_not_a_drag_handle(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    w.update(cx, |wv, _, cx| {
        let id = wv.tab().order()[0];
        let Some(PaneHandle::Chart(c)) = wv.tab().handle(id) else {
            panic!("a chart");
        };
        c.update(cx, |c, cx| {
            c.pretend_available();
            cx.notify();
        });
    })
    .unwrap();
    let cx = &mut VisualTestContext::from_window(w.into(), cx);
    cx.simulate_resize(size(px(1400.0), px(900.0)));
    cx.run_until_parked();
    let (none, left) = (Modifiers::default(), MouseButton::Left);
    let mut opened = false;
    let mut dragged = false;
    // The header's row, left to right: its first presses are on the header itself, then the chip.
    for x in (2..140).step_by(4) {
        let p = point(px(x as f32), px(HEADER_Y));
        cx.simulate_mouse_down(p, left, none);
        cx.simulate_mouse_move(point(p.x + px(60.0), p.y + px(200.0)), left, none);
        cx.run_until_parked();
        let (open, drag) = w
            .update(cx, |wv, _, cx| {
                let h = wv.tab().focused_handle().unwrap();
                let drag = wv.pane_drag.as_ref().is_some_and(|d| d.active);
                (h.picker_open(cx), drag)
            })
            .unwrap();
        // Back where it began, so its release drops nothing.
        cx.simulate_mouse_move(p, left, none);
        cx.simulate_mouse_up(p, left, none);
        cx.run_until_parked();
        assert!(!(open && drag), "a press at {x} did both");
        dragged |= drag;
        if open {
            opened = true;
            break;
        }
    }
    assert!(dragged, "the header still drags beside the chip");
    assert!(opened, "no press on the header opened the picker");
}
