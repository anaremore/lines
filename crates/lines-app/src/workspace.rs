//! The live workspace (decision 0016): windows → tabs → a [`Layout`] of independent panes.
//!
//! - **[`Workspace`]** (a GPUI global) holds what spans windows: the pane environment (source,
//!   theme), the workspace's name, crosshair sync, the open windows and autosave.
//! - **[`WindowView`]** is each OS window's root: a tab bar, the active tab's panes laid out
//!   from [`Layout::place`] (so drawing and hit-testing share one geometry), and overlays (the
//!   context menu, the save/open prompt).
//! - **Panes** are cached views. Only the active tab of a visible window is rendered, and every
//!   other pane is told it is hidden so its poll stops notifying: hidden tabs and minimised
//!   windows do no paint work.
//!
//! Panes never reference each other. A pane that switches symbol emits `FeedChanged`; the
//! workspace hands the new feed to every pane in the same link group, in every window. A chart
//! emits `CrosshairTime`; with crosshair sync on, every other chart marks that time.
//!
//! Keys go through one capture-phase handler on the window root: `crate::commands` maps them to
//! [`Command`]s, so the keyboard, the context menu and the tab bar all run the same code.
//! Everything that decides (layout surgery, focus movement, tab drops, window placement,
//! persistence) is pure and tested elsewhere (`layout`, `wsdoc`, `versioned`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::{
    AnyElement, AnyView, App, AppContext, Bounds, Context, DisplayId, Entity, FocusHandle,
    FontWeight, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, StyleRefinement, Styled,
    Subscription as GpuiSubscription, TitlebarOptions, Window, WindowBounds, WindowHandle,
    WindowOptions, div, point, prelude::*, px, size,
};
use lines_core::{Price, UtcMillis};

pub(crate) mod undo;

use crate::chain_view::ChainView;
use crate::chart_view::{ChartView, CrosshairTime, Fixture};
use crate::commands::{self, Command, StrategyCmd};
use crate::dom_view::{DomOptions, DomView};
use crate::feeds::{Feeds, PaneFeed};
use crate::journal_view::JournalView;
use crate::layout::{
    Axis, Direction, Layout, LinkGroup, PaneKind, Preset, Rect, next_link, trading_group,
};
use crate::menu::{Menu, MenuItem, MenuKey};
use crate::notice::Notices;
use crate::pane::{FeedChanged, Pane};
use crate::pane_columns::{ColumnCmd, ColumnMenu, Columns};
use crate::pane_window::{self, PaneWindow};
use crate::persist::{self, Writer};
use crate::strategy_view::StrategyView;
use crate::tabstate::{self, Leaf, PaneState};
use crate::tape_view::{TapeOptions, TapeView};
use crate::text_edit::{Edited, Mouse, TextEdit};
use crate::theme::Theme;
use crate::versioned;
use crate::wsdoc::StudyVisibility;
use crate::wsdoc::{
    self, DisplayInfo, PaneDoc, Placement, TabDoc, TabDrop, WindowDoc, WindowState, WorkspaceDoc,
};

const TAB_BAR_H_100: f32 = 28.0;

/// [`TAB_BAR_H_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn tab_bar_h() -> f32 {
    crate::zoom::f(TAB_BAR_H_100)
}
use crate::footer_view::{FOOTER_H_100, footer_h};
/// The shortest window a person can drag to: room for two DOMs stacked. Narrow enough for any
/// layout that works today (its tab bar's; a popped-out DOM goes down to
/// `trade_bar::MIN_DOM_WIDTH`).
const MIN_WINDOW_W: f32 = 240.0;
const MIN_WINDOW_H: f32 = TAB_BAR_H_100 + FOOTER_H_100 + 2.0 * crate::trade_bar::MIN_DOM_PANE_H;
const TAB_W_100: f32 = 168.0;
/// The tab bar's new-tab button and ▾ list, each, at 100 %.
const TAB_CONTROL_100: f32 = 28.0;
/// [`TAB_W_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn tab_w() -> f32 {
    crate::zoom::f(TAB_W_100)
}
const TAB_X0_100: f32 = 4.0;
/// [`TAB_X0_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn tab_x0() -> f32 {
    crate::zoom::f(TAB_X0_100)
}
/// Width of a divider's grab handle (the visible line is one pixel).
const GRAB: f32 = crate::layout::DIVIDER_GRAB;
/// A tab drag starts after this much movement.
const DRAG_START: f32 = 6.0;
/// The most tabs Close other tabs closes at once (Reopen brings each back, one at a time).
const CLOSE_AT_ONCE: usize = 10;
/// A docked pane's neighbour keeps this share.
const DOCK_SHARE: f32 = 0.72;

// ---- environment and the app-wide state -----------------------------------------------------

/// What every pane is created from: the run's source and look.
pub struct PaneEnv {
    /// The run's data sources (decision 0030): each pane opens on one of them.
    pub sources: crate::sources::Sources,
    /// The look every pane is created with; the Settings window changes it live
    /// ([`set_theme`]).
    pub theme: std::cell::Cell<Theme>,
    /// This run's look flags (`--theme`, `--palette`, `--hollow`): over Settings ›
    /// Appearance until the trader sets that field; never saved.
    pub look_flags: std::cell::Cell<crate::settings_schema::Appearance>,
    /// Screenshot mode: frozen clock, no pointer, no user files.
    pub frozen: bool,
    /// Follow window visibility (off for screenshots and the benchmark, whose windows are
    /// never shown but must paint).
    pub track_visibility: bool,
    /// Defaults for new panes (`--dom-grouping`, `--large-print`).
    pub dom: DomOptions,
    pub tape: TapeOptions,
    /// `--record`: given to the first pane that starts a feed.
    pub record: RefCell<Option<PathBuf>>,
    /// Screenshot fixture: given to the first chart that has data.
    pub fixture: RefCell<Option<Fixture>>,
    /// Window size for windows without a saved placement (`--size`), else a share of the
    /// primary display.
    pub default_size: Option<(f32, f32)>,
}

struct Autosave {
    path: PathBuf,
    /// Bytes last written (unchanged snapshots aren't rewritten).
    last: Vec<u8>,
}

/// Everything that spans windows.
pub struct Workspace {
    pub env: Rc<PaneEnv>,
    pub name: String,
    pub crosshair_sync: bool,
    /// Crosshair sync includes the price between charts of the same product.
    pub crosshair_sync_price: bool,
    /// Footer links the trader hid (a right click; saved as `hidden_footer_links`).
    pub hidden_links: Vec<crate::footer::LinkKind>,
    /// Hidden link names this build doesn't know (a newer one wrote them): saved back as read.
    hidden_links_unknown: Vec<String>,
    /// The footer's safety zone and activity line (`crate::footer::gather`), kept fresh by the
    /// trigger watch: armed DOMs, accounts and feeds change in other windows and tabs.
    pub(crate) safety: crate::footer::Safety,
    pub(crate) activity: Option<crate::footer::Activity>,
    /// Each feed's last word, kept for a store busy at the next look (`footer::gather`).
    feed_words: crate::footer::FeedWords,
    pub windows: Vec<WindowHandle<WindowView>>,
    /// Windows holding one detached pane each (the pane stays in its tab's layout).
    pub pane_windows: Vec<WindowHandle<PaneWindow>>,
    /// Recently closed tabs and panes, and the layouts presets replaced (in-memory only).
    closed: undo::Closed,
    /// Layouts Open workspace replaced with changes their files don't have, newest first
    /// (in-memory only).
    left: Vec<undo::Left>,
    /// The open workspace as it was last saved or opened (this run).
    saved: Option<WorkspaceDoc>,
    /// The chart that last had focus in a main window (where "Dock beside chart" goes).
    last_chart: Option<PaneId>,
    /// What's wrong with a trigger, if anything (`chain_lines::trigger_status`), kept fresh by
    /// `start_trigger_watch`: true when it can't fire.
    pub(crate) trigger_status: Option<(String, bool)>,
    /// Open positions on every listed account, for the footer's `N open` (kept fresh by the
    /// trigger watch, as a position changes with no window redrawing).
    pub(crate) open_positions: Option<usize>,
    /// The status line's word on updates (`crate::update::status_label`), refreshed with the
    /// trigger status.
    pub(crate) update_label: Option<(String, bool, Option<Command>)>,
    /// Problems and refusals shown inline in the footer (`crate::notice`: repeats counted,
    /// refusals expire, problems that need action stay until dismissed).
    pub notices: Notices,
    /// The last change the footer can take back, for `notice::NOTICE_TTL` ([`undo`]): a study
    /// removed, a pane closed, a preset applied, another workspace opened…
    pub(crate) undo: Option<undo::FooterUndo>,
    /// Show the chart header's performance stats (feed rate, paints/s, paint time): a
    /// workspace preference, off by default.
    pub show_perf_stats: bool,
    /// Show the latency HUD in chart headers (roadmap 6b): off by default. Mirrored in
    /// `lines_core::latency::enabled` (nothing records while it is off).
    pub show_latency_hud: bool,
    autosave: Option<Autosave>,
    config_dir: Option<PathBuf>,
    writer: Option<Writer>,
}

impl gpui::Global for Workspace {}

/// The most characters a workspace or tab name takes in its prompt.
const MAX_PROMPT_NAME: usize = 40;
/// The most characters Go to takes.
const MAX_GO_TO: usize = 24;

impl Workspace {
    pub fn new(env: PaneEnv) -> Workspace {
        Workspace {
            env: Rc::new(env),
            name: "default".into(),
            crosshair_sync: false,
            crosshair_sync_price: false,
            hidden_links: Vec::new(),
            hidden_links_unknown: Vec::new(),
            safety: Default::default(),
            activity: None,
            feed_words: Vec::new(),
            windows: Vec::new(),
            pane_windows: Vec::new(),
            closed: undo::Closed::default(),
            left: Vec::new(),
            saved: None,
            last_chart: None,
            trigger_status: None,
            open_positions: None,
            update_label: None,
            notices: Notices::default(),
            undo: None,
            show_perf_stats: false,
            show_latency_hud: false,
            autosave: None,
            config_dir: None,
            writer: None,
        }
    }

    /// Save to `<dir>/workspace.json` every couple of seconds when it changed, and on quit.
    /// Named workspaces are saved into `<dir>/workspaces/`.
    pub fn with_files(mut self, dir: PathBuf, writer: Writer, autosave: bool) -> Workspace {
        if autosave {
            self.autosave = Some(Autosave {
                path: persist::workspace_path(&dir),
                last: Vec::new(),
            });
        }
        self.config_dir = Some(dir);
        self.writer = Some(writer);
        self
    }

    /// Where settings and workspace files live (diagnostics bundles read them from here).
    pub fn config_dir(&self) -> Option<&std::path::Path> {
        self.config_dir.as_deref()
    }

    /// A problem the trader needs to act on (e.g. a workspace file that couldn't be read):
    /// shown until dismissed. Refused actions go through [`notice`], which expires.
    pub fn add_report(&mut self, r: String) {
        tracing::warn!("{r}");
        self.notices.push(r, true, Instant::now());
    }
}

/// The pane environment, if the workspace exists (the picker's sources, decision 0030).
pub(crate) fn try_env(cx: &App) -> Option<Rc<PaneEnv>> {
    cx.try_global::<Workspace>().map(|w| w.env.clone())
}

fn env(cx: &App) -> Rc<PaneEnv> {
    cx.global::<Workspace>().env.clone()
}

// ---- panes ----------------------------------------------------------------------------------

/// What a pane shows: its target and data source.
type Market = (Option<wsdoc::TargetDoc>, Option<String>);

/// A pane's identity for the lifetime of the app (unique across windows, so tabs can move).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct PaneId(pub(crate) u64);

static NEXT_PANE: AtomicU64 = AtomicU64::new(1);

impl PaneId {
    fn next() -> PaneId {
        PaneId(NEXT_PANE.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone)]
pub enum PaneHandle {
    Chart(Entity<ChartView>),
    Dom(Entity<DomView>),
    Tape(Entity<TapeView>),
    Journal(Entity<JournalView>),
    Strategies(Entity<StrategyView>),
    Chain(Entity<ChainView>),
    Positions(Entity<crate::positions_view::PositionsView>),
    Calendar(Entity<crate::econ_view::EconView>),
}

macro_rules! each {
    ($h:expr, $e:ident => $body:expr) => {
        match $h {
            PaneHandle::Chart($e) => $body,
            PaneHandle::Dom($e) => $body,
            PaneHandle::Tape($e) => $body,
            PaneHandle::Journal($e) => $body,
            PaneHandle::Strategies($e) => $body,
            PaneHandle::Chain($e) => $body,
            PaneHandle::Positions($e) => $body,
            PaneHandle::Calendar($e) => $body,
        }
    };
}

impl PaneHandle {
    /// A new look (the Settings window): the pane repaints with it.
    pub(crate) fn set_theme(&self, theme: Theme, cx: &mut App) {
        each!(self, e => e.update(cx, |v, cx| {
            v.set_theme(theme);
            cx.notify();
        }));
        if let PaneHandle::Chain(e) = self {
            e.update(cx, |v, cx| v.set_chart_theme(theme, cx));
        }
    }

    pub(crate) fn view(&self) -> AnyView {
        each!(self, e => e.clone().into())
    }

    pub fn kind(&self) -> PaneKind {
        match self {
            PaneHandle::Chart(_) => PaneKind::Chart,
            PaneHandle::Dom(_) => PaneKind::Dom,
            PaneHandle::Tape(_) => PaneKind::Tape,
            PaneHandle::Journal(_) => PaneKind::Journal,
            PaneHandle::Strategies(_) => PaneKind::Strategies,
            PaneHandle::Chain(_) => PaneKind::Chain,
            PaneHandle::Positions(_) => PaneKind::Positions,
            PaneHandle::Calendar(_) => PaneKind::Calendar,
        }
    }

    fn store(&self, cx: &App) -> std::sync::Arc<lines_feed::store::ChartStore> {
        each!(self, e => e.read(cx).store().clone())
    }

    fn set_feed(&self, feed: PaneFeed, cx: &mut App) {
        each!(self, e => e.update(cx, |p, cx| p.set_feed(feed, cx)))
    }

    /// Opens the symbol picker of a market pane, its keys with it; `false` in a pane without one.
    pub(crate) fn change_symbol(&self, window: &mut Window, cx: &mut App) -> bool {
        match self {
            PaneHandle::Chart(e) => e.update(cx, |v, cx| v.change_symbol(cx)),
            PaneHandle::Dom(e) => e.update(cx, |v, cx| v.change_symbol(cx)),
            PaneHandle::Tape(e) => e.update(cx, |v, cx| v.change_symbol(cx)),
            PaneHandle::Chain(e) => e.update(cx, |v, cx| v.change_symbol(cx)),
            _ => return false,
        }
        self.focus(window, cx);
        true
    }

    pub(crate) fn picker_open(&self, cx: &App) -> bool {
        match self {
            PaneHandle::Chart(e) => e.read(cx).picker_open(),
            PaneHandle::Dom(e) => e.read(cx).picker_open(),
            PaneHandle::Tape(e) => e.read(cx).picker_open(),
            PaneHandle::Chain(e) => e.read(cx).picker_open(),
            _ => false,
        }
    }

    /// A list of its header or panel is open: the plain keys, the replay's too, are its own.
    pub(crate) fn list_open(&self, cx: &App) -> bool {
        match self {
            PaneHandle::Chart(e) => e.read(cx).list_open(),
            PaneHandle::Dom(e) => e.read(cx).list_open(),
            PaneHandle::Tape(e) => e.read(cx).list_open(),
            PaneHandle::Chain(e) => e.read(cx).list_open(cx),
            PaneHandle::Journal(e) => e.read(cx).list_open(),
            PaneHandle::Positions(e) => e.read(cx).list_open(),
            PaneHandle::Calendar(e) => e.read(cx).list_open(),
            PaneHandle::Strategies(_) => false,
        }
    }

    /// Taking typed text now (symbol search, a note, a timeframe being typed).
    pub(crate) fn takes_text(&self, cx: &App) -> bool {
        if let PaneHandle::Chain(c) = self
            && c.read(cx).chart_takes_text(cx)
        {
            return true;
        }
        each!(self, e => e.read(cx).takes_text())
    }

    /// Whether it is shown, frames painted, and (charts) smoothed paint time in µs.
    pub(crate) fn perf(&self, cx: &mut App) -> (bool, u64, Option<f64>) {
        let us = match self {
            PaneHandle::Chart(e) => Some(e.read(cx).paint_us()),
            _ => None,
        };
        each!(self, e => e.update(cx, |p, _| {
            let c = p.common();
            (c.visible, c.paints, us)
        }))
    }

    pub(crate) fn feed(&self, cx: &App) -> PaneFeed {
        each!(self, e => e.read(cx).feed().clone())
    }

    fn link(&self, cx: &mut App) -> LinkGroup {
        each!(self, e => e.update(cx, |p, _| p.common().link))
    }

    fn set_link(&self, link: LinkGroup, cx: &mut App) {
        each!(self, e => e.update(cx, |p, cx| {
            p.common().link = link;
            cx.notify();
        }))
    }

    pub(crate) fn set_visible(&self, visible: bool, cx: &mut App) {
        each!(self, e => e.update(cx, |p, _| p.common().visible = visible));
        // A chain's chart polls with it: a hidden pane does no work.
        if let PaneHandle::Chain(e) = self {
            e.update(cx, |v, cx| v.sync_chart_visible(cx));
        }
    }

    /// Whether the pane can't be served (and the source has a symbol to offer instead).
    fn switchable(&self, cx: &App) -> bool {
        let f = self.feed(cx);
        f.unavailable.is_some() && f.suggest.is_some()
    }

    fn set_offer(&self, offer: bool, cx: &mut App) {
        each!(self, e => e.update(cx, |p, cx| {
            if p.common().offer_switch != offer {
                p.common().offer_switch = offer;
                cx.notify();
            }
        }))
    }

    fn show_suggested(&self, cx: &mut App) {
        each!(self, e => e.update(cx, |p, cx| p.show_suggested(cx)))
    }

    pub fn paints(&self, cx: &mut App) -> u64 {
        each!(self, e => e.update(cx, |p, _| p.common().paints))
    }

    /// Call `f` whenever this pane notifies (asks for a redraw). The benchmark's frame demand.
    pub fn on_notify(&self, cx: &mut App, f: impl Fn() + 'static) -> gpui::Subscription {
        each!(self, e => cx.observe(e, move |_, _| f()))
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut App) {
        each!(self, e => {
            let h = e.read(cx).focus_handle().clone();
            h.focus(window, cx);
        })
    }

    /// A column command on a DOM or time & sales.
    pub(crate) fn column_command(&self, c: ColumnCmd, cx: &mut App) -> Result<(), &'static str> {
        match self {
            PaneHandle::Dom(e) => e.update(cx, |v, cx| v.column_command(c, cx)),
            PaneHandle::Tape(e) => e.update(cx, |v, cx| v.column_command(c, cx)),
            PaneHandle::Journal(e) => e.update(cx, |v, cx| v.column_command(c, cx)),
            PaneHandle::Calendar(e) => e.update(cx, |v, cx| v.column_command(c, cx)),
            PaneHandle::Chart(_)
            | PaneHandle::Strategies(_)
            | PaneHandle::Chain(_)
            | PaneHandle::Positions(_) => {
                Err("columns belong to a DOM, time & sales, the journal or the calendar")
            }
        }
    }

    /// The pane's columns, if it has a table.
    fn columns(&self, cx: &App) -> Option<Columns> {
        match self {
            PaneHandle::Dom(e) => Some(e.read(cx).columns().clone()),
            PaneHandle::Tape(e) => Some(e.read(cx).columns().clone()),
            PaneHandle::Journal(e) => Some(e.read(cx).columns().clone()),
            PaneHandle::Calendar(e) => Some(e.read(cx).columns().clone()),
            PaneHandle::Chart(_)
            | PaneHandle::Strategies(_)
            | PaneHandle::Chain(_)
            | PaneHandle::Positions(_) => None,
        }
    }

    fn set_synced_time(&self, t: Option<UtcMillis>, price: Option<Price>, cx: &mut App) {
        if let PaneHandle::Chart(e) = self {
            e.update(cx, |c, cx| {
                if c.common().visible {
                    c.set_synced_time(t, price, cx);
                }
            });
        }
    }

    /// The pane's saved form.
    fn doc(&self, cx: &mut App) -> PaneDoc {
        each!(self, e => e.update(cx, |p, _| {
            let mut d = PaneDoc::new(self.kind(), p.common().link, p.feed().target_doc.clone());
            d.source = p.feed().source_doc.clone();
            p.save_state(&mut d);
            d
        }))
    }

    /// The product symbol it shows (tab titles).
    fn symbol(&self, cx: &App) -> String {
        each!(self, e => {
            let p = e.read(cx);
            match &p.feed().unavailable {
                Some(u) => u.symbol.clone(),
                None => p.store().try_read().map_or_else(String::new, |d| d.product.symbol.to_owned()),
            }
        })
    }
}

/// A pane in a tab, with the workspace's subscriptions to its events.
struct PaneSlot {
    handle: PaneHandle,
    _subs: Vec<GpuiSubscription>,
}

pub struct Tab {
    layout: Layout<PaneId>,
    panes: HashMap<PaneId, PaneSlot>,
    /// Hidden and detached panes (absent = shown). Their leaves stay in `layout`.
    state: HashMap<PaneId, PaneState>,
    focused: PaneId,
    /// Detached panes whose windows open once the tab is in a window (restore, reopen).
    pending_windows: Vec<(PaneId, Option<Placement>)>,
    /// The tab's own name (Rename…), else it is named after its symbols.
    name: Option<String>,
    /// Pinned: Close others and a middle click skip it.
    pinned: bool,
}

impl Tab {
    pub fn state(&self, id: PaneId) -> PaneState {
        self.state.get(&id).copied().unwrap_or_default()
    }

    fn set_state(&mut self, id: PaneId, s: PaneState) {
        if s == PaneState::Shown {
            self.state.remove(&id);
        } else {
            self.state.insert(id, s);
        }
    }

    fn is_shown(&self, id: &PaneId) -> bool {
        self.state(*id).is_shown()
    }

    /// The least height a split leaves this pane: a DOM keeps its header, account and exits.
    fn min_h(&self, id: &PaneId) -> f32 {
        self.handle(*id).map_or(0.0, |h| {
            crate::zoom::f(crate::trade_bar::min_pane_h(h.kind()))
        })
    }

    /// The least width a split leaves this pane. Above 100 % UI zoom a DOM keeps the width its
    /// trading panel is laid out for, at the zoom (`trade_bar::MIN_DOM_WIDTH`); at 100 % and
    /// below, nothing (layouts are as before).
    fn min_w(&self, id: &PaneId) -> f32 {
        if crate::zoom::get() <= 1.0 {
            return 0.0;
        }
        self.handle(*id)
            .filter(|h| h.kind() == PaneKind::Dom)
            .map_or(0.0, |_| crate::zoom::f(crate::trade_bar::MIN_DOM_WIDTH))
    }

    fn order(&self) -> Vec<PaneId> {
        self.layout.leaves().into_iter().copied().collect()
    }

    /// What `crate::tabstate` decides from.
    fn leaves(&self, cx: &mut App) -> HashMap<PaneId, Leaf> {
        self.panes
            .iter()
            .map(|(id, s)| {
                (
                    *id,
                    Leaf {
                        kind: s.handle.kind(),
                        link: s.handle.link(cx),
                        state: self.state(*id),
                    },
                )
            })
            .collect()
    }

    /// Panes of this tab in `state`, in layout order.
    fn in_state(&self, f: impl Fn(PaneState) -> bool) -> Vec<PaneId> {
        self.order()
            .into_iter()
            .filter(|id| f(self.state(*id)))
            .collect()
    }

    fn handle(&self, id: PaneId) -> Option<&PaneHandle> {
        self.panes.get(&id).map(|s| &s.handle)
    }

    fn focused_handle(&self) -> Option<&PaneHandle> {
        self.handle(self.focused)
    }

    pub fn handles(&self) -> impl Iterator<Item = &PaneHandle> {
        self.panes.values().map(|s| &s.handle)
    }

    fn title(&self, cx: &App) -> String {
        if let Some(n) = &self.name {
            return n.clone();
        }
        let panes: Vec<(PaneKind, String)> = self
            .layout
            .leaves()
            .into_iter()
            .filter_map(|id| self.handle(*id))
            .map(|h| (h.kind(), h.symbol(cx)))
            .collect();
        tabstate::auto_title(&panes)
    }

    fn doc(&self, cx: &mut App) -> TabDoc {
        let mut docs = HashMap::new();
        for (id, slot) in &self.panes {
            let mut d = slot.handle.doc(cx);
            d.state = self.state(*id);
            if d.state == PaneState::Detached {
                d.window = pane_window::placement_of(*id, cx);
            }
            docs.insert(*id, d);
        }
        let layout = self.layout.map(&mut |id| {
            docs.remove(id)
                .unwrap_or_else(|| PaneDoc::new(PaneKind::Chart, None, None))
        });
        TabDoc {
            name: self.name.clone(),
            pinned: self.pinned,
            focused: self.layout.index_of(&self.focused).unwrap_or(0),
            layout,
        }
    }
}

/// Create a pane from its saved form.
fn make_pane(doc: &PaneDoc, cx: &mut App) -> PaneHandle {
    let env = env(cx);
    let registry = Feeds::registry(cx);
    let feed = match env
        .sources
        .for_pane(doc.source.as_deref(), doc.target.as_ref())
    {
        Ok(entry) => {
            let mut base = entry.base.clone();
            base.record = env.record.borrow().clone();
            let mut feed = PaneFeed::open(
                &registry,
                &base,
                &entry.availability,
                doc.target.as_ref(),
                &entry.fallback,
            );
            // A run with several sources saves the one the pane shows; a run `--source` limits
            // keeps the workspace's (a mock run never rewrites it).
            feed.source_doc = if env.sources.limited() || doc.target.is_none() {
                doc.source.clone()
            } else {
                Some(entry.name.clone())
            };
            feed
        }
        // No source for it (a saved source that is off, or none serving its target): this pane
        // says why; the others load. The saved source stays.
        Err(crate::sources::NoSource(reason)) => {
            let entry = env.sources.primary();
            let mut feed = PaneFeed::unavailable_because(
                &entry.base,
                &entry.availability,
                doc.target.as_ref(),
                reason,
            );
            feed.suggest = entry.fallback.suggest.clone();
            feed.source_doc = doc.source.clone();
            feed
        }
    };
    if feed.sub.is_some() {
        // The recording belongs to the first pane that started a feed (one contract per file).
        env.record.borrow_mut().take();
    }
    let available = feed.unavailable.is_none();
    let theme = env.theme.get();
    let handle = match doc.kind {
        PaneKind::Chart => {
            let fixture = if available {
                env.fixture.borrow_mut().take().unwrap_or_default()
            } else {
                Fixture::default()
            };
            let frozen = env.frozen;
            PaneHandle::Chart(cx.new(|cx| {
                let mut v = ChartView::new(feed, theme, frozen, fixture, cx);
                match &doc.chart {
                    Some(s) => {
                        v.restore(s);
                        // Its own level styles from before they were app-wide: now, so a
                        // chart in a background tab loses nothing before it is shown.
                        v.promote_levels(cx);
                    }
                    // A new chart: the studies saved as the default for new charts.
                    None => v.apply_new_chart_defaults(cx),
                }
                // Its product's studies (decision 0039), unless it keeps its own.
                v.join_symbol_studies(false, cx);
                v.restore_trade(doc.trade.as_ref(), cx);
                v
            }))
        }
        PaneKind::Dom => {
            let mut opts = env.dom.clone();
            // New DOMs follow Settings › DOM unless a flag was given (a saved DOM's own
            // state wins either way).
            let np = &crate::picker_view::settings(cx).new_panes;
            if !opts.grouping_from_cli {
                opts.grouping = np.dom_grouping.unwrap_or(opts.grouping);
            }
            if !opts.trail_from_cli {
                opts.trail |= np.dom_trail;
            }
            let hidden = np.dom_hidden.clone();
            let frozen = env.frozen;
            PaneHandle::Dom(cx.new(|cx| {
                let mut v = DomView::new(feed, theme, frozen, opts, cx);
                match &doc.dom {
                    Some(s) => v.restore(s),
                    None => v.hide_new_columns(&hidden),
                }
                v.restore_trade(doc.trade.as_ref(), cx);
                v
            }))
        }
        PaneKind::Tape => {
            let opts = env.tape.clone();
            let frozen = env.frozen;
            PaneHandle::Tape(cx.new(|cx| {
                let mut v = TapeView::new(feed, theme, frozen, opts, cx);
                if let Some(s) = &doc.tape {
                    v.restore(s);
                }
                v
            }))
        }
        PaneKind::Journal => {
            let frozen = env.frozen;
            PaneHandle::Journal(cx.new(|cx| {
                let mut v = JournalView::new(feed, theme, frozen, cx);
                if let Some(s) = &doc.journal {
                    v.restore(s);
                }
                v
            }))
        }
        PaneKind::Positions => PaneHandle::Positions(cx.new(|cx| {
            let mut v = crate::positions_view::PositionsView::new(feed, theme, cx);
            if let Some(s) = &doc.positions {
                v.restore(s);
            }
            v
        })),
        PaneKind::Calendar => PaneHandle::Calendar(cx.new(|cx| {
            let mut v = crate::econ_view::EconView::new(feed, theme, cx);
            if let Some(s) = &doc.calendar {
                v.restore(s);
            }
            v
        })),
        PaneKind::Strategies => {
            let frozen = env.frozen;
            PaneHandle::Strategies(cx.new(|cx| StrategyView::new(feed, theme, frozen, cx)))
        }
        PaneKind::Chain => {
            let frozen = env.frozen;
            PaneHandle::Chain(cx.new(|cx| {
                let mut v = ChainView::new(feed, theme, frozen, cx);
                v.restore_trade(doc.trade.as_ref(), cx);
                if doc.chain_chart {
                    v.toggle_chart(cx);
                }
                v
            }))
        }
    };
    handle.set_link(doc.link, cx);
    handle
}

// ---- windows --------------------------------------------------------------------------------

struct TabDrag {
    index: usize,
    start: Point<Pixels>,
    now: Point<Pixels>,
    active: bool,
}

/// A row of Open workspace.
enum OpenRow {
    /// A layout left without saving.
    Left(undo::Left),
    /// A saved or built-in workspace.
    Named(String),
}

