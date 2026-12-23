//! Ways back from a layout change: the footer's Undo (`offer`, for `notice::NOTICE_TTL`),
//! Reopen closed tab or pane (`reopen`, in memory until Lines closes), and the layouts left
//! without saving that Open workspace lists.
//!
//! Undo puts a thing back in its place while that place is as the change left it; otherwise,
//! and always from Reopen, it comes back beside what is there now, so neither ever throws
//! away something newer. What comes back is as it was saved, the trading switch included, as
//! a closed tab always has.

use std::time::Instant;

use gpui::{App, Context, WeakEntity, Window, WindowId};
use lines_core::UtcMillis;

use super::{
    PaneHandle, PaneId, PaneSlot, PaneState, WindowView, Workspace, make_pane, notice,
    notify_windows, prune_pane_windows, snapshot, switch_workspace, window_with,
};
use crate::chart_view::ChartView;
use crate::layout::{Axis, Layout, PaneKind, Place};
use crate::tabstate::ClosedTabs;
use crate::versioned;
use crate::wsdoc::{self, PaneDoc, TabDoc, WorkspaceDoc};

/// Closed tabs, panes and replaced layouts kept for "Reopen closed tab or pane".
const CLOSED: usize = 30;
/// Layouts left without saving that Open workspace lists.
const LEFT: usize = 10;

/// Something a layout change took off the screen.
pub(super) enum Gone {
    /// A closed tab: its document and the ids its panes had.
    Tab(TabDoc, Vec<PaneId>),
    /// A tab a Layout preset replaced; `now` are the preset's panes.
    Preset {
        tab: TabDoc,
        ids: Vec<PaneId>,
        now: Vec<PaneId>,
    },
    /// A closed pane and its place among its tab's other panes.
    Pane {
        doc: Box<PaneDoc>,
        id: PaneId,
        place: Place<PaneId>,
    },
    /// The pane "Show as" replaced; its leaf now holds a `now`.
    Kind {
        doc: Box<PaneDoc>,
        id: PaneId,
        now: PaneKind,
    },
}

/// What Reopen brings back, each with its tab's index and a number for the footer's Undo.
pub(super) struct Closed {
    stack: ClosedTabs<(u64, Gone)>,
    next: u64,
}

impl Default for Closed {
    fn default() -> Closed {
        Closed {
            stack: ClosedTabs::new(CLOSED),
            next: 0,
        }
    }
}

impl Closed {
    pub(super) fn push(&mut self, g: Gone, tab: usize) -> u64 {
        self.next += 1;
        self.stack.push((self.next, g), tab);
        self.next
    }

    pub(super) fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    /// The newest, or number `n`; with its tab's index.
    fn take(&mut self, n: Option<u64>) -> Option<(u64, Gone, usize)> {
        let ((n, g), tab) = self.stack.take(|(k, _)| n.is_none_or(|n| n == *k))?;
        Some((n, g, tab))
    }
}

/// A layout replaced by Open workspace while it had changes its file doesn't.
#[derive(Clone, PartialEq)]
pub(super) struct Left {
    pub doc: WorkspaceDoc,
    pub at: UtcMillis,
}

/// The change the footer's Undo takes back.
pub(crate) enum What {
    /// A study removed, or a template applied to a chart (`crate::legend::Undo`).
    Study(crate::legend::Undo, WeakEntity<ChartView>),
    /// A study template deleted or saved over.
    Template(crate::study_menu::TemplateUndo),
    /// A closed or replaced tab or pane, by its number in [`Closed`].
    Gone(u64),
    /// The workspace another one replaced, and that one as last saved ([`Workspace::saved`]).
    Workspace(Box<WorkspaceDoc>, Option<Box<WorkspaceDoc>>),
}

pub(crate) struct FooterUndo {
    pub text: String,
    until: Instant,
    what: What,
}

impl FooterUndo {
    pub(crate) fn live(&self, now: Instant) -> bool {
        now < self.until
    }
}

/// Offer Undo in every window's footer for `notice::NOTICE_TTL` (a newer change replaces it).
/// One timer, nothing ticking in between.
pub(crate) fn offer(text: String, what: What, cx: &mut App) {
    if !cx.has_global::<Workspace>() {
        return;
    }
    tracing::info!("{text}");
    let ws = cx.global_mut::<Workspace>();
    // A screenshot can take longer than the offer lasts.
    let ttl = if ws.env.frozen {
        std::time::Duration::from_secs(600)
    } else {
        crate::notice::NOTICE_TTL
    };
    ws.undo = Some(FooterUndo {
        text,
        until: Instant::now() + ttl,
        what,
    });
    notify_windows(cx);
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(ttl + std::time::Duration::from_millis(20))
            .await;
        cx.update(|cx| {
            let ws = cx.global_mut::<Workspace>();
            if ws.undo.as_ref().is_some_and(|u| !u.live(Instant::now())) {
                ws.undo = None;
                notify_windows(cx);
            }
        });
    })
    .detach();
}

