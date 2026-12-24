//! The ways back on real GPUI windows (its test platform). The panes' products aren't served
//! by the run's one source, so no feed starts. Run with
//! `cargo test -p lines-app --features screenshot --lib workspace::undo`.

use gpui::{TestAppContext, WindowHandle};
use lines_feed::catalog;
use lines_feed::cqg::mock::MockConfig;
use lines_feed::{FeedConfig, Source};

use super::super::*;
use super::*;
use crate::layout::Preset;
use crate::wsdoc::TargetDoc;

fn env() -> PaneEnv {
    let base = FeedConfig::new(Source::CqgMock(MockConfig::default()));
    PaneEnv {
        sources: crate::sources::Sources::new(
            vec![crate::sources::SourceEntry {
                name: "mock".into(),
                availability: lines_feed::availability::availability(&base.source).unwrap(),
                fallback: Default::default(),
                base,
            }],
            false,
        ),
        theme: std::cell::Cell::new(Theme::dark(Default::default())),
        look_flags: Default::default(),
        frozen: true,
        track_visibility: false,
        dom: Default::default(),
        tape: Default::default(),
        record: Default::default(),
        fixture: Default::default(),
        default_size: None,
    }
}

fn pane(kind: PaneKind, link: LinkGroup) -> PaneDoc {
    let mut d = PaneDoc::new(
        kind,
        link,
        Some(TargetDoc {
            product: catalog::BTC_USD.0,
            symbol: None,
            contract: None,
        }),
    );
    d.source = Some("coinbase".into());
    d
}

/// Chart (62 %) | DOM over time & sales, in one window; `dir` for named workspaces.
pub(crate) fn open_app(
    dir: Option<&std::path::Path>,
    cx: &mut TestAppContext,
) -> WindowHandle<WindowView> {
    cx.update(|cx| {
        cx.set_global(crate::picker_view::AppSettings::ephemeral());
        cx.set_global(Feeds(Default::default()));
        let mut ws = Workspace::new(env());
        if let Some(d) = dir {
            ws = ws.with_files(d.to_owned(), Writer::spawn(), false);
        }
        cx.set_global(ws);
        let mut dom = pane(PaneKind::Dom, None);
        dom.trade = Some(crate::trade_bar::TradeDoc {
            hotkeys: true,
            ..Default::default()
        });
        let layout = Layout::split(
            Axis::Row,
            0.62,
            Layout::Pane(pane(PaneKind::Chart, None)),
            Layout::split(
                Axis::Column,
                0.3,
                Layout::Pane(dom),
                Layout::Pane(pane(PaneKind::Tape, None)),
            ),
        );
        open_workspace(&WorkspaceDoc::single("default", layout), cx).unwrap();
        cx.global::<Workspace>().windows[0]
    })
}

pub(crate) fn run(w: WindowHandle<WindowView>, c: Command, cx: &mut TestAppContext) {
    w.update(cx, |wv, window, cx| wv.run(c, window, cx))
        .unwrap();
    cx.run_until_parked();
}

pub(crate) fn focus(w: WindowHandle<WindowView>, i: usize, cx: &mut TestAppContext) {
    w.update(cx, |wv, window, cx| {
        let id = wv.tab().order()[i];
        wv.focus_pane(id, window, cx);
    })
    .unwrap();
}

/// Its tabs as saved, without which pane is focused.
fn tabs(w: WindowHandle<WindowView>, cx: &mut TestAppContext) -> Vec<TabDoc> {
    w.update(cx, |wv, _, cx| {
        wv.tabs
            .iter()
            .map(|t| TabDoc {
                focused: 0,
                ..t.doc(cx)
            })
            .collect()
    })
    .unwrap()
}

fn kinds(w: WindowHandle<WindowView>, cx: &mut TestAppContext) -> Vec<Vec<PaneKind>> {
    tabs(w, cx)
        .iter()
        .map(|t| t.layout.leaves().iter().map(|p| p.kind).collect())
        .collect()
}