/// The prompts' typed fields (Save as, Rename tab, Go to) are `crate::text_edit` fields: a
/// caret, a selection, word keys and the mouse.
enum Prompt {
    SaveAs {
        text: TextEdit,
        error: Option<String>,
        /// The other workspace of this name that Enter now replaces: it said so.
        replaces: Option<String>,
    },
    /// Rename the tab it was opened for (empty: named after its symbols again).
    RenameTab {
        text: TextEdit,
        error: Option<String>,
        /// The tab's index when the prompt opened.
        tab: usize,
    },
    Open {
        items: Vec<OpenRow>,
        selected: usize,
        error: Option<String>,
    },
    /// The replay bar's Go to: a time (and date) in the display time zone.
    GoTo {
        text: TextEdit,
        error: Option<String>,
    },
    /// Every command, ranked for what is typed (`palette_rank::rank`: run before first, then
    /// fuzzy matches), from the history as it was when the palette opened.
    Palette {
        query: String,
        items: Vec<Command>,
        shown: Vec<Command>,
        selected: usize,
        history: crate::palette_rank::PaletteHistory,
        recall: crate::palette_rank::Recall,
        /// An order in the typed words (`crate::palette_order`): its ticket card shows above
        /// the commands, and Enter stages it (while the card has the focus), Ctrl+Enter sends
        /// it.
        order: Option<Box<crate::palette_order::TypedOrder>>,
        /// The ticket card has the focus, not row `selected` (`palette_order::palette_step`):
        /// a new ticket takes it, â†“ moves it to the rows.
        ticket_focused: bool,
        /// The local model's part (Settings › General › Local AI order parser).
        ai: crate::palette_order::AiAsk,
        /// Bumped on every edit: a model's answer for an older query is dropped.
        ai_gen: u64,
        /// Why the ticket's Enter or Ctrl+Enter did nothing.
        error: Option<String>,
        /// Voice input (`crate::voice_input`): a take only ever fills `query`. Dropped with
        /// the palette, it closes the microphone.
        voice: Box<crate::voice_input::PaletteVoice>,
    },
    /// A list in the palette's place (`crate::palette_lists`), its rows built afresh each
    /// frame (a lockout ends, a refresh finishes while it is open).
    List { kind: ListKind, selected: usize },
    /// Open recording…: the data folder's recordings and stored days, read when it opened
    /// (`palette_lists::scan_replays`), filtered by what is typed; Enter opens one in a replay
    /// window of its own. With a source that can download, a last row opens Download days….
    Replays {
        query: String,
        rows: Vec<crate::palette_lists::ReplayRow>,
        /// Indices into `rows` matching `query`.
        shown: Vec<usize>,
        /// Into `shown`; `shown.len()` is the Download days… row.
        selected: usize,
        download: bool,
        error: Option<String>,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ListKind {
    Guardrails,
}

impl ListKind {
    fn title(self) -> &'static str {
        match self {
            ListKind::Guardrails => "Guardrails",
        }
    }
}

/// A list's rows at `now` (the trading clock: market time in a replay).
fn list_items(
    kind: ListKind,
    now: lines_core::UtcMillis,
    cx: &App,
) -> Vec<crate::palette_lists::Item> {
    use crate::palette_lists as pl;
    match kind {
        ListKind::Guardrails => {
            let Some(t) = crate::trading::Trading::try_global(cx) else {
                return pl::guardrail_items(&[]);
            };
            // Accounts Lines sends orders for (live accounts are read-only: no guardrails).
            let accounts: Vec<_> = t
                .accounts()
                .into_iter()
                .filter(|a| a.read_only.is_none())
                .collect();
            let state = t.cache.read();
            let views: Vec<_> = accounts
                .iter()
                .map(|a| {
                    let limits = state.account(&a.id).map(|v| v.limits.clone());
                    let lock = state.guard(&a.id).map(|g| {
                        let l = lines_trading::guardrails::Lockout {
                            state: g.state,
                            reason: g.reason.clone().unwrap_or_default(),
                            until: g.until.unwrap_or(now),
                            date: None,
                        };
                        (g.state, l.message(now))
                    });
                    (limits, lock)
                })
                .collect();
            drop(state);
            let rows: Vec<pl::AccountIn<'_>> = accounts
                .iter()
                .zip(&views)
                .map(|(a, (limits, lock))| pl::AccountIn {
                    id: &a.id.0,
                    name: &a.name,
                    badge: a.badge,
                    in_force: limits.as_ref().map(|l| &l.guardrails_in_force),
                    pending: limits.as_ref().and_then(|l| l.guardrails_pending.as_ref()),
                    lock: lock.clone(),
                })
                .collect();
            pl::guardrail_items(&rows)
        }
    }
}

/// Dragging a pane by its header (out of the window pops it out).
struct PaneDrag {
    id: PaneId,
    start: Point<Pixels>,
    now: Point<Pixels>,
    active: bool,
}

pub struct WindowView {
    tabs: Vec<Tab>,
    active: usize,
    theme: Theme,
    focus: FocusHandle,
    /// This window's id: its handle must never be read while this view updates.
    window_id: gpui::WindowId,
    /// Visible on screen (not minimised); always true without visibility tracking.
    window_visible: bool,
    window_active: bool,
    /// Last known screen bounds (for deciding where a dragged tab lands).
    screen: Rect,
    split_drag: Option<crate::layout::Divider>,
    tab_drag: Option<TabDrag>,
    /// A trade to open in the journal (a click on a chart's trade marker).
    open_trade: Option<String>,
    /// How far the tab strip is scrolled (logical px; `tabstrip::Strip`).
    tab_scroll: f32,
    /// A tab was just closed with its ×: the × that slides under the pointer takes no press
    /// until the pointer leaves the tab bar (`tabstate::CloseGuard`).
    close_guard: tabstate::CloseGuard,
    pane_drag: Option<PaneDrag>,
    /// The pane and tab under the pointer, from geometry on mouse move: only they get hover
    /// controls, so a frame doesn't build (and lay out) controls for every pane.
    hover_pane: Option<PaneId>,
    /// Screenshots (`--hover-header`): the hovered pane is fixed, not the pointer's.
    hover_pinned: bool,
    /// Screenshot: a menu to open once its pane can show it (`--context-menu`).
    shot_menu: Option<crate::pane_menu::ShotMenu>,
    hover_tab: Option<usize>,
    /// Recording (`crate::recording`), as of this render: the footer keeps REC and its Stop
    /// in view.
    /// A one-second re-render is scheduled (the REC time).
    rec_tick: bool,
    /// The open prompt is registered as this window's popover (`popover::Kind::Prompt`).
    prompt_registered: bool,
    menu: Option<Menu>,
    prompt: Option<Prompt>,
    /// The replay bar, while a replay plays (`crate::replay_bar`).
    replay_bar: Option<Entity<crate::replay_bar::ReplayBar>>,
    _window_subs: Vec<GpuiSubscription>,
}

impl WindowView {
    fn new(tabs: Vec<Tab>, active: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let env = env(cx);
        let mut subs = Vec::new();
        if env.track_visibility {
            subs.push(cx.observe_window_visibility(window, |this, vis, _, cx| {
                this.window_visible = vis.is_visible();
                // A hidden (minimized) window never keeps the microphone open.
                if !this.window_visible {
                    this.voice_cancel(cx);
                }
                this.sync_visibility(cx);
                if this.window_visible {
                    cx.notify();
                }
            }));
        }
        // Screenshots stay active whichever window the OS activated last (a Settings or
        // other window opened beside it), so the focus outline and footer never vary by run.
        let frozen = env.frozen;
        subs.push(
            cx.observe_window_activation(window, move |this, window, cx| {
                this.window_active = frozen || window.is_window_active();
                // A popover left open behind another window closes (`popover`), and a take
                // in its Commands stops listening: a background window never keeps the
                // microphone open.
                if !frozen && !window.is_window_active() {
                    this.voice_cancel(cx);
                    crate::popover::window_deactivated(window.window_handle().window_id(), cx);
                }
                cx.notify();
            }),
        );
        subs.push(crate::settings_view::observe_os_appearance(window, cx));
        subs.push(cx.observe_window_bounds(window, |this, window, cx| {
            this.screen = screen_rect(window);
            // A move to a monitor with another DPI re-renders everything (GPUI refreshes on
            // bounds changes, bypassing view caches); panes work in logical px and snap to the
            // new device pixels on their next paint.
            cx.notify();
        }));
        let mut this = WindowView {
            tabs: Vec::new(),
            active: 0,
            theme: env.theme.get(),
            focus: cx.focus_handle(),
            window_id: window.window_handle().window_id(),
            window_visible: true,
            window_active: true,
            screen: screen_rect(window),
            split_drag: None,
            tab_drag: None,
            open_trade: None,
            tab_scroll: 0.0,
            close_guard: tabstate::CloseGuard::default(),
            pane_drag: None,
            hover_pane: None,
            hover_pinned: false,
            shot_menu: None,
            hover_tab: None,
            rec_tick: false,
            prompt_registered: false,
            menu: None,
            prompt: None,
            replay_bar: None,
            _window_subs: subs,
        };
        if cx.has_global::<crate::replay_bar::Replay>() {
            let theme = this.theme;
            this.replay_bar = Some(cx.new(|cx| {
                crate::replay_bar::ReplayBar::new(theme, cx).expect("the replay global is set")
            }));
        }
        for tab in tabs {
            this.adopt(tab, cx);
        }
        this.active = active.min(this.tabs.len().saturating_sub(1));
        this.sync_visibility(cx);
        if let Some(h) = this.tabs.get(this.active).and_then(|t| t.focused_handle()) {
            h.focus(window, cx);
        } else {
            this.focus.focus(window, cx);
        }
        this
    }

    /// Build a tab from its saved form.
    fn build_tab(doc: &TabDoc, cx: &mut App) -> Tab {
        Self::build_tab_as(doc, &[], cx)
    }

    /// [`WindowView::build_tab`], its panes with the ids they had before (`ids`, in layout
    /// order; new ones past its end): a pane closed from the tab still finds its place.
    fn build_tab_as(doc: &TabDoc, ids: &[PaneId], cx: &mut App) -> Tab {
        let mut had = ids.iter().copied();
        let mut panes = HashMap::new();
        let mut state = HashMap::new();
        let mut pending_windows = Vec::new();
        let mut ids = Vec::new();
        let layout = doc.layout.map(&mut |p| {
            let id = had.next().unwrap_or_else(PaneId::next);
            ids.push((id, p.clone()));
            id
        });
        for (id, p) in ids {
            if p.state != PaneState::Shown {
                state.insert(id, p.state);
            }
            if p.state == PaneState::Detached {
                pending_windows.push((id, p.window.clone()));
            }
            panes.insert(
                id,
                PaneSlot {
                    handle: make_pane(&p, cx),
                    _subs: Vec::new(),
                },
            );
        }
        let mut tab = Tab {
            layout,
            panes,
            state,
            focused: PaneId(0),
            pending_windows,
            name: tabstate::saved_name(doc.name.as_deref()),
            pinned: doc.pinned,
        };
        let order = tab.order();
        let want = order[doc.focused.min(order.len() - 1)];
        // Focus is on a shown pane (`WorkspaceDoc::normalise` keeps one shown).
        tab.focused = order
            .iter()
            .copied()
            .find(|id| *id == want && tab.is_shown(id))
            .or_else(|| order.iter().copied().find(|id| tab.is_shown(id)))
            .unwrap_or(want);
        tab
    }

    /// Take ownership of a tab (new, or moved from another window): subscribe to its panes.
    fn adopt(&mut self, tab: Tab, cx: &mut Context<Self>) {
        let i = self.tabs.len();
        self.adopt_at(i, tab, cx);
    }

    fn adopt_at(&mut self, i: usize, mut tab: Tab, cx: &mut Context<Self>) {
        for (id, slot) in tab.panes.iter_mut() {
            slot._subs = self.subscribe(*id, &slot.handle, cx);
        }
        let pending: Vec<_> = std::mem::take(&mut tab.pending_windows)
            .into_iter()
            .filter_map(|(id, p)| tab.handle(id).cloned().map(|h| (id, h, p)))
            .collect();
        self.tabs.insert(i.min(self.tabs.len()), tab);
        if !pending.is_empty() {
            cx.defer(move |cx| {
                for (id, h, p) in pending {
                    if let Err(e) = pane_window::open(id, h, p.as_ref(), cx) {
                        cx.global_mut::<Workspace>()
                            .add_report(format!("couldn't open a pane window: {e:#}"));
                    }
                }
            });
        }
    }

    /// A chart's exit from a position handle: sent only when a DOM linked to that chart, on the
    /// same account and contract, has trading enabled (a chart shows no switch of its own).
    fn chart_exit(
        &mut self,
        _id: PaneId,
        chart: gpui::Entity<crate::chart_view::ChartView>,
        ev: &crate::chart_view::ChartOrder,
        cx: &mut Context<Self>,
    ) {
        let seen = dom_switches(cx, Some((self.window_id, &self.tabs)));
        let ok = crate::chart_trade::linked_dom_enabled(
            ev.link,
            &ev.account,
            ev.contract,
            seen.iter().map(|(l, a, k, on)| (*l, a.as_ref(), *k, *on)),
        );
        match crate::trading::Trading::try_global(cx) {
            Some(t) if ok => {
                // A broker account on another source's prices: price sanity (`cross_source`).
                let check = crate::trade_bar::pane_check(chart.read(cx), cx);
                let (id, outcome) = t.submit_checked(
                    lines_trading::Source::Chart,
                    ev.issued,
                    ev.command.clone(),
                    Some(check),
                );
                // Held for its second press (CONFIRM) or refused before it was sent (DENIED):
                // the chart says so, and what was pressed can be pressed again.
                if outcome != crate::trading::SubmitOutcome::Sent {
                    chart.update(cx, |c, cx| c.order_held(&outcome, ev, cx));
                    return;
                }
                // A group order: the chart says how it went for each member.
                if let Some(act) = crate::trade_bar::group_act(&ev.command) {
                    chart.update(cx, |c, cx| {
                        crate::trade_bar::TradePane::trade(c).group_sent(id, act);
                        cx.notify();
                    });
                }
                if ev.staged {
                    // Sent: a later refusal of another chart order never brings it back.
                    chart.update(cx, |c, _| c.ct.place_sent());
                }
                if let Some((order, price, qty)) = ev.resize {
                    chart.update(cx, |c, cx| {
                        c.track_resize(order, price, qty, id);
                        cx.notify();
                    });
                }
            }
            _ => chart.update(cx, |c, cx| c.exit_refused(ev.refused, ev.staged, cx)),
        }
    }