/// The footer's Undo, pressed in window `from`. After the window's own update: it may put back
/// that window's panes.
pub(crate) fn undo(from: WindowId, cx: &mut App) {
    if !cx.has_global::<Workspace>() {
        return;
    }
    let Some(u) = cx.global_mut::<Workspace>().undo.take() else {
        return;
    };
    cx.defer(move |cx| {
        let refused = match u.what {
            What::Study(u, chart) => super::undo_study(u, chart, cx),
            What::Template(t) => {
                let mut back = false;
                crate::picker_view::update_settings(cx, |s| {
                    back = t.restore(&mut s.study_templates)
                });
                // Charts with the Studies menu open list the templates.
                cx.refresh_windows();
                (!back).then_some("that template was changed again")
            }
            What::Gone(n) => {
                if let Some((_, g, tab)) = cx.global_mut::<Workspace>().closed.take(Some(n)) {
                    bring_back(g, tab, true, from, cx);
                }
                None
            }
            What::Workspace(doc, saved) => {
                if let Some(keep) = main_window(from, cx) {
                    replace(*doc, keep.into(), Baseline::Was(saved.map(|s| *s)), cx);
                }
                None
            }
        };
        if let Some(why) = refused {
            notice(format!("Not undone: {why}"), cx);
        }
        notify_windows(cx);
    });
}

/// Reopen closed tab or pane: the newest one, from window `from`.
pub(super) fn reopen(from: WindowId, cx: &mut App) {
    let ws = cx.global_mut::<Workspace>();
    let Some((n, gone, tab)) = ws.closed.take(None) else {
        notice("no closed tab or pane to reopen".to_owned(), cx);
        return;
    };
    // The footer no longer offers what is back.
    if ws
        .undo
        .as_ref()
        .is_some_and(|u| matches!(u.what, What::Gone(k) if k == n))
    {
        ws.undo = None;
    }
    cx.defer(move |cx| {
        bring_back(gone, tab, false, from, cx);
        notify_windows(cx);
    });
}

/// Main window `id`, else the first one (a popped-out pane's footer was pressed).
fn main_window(id: WindowId, cx: &App) -> Option<gpui::WindowHandle<WindowView>> {
    let w = &cx.global::<Workspace>().windows;
    w.iter()
        .find(|w| w.window_id() == id)
        .or_else(|| w.first())
        .copied()
}

/// `undo`: in its place if that is as the change left it. Outside any window's update.
fn bring_back(gone: Gone, tab: usize, undo: bool, from: WindowId, cx: &mut App) {
    // The window its place is in.
    let near = match &gone {
        Gone::Tab(..) => None,
        Gone::Preset { now, .. } => now.iter().find_map(|id| window_with(*id, cx)),
        Gone::Pane { place, .. } => place.beside.iter().find_map(|id| window_with(*id, cx)),
        Gone::Kind { id, .. } => window_with(*id, cx),
    };
    let Some(w) = near.or_else(|| main_window(from, cx)) else {
        return;
    };
    let _ = w.update(cx, |wv, window, cx| {
        match gone {
            Gone::Tab(doc, ids) => wv.reopen_as_tab(&doc, &ids, tab, window, cx),
            Gone::Preset { tab, ids, now } => wv.undo_preset(&tab, &ids, &now, undo, window, cx),
            Gone::Pane { doc, id, place } => wv.reopen_pane(&doc, id, &place, window, cx),
            Gone::Kind { doc, id, now } => wv.undo_kind(&doc, id, now, undo, window, cx),
        }
        if w.window_id() != from {
            window.activate_window();
        }
        cx.notify();
    });
}

impl WindowView {
    fn reopen_as_tab(
        &mut self,
        doc: &TabDoc,
        ids: &[PaneId],
        at: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = Self::build_tab_as(doc, ids, cx);
        let at = at.min(self.tabs.len());
        self.adopt_at(at, tab, cx);
        self.activate_tab(at, window, cx);
    }

    /// The layout a preset replaced: over the preset's panes (Undo, while they are all still
    /// there and nothing was added), else as a tab of its own beside them.
    fn undo_preset(
        &mut self,
        doc: &TabDoc,
        ids: &[PaneId],
        now: &[PaneId],
        undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let near = self
            .tabs
            .iter()
            .position(|t| now.iter().any(|id| t.panes.contains_key(id)));
        let at = near.unwrap_or(self.active);
        if undo && near.is_some() && self.tabs[at].order() == now {
            let mut tab = Self::build_tab_as(doc, ids, cx);
            // The tab's name and pin as they are now, as when the preset was applied.
            tab.name = self.tabs[at].name.take();
            tab.pinned = self.tabs[at].pinned;
            // The new one in first, so the feeds both show keep running.
            self.adopt_at(at, tab, cx);
            self.tabs.remove(at + 1);
            self.activate_tab(at, window, cx);
            cx.defer(prune_pane_windows);
        } else {
            self.reopen_as_tab(doc, ids, at + 1, window, cx);
        }
    }

