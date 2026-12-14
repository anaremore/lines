//! The cover rule on a real GPUI window (owner, 2026-11-10): an open list covers what is under
//! it, Flatten and Cancel all included, and with a popover open anywhere the first press on
//! either only closes it. GPUI's test platform (`screenshot` builds it): run with
//! `cargo test -p lines-app --features screenshot --lib popover::cover_tests`.
//!
//! The panel here is the trading panel's shape: a field whose list (`dropdown::dropdown`, with
//! its backdrop) opens under it over Flatten and Cancel all, which guard their press as the real
//! ones do (`popover::press_closes_popover`, then act).

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AppContext, Context, InteractiveElement, IntoElement, Modifiers, MouseButton, ParentElement,
    Render, Styled, TestAppContext, VisualContext, Window, div, point, px,
};

#[derive(Clone, Default)]
struct Hits {
    flatten: Rc<Cell<u32>>,
    cancel_all: Rc<Cell<u32>>,
    row: Rc<Cell<u32>>,
    dismissed: Rc<Cell<u32>>,
}

struct Panel {
    hits: Hits,
    list_open: bool,
}

impl Panel {
    fn close_list(&mut self, cx: &mut Context<Self>) {
        self.list_open = false;
        cx.notify();
    }
}

/// An order control at (x, y), 200 × 24, guarded as the real ones are.
fn order_button(
    id: &'static str,
    (x, y): (f32, f32),
    hit: Rc<Cell<u32>>,
    cx: &mut Context<Panel>,
) -> impl IntoElement {
    div()
        .id(id)
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(200.0))
        .h(px(24.0))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                if crate::popover::press_closes_popover(cx) {
                    return;
                }
                hit.set(hit.get() + 1);
            }),
        )
}

impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let row = self.hits.row.clone();
        // The list: 100 wide (the field's width), 100 tall, under the field at y 32.
        let list = self.list_open.then(|| {
            div()
                .w(px(100.0))
                .child(div().id("list-row").w_full().h(px(100.0)).on_mouse_down(
                    MouseButton::Left,
                    move |_, _, cx| {
                        cx.stop_propagation();
                        row.set(row.get() + 1);
                    },
                ))
                .into_any_element()
        });
        let dismissed = self.hits.dismissed.clone();
        let me = cx.weak_entity();
        let field = crate::dropdown::dropdown(div().w(px(100.0)).h(px(20.0)), list).on_dismiss(
            Box::new(move |_, _, cx| {
                dismissed.set(dismissed.get() + 1);
                let _ = me.update(cx, Panel::close_list);
            }),
        );
        div()
            .size_full()
            .relative()
            // As every window's root: where input lands, before anything under it sees it.
            .capture_any_mouse_down(|_, window, _| {
                crate::popover::note_input_window(window.window_handle().window_id())
            })
            .child(order_button(
                "flatten",
                (10.0, 40.0),
                self.hits.flatten.clone(),
                cx,
            ))
            .child(order_button(
                "cancel-all",
                (10.0, 80.0),
                self.hits.cancel_all.clone(),
                cx,
            ))
            .child(div().absolute().left(px(10.0)).top(px(10.0)).child(field))
    }
}

fn press(cx: &mut gpui::VisualTestContext, x: f32, y: f32) {
    cx.simulate_click(point(px(x), px(y)), Modifiers::none());
    cx.run_until_parked();
}

/// The owner's case: the panel's list open over Flatten and Cancel all. A press where the list
/// covers them hits the list; a press on their visible part beside it hits the backdrop, which
/// only closes the list. Neither acts until the list is closed; then one press acts.
#[gpui::test]
fn an_open_list_covers_flatten_and_cancel_all(cx: &mut TestAppContext) {
    let hits = Hits::default();
    let h = hits.clone();
    let (_view, cx) = cx.add_window_view(move |_, _| Panel {
        hits: h,
        list_open: true,
    });
    cx.run_until_parked();
    // Over the list, on Flatten's and Cancel all's rows: the list's row takes each press.
    press(cx, 50.0, 50.0);
    press(cx, 50.0, 90.0);
    assert_eq!(hits.row.get(), 2, "the list took both presses");
    assert_eq!((hits.flatten.get(), hits.cancel_all.get()), (0, 0));
    // Flatten's visible part beside the list: the backdrop takes it and the list closes.
    press(cx, 160.0, 50.0);
    assert_eq!(hits.dismissed.get(), 1);
    assert_eq!(
        hits.flatten.get(),
        0,
        "the press that closed the list did nothing else"
    );
    // Closed: Flatten is one press again.
    press(cx, 160.0, 50.0);
    assert_eq!(hits.flatten.get(), 1);
    // Cancel all likewise: reopened, its visible part only closes the list.
    _view.update(cx, |v, cx| {
        v.list_open = true;
        cx.notify();
    });
    cx.run_until_parked();
    press(cx, 160.0, 90.0);
    assert_eq!((hits.dismissed.get(), hits.cancel_all.get()), (2, 0));
    press(cx, 160.0, 90.0);
    assert_eq!(hits.cancel_all.get(), 1);
}

/// Another view's popover (a studies menu in another window), so no backdrop covers the
/// buttons here.
struct Elsewhere {
    open: bool,
    closed: Rc<Cell<u32>>,
}

impl Elsewhere {
    fn close(&mut self, _: &mut Context<Self>) {
        if std::mem::take(&mut self.open) {
            self.closed.set(self.closed.get() + 1);
        }
    }
}

impl Render for Elsewhere {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full()
    }
}