    fn subscribe(
        &self,
        id: PaneId,
        handle: &PaneHandle,
        cx: &mut Context<Self>,
    ) -> Vec<GpuiSubscription> {
        let feed_changed =
            move |this: &mut WindowView, ev: &FeedChanged, cx: &mut Context<Self>| {
                this.forward_feed(id, ev, cx)
            };
        match handle {
            PaneHandle::Chart(e) => vec![
                cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                }),
                cx.subscribe(e, move |_, _, ev: &CrosshairTime, cx| {
                    forward_crosshair(id, *ev, cx)
                }),
                cx.subscribe(
                    e,
                    move |this, chart, ev: &crate::chart_view::ChartOrder, cx| {
                        this.chart_exit(id, chart, ev, cx)
                    },
                ),
                // A click on a trade marker: the journal opens on that trade (next render: it
                // needs the window).
                cx.subscribe(
                    e,
                    move |this, _, ev: &crate::chart_view::OpenTradeInJournal, cx| {
                        this.open_trade = Some(ev.0.clone());
                        cx.notify();
                    },
                ),
            ],
            PaneHandle::Dom(e) => vec![
                cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                }),
                cx.subscribe(e, move |this, _, ev: &ColumnMenu, cx| {
                    this.open_column_menu(id, ev.0, cx)
                }),
            ],
            PaneHandle::Tape(e) => vec![
                cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                }),
                cx.subscribe(e, move |this, _, ev: &ColumnMenu, cx| {
                    this.open_column_menu(id, ev.0, cx)
                }),
            ],
            PaneHandle::Journal(e) => vec![
                cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                }),
                cx.subscribe(e, move |this, _, ev: &ColumnMenu, cx| {
                    this.open_column_menu(id, ev.0, cx)
                }),
            ],
            PaneHandle::Chain(e) => {
                vec![cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                })]
            }
            PaneHandle::Strategies(e) => {
                vec![cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                })]
            }
            PaneHandle::Positions(e) => {
                vec![cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                })]
            }
            PaneHandle::Calendar(e) => vec![
                cx.subscribe(e, move |this, _, ev: &FeedChanged, cx| {
                    feed_changed(this, ev, cx)
                }),
                cx.subscribe(e, move |this, _, ev: &ColumnMenu, cx| {
                    this.open_column_menu(id, ev.0, cx)
                }),
            ],
        }
    }

    /// Every pane with its tab index and state (the benchmark's paint report).
    pub fn panes_by_state(&self) -> Vec<(usize, PaneState, PaneHandle)> {
        self.tabs
            .iter()
            .enumerate()
            .flat_map(|(i, t)| {
                t.panes
                    .iter()
                    .map(move |(id, s)| (i, t.state(*id), s.handle.clone()))
            })
            .collect()
    }

    fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    /// Only the shown panes of the active tab of a visible window are visible. Detached panes
    /// belong to their own windows, which set theirs.
    fn sync_visibility(&mut self, cx: &mut App) {
        for (i, tab) in self.tabs.iter().enumerate() {
            let active = self.window_visible && i == self.active;
            for (id, slot) in &tab.panes {
                match tab.state(*id) {
                    PaneState::Detached => {}
                    s => slot.handle.set_visible(active && s.is_shown(), cx),
                }
            }
        }
        self.sync_offers(cx);
    }

    /// Where each tab offers the switch to the source's symbol: on each unavailable pane, or
    /// once for the tab when every pane needs it (`tabstate::switch_offer`).
    fn sync_offers(&mut self, cx: &mut App) {
        for tab in &self.tabs {
            let order = tab.order();
            let flags: Vec<bool> = order
                .iter()
                .map(|id| tab.handle(*id).is_some_and(|h| h.switchable(cx)))
                .collect();
            let per_pane = tabstate::switch_offer(&flags) != tabstate::Offer::Tab;
            for h in tab.handles() {
                h.set_offer(per_pane, cx);
            }
        }
    }

    /// The active tab offers the switch once, for all its panes.
    fn tab_offer(&self, cx: &App) -> Option<(String, String)> {
        let tab = self.tabs.get(self.active)?;
        let order = tab.order();
        let flags: Vec<bool> = order
            .iter()
            .map(|id| tab.handle(*id).is_some_and(|h| h.switchable(cx)))
            .collect();
        if tabstate::switch_offer(&flags) != tabstate::Offer::Tab {
            return None;
        }
        let f = tab.handle(order[0])?.feed(cx);
        Some((f.unavailable?.reason, f.suggest?.label))
    }

    /// Apply state changes to the active tab: visibility, focus, and pane windows for
    /// newly detached or re-attached panes. `None`: where to put a new detached window.
    fn apply_states(
        &mut self,
        changes: tabstate::Changes<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A pane hidden, popped out or shown moves things: its open popover (the symbol
        // picker) must not stay registered while it isn't drawn.
        crate::popover::close_any(cx);
        for (id, s) in changes {
            self.tab_mut().set_state(id, s);
        }
        let tab = self.tab();
        let leaves = tab.leaves(cx);
        let next = tabstate::refocus(&tab.order(), &leaves, tab.focused);
        self.sync_visibility(cx);
        if let Some(f) = next {
            self.focus_pane(f, window, cx);
        }
        cx.notify();
    }

    /// "Start recording": every live feed into the data folder's `recordings/`
    /// (`crate::recording`). Never waits on a feed: each starts at its next connect.
    fn start_recording(&mut self, cx: &mut Context<Self>) {
        let Some(root) = crate::data_dir::root() else {
            return self.refuse("No data folder for recordings (set LINES_DATA_DIR)", cx);
        };
        let stores = Feeds::registry(cx).stores();
        if crate::recording::status(&stores).active() {
            return self.refuse("Already recording", cx);
        }
        let dir = crate::recording::dir(&root);
        match crate::recording::start(&stores, &dir, lines_feed::now_utc().0) {
            0 => self.refuse(
                "Nothing live to record (a replay is a recording already)",
                cx,
            ),
            n => {
                let feeds = if n == 1 { "feed" } else { "feeds" };
                notice(format!("Recording {n} {feeds} to {}", dir.display()), cx);
                cx.notify();
            }
        }
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        let stores = Feeds::registry(cx).stores();
        let r = crate::recording::stop(&stores);
        match r.saved.as_slice() {
            [] if r.cancelled > 0 => {
                notice("Recording canceled before it began".to_owned(), cx);
                cx.notify();
            }
            [] => self.refuse("Not recording", cx),
            [one] => {
                notice(format!("Recording saved: {}", one.display()), cx);
                cx.notify();
            }
            many => {
                let dir = many[0].parent().map(|p| p.display().to_string());
                notice(
                    format!(
                        "{} recordings saved in {}",
                        many.len(),
                        dir.unwrap_or_default()
                    ),
                    cx,
                );
                cx.notify();
            }
        }
    }

    /// Recording: its elapsed time, for the footer's REC item (a red dot, "REC" and the time,
    /// never the dot alone, and Stop one click away). While recording the window re-renders once
    /// a second for the time (render, not paint: the bars and books paint as before).
    fn recording_label(&mut self, cx: &mut Context<Self>) -> Option<String> {
        crate::footer_view::recording_label(self, cx, |v: &mut Self| &mut v.rec_tick)
    }

    /// Report a refused action inline (docs/design.md: errors where they happened). It expires
    /// on its own; the same refusal again replaces it with a count.
    /// A replay bar command from a key, the palette or the bar's Go to.
    fn run_replay(&mut self, rc: crate::commands::ReplayCmd, cx: &mut Context<Self>) {
        if self.replay_bar.is_none() {
            return self.refuse("no replay is playing", cx);
        }
        if rc == crate::commands::ReplayCmd::GoTo {
            self.prompt = Some(Prompt::GoTo {
                text: TextEdit::default(),
                error: None,
            });
            cx.notify();
            return;
        }
        // One bar of the focused chart, else a minute.
        let chart = match self.tabs.get(self.active).and_then(|t| t.focused_handle()) {
            Some(PaneHandle::Chart(c)) => Some(c.read(cx).timeframe()),
            _ => None,
        };
        match crate::replay_bar::run(rc, crate::replay_bar::step_ms(chart), cx) {
            Ok(note) => self.replay_note(note, cx),
            Err(why) => self.refuse(why, cx),
        }
    }

    /// Open the replays list (Open recording…) on `query`, its rows `rows` (a screenshot's
    /// samples) or else the data folder's.
    fn open_replays(&mut self, query: &str, rows: Option<Vec<crate::palette_lists::ReplayRow>>) {
        use crate::palette_lists as pl;
        let sample = rows.is_some();
        let rows = rows.unwrap_or_else(|| {
            crate::data_dir::root()
                .map(|root| pl::scan_replays(&root, &lines_core::display_tz::current()))
                .unwrap_or_default()
        });
        // A screenshot's samples always show the Download days… row (the same on any machine).
        let download = sample || !crate::download_view::sources().is_empty();
        let shown = pl::filter_replays(&rows, query);
        self.prompt = Some(Prompt::Replays {
            query: query.to_owned(),
            rows,
            shown,
            selected: 0,
            download,
            error: None,
        });
    }

    fn replay_note(&mut self, note: Option<String>, cx: &mut Context<Self>) {
        if let Some(bar) = &self.replay_bar {
            bar.update(cx, |b, cx| b.set_note(note, cx));
        }
        cx.notify();
    }

    fn refuse(&mut self, why: &str, cx: &mut Context<Self>) {
        notice(why.to_owned(), cx);
        cx.notify();
    }

    /// Pane `from` switched feed: the rest of its link group follows, in every window.
    fn forward_feed(&mut self, from: PaneId, ev: &FeedChanged, cx: &mut Context<Self>) {
        let Some(link) = self
            .tabs
            .iter()
            .find_map(|t| t.handle(from))
            .cloned()
            .map(|h| h.link(cx))
        else {
            return;
        };
        cx.notify(); // the tab title
        // A pane that switched may no longer need the switch (or the tab banner).
        self.sync_offers(cx);
        let Some(group) = link else { return };
        let feed = ev.0.clone();
        let windows = cx.global::<Workspace>().windows.clone();
        cx.defer(move |cx| {
            for w in windows {
                let _ = w.update(cx, |wv, _, cx| {
                    wv.apply_group_feed(group, from, &feed, cx);
                    wv.sync_offers(cx);
                    cx.notify();
                });
            }
        });
    }

    fn apply_group_feed(&mut self, group: u8, except: PaneId, feed: &PaneFeed, cx: &mut App) {
        for tab in &self.tabs {
            for (id, slot) in &tab.panes {
                if *id != except && slot.handle.link(cx) == Some(group) {
                    slot.handle.set_feed(feed.clone(), cx);
                }
            }
        }
    }

    /// The tab bar's height: shown only with two tabs or more (one tab needs no bar; the
    /// workspace's status lives in the footer either way).
    fn bar_h(&self) -> f32 {
        if self.shows_bar() { tab_bar_h() } else { 0.0 }
    }

    /// The header bar: with two tabs or more.
    fn shows_bar(&self) -> bool {
        tabstate::shows_tab_bar(self.tabs.len())
    }

    fn content_area(&self, window: &Window, cx: &App) -> Rect {
        let vs = window.viewport_size();
        let (w, h) = (f32::from(vs.width), f32::from(vs.height));
        // The footer is always there: its safety zone never hides (docs/design.md §3). It is
        // always one row (`footer_view`), so nothing moves when a notice comes or goes.
        let _ = cx;
        let replay = if self.replay_bar.is_some() {
            crate::replay_bar::bar_h()
        } else {
            0.0
        };
        let foot = footer_h();
        // A connector's logos strip under the footer, only while owed (`crate::attribution`).
        let attribution = crate::attribution::strip_h();
        Rect::new(
            0.0,
            0.0,
            w,
            (h - self.bar_h() - foot - replay - attribution).max(0.0),
        )
    }

    fn focus_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        let tab = self.tab_mut();
        if tab.panes.contains_key(&id) && tab.focused != id {
            tab.focused = id;
            cx.notify();
        }
        if let Some(h) = self.tab().handle(id).cloned() {
            h.focus(window, cx);
            match &h {
                PaneHandle::Dom(e) => {
                    use crate::trade_bar::TradePane as _;
                    crate::econ_ui::set_focused_account(e.read(cx).trade_ref().account.clone())
                }
                PaneHandle::Chart(e) => {
                    use crate::trade_bar::TradePane as _;
                    crate::econ_ui::set_focused_account(e.read(cx).trade_ref().account.clone())
                }
                _ => {}
            }
            if h.kind() == PaneKind::Chart {
                cx.global_mut::<Workspace>().last_chart = Some(id);
            }
        }
    }

    fn activate_tab(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_tab_scrolling(i, true, window, cx);
    }

    /// Activate tab `i`; `scroll_into_view` false for a click on it (the tab under the
    /// pointer never moves at the press: docs/design.md §7).
    fn activate_tab_scrolling(
        &mut self,
        i: usize,
        scroll_into_view: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if i >= self.tabs.len() {
            return;
        }
        // A popover in the tab left behind would stay open unseen and take the next press on an
        // order control in this one (`popover::press_closes_popover`): it closes.
        if i != self.active {
            crate::popover::close_any(cx);
        }
        self.active = i;
        if scroll_into_view {
            let strip = self.tab_strip(f32::from(window.viewport_size().width));
            self.tab_scroll = strip.keep_in_view(self.strip_scroll(&strip), i);
        }
        self.sync_visibility(cx);
        let f = self.tab().focused;
        self.focus_pane(f, window, cx);
        cx.notify();
    }

    /// The strip's scroll as drawn: clamped to the strip (a resize or a zoom change can leave
    /// the stored value past the end), so hover, clicks and drops hit what is drawn.
    fn strip_scroll(&self, strip: &crate::tabstrip::Strip) -> f32 {
        // Right after a × closed a tab, the strip holds still until the pointer leaves the bar.
        if self.close_guard.holding() {
            strip.held(self.tab_scroll)
        } else {
            strip.clamp(self.tab_scroll)
        }
    }

    /// The tab strip's geometry for a window `width` wide (`crate::tabstrip`).
    fn tab_strip(&self, width: f32) -> crate::tabstrip::Strip {
        crate::tabstrip::Strip::new(
            width,
            tab_x0(),
            tab_w(),
            crate::zoom::f(TAB_CONTROL_100),
            crate::zoom::f(TAB_CONTROL_100),
            self.tabs.len(),
        )
    }

    /// Close every tab but `keep` and the pinned ones (`tabstate::close_others`): up to
    /// [`CLOSE_AT_ONCE`]; past that it says so and closes nothing.
    fn close_other_tabs(&mut self, keep: usize, window: &mut Window, cx: &mut Context<Self>) {
        let pinned: Vec<bool> = self.tabs.iter().map(|t| t.pinned).collect();
        let close = tabstate::close_others(&pinned, keep);
        if close.is_empty() {
            self.refuse("No other unpinned tabs to close", cx);
            return;
        }
        if close.len() > CLOSE_AT_ONCE {
            self.refuse(
                &format!(
                    "Close other tabs would close {} tabs; it closes {CLOSE_AT_ONCE} at most: close some first",
                    close.len()
                ),
                cx,
            );
            return;
        }
        // The kept tab moves left by the tabs closed before it, and is active.
        let kept = tabstate::kept_after(keep, &close);
        for i in close {
            self.close_tab(i, window, cx);
        }
        self.activate_tab(kept, window, cx);
    }

    // ---- commands -------------------------------------------------------------------------

    /// A switch in the open menu: it runs, and the menu stays open on rows read again (after
    /// whatever the command put off until this window is free). A command that opened something
    /// of its own keeps the window.
    fn run_switch(&mut self, cmd: Command, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return self.run(cmd, window, cx);
        };
        // Off the popovers' slot meanwhile: a command that closes every popover (a pane shown
        // or hidden) closes it only after this returns.
        crate::popover::closed(cx, crate::popover::Kind::Menu);
        self.run(cmd, window, cx);
        if self.menu.is_some() || self.prompt.is_some() || self.tabs.is_empty() {
            return;
        }
        self.show_menu(menu, cx);
        let me = cx.entity();
        cx.defer(move |cx| me.update(cx, |v, cx| v.refresh_menu(cx)));
    }

    /// The open menu's rows as things are now (`menu::Source`); one whose pane has gone closes.
    fn refresh_menu(&mut self, cx: &mut Context<Self>) {
        use crate::menu::Source;
        let Some(source) = self.menu.as_ref().map(|m| m.source.clone()) else {
            return;
        };
        let items = match source {
            Source::Fixed => return,
            Source::Pane(id) => {
                let tab = self.tabs.get(self.active).filter(|t| t.focused == id);
                tab.and_then(|t| t.focused_handle().cloned())
                    .map(|h| crate::pane_menu::items(&self.focused_menu_state(&h, None, cx)))
            }
            Source::Tab => Some(self.tab_menu_items(cx)),
            Source::Columns(id) => self
                .tabs
                .iter()
                .find_map(|t| t.handle(id))
                .and_then(|h| column_items(h, cx)),
            Source::Footer(folded) => Some(footer_menu_items(folded, cx)),
            Source::Object(o) => {
                let tab = self.tabs.get(self.active);
                let h = tab.and_then(|t| t.focused_handle().cloned());
                Some(crate::pane_menu::object_items(&object_now(
                    o,
                    h.as_ref(),
                    cx,
                )))
            }
        };
        match (items, self.menu.as_mut()) {
            (Some(items), Some(menu)) => menu.set_items(items),
            _ => self.menu = None,
        }
        cx.notify();
    }

    fn run(&mut self, cmd: Command, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        if self.tabs.is_empty() {
            return;
        }
        match cmd {
            Command::Focus(dir) => self.move_focus(dir, window, cx),
            Command::Split(axis) => self.split(axis, window, cx),
            Command::ClosePane => self.close_pane(window, cx),
            Command::SetKind(kind) => self.set_kind(kind, window, cx),
            Command::ChangeSymbol => {
                let h = self.tab().focused_handle().cloned();
                if !h.is_some_and(|h| h.change_symbol(window, cx)) {
                    self.refuse(
                        "Change symbol acts on a chart, DOM, time & sales or option chain: focus one first",
                        cx,
                    );
                }
            }
            Command::CycleLink => {
                let h = self.tab().focused_handle().cloned();
                if let Some(h) = h {
                    let l = next_link(h.link(cx));
                    self.set_link(l, window.window_handle().window_id(), cx);
                }
            }
            Command::SetLink(l) => self.set_link(l, window.window_handle().window_id(), cx),
            Command::Preset(p) => self.apply_preset(p, window, cx),
            Command::NewTab => {
                let tab = self.fresh_tab(None, cx);
                self.adopt(tab, cx);
                let i = self.tabs.len() - 1;
                self.activate_tab(i, window, cx);
            }
            Command::OpenJournal => self.open_panel(PaneKind::Journal, window, cx),
            Command::OpenChain => self.open_panel(PaneKind::Chain, window, cx),
            Command::OpenPositions => self.open_panel(PaneKind::Positions, window, cx),
            Command::PositionsShow(list) => {
                // The focused positions pane (its menu's Show ›, or the palette over it).
                if let Some(PaneHandle::Positions(p)) = self.tab().focused_handle().cloned() {
                    p.update(cx, |v, cx| v.set_list(list, cx));
                    return;
                }
                // Else the first one anywhere: a popped-out one switches in its own window;
                // one in a tab is focused (or one opened) as Open positions does.
                let first = |ws: &Self| {
                    ws.tabs.iter().find_map(|t| {
                        t.panes.iter().find_map(|(id, s)| match &s.handle {
                            PaneHandle::Positions(p) => Some((p.clone(), t.state(*id))),
                            _ => None,
                        })
                    })
                };
                if let Some((p, PaneState::Detached)) = first(self) {
                    p.update(cx, |v, cx| v.set_list(list, cx));
                    notice(
                        format!("{}: shown in the positions pane's own window", list.label()),
                        cx,
                    );
                    return;
                }
                self.open_panel(PaneKind::Positions, window, cx);
                if let Some(PaneHandle::Positions(p)) = self.tab().focused_handle().cloned() {
                    p.update(cx, |v, cx| v.set_list(list, cx));
                }
            }
            Command::StartRecording => self.start_recording(cx),
            Command::StopRecording => self.stop_recording(cx),
            Command::ChainChart => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chain(c)) => c.update(cx, |v, cx| v.toggle_chart(cx)),
                _ => self.refuse("The chart acts on the focused option chain", cx),
            },
            Command::ChainPnl => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chain(c)) => c.update(cx, |v, cx| v.toggle_pnl(cx)),
                _ => self.refuse("P&L to close acts on the focused option chain", cx),
            },
            Command::ChainOneClick => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chain(c)) => c.update(cx, |v, cx| v.toggle_one_click(cx)),
                _ => self.refuse("One-click acts on the focused option chain", cx),
            },
            Command::Strategy(StrategyCmd::Open) => {
                self.open_panel(PaneKind::Strategies, window, cx)
            }
            Command::VolumeOverlay(overlay) => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    chart.update(cx, |c, cx| c.place_volume(overlay, cx));
                }
            }
            Command::TradesOnAllCharts(show) => {
                // After this update, so this window's panes are reachable too.
                cx.defer(move |cx| trades_on_all_charts(show, cx));
            }
            Command::ToggleTrades
            | Command::ToggleTradeLines
            | Command::ToggleTradeLabels
            | Command::TradeAccounts(_)
            | Command::TradePeriod(_) => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chart(chart)) => chart.update(cx, |c, cx| {
                    let t = crate::trade_marks::apply(cmd, c.trades_config());
                    c.set_trades(t, cx);
                }),
                _ => self.refuse("focus a chart first", cx),
            },
            Command::Strategy(StrategyCmd::ToggleMarks) => {
                match self.tab().focused_handle().cloned() {
                    Some(PaneHandle::Chart(chart)) => {
                        chart.update(cx, |c, cx| c.toggle_strategy_marks(cx));
                    }
                    _ => self.refuse("focus a chart first", cx),
                }
            }
            Command::Strategy(c) => self.strategy_command(c, window, cx),
            Command::ExportJournal => export_journal(cx),
            Command::JournalEdit
            | Command::JournalAllDates
            | Command::JournalOpenChart
            | Command::JournalGroup(_)
            | Command::JournalFilter(_)
            | Command::JournalWhatIf(_) => {
                let Some(PaneHandle::Journal(j)) = self.tab().focused_handle().cloned() else {
                    self.refuse("focus the journal first (Open journal)", cx);
                    return;
                };
                if let Command::JournalWhatIf(p) = cmd {
                    j.update(cx, |v, cx| journal_what_if(v, p, cx));
                } else if let Command::JournalGroup(g) = cmd {
                    j.update(cx, |v, cx| v.set_group(g, cx));
                } else if let Command::JournalFilter(f) = cmd {
                    if !j.update(cx, |v, cx| journal_filter(v, f, cx)) {
                        self.refuse("that account or group is no longer listed", cx);
                    }
                } else if cmd == Command::JournalAllDates {
                    j.update(cx, |v, cx| v.toggle_all_dates(cx));
                } else if cmd == Command::JournalOpenChart {
                    if let Err(e) = j.update(cx, |v, cx| v.open_selected_chart(cx)) {
                        self.refuse(e, cx);
                    }
                } else if let Err(e) = j.update(cx, |v, cx| v.start_edit(cx)) {
                    self.refuse(e, cx);
                }
            }
            Command::CloseTab => {
                self.close_tab(self.active, window, cx);
            }
            Command::ReopenTab => {
                undo::reopen(self.window_id, cx);
            }
            Command::HidePane => {
                let tab = self.tab();
                match tabstate::hide(&tab.order(), &tab.leaves(cx), tab.focused) {
                    Ok(c) => self.apply_states(c, window, cx),
                    Err(e) => self.refuse(e, cx),
                }
            }
            Command::Toggle(kind) => {
                let tab = self.tab();
                match tabstate::toggle_kind(&tab.order(), &tab.leaves(cx), tab.focused, kind) {
                    Ok(c) => self.apply_states(c, window, cx),
                    Err(e) => self.refuse(e, cx),
                }
            }
            Command::ChartOnly => {
                let tab = self.tab();
                match tabstate::chart_only(&tab.order(), &tab.leaves(cx), tab.focused) {
                    Ok(c) => self.apply_states(c, window, cx),
                    Err(e) => self.refuse(&e, cx),
                }
            }
            Command::ShowHidden => {
                let c = self
                    .tab()
                    .in_state(PaneState::is_hidden)
                    .into_iter()
                    .map(|id| (id, PaneState::Shown))
                    .collect();
                self.apply_states(c, window, cx);
            }
            Command::PopOut => {
                let id = self.tab().focused;
                self.pop_out(id, None, window, cx);
            }
            Command::Reattach => {
                let ids = self.tab().in_state(|s| s == PaneState::Detached);
                if ids.is_empty() {
                    self.refuse("no pane of this tab is popped out", cx);
                }
                for id in ids {
                    self.reattach(id, window, cx);
                }
            }
            Command::ExportDiagnostics => crate::diagnostics::export(window, cx),
            Command::DownloadDays => crate::download_view::open(Default::default(), cx),
            Command::OpenRecording => self.open_replays("", None),
            Command::ReplayStoredDay => self.open_replays("stored day", None),
            Command::CloseReplay => match crate::replay_bar::close(cx) {
                Ok(note) => self.replay_note(note, cx),
                Err(why) => self.refuse(why, cx),
            },
            Command::ShowSourceHere => match self.tab().focused_handle().cloned() {
                Some(h) if h.switchable(cx) => h.show_suggested(cx),
                _ => self.refuse("this pane already shows data", cx),
            },
            Command::ShowSourceInTab => {
                let hs: Vec<PaneHandle> = self.tab().handles().cloned().collect();
                let mut any = false;
                for h in hs {
                    if h.switchable(cx) {
                        h.show_suggested(cx);
                        any = true;
                    }
                }
                if !any {
                    self.refuse("every pane here already shows data", cx);
                }
                self.sync_offers(cx);
            }
            Command::Columns(c) => {
                if let Some(h) = self.tab().focused_handle().cloned()
                    && let Err(e) = h.column_command(c, cx)
                {
                    self.refuse(e, cx);
                }
            }
            Command::DockBesideChart => self.refuse(
                "dock beside chart works from a popped-out pane's window",
                cx,
            ),
            Command::Palette => {
                let items = commands::palette();
                // A snapshot: what runs from here counts from the next opening, so the order
                // never moves while the palette is open.
                let history = crate::picker_view::settings(cx).palette.clone();
                let shown = palette_rank(&items, "", &history);
                self.prompt = Some(Prompt::Palette {
                    query: String::new(),
                    shown,
                    items,
                    selected: 0,
                    history,
                    recall: Default::default(),
                    order: None,
                    ticket_focused: false,
                    ai: Default::default(),
                    ai_gen: crate::palette_order::next_generation(),
                    error: None,
                    voice: Default::default(),
                });
            }
            Command::VoiceCommands => {
                if !matches!(self.prompt, Some(Prompt::Palette { .. })) {
                    self.run(Command::Palette, window, cx);
                }
                self.voice_toggle(window, cx);
            }
            Command::Guardrails => {
                self.prompt = Some(Prompt::List {
                    kind: ListKind::Guardrails,
                    selected: 0,
                });
            }
            Command::EconCalendar => self.open_panel(PaneKind::Calendar, window, cx),
            Command::NextTab => {
                let i = (self.active + 1) % self.tabs.len();
                self.activate_tab(i, window, cx);
            }
            Command::PrevTab => {
                let i = (self.active + self.tabs.len() - 1) % self.tabs.len();
                self.activate_tab(i, window, cx);
            }
            Command::SelectTab(i) => self.activate_tab(i, window, cx),
            Command::TabToNewWindow => {
                if self.tabs.len() > 1 {
                    let at = self.screen;
                    self.tear_off(self.active, (at.x + 40.0, at.y + 40.0), window, cx);
                }
            }
            Command::ToggleCrosshairSync => {
                let ws = cx.global_mut::<Workspace>();
                ws.crosshair_sync = !ws.crosshair_sync;
                if !ws.crosshair_sync {
                    clear_synced_times(cx);
                }
            }
            Command::ToggleCrosshairSyncPrice => {
                let ws = cx.global_mut::<Workspace>();
                ws.crosshair_sync_price = !ws.crosshair_sync_price;
                // Price sync needs sync: turning it on turns sync on too.
                if ws.crosshair_sync_price {
                    ws.crosshair_sync = true;
                }
                clear_synced_times(cx);
            }
            Command::ToggleMagnet => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    chart.update(cx, |c, cx| c.toggle_magnet(cx));
                }
            }
            Command::ToggleDrawingTools => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    chart.update(cx, |c, cx| c.toggle_drawing_tools(cx));
                }
            }
            Command::ToggleOrderStrip => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    chart.update(cx, |c, cx| c.toggle_order_strip(cx));
                }
            }
            Command::ToggleStudyLabels | Command::ToggleStudies | Command::CleanChart => {
                let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() else {
                    return; // chart commands; other panes have no studies
                };
                let v = chart.read(cx).visibility();
                let v = match cmd {
                    Command::ToggleStudyLabels => StudyVisibility {
                        hide_study_labels: !v.hide_study_labels,
                        ..v
                    },
                    Command::ToggleStudies => StudyVisibility {
                        hide_studies: !v.hide_studies,
                        ..v
                    },
                    _ => v.clean_chart(),
                };
                chart.update(cx, |c, cx| c.set_visibility(v, cx));
            }
            Command::ShowKeys => {
                crate::settings_view::open_section(crate::settings_schema::Section::Keys, cx);
            }
            Command::FooterLink(kind) => {
                let ws = cx.global_mut::<Workspace>();
                match ws.hidden_links.iter().position(|k| *k == kind) {
                    Some(i) => {
                        ws.hidden_links.remove(i);
                    }
                    None => ws.hidden_links.push(kind),
                }
                cx.refresh_windows();
            }
            Command::Studies => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    chart.update(cx, |c, cx| c.toggle_studies_menu(cx));
                }
            }
            Command::SeparateStudies => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chart(chart)) => chart.update(cx, |c, cx| {
                    let on = !c.separate_studies();
                    c.set_separate_studies(on, cx);
                }),
                _ => self.refuse("Studies are on charts: focus a chart first", cx),
            },
            // Per chart: linked charts keep their own timeframes (links share the market).
            Command::Timeframe(tf) => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    chart.update(cx, |c, cx| c.set_timeframe(tf, cx));
                }
            }
            Command::TimeframeMenu => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    chart.update(cx, |c, cx| c.toggle_timeframe_menu(cx));
                }
            }
            Command::TickBarsContinuous => {
                if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() {
                    let (on, ticks, tf) = chart.update(cx, |c, cx| {
                        let on = !c.tick_continuous();
                        c.set_tick_continuous(on, cx);
                        (on, c.on_ticks(), c.timeframe())
                    });
                    // A tick chart shows the mode in its chip; a time chart keeps it for its
                    // next tick timeframe, so say so (else the toggle would change nothing
                    // visible).
                    if !ticks {
                        notice(tick_mode_notice(on, tf), cx);
                    }
                } else {
                    notice("tick bars: focus a chart first".into(), cx);
                }
            }
            // An order tag's menu: that order, on the focused chart (where it was opened).
            Command::Order(o) => {
                // An order row's menu in the positions pane (where it was opened).
                if let Some(PaneHandle::Positions(p)) = self.tab().focused_handle().cloned() {
                    p.update(cx, |v, cx| v.order_command(o, cx));
                } else if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned()
                {
                    // A staged order's Enter and Esc go to the chart: it takes the focus.
                    if matches!(o, crate::commands::OrderCmd::Stage(..)) {
                        let f = chart.read(cx).focus_handle().clone();
                        f.focus(window, cx);
                    }
                    chart.update(cx, |c, cx| c.order_command(o, cx));
                }
            }
            // A legend row's menu: that study, on the focused chart (where it was opened).
            // The footer's Undo (any window's).
            Command::Undo => undo::undo(self.window_id, cx),
            Command::Study(s) => {
                let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() else {
                    return;
                };
                if s == crate::commands::StudyCmd::AddToTab {
                    let Some(copy) = chart.read(cx).study_copy() else {
                        return;
                    };
                    // Charts sharing the source's symbol set already have it (and adding there
                    // would show it on the source too, if it was hidden).
                    let shared = chart.read(cx).shared_product();
                    let charts: Vec<Entity<ChartView>> = self
                        .tab()
                        .handles()
                        .filter_map(|h| match h {
                            PaneHandle::Chart(c)
                                if *c != chart
                                    && !shared.is_some_and(|p| c.read(cx).shares_studies_of(p)) =>
                            {
                                Some(c.clone())
                            }
                            _ => None,
                        })
                        .collect();
                    for c in charts {
                        c.update(cx, |c, cx| c.add_study_copy(&copy, cx));
                    }
                } else {
                    chart.update(cx, |c, cx| c.study_command(s, cx));
                }
            }
            // Drawings are on charts; they belong to the chart's product.
            Command::Draw(d) => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chart(chart)) => {
                    chart.update(cx, |c, cx| c.drawing_command(d, cx))
                }
                _ => self.refuse("Drawings are on charts: focus a chart first", cx),
            },
            // A source's own switches and its types are in the studies menu.
            Command::ToggleLevels | Command::ToggleLevelLabels => {
                let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() else {
                    return; // levels are on charts only
                };
                let mut c = chart.read(cx).levels_config();
                if cmd == Command::ToggleLevels {
                    c.hidden = !c.hidden;
                } else {
                    c.hide_labels = !c.hide_labels;
                }
                chart.update(cx, |v, cx| v.set_levels_config(c, cx));
            }
            Command::LevelLabelPlace(p) => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chart(chart)) => {
                    chart.update(cx, |c, cx| c.set_label_place(p, cx))
                }
                _ => self.refuse("Study labels are on charts: focus a chart first", cx),
            },
            Command::ProfileLabel(part) => match self.tab().focused_handle().cloned() {
                Some(PaneHandle::Chart(chart)) => {
                    chart.update(cx, |c, cx| c.toggle_profile_label(part, cx))
                }
                _ => self.refuse("The volume profile is on charts: focus a chart first", cx),
            },
            Command::TogglePerfStats => {
                let show = !cx.global::<Workspace>().show_perf_stats;
                set_show_perf_stats(show, cx);
            }
            Command::ToggleLatencyHud => {
                let show = !cx.global::<Workspace>().show_latency_hud;
                set_show_latency_hud(show, cx);
            }
            Command::DomVolume(w) => {
                let Some(PaneHandle::Dom(dom)) = self.tab().focused_handle().cloned() else {
                    self.refuse("the volume column is on a DOM: focus one first", cx);
                    return;
                };
                dom.update(cx, |v, cx| v.set_vap_window(w, cx));
                cx.notify();
            }
            Command::DomTrail | Command::DomTrailHalfLife | Command::DomTrailFor(_) => {
                let Some(PaneHandle::Dom(dom)) = self.tab().focused_handle().cloned() else {
                    self.refuse("the price trail is on a DOM: focus one first", cx);
                    return;
                };
                if cmd == Command::DomTrailHalfLife {
                    let ms = dom.update(cx, |v, cx| v.cycle_trail_half_life(cx));
                    notice(
                        format!("trail half-life {:.1} s", f64::from(ms) / 1000.0),
                        cx,
                    );
                    cx.notify();
                } else if let Command::DomTrailFor(ms) = cmd {
                    dom.update(cx, |v, cx| v.set_trail_half_life(ms, cx));
                } else {
                    dom.update(cx, |v, cx| v.toggle_trail(cx));
                }
            }
            Command::Settings => crate::settings_view::open(None, cx),
            Command::SettingsAt(s) => crate::settings_view::open_section(s, cx),
            Command::Copy(c) => {
                use crate::copy_view::CopyTarget;
                use crate::trade_bar::TradePane;
                let target = match self.tab().focused_handle() {
                    Some(PaneHandle::Dom(d)) => CopyTarget::of(d.read(cx).trade_ref()),
                    Some(PaneHandle::Chart(h)) => CopyTarget::of(h.read(cx).trade_ref()),
                    _ => CopyTarget::All,
                };
                match crate::copy_view::run(c, &target, cx) {
                    Ok(sent) => {
                        notice(sent.text.clone(), cx);
                        crate::copy_view::watch(sent, cx);
                    }
                    Err(e) => self.refuse(&e, cx),
                }
            }
            Command::NewGroup => {
                crate::settings_view::open_groups(crate::groups_view::Start::NewGroup, cx)
            }
            Command::NewPaperAccount => {
                crate::settings_view::open_groups(crate::groups_view::Start::NewAccount, cx)
            }
            Command::Setting(c) => match crate::settings_view::run(c, cx) {
                Ok(Some(text)) => notice(text, cx),
                Ok(None) => {}
                Err(e) => self.refuse(e, cx),
            },
            Command::ZoomIn | Command::ZoomOut | Command::ZoomReset => zoom_command(cmd, cx),
            Command::CyclePnl | Command::SetPnl(_) => {
                let s = cx.global_mut::<crate::picker_view::AppSettings>();
                let m = match cmd {
                    Command::SetPnl(m) => m,
                    _ => s.settings.pnl_display.next(),
                };
                s.set_pnl_display(m);
                cx.notify();
            }
            Command::Trade(tc) => {
                self.focus_for_size(tc, window, cx);
                self.run_trade(tc, false, cx)
            }
            Command::Menu => {
                let area = self.content_area(window, cx);
                let bar = self.bar_h();
                let tab = self.tab();
                let at = tab
                    .layout
                    .index_of(&tab.focused)
                    .and_then(|i| {
                        tab.layout
                            .place_where(area, &|id| tab.is_shown(id), &|id| tab.min_h(id), &|id| {
                                tab.min_w(id)
                            })
                            .into_iter()
                            .find(|p| p.index == i)
                            .map(|p| p.rect)
                    })
                    .map_or(point(crate::zoom::ui(40.0), px(bar + 30.0)), |r| {
                        point(px(r.x + 24.0), px(bar + r.y + 24.0))
                    });
                self.open_menu(at, cx);
            }
            Command::Replay(rc) => self.run_replay(rc, cx),
            Command::RenameTab => {
                let text = self.tab().name.clone().unwrap_or_default();
                self.prompt = Some(Prompt::RenameTab {
                    text: TextEdit::new(text),
                    error: None,
                    tab: self.active,
                });
            }
            Command::TogglePinTab => {
                let tab = self.tab_mut();
                tab.pinned = !tab.pinned;
            }
            Command::CloseOtherTabs => self.close_other_tabs(self.active, window, cx),
            Command::Save => {
                let name = cx.global::<Workspace>().name.clone();
                // A built-in layout, or one never saved, needs a name first.
                if wsdoc::valid_name(&name).is_ok() && named_exists(&name, cx) {
                    cx.defer(move |cx| save_named(&name, cx));
                } else {
                    self.run(Command::SaveAs, window, cx);
                }
            }
            Command::SaveAs => {
                let name = cx.global::<Workspace>().name.clone();
                self.prompt = Some(Prompt::SaveAs {
                    text: TextEdit::new(if wsdoc::valid_name(&name).is_ok() {
                        name
                    } else {
                        String::new()
                    }),
                    error: None,
                    replaces: None,
                });
            }
            Command::RestartToUpdate => {
                if let Err(why) = crate::update::restart_to_update(cx) {
                    notice(why, cx);
                }
            }
            Command::RollBackUpdate => {
                if let Err(why) = crate::update::roll_back(cx) {
                    notice(why, cx);
                }
            }
            Command::ResetPanels => {
                crate::popover::forget_drag();
                crate::picker_view::update_settings(cx, |s| s.panel_places.clear());
            }
            Command::Open => {
                let ws = cx.global::<Workspace>();
                let named = ws
                    .config_dir
                    .as_deref()
                    .map(persist::list_named)
                    .unwrap_or_default();
                let mut items: Vec<OpenRow> = ws.left.iter().cloned().map(OpenRow::Left).collect();
                items.extend(named.into_iter().map(OpenRow::Named));
                items.extend(
                    ["pair", "trading", "1x2", "2x2", "1+2", "chart"]
                        .map(|n| OpenRow::Named(n.to_owned())),
                );
                self.prompt = Some(Prompt::Open {
                    items,
                    selected: 0,
                    error: None,
                });
            }
        }
        cx.notify();
    }

    /// Strategy controls. Stop all runs from any pane (through a strategy panel if one
    /// exists, so a refusal shows there; else straight to the core). Start and Stop act on
    /// the focused panel's selected strategy.
    fn strategy_command(&mut self, c: StrategyCmd, window: &mut Window, cx: &mut Context<Self>) {
        let focused = match self.tab().focused_handle() {
            Some(PaneHandle::Strategies(p)) => Some(p.clone()),
            _ => None,
        };
        let panel = focused.clone().or_else(|| {
            self.tabs.iter().find_map(|t| {
                t.panes.values().find_map(|s| match &s.handle {
                    PaneHandle::Strategies(p) => Some(p.clone()),
                    _ => None,
                })
            })
        });
        let r = match (c, panel, focused) {
            (StrategyCmd::Start | StrategyCmd::Stop, _, None) => {
                Err("focus the strategy panel first (Open strategies)")
            }
            (_, Some(p), _) => p.update(cx, |v, cx| v.run(c, lines_trading::Source::Hotkey, cx)),
            (_, None, _) => match crate::trading::Trading::try_global(cx) {
                Some(t) => {
                    crate::strategy_panel::submit_stop_all(
                        t,
                        c == StrategyCmd::StopAll,
                        lines_trading::Source::Hotkey,
                    );
                    Ok(())
                }
                None => Err("trading isn't running"),
            },
        };
        if let Err(e) = r {
            self.refuse(e, cx);
        }
        let _ = window;
    }

    /// Show the journal or the strategy panel: such a pane of this window (shown again if it
    /// was hidden; a popped-out one is said to be in its own window), else a new tab with one.
    fn open_panel(&mut self, kind: PaneKind, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.tabs.iter().enumerate().find_map(|(i, t)| {
            t.panes
                .iter()
                .find(|(_, s)| s.handle.kind() == kind)
                .map(|(id, _)| (i, *id, t.state(*id)))
        });
        if let Some((i, id, state)) = found {
            if state == PaneState::Detached {
                self.refuse(
                    match kind {
                        PaneKind::Journal => "the journal is popped out: it is in its own window",
                        PaneKind::Chain => {
                            "the option chain is popped out: it is in its own window"
                        }
                        PaneKind::Positions => "positions are popped out: in their own window",
                        PaneKind::Calendar => {
                            "the economic calendar is popped out: it is in its own window"
                        }
                        _ => "the strategy panel is popped out: it is in its own window",
                    },
                    cx,
                );
                return;
            }
            self.activate_tab(i, window, cx);
            if state.is_hidden() {
                self.apply_states(vec![(id, PaneState::Shown)], window, cx);
            }
            self.focus_pane(id, window, cx);
            return;
        }
        // An option chain opens on the focused pane's market, in its link group (the
        // journal and the strategy panel aren't per market).
        let (target, link, source) = match (
            kind,
            self.tabs.get(self.active).and_then(|t| t.focused_handle()),
        ) {
            (PaneKind::Chain, Some(h)) => {
                let f = h.feed(cx);
                (f.target_doc, h.link(cx), f.source_doc)
            }
            // Positions in the focused pane's link group: a row's click shows it there.
            (PaneKind::Positions, Some(h)) => (None, h.link(cx), None),
            _ => (None, None, None),
        };
        let mut pane = PaneDoc::new(kind, link, target);
        pane.source = source;
        let tab = Self::build_tab(
            &TabDoc {
                name: None,
                pinned: false,
                focused: 0,
                layout: Layout::Pane(pane),
            },
            cx,
        );
        self.adopt(tab, cx);
        let i = self.tabs.len() - 1;
        self.activate_tab(i, window, cx);
    }

    /// A fresh trading tab on the focused pane's market, in the first link group no other tab
    /// uses. `replacing`: the tab it replaces (closing a window's last tab), not counted.
    fn fresh_tab(&self, replacing: Option<usize>, cx: &mut App) -> Tab {
        // The focused pane's market, in a link group of its own: the first no other tab of any
        // window uses (`layout::first_free_group`), so a symbol change here never ripples into
        // another tab; none (unlinked) when every group is taken.
        let (target, source) = match self.tabs.get(self.active).and_then(|t| t.focused_handle()) {
            Some(h) => {
                let f = h.feed(cx);
                (f.target_doc, f.source_doc)
            }
            None => (None, None),
        };
        let link = crate::layout::free_group_for_new_tab(&self.groups_in_use(cx), replacing);
        let layout = trading_group(link, &mut |k, l| {
            let mut d = PaneDoc::new(k, l, target.clone());
            d.source = source.clone();
            d
        });
        Self::build_tab(&TabDoc::of(layout), cx)
    }

    /// Every link group a tab of any window uses (this window's tabs, then the others').
    fn groups_in_use(&self, cx: &mut App) -> Vec<Vec<LinkGroup>> {
        // This window's tabs first, by index (so `fresh_tab` can leave one out).
        let mut tabs: Vec<Vec<PaneHandle>> = self
            .tabs
            .iter()
            .map(|t| t.handles().cloned().collect())
            .collect();
        let me = self.window_id;
        for w in cx.global::<Workspace>().windows.clone() {
            if w.window_id() == me {
                continue;
            }
            if let Ok(wv) = w.read(cx) {
                tabs.extend(wv.tabs.iter().map(|t| t.handles().cloned().collect()));
            }
        }
        tabs.iter()
            .map(|hs| hs.iter().map(|h| h.link(cx)).collect())
            .collect()
    }

    /// Put pane `id` of the active tab into its own window, at screen position `at` (default:
    /// where the pane was), keeping its leaf here for re-attaching.
    fn pop_out(
        &mut self,
        id: PaneId,
        at: Option<(f32, f32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.tab();
        if let Err(e) = tabstate::can_detach(&tab.order(), &tab.leaves(cx), id) {
            self.refuse(e, cx);
            return;
        }
        let Some(h) = tab.handle(id).cloned() else {
            return;
        };
        // A staged order never moves windows: discarded, said on the chart.
        if let PaneHandle::Chart(c) = &h {
            c.update(cx, |v, cx| {
                v.discard_staged(crate::chart_trade::DISCARDED_MOVED, cx)
            });
        }
        let area = self.content_area(window, cx);
        let index = tab.layout.index_of(&id);
        let r = tab
            .layout
            .place_where(area, &|p| tab.is_shown(p), &|p| tab.min_h(p), &|p| {
                tab.min_w(p)
            })
            .into_iter()
            .find(|p| Some(p.index) == index)
            .map_or(Rect::new(0.0, 0.0, 360.0, 600.0), |p| p.rect);
        let (x, y) = at.unwrap_or((
            self.screen.x + r.x + 24.0,
            self.screen.y + self.bar_h() + r.y + 24.0,
        ));
        let place = Placement {
            display: None,
            state: WindowState::Windowed,
            x,
            y,
            w: r.w.max(240.0),
            h: r.h.max(200.0),
        };
        self.apply_states(vec![(id, PaneState::Detached)], window, cx);
        cx.defer(move |cx| {
            if let Err(e) = pane_window::open(id, h, Some(&place), cx) {
                cx.global_mut::<Workspace>()
                    .add_report(format!("couldn't open a pane window: {e:#}"));
                reattach_pane(id, cx);
            }
        });
    }

    /// Whether pane `id` lives in one of this window's tabs.
    pub(crate) fn has_pane(&self, id: PaneId) -> bool {
        self.tabs.iter().any(|t| t.panes.contains_key(&id))
    }

    /// A detached pane comes back to its leaf (its previous spot); its window closes.
    pub(crate) fn reattach(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.tabs.iter().position(|t| t.panes.contains_key(&id)) else {
            return;
        };
        self.tabs[i].set_state(id, PaneState::Shown);
        if let Some(PaneHandle::Chart(c)) = self.tabs[i].handle(id).cloned() {
            c.update(cx, |v, cx| {
                v.discard_staged(crate::chart_trade::DISCARDED_MOVED, cx)
            });
        }
        if i == self.active {
            self.sync_visibility(cx);
            self.focus_pane(id, window, cx);
        } else {
            self.sync_visibility(cx);
        }
        cx.defer(move |cx| pane_window::close(id, cx));
        cx.notify();
    }

    fn move_focus(&mut self, dir: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tab();
        let area = self.content_area(window, cx);
        let Some(i) = tab.layout.index_of(&tab.focused) else {
            return;
        };
        if let Some(j) = tab.layout.neighbour_where(
            i,
            dir,
            area,
            &|id| tab.is_shown(id),
            &|id| tab.min_h(id),
            &|id| tab.min_w(id),
        ) {
            let id = *tab.layout.leaves()[j];
            self.focus_pane(id, window, cx);
        }
    }

    fn split(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        let Some(h) = self.tab().focused_handle().cloned() else {
            return;
        };
        // Same kind, symbol, link and view state as the source; the trading switch is not
        // copied (new panes start disabled).
        let mut doc = h.doc(cx);
        doc.trade = doc.trade.take().map(crate::trade_bar::TradeDoc::copied);
        let new_id = PaneId::next();
        let handle = make_pane(&doc, cx);
        let subs = self.subscribe(new_id, &handle, cx);
        let focused = self.tab().focused;
        let tab = self.tab_mut();
        let layout = std::mem::replace(&mut tab.layout, Layout::Pane(focused));
        tab.layout = match layout.split_leaf(&focused, axis, new_id) {
            Ok(l) => l,
            Err((l, _)) => l,
        };
        tab.panes.insert(
            new_id,
            PaneSlot {
                handle,
                _subs: subs,
            },
        );
        self.sync_visibility(cx);
        self.focus_pane(new_id, window, cx);
    }

    /// Close the focused pane; the footer's Undo and Reopen bring it back.
    fn close_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::popover::close_any(cx);
        let tab = self.tab();
        let focused = tab.focused;
        let Some(i) = tab.layout.index_of(&focused) else {
            return;
        };
        let place = tab.layout.place_of(&focused);
        let gone = tab
            .focused_handle()
            .cloned()
            .map(|h| (undo::pane_name(&h, cx), h.doc(cx)));
        let tab = self.tab_mut();
        let layout = std::mem::replace(&mut tab.layout, Layout::Pane(focused));
        match layout.remove_leaf(&focused) {
            Ok(Some(rest)) => {
                tab.layout = rest;
                tab.panes.remove(&focused);
                tab.state.remove(&focused);
                // Never leave a tab with nothing on screen: bring back what was hidden, else
                // what was popped out.
                if tab.in_state(PaneState::is_shown).is_empty() {
                    let hidden = tab.in_state(PaneState::is_hidden);
                    let back = if hidden.is_empty() {
                        tab.in_state(|s| s == PaneState::Detached)
                    } else {
                        hidden
                    };
                    for id in back {
                        tab.set_state(id, PaneState::Shown);
                        cx.defer(move |cx| pane_window::close(id, cx));
                    }
                }
                let shown = tab.in_state(PaneState::is_shown);
                let order = tab.order();
                // The shown pane nearest where the closed one was.
                let next = order[i.min(order.len() - 1)..]
                    .iter()
                    .chain(order[..i.min(order.len())].iter().rev())
                    .find(|id| shown.contains(id))
                    .copied();
                self.sync_visibility(cx);
                if let Some(n) = next {
                    self.focus_pane(n, window, cx);
                }
                if let (Some((name, doc)), Some(place)) = (gone, place) {
                    let doc = Box::new(doc);
                    let id = focused;
                    self.offer_gone(
                        format!("Closed {name}"),
                        undo::Gone::Pane { doc, id, place },
                        cx,
                    );
                }
            }
            Ok(None) => {
                tab.layout = Layout::Pane(focused);
                let n = self.close_tab(self.active, window, cx);
                if let (Some((name, _)), Some(n)) = (gone, n) {
                    let text = format!("Closed {name}");
                    cx.defer(move |cx| undo::offer(text, undo::What::Gone(n), cx));
                }
            }
            Err(l) => tab.layout = l,
        }
    }

    /// Keep `gone` for Reopen, and offer Undo in every footer, this window's too.
    fn offer_gone(&mut self, text: String, gone: undo::Gone, cx: &mut Context<Self>) {
        let at = self.active;
        let n = cx.global_mut::<Workspace>().closed.push(gone, at);
        cx.defer(move |cx| undo::offer(text, undo::What::Gone(n), cx));
    }

    /// Close tab `i` (its number for Undo); Reopen brings it back (so no confirmation). The last tab of
    /// another window closes that window; the last tab of the last window is replaced with a
    /// fresh one, so closing always does something visible.
    fn close_tab(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) -> Option<u64> {
        if i >= self.tabs.len() {
            return None;
        }
        let (doc, ids) = (self.tabs[i].doc(cx), self.tabs[i].order());
        let ws = cx.global_mut::<Workspace>();
        let windows = ws.windows.len();
        let n = ws.closed.push(undo::Gone::Tab(doc, ids), i);
        // Detached panes of the closed tab lose their windows (kept in the closed tab's doc).
        cx.defer(prune_pane_windows);
        // Dropping a tab drops its panes; the registry stops feeds nobody else watches.
        match tabstate::close_tab(self.tabs.len(), windows, self.active, i) {
            tabstate::CloseTab::CloseWindow => window.remove_window(),
            tabstate::CloseTab::ReplaceWithFresh => {
                let fresh = self.fresh_tab(Some(i), cx);
                self.tabs.clear();
                self.adopt(fresh, cx);
                self.activate_tab(0, window, cx);
            }
            tabstate::CloseTab::Remove { active } => {
                self.tabs.remove(i);
                // A × close keeps the strip still (the next tab slides into the slot).
                let scroll = !self.close_guard.holding();
                self.activate_tab_scrolling(active, scroll, window, cx);
            }
        }
        Some(n)
    }

    /// Show as: the focused pane becomes a `kind`; Undo and Reopen bring the old one back.
    fn set_kind(&mut self, kind: PaneKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(h) = self.tab().focused_handle().cloned() else {
            return;
        };
        if h.kind() == kind {
            return;
        }
        let was = undo::pane_name(&h, cx);
        let old = h.doc(cx);
        let mut doc = PaneDoc::new(kind, old.link, old.target.clone());
        doc.source = old.source.clone();
        let id = self.tab().focused;
        let handle = make_pane(&doc, cx);
        let subs = self.subscribe(id, &handle, cx);
        self.tab_mut().panes.insert(
            id,
            PaneSlot {
                handle,
                _subs: subs,
            },
        );
        self.sync_visibility(cx);
        self.focus_pane(id, window, cx);
        let doc = Box::new(old);
        let gone = undo::Gone::Kind { doc, id, now: kind };
        self.offer_gone(undo::kind_text(&was, kind), gone, cx);
    }

    fn set_link(&mut self, link: LinkGroup, my_window: gpui::WindowId, cx: &mut Context<Self>) {
        let me = self.tab().focused;
        self.set_pane_link(me, link, my_window, cx);
    }

    /// Pane `me` (of any tab here, a popped-out one too) joins `link`.
    fn set_pane_link(
        &mut self,
        me: PaneId,
        link: LinkGroup,
        my_window: gpui::WindowId,
        cx: &mut Context<Self>,
    ) {
        let Some(h) = self.tabs.iter().find_map(|t| t.handle(me)).cloned() else {
            return;
        };
        h.set_link(link, cx);
        // Joining a group adopts the group's symbol, so a group always shows one market.
        let Some(g) = link else { return };
        let mut others: Vec<PaneHandle> = self
            .tabs
            .iter()
            .flat_map(|t| t.panes.iter())
            .filter(|(id, _)| **id != me)
            .map(|(_, s)| s.handle.clone())
            .collect();
        for w in cx.global::<Workspace>().windows.clone() {
            // This window's view is being updated right now: its panes are `self.tabs`.
            if w.window_id() == my_window {
                continue;
            }
            if let Ok(wv) = w.read(cx) {
                others.extend(wv.tabs.iter().flat_map(|t| t.handles().cloned()));
            }
        }
        if let Some(f) = others
            .into_iter()
            .find(|o| o.link(cx) == Some(g))
            .map(|o| o.feed(cx))
        {
            h.set_feed(f, cx);
        }
    }

    /// Each link group's market: the target and source of some pane in it, anywhere in the
    /// workspace.
    fn group_targets(&self, my_window: gpui::WindowId, cx: &mut App) -> HashMap<u8, Market> {
        let mut handles: Vec<PaneHandle> = self
            .tabs
            .iter()
            .flat_map(|t| t.handles().cloned())
            .collect();
        for w in cx.global::<Workspace>().windows.clone() {
            if w.window_id() != my_window
                && let Ok(wv) = w.read(cx)
            {
                handles.extend(wv.tabs.iter().flat_map(|t| t.handles().cloned()));
            }
        }
        let mut out = HashMap::new();
        for h in handles {
            if let Some(g) = h.link(cx) {
                out.entry(g).or_insert_with(|| {
                    let f = h.feed(cx);
                    (f.target_doc, f.source_doc)
                });
            }
        }
        out
    }

    fn apply_preset(&mut self, preset: Preset, window: &mut Window, cx: &mut Context<Self>) {
        // Panes join the market their link group already shows; otherwise the focused pane's.
        let focused: Market = match self.tab().focused_handle() {
            Some(h) => {
                let f = h.feed(cx);
                (f.target_doc, f.source_doc)
            }
            None => (None, None),
        };
        let groups = self.group_targets(window.window_handle().window_id(), cx);
        let layout = preset.build(|k, l| {
            let (target, source) = l
                .and_then(|g| groups.get(&g).cloned())
                .unwrap_or_else(|| focused.clone());
            let mut d = PaneDoc::new(k, l, target);
            d.source = source;
            d
        });
        // New panes first (they share the running feeds), then the old ones go.
        let mut tab = Self::build_tab(&TabDoc::of(layout), cx);
        for (id, slot) in tab.panes.iter_mut() {
            slot._subs = self.subscribe(*id, &slot.handle, cx);
        }
        let i = self.active;
        let gone = undo::Gone::Preset {
            tab: self.tabs[i].doc(cx),
            ids: self.tabs[i].order(),
            now: tab.order(),
        };
        // The tab's own name and pin stay: a preset changes its panes, not the tab.
        tab.name = self.tabs[i].name.take();
        tab.pinned = self.tabs[i].pinned;
        self.tabs[i] = tab;
        self.activate_tab(i, window, cx);
        // The old tab's popped-out panes went with it.
        cx.defer(prune_pane_windows);
        let text = format!("Layout changed to {}", preset.label());
        self.offer_gone(text, gone, cx);
    }

    /// Take pane `id` out of its tab (for docking elsewhere); `None` if it is its tab's only
    /// pane.
    fn take_pane(&mut self, id: PaneId) -> Option<PaneSlot> {
        let tab = self.tabs.iter_mut().find(|t| t.panes.contains_key(&id))?;
        if tab.layout.leaf_count() < 2 {
            return None;
        }
        let layout = std::mem::replace(&mut tab.layout, Layout::Pane(id));
        tab.layout = match layout.remove_leaf(&id) {
            Ok(Some(rest)) => rest,
            Ok(None) => unreachable!("two leaves or more"),
            Err(l) => l,
        };
        tab.state.remove(&id);
        tab.panes.remove(&id)
    }

    /// Put `slot` (pane `id`) beside chart `chart`, which keeps [`DOCK_SHARE`] of the width.
    fn insert_beside(
        &mut self,
        chart: PaneId,
        id: PaneId,
        mut slot: PaneSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(i) = self.tabs.iter().position(|t| t.panes.contains_key(&chart)) else {
            return;
        };
        slot._subs = self.subscribe(id, &slot.handle, cx);
        let tab = &mut self.tabs[i];
        let layout = std::mem::replace(&mut tab.layout, Layout::Pane(chart));
        tab.layout = match layout.split_leaf_at(&chart, Axis::Row, id, DOCK_SHARE) {
            Ok(l) => l,
            Err((l, _)) => l,
        };
        tab.panes.insert(id, slot);
        self.activate_tab(i, window, cx);
        self.focus_pane(id, window, cx);
    }

    // ---- tab moves --------------------------------------------------------------------------

    /// Move tab `i` into a new window at screen position `at`.
    fn tear_off(&mut self, i: usize, at: (f32, f32), window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            return;
        }
        let tab = self.tabs.remove(i);
        if self.active >= self.tabs.len() || self.active > i {
            self.active = self.active.saturating_sub(1).min(self.tabs.len() - 1);
        }
        let a = self.active;
        self.activate_tab(a, window, cx);
        let size = (
            self.screen.w.max(640.0) * 0.8,
            self.screen.h.max(480.0) * 0.8,
        );
        let bounds = Bounds {
            origin: point(px(at.0 - tab_w() * 0.5), px(at.1 - 12.0)),
            size: gpui::size(px(size.0), px(size.1)),
        };
        cx.defer(move |cx| {
            if let Err(e) =
                open_window(vec![tab], 0, Some(WindowBounds::Windowed(bounds)), None, cx)
            {
                cx.global_mut::<Workspace>()
                    .add_report(format!("couldn't open a window: {e:#}"));
            }
        });
    }

    /// Move tab `i` into another window.
    fn move_tab_to(
        &mut self,
        i: usize,
        to: WindowHandle<WindowView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.tabs.remove(i);
        let emptied = self.tabs.is_empty();
        if !emptied {
            if self.active >= self.tabs.len() || self.active > i {
                self.active = self.active.saturating_sub(1).min(self.tabs.len() - 1);
            }
            let a = self.active;
            self.activate_tab(a, window, cx);
        }
        cx.defer(move |cx| {
            let _ = to.update(cx, |wv, window, cx| {
                wv.adopt(tab, cx);
                let i = wv.tabs.len() - 1;
                wv.activate_tab(i, window, cx);
                window.activate_window();
            });
        });
        if emptied {
            window.remove_window();
        }
    }

    fn end_tab_drag(&mut self, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.tab_drag.take() else {
            return;
        };
        let d = pos - drag.start;
        if !drag.active && f32::from(d.x).abs() + f32::from(d.y).abs() <= DRAG_START {
            return;
        }
        let own = screen_rect(window);
        let vs = window.viewport_size();
        let own = Rect::new(own.x, own.y, f32::from(vs.width), f32::from(vs.height));
        let bar = Rect::new(own.x, own.y, own.w, tab_bar_h());
        let strip = self.tab_strip(own.w);
        let rights: Vec<f32> = strip
            .rights(self.strip_scroll(&strip))
            .into_iter()
            .map(|r| own.x + r)
            .collect();
        let me = window.window_handle().window_id();
        let others: Vec<(WindowHandle<WindowView>, Rect)> = cx
            .global::<Workspace>()
            .windows
            .iter()
            .filter(|w| w.window_id() != me)
            .filter_map(|w| w.read(cx).ok().map(|wv| (*w, wv.screen)))
            .collect();
        // Inside this window's tab bar a drop is held to the strip (`Strip::drop_x`); beside or
        // above the window the pointer is read as it is (another window, a tear-off).
        let x = strip.drop_x(f32::from(pos.x), f32::from(pos.y), own.w, tab_bar_h());
        let pointer = (own.x + x, own.y + f32::from(pos.y));
        match wsdoc::tab_drop(pointer, own, bar, &rights, &others) {
            TabDrop::Reorder(j) => {
                let j = j.min(self.tabs.len() - 1);
                if j != drag.index {
                    let tab = self.tabs.remove(drag.index);
                    self.tabs.insert(j, tab);
                    self.activate_tab(j, window, cx);
                }
            }
            TabDrop::ToWindow(w) => self.move_tab_to(drag.index, w, window, cx),
            TabDrop::NewWindow { x, y } => self.tear_off(drag.index, (x, y), window, cx),
            TabDrop::Cancel => {}
        }
        cx.notify();
    }

    // ---- menu and prompt --------------------------------------------------------------------

    /// Open a pane, tab or column menu: any other popover closes (`crate::popover`).
    fn show_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = Some(menu);
        // The window's one slot, shared with its prompt (`render`): closing shuts both.
        crate::popover::opened(
            cx,
            crate::popover::Kind::Menu,
            |this: &mut Self, cx| {
                let prompt = this.prompt.take().is_some();
                if this.menu.take().is_some() || prompt {
                    cx.notify();
                }
            },
            |this: &Self| this.menu.is_some() || this.prompt.is_some(),
        );
        cx.notify();
    }

    /// The focused pane's menu (`crate::pane_menu`); after a right click on an order's tag or a
    /// drawing, that object's menu instead. Layout and workspace actions are on the tab's.
    fn open_menu(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(h) = self.tab().focused_handle().cloned() else {
            return;
        };
        let object = match &h {
            PaneHandle::Chart(chart) => chart.update(cx, |c, _| c.take_menu_object()),
            PaneHandle::Positions(p) => p.update(cx, |v, _| v.take_menu_object()),
            _ => None,
        };
        if let Some(o) = object {
            self.show_menu(object_menu(at, o), cx);
            return;
        }
        // The right click's price is taken by this menu: no later one offers orders at it.
        let price = match &h {
            PaneHandle::Chart(chart) => chart.update(cx, |c, _| c.take_menu_price()),
            _ => None,
        };
        let id = self.tab().focused;
        let m = self.focused_menu_state(&h, price, cx);
        self.show_menu(pane_menu(at, id, crate::pane_menu::items(&m), &m), cx);
    }

    /// The focused pane's (`h`'s) state, as its menu shows it; `price`: the right click's, for
    /// its order section.
    fn focused_menu_state(
        &self,
        h: &PaneHandle,
        price: Option<lines_core::Price>,
        cx: &mut Context<Self>,
    ) -> crate::pane_menu::PaneMenu {
        let link = h.link(cx);
        let tab = self.tab();
        let facts = TabFacts {
            leaves: tab.leaves(cx),
            hidden: !tab.in_state(PaneState::is_hidden).is_empty(),
            detached: !tab.in_state(|s| s == PaneState::Detached).is_empty(),
        };
        pane_menu_state(
            h,
            link,
            &facts,
            tab.focused,
            Some((self.window_id, &self.tabs)),
            price,
            cx,
        )
    }
}