    /// A closed pane back in its place among the panes it had beside it; with those gone, a
    /// tab of its own.
    fn reopen_pane(
        &mut self,
        doc: &PaneDoc,
        id: PaneId,
        place: &Place<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = self.tabs.iter().position(|t| {
            place.beside.iter().any(|b| t.panes.contains_key(b)) && !t.panes.contains_key(&id)
        });
        let Some(at) = at else {
            let doc = TabDoc::of(Layout::Pane(doc.clone()));
            return self.reopen_as_tab(&doc, &[id], self.active + 1, window, cx);
        };
        self.insert_pane(at, id, doc, |l| l.insert_at(place, id), window, cx);
    }

    /// The pane "Show as" replaced: back in its leaf (Undo, while that still shows what it was
    /// changed to), else beside it.
    fn undo_kind(
        &mut self,
        doc: &PaneDoc,
        id: PaneId,
        now: PaneKind,
        undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(at) = self.tabs.iter().position(|t| t.panes.contains_key(&id)) else {
            let doc = TabDoc::of(Layout::Pane(doc.clone()));
            return self.reopen_as_tab(&doc, &[], self.active + 1, window, cx);
        };
        let t = &self.tabs[at];
        if undo && t.is_shown(&id) && t.handle(id).is_some_and(|h| h.kind() == now) {
            self.put_pane(at, id, doc, window, cx);
        } else {
            let new = PaneId::next();
            let beside = |l: Layout<PaneId>| match l.split_leaf(&id, Axis::Row, new) {
                Ok(l) | Err((l, _)) => l,
            };
            self.insert_pane(at, new, doc, beside, window, cx);
        }
    }

    /// Pane `id`, made from `doc`, into tab `at` where `place` puts its leaf.
    fn insert_pane(
        &mut self,
        at: usize,
        id: PaneId,
        doc: &PaneDoc,
        place: impl FnOnce(Layout<PaneId>) -> Layout<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[at];
        let layout = std::mem::replace(&mut tab.layout, Layout::Pane(id));
        tab.layout = place(layout);
        self.put_pane(at, id, doc, window, cx);
    }

    /// Fill leaf `id` of tab `at` with a pane made from `doc`, shown and focused.
    pub(super) fn put_pane(
        &mut self,
        at: usize,
        id: PaneId,
        doc: &PaneDoc,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let handle = make_pane(doc, cx);
        let subs = self.subscribe(id, &handle, cx);
        let tab = &mut self.tabs[at];
        tab.set_state(id, PaneState::Shown);
        tab.panes.insert(
            id,
            PaneSlot {
                handle,
                _subs: subs,
            },
        );
        // Its link group may show another symbol by now: a group always shows one market.
        self.set_pane_link(id, doc.link, window.window_handle().window_id(), cx);
        if at != self.active {
            self.activate_tab(at, window, cx);
        }
        self.sync_visibility(cx);
        self.focus_pane(id, window, cx);
    }
}

/// "ES 5m chart", "ES DOM", "Journal": a pane as the footer's Undo names it.
pub(super) fn pane_name(h: &PaneHandle, cx: &App) -> String {
    let name = match h {
        PaneHandle::Chart(c) => {
            let tf = crate::pane::timeframe_name(c.read(cx).timeframe());
            format!("{tf} chart")
        }
        _ => kind_name(h.kind()).to_owned(),
    };
    // Empty while the feed is writing.
    let symbol = h.symbol(cx);
    if h.kind().is_market() && !symbol.is_empty() {
        format!("{symbol} {name}")
    } else {
        name
    }
}

/// A pane kind mid-sentence.
fn kind_name(k: PaneKind) -> &'static str {
    match k {
        PaneKind::Chart => "chart",
        PaneKind::Dom => "DOM",
        PaneKind::Tape => "time & sales",
        PaneKind::Journal => "journal",
        PaneKind::Strategies => "strategies",
        PaneKind::Chain => "option chain",
        PaneKind::Positions => "positions",
        PaneKind::Calendar => "calendar",
    }
}