fn footer(cx: &mut TestAppContext) -> Option<String> {
    cx.update(|cx| {
        cx.global::<Workspace>()
            .undo
            .as_ref()
            .map(|u| u.text.clone())
    })
}

use PaneKind::{Chart, Dom, Tape};

/// Every pane of the tab, by Undo and by Reopen: the exact layout again.
#[gpui::test]
fn a_closed_pane_goes_back_exactly(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    let was = tabs(w, cx);
    for i in 0..3 {
        for back in [Command::Undo, Command::ReopenTab] {
            focus(w, i, cx);
            run(w, Command::ClosePane, cx);
            assert_eq!(kinds(w, cx)[0].len(), 2);
            assert!(footer(cx).unwrap().starts_with("Closed "));
            run(w, back, cx);
            assert_eq!(tabs(w, cx), was, "pane {i}, {back:?}");
            assert_eq!(footer(cx), None, "no longer offered");
            // Nothing left to bring back a second time.
            run(w, Command::ReopenTab, cx);
            assert_eq!(tabs(w, cx), was);
        }
    }
}

/// Close two panes, then the tab: Reopen brings each back, newest first, to its place.
#[gpui::test]
fn reopen_goes_back_step_by_step(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    let was = tabs(w, cx);
    focus(w, 1, cx);
    run(w, Command::ClosePane, cx);
    focus(w, 0, cx);
    run(w, Command::ClosePane, cx);
    // The last pane closes its tab (a fresh one takes its place in the last window).
    run(w, Command::ClosePane, cx);
    let fresh = kinds(w, cx);
    run(w, Command::ReopenTab, cx);
    assert_eq!(kinds(w, cx), vec![vec![Tape], fresh[0].clone()]);
    run(w, Command::ReopenTab, cx);
    run(w, Command::ReopenTab, cx);
    assert_eq!(tabs(w, cx)[0], was[0]);
}

/// Its neighbors and tab are gone: a tab of its own, never lost.
#[gpui::test]
fn a_pane_whose_tab_is_gone_opens_in_its_own(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    focus(w, 1, cx);
    run(w, Command::ClosePane, cx);
    run(w, Command::Preset(Preset::Chart), cx);
    cx.update(|cx| {
        // As if the preset's own entry had been dropped.
        cx.global_mut::<Workspace>().closed.take(None);
    });
    run(w, Command::ReopenTab, cx);
    assert_eq!(kinds(w, cx), vec![vec![Chart], vec![Dom]]);
}

/// Undo swaps the tab back; Reopen, later, brings the old layout back beside the preset's.
#[gpui::test]
fn a_preset_can_be_taken_back(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    let was = tabs(w, cx);
    let two = Command::Preset(Preset::OneByTwo);
    run(w, two, cx);
    assert_eq!(footer(cx).unwrap(), "Layout changed to 1×2 charts");
    // The panes keep the source and symbol of the one that was focused.
    for p in tabs(w, cx)[0].layout.leaves() {
        assert_eq!(p.source.as_deref(), Some("coinbase"));
        assert_eq!(p.target, was[0].layout.leaves()[0].target);
    }
    run(w, Command::Undo, cx);
    assert_eq!(tabs(w, cx), was);
    run(w, two, cx);
    run(w, Command::ReopenTab, cx);
    assert_eq!(
        kinds(w, cx),
        vec![vec![Chart, Chart], vec![Chart, Dom, Tape]]
    );
    assert_eq!(tabs(w, cx)[1], was[0]);
}

/// A pane added to the preset's since: Undo leaves it alone and opens the old layout beside.
#[gpui::test]
fn undo_never_throws_away_a_later_pane(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    run(w, Command::Preset(Preset::OneByTwo), cx);
    run(w, Command::Split(Axis::Row), cx);
    run(w, Command::Undo, cx);
    assert_eq!(
        kinds(w, cx),
        vec![vec![Chart, Chart, Chart], vec![Chart, Dom, Tape]]
    );
}