/// Pane `id`'s menu with `items`, `m`'s rows. One that can place an order opens with nothing
/// highlighted (design.md §6 rule 5): a stray Enter never sends one. Its order section stays as
/// the right click offered it while a switch changes the rest.
pub(crate) fn pane_menu(
    at: Point<Pixels>,
    id: PaneId,
    items: Vec<crate::menu::MenuItem>,
    m: &crate::pane_menu::PaneMenu,
) -> Menu {
    let orders = m.chart.as_ref().and_then(|c| c.orders.as_ref());
    let mut menu = Menu::new(at, items).from(crate::menu::Source::Pane(id));
    menu.kept = orders.map_or(0, |o| crate::pane_menu::order_items(o).len());
    if crate::pane_menu::places_orders(&menu.items) {
        menu.unselected()
    } else {
        menu
    }
}

/// An object's menu.
pub(crate) fn object_menu(at: Point<Pixels>, o: crate::pane_menu::MenuObject) -> Menu {
    Menu::new(at, crate::pane_menu::object_items(&o))
        .unselected()
        .from(crate::menu::Source::Object(o))
}

/// A menu's object as it is now, after a switch in the menu ran: `h` is its pane.
pub(crate) fn object_now(
    o: crate::pane_menu::MenuObject,
    h: Option<&PaneHandle>,
    cx: &App,
) -> crate::pane_menu::MenuObject {
    use crate::pane_menu::MenuObject;
    match (o, h) {
        (MenuObject::Measure { .. }, _) => {
            let s = crate::picker_view::settings(cx);
            MenuObject::Measure {
                show: s.measure,
                pnl: s.pnl_display,
            }
        }
        (o @ MenuObject::Study { .. }, Some(PaneHandle::Chart(c))) => {
            c.read(cx).menu_study_object().unwrap_or(o)
        }
        (o, _) => o,
    }
}

/// The contract a market pane shows, as its menu names it.
fn pane_symbol(h: &PaneHandle, cx: &App) -> Option<String> {
    if !matches!(
        h.kind(),
        PaneKind::Chart | PaneKind::Dom | PaneKind::Tape | PaneKind::Chain
    ) {
        return None;
    }
    let feed = h.feed(cx);
    if let Some(u) = &feed.unavailable {
        return Some(u.symbol.to_string());
    }
    // Busy this instant: the row without its value.
    Some(feed.store().try_read().map_or_else(String::new, |d| {
        match d.contract_label().filter(|_| h.kind() != PaneKind::Chain) {
            Some(c) => c.to_string(),
            None => d.product.symbol.to_owned(),
        }
    }))
}

/// What a pane's menu reads from its tab.
struct TabFacts {
    leaves: HashMap<PaneId, Leaf>,
    /// The tab has hidden panes, detached panes.
    hidden: bool,
    detached: bool,
}

/// Pane `me`'s (handle `h`, linked to `link`, in a tab with `facts`) state, as its menu shows
/// it. `own`: the window being updated, with its tabs.
fn pane_menu_state(
    h: &PaneHandle,
    link: LinkGroup,
    facts: &TabFacts,
    me: PaneId,
    own: Option<(gpui::WindowId, &[Tab])>,
    price: Option<lines_core::Price>,
    cx: &App,
) -> crate::pane_menu::PaneMenu {
    use crate::pane_menu::{ChartMenu, DomMenu, JournalMenu, PaneMenu, PositionsMenu};
    let kind = h.kind();
    let leaves = &facts.leaves;
    let closed_tabs = !cx.global::<Workspace>().closed.is_empty();
    let switches = dom_switches(cx, own);
    let chart = match h {
        PaneHandle::Chart(chart) => {
            let c = chart.read(cx);
            let orders = c.order_menu(price, chart_trades(c, &switches), cx);
            let v = c.visibility();
            let lc = c.levels_config();
            Some(ChartMenu {
                timeframe: c.timeframe(),
                on_ticks: c.on_ticks(),
                tick_continuous: c.tick_continuous(),
                levels: (!c.level_sources().is_empty()).then_some((
                    !lc.hidden,
                    !lc.hide_labels,
                    lc.label_place,
                )),
                studies_shown: !v.hide_studies,
                separate_studies: c.separate_studies(),
                volume: c.volume_overlay(),
                study_labels_shown: !v.hide_study_labels,
                strategy_marks_shown: !c.strategy_marks_hidden(),
                trades: c.trades_config(),
                clean: v.clean,
                order_strip: c.order_strip(),
                magnet: c.magnet(),
                drawings_shown: !c.drawings_hidden(),
                drawing_tools: c.drawing_tools(),
                drawing_selected: c.drawing_selected(),
                symbol: c.product_symbol().to_string(),
                chart_only: tabstate::is_chart_only(leaves, me),
                orders,
            })
        }
        _ => None,
    };
    let dom = match h {
        PaneHandle::Dom(d) => {
            let tr = d.read(cx).trail();
            Some(DomMenu {
                trail: tr.enabled(),
                half_life_ms: tr.half_life_ms(),
                volume: d.read(cx).vap_window(),
            })
        }
        _ => None,
    };
    let journal = match h {
        PaneHandle::Journal(j) => {
            let v = j.read(cx);
            let shown = v.filter().cloned();
            let (what_if, presets) = v.what_if();
            Some(JournalMenu {
                what_if,
                presets,
                group: v.group(),
                all_dates: v.all_dates(),
                filter: v.filter_label(),
                filters: v
                    .filter_choices(cx)
                    .into_iter()
                    .map(|(f, label)| {
                        let on = f == shown;
                        (label, f.as_ref().map_or(0, |f| f.key()), on)
                    })
                    .collect(),
            })
        }
        _ => None,
    };
    let positions = match h {
        PaneHandle::Positions(p) => {
            let v = p.read(cx);
            Some(PositionsMenu {
                list: v.list(),
                orders: v.order_count(),
            })
        }
        _ => None,
    };
    PaneMenu {
        kind,
        symbol: pane_symbol(h, cx),
        columns: hideable_columns(h, cx),
        link,
        chart,
        dom,
        journal,
        positions,
        pnl: pnl_mode(cx),
        linked_dom: tabstate::kind_shown(leaves, me, PaneKind::Dom),
        linked_tape: tabstate::kind_shown(leaves, me, PaneKind::Tape),
        hidden_panes: facts.hidden,
        detached_panes: facts.detached,
        closed_tabs,
        recording: {
            let stores = Feeds::registry(cx).stores();
            let on = crate::recording::status(&stores).active();
            (on || stores.iter().any(|s| s.recording.recordable())).then_some(on)
        },
    }
}

impl WindowView {
    /// A DOM's or tape's column menu (right-click on its header row): show or hide each
    /// column (the price column always stays), fit them, reset them. A popped-out pane's opens
    /// in its own window (`pane_window`), never here.
    fn open_column_menu(&mut self, id: PaneId, at: Point<Pixels>, cx: &mut Context<Self>) {
        if self
            .tabs
            .iter()
            .any(|t| t.handle(id).is_some() && t.state(id) == PaneState::Detached)
        {
            return;
        }
        let Some(items) = self
            .tabs
            .iter()
            .find_map(|t| t.handle(id))
            .and_then(|h| column_items(h, cx))
        else {
            return;
        };
        let source = crate::menu::Source::Columns(id);
        self.show_menu(Menu::new(at, items).from(source), cx);
    }

    /// A tab's menu (`pane_menu::tab_items`): tab, layout and workspace actions.
    fn open_tab_menu(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let items = self.tab_menu_items(cx);
        self.show_menu(Menu::new(at, items).from(crate::menu::Source::Tab), cx);
    }