/// "ES 5m chart now shows the DOM".
pub(super) fn kind_text(was: &str, now: PaneKind) -> String {
    let was = capital(was);
    match now {
        PaneKind::Chart => format!("{was} now shows a chart"),
        PaneKind::Tape | PaneKind::Strategies | PaneKind::Positions => {
            format!("{was} now shows {}", kind_name(now))
        }
        _ => format!("{was} now shows the {}", kind_name(now)),
    }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

// ---- workspaces -------------------------------------------------------------------------

/// What a workspace file is for: where each window sits, and which tab and pane are focused,
/// are not changes worth a warning.
fn content(doc: &WorkspaceDoc) -> WorkspaceDoc {
    let mut d = doc.clone();
    for w in &mut d.windows {
        w.placement = None;
        w.active_tab = 0;
        for t in &mut w.tabs {
            t.focused = 0;
            t.layout = t.layout.map(&mut |p| PaneDoc {
                window: None,
                ..p.clone()
            });
        }
    }
    d
}

/// Whether `now` has changes that its saved workspace (`saved`) doesn't. A source or symbol
/// the saved one left to the app (an older file, a built-in) is no change once filled in.
fn differs(now: &WorkspaceDoc, saved: Option<&WorkspaceDoc>) -> bool {
    let Some(saved) = saved.map(content) else {
        return true;
    };
    let mut now = content(now);
    let tabs = |d: &WorkspaceDoc| -> Vec<Vec<PaneDoc>> {
        d.windows
            .iter()
            .flat_map(|w| &w.tabs)
            .map(|t| t.layout.leaves().into_iter().cloned().collect())
            .collect()
    };
    let was = tabs(&saved);
    for (t, was) in now.windows.iter_mut().flat_map(|w| &mut w.tabs).zip(&was) {
        let mut was = was.iter();
        t.layout = t.layout.map(&mut |p| {
            let mut p = p.clone();
            if let Some(w) = was.next() {
                p.source = p.source.filter(|_| w.source.is_some());
                p.target = p.target.filter(|_| w.target.is_some());
            }
            p
        });
    }
    saved != now
}

/// The open workspace as it was last saved or opened; after a restart, as its file has it.
/// Only read: a file that needs migrating or mending is left for when it is opened.
fn saved_now(name: &str, cx: &App) -> Option<WorkspaceDoc> {
    let ws = cx.global::<Workspace>();
    if let Some(s) = ws.saved.as_ref().filter(|s| s.name == name) {
        return Some(s.clone());
    }
    let path = crate::persist::named_path(ws.config_dir()?, name);
    match versioned::decode(&wsdoc::FORMAT, &std::fs::read(path).ok()?) {
        versioned::Decoded::Ok { value, .. } => Some(value),
        _ => None,
    }
}

/// What the workspace being opened is compared with later, for changes not saved.
enum Baseline {
    /// Itself, as it opens.
    AsOpened,
    /// This (`None`: its file).
    Was(Option<WorkspaceDoc>),
}

/// Open workspace: `doc` in place of the open one, which stays a press away (Undo) and, if it
/// has changes its file doesn't, listed under Open workspace until Lines closes. `left`: `doc`
/// is such a layout itself. Outside any window's update.
pub(super) fn open(doc: WorkspaceDoc, left: bool, keep: gpui::AnyWindowHandle, cx: &mut App) {
    let old = Box::new(snapshot(cx));
    let saved = cx.global::<Workspace>().saved.clone().map(Box::new);
    let text = format!("Opened {}", doc.name);
    let baseline = if left {
        Baseline::Was(None)
    } else {
        Baseline::AsOpened
    };
    if replace(doc, keep, baseline, cx) {
        offer(text, What::Workspace(old, saved), cx);
    }
}

/// Show `doc`. False (with a notice): it has nothing to show.
fn replace(
    mut doc: WorkspaceDoc,
    keep: gpui::AnyWindowHandle,
    baseline: Baseline,
    cx: &mut App,
) -> bool {
    if doc.normalise().is_err() {
        notice(format!("{} has no windows saved in it", doc.name), cx);
        return false;
    }
    let old = snapshot(cx);
    let saved = saved_now(&old.name, cx);
    let changed = differs(&old, saved.as_ref());
    switch_workspace(doc.clone(), keep, cx);
    let baseline = match baseline {
        // With what its panes filled in (their contracts), so only later changes count.
        Baseline::AsOpened => Some(snapshot(cx)),
        Baseline::Was(s) => s,
    };
    let ws = cx.global_mut::<Workspace>();
    ws.saved = baseline;
    // On screen again: no longer one to go back to. The one left is listed once, as of now.
    let (shown, gone) = (content(&doc), content(&old));
    ws.left
        .retain(|l| !matches!(content(&l.doc), d if d == shown || d == gone));
    if changed && !old.windows.is_empty() {
        ws.left.insert(
            0,
            Left {
                doc: old,
                at: lines_feed::now_utc(),
            },
        );
        ws.left.truncate(LEFT);
    }
    true
}

#[cfg(all(test, feature = "screenshot"))]
pub(crate) mod tests;