#[gpui::test]
fn show_as_can_be_taken_back(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    let was = tabs(w, cx);
    focus(w, 1, cx);
    run(w, Command::SetKind(Chart), cx);
    assert!(footer(cx).unwrap().ends_with("DOM now shows a chart"));
    run(w, Command::Undo, cx);
    assert_eq!(tabs(w, cx), was);
    focus(w, 1, cx);
    run(w, Command::SetKind(Chart), cx);
    run(w, Command::ReopenTab, cx);
    assert_eq!(kinds(w, cx), vec![vec![Chart, Chart, Dom, Tape]]);
}

/// A DOM comes back with its trading choices as they were saved, as a reopened tab's always
/// has (order keys here; `trade_bar` tests the switch, which needs its account to exist).
#[gpui::test]
fn a_dom_comes_back_as_it_was_saved(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    let was = tabs(w, cx);
    let trade = was[0].layout.leaves()[1].trade.clone();
    assert!(trade.is_some_and(|t| t.hotkeys), "saved with them on");
    focus(w, 1, cx);
    run(w, Command::ClosePane, cx);
    run(w, Command::Undo, cx);
    assert_eq!(tabs(w, cx), was);
}

fn typed(w: WindowHandle<WindowView>, name: &str, cx: &mut TestAppContext) {
    w.update(cx, |wv, _, _| {
        let Some(Prompt::SaveAs { text, replaces, .. }) = wv.prompt.as_mut() else {
            panic!("Save as is open")
        };
        *text = TextEdit::new(name.to_owned());
        *replaces = None;
    })
    .unwrap();
}

/// Enter in the open prompt: its error, if it stays open.
fn enter(w: WindowHandle<WindowView>, cx: &mut TestAppContext) -> Option<String> {
    w.update(cx, |wv, window, cx| wv.prompt_enter(window, cx))
        .unwrap();
    cx.run_until_parked();
    w.update(cx, |wv, _, _| match &wv.prompt {
        Some(Prompt::SaveAs { error, .. } | Prompt::Open { error, .. }) => error.clone(),
        _ => None,
    })
    .unwrap()
}

fn file(dir: &std::path::Path, name: &str, cx: &mut TestAppContext) -> Option<WorkspaceDoc> {
    cx.update(|cx| {
        let w = cx.global::<Workspace>().writer.clone().unwrap();
        w.flush(Duration::from_secs(10));
    });
    versioned::load::<WorkspaceDoc>(&wsdoc::FORMAT, &persist::named_path(dir, name)).value
}

/// Open workspace's rows, by name; `*` for one left without saving.
fn rows(w: WindowHandle<WindowView>, cx: &mut TestAppContext) -> Vec<String> {
    run(w, Command::Open, cx);
    w.update(cx, |wv, _, _| match &wv.prompt {
        Some(Prompt::Open { items, .. }) => items
            .iter()
            .filter_map(|r| match r {
                OpenRow::Left(l) => Some(format!("*{}", l.doc.name)),
                OpenRow::Named(n) if wsdoc::is_builtin(n) => None,
                OpenRow::Named(n) => Some(n.clone()),
            })
            .collect(),
        _ => panic!("Open workspace is open"),
    })
    .unwrap()
}

fn pick(w: WindowHandle<WindowView>, i: usize, cx: &mut TestAppContext) {
    w.update(cx, |wv, window, cx| wv.prompt_pick(i, window, cx))
        .unwrap();
    cx.run_until_parked();
}