    fn tab_menu_items(&self, cx: &Context<Self>) -> Vec<crate::menu::MenuItem> {
        let ws = cx.global::<Workspace>();
        let others = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, t)| *i != self.active && !t.pinned)
            .count();
        let m = crate::pane_menu::TabMenu {
            tabs: self.tabs.len(),
            pinned: self.tabs.get(self.active).is_some_and(|t| t.pinned),
            closable_others: others,
            closed_tabs: !ws.closed.is_empty(),
            crosshair_sync: ws.crosshair_sync,
            crosshair_sync_price: ws.crosshair_sync_price,
            perf_stats: ws.show_perf_stats,
            latency_hud: ws.show_latency_hud,
        };
        crate::pane_menu::tab_items(&m)
    }

    fn menu_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        match menu.press(&ev.keystroke) {
            MenuKey::Close => self.menu = None,
            // A held key runs nothing: it was pressed to open the submenu, or on another row.
            MenuKey::Run(_) | MenuKey::Switch(_) if ev.is_held => {}
            MenuKey::Run(cmd) => {
                self.menu = None;
                self.run(cmd, window, cx);
            }
            MenuKey::Switch(cmd) => self.run_switch(cmd, window, cx),
            MenuKey::Moved | MenuKey::Ignored => {}
        }
        cx.notify();
    }

    /// Enter in the open prompt (or a click on a row): save, open the selected workspace, run
    /// the selected command.
    fn prompt_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list_now = self.list_now(cx);
        let now = Instant::now();
        match self.prompt.as_mut() {
            Some(Prompt::SaveAs {
                text,
                error,
                replaces,
            }) => match wsdoc::valid_name(text.text()) {
                // Another workspace has the name: the first Enter says so, the next replaces it.
                Ok(name)
                    if name != cx.global::<Workspace>().name
                        && replaces.as_ref() != Some(&name)
                        && named_exists(&name, cx) =>
                {
                    *error = Some(replaces_text(&name));
                    *replaces = Some(name);
                }
                Ok(name) => {
                    self.prompt = None;
                    // After this window's update: a window can't be read during its own.
                    cx.defer(move |cx| save_named(&name, cx));
                }
                Err(e) => *error = Some(e),
            },
            Some(Prompt::RenameTab { text, tab, .. }) => {
                let name = tabstate::tab_name(text.text());
                if let Some(i) = tabstate::rename_target(*tab, self.tabs.len()) {
                    self.tabs[i].name = name;
                }
                self.prompt = None;
            }
            Some(Prompt::Open {
                items,
                selected,
                error,
            }) => {
                let picked = match items.get(*selected) {
                    Some(OpenRow::Left(l)) => Ok((l.doc.clone(), true)),
                    Some(OpenRow::Named(name)) => load_named(name, cx).map(|d| (d, false)),
                    None => return,
                };
                match picked {
                    Ok((doc, left)) => {
                        self.prompt = None;
                        let me = window.window_handle();
                        cx.defer(move |cx| undo::open(doc, left, me, cx));
                    }
                    Err(e) => *error = Some(e),
                }
            }
            Some(Prompt::Palette {
                order: Some(_),
                ticket_focused,
                shown,
                ..
            }) if crate::palette_order::ticket_has_focus(true, *ticket_focused, shown.len()) => {
                self.palette_order(false, cx)
            }
            // Spoken words that just filled the query: the row they rank first is seen before
            // Enter runs it (a spoken "sell market" never runs on an Enter already on its way).
            Some(Prompt::Palette { voice, error, .. }) if voice.settling(now).is_some() => {
                *error = voice.settling(now).map(str::to_owned);
            }
            Some(Prompt::Palette {
                shown,
                selected,
                query,
                ..
            }) => {
                if let Some(cmd) = shown.get(*selected).copied() {
                    let query = std::mem::take(query);
                    self.prompt = None;
                    // Remembered (saved): ranks it first next time, and ↑ recalls the query.
                    crate::picker_view::update_settings(cx, |s| s.palette.record(cmd, &query));
                    self.run(cmd, window, cx);
                }
            }
            Some(Prompt::Replays {
                rows,
                shown,
                selected,
                download,
                error,
                ..
            }) => match shown.get(*selected) {
                Some(&i) => {
                    let path = rows[i].path.clone();
                    match crate::replay_bar::open_in_window(&path) {
                        Ok(()) => self.prompt = None,
                        Err(e) => *error = Some(e),
                    }
                }
                None if *download && *selected == shown.len() => {
                    self.prompt = None;
                    crate::download_view::open(Default::default(), cx);
                }
                None => {}
            },
            Some(Prompt::List { kind, selected }) => {
                use crate::palette_lists::Open;
                let kind = *kind;
                let open = list_items(kind, list_now, cx)
                    .get(*selected)
                    .and_then(crate::palette_lists::Item::open);
                match open {
                    Some(Open::Account(id)) => {
                        self.prompt = None;
                        crate::settings_view::open_account(&id, cx);
                    }
                    None => {}
                }
            }
            // The replay bar's Go to: a time in the display time zone; jumps and pauses there.
            Some(Prompt::GoTo { text, error }) => {
                let now = cx
                    .try_global::<crate::replay_bar::Replay>()
                    .and_then(|r| r.control.clock())
                    .unwrap_or(lines_core::UtcMillis(0));
                let zone = lines_core::display_tz::current();
                match crate::replay_bar::parse_go_to(text.text(), now, &zone) {
                    Ok(at) => {
                        self.prompt = None;
                        let note = crate::replay_bar::seek(at, cx);
                        self.replay_note(note, cx);
                    }
                    Err(e) => *error = Some(e.to_owned()),
                }
            }
            None => {}
        }
    }

    /// The time the palette's lists read: the trading clock on the focused pane's data (the
    /// replay's time in a replay), else the wall's.
    fn list_now(&self, cx: &App) -> lines_core::UtcMillis {
        self.tab()
            .focused_handle()
            .map(|h| h.store(cx))
            .and_then(|st| crate::trading::Trading::try_global(cx)?.now(&st))
            .unwrap_or_else(lines_feed::now_utc)
    }

    /// A click on row `i` of the open list: as Enter on it.
    fn prompt_pick(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        crate::popover::mark_moved_under_pointer();
        match self.prompt.as_mut() {
            // A row clicked runs that row's command, never the ticket.
            Some(Prompt::Palette {
                selected,
                ticket_focused,
                ..
            }) => {
                *selected = i;
                *ticket_focused = false;
            }
            Some(
                Prompt::Open { selected, .. }
                | Prompt::List { selected, .. }
                | Prompt::Replays { selected, .. },
            ) => *selected = i,
            _ => return,
        }
        self.prompt_enter(window, cx);
        cx.notify();
    }

    /// The wheel over the open list: the selection moves `rows` (the list follows it).
    fn prompt_wheel(&mut self, rows: isize, cx: &App) {
        let now = self.list_now(cx);
        let (selected, n) = match self.prompt.as_mut() {
            Some(Prompt::List { kind, selected }) => (selected, list_items(*kind, now, cx).len()),
            Some(Prompt::Open {
                items, selected, ..
            }) => (selected, items.len()),
            // With a ticket the card is a stop before row 0, as for â†‘â†“.
            Some(Prompt::Palette {
                shown,
                selected,
                order,
                ticket_focused,
                ..
            }) => {
                // One line of stops, the card (with a ticket) then the rows; the wheel stops at
                // the ends.
                let card = usize::from(order.is_some());
                let pos = if card == 1 && *ticket_focused {
                    0
                } else {
                    *selected + card
                };
                let last = (shown.len() + card).saturating_sub(1);
                let pos = pos.saturating_add_signed(rows).min(last);
                *ticket_focused = card == 1 && pos == 0;
                *selected = pos.saturating_sub(card);
                return;
            }
            Some(Prompt::Replays {
                shown,
                selected,
                download,
                ..
            }) => (selected, shown.len() + usize::from(*download)),
            _ => return,
        };
        *selected = selected
            .saturating_add_signed(rows)
            .min(n.saturating_sub(1));
    }

    fn prompt_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let key = k.key.as_str();
        if self.voice_key(ev, window, cx) {
            cx.notify();
            return;
        }
        let list_now = self.list_now(cx);
        let (palette, ticket) = match &self.prompt {
            Some(Prompt::Palette { order, .. }) => (true, order.is_some()),
            _ => (false, false),
        };
        match prompt_key_action(k, ev.is_held, palette, ticket) {
            PromptKey::Close => {
                self.prompt = None;
                cx.notify();
                return;
            }
            // A held Enter, Ctrl+Enter or Tab repeating: never a second press (it would confirm
            // a held order or act on a local AI's ticket that just arrived).
            PromptKey::Held => return,
            PromptKey::Send => {
                self.palette_order(true, cx);
                cx.notify();
                return;
            }
            PromptKey::Enter => {
                self.prompt_enter(window, cx);
                cx.notify();
                return;
            }
            // Tab asks the local model about the typed words at once.
            PromptKey::AskAi => {
                self.palette_ask_ai(true, cx);
                cx.notify();
                return;
            }
            PromptKey::Other => {}
        }
        let palette_before = match &self.prompt {
            Some(Prompt::Palette { query, .. }) => Some(query.clone()),
            _ => None,
        };
        match self.prompt.as_mut() {
            Some(Prompt::SaveAs { text, error, .. } | Prompt::RenameTab { text, error, .. }) => {
                if crate::field_clip::edit_key(k, text, MAX_PROMPT_NAME, |_| true, cx)
                    == Edited::Changed
                {
                    *error = None;
                    if let Some(Prompt::SaveAs { replaces, .. }) = self.prompt.as_mut() {
                        *replaces = None;
                    }
                }
            }
            Some(Prompt::List { kind, selected }) => {
                let n = list_items(*kind, list_now, cx).len().max(1);
                if let Some(to) = crate::drop_list::walk(key, *selected, n) {
                    *selected = to;
                }
            }
            Some(Prompt::Replays {
                query,
                rows,
                shown,
                selected,
                download,
                error,
            }) => {
                let before = query.clone();
                let typed = crate::field_clip::key(k, query, usize::MAX, |_| true, cx);
                if !typed {
                    let n = (shown.len() + usize::from(*download)).max(1);
                    match key {
                        "down" | "up" | "pagedown" | "pageup" => {
                            *selected =
                                crate::drop_list::walk(key, *selected, n).unwrap_or(*selected);
                        }
                        "backspace" => {
                            query.pop();
                        }
                        _ => {
                            if let Some(c) = k.key_char.as_deref().filter(|_| {
                                !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform
                            }) {
                                query.push_str(c);
                            }
                        }
                    }
                }
                if *query != before {
                    *shown = crate::palette_lists::filter_replays(rows, query);
                    *selected = 0;
                    *error = None;
                }
            }
            Some(Prompt::Open {
                items, selected, ..
            }) => {
                if let Some(to) = crate::drop_list::walk(key, *selected, items.len()) {
                    *selected = to;
                }
            }
            Some(Prompt::GoTo { text, error }) => {
                if crate::field_clip::edit_key(k, text, MAX_GO_TO, |_| true, cx) == Edited::Changed
                {
                    *error = None;
                }
            }
            Some(Prompt::Palette {
                query,
                items,
                shown,
                selected,
                history,
                recall,
                order,
                ticket_focused,
                ..
            }) => {
                let before = query.clone();
                if crate::field_clip::key(k, query, usize::MAX, |_| true, cx) {
                    if *query != before {
                        recall.edited();
                        *shown = palette_rank(items, query, history);
                        *selected = 0;
                        self.palette_retyped(cx);
                    }
                    cx.notify();
                    return;
                }
                // ↑ on the first row of an empty palette (or of a recalled query) recalls an
                // older query; otherwise ↑↓ move the selection.
                use crate::palette_rank::Up;
                match key {
                    "up" => match recall.up(query, *selected, history) {
                        Up::Recall(q) => {
                            *query = q;
                            *shown = palette_rank(items, query, history);
                            *selected = 0;
                        }
                        Up::Stay => {}
                        Up::Move => crate::palette_order::palette_step(
                            order.is_some(),
                            ticket_focused,
                            selected,
                            shown.len(),
                            false,
                        ),
                    },
                    "down" => crate::palette_order::palette_step(
                        order.is_some(),
                        ticket_focused,
                        selected,
                        shown.len(),
                        true,
                    ),
                    // A page of the rows; from a ticket's card, to the first.
                    "pagedown" | "pageup" => {
                        if std::mem::take(ticket_focused) {
                            *selected = 0;
                        } else {
                            *selected =
                                crate::drop_list::walk(key, *selected, shown.len()).unwrap_or(0);
                        }
                    }
                    "backspace" => {
                        query.pop();
                        recall.edited();
                        *shown = palette_rank(items, query, history);
                        *selected = 0;
                    }
                    _ => {
                        if let Some(c) = k.key_char.as_deref().filter(|_| {
                            !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform
                        }) {
                            query.push_str(c);
                            recall.edited();
                            *shown = palette_rank(items, query, history);
                            *selected = 0;
                        }
                    }
                }
            }
            None => {}
        }
        if let Some(before) = palette_before
            && matches!(&self.prompt, Some(Prompt::Palette { query, .. }) if *query != before)
        {
            self.palette_retyped(cx);
        }
        cx.notify();
    }

    /// Put `text` in the palette's query as if typed (the caret at its end) and read it again:
    /// its ticket card or matching command shows. Nothing is staged, sent or run.
    fn palette_set_query(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(Prompt::Palette {
            query,
            items,
            shown,
            selected,
            history,
            recall,
            ..
        }) = self.prompt.as_mut()
        {
            recall.edited();
            *query = text;
            *shown = palette_rank(items, query, history);
            *selected = 0;
            self.palette_retyped(cx);
        }
    }

    // ---- voice input in Commands (`crate::voice_input`) -------------------------------------

    /// A key for Commands' voice input, before the menu's own: whether voice took it.
    fn voice_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::voice_input::{Phase, Take, VoiceKey, VoiceMode};
        let k = &ev.keystroke;
        let on = crate::picker_view::settings(cx).voice_mode != VoiceMode::Off;
        let Some(Prompt::Palette { query, voice, .. }) = self.prompt.as_ref() else {
            return false;
        };
        // Voice model not installed: Enter (nothing typed) opens Voice settings, as its button.
        if k.key == "enter"
            && !ev.is_held
            && query.is_empty()
            && matches!(voice.phase, Phase::Notice { settings: true, .. })
        {
            self.voice_open_settings(cx);
            return true;
        }
        let action = crate::voice_input::voice_key(
            k,
            ev.is_held,
            on,
            query.is_empty(),
            voice.recording(),
            voice.busy(),
        );
        match action {
            VoiceKey::Pass => return false,
            VoiceKey::Swallow => {}
            VoiceKey::StartPtt => self.voice_start(Take::Ptt, window, cx),
            VoiceKey::Toggle => self.voice_toggle(window, cx),
            VoiceKey::Stop => self.voice_stop(k.modifiers.shift || window.modifiers().shift, cx),
            VoiceKey::Cancel => self.voice_cancel(cx),
        }
        true
    }

    /// Space released: a push-to-talk take stops (the microphone closes at once) and is
    /// transcribed.
    fn on_key_up_capture(
        &mut self,
        ev: &gpui::KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ev.keystroke.key != "space" {
            return;
        }
        let ptt = matches!(&self.prompt, Some(Prompt::Palette { voice, .. })
            if voice.recording() == Some(crate::voice_input::Take::Ptt));
        if ptt {
            self.voice_stop(ev.keystroke.modifiers.shift || window.modifiers().shift, cx);
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// Alt+V, the Mic button, "Commands: voice input": start a tap, or end the one recording.
    fn voice_toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::voice_input::Take;
        let Some(Prompt::Palette { voice, .. }) = self.prompt.as_ref() else {
            return;
        };
        match (voice.recording(), voice.busy()) {
            (Some(Take::Tap), _) => self.voice_stop(window.modifiers().shift, cx),
            (Some(Take::Ptt), _) | (None, true) => {}
            (None, false) => self.voice_start(Take::Tap, window, cx),
        }
        cx.notify();
    }

    /// Start a take: the microphone opens off the UI thread. Voice off, no voice pack or a
    /// refused speech server: Commands says so (with Voice settings) and opens nothing.
    fn voice_start(
        &mut self,
        take: crate::voice_input::Take,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::voice_input::{Phase, Readiness};
        let ready = crate::voice_input::readiness(crate::picker_view::settings(cx));
        let Some(Prompt::Palette { voice, .. }) = self.prompt.as_mut() else {
            return;
        };
        let notice = |text: &str| Phase::Notice {
            text: text.to_owned(),
            settings: true,
        };
        let key = match ready {
            Readiness::Off => {
                voice.phase = notice("Voice input is off");
                return;
            }
            Readiness::NotInstalled => {
                voice.phase = notice(crate::voice_input::NOT_INSTALLED);
                return;
            }
            Readiness::BadUrl(why) => {
                voice.phase = notice(why);
                return;
            }
            Readiness::Ready(key) => key,
        };
        // Screenshots never open a microphone.
        if crate::voice_input::frozen() {
            return;
        }
        let worker = match crate::voice_input::worker(&key) {
            Ok(w) => w,
            Err(e) => {
                voice.phase = Phase::Notice {
                    text: e,
                    settings: false,
                };
                return;
            }
        };
        let (generation, options) = voice.begin(take, worker);
        let rec = voice.recorder().clone();
        // A cancel from here on (Esc, Commands closing) closes the take even if it lands while
        // the microphone opens, before this take has an id to cancel by.
        let since = rec.cancel_generation();
        cx.spawn_in(window, async move |this, cx| {
            let opening = rec.clone();
            let started = cx
                .background_executor()
                .spawn(async move {
                    let id = opening.start(options).map_err(|e| e.to_string())?;
                    if opening.cancelled_since(since) {
                        opening.cancel_through(id);
                        return Err(crate::voice_input::CANCELLED.to_owned());
                    }
                    Ok(id)
                })
                .await;
            let id = started.as_ref().ok().copied();
            let stale = this
                .update_in(cx, |w, window, cx| {
                    w.voice_opened(generation, started, window, cx)
                })
                .unwrap_or(true);
            // Opened for a take that is gone (Commands closed, cancelled): close it now.
            if stale && let Some(id) = id {
                cx.background_executor()
                    .spawn(async move { rec.cancel_through(id) })
                    .detach();
            }
        })
        .detach();
    }

    /// The microphone opened (or didn't) for take `generation`: whether it is stale.
    fn voice_opened(
        &mut self,
        generation: u64,
        started: Result<u64, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::voice_input::Opened;
        let Some(Prompt::Palette { voice, .. }) = self.prompt.as_mut() else {
            return true;
        };
        let opened = voice.opened(generation, started);
        cx.notify();
        match opened {
            Opened::Stale => true,
            Opened::Failed => false,
            Opened::Recording => {
                self.voice_ticker(generation, window, cx);
                false
            }
            Opened::StopNow(raw) => {
                self.voice_stop(raw, cx);
                false
            }
        }
    }

    /// While take `generation` records (and only then): every `LEVEL_TICK` the bars redraw, a
    /// tap's pause or a take that ended by itself stops it, and a live preview is asked for.
    fn voice_ticker(&mut self, generation: u64, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let mut waited = 0u8;
            loop {
                cx.background_executor()
                    .timer(crate::voice_input::LEVEL_TICK)
                    .await;
                let go = this
                    .update_in(cx, |w, window, cx| {
                        w.voice_tick(generation, &mut waited, window, cx)
                    })
                    .unwrap_or(false);
                if !go {
                    break;
                }
            }
        })
        .detach();
    }

    fn voice_tick(
        &mut self,
        generation: u64,
        waited: &mut u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::voice_input::{Phase, Take};
        let Some(Prompt::Palette { voice, .. }) = self.prompt.as_mut() else {
            return false;
        };
        let Phase::Recording { take, .. } = voice.phase else {
            return false;
        };
        if voice.generation != generation {
            return false;
        }
        cx.notify();
        match voice.take_endpoint() {
            Some(lines_voice::EndpointState::NoSpeechTimeout) => {
                voice.no_speech();
                return false;
            }
            Some(_) => {
                self.voice_stop(window.modifiers().shift, cx);
                return false;
            }
            None => {}
        }
        if !voice.recorder().is_recording() {
            // A tap's endpoint follows its end by a moment; a push-to-talk take that filled
            // its 60 s (or lost its microphone) stops as if released.
            *waited += 1;
            if take == Take::Ptt || *waited > 10 {
                self.voice_stop(false, cx);
                return false;
            }
            return true;
        }
        if voice.preview_due() {
            let rec = voice.recorder().clone();
            let worker = voice.worker().cloned();
            cx.spawn(async move |this, cx| {
                let text = cx
                    .background_executor()
                    .spawn(async move {
                        let snap = rec.snapshot(lines_voice::ptt::MIN_PREVIEW_PCM_BYTES)?;
                        if !rec.is_current(snap.id, snap.cancel_generation) {
                            return None;
                        }
                        let pcm = lines_voice::ptt::pcm16_le_to_f32(&snap.pcm);
                        drop(snap);
                        let ticket = worker?.transcribe_async(pcm);
                        ticket.answer.recv().ok()?.result.ok()
                    })
                    .await;
                let _ = this.update(cx, |w, cx| {
                    if let Some(Prompt::Palette { voice, .. }) = w.prompt.as_mut() {
                        voice.previewed(generation, text);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        true
    }

    /// Stop the take (the microphone closes at once) and transcribe it, after cancelling any
    /// preview still queued. `raw` (Shift held): the words as said, only cleaned up.
    fn voice_stop(&mut self, raw: bool, cx: &mut Context<Self>) {
        let Some(Prompt::Palette { voice, .. }) = self.prompt.as_mut() else {
            return;
        };
        let Some(generation) = voice.request_stop(raw) else {
            return;
        };
        let rec = voice.recorder().clone();
        let worker = voice.worker().cloned();
        let failed = worker.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    // No capture: a cancel already took it.
                    let Some(capture) = rec.stop().map_err(|e| e.to_string())? else {
                        return Err(crate::voice_input::CANCELLED.to_owned());
                    };
                    if rec.cancelled_since(capture.cancel_generation) {
                        return Err(crate::voice_input::CANCELLED.to_owned());
                    }
                    let pcm = lines_voice::ptt::pcm16_le_to_f32(&capture.pcm);
                    drop(capture);
                    let worker = worker.ok_or_else(|| "no speech engine".to_owned())?;
                    // Previews still queued or running give way to the take itself.
                    worker.cancel();
                    let ticket = worker.transcribe_async(pcm);
                    let gone = |w: &Option<std::sync::Arc<lines_voice::VoiceWorker>>| {
                        if let Some(w) = w {
                            crate::voice_input::forget_worker(w);
                        }
                    };
                    let Ok(done) = ticket.answer.recv() else {
                        // The worker stopped: the next take starts a new one.
                        gone(&failed);
                        return Err("the speech engine stopped".to_owned());
                    };
                    done.result.map_err(|e| {
                        // A model that didn't load stays broken: the next take loads it again.
                        if matches!(
                            e,
                            lines_voice::VoiceError::Missing(_)
                                | lines_voice::VoiceError::Runtime(_)
                        ) {
                            gone(&failed);
                        }
                        e.to_string()
                    })
                })
                .await;
            let _ = this.update(cx, |w, cx| w.voice_finished(generation, result, raw, cx));
        })
        .detach();
        cx.notify();
    }

    /// Take `generation`'s words arrived: they fill the query, read as typed. Never a stage, a
    /// send or a command: those stay Enter and Ctrl+Enter.
    fn voice_finished(
        &mut self,
        generation: u64,
        result: Result<String, String>,
        raw: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(Prompt::Palette { voice, .. }) = self.prompt.as_mut() else {
            return;
        };
        if let Some(crate::voice_input::Done::Query(q)) = voice.finished(generation, result, raw) {
            self.palette_set_query(q, cx);
            // Spoken words arrived without a key typed: Enter waits until they have been seen
            // (after `palette_set_query`, whose retyping clears both stamps).
            if let Some(Prompt::Palette { order, voice, .. }) = self.prompt.as_mut() {
                let now = Instant::now();
                crate::voice_input::stamp_arrival(order, now);
                voice.delivered(now);
            }
        }
        cx.notify();
    }

    /// Cancel any take in this window's Commands (Esc, the window deactivating or hiding).
    fn voice_cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(Prompt::Palette { voice, .. }) = self.prompt.as_mut()
            && (voice.busy() || matches!(voice.phase, crate::voice_input::Phase::Notice { .. }))
        {
            voice.cancel();
            cx.notify();
        }
    }

    /// Voice settings: Settings › General (its Voice group), Commands closed.
    fn voice_open_settings(&mut self, cx: &mut Context<Self>) {
        self.prompt = None;
        crate::settings_view::open_section(crate::settings_schema::Section::General, cx);
        cx.notify();
    }

    /// The palette's query changed: read it as an order again (`order_intent::parse`), and
    /// ask the local model after a pause when the grammar didn't know a word.
    fn palette_retyped(&mut self, cx: &mut Context<Self>) {
        // The names on the tab's chart (its studies and levels) are words of an order too.
        let refs = self.palette_refs(cx);
        let Some(Prompt::Palette {
            query,
            order,
            ticket_focused,
            ai,
            ai_gen,
            error,
            voice,
            ..
        }) = self.prompt.as_mut()
        else {
            return;
        };
        // New words: a take still listening or transcribing is cancelled (its words would
        // overwrite them), and a voice notice ("No speech detected") no longer applies.
        voice.edited();
        use crate::order_intent::Reflex;
        use crate::palette_order::TypedOrder;
        *ai_gen = crate::palette_order::next_generation();
        *ai = Default::default();
        *error = None;
        *order = match crate::order_intent::parse_on(query, &refs) {
            Reflex::NotOrder => None,
            Reflex::Refused(why) => Some(Box::new(TypedOrder {
                intent: Err(why),
                from_ai: false,
                unclear: false,
                arrived: None,
            })),
            Reflex::Unclear(why) => Some(Box::new(TypedOrder {
                intent: Err(why),
                from_ai: false,
                unclear: true,
                arrived: None,
            })),
            Reflex::Parsed(p) => Some(Box::new(TypedOrder {
                intent: Ok(p),
                from_ai: false,
                unclear: false,
                arrived: None,
            })),
        };
        // A card (re)typed takes the focus; â†“ moves it to the commands.
        *ticket_focused = order.is_some();
        if order.as_ref().is_some_and(|o| o.unclear) {
            self.palette_ask_ai(false, cx);
        }
    }

    /// Ask the local model about the palette's words (`now`: Tab; else after the pause, if
    /// nothing was typed since). Only for words the grammar didn't refuse; never when off.
    fn palette_ask_ai(&mut self, now: bool, cx: &mut Context<Self>) {
        let refs = self.palette_refs(cx);
        let chart = refs.describe(crate::local_ai::MAX_CHART);
        let s = crate::picker_view::settings(cx);
        let Some(cfg) = crate::local_ai::config(
            s.local_ai,
            s.local_ai_url.as_deref(),
            s.local_ai_model.as_deref(),
        ) else {
            return;
        };
        let Some(Prompt::Palette {
            query,
            order,
            ai,
            ai_gen,
            ..
        }) = self.prompt.as_mut()
        else {
            return;
        };
        // A refusal (a negation, a condition, two orders) is final; a parsed order needs no model.
        let refused = order
            .as_ref()
            .is_some_and(|o| !o.unclear && (o.intent.is_err() || !o.from_ai));
        // Tab on a command search asks nothing: only words naming a side may be an order.
        let order_like = order.is_some() || crate::order_intent::mentions_side(query);
        if refused
            || !order_like
            || query.trim().is_empty()
            || *ai == crate::palette_order::AiAsk::Asking
        {
            return;
        }
        // Words that can never be an order never reach the model (the chart's names read
        // first, as the grammar read them: a name holding a refusal word is a name).
        if let Some(why) = crate::order_intent::refusal_on(query, &refs) {
            *order = Some(Box::new(crate::palette_order::TypedOrder {
                intent: Err(why),
                from_ai: false,
                unclear: false,
                arrived: None,
            }));
            return;
        }
        let cfg = match cfg {
            Ok(c) => c,
            Err(e) => {
                *ai = crate::palette_order::AiAsk::Failed(e);
                return;
            }
        };
        // Tab asks at once: a pause's request still waiting is superseded.
        if now {
            *ai_gen = crate::palette_order::next_generation();
        }
        let (asked, text) = (*ai_gen, query.clone());
        if now {
            *ai = crate::palette_order::AiAsk::Asking;
        }
        cx.spawn(async move |this, cx| {
            if !now {
                cx.background_executor()
                    .timer(crate::local_ai::DEBOUNCE)
                    .await;
                let current = this
                    .update(cx, |w, cx| {
                        let Some(Prompt::Palette { ai, ai_gen, .. }) = w.prompt.as_mut() else {
                            return false;
                        };
                        if *ai_gen != asked {
                            return false;
                        }
                        *ai = crate::palette_order::AiAsk::Asking;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    return;
                }
            }
            let answer = cx
                .background_executor()
                .spawn(async move { crate::local_ai::ask(&cfg, &text, &chart) })
                .await;
            let _ = this.update(cx, |w, cx| {
                let Some(Prompt::Palette {
                    order,
                    ticket_focused,
                    ai,
                    ai_gen,
                    error,
                    ..
                }) = w.prompt.as_mut()
                else {
                    return;
                };
                if *ai_gen != asked {
                    return;
                }
                match answer {
                    Ok(p) => {
                        *ai = Default::default();
                        // A fresh ticket: an earlier ticket's refusal no longer applies, and
                        // the new card takes the focus.
                        *error = None;
                        *ticket_focused = true;
                        *order = Some(Box::new(crate::palette_order::TypedOrder {
                            intent: Ok(p),
                            from_ai: true,
                            unclear: false,
                            arrived: Some(Instant::now()),
                        }));
                    }
                    Err(e) => {
                        // Asked by Tab about words that weren't an order: the card says why.
                        if order.is_none() {
                            *ticket_focused = true;
                        }
                        order.get_or_insert_with(|| {
                            Box::new(crate::palette_order::TypedOrder {
                                intent: Err("not an order".to_owned()),
                                from_ai: false,
                                unclear: true,
                                arrived: None,
                            })
                        });
                        *ai = crate::palette_order::AiAsk::Failed(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The prices named on the chart the palette's words are typed against
    /// (`palette_order::typing_refs`).
    fn palette_refs(&self, cx: &App) -> crate::chart_refs::ChartRefs {
        let (focused, panes) = self.tab_panes();
        let target = crate::palette_order::target_pane(focused.as_ref(), &panes);
        crate::palette_order::typing_refs(target.as_ref(), &panes, cx)
    }

    /// The tab's panes, the focused one first.
    fn tab_panes(&self) -> (Option<PaneHandle>, Vec<PaneHandle>) {
        if self.tabs.is_empty() {
            return (None, Vec::new());
        }
        let tab = self.tab();
        (
            tab.focused_handle().cloned(),
            tab.handles().cloned().collect(),
        )
    }

    /// The palette's order ticket: Enter stages it on a chart, Ctrl+Enter (`send`) sends it.
    /// Done, the palette closes with a notice; refused, it stays open and says why.
    fn palette_order(&mut self, send: bool, cx: &mut Context<Self>) {
        let Some(Prompt::Palette {
            order: Some(typed), ..
        }) = self.prompt.as_ref()
        else {
            return;
        };
        let (focused, panes) = self.tab_panes();
        let target = crate::palette_order::target_pane(focused.as_ref(), &panes);
        let settling = crate::palette_order::settling(typed, Instant::now());
        let done = match &typed.intent {
            Err(e) => Err(e.clone()),
            Ok(_) if settling.is_some() => Err(settling.unwrap_or_default().to_owned()),
            Ok(intent) => crate::palette_order::resolve_in(intent, target.as_ref(), &panes, cx)
                .and_then(|t| {
                    if send {
                        let switches = dom_switches(cx, Some((self.window_id, &self.tabs)));
                        crate::palette_order::send(&t, target.as_ref(), &switches, cx)
                    } else {
                        crate::palette_order::stage(&t, target.as_ref(), &panes, cx)
                    }
                }),
        };
        match done {
            Ok(note) => {
                self.prompt = None;
                self.refuse(&note, cx);
            }
            Err(e) => {
                if let Some(Prompt::Palette { error, .. }) = self.prompt.as_mut() {
                    *error = Some(e);
                }
            }
        }
        cx.notify();
    }

    /// A trading command on the focused pane's account and contract (decision 0016). `key`:
    /// from its key, run in the key-down handler (order keys need the DOM's order hotkeys).
    /// A size being typed needs its keys: focus may sit on this window's root.
    fn focus_for_size(
        &mut self,
        tc: crate::commands::TradeCmd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tc == crate::commands::TradeCmd::TypeQty && !self.tabs.is_empty() {
            let id = self.tab().focused;
            self.focus_pane(id, window, cx);
        }
    }

    fn run_trade(&mut self, tc: crate::commands::TradeCmd, key: bool, cx: &mut Context<Self>) {
        let issued = std::time::Instant::now();
        let run = if key {
            crate::trade_bar::run_key::<crate::dom_view::DomView>
        } else {
            crate::trade_bar::run::<crate::dom_view::DomView>
        };
        let run_chart = if key {
            crate::trade_bar::run_key::<crate::chart_view::ChartView>
        } else {
            crate::trade_bar::run::<crate::chart_view::ChartView>
        };
        match self.tab().focused_handle().cloned() {
            Some(PaneHandle::Dom(d)) => {
                d.update(cx, |v, cx| run(v, tc, issued, cx));
            }
            Some(PaneHandle::Chart(c)) if crate::trade_bar::chart_runs(tc) => {
                c.update(cx, |v, cx| run_chart(v, tc, issued, cx));
            }
            Some(PaneHandle::Chart(_)) => {
                self.refuse("arming and orders act on a DOM: focus one first", cx);
            }
            // The chain's exits, as on a DOM: for the underlying's options (their labels say so).
            Some(PaneHandle::Chain(c))
                if matches!(
                    tc,
                    crate::commands::TradeCmd::Flatten | crate::commands::TradeCmd::CancelAll
                ) =>
            {
                let source = if key {
                    lines_trading::Source::Hotkey
                } else {
                    lines_trading::Source::Palette
                };
                let flatten = tc == crate::commands::TradeCmd::Flatten;
                c.update(cx, |v, cx| v.run_exit(flatten, source, cx));
            }
            Some(PaneHandle::Chain(c)) if tc == crate::commands::TradeCmd::NextAccount => {
                c.update(cx, |v, cx| v.next_account(cx));
            }
            _ => self.refuse("trading commands act on the focused DOM or chart", cx),
        }
    }

    // ---- input ------------------------------------------------------------------------------

    fn on_key_capture(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        crate::popover::note_input_window(window.window_handle().window_id());
        // Flatten, Cancel all and Stop all always act: whatever is open (a menu, a prompt, any
        // popover in any pane or window) closes and never takes the key.
        let route = commands::key_route(
            commands::command_for(&ev.keystroke),
            self.menu.is_some(),
            self.prompt.is_some(),
        );
        if let commands::KeyRoute::Emergency(cmd) = route {
            self.menu = None;
            self.prompt = None;
            crate::popover::close_any(cx);
            if !ev.is_held {
                match cmd {
                    Command::Trade(tc) => {
                        self.focus_for_size(tc, window, cx);
                        self.run_trade(tc, true, cx)
                    }
                    _ => self.run(cmd, window, cx),
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if ev.keystroke.key == "escape" {
            if let Some(req) = cx
                .try_global::<crate::agent::AgentRuntime>()
                .and_then(|rt| rt.pending_approval())
            {
                if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>() {
                    rt.decide_approval(req.id, false);
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if let Some(act) = cx
                .try_global::<crate::agent::AgentRuntime>()
                .and_then(|rt| rt.pending_action())
            {
                if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>() {
                    rt.decide_action(act.id, false);
                }
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }
        if route == commands::KeyRoute::Menu {
            self.menu_key(ev, window, cx);
            cx.stop_propagation();
        } else if route == commands::KeyRoute::Prompt {
            self.prompt_key(ev, window, cx);
            cx.stop_propagation();
        } else if let Some(cmd) = commands::command_for(&ev.keystroke) {
            // A pane taking typed text (symbol search, a note) keeps its plain and Alt keys.
            let focused = self.tabs.get(self.active).and_then(|t| t.focused_handle());
            let typing = focused.is_some_and(|h| h.takes_text(cx));
            if let Command::Replay(rc) = cmd {
                let chain = matches!(focused, Some(PaneHandle::Chain(_)));
                let replaying = self.replay_bar.is_some();
                let typing = typing || focused.is_some_and(|h| h.list_open(cx));
                if crate::replay_bar::key_goes_to_pane(rc, replaying, typing, chain) {
                    return;
                }
            }
            if typing && !commands::runs_while_typing(&ev.keystroke, cmd) {
                return;
            }
            // A held key repeats only commands that may repeat: never an order or arming.
            if !ev.is_held || commands::repeats(cmd) {
                match cmd {
                    Command::Trade(tc) => {
                        self.focus_for_size(tc, window, cx);
                        self.run_trade(tc, true, cx)
                    }
                    _ => self.run(cmd, window, cx),
                }
            }
            cx.stop_propagation();
        }
    }

    /// Which pane and tab are under the pointer (window coordinates); redraw on change.
    fn update_hover(&mut self, pos: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let (x, y) = (f32::from(pos.x), f32::from(pos.y));
        let bar = self.bar_h();
        let area = self.content_area(window, cx);
        let strip = self.tab_strip(f32::from(window.viewport_size().width));
        let scroll = self.strip_scroll(&strip);
        let tab = (y < bar).then(|| strip.tab_at(x, scroll)).flatten();
        self.close_guard.pointer(y < bar);
        let pane = self.tabs.get(self.active).and_then(|t| {
            let order = t.order();
            t.layout
                .place_where(area, &|id| t.is_shown(id), &|id| t.min_h(id), &|id| {
                    t.min_w(id)
                })
                .into_iter()
                .find(|p| p.rect.contains(x, y - bar))
                .map(|p| order[p.index])
        });
        if (tab, pane) != (self.hover_tab, self.hover_pane) {
            self.hover_tab = tab;
            self.hover_pane = pane;
            cx.notify();
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.update_hover(ev.position, window, cx);
        if let Some(drag) = self.pane_drag.as_mut() {
            // Released unseen, or the press was the symbol chip's: it opened the picker, and
            // carries no pane away.
            let id = drag.id;
            let picking = !drag.active
                && self
                    .tabs
                    .iter()
                    .find_map(|t| t.handle(id))
                    .is_some_and(|h| h.picker_open(cx));
            if ev.pressed_button != Some(MouseButton::Left) || picking {
                self.pane_drag = None;
                cx.notify();
                return;
            }
            drag.now = ev.position;
            let d = drag.now - drag.start;
            if !drag.active && (f32::from(d.x).abs() + f32::from(d.y).abs()) > DRAG_START {
                drag.active = true;
            }
            if drag.active {
                cx.notify();
            }
            return;
        }
        if let Some(d) = &self.split_drag {
            if ev.pressed_button != Some(MouseButton::Left) {
                self.split_drag = None;
                return;
            }
            let r = d.ratio_at(
                f32::from(ev.position.x),
                f32::from(ev.position.y) - self.bar_h(),
            );
            let path = d.path.clone();
            self.tab_mut().layout.set_ratio(&path, r);
            cx.notify();
            return;
        }
        if let Some(drag) = self.tab_drag.as_mut() {
            if ev.pressed_button != Some(MouseButton::Left) {
                // The release happened where we didn't see it: drop nothing.
                self.tab_drag = None;
                cx.notify();
                return;
            }
            drag.now = ev.position;
            let d = drag.now - drag.start;
            if !drag.active && (f32::from(d.x).abs() + f32::from(d.y).abs()) > DRAG_START {
                drag.active = true;
            }
            if drag.active {
                cx.notify();
            }
        }
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.split_drag = None;
        self.end_tab_drag(ev.position, window, cx);
        self.end_pane_drag(ev.position, window, cx);
    }

    /// A pane dragged by its header and released outside the window pops out right there.
    fn end_pane_drag(&mut self, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.pane_drag.take() else {
            return;
        };
        cx.notify();
        let vs = window.viewport_size();
        let (x, y) = (f32::from(pos.x), f32::from(pos.y));
        let inside = x >= 0.0 && y >= 0.0 && x < f32::from(vs.width) && y < f32::from(vs.height);
        if !drag.active || inside {
            return;
        }
        let at = (self.screen.x + x - 40.0, self.screen.y + y - 12.0);
        self.pop_out(drag.id, Some(at), window, cx);
    }

    // ---- saved form -------------------------------------------------------------------------

    fn doc(&self, window: &Window, cx: &mut App) -> WindowDoc {
        WindowDoc {
            placement: placement(window, cx),
            active_tab: self.active,
            tabs: self.tabs.iter().map(|t| t.doc(cx)).collect(),
        }
    }

    // ---- rendering --------------------------------------------------------------------------

    /// A background tab's state, as words (never color alone): trading on in one of its DOMs,
    /// and a feed of its panes that isn't live (`tabstate::tab_feed_badge`: the badge's word,
    /// and its symbol and state for the tooltip).
    fn tab_alarm(tab: &Tab, cx: &App) -> (bool, Option<(&'static str, String)>) {
        use crate::trade_bar::TradePane;
        let mut on = false;
        let mut feed = None;
        // Armed strategies and live triggers trade too: a background tab with the strategy
        // panel, or a chain on a live trigger's account and underlying, reads ON.
        let safety = &cx.global::<Workspace>().safety;
        for h in tab.handles() {
            match h {
                PaneHandle::Strategies(_) => on |= safety.strategies > 0,
                PaneHandle::Chain(c) => {
                    on |= c
                        .read(cx)
                        .shows_triggers()
                        .is_some_and(|k| safety.trigger_keys.contains(&k));
                }
                _ => {}
            }
        }
        for h in tab.handles() {
            // An unavailable pane's store is a stand-in (`tabstate::tab_feed_badge` gives it no
            // badge: the pane says why).
            let store = match h {
                PaneHandle::Dom(d) => {
                    let v = d.read(cx);
                    on |= v.trade_ref().arming.is_armed();
                    Some((v.trade_store().clone(), v.feed().unavailable.is_some()))
                }
                PaneHandle::Chart(c) => {
                    let v = c.read(cx);
                    Some((v.store().clone(), v.feed().unavailable.is_some()))
                }
                PaneHandle::Tape(t) => {
                    let v = t.read(cx);
                    Some((v.store().clone(), v.feed().unavailable.is_some()))
                }
                PaneHandle::Chain(c) => {
                    let v = c.read(cx);
                    Some((v.store().clone(), v.feed().unavailable.is_some()))
                }
                _ => continue,
            };
            let Some((store, unavailable)) = store else {
                continue;
            };
            if feed.is_some() {
                continue;
            }
            let stale = store.stale_for().is_some();
            // Busy this instant: no word this frame (the UI never waits on a feed).
            if let Some(d) = store.try_read()
                && let Some(badge) = tabstate::tab_feed_badge(unavailable, stale, &d.status)
            {
                let label = d
                    .contract_label()
                    .map(|l| l.as_str().to_owned())
                    .unwrap_or_else(|| d.product.symbol.to_owned());
                feed = Some((badge, format!("{label} {}", badge.to_lowercase())));
            }
        }
        (on, feed)
    }

    /// The tab bar: fixed-width tabs in a strip that scrolls with the wheel when they don't fit
    /// (the active tab kept in view, a ▾ list of every tab); each tab's close slot is always
    /// there (× on the active and hovered tab, a pin on a pinned one), so titles never shift
    /// under the pointer; a background tab says "ON" or "STALE" when one of its DOMs trades or
    /// a feed isn't live (words, with a tooltip).
    fn tab_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let width = f32::from(window.viewport_size().width);
        let strip = self.tab_strip(width);
        let scroll = self.strip_scroll(&strip);
        let hovered = self.hover_tab;
        let mut row = div()
            .relative()
            .left(px(-scroll))
            .h_full()
            .flex()
            .flex_row()
            .items_end();
        for (i, tab) in self.tabs.iter().enumerate() {
            let active = i == self.active;
            let title = tab.title(cx);
            let pinned = tab.pinned;
            // The close slot: always its width. A pinned tab shows its pin there.
            let slot = div()
                .flex_none()
                .size(px(crate::icons::HIT))
                .flex()
                .items_center()
                .justify_center();
            let slot = if pinned {
                slot.child(crate::tooltip::tip_div(
                    div()
                        .id(("tab-pin", i))
                        .child(crate::icons::glyph(crate::icons::Icon::Pin, t.text_dim)),
                    "Pinned: Close others and a middle click skip it",
                    None,
                    &t,
                ))
            } else if active || hovered == Some(i) {
                // Named per tab for assistive technology; the key closes the active tab only.
                slot.child(
                    crate::icons::button(
                        ("tab-close", i),
                        crate::icons::Icon::Close,
                        &format!("Close {title}"),
                        active.then_some(Command::CloseTab),
                        false,
                        &t,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            // The × that slid under the pointer after a close takes no press
                            // until the pointer leaves the tab bar.
                            if this.close_guard.press(i) {
                                this.close_tab(i, window, cx);
                            }
                        }),
                    ),
                )
            } else {
                slot
            };
            let (on, feed) = if active {
                (false, None)
            } else {
                Self::tab_alarm(tab, cx)
            };
            let badge = |id: &'static str, word: &'static str, tip: String| {
                crate::tooltip::tip_div(div().id((id, i)), &tip, None, &t)
                    .flex_none()
                    .px_1()
                    .rounded_sm()
                    .bg(t.warn)
                    .text_color(t.on_warn)
                    .text_size(crate::zoom::ui(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(word)
            };
            row = row.child(
                div()
                    .id(("tab", i))
                    .w(px(tab_w()))
                    .flex_none()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .pl_3()
                    .pr_1()
                    .overflow_hidden()
                    .border_b_2()
                    .border_color(if active {
                        t.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .text_color(if active { t.text_main } else { t.text_dim })
                    .when(active, |d| d.font_weight(FontWeight::SEMIBOLD))
                    .child(div().flex_1().min_w_0().truncate().child(title))
                    .when(on, |d| {
                        d.child(badge(
                            "tab-on",
                            "ON",
                            "Trading is on in a DOM in this tab".to_owned(),
                        ))
                    })
                    .when_some(feed, |d, (word, f)| {
                        d.child(badge("tab-feed", word, format!("Not live: {f}")))
                    })
                    .child(slot)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.activate_tab_scrolling(i, false, window, cx);
                            this.tab_drag = Some(TabDrag {
                                index: i,
                                start: ev.position,
                                now: ev.position,
                                active: false,
                            });
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            // A pinned tab stays.
                            let pinned = this.tabs.get(i).is_some_and(|t| t.pinned);
                            if tabstate::middle_click_closes(pinned) {
                                this.close_tab(i, window, cx);
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.activate_tab_scrolling(i, false, window, cx);
                            this.open_tab_menu(ev.position, cx);
                        }),
                    ),
            );
        }
        // While a tab is dragged over the strip: a 2 px marker where it would land.
        let marker = self.tab_drag.as_ref().filter(|d| d.active).and_then(|d| {
            let x = f32::from(d.now.x);
            (f32::from(d.now.y) < tab_bar_h())
                .then(|| strip.tab_at(x, scroll))
                .flatten()
                .filter(|to| *to != d.index)
                .map(|to| strip.marker_x(d.index, to, scroll))
        });
        let tabs = div()
            .id("tab-strip")
            .relative()
            .flex_none()
            .w(px(strip.room.min(self.tabs.len() as f32 * tab_w())))
            .h_full()
            .overflow_hidden()
            .child(row)
            .on_scroll(
                cx.listener(move |this, ev: &gpui::ScrollEvent, window, cx| {
                    let d = ev.delta.pixel_delta(px(crate::zoom::f(20.0)));
                    // A wheel turn (vertical) or a sideways swipe both move the strip.
                    let delta = -f32::from(if d.y.abs() > d.x.abs() { d.y } else { d.x });
                    let strip = this.tab_strip(f32::from(window.viewport_size().width));
                    let next = strip.wheel(this.strip_scroll(&strip), delta);
                    if next != this.tab_scroll {
                        this.tab_scroll = next;
                        cx.notify();
                    }
                }),
            );
        let control = |id: &'static str, glyph: &'static str| {
            div()
                .id(id)
                .flex_none()
                .w(crate::zoom::ui(TAB_CONTROL_100))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(t.text_dim)
                .hover(|s| s.text_color(t.text_main))
                .child(glyph)
        };
        let more = strip.overflows().then(|| {
            crate::tooltip::tip_div(control("tab-list", "▾"), "All tabs", None, &t).on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_tab_list(ev.position, cx);
                }),
            )
        });
        div()
            .relative()
            .h(px(tab_bar_h()))
            .flex_none()
            .flex()
            .flex_row()
            .items_end()
            .pl(px(tab_x0()))
            .bg(t.panel)
            .border_b_1()
            .border_color(t.axis_line)
            .text_size(crate::zoom::ui(12.0))
            .child(tabs)
            .children(more)
            .child(control("new-tab", "+").on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.run(Command::NewTab, window, cx);
                }),
            ))
            .children(marker.map(|x| {
                div()
                    .absolute()
                    .left(px(x - 1.0))
                    .top_0()
                    .w(px(2.0))
                    .h(px(tab_bar_h()))
                    .bg(t.accent)
            }))
    }

    /// The ▾ list: every tab, the active one checked; a row activates its tab.
    fn open_tab_list(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let items = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let mut row = crate::menu::MenuItem::named(
                    &tab.title(cx),
                    Command::SelectTab(i),
                    i == self.active,
                );
                // Its position, not a key, beyond the ninth tab.
                row.hint = if i < 9 { row.hint } else { String::new() };
                row
            })
            .collect();
        self.show_menu(Menu::new(at, items), cx);
    }

    /// The window footer (`crate::footer_view`): safety items on the left, in a fixed order and
    /// never hidden (shortened, then ellipsized, full words in their tooltips); one quiet line
    /// in the middle; links on the right, folding into ⋯ from the last as the window narrows.
    /// Always one row. A right click opens the menu that shows or hides each link.
    fn footer_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::footer::{self, LinkKind};
        let t = self.theme;
        let recording = self.recording_label(cx);
        // Charts draw their order strip live or dimmed from these (`chart_trade::Switches`).
        let doms = dom_switches(cx, Some((self.window_id, &self.tabs)));
        crate::chart_trade::publish_switches(&doms, cx);
        let (mut input, quiet_trigger) =
            crate::footer_view::input(cx, Some((self.window_id, &self.tabs)), recording);
        let ws = cx.global::<Workspace>();
        // Links: what this tab isn't showing, and where to go (after Undo and positions).
        let links = &mut input.links;
        if let Some(tab) = self.tabs.get(self.active) {
            let mut kinds: Vec<&'static str> = Vec::new();
            for id in tab.in_state(PaneState::is_hidden) {
                if let Some(h) = tab.handle(id) {
                    let l = match h.kind() {
                        PaneKind::Chart => "Chart",
                        PaneKind::Dom => "DOM",
                        PaneKind::Tape => "T&S",
                        PaneKind::Journal => "Journal",
                        PaneKind::Strategies => "Strategy panel",
                        PaneKind::Chain => "Option chain",
                        PaneKind::Positions => "Positions",
                        PaneKind::Calendar => "Calendar",
                    };
                    if !kinds.contains(&l) {
                        kinds.push(l);
                    }
                }
            }
            if !kinds.is_empty() {
                links.push((
                    LinkKind::Hidden,
                    format!("{} hidden: show", kinds.join(", ")),
                    Some(Command::ShowHidden),
                ));
            }
            let detached = tab.in_state(|s| s == PaneState::Detached).len();
            if detached > 0 {
                links.push((
                    LinkKind::PoppedOut,
                    format!("{detached} popped out: re-attach"),
                    Some(Command::Reattach),
                ));
            }
        }
        if ws.crosshair_sync {
            links.push((
                LinkKind::CrosshairSync,
                "Crosshair sync".to_owned(),
                Some(Command::ToggleCrosshairSync),
            ));
        }
        if let Some(text) = quiet_trigger {
            links.push((LinkKind::Triggers, text, None));
        }
        links.push((
            LinkKind::Layout,
            footer::layout_text(&ws.name),
            Some(Command::Open),
        ));
        let hidden = ws.hidden_links.clone();
        links.retain(|(k, _, _)| *k == LinkKind::Undo || !hidden.contains(k));
        crate::footer_view::render(
            input,
            &t,
            window,
            cx,
            crate::footer_view::Hooks {
                run: |this: &mut Self, cmd, window, cx| this.run(cmd, window, cx),
                menu: |this: &mut Self, at, folded, cx| this.open_footer_menu(at, folded, cx),
            },
        )
    }

    /// The footer's menu: the folded links (when from ⋯), then a switch per link kind (shown or
    /// hidden; safety items are never listed: they can't be hidden).
    fn open_footer_menu(
        &mut self,
        at: Point<Pixels>,
        folded: Option<Vec<(String, Option<Command>)>>,
        cx: &mut Context<Self>,
    ) {
        let folded = folded.unwrap_or_default();
        let items = footer_menu_items(folded.clone(), cx);
        let source = crate::menu::Source::Footer(folded);
        self.show_menu(Menu::new(at, items).from(source), cx);
    }

    /// Screenshots: open a prompt (`--prompt`, `docs/architecture.md`).
    #[cfg_attr(not(feature = "screenshot"), allow(dead_code))]
    pub(crate) fn screenshot_prompt(
        &mut self,
        which: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let (kind, query) = which.split_once(':').unwrap_or((which, ""));
        // Commands' voice input (`voice_input`), never a microphone: listening (push-to-talk or
        // a tap, fixed bars and preview), a transcript arriving (`voice:WORDS`, read as the
        // engine's raw words through the same path a take's answer takes), or no voice pack.
        if let Some(voice) = kind.strip_prefix("voice") {
            use crate::voice_input::{PaletteVoice, Phase, Take};
            self.run(Command::Palette, window, cx);
            let fixture = match voice {
                "-listen" => Some(PaletteVoice::fixture(Take::Ptt, 0.8, Some("buy 2 MES at"))),
                "-tap" => Some(PaletteVoice::fixture(Take::Tap, 0.35, None)),
                "-missing" => Some(PaletteVoice::notice(Phase::Notice {
                    text: crate::voice_input::NOT_INSTALLED.to_owned(),
                    settings: true,
                })),
                "" => None,
                _ => {
                    anyhow::bail!("--prompt: voice:WORDS, voice-listen, voice-tap or voice-missing")
                }
            };
            if let Some(Prompt::Palette { voice, .. }) = self.prompt.as_mut() {
                match fixture {
                    Some(f) => **voice = f,
                    None => {
                        if let crate::voice_input::Done::Query(q) =
                            crate::voice_input::outcome(query, false)
                        {
                            self.palette_set_query(q, cx);
                        }
                    }
                }
            }
            cx.notify();
            return Ok(());
        }
        // Open recording…: synthetic rows, never the data folder's (decision 0010).
        if matches!(kind, "recordings" | "replay") {
            self.open_replays(query, Some(crate::palette_lists::sample_replays()));
            cx.notify();
            return Ok(());
        }
        // Something the footer takes back: a preset applied, or another workspace opened.
        if kind == "layout" {
            let p = Preset::from_name(query)
                .ok_or_else(|| anyhow::anyhow!("--prompt layout:NAME: no preset {query:?}"))?;
            self.run(Command::Preset(p), window, cx);
            return Ok(());
        }
        let cmd = match kind {
            "palette" => Command::Palette,
            "open" => Command::Open,
            "save" => Command::SaveAs,
            "guardrails" => Command::Guardrails,
            "calendar" => Command::EconCalendar,
            _ => anyhow::bail!(
                "--prompt: expected palette[:QUERY], open[:NAME], save[:NAME], layout:PRESET, guardrails, calendar or replay[:QUERY]"
            ),
        };
        self.run(cmd, window, cx);
        self.palette_set_query(query.to_owned(), cx);
        // Files are never read here: a layout NAME left without saving, or NAME typed where a
        // workspace has it, as if they were there.
        match self.prompt.as_mut() {
            Some(Prompt::Open { items, .. }) if !query.is_empty() => {
                let (_, _, _, h, m, _) = lines_core::display_tz::current().civil(UtcMillis(0));
                let past = i64::from(h) * 60 + i64::from(m);
                let doc = WorkspaceDoc {
                    name: query.to_owned(),
                    ..WorkspaceDoc::pair()
                };
                // 10:42 in the display zone.
                let at = UtcMillis((1440 + 642 - past) * 60_000);
                items.insert(0, OpenRow::Left(undo::Left { doc, at }));
                items.insert(1, OpenRow::Named(query.to_owned()));
            }
            Some(Prompt::SaveAs {
                text,
                error,
                replaces,
            }) if !query.is_empty() => {
                *text = TextEdit::new(query.to_owned());
                *error = Some(replaces_text(query));
                *replaces = Some(query.to_owned());
            }
            _ => {}
        }
        cx.notify();
        Ok(())
    }

    /// Screenshot: open this menu once its pane can show it (an order's: once the chart has
    /// one).
    #[cfg_attr(not(feature = "screenshot"), allow(dead_code))]
    pub(crate) fn screenshot_menu(
        &mut self,
        m: crate::pane_menu::ShotMenu,
        cx: &mut Context<Self>,
    ) {
        self.shot_menu = Some(m);
        cx.notify();
    }

    /// The screenshot's menu, if its pane can show it now: whether it's done.
    fn open_shot_menu(
        &mut self,
        m: &crate::pane_menu::ShotMenu,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let at = point(px(m.at.0), px(m.at.1));
        if let Some(spec) = &m.study {
            let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() else {
                shot_menu_failed("`study` needs a focused chart");
            };
            let o = chart
                .update(cx, |c, _| c.study_menu_object(spec))
                .unwrap_or_else(|e| shot_menu_failed(&e));
            self.show_menu(object_menu(at, o), cx);
            return true;
        }
        if m.order
            && let Some(PaneHandle::Positions(p)) = self.tab().focused_handle().cloned()
        {
            // The first order row's menu, once the list has one.
            if p.read(cx).list() != crate::wsdoc::PositionsList::Orders {
                shot_menu_failed("`order` on a positions pane needs its Orders list");
            }
            let Some(o) = p.read(cx).first_order_object() else {
                return false;
            };
            self.show_menu(object_menu(at, o), cx);
        } else if m.order {
            let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() else {
                shot_menu_failed("`order` needs a focused chart or positions pane");
            };
            let mode = pnl_mode(cx);
            let Some(o) = chart.read(cx).first_order_object(mode) else {
                return false;
            };
            self.show_menu(object_menu(at, o), cx);
        } else if m.measure {
            let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() else {
                shot_menu_failed("`measure` needs a focused chart");
            };
            if !chart.read(cx).measure_shown() {
                return false;
            }
            let s = crate::picker_view::settings(cx);
            let o = crate::pane_menu::MenuObject::Measure {
                show: s.measure,
                pnl: s.pnl_display,
            };
            self.show_menu(object_menu(at, o), cx);
        } else if m.tab {
            self.open_tab_menu(at, cx);
        } else {
            // A chart's order section, as a right click there gives it.
            if let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned()
                && !chart.update(cx, |c, _| c.set_menu_point(at, window))
            {
                return false;
            }
            self.open_menu(at, cx);
        }
        if let (Some(sub), Some(menu)) = (&m.sub, self.menu.as_mut()) {
            let i = menu.items.iter().position(|i| i.label == *sub);
            if !i.is_some_and(|i| menu.open_sub(i, true)) {
                shot_menu_failed(&format!("no row \"{sub}\" opens a submenu"));
            }
        }
        true
    }

    /// Screenshots (`--legend-hover SPEC`): the focused chart's legend row shows its buttons
    /// as if the pointer were over it.
    #[cfg_attr(not(feature = "screenshot"), allow(dead_code))]
    pub(crate) fn hover_legend_row(
        &mut self,
        spec: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(PaneHandle::Chart(chart)) = self.tab().focused_handle().cloned() else {
            return Err("--legend-hover needs a focused chart".into());
        };
        chart.update(cx, |c, cx| c.pin_legend_hover(spec, cx))
    }

    /// Screenshots (`--hover-header`): show the focused pane's header controls as if the
    /// pointer were over it.
    #[cfg_attr(not(feature = "screenshot"), allow(dead_code))]
    pub(crate) fn hover_focused_pane(&mut self, cx: &mut Context<Self>) {
        self.hover_pane = Some(self.tab().focused);
        self.hover_pinned = true;
        cx.notify();
    }

    fn panes(&self, area: Rect, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = self.theme;
        let tab = self.tab();
        let shown = |id: &PaneId| tab.is_shown(id);
        let mut out = Vec::new();
        let leaves = tab.layout.leaves();
        let min_h = |id: &PaneId| tab.min_h(id);
        let min_w = |id: &PaneId| tab.min_w(id);
        let placed = tab.layout.place_where(area, &shown, &min_h, &min_w);
        let dividers = tab.layout.dividers_where(area, &shown, &min_h, &min_w);
        // Every divider's grab band: a press there resizes, even over a pane header (which a
        // band reaches a few px into); a header drag never starts in one.
        let grabs: std::rc::Rc<[Rect]> = dividers.iter().map(|d| d.handle(GRAB)).collect();
        let hovered = self.hover_pane;
        let bar = self.bar_h();
        for p in &placed {
            let id = *leaves[p.index];
            let Some(h) = tab.handle(id) else { continue };
            let r = p.rect;
            let kind = h.kind();
            let controls = (hovered == Some(id)).then(|| {
                // From `pane::controls` (the gutter headers keep free is sized for them).
                let chart_only =
                    kind == PaneKind::Chart && tabstate::is_chart_only(&tab.leaves(cx), id);
                header_controls(
                    &t,
                    kind,
                    false,
                    chart_only,
                    r.w,
                    |this: &mut Self, cmd, id, at, window, cx| {
                        this.focus_pane(id, window, cx);
                        match (cmd, at) {
                            (Command::Menu, Some(at)) => this.open_menu(at, cx),
                            _ => this.run(cmd, window, cx),
                        }
                    },
                    id,
                    cx,
                )
            });
            out.push(
                div()
                    .absolute()
                    .left(px(r.x))
                    .top(px(r.y))
                    .w(px(r.w))
                    .h(px(r.h))
                    .overflow_hidden()
                    .capture_any_mouse_down(cx.listener({
                        let grabs = grabs.clone();
                        // The header's own row at the zoom (`pane::header_height`).
                        let header_h = crate::zoom::f(crate::pane::header_height(kind));
                        move |this, ev: &MouseDownEvent, window, cx| {
                            // An open menu's backdrop (`crate::popover`) takes presses while
                            // it is open: this pane sees none of them.
                            this.focus_pane(id, window, cx);
                            // The header is a handle: drag it out of the window to pop out
                            // (not from a divider's grab band over it: that press resizes).
                            let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y) - bar);
                            if ev.button == MouseButton::Left
                                && crate::layout::header_drag_starts(r, header_h, x, y, &grabs)
                            {
                                this.pane_drag = Some(PaneDrag {
                                    id,
                                    start: ev.position,
                                    now: ev.position,
                                    active: false,
                                });
                            }
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            this.focus_pane(id, window, cx);
                            let at = point(ev.position.x, ev.position.y);
                            this.open_menu(at, cx);
                        }),
                    )
                    .child(h.view().cached(StyleRefinement::default().size_full()))
                    .children(controls)
                    .into_any_element(),
            );
        }
        // Separators and their grab handles (on top of the panes).
        for (i, d) in dividers.into_iter().enumerate() {
            let line = match d.axis {
                Axis::Row => Rect::new(d.at, d.area.y, 1.0, d.area.h),
                Axis::Column => Rect::new(d.area.x, d.at, d.area.w, 1.0),
            };
            out.push(
                div()
                    .absolute()
                    .left(px(line.x))
                    .top(px(line.y))
                    .w(px(line.w))
                    .h(px(line.h))
                    .bg(t.axis_line)
                    .into_any_element(),
            );
            let g = d.handle(GRAB);
            let row = d.axis == Axis::Row;
            out.push(
                div()
                    .id(("divider", i))
                    .absolute()
                    .left(px(g.x))
                    .top(px(g.y))
                    .w(px(g.w))
                    .h(px(g.h))
                    .when(row, |d| d.cursor_col_resize())
                    .when(!row, |d| d.cursor_row_resize())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            // The divider wins the press: no pane drag-out from it, ever.
                            this.pane_drag = None;
                            this.split_drag = Some(d.clone());
                        }),
                    )
                    .into_any_element(),
            );
        }
        // Every pane is unavailable for the same reason: one switch for the whole tab.
        if let Some((reason, label)) = self.tab_offer(cx) {
            out.push(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(crate::zoom::ui(16.0))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("switch-all")
                            .occlude()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .px_3()
                            .py_2()
                            .bg(t.panel)
                            .border_1()
                            .border_color(t.axis_line)
                            .rounded_md()
                            .text_size(crate::zoom::ui(12.0))
                            .text_color(t.text_dim)
                            .child(format!("Every pane: {reason}"))
                            .child(
                                div()
                                    .id("switch-all-button")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(t.accent)
                                    .text_color(t.text_main)
                                    .hover(|d| d.bg(t.element_hover))
                                    .child(format!("Switch all panes to {label}"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                                            cx.stop_propagation();
                                            this.run(Command::ShowSourceInTab, window, cx);
                                        }),
                                    ),
                            )
                            .child("Ctrl+Shift+P: commands"),
                    )
                    .into_any_element(),
            );
            // Above any open header dropdown, which would otherwise cover it.
            let banner = out.pop().expect("just pushed");
            out.push(
                gpui::deferred(banner)
                    .with_priority(crate::dropdown::OVERLAY_PRIORITY)
                    .into_any_element(),
            );
        }
        // Focus: always visible on the focused pane (docs/design.md: violet is focus).
        if let Some(i) = tab.layout.index_of(&tab.focused)
            && let Some(p) = placed.iter().find(|p| p.index == i)
        {
            let r = p.rect;
            let (color, width) = if self.window_active {
                (t.accent, crate::zoom::ui(2.0))
            } else {
                (t.text_dim, px(1.0))
            };
            out.push(
                div()
                    .absolute()
                    .left(px(r.x))
                    .top(px(r.y))
                    .w(px(r.w))
                    .h(px(r.h))
                    .border(width)
                    .border_color(color)
                    .into_any_element(),
            );
        }
        out
    }

    fn menu_overlay(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        Some(menu.render(
            &self.theme,
            window.viewport_size(),
            crate::menu::Hooks {
                slot: |this: &mut Self| &mut this.menu,
                run: |this, cmd, window, cx| this.run(cmd, window, cx),
                switch: |this, cmd, window, cx| this.run_switch(cmd, window, cx),
            },
            cx,
        ))
    }

    /// A press or drag on the prompt's field (`crate::text_field`).
    fn prompt_mouse(&mut self, m: Mouse, cx: &mut Context<Self>) {
        if let Some(
            Prompt::SaveAs { text, .. }
            | Prompt::RenameTab { text, .. }
            | Prompt::GoTo { text, .. },
        ) = self.prompt.as_mut()
        {
            text.mouse(m);
        }
        cx.notify();
    }

    fn prompt_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = self.prompt.as_ref()?;
        let t = self.theme;
        // Save as is about to replace another workspace.
        let replacing = matches!(
            p,
            Prompt::SaveAs {
                replaces: Some(_),
                ..
            }
        );
        // The prompt's field: its caret and selection, then (empty) what to type, dimmed.
        let field = |text: &TextEdit, placeholder: &'static str, cx: &mut Context<Self>| {
            let f = crate::text_field::field("prompt-field", text, &t).on_mouse(
                cx.listener(|this: &mut Self, m: &Mouse, _, cx| this.prompt_mouse(*m, cx)),
            );
            div()
                .flex()
                .flex_row()
                .items_center()
                .px_3()
                .py_2()
                .text_color(t.text_main)
                .map(|d| {
                    if text.is_empty() {
                        d.child(div().flex_none().child(f))
                            .child(div().pl_1().text_color(t.text_dim).child(placeholder))
                    } else {
                        d.child(f)
                    }
                })
        };
        let row = |id: &'static str, i: usize, sel: bool, cx: &mut Context<Self>| {
            div()
                .id((id, i))
                .px_2()
                .py_1()
                .flex()
                .flex_row()
                .justify_between()
                .gap_2()
                .border_l_2()
                .border_color(if sel {
                    t.accent
                } else {
                    gpui::transparent_black()
                })
                .when(sel, |d| d.bg(t.ghost_selected))
                .when(!sel, |d| d.hover(|s| s.bg(t.ghost_hover)))
                .cursor_pointer()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.prompt_pick(i, window, cx);
                    }),
                )
        };
        let (panel, title, body, error) = match p {
            Prompt::RenameTab { text, error, .. } => (
                crate::popover::Panel::RenameTab,
                "Rename tab",
                field(text, "its symbols", cx),
                error.clone(),
            ),
            Prompt::SaveAs { text, error, .. } => (
                crate::popover::Panel::SaveAs,
                "Save workspace as",
                field(text, "name", cx),
                error.clone(),
            ),
            Prompt::GoTo { text, error } => (
                crate::popover::Panel::GoTo,
                "Go to (display time zone)",
                field(text, "10:30 or 2026-11-05 10:30", cx),
                error.clone(),
            ),
            Prompt::Open {
                items,
                selected,
                error,
            } => {
                let mut list = div().flex().flex_col().py_1();
                // A window of rows around the selection (the wheel and keys move it).
                let first = selected.saturating_sub(13);
                for (i, item) in items.iter().enumerate().skip(first).take(14) {
                    let sel = i == *selected;
                    let (name, state) = match item {
                        OpenRow::Named(n) if wsdoc::is_builtin(n) => (n, "built-in".to_owned()),
                        OpenRow::Named(n) => (n, "saved".to_owned()),
                        OpenRow::Left(l) => {
                            let (_, _, _, h, m, _) = lines_core::display_tz::current().civil(l.at);
                            (&l.doc.name, format!("not saved · left {h:02}:{m:02}"))
                        }
                    };
                    list = list.child(
                        row("open-row", i, sel, cx)
                            .child(div().text_color(t.text_main).child(name.clone()))
                            .child(div().text_color(t.text_dim).child(state)),
                    );
                }
                (
                    crate::popover::Panel::OpenWorkspace,
                    "Open workspace",
                    list,
                    error.clone(),
                )
            }
            Prompt::List { kind, selected } => {
                use crate::palette_lists::Item;
                let items = list_items(*kind, self.list_now(cx), cx);
                let mut list = div().flex().flex_col().py_1();
                // A window of rows around the selection (the wheel and keys move it).
                let first = selected.saturating_sub(9);
                for (i, item) in items.iter().enumerate().skip(first).take(10) {
                    let sel = i == *selected;
                    let line = |text: String, strong: bool| {
                        div()
                            .min_w_0()
                            .text_color(if strong { t.text_main } else { t.text_dim })
                            .when(strong, |d| d.font_weight(gpui::FontWeight::BOLD))
                            .child(text)
                    };
                    let body = match item {
                        Item::Account {
                            name,
                            badge,
                            state,
                            lines,
                            ..
                        } => {
                            let head = div()
                                .flex()
                                .flex_row()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(div().text_color(t.text_main).child(name.clone()))
                                        .child(
                                            div()
                                                .px_1()
                                                .border_1()
                                                .border_color(t.axis_line)
                                                .rounded_sm()
                                                .text_size(crate::zoom::ui(11.0))
                                                .text_color(t.text_main)
                                                .child(*badge),
                                        ),
                                )
                                .child(div().text_color(t.text_main).child(*state));
                            let mut col = div().flex().flex_col().flex_1().min_w_0().child(head);
                            for (text, warn) in lines {
                                col = col.child(line(text.clone(), *warn));
                            }
                            col
                        }
                        Item::Empty(text) => div().child(line(text.clone(), false)),
                    };
                    list = list.child(row("list-row", i, sel, cx).child(body));
                }
                (crate::popover::Panel::Palette, kind.title(), list, None)
            }
            Prompt::Replays {
                query,
                rows,
                shown,
                selected,
                download,
                error,
            } => {
                let mut list = div().flex().flex_col().py_1();
                // A window of rows around the selection (the wheel and keys move it).
                let first = selected.saturating_sub(7);
                for (i, &r) in shown.iter().enumerate().skip(first).take(8) {
                    let row_data = &rows[r];
                    list = list.child(
                        row("replay-row", i, i == *selected, cx).child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(div().text_color(t.text_main).child(row_data.title.clone()))
                                .child(
                                    div()
                                        .text_size(crate::zoom::ui(11.0))
                                        .text_color(t.text_dim)
                                        .child(row_data.detail.clone()),
                                ),
                        ),
                    );
                }
                if shown.is_empty() {
                    list = list.child(div().px_3().py_1().text_color(t.text_dim).child(
                        if rows.is_empty() {
                            "No recordings or stored days yet"
                        } else {
                            "No matching recording or day"
                        },
                    ));
                }
                if *download {
                    let i = shown.len();
                    list = list.child(
                        div().border_t_1().border_color(t.axis_line).child(
                            row("replay-download", i, i == *selected, cx)
                                .child(div().text_color(t.text_main).child("Download days…")),
                        ),
                    );
                }
                let input = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(t.axis_line)
                    .child(if query.is_empty() {
                        div()
                            .text_color(t.text_dim)
                            .child("Type a symbol, source or date")
                    } else {
                        div().text_color(t.text_main).child(query.clone())
                    })
                    .child(
                        div()
                            .w(crate::zoom::ui(2.0))
                            .h(crate::zoom::ui(15.0))
                            .bg(t.accent),
                    );
                (
                    crate::popover::Panel::Palette,
                    "Open recording",
                    div().flex().flex_col().child(input).child(list),
                    error.clone(),
                )
            }
            Prompt::Palette {
                query,
                shown,
                selected,
                order,
                ticket_focused,
                ai,
                error,
                voice,
                ..
            } => {
                let on_ticket = crate::palette_order::ticket_has_focus(
                    order.is_some(),
                    *ticket_focused,
                    shown.len(),
                );
                let mut list = div().relative().flex().flex_col().py_1();
                // A window of rows around the selection.
                let first = selected.saturating_sub(13);
                // Rows past the window's end: a fade says the list goes on.
                let more = first + 14 < shown.len();
                for (i, cmd) in shown.iter().enumerate().skip(first).take(14) {
                    // A row shows selected only while it, not the ticket card, has the focus.
                    let sel = !on_ticket && i == *selected;
                    list = list.child(
                        row("palette-row", i, sel, cx)
                            // A label too long for a narrow window ends in "…": its keys stay.
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(t.text_main)
                                    .child(commands::label(*cmd)),
                            )
                            .children(crate::keycap::caps(*cmd, &t).map(|c| c.flex_none())),
                    );
                }
                // With an order card the typed words are the order, not a command search.
                if shown.is_empty() && order.is_none() {
                    list = list.child(
                        div()
                            .px_3()
                            .py_1()
                            .text_color(t.text_dim)
                            .child("no matching command"),
                    );
                }
                if more {
                    list = list.child(crate::popover::bottom_fade(t.panel));
                }
                let input = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(t.axis_line)
                    .min_w_0()
                    .overflow_hidden()
                    .child(if query.is_empty() {
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_color(t.text_dim)
                            .child("Type a command or order (e.g. buy 10 MES at 7700 10pt bracket)")
                    } else {
                        // A long sentence keeps its end (and the caret) in view: its start
                        // clips at the left edge, never spilling past the right border.
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .flex_shrink(1.0)
                            .min_w_0()
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_none()
                                    .whitespace_nowrap()
                                    .text_color(t.text_main)
                                    .child(query.clone()),
                            )
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(crate::zoom::ui(2.0))
                            .h(crate::zoom::ui(15.0))
                            .bg(t.accent),
                    )
                    .children(self.voice_mic(voice, cx));
                let voice_line = self.voice_line(voice, cx);
                let ticket = order.as_ref().map(|typed| {
                    let (focused, panes) = self.tab_panes();
                    let target = crate::palette_order::target(focused.as_ref(), &panes, cx);
                    let resolved = typed.intent.as_ref().ok().map(|i| {
                        crate::palette_order::resolve_in(i, target.pane.as_ref(), &panes, cx)
                    });
                    let ai_on = crate::picker_view::settings(cx).local_ai
                        != crate::local_ai::LocalAiMode::Off;
                    let view = cx.entity().downgrade();
                    let view2 = view.clone();
                    crate::palette_order::card(
                        typed,
                        resolved.as_ref(),
                        &target,
                        ai,
                        ai_on,
                        on_ticket,
                        pnl_mode(cx),
                        &t,
                        move |_, _, cx| {
                            let _ = view.update(cx, |w, cx| w.palette_order(false, cx));
                        },
                        move |_, _, cx| {
                            let _ = view2.update(cx, |w, cx| w.palette_order(true, cx));
                        },
                    )
                });
                (
                    crate::popover::Panel::Palette,
                    "Commands",
                    div()
                        .flex()
                        .flex_col()
                        .child(input)
                        .children(voice_line)
                        .children(ticket)
                        .child(list),
                    error.clone(),
                )
            }
        };
        Some(
            div()
                .absolute()
                .top(px(self.bar_h() + 24.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    crate::popover::floating(
                        panel,
                        title,
                        &t,
                        div()
                            .id("prompt")
                            .occlude()
                            .w(crate::zoom::ui(460.0))
                            // Never wider than its window (a narrow one at a large UI zoom):
                            // the input's end, and its Mic button, stay in view.
                            .max_w(px((self.screen.w - 16.0).max(200.0)))
                            .flex()
                            .flex_col()
                            .bg(t.panel)
                            .border_1()
                            .border_color(t.axis_line)
                            .rounded_b_md()
                            .text_size(crate::zoom::ui(13.0))
                            .on_scroll(cx.listener(|this, ev: &gpui::ScrollEvent, window, cx| {
                                let n = crate::popover::wheel_rows(ev, window);
                                if n != 0 {
                                    this.prompt_wheel(n, cx);
                                    cx.notify();
                                }
                            }))
                            .child(body)
                            .when_some(error, |d, e| {
                                d.child(
                                    div()
                                        .px_3()
                                        .py_1()
                                        .border_t_1()
                                        .border_color(t.axis_line)
                                        .text_size(crate::zoom::ui(11.0))
                                        .text_color(if replacing { t.warn } else { t.text_main })
                                        .child(e),
                                )
                            }),
                        Box::new(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            this.prompt = None;
                            cx.notify();
                        })),
                    )
                    // Above any open header dropdown, which would otherwise cover it.
                    .priority(crate::dropdown::OVERLAY_PRIORITY),
                )
                .into_any_element(),
        )
    }

    /// Commands' Mic button (voice input on): a tap starts, or ends the one recording.
    fn voice_mic(
        &self,
        voice: &crate::voice_input::PaletteVoice,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if crate::picker_view::settings(cx).voice_mode == crate::voice_input::VoiceMode::Off {
            return None;
        }
        let t = self.theme;
        let on = voice.recording().is_some();
        let alt = if cfg!(target_os = "macos") {
            "⌥"
        } else {
            "Alt"
        };
        let (label, tip) = if on {
            ("Stop", "Stop listening")
        } else {
            ("Mic", "Hold Space or click Mic to speak")
        };
        let button = div()
            .id("palette-mic")
            .flex_none()
            .ml_auto()
            .flex()
            .items_center()
            .justify_center()
            .h(crate::zoom::ui(20.0))
            .min_w(crate::zoom::ui(20.0))
            .px_2()
            .rounded_sm()
            .border_1()
            .border_color(if on { t.accent } else { t.control_edge })
            .when(on, |d| d.bg(t.element_selected))
            .hover(|s| s.bg(t.element_hover))
            .cursor_pointer()
            .text_size(crate::zoom::ui(12.0))
            .text_color(t.text_main)
            .child(label)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.voice_toggle(window, cx);
                }),
            );
        Some(
            crate::tooltip::tip_keys(button, tip, vec![alt.to_owned(), "V".to_owned()], &t)
                .into_any_element(),
        )
    }

    /// Commands' voice line under its input: listening (five level bars, what ends the take,
    /// the live preview), transcribing, or a notice (Voice settings beside a missing model).
    fn voice_line(
        &self,
        voice: &crate::voice_input::PaletteVoice,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use crate::voice_input::Phase;
        let t = self.theme;
        let line = || {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .min_w_0()
                .overflow_hidden()
                .border_b_1()
                .border_color(t.axis_line)
                .text_size(crate::zoom::ui(12.0))
        };
        let words = |text: String, color| {
            div()
                .min_w_0()
                .whitespace_nowrap()
                .truncate()
                .text_color(color)
                .child(text)
        };
        let el = match &voice.phase {
            Phase::Idle => return None,
            Phase::Starting { take, .. } | Phase::Recording { take, .. } => {
                let preview = match &voice.phase {
                    Phase::Recording { preview, .. } => preview.clone(),
                    _ => None,
                };
                // Bars from the latest level, shortest at the ends; never empty, so a quiet
                // microphone still reads as listening.
                let full = 14.0;
                let mut bars = div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap(crate::zoom::ui(2.0))
                    .h(crate::zoom::ui(full));
                for h in voice.bars() {
                    bars = bars.child(
                        div()
                            .flex_none()
                            .w(crate::zoom::ui(3.0))
                            .h(crate::zoom::ui((full * h).max(2.0)))
                            .bg(t.accent),
                    );
                }
                line()
                    .child(bars)
                    .child(words(take.hint().to_owned(), t.text_dim).flex_none())
                    .children(preview.map(|p| words(p, t.text_main)))
                    .into_any_element()
            }
            Phase::Transcribing { .. } => line()
                .child(words("Transcribing…".to_owned(), t.text_dim))
                .into_any_element(),
            Phase::Notice { text, settings } => line()
                .child(words(text.clone(), t.text_main))
                .when(*settings, |d| {
                    d.child(
                        div()
                            .id("palette-voice-settings")
                            .flex_none()
                            .ml_auto()
                            .flex()
                            .items_center()
                            .h(crate::zoom::ui(20.0))
                            .px_2()
                            .rounded_sm()
                            .border_1()
                            .border_color(t.control_edge)
                            .hover(|s| s.bg(t.element_hover))
                            .cursor_pointer()
                            .text_color(t.text_main)
                            .child("Voice settings")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.voice_open_settings(cx);
                                }),
                            ),
                    )
                })
                .into_any_element(),
        };
        Some(el)
    }

    fn agent_approval_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rt = cx.try_global::<crate::agent::AgentRuntime>()?;
        if let Some(act) = rt.pending_action() {
            return Some(self.agent_action_approval_card(act, cx));
        }
        let req = rt.pending_approval()?;
        let t = self.theme;
        let req_id = req.id;
        let peer_desc = match (req.process_name.as_ref(), req.peer_pid) {
            (Some(name), Some(pid)) => format!("{} (PID {pid})", name.data),
            (None, Some(pid)) => format!("Local process (PID {pid})"),
            _ => "Local process".to_owned(),
        };
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_color(t.text_main)
                            .child("A local MCP client wants to connect to Lines."),
                    )
                    .child(
                        div()
                            .text_size(crate::zoom::ui(12.0))
                            .text_color(t.text_dim)
                            .child(format!("Client: {peer_desc}")),
                    )
                    .child(
                        div()
                            .text_size(crate::zoom::ui(12.0))
                            .text_color(t.text_dim)
                            .child(format!("Access: {}", req.scope)),
                    )
                    .child(
                        div()
                            .text_size(crate::zoom::ui(11.0))
                            .text_color(t.text_dim)
                            .child("Clicking outside or pressing Esc denies the connection."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .id("agent-deny")
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(t.axis_line)
                            .bg(t.bg)
                            .hover(|s| s.bg(t.ghost_hover))
                            .cursor_pointer()
                            .text_color(t.text_main)
                            .child("Deny")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>()
                                    {
                                        rt.decide_approval(req_id, false);
                                    }
                                    cx.refresh_windows();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("agent-allow")
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(t.accent)
                            .bg(t.ghost_selected)
                            .hover(|s| s.bg(t.ghost_hover))
                            .cursor_pointer()
                            .text_color(t.text_main)
                            .child("Allow read-only")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>()
                                    {
                                        rt.decide_approval(req_id, true);
                                    }
                                    notice(format!("Agent connected: {peer_desc}"), cx);
                                    cx.refresh_windows();
                                }),
                            ),
                    ),
            );

        Some(
            div()
                .absolute()
                .top(px(self.bar_h() + 24.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    crate::popover::floating(
                        crate::popover::Panel::AgentApproval,
                        "Agent connection request",
                        &t,
                        div()
                            .id("agent-approval")
                            .occlude()
                            .w(crate::zoom::ui(420.0))
                            .flex()
                            .flex_col()
                            .bg(t.panel)
                            .border_1()
                            .border_color(t.axis_line)
                            .rounded_b_md()
                            .text_size(crate::zoom::ui(13.0))
                            .child(body),
                        // Click outside ALWAYS denies (decision 0040).
                        Box::new(cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                            if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>() {
                                rt.decide_approval(req_id, false);
                            }
                            cx.refresh_windows();
                        })),
                    )
                    .priority(crate::dropdown::OVERLAY_PRIORITY),
                )
                .into_any_element(),
        )
    }

    fn agent_action_approval_card(
        &self,
        act: lines_agent::PendingAction,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let act_id = act.id;
        let ttl_left = act
            .expires_at
            .saturating_duration_since(Instant::now())
            .as_secs();
        let peer_desc = match act.peer_pid {
            Some(pid) => format!("Agent PID {pid}"),
            None => "Local agent".to_owned(),
        };
        let summary_for_notice = act.summary.clone();
        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_color(t.text_main).child(act.summary))
                    .child(
                        div()
                            .text_size(crate::zoom::ui(12.0))
                            .text_color(t.text_dim)
                            .child(format!("Requester: {peer_desc} · Paper/Sim only (M2)")),
                    )
                    .child(
                        div()
                            .text_size(crate::zoom::ui(12.0))
                            .text_color(t.text_dim)
                            .child(format!(
                                "Expires in {ttl_left}s · TradingCore AgentLimits enforced"
                            )),
                    )
                    .child(
                        div()
                            .text_size(crate::zoom::ui(11.0))
                            .text_color(t.text_dim)
                            .child("Clicking outside or pressing Esc denies this action."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(
                        div()
                            .id("agent-action-deny")
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(t.axis_line)
                            .bg(t.bg)
                            .hover(|s| s.bg(t.ghost_hover))
                            .cursor_pointer()
                            .text_color(t.text_main)
                            .child("Deny")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>()
                                    {
                                        rt.decide_action(act_id, false);
                                    }
                                    cx.refresh_windows();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("agent-action-approve")
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(t.accent)
                            .bg(t.ghost_selected)
                            .hover(|s| s.bg(t.ghost_hover))
                            .cursor_pointer()
                            .text_color(t.text_main)
                            .child("Approve & Send (Paper/Sim)")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>()
                                    {
                                        rt.decide_action(act_id, true);
                                    }
                                    notice(
                                        format!("Agent order approved: {summary_for_notice}"),
                                        cx,
                                    );
                                    cx.refresh_windows();
                                }),
                            ),
                    ),
            );

        div()
            .absolute()
            .top(px(self.bar_h() + 24.0))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                crate::popover::floating(
                    crate::popover::Panel::AgentApproval,
                    "Agent order approval (Paper/Sim)",
                    &t,
                    div()
                        .id("agent-order-approval")
                        .occlude()
                        .w(crate::zoom::ui(460.0))
                        .flex()
                        .flex_col()
                        .bg(t.panel)
                        .border_1()
                        .border_color(t.axis_line)
                        .rounded_b_md()
                        .text_size(crate::zoom::ui(13.0))
                        .child(body),
                    // Click outside ALWAYS denies (decision 0040).
                    Box::new(cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                        if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>() {
                            rt.decide_action(act_id, false);
                        }
                        cx.refresh_windows();
                    })),
                )
                .priority(crate::dropdown::OVERLAY_PRIORITY),
            )
            .into_any_element()
    }

    fn drag_ghost(&self) -> Option<AnyElement> {
        let (now, label) = match (&self.tab_drag, &self.pane_drag) {
            (Some(d), _) if d.active => (d.now, "move tab"),
            (_, Some(d)) if d.active => (d.now, "drop outside the window to pop out"),
            _ => return None,
        };
        let t = self.theme;
        Some(
            div()
                .absolute()
                .left(now.x - px(tab_w() * 0.5))
                .top(now.y - crate::zoom::ui(10.0))
                .min_w(px(tab_w()))
                .h(px(tab_bar_h() - 6.0))
                .px_3()
                .flex()
                .items_center()
                .bg(t.label_bg)
                .border_1()
                .border_color(t.accent)
                .rounded_md()
                .text_size(crate::zoom::ui(12.0))
                .text_color(t.text_main)
                .child(label)
                .into_any_element(),
        )
    }
}