/// A popover open in another view of this window (no backdrop here): a press on Flatten or
/// Cancel all only closes it; the next press acts. One that view shut without saying so (a
/// stale entry) doesn't take the press.
#[gpui::test]
fn a_press_with_a_popover_open_elsewhere_only_closes_it(cx: &mut TestAppContext) {
    let hits = Hits::default();
    let h = hits.clone();
    let (_view, cx) = cx.add_window_view(move |_, _| Panel {
        hits: h,
        list_open: false,
    });
    cx.run_until_parked();
    // The popover opens from input in this window.
    let here = cx.window_handle().window_id();
    crate::popover::note_input_window(here);
    let closed = Rc::new(Cell::new(0));
    let c = closed.clone();
    let menu = cx.new(move |_| Elsewhere {
        open: false,
        closed: c,
    });
    let open_menu = |cx: &mut gpui::VisualTestContext| {
        menu.update(cx, |m, cx| {
            m.open = true;
            crate::popover::opened(
                cx,
                crate::popover::Kind::Studies,
                Elsewhere::close,
                |m: &Elsewhere| m.open,
            );
        });
    };
    for (y, hit) in [(50.0, &hits.flatten), (90.0, &hits.cancel_all)] {
        open_menu(cx);
        let before = closed.get();
        press(cx, 160.0, y);
        assert_eq!(closed.get(), before + 1, "the menu closed");
        assert_eq!(hit.get(), 0, "and nothing else happened");
        press(cx, 160.0, y);
        assert_eq!(hit.get(), 1, "the next press acts");
    }
    // Shut by a path that never told the registry (Esc, an item run): nothing is open, so
    // Flatten is one press.
    open_menu(cx);
    menu.update(cx, |m, _| m.open = false);
    press(cx, 160.0, 50.0);
    assert_eq!(hits.flatten.get(), 2, "a stale entry never eats an exit");
}

/// A popover open in another OS window covers nothing here: a press on Flatten or Cancel all
/// closes it and acts on that same press, with nothing remembered against it. One that opened from input in this window still only closes.
#[gpui::test]
fn a_popover_in_another_window_never_eats_an_exit(cx: &mut TestAppContext) {
    let hits = Hits::default();
    let h = hits.clone();
    let (_view, cx) = cx.add_window_view(move |_, _| Panel {
        hits: h,
        list_open: false,
    });
    cx.run_until_parked();
    let closed = Rc::new(Cell::new(0));
    let c = closed.clone();
    let menu = cx.new(move |_| Elsewhere {
        open: false,
        closed: c,
    });
    let open_menu = |cx: &mut gpui::VisualTestContext, from: gpui::WindowId| {
        // The input that opens it lands in window `from`.
        crate::popover::note_input_window(from);
        menu.update(cx, |m, cx| {
            m.open = true;
            crate::popover::opened(
                cx,
                crate::popover::Kind::Studies,
                Elsewhere::close,
                |m: &Elsewhere| m.open,
            );
        });
    };
    let other = gpui::WindowId::from(u64::MAX >> 1);
    for (y, hit) in [(50.0, &hits.flatten), (90.0, &hits.cancel_all)] {
        open_menu(cx, other);
        let before = closed.get();
        press(cx, 160.0, y);
        assert_eq!(closed.get(), before + 1, "the other window's menu closed");
        assert_eq!(hit.get(), 1, "and the exit acted on the same press");
        hit.set(0);
    }
    // Opened from this window: the first press only closes it, as before.
    let here = cx.window_handle().window_id();
    open_menu(cx, here);
    press(cx, 160.0, 50.0);
    assert_eq!(hits.flatten.get(), 0, "same window: covered");
    press(cx, 160.0, 50.0);
    assert_eq!(hits.flatten.get(), 1);
}

/// A window that deactivates closes the popover it opened; another window's stays.
#[gpui::test]
fn a_deactivated_window_closes_its_popover(cx: &mut TestAppContext) {
    let closed = Rc::new(Cell::new(0));
    let c = closed.clone();
    let (menu, cx) = cx.add_window_view(move |_, _| Elsewhere {
        open: false,
        closed: c,
    });
    let here = cx.window_handle().window_id();
    let other = gpui::WindowId::from(u64::MAX >> 1);
    crate::popover::note_input_window(here);
    menu.update(cx, |m, cx| {
        m.open = true;
        crate::popover::opened(
            cx,
            crate::popover::Kind::Studies,
            Elsewhere::close,
            |m: &Elsewhere| m.open,
        );
    });
    cx.update(|_, cx| crate::popover::window_deactivated(other, cx));
    cx.run_until_parked();
    assert_eq!(
        closed.get(),
        0,
        "another window's deactivation leaves it open"
    );
    cx.update(|_, cx| crate::popover::window_deactivated(here, cx));
    cx.run_until_parked();
    assert_eq!(closed.get(), 1, "its own window's closes it");
}

/// A popover whose view is gone (a closed pane's symbol picker, whose own flag said open) is
/// never open: the next press on an order control acts.
#[gpui::test]
fn a_dropped_views_popover_never_eats_a_press(cx: &mut TestAppContext) {
    let (panel, cx) = cx.add_window_view(|_, _| Panel {
        hits: Hits::default(),
        list_open: false,
    });
    crate::popover::note_input_window(cx.window_handle().window_id());
    let gone = cx.update(|_, cx| {
        cx.new(|cx| {
            crate::popover::opened_with(cx, crate::popover::Kind::Menu, Elsewhere::close, |_| true);
            Elsewhere {
                open: true,
                closed: Default::default(),
            }
        })
    });
    drop(gone);
    cx.run_until_parked();
    let eaten = panel.update(cx, |_, cx| crate::popover::press_closes_popover(cx));
    assert!(!eaten, "a dropped view's popover lets the press act");
}