/// The window it was saved from is in the file (it was left out, and the file had none).
#[gpui::test]
fn save_as_writes_the_window_it_runs_in(cx: &mut TestAppContext) {
    let dir = lines_core::scratch::Scratch::new("undo");
    let w = open_app(Some(&dir), cx);
    let was = tabs(w, cx);
    // Never saved: Save asks for a name.
    run(w, Command::Save, cx);
    typed(w, "morning", cx);
    assert_eq!(enter(w, cx), None);
    let saved = file(&dir, "morning", cx).expect("saved");
    // Why it is saved after the window's update: during it, the window isn't there to read.
    w.update(cx, |_, _, cx| assert!(snapshot(cx).windows.is_empty()))
        .unwrap();
    assert_eq!(saved.windows.len(), 1);
    assert_eq!(saved.windows[0].tabs[0].layout, was[0].layout);
    // Then Save writes it, without asking.
    focus(w, 1, cx);
    run(w, Command::ClosePane, cx);
    run(w, Command::Save, cx);
    w.update(cx, |wv, _, _| assert!(wv.prompt.is_none()))
        .unwrap();
    let saved = file(&dir, "morning", cx).unwrap();
    assert_eq!(saved.windows[0].tabs[0].layout.leaf_count(), 2);
}

/// Another workspace's name: the first Enter says so, the second replaces it; a changed name
/// starts over. The open workspace's own name saves at once.
#[gpui::test]
fn save_as_says_what_it_replaces(cx: &mut TestAppContext) {
    let dir = lines_core::scratch::Scratch::new("undo");
    let w = open_app(Some(&dir), cx);
    for name in ["swing", "morning"] {
        run(w, Command::SaveAs, cx);
        typed(w, name, cx);
        assert_eq!(enter(w, cx), None);
    }
    file(&dir, "morning", cx);
    focus(w, 1, cx);
    run(w, Command::ClosePane, cx);
    run(w, Command::SaveAs, cx);
    typed(w, "swing", cx);
    let warned = "swing exists: Enter again replaces it";
    assert_eq!(enter(w, cx).as_deref(), Some(warned));
    typed(w, "swing", cx);
    assert_eq!(enter(w, cx).as_deref(), Some(warned), "typed again");
    let panes = |d: Option<WorkspaceDoc>| d.unwrap().windows[0].tabs[0].layout.leaf_count();
    assert_eq!(panes(file(&dir, "swing", cx)), 3, "untouched so far");
    assert_eq!(enter(w, cx), None);
    assert_eq!(panes(file(&dir, "swing", cx)), 2);
    run(w, Command::SaveAs, cx);
    typed(w, "swing", cx);
    assert_eq!(enter(w, cx), None, "its own name");
}

/// Another workspace opened over unsaved changes: Undo, or its row under Open workspace, has
/// them back. One without changes adds no row.
#[gpui::test]
fn an_unsaved_layout_is_never_lost(cx: &mut TestAppContext) {
    let dir = lines_core::scratch::Scratch::new("undo");
    let w = open_app(Some(&dir), cx);
    for name in ["swing", "morning"] {
        run(w, Command::SaveAs, cx);
        typed(w, name, cx);
        enter(w, cx);
    }
    file(&dir, "morning", cx);
    assert_eq!(rows(w, cx), ["morning", "swing"]);
    pick(w, 1, cx);
    assert_eq!(footer(cx).unwrap(), "Opened swing");
    assert_eq!(rows(w, cx), ["morning", "swing"], "morning had no changes");
    pick(w, 0, cx);

    focus(w, 1, cx);
    run(w, Command::ClosePane, cx);
    let changed = tabs(w, cx);
    rows(w, cx);
    pick(w, 1, cx);
    assert_eq!(kinds(w, cx), vec![vec![Chart, Dom, Tape]]);
    run(w, Command::Undo, cx);
    assert_eq!(tabs(w, cx), changed);
    let name = |cx: &mut TestAppContext| cx.update(|cx| cx.global::<Workspace>().name.clone());
    assert_eq!(name(cx), "morning");
    assert_eq!(rows(w, cx), ["morning", "swing"], "on screen again");

    pick(w, 1, cx);
    assert_eq!(rows(w, cx), ["*morning", "morning", "swing"]);
    pick(w, 0, cx);
    assert_eq!((tabs(w, cx), name(cx)), (changed, "morning".to_owned()));
}