impl Render for WindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        // The UI zoom (`crate::zoom`): every rem-based size in the window follows it.
        window.set_rem_size(crate::zoom::rem());
        self.screen = screen_rect(window);
        // Recording's upkeep (the footer's REC item reads its status itself).
        let (_, failed) = match crate::recording::fixture() {
            Some((st, _)) => (st, None),
            None => crate::recording::upkeep(&Feeds::registry(cx).stores()),
        };
        if let Some(e) = failed {
            // Shown where it was started from: a start that couldn't write is never silent.
            notice(format!("Recording didn't start: {e}"), cx);
        }
        if let Some(m) = self.shot_menu.clone()
            && self.open_shot_menu(&m, window, cx)
        {
            self.shot_menu = None;
        }
        if !window.is_window_hovered() && !self.hover_pinned {
            // GPUI on Windows sends no exit event: the pointer left, so nothing is hovered.
            self.hover_pane = None;
            self.hover_tab = None;
            self.close_guard.pointer(false);
        }
        // A trade to show in the journal (a chart marker's click): open it, then select it in
        // whichever journal pane there is (one popped out is told it's in its own window).
        if let Some(id) = self.open_trade.take() {
            self.open_panel(PaneKind::Journal, window, cx);
            let journals: Vec<_> = self
                .tabs
                .iter()
                .flat_map(|t| t.handles())
                .filter_map(|h| match h {
                    PaneHandle::Journal(j) => Some(j.clone()),
                    _ => None,
                })
                .collect();
            for j in journals {
                j.update(cx, |j, cx| j.select_trade(&id, cx));
            }
        }
        let footer = self.footer_bar(window, cx);
        // An open prompt is this window's popover: opening it closes any other (a header list
        // that would draw over the palette), and another opening closes it (`popover`).
        if self.prompt.is_some() != self.prompt_registered {
            self.prompt_registered = self.prompt.is_some();
            if self.prompt_registered {
                // The window's one popover slot (`Kind::Menu`): its closer shuts the prompt and
                // any menu.
                crate::popover::opened(
                    cx,
                    crate::popover::Kind::Menu,
                    |this: &mut Self, cx| {
                        let menu = this.menu.take().is_some();
                        if this.prompt.take().is_some() || menu {
                            cx.notify();
                        }
                    },
                    |this: &Self| this.prompt.is_some() || this.menu.is_some(),
                );
            } else if self.menu.is_none() {
                crate::popover::closed(cx, crate::popover::Kind::Menu);
            }
        }
        let area = self.content_area(window, cx);
        let content = if self.tabs.is_empty() {
            Vec::new()
        } else {
            self.panes(area, cx)
        };
        let menu = self.menu_overlay(window, cx);
        let bar = self
            .shows_bar()
            .then(|| self.tab_bar(window, cx).into_any_element());
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(t.bg)
            .track_focus(&self.focus)
            // The UI font (`crate::fonts`): every text in the window inherits it.
            .font_family(crate::fonts::ui_family())
            // Where input lands, before any pane sees it (`popover::note_input_window`).
            .capture_any_mouse_down(|_, window, _| {
                crate::popover::note_input_window(window.window_handle().window_id())
            })
            .capture_key_down(cx.listener(Self::on_key_capture))
            .capture_key_up(cx.listener(Self::on_key_up_capture))
            .on_action(cx.listener(|this, _: &crate::replay_bar::GoTo, _, cx| {
                this.run_replay(crate::commands::ReplayCmd::GoTo, cx)
            }))
            .on_action(
                cx.listener(|this, _: &crate::replay_bar::OpenRecording, window, cx| {
                    this.run(Command::OpenRecording, window, cx)
                }),
            )
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .children(bar)
            .child(
                div()
                    .relative()
                    .flex_none()
                    .w(px(area.w))
                    .h(px(area.h))
                    .overflow_hidden()
                    .children(content),
            )
            .children(self.replay_bar.clone().inspect(|b| {
                b.update(cx, |b, _| b.theme = t);
            }))
            .child(footer)
            .children(crate::attribution::strip(
                &t,
                f32::from(window.viewport_size().width),
                window.scale_factor(),
            ))
            .children(menu)
            .children(self.prompt_overlay(cx))
            .children(self.agent_approval_overlay(cx))
            .children(self.drag_ghost())
    }
}