/// Going back and forth lists a layout only when it has changes, and once.
#[gpui::test]
fn only_changed_layouts_are_listed(cx: &mut TestAppContext) {
    let dir = lines_core::scratch::Scratch::new("undo");
    let w = open_app(Some(&dir), cx);
    run(w, Command::SaveAs, cx);
    typed(w, "swing", cx);
    enter(w, cx);
    file(&dir, "swing", cx);
    let builtin = |w, name: &str, cx: &mut TestAppContext| {
        cx.update(|cx| open(wsdoc::builtin(name).unwrap(), false, w, cx));
        cx.run_until_parked();
    };
    // A built-in looked at, another opened, taken back, and left again: nothing changed.
    builtin(w.into(), "trading", cx);
    builtin(w.into(), "chart", cx);
    run(w, Command::Undo, cx);
    builtin(w.into(), "chart", cx);
    assert_eq!(rows(w, cx), ["swing"]);
    // After a restart the file alone says what was saved, a source it left out aside.
    pick(w, 0, cx);
    cx.update(|cx| {
        let ws = cx.global_mut::<Workspace>();
        let mut old = ws.saved.take().unwrap();
        let t = &mut old.windows[0].tabs[0];
        t.layout = t.layout.map(&mut |p| PaneDoc {
            source: None,
            ..p.clone()
        });
        let bytes = versioned::encode(&wsdoc::FORMAT, &old).unwrap();
        std::fs::write(persist::named_path(&dir, "swing"), bytes).unwrap();
    });
    builtin(w.into(), "chart", cx);
    assert_eq!(rows(w, cx), ["swing"]);
    // The same change left twice is one row.
    for _ in 0..2 {
        rows(w, cx);
        let last = w
            .update(cx, |wv, _, _| match &wv.prompt {
                Some(Prompt::Open { items, .. }) => items
                    .iter()
                    .position(|r| matches!(r, OpenRow::Named(n) if n == "swing"))
                    .unwrap(),
                _ => panic!("open"),
            })
            .unwrap();
        pick(w, last, cx);
        focus(w, 1, cx);
        run(w, Command::ClosePane, cx);
        builtin(w.into(), "chart", cx);
    }
    assert_eq!(rows(w, cx), ["*swing", "swing"]);
}

/// The built-in pair never passes for a saved workspace: Save asks for a name.
#[gpui::test]
fn save_never_writes_a_built_in_over_a_saved_one(cx: &mut TestAppContext) {
    let dir = lines_core::scratch::Scratch::new("undo");
    let w = open_app(Some(&dir), cx);
    run(w, Command::SaveAs, cx);
    typed(w, "default", cx);
    enter(w, cx);
    let was = file(&dir, "default", cx);
    cx.update(|cx| open(wsdoc::builtin("pair").unwrap(), false, w.into(), cx));
    cx.run_until_parked();
    run(w, Command::Save, cx);
    typed(w, "default", cx);
    assert!(enter(w, cx).unwrap().contains("exists"));
    assert_eq!(file(&dir, "default", cx), was);
}

/// A file with no windows in it (as Save as once wrote): it says so, and nothing changes.
#[gpui::test]
fn an_empty_workspace_says_so(cx: &mut TestAppContext) {
    let w = open_app(None, cx);
    let was = tabs(w, cx);
    cx.update(|cx| {
        let doc = WorkspaceDoc {
            windows: Vec::new(),
            ..WorkspaceDoc::pair()
        };
        open(doc, false, w.into(), cx);
        assert!(cx.global::<Workspace>().undo.is_none());
        assert!(cx.global::<Workspace>().left.is_empty());
    });
    assert_eq!(tabs(w, cx), was);
}