/// A DOM's trading switch: its link group, account, contract, and whether it is enabled.
pub(crate) type DomSwitch = (
    crate::layout::LinkGroup,
    Option<lines_trading::AccountId>,
    Option<lines_core::ContractKey>,
    bool,
);

/// Every DOM's trading switch, in every window (link groups span windows, decision 0016): a
/// chart trades only through a linked DOM's. `own`: the window being updated, which can't be
/// read through its handle (GPUI), with its tabs.
/// Every open chart's named prices (`chart_refs`), in every window's tabs (read only: a hidden
/// tab's chart does no paint work for it).
pub(crate) fn all_chart_refs(cx: &App) -> Vec<crate::chart_refs::ChartRefs> {
    let mut out = Vec::new();
    for w in &cx.global::<Workspace>().windows {
        if let Ok(wv) = w.read(cx) {
            for h in wv.tabs.iter().flat_map(|t| t.handles()) {
                if let PaneHandle::Chart(c) = h {
                    out.push(c.read(cx).chart_refs());
                }
            }
        }
    }
    out
}

pub(crate) fn dom_switches(cx: &App, own: Option<(gpui::WindowId, &[Tab])>) -> Vec<DomSwitch> {
    use crate::trade_bar::TradePane;
    let doms_of = |tabs: &[Tab]| -> Vec<Entity<crate::dom_view::DomView>> {
        tabs.iter()
            .flat_map(|t| t.handles())
            .filter_map(|h| match h {
                PaneHandle::Dom(d) => Some(d.clone()),
                _ => None,
            })
            .collect()
    };
    let mut doms = Vec::new();
    for w in &cx.global::<Workspace>().windows {
        if own.is_some_and(|(id, _)| id == w.window_id()) {
            continue;
        }
        if let Ok(wv) = w.read(cx) {
            doms.extend(doms_of(&wv.tabs));
        }
    }
    if let Some((_, tabs)) = own {
        doms.extend(doms_of(tabs));
    }
    doms.into_iter()
        .map(|d| {
            let v = d.read(cx);
            let p = v.trade_ref();
            (
                v.link_group(),
                // Its account, or its group (a chart on a group trades only through a DOM on
                // the same group).
                p.switch_id(),
                crate::trade_bar::contract_now(v.trade_store()),
                p.arming.is_armed(),
            )
        })
        .collect()
}

/// A pane's column menu's rows (`None`: it has no columns): a switch per column (the price
/// column always shown), then fit and reset. Their `Command::Columns` acts on the pane that
/// opened it.
pub(crate) fn column_items(h: &PaneHandle, cx: &App) -> Option<Vec<MenuItem>> {
    hideable_columns(h, cx).map(|c| crate::pane_menu::column_rows(&c))
}

/// A table's columns that can be hidden: name, column, shown (`None`: the pane has no table).
fn hideable_columns(
    h: &PaneHandle,
    cx: &App,
) -> Option<Vec<(String, crate::pane_columns::Column, bool)>> {
    let cols = h.columns(cx)?;
    let mut out = Vec::new();
    for i in (0..cols.set.len()).filter(|&i| cols.specs()[i].hideable) {
        if let Some(c) = cols.column(i) {
            out.push((cols.label(i).to_owned(), c, cols.set.is_shown(i)));
        }
    }
    Some(out)
}

/// The footer menu's rows: the folded links, then a switch per link kind.
fn footer_menu_items(folded: Vec<(String, Option<Command>)>, cx: &App) -> Vec<MenuItem> {
    use crate::footer::LinkKind;
    let mut items = Vec::new();
    for (text, cmd) in folded {
        items.push(match cmd {
            Some(cmd) => MenuItem::named(&text, cmd, false),
            None => MenuItem::header(&text),
        });
    }
    if !items.is_empty() {
        items.push(MenuItem::sep());
    }
    items.push(MenuItem::header("Show in footer"));
    let hidden = &cx.global::<Workspace>().hidden_links;
    for kind in LinkKind::ALL {
        items.push(MenuItem::of(Command::FooterLink(kind), !hidden.contains(&kind)).switch());
    }
    items
}

/// Every pane that trades on an account, in every window (`own`: the window being updated, with
/// its tabs), as (account or group, armed): each DOM's switch and whether it is armed; each
/// chart's and option chain's account (never armed here: a chart trades through a DOM, and a
/// chain's One-click isn't read from outside it); every listed account for a Positions pane (it
/// can flatten any). The footer's account word reads them (`footer::accounts`).
pub(crate) fn trading_panes(
    cx: &App,
    own: Option<(gpui::WindowId, &[Tab])>,
) -> Vec<(Option<lines_trading::AccountId>, bool)> {
    use crate::trade_bar::TradePane;
    let mut handles: Vec<PaneHandle> = Vec::new();
    for w in &cx.global::<Workspace>().windows {
        if own.is_some_and(|(id, _)| id == w.window_id()) {
            continue;
        }
        if let Ok(wv) = w.read(cx) {
            handles.extend(wv.tabs.iter().flat_map(|t| t.handles().cloned()));
        }
    }
    if let Some((_, tabs)) = own {
        handles.extend(tabs.iter().flat_map(|t| t.handles().cloned()));
    }
    let mut out = Vec::with_capacity(handles.len());
    let mut positions = false;
    for h in &handles {
        match h {
            PaneHandle::Dom(d) => {
                let p = d.read(cx).trade_ref();
                out.push((p.switch_id(), p.arming.is_armed()));
            }
            PaneHandle::Chart(c) => out.push((c.read(cx).trade_ref().switch_id(), false)),
            PaneHandle::Chain(c) => {
                if let Some((a, _)) = c.read(cx).shows_triggers() {
                    out.push((Some(a), false));
                }
            }
            PaneHandle::Positions(_) => positions = true,
            _ => {}
        }
    }
    if positions && let Some(t) = crate::trading::Trading::try_global(cx) {
        out.extend(t.accounts().into_iter().map(|a| (Some(a.id), false)));
    }
    out
}

/// Whether chart `c` can send orders: a DOM linked to it, on its account and contract, has
/// trading enabled.
pub(crate) fn chart_trades(c: &crate::chart_view::ChartView, switches: &[DomSwitch]) -> bool {
    use crate::trade_bar::TradePane;
    let (Some(account), Some(contract)) = (
        c.trade_ref().switch_id(),
        crate::trade_bar::contract_now(c.trade_store()),
    ) else {
        return false;
    };
    crate::chart_trade::linked_dom_enabled(
        c.link_group(),
        &account,
        contract,
        switches
            .iter()
            .map(|(l, a, k, on)| (*l, a.as_ref(), *k, *on)),
    )
}

/// Icon controls over the right end of a pane's header (`pane::controls`). Callers build
/// them only for the hovered pane (docs/design.md: no permanent chrome; and no per-frame cost
/// for the others). `chart_only` draws the chart-only icon in the accent color while active.
/// `run` issues the command on pane `id`.
/// Runs a header control's command on pane `id`; `at`: where it was clicked (the menu opens
/// there).
pub(crate) type ControlRun<V> =
    fn(&mut V, Command, PaneId, Option<Point<Pixels>>, &mut Window, &mut Context<V>);

#[allow(clippy::too_many_arguments)]
pub(crate) fn header_controls<V: 'static>(
    t: &Theme,
    kind: PaneKind,
    detached: bool,
    chart_only: bool,
    width: f32,
    run: ControlRun<V>,
    id: PaneId,
    cx: &mut Context<V>,
) -> AnyElement {
    // Exactly the gutter every pane header keeps free (`pane::controls_gutter`): the controls
    // never cover header content.
    let mut row = div()
        .absolute()
        .top_0()
        .right_0()
        // The header's own height, so the icons sit on its text's center line.
        .h(crate::zoom::ui(crate::pane::header_height(kind) - 1.0))
        .w(px(crate::pane::controls_gutter_at(kind, width)))
        .overflow_hidden()
        .justify_end()
        .px(px(crate::pane::CONTROL_PAD))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(crate::pane::CONTROL_GAP))
        .bg(t.panel);
    for (i, c) in crate::pane::controls_at(kind, detached, width)
        .iter()
        .enumerate()
    {
        let cmd = c.cmd;
        let on = chart_only && cmd == Command::ChartOnly;
        row = row.child(
            crate::icons::button(("pane-control", i), c.icon, c.name, Some(cmd), on, t)
                .relative()
                .children(crate::layout_rec::marker(
                    lines_core::layout_lint::Kind::Button,
                    c.name,
                    0,
                    "hover-controls",
                ))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        // The menu opens where it was asked for (under the ⋯).
                        run(this, cmd, id, Some(ev.position), window, cx);
                        cx.notify();
                    }),
                ),
        );
    }
    row.children(crate::layout_rec::marker(
        lines_core::layout_lint::Kind::HoverSlot,
        "hover controls",
        0,
        "",
    ))
    .into_any_element()
}

/// The window's screen rectangle (logical px).
fn screen_rect(window: &Window) -> Rect {
    let b = window.bounds();
    Rect::new(
        f32::from(b.origin.x),
        f32::from(b.origin.y),
        f32::from(b.size.width),
        f32::from(b.size.height),
    )
}

/// Where a window is, for saving.
pub(crate) fn placement(window: &Window, cx: &App) -> Option<Placement> {
    let (state, b) = match window.window_bounds() {
        WindowBounds::Windowed(b) => (WindowState::Windowed, b),
        WindowBounds::Maximized(b) => (WindowState::Maximized, b),
        WindowBounds::Fullscreen(b) => (WindowState::Fullscreen, b),
    };
    let display = window
        .display(cx)
        .and_then(|d| d.uuid().ok())
        .map(|u| u.to_string());
    Some(Placement {
        display,
        state,
        x: f32::from(b.origin.x),
        y: f32::from(b.origin.y),
        w: f32::from(b.size.width),
        h: f32::from(b.size.height),
    })
}

/// Window options for a saved placement (or the default size on the primary display).
pub(crate) fn window_options(
    placement: Option<&Placement>,
    cx: &App,
) -> (Option<WindowBounds>, Option<DisplayId>) {
    let displays = cx.displays();
    let infos: Vec<DisplayInfo> = displays
        .iter()
        .map(|d| {
            let b = d.bounds();
            DisplayInfo {
                uuid: d.uuid().ok().map(|u| u.to_string()),
                bounds: Rect::new(
                    f32::from(b.origin.x),
                    f32::from(b.origin.y),
                    f32::from(b.size.width),
                    f32::from(b.size.height),
                ),
            }
        })
        .collect();
    let Some(p) = placement else {
        let env = env(cx);
        let primary = cx.primary_display();
        let (w, h) = env.default_size.unwrap_or_else(|| {
            primary.as_ref().map_or((1280.0, 800.0), |d| {
                let b = d.bounds();
                (
                    f32::from(b.size.width) * 0.85,
                    f32::from(b.size.height) * 0.85,
                )
            })
        });
        let bounds = Bounds::centered(primary.map(|d| d.id()), size(px(w), px(h)), cx);
        return (Some(WindowBounds::Windowed(bounds)), None);
    };
    let (i, r) = wsdoc::restore_placement(p, &infos);
    let b = Bounds {
        origin: point(px(r.x), px(r.y)),
        size: size(px(r.w), px(r.h)),
    };
    let wb = match p.state {
        WindowState::Windowed => WindowBounds::Windowed(b),
        WindowState::Maximized => WindowBounds::Maximized(b),
        WindowState::Fullscreen => WindowBounds::Fullscreen(b),
    };
    (Some(wb), i.map(|i| displays[i].id()))
}

/// Open a window holding `tabs`. `options` overrides everything for screenshots/benchmarks.
pub fn open_window(
    tabs: Vec<Tab>,
    active: usize,
    bounds: Option<WindowBounds>,
    options: Option<WindowOptions>,
    cx: &mut App,
) -> Result<WindowHandle<WindowView>> {
    let opts = options.unwrap_or_else(|| WindowOptions {
        window_bounds: bounds,
        titlebar: Some(TitlebarOptions {
            title: Some("Lines".into()),
            ..Default::default()
        }),
        icon: crate::window_icon(),
        window_min_size: Some(main_min_size(cx)),
        ..Default::default()
    });
    let handle = cx.open_window(opts, move |window, cx| {
        cx.new(|cx| WindowView::new(tabs, active, window, cx))
    })?;
    cx.global_mut::<Workspace>().windows.push(handle);
    let _ = handle.update(cx, |_, window, cx| {
        let root = cx.entity();
        window.on_window_should_close(cx, move |window, cx| {
            on_should_close(handle, &root, window, cx)
        });
    });
    Ok(handle)
}

/// A main window's least size: a tab bar, a footer, the logos strip a connector may require
/// and two DOM panes, at the UI zoom it opens
/// with, within the work area (`crate::window_size`).
fn main_min_size(cx: &App) -> gpui::Size<Pixels> {
    let (w, h) = crate::window_size::scaled(
        // And the room a connector's logos strip takes (`crate::attribution`).
        (MIN_WINDOW_W, MIN_WINDOW_H + crate::attribution::min_h_100()),
        crate::zoom::get(),
        crate::window_size::primary_work_area(cx),
    );
    size(px(w), px(h))
}

/// A hidden window at an exact size (screenshots and the benchmark).
pub fn hidden_window(title: &str, (w, h): (f32, f32)) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(w), px(h)),
        })),
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..Default::default()
        }),
        show: false,
        focus: false,
        ..Default::default()
    }
}

/// Open a window from its saved form.
pub fn open_doc_window(
    doc: &WindowDoc,
    options: Option<WindowOptions>,
    cx: &mut App,
) -> Result<WindowHandle<WindowView>> {
    let tabs: Vec<Tab> = doc
        .tabs
        .iter()
        .map(|t| WindowView::build_tab(t, cx))
        .collect();
    let (bounds, display) = window_options(doc.placement.as_ref(), cx);
    let options = options.or_else(|| {
        display.map(|id| WindowOptions {
            window_bounds: bounds,
            display_id: Some(id),
            titlebar: Some(TitlebarOptions {
                title: Some("Lines".into()),
                ..Default::default()
            }),
            icon: crate::window_icon(),
            window_min_size: Some(main_min_size(cx)),
            ..Default::default()
        })
    });
    open_window(tabs, doc.active_tab, bounds, options, cx)
}

/// What switching the tick mode on a time chart did: it shows on the chart's next tick
/// timeframe ("1000t ∞" in the chip), not now.
fn tick_mode_notice(on: bool, tf: lines_core::Timeframe) -> String {
    let mode = if on {
        "run continuously"
    } else {
        "restart at each session open"
    };
    format!("tick bars on this chart will {mode} (shown on a tick timeframe; now {tf})")
}

#[cfg(test)]
#[test]
fn tick_mode_notice_text() {
    assert_eq!(
        tick_mode_notice(true, lines_core::Timeframe::Minutes(5)),
        "tick bars on this chart will run continuously (shown on a tick timeframe; now 5m)"
    );
    assert_eq!(
        tick_mode_notice(false, lines_core::Timeframe::Hours(1)),
        "tick bars on this chart will restart at each session open (shown on a tick \
         timeframe; now 1h)"
    );
}

/// Undo a study change: the studies back on their chart (the symbol's set follows), exactly
/// as they were, unless they changed since. `Some`: why not.
fn undo_study(
    u: crate::legend::Undo,
    chart: gpui::WeakEntity<ChartView>,
    cx: &mut App,
) -> Option<&'static str> {
    let on_chart = chart
        .upgrade()
        .and_then(|c| c.update(cx, |c, cx| c.undo_study(&u, cx)));
    match (on_chart, u.product) {
        (Some(true), _) => None,
        (Some(false), _) => Some("those studies were changed again"),
        // The chart closed, or shows other studies since: a symbol's set itself, while
        // unchanged (every chart of the symbol follows).
        (None, Some(p)) => {
            if crate::symbol_studies::get(cx, p).is_some_and(|now| u.restore(&now).is_some()) {
                crate::symbol_studies::publish(cx, p, u.before.clone());
                None
            } else {
                Some("those studies were changed again")
            }
        }
        (None, None) => Some("that chart's own studies are gone"),
    }
}

/// Show a notice that needs no action: it replaces an identical one (counted) and goes away
/// after `notice::NOTICE_TTL`. One timer per notice, nothing ticking in between, so an idle
/// window stays idle.
pub(crate) fn notice(text: String, cx: &mut App) {
    tracing::info!("{text}");
    cx.global_mut::<Workspace>()
        .notices
        .push(text, false, Instant::now());
    // Every window's footer shows it now (deferred: this may run inside a window's render).
    cx.defer(notify_windows);
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(crate::notice::NOTICE_TTL + Duration::from_millis(20))
            .await;
        cx.update(|cx| {
            if cx.global_mut::<Workspace>().notices.expire(Instant::now()) {
                notify_windows(cx);
            }
        });
    })
    .detach();
}

/// Redraw every window's own chrome (footer, tab bar), popped-out panes' footers too; panes
/// repaint only if they changed.
pub(crate) fn notify_windows(cx: &mut App) {
    for w in cx.global::<Workspace>().windows.clone() {
        let _ = w.update(cx, |_, _, cx| cx.notify());
    }
    for w in cx.global::<Workspace>().pane_windows.clone() {
        let _ = w.update(cx, |_, _, cx| cx.notify());
    }
}

/// The footer's reports were clicked: they are dismissed (passing notices run out alone).
pub(crate) fn clear_reports(cx: &mut App) {
    cx.global_mut::<Workspace>().notices.clear_actions();
    notify_windows(cx);
}

/// Write the journal's closed trades as CSV to `<journal>/export-<time>.csv`
/// (`crate::data_dir::Locations`; on
/// the journal's thread; a failure is logged) and say where.
pub(crate) fn export_journal(cx: &mut App) {
    let Some(t) = crate::trading::Trading::try_global(cx) else {
        notice("trading isn't running: no journal to export".into(), cx);
        return;
    };
    let journal = t.journal.clone();
    // Beside the journal (`crate::data_dir`: the data folder's `journal/`, or the config
    // folder's on an install from before the data folder).
    let Some(dir) = crate::data_dir::locations().journal else {
        notice(
            "no data folder: the journal can't be exported here".into(),
            cx,
        );
        return;
    };
    let now = lines_feed::now_utc();
    let d = lines_core::CivilDate::from_utc(now);
    let s = now.0.rem_euclid(86_400_000) / 1000;
    let path = dir.join(format!(
        "export-{}{:02}{:02}-{:02}{:02}{:02}-{:03}.csv",
        d.year,
        d.month,
        d.day,
        s / 3600,
        s / 60 % 60,
        s % 60,
        now.0.rem_euclid(1000)
    ));
    journal.export(path.clone());
    notice(format!("exporting the journal to {}", path.display()), cx);
}

/// Show or hide the chart headers' performance stats (a workspace preference, saved with it).
fn set_show_perf_stats(show: bool, cx: &mut App) {
    let ws = cx.global_mut::<Workspace>();
    if ws.show_perf_stats != show {
        ws.show_perf_stats = show;
        cx.refresh_windows();
    }
}

/// Show or hide the latency HUD (a workspace preference, saved with it). Recording follows
/// it: nothing is measured while it is hidden.
pub fn set_show_latency_hud(show: bool, cx: &mut App) {
    lines_core::latency::set_enabled(show);
    let ws = cx.global_mut::<Workspace>();
    if ws.show_latency_hud != show {
        ws.show_latency_hud = show;
        cx.refresh_windows();
    }
}

/// Whether an OS appearance GPUI reports is a dark one (Theme: System).
pub fn is_dark(a: gpui::WindowAppearance) -> bool {
    matches!(
        a,
        gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
    )
}

/// Change the look of every window and pane now (the Settings window's appearance), and of
/// panes created from now on.
pub fn set_theme(theme: Theme, cx: &mut App) {
    crate::journal_shots::set_theme(theme);
    let Some(ws) = cx.try_global::<Workspace>() else {
        return;
    };
    ws.env.theme.set(theme);
    let windows = ws.windows.clone();
    let pane_windows = ws.pane_windows.clone();
    for w in windows {
        let _ = w.update(cx, |v, _, cx| {
            v.theme = theme;
            let handles: Vec<PaneHandle> = v
                .tabs
                .iter()
                .flat_map(|t| t.handles().cloned().collect::<Vec<_>>())
                .collect();
            for h in handles {
                h.set_theme(theme, cx);
            }
            cx.notify();
        });
    }
    for w in pane_windows {
        let _ = w.update(cx, |v, _, cx| v.set_theme(theme, cx));
    }
    cx.refresh_windows();
}

/// Zoom in, out, or back to 100 % (`crate::zoom`), from any window.
pub(crate) fn zoom_command(cmd: Command, cx: &mut App) {
    let dir = match cmd {
        Command::ZoomIn => 1,
        Command::ZoomOut => -1,
        _ => 0,
    };
    set_ui_zoom(crate::zoom::step(crate::zoom::percent(), dir), cx);
}

/// Every window at this zoom now, saved.
pub(crate) fn set_ui_zoom(pct: u16, cx: &mut App) {
    if !crate::zoom::set(pct) {
        return;
    }
    let pct = crate::zoom::percent();
    crate::picker_view::update_settings(cx, |s| s.ui_zoom = crate::zoom::saved(pct));
    applied_ui_zoom(cx);
}

/// After the zoom changed (a key, the palette, Settings): redraw every window. No notice: the
/// new size shows itself, and a notice is the footer's warning item ("!"), where every step
/// stayed listed for its few seconds ("! 110% · 125% · 150%").
pub(crate) fn applied_ui_zoom(cx: &mut App) {
    // Secondary windows sized at 100 % grow to fit the new zoom (`crate::window_size`).
    crate::settings_view::zoom_changed(cx);
    crate::download_view::zoom_changed(cx);
    pane_window::zoom_changed(cx);
    cx.refresh_windows();
}

/// The footer links a document hides (names a newer version wrote are skipped).
fn hidden_links(doc: &WorkspaceDoc) -> Vec<crate::footer::LinkKind> {
    doc.hidden_footer_links
        .iter()
        .filter_map(|k| crate::footer::LinkKind::from_key(k))
        .collect()
}

/// The hidden link names this build doesn't know: kept, and saved back as read.
fn unknown_links(doc: &WorkspaceDoc) -> Vec<String> {
    doc.hidden_footer_links
        .iter()
        .filter(|k| crate::footer::LinkKind::from_key(k).is_none())
        .cloned()
        .collect()
}

/// Take a workspace's name and settings (not its windows).
pub fn set_meta(doc: &WorkspaceDoc, cx: &mut App) {
    let ws = cx.global_mut::<Workspace>();
    ws.name = doc.name.clone();
    ws.crosshair_sync = doc.crosshair_sync;
    ws.hidden_links = hidden_links(doc);
    ws.hidden_links_unknown = unknown_links(doc);
    ws.show_perf_stats = doc.show_perf_stats;
    set_show_latency_hud(doc.show_latency_hud, cx);
}

/// Open a whole workspace (startup).
pub fn open_workspace(doc: &WorkspaceDoc, cx: &mut App) -> Result<()> {
    set_meta(doc, cx);
    for w in &doc.windows {
        open_doc_window(w, None, cx)?;
    }
    Ok(())
}

/// Replace the open workspace with `doc` (Open workspace…). The new panes are created before
/// the old ones are dropped, so feeds both show keep running.
/// `doc` is normalized (at least one window with a tab).
fn switch_workspace(mut doc: WorkspaceDoc, keep: gpui::AnyWindowHandle, cx: &mut App) {
    let old: Vec<_> = cx.global::<Workspace>().windows.clone();
    let first = doc.windows.remove(0);
    let tabs: Vec<Tab> = first
        .tabs
        .iter()
        .map(|t| WindowView::build_tab(t, cx))
        .collect();
    {
        let ws = cx.global_mut::<Workspace>();
        ws.name = doc.name.clone();
        ws.crosshair_sync = doc.crosshair_sync;
        ws.crosshair_sync_price = doc.crosshair_sync_price;
        ws.hidden_links = hidden_links(&doc);
        ws.hidden_links_unknown = unknown_links(&doc);
        ws.show_perf_stats = doc.show_perf_stats;
    }
    set_show_latency_hud(doc.show_latency_hud, cx);
    for w in &doc.windows {
        if let Err(e) = open_doc_window(w, None, cx) {
            cx.global_mut::<Workspace>()
                .add_report(format!("couldn't open a window: {e:#}"));
        }
    }
    let keep_id = keep.window_id();
    for w in old {
        if w.window_id() != keep_id {
            let _ = w.update(cx, |_, window, _| window.remove_window());
        }
    }
    if let Some(h) = cx
        .global::<Workspace>()
        .windows
        .iter()
        .find(|w| w.window_id() == keep_id)
        .copied()
    {
        let _ = h.update(cx, |wv, window, cx| {
            let old_tabs = std::mem::take(&mut wv.tabs);
            for t in tabs {
                wv.adopt(t, cx);
            }
            drop(old_tabs);
            let a = first.active_tab.min(wv.tabs.len() - 1);
            wv.activate_tab(a, window, cx);
        });
    }
    cx.defer(prune_pane_windows);
}

/// Close pane windows whose pane is no longer detached in some tab (its tab closed, its window
/// closed, the workspace was replaced).
fn prune_pane_windows(cx: &mut App) {
    let windows = cx.global::<Workspace>().windows.clone();
    let panes: Vec<_> = cx.global::<Workspace>().pane_windows.clone();
    for p in panes {
        let Ok(id) = p.read(cx).map(|pw| pw.id) else {
            continue;
        };
        let alive = windows.iter().any(|w| {
            w.read(cx).is_ok_and(|wv| {
                wv.tabs
                    .iter()
                    .any(|t| t.panes.contains_key(&id) && t.state(id) == PaneState::Detached)
            })
        });
        if !alive {
            pane_window::close(id, cx);
        }
    }
}

/// The main window holding pane `id`.
fn window_with(id: PaneId, cx: &App) -> Option<WindowHandle<WindowView>> {
    cx.global::<Workspace>()
        .windows
        .iter()
        .find(|w| w.read(cx).is_ok_and(|wv| wv.has_pane(id)))
        .copied()
}

/// A detached pane back to its previous spot (its leaf never left the tab).
/// A popped-out pane's menu state (`pane_menu::items` builds its rows), from the tab it belongs
/// to. `None`: its tab is gone.
pub(crate) fn detached_pane_menu(
    id: PaneId,
    price: Option<lines_core::Price>,
    cx: &mut App,
) -> Option<crate::pane_menu::PaneMenu> {
    let w = window_with(id, cx)?;
    // The tab's panes, read first: their links are read with the app.
    let (h, panes, hidden, detached) = {
        let wv = w.read(cx).ok()?;
        let tab = wv.tabs.iter().find(|t| t.handle(id).is_some())?;
        let panes: Vec<(PaneId, PaneHandle, PaneState)> = tab
            .panes
            .iter()
            .map(|(p, s)| (*p, s.handle.clone(), tab.state(*p)))
            .collect();
        (
            tab.handle(id)?.clone(),
            panes,
            !tab.in_state(PaneState::is_hidden).is_empty(),
            !tab.in_state(|s| s == PaneState::Detached).is_empty(),
        )
    };
    let leaves = panes
        .into_iter()
        .map(|(p, handle, state)| {
            let leaf = Leaf {
                kind: handle.kind(),
                link: handle.link(cx),
                state,
            };
            (p, leaf)
        })
        .collect();
    let link = h.link(cx);
    let facts = TabFacts {
        leaves,
        hidden,
        detached,
    };
    Some(pane_menu_state(&h, link, &facts, id, None, price, cx))
}

/// Run a command for popped-out pane `id` through its main window. `pane`: one of the pane's
/// own (studies, drawings, timeframe, links), run exactly as that window runs it for its focused
/// pane: the pane is its tab's focus for the command only (such a command never switches tabs).
/// Otherwise an app-wide one (recording, open positions, update), run as the window runs it,
/// with its tabs as they are (it may activate one properly).
pub(crate) fn run_on_pane(id: PaneId, cmd: Command, pane: bool, cx: &mut App) {
    let Some(w) = window_with(id, cx) else { return };
    let _ = w.update(cx, |wv, window, cx| {
        if !pane {
            wv.run(cmd, window, cx);
            return;
        }
        let Some(ti) = wv.tabs.iter().position(|t| t.handle(id).is_some()) else {
            return;
        };
        let (active, focused) = (wv.active, wv.tabs[ti].focused);
        wv.active = ti;
        wv.tabs[ti].focused = id;
        wv.run(cmd, window, cx);
        if let Some(t) = wv.tabs.get_mut(ti)
            && t.focused == id
        {
            t.focused = focused;
        }
        wv.active = active.min(wv.tabs.len().saturating_sub(1));
    });
}

pub(crate) fn reattach_pane(id: PaneId, cx: &mut App) {
    match window_with(id, cx) {
        Some(w) => {
            let _ = w.update(cx, |wv, window, cx| {
                wv.reattach(id, window, cx);
                window.activate_window();
            });
        }
        // Its tab is gone: nothing to return to.
        None => pane_window::close(id, cx),
    }
}

/// A detached pane docked beside the chart that last had focus (right of it), wherever that
/// is; it leaves its old spot. Falls back to re-attaching.
pub(crate) fn dock_beside_chart(id: PaneId, cx: &mut App) {
    let chart = cx.global::<Workspace>().last_chart;
    let (Some(chart), Some(from)) = (chart, window_with(id, cx)) else {
        notice(
            "no chart to dock beside yet: re-attached instead".into(),
            cx,
        );
        reattach_pane(id, cx);
        return;
    };
    let Some(to) = window_with(chart, cx) else {
        reattach_pane(id, cx);
        return;
    };
    let slot = from
        .update(cx, |wv, _, cx| {
            let s = wv.take_pane(id);
            wv.sync_visibility(cx);
            cx.notify();
            s
        })
        .ok()
        .flatten();
    let Some(slot) = slot else {
        // Its tab's only pane: it can only go back there.
        reattach_pane(id, cx);
        return;
    };
    let _ = to.update(cx, |wv, window, cx| {
        wv.insert_beside(chart, id, slot, window, cx);
        window.activate_window();
    });
    pane_window::close(id, cx);
}

/// App-wide hooks for the interactive app: forget closed windows (also those closed by
/// moving their last tab away), quit when none is left, and save on quit.
pub fn install(cx: &mut App) {
    cx.on_window_closed(|cx, id| {
        if cx.has_global::<Workspace>() {
            let ws = cx.global_mut::<Workspace>();
            ws.windows.retain(|w| w.window_id() != id);
            ws.pane_windows.retain(|w| w.window_id() != id);
            if ws.windows.is_empty() {
                // The last main window went: popped-out panes go with it (already saved).
                for p in ws.pane_windows.clone() {
                    let _ = p.update(cx, |_, window, _| window.remove_window());
                }
            } else {
                prune_pane_windows(cx);
            }
        }
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
    cx.on_app_quit(|cx| {
        // Quitting with windows open (e.g. Cmd+Q): save them. After the last window closed
        // there is nothing left to snapshot, and `on_should_close` already saved.
        if !cx.global::<Workspace>().windows.is_empty() {
            let doc = snapshot(cx);
            autosave_write(&doc, cx);
        }
        let writer = cx.global::<Workspace>().writer.clone();
        // The journal's last trades too (macOS exits here, before `run` returns).
        let journal = crate::trading::Trading::try_global(cx).map(|t| t.journal.clone());
        let feeds = cx.try_global::<Feeds>().map(|f| f.0.clone());
        async move {
            // Feeds and connectors end their sessions (log out) while the files flush; all
            // bounded (`lines_feed::shutdown::QUIT_BUDGET`).
            let stopping = std::thread::Builder::new()
                .name("lines-quit".into())
                .spawn(move || {
                    lines_feed::shutdown::quit(feeds.as_ref(), lines_feed::shutdown::QUIT_BUDGET)
                });
            if let Some(w) = writer {
                w.flush(Duration::from_secs(3));
            }
            if let Some(j) = journal {
                j.flush(Duration::from_secs(3));
            }
            for tool in lines_feed::levels::draw_tools() {
                tool.flush();
            }
            if let Ok(s) = stopping {
                let _ = s.join();
            }
        }
    })
    .detach();
}

/// The last window closing saves everything first (including itself); other windows just go.
fn on_should_close(
    me: WindowHandle<WindowView>,
    root: &Entity<WindowView>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let last = cx.global::<Workspace>().windows.len() <= 1;
    if last {
        if let Some(doc) = snapshot_with(me, root, window, cx) {
            autosave_write(&doc, cx);
        }
        if let Some(w) = cx.global::<Workspace>().writer.clone() {
            w.flush(Duration::from_secs(3));
        }
    }
    cx.global_mut::<Workspace>()
        .windows
        .retain(|w| w.window_id() != me.window_id());
    true
}

/// The whole workspace as a document. `current` is the window whose update we are inside, if
/// any (it can't be updated through its handle).
fn snapshot_with(
    current: WindowHandle<WindowView>,
    root: &Entity<WindowView>,
    window: &mut Window,
    cx: &mut App,
) -> Option<WorkspaceDoc> {
    let ws = cx.global::<Workspace>();
    let (name, sync, sync_price, hidden_footer_links, show_perf_stats, show_latency_hud, windows) = (
        ws.name.clone(),
        ws.crosshair_sync,
        ws.crosshair_sync_price,
        ws.hidden_links
            .iter()
            .map(|k| k.key().to_owned())
            .chain(ws.hidden_links_unknown.iter().cloned())
            .collect::<Vec<String>>(),
        ws.show_perf_stats,
        ws.show_latency_hud,
        ws.windows.clone(),
    );
    let mut docs = Vec::new();
    for w in windows {
        let doc = if w.window_id() == current.window_id() {
            root.update(cx, |wv, cx| wv.doc(window, cx))
        } else {
            w.update(cx, |wv, window, cx| wv.doc(window, cx)).ok()?
        };
        docs.push(doc);
    }
    Some(WorkspaceDoc {
        name,
        crosshair_sync: sync,
        crosshair_sync_price: sync_price,
        hidden_footer_links,
        show_perf_stats,
        show_latency_hud,
        windows: docs,
    })
}

/// "Trades: show/hide on all charts": trade history on every open chart, in every window,
/// popped out or in a hidden tab (from outside any window update). Only `hidden` changes:
/// each chart keeps its lines, labels, accounts and period.
pub fn trades_on_all_charts(show: bool, cx: &mut App) {
    for (_, h) in all_panes(cx) {
        if let PaneHandle::Chart(chart) = h {
            chart.update(cx, |c, cx| {
                let t = c.trades_config().with_shown(show);
                c.set_trades(t, cx);
            });
        }
    }
}

/// The whole workspace as a document (from outside any window update).
/// Every pane in every window, with its id (diagnostics).
pub fn all_panes(cx: &App) -> Vec<(PaneId, PaneHandle)> {
    cx.global::<Workspace>()
        .windows
        .iter()
        .filter_map(|w| w.read(cx).ok())
        .flat_map(|wv| {
            wv.tabs
                .iter()
                .flat_map(|t| t.panes.iter().map(|(id, s)| (*id, s.handle.clone())))
                .collect::<Vec<_>>()
        })
        .collect()
}

pub fn snapshot(cx: &mut App) -> WorkspaceDoc {
    let ws = cx.global::<Workspace>();
    let (name, sync, sync_price, hidden_footer_links, show_perf_stats, show_latency_hud, windows) = (
        ws.name.clone(),
        ws.crosshair_sync,
        ws.crosshair_sync_price,
        ws.hidden_links
            .iter()
            .map(|k| k.key().to_owned())
            .chain(ws.hidden_links_unknown.iter().cloned())
            .collect::<Vec<String>>(),
        ws.show_perf_stats,
        ws.show_latency_hud,
        ws.windows.clone(),
    );
    let windows = windows
        .into_iter()
        .filter_map(|w| w.update(cx, |wv, window, cx| wv.doc(window, cx)).ok())
        .collect();
    WorkspaceDoc {
        name,
        crosshair_sync: sync,
        crosshair_sync_price: sync_price,
        hidden_footer_links,
        show_perf_stats,
        show_latency_hud,
        windows,
    }
}

fn autosave_write(doc: &WorkspaceDoc, cx: &mut App) {
    if doc.windows.is_empty() {
        return;
    }
    let Ok(bytes) = versioned::encode(&wsdoc::FORMAT, doc) else {
        return;
    };
    let ws = cx.global_mut::<Workspace>();
    let (Some(a), Some(w)) = (ws.autosave.as_mut(), ws.writer.as_ref()) else {
        return;
    };
    if a.last != bytes {
        a.last = bytes.clone();
        w.write(a.path.clone(), bytes);
    }
}

/// Look again at what's wrong with a trigger. Busy this instant: next time.
pub(crate) fn refresh_trigger_status(cx: &mut App) {
    // The footer's feeds and background work first: an unrelated busy lock never skips them.
    let prev = cx.global::<Workspace>().feed_words.clone();
    let last = cx.global::<Workspace>().safety.clone();
    let (safety, activity, words) = crate::footer::gather(cx, &prev, &last);
    {
        let ws = cx.global_mut::<Workspace>();
        ws.feed_words = words;
        if ws.safety != safety || ws.activity != activity {
            ws.safety = safety;
            ws.activity = activity;
            // Every footer, popped-out panes' too.
            notify_windows(cx);
        }
    }
    // A connector's logos strip (`crate::attribution`): every window, popped-out panes' too.
    if crate::attribution::refresh(cx) {
        let ws = cx.global::<Workspace>();
        let (mains, panes) = (ws.windows.clone(), ws.pane_windows.clone());
        for w in mains {
            let _ = w.update(cx, |_, _, cx| cx.notify());
        }
        for w in panes {
            let _ = w.update(cx, |_, _, cx| cx.notify());
        }
        if let Some(w) = cx
            .try_global::<crate::settings_view::SettingsWindowGlobal>()
            .and_then(|g| g.0)
        {
            let _ = w.update(cx, |_, _, cx| cx.notify());
        }
        if let Some(w) = cx
            .try_global::<crate::download_view::DownloadWindowGlobal>()
            .and_then(|g| g.0)
        {
            let _ = w.update(cx, |_, _, cx| cx.notify());
        }
    }
    let Some(trading) = crate::trading::Trading::try_global(cx) else {
        return;
    };
    // The chains a person can see: the active tab's shown panes in a window on screen, and
    // anything popped out.
    let mut shown: Vec<(lines_trading::AccountId, lines_core::ProductId)> = Vec::new();
    for w in cx.global::<Workspace>().windows.clone() {
        let _ = w.read_with(cx, |wv, cx| {
            for (i, tab) in wv.tabs.iter().enumerate() {
                let front = i == wv.active && wv.window_visible;
                for (id, pane) in &tab.panes {
                    let state = tab.state(*id);
                    let visible = state == PaneState::Detached || (front && state.is_shown());
                    if let (true, PaneHandle::Chain(c)) = (visible, &pane.handle)
                        && let Some(s) = c.read(cx).shows_triggers()
                    {
                        shown.push(s);
                    }
                }
            }
        });
    }
    let Some(st) = trading.cache.try_read() else {
        return;
    };
    let status = crate::chain_lines::trigger_status(
        st.triggers(),
        st.trigger_feeds_missing(),
        |account, product| shown.iter().any(|(a, p)| a == account && *p == product),
    );
    drop(st);
    let open = crate::positions_view::open_count(cx);
    // Updates: what a restart would interrupt, the chosen mode, and what to say.
    crate::update::refresh_activity(cx);
    let mode = crate::picker_view::settings(cx).updates;
    crate::update::set_mode(mode, cx);
    let update = crate::update::status_label(cx);
    let ws = cx.global_mut::<Workspace>();
    // Busy this instant: last time's count stands.
    let open = open.or(ws.open_positions);
    if ws.trigger_status != status || ws.open_positions != open || ws.update_label != update {
        ws.trigger_status = status;
        ws.open_positions = open;
        ws.update_label = update;
        notify_windows(cx);
    }
}

/// Keep the workspace's word on triggers fresh: a feed can go stale with nothing else changing.
pub fn start_trigger_watch(cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.update(refresh_trigger_status);
            cx.background_executor().timer(Duration::from_secs(1)).await;
        }
    })
    .detach();
}

/// Poll for pending agent connection approvals and keep the read-only workspace summary fresh
/// (decision 0040, M1). Does zero work while Agent Access is off.
pub fn start_agent_watch(cx: &mut App) {
    cx.spawn(async move |cx| {
        let mut last_pending_id: Option<u64> = None;
        let mut last_action_id: Option<u64> = None;
        let mut tick: u32 = 0;
        loop {
            let enabled = cx.update(|cx| {
                let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>() else {
                    return false;
                };
                if !rt.is_enabled() {
                    if last_pending_id.take().is_some() || last_action_id.take().is_some() {
                        cx.refresh_windows();
                    }
                    return false;
                }
                let cur_id = rt.pending_approval().map(|p| p.id);
                let cur_action_id = rt.pending_action().map(|a| a.id);
                if cur_id != last_pending_id
                    || cur_action_id != last_action_id
                    || (cur_action_id.is_some() && tick.is_multiple_of(5))
                {
                    last_pending_id = cur_id;
                    last_action_id = cur_action_id;
                    cx.refresh_windows();
                }
                if tick.is_multiple_of(5) && !cx.global::<Workspace>().windows.is_empty() {
                    let doc = snapshot(cx);
                    let summary = summarize_workspace_doc(&doc);
                    let charts: Vec<_> = all_chart_refs(cx)
                        .iter()
                        .filter_map(crate::agent::chart_indicators)
                        .take(lines_agent::MAX_CHARTS)
                        .collect();
                    if let Some(rt) = cx.try_global::<crate::agent::AgentRuntime>() {
                        rt.update_workspace_summary(summary);
                        rt.update_chart_indicators(charts);
                    }
                }
                true
            });
            tick = tick.wrapping_add(1);
            let wait = if enabled {
                Duration::from_millis(200)
            } else {
                Duration::from_millis(500)
            };
            cx.background_executor().timer(wait).await;
        }
    })
    .detach();
}

fn summarize_workspace_doc(doc: &WorkspaceDoc) -> lines_agent::WorkspaceSummary {
    let mut tab_count = 0usize;
    let mut panes = Vec::new();
    for win in &doc.windows {
        tab_count += win.tabs.len();
        for (ti, tab) in win.tabs.iter().enumerate() {
            let active_tab = ti == win.active_tab;
            for (pi, leaf) in tab.layout.leaves().into_iter().enumerate() {
                let symbol = leaf.target.as_ref().and_then(|t| {
                    t.symbol.clone().or_else(|| {
                        lines_feed::catalog::get(lines_core::ProductId(t.product))
                            .map(|p| p.symbol.to_owned())
                    })
                });
                let link_group = leaf.link;
                panes.push(lines_agent::PaneSummary {
                    kind: format!("{:?}", leaf.kind).to_lowercase(),
                    symbol,
                    source: leaf.source.clone(),
                    link_group,
                    active: active_tab && pi == tab.focused,
                });
            }
        }
    }
    lines_agent::WorkspaceSummary {
        workspace_name: if doc.name.is_empty() {
            None
        } else {
            Some(lines_agent::Untrusted::sanitize(&doc.name, 128))
        },
        window_count: doc.windows.len(),
        tab_count,
        pane_count: panes.len(),
        panes,
        active_feeds: Vec::new(),
    }
}

/// Snapshot the workspace every 2 s and save it when it changed (off the UI thread).
pub fn start_autosave(cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            cx.update(|cx| {
                if cx.global::<Workspace>().windows.is_empty() {
                    return;
                }
                let doc = snapshot(cx);
                autosave_write(&doc, cx);
            });
        }
    })
    .detach();
}

/// Save the open windows as workspace `name`, which is then the open one. Outside any window's
/// update: inside one, that window can't be read and would be missing from the file.
fn save_named(name: &str, cx: &mut App) {
    let mut doc = snapshot(cx);
    doc.name = name.to_owned();
    // The footers show the new name, or why not.
    cx.defer(notify_windows);
    let ws = cx.global_mut::<Workspace>();
    if doc.windows.len() != ws.windows.len() || doc.windows.is_empty() {
        ws.add_report(format!(
            "couldn't read every window: workspace {name} not saved"
        ));
        return;
    }
    let (Some(dir), Some(w)) = (ws.config_dir.clone(), ws.writer.clone()) else {
        ws.add_report("no config directory: workspace not saved".into());
        return;
    };
    match versioned::encode(&wsdoc::FORMAT, &doc) {
        Ok(bytes) => {
            ws.name = name.to_owned();
            ws.saved = Some(doc);
            w.write(persist::named_path(&dir, name), bytes);
            notice(format!("Saved workspace {name}"), cx);
        }
        Err(e) => ws.add_report(format!("couldn't save workspace {name}: {e}")),
    }
}

/// Save as, on another workspace's name.
fn replaces_text(name: &str) -> String {
    format!("{name} exists: Enter again replaces it")
}

/// Whether a workspace file `name` exists (or was just given to the writer).
fn named_exists(name: &str, cx: &App) -> bool {
    let ws = cx.global::<Workspace>();
    ws.saved.as_ref().is_some_and(|s| s.name == name)
        || ws
            .config_dir
            .as_deref()
            .is_some_and(|d| persist::named_path(d, name).exists())
}

/// A named or built-in workspace.
fn load_named(name: &str, cx: &mut App) -> Result<WorkspaceDoc, String> {
    if let Some(dir) = cx.global::<Workspace>().config_dir.clone() {
        let path = persist::named_path(&dir, name);
        if path.exists() {
            let l = versioned::load::<WorkspaceDoc>(&wsdoc::FORMAT, &path);
            if let Some(r) = l.report {
                cx.global_mut::<Workspace>().add_report(r.clone());
            }
            let mut doc = l.value.ok_or_else(|| format!("couldn't read {name}"))?;
            // Charts saved before studies were per symbol (decision 0039).
            let mut sets = crate::picker_view::settings(cx).symbol_studies.clone();
            if crate::symbol_studies::adopt_legacy(&mut doc, &mut sets) {
                crate::picker_view::update_settings(cx, |s| s.symbol_studies = sets);
                crate::symbol_studies::bump();
            }
            return Ok(doc);
        }
    }
    wsdoc::builtin(name).ok_or_else(|| format!("no workspace named {name:?}"))
}

/// Crosshair sync: chart `from` has `ev` under its pointer. Only the charts of its link group
/// are told (`tabstate::crosshair_peers`), and the price only those of the same product with
/// price sync on (`tabstate::syncs_price`).
fn forward_crosshair(from: PaneId, ev: CrosshairTime, cx: &mut App) {
    let ws = cx.global::<Workspace>();
    if !ws.crosshair_sync {
        return;
    }
    let (with_price, windows) = (ws.crosshair_sync_price, ws.windows.clone());
    cx.defer(move |cx| {
        let mut charts: Vec<(PaneId, PaneHandle)> = Vec::new();
        for w in &windows {
            if let Ok(wv) = w.read(cx) {
                charts.extend(
                    wv.tabs
                        .iter()
                        .flat_map(|t| t.panes.iter())
                        .filter(|(_, s)| s.handle.kind() == PaneKind::Chart)
                        .map(|(id, s)| (*id, s.handle.clone())),
                );
            }
        }
        let Some(link) = charts
            .iter()
            .find(|(id, _)| *id == from)
            .map(|(_, h)| h.link(cx))
        else {
            return;
        };
        for (id, h) in charts {
            if id == from || !tabstate::crosshair_peers(link, h.link(cx)) {
                continue;
            }
            let PaneHandle::Chart(e) = &h else { continue };
            let product = e.read(cx).product();
            let price = ev
                .price
                .filter(|_| tabstate::syncs_price(with_price, ev.product, product));
            h.set_synced_time(ev.time, price, cx);
        }
    });
}

fn clear_synced_times(cx: &mut App) {
    let windows = cx.global::<Workspace>().windows.clone();
    cx.defer(move |cx| {
        for w in windows {
            let charts: Vec<PaneHandle> = w
                .read(cx)
                .map(|wv| wv.tabs.iter().flat_map(|t| t.handles().cloned()).collect())
                .unwrap_or_default();
            for h in charts {
                h.set_synced_time(None, None, cx);
            }
        }
    });
}

/// The app's P&L display (menus show and set it).
/// What a key does in an open prompt before the prompt's own editing and moving.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum PromptKey {
    Close,
    /// Enter, Ctrl+Enter or the palette's Tab repeating while held: nothing.
    Held,
    /// Ctrl+Enter (âŒ˜Enter on macOS) on an order ticket: send it.
    Send,
    Enter,
    /// Tab in the palette: ask the local model now.
    AskAi,
    Other,
}

/// `k` in an open prompt (`palette`: the Commands menu, `ticket`: with an order card). The
/// send key is the platform's secondary modifier only (Ctrl, âŒ˜ on macOS, as
/// `commands::command_for`): Win+Enter is plain Enter.
fn prompt_key_action(k: &gpui::Keystroke, held: bool, palette: bool, ticket: bool) -> PromptKey {
    let m = k.modifiers;
    let secondary = if cfg!(target_os = "macos") {
        m.platform
    } else {
        m.control
    };
    match k.key.as_str() {
        "escape" => PromptKey::Close,
        "enter" if held => PromptKey::Held,
        "enter" if secondary && ticket => PromptKey::Send,
        "enter" => PromptKey::Enter,
        "tab" if palette && held => PromptKey::Held,
        "tab" if palette => PromptKey::AskAi,
        _ => PromptKey::Other,
    }
}

fn pnl_mode(cx: &App) -> crate::pnl::PnlDisplay {
    cx.try_global::<crate::picker_view::AppSettings>()
        .map(|s| s.settings.pnl_display)
        .unwrap_or_default()
}

/// `--context-menu` asked for what can't be shown: no image (a screenshot's failures exit
/// non-zero with no file).
fn shot_menu_failed(why: &str) -> ! {
    eprintln!("screenshot failed: --context-menu: {why}");
    std::process::exit(1)
}

/// The palette's list for `query` (`palette_rank::rank` with a fresh scorer: the palette isn't a
/// paint path).
fn palette_rank(
    items: &[Command],
    query: &str,
    history: &crate::palette_rank::PaletteHistory,
) -> Vec<Command> {
    crate::palette_rank::rank(
        items,
        query,
        history,
        &mut crate::picker::Searcher::default(),
    )
}

/// The journal's what-if: on/off, or one rule.
pub(crate) fn journal_what_if(
    v: &mut crate::journal_view::JournalView,
    p: Option<crate::journal_view::WhatIfPreset>,
    cx: &mut Context<crate::journal_view::JournalView>,
) {
    match p {
        Some(p) => v.toggle_preset(p, cx),
        None => v.toggle_what_if(cx),
    }
}

/// Run a journal filter command on a journal pane (main window or popped out); `false` when
/// the row picked is no longer listed.
pub(crate) fn journal_filter(
    v: &mut crate::journal_view::JournalView,
    f: crate::commands::JournalFilterCmd,
    cx: &mut Context<crate::journal_view::JournalView>,
) -> bool {
    use crate::commands::JournalFilterCmd as F;
    match f {
        F::All => {
            v.set_filter(None, cx);
            true
        }
        F::Next => {
            v.next_filter(cx);
            true
        }
        F::Pick(key) => v.pick_filter(key, cx),
    }
}

#[cfg(all(test, feature = "screenshot"))]
mod menu_tests;

#[cfg(test)]
mod prompt_key_tests {
    use super::{PromptKey, prompt_key_action};

    fn k(s: &'static str) -> gpui::Keystroke {
        gpui::Keystroke::parse(s).unwrap()
    }

    #[test]
    fn held_enter_and_tab_do_nothing_in_a_prompt() {
        let send = if cfg!(target_os = "macos") {
            "cmd-enter"
        } else {
            "ctrl-enter"
        };
        // A held Ctrl+Enter repeating never confirms a held order or sends a just-arrived
        // local AI ticket; a held Enter never stages twice; a held Tab never asks again.
        assert_eq!(
            prompt_key_action(&k(send), true, true, true),
            PromptKey::Held
        );
        assert_eq!(
            prompt_key_action(&k("enter"), true, true, true),
            PromptKey::Held
        );
        assert_eq!(
            prompt_key_action(&k("enter"), true, false, false),
            PromptKey::Held
        );
        assert_eq!(
            prompt_key_action(&k("tab"), true, true, false),
            PromptKey::Held
        );
        // First presses act.
        assert_eq!(
            prompt_key_action(&k(send), false, true, true),
            PromptKey::Send
        );
        assert_eq!(
            prompt_key_action(&k("enter"), false, true, true),
            PromptKey::Enter
        );
        assert_eq!(
            prompt_key_action(&k("tab"), false, true, false),
            PromptKey::AskAi
        );
        assert_eq!(
            prompt_key_action(&k("escape"), true, true, true),
            PromptKey::Close
        );
        // Without a ticket the send key is plain Enter.
        assert_eq!(
            prompt_key_action(&k(send), false, true, false),
            PromptKey::Enter
        );
    }

    #[test]
    fn only_the_platforms_secondary_modifier_sends() {
        // The other modifier (Win on Windows and Linux, Ctrl on macOS) is not the send key.
        let other = if cfg!(target_os = "macos") {
            "ctrl-enter"
        } else {
            "cmd-enter"
        };
        assert_eq!(
            prompt_key_action(&k(other), false, true, true),
            PromptKey::Enter
        );
    }
}
