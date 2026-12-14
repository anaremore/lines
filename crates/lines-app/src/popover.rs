//! Popovers: the studies menu, the timeframe and account lists, the pane/tab/column menus,
//! the drawing style editor.
//!
//! The rule (docs/invariants.md, lines-app UI): a click outside an open popover closes it and
//! does nothing else (no pan, no drawing selected, no order, no focus change in what was under
//! it); Esc closes it; inline edits not yet applied stay as a draft for the next open; and only
//! one popover is open at a time in the app.
//!
//! An open popover covers everything under it in its own window, Flatten and Cancel all
//! included (owner, 2026-11-10: no accidental flatten through a menu, no controls drawn over a
//! list): the first press outside it in that window only closes it. A popover in another OS
//! window covers nothing here: a press here closes it and acts at once
//! ([`press_closes_popover`]), and a window's popover closes when the window deactivates or
//! minimizes ([`window_deactivated`]). Their keys always act (`commands::emergency`) and close
//! it.
//!
//! [`outside_click`] is the click rule. A popover puts a transparent, occluding, window-wide
//! backdrop under itself ([`defer_backdrop`], deferred at `dropdown::BACKDROP_PRIORITY`, below
//! every list and menu), so the press reaches the backdrop and nothing under it. [`opened`] keeps one
//! popover open: it closes the previous one (in any pane or window). A new popover is one
//! [`Kind`], an [`opened`] call where it opens, and its list drawn through
//! `dropdown::dropdown(..).on_dismiss(..)` or, for a pop-up panel, [`floating`].

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, Context, Element, EntityId, Global, GlobalElementId,
    InspectorElementId, InteractiveElement, IntoElement, LayoutId, MouseDownEvent, Pixels, Styled,
    Window, div, point, px, size,
};

use crate::layout::Rect;

/// What an outside click does to the open popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dismiss {
    /// The click goes no further (nothing under the popover sees it). Always true.
    pub consume: bool,
}

/// A press at `point` (window logical px) while a popover is `open` with its parts at `rects`:
/// `Some` when it closes the popover (outside every part), `None` when the popover is shut or
/// the press is on one of its parts (they handle their own clicks).
pub fn outside_click(open: bool, point: (f32, f32), rects: &[Rect]) -> Option<Dismiss> {
    if !open || rects.iter().any(|r| r.contains(point.0, point.1)) {
        return None;
    }
    Some(Dismiss { consume: true })
}

/// A key that closes the open popover: Esc (whatever the popover is in the middle of; its
/// state stays as a draft where it has one).
pub fn closes_on_key(key: &str) -> bool {
    key == "escape"
}

/// Close a popover that keeps a draft: its state moves to `draft`. False if it was shut.
pub fn shut<T>(open: &mut Option<T>, draft: &mut Option<T>) -> bool {
    match open.take() {
        Some(m) => {
            *draft = Some(m);
            true
        }
        None => false,
    }
}

/// Open a popover that keeps a draft: the draft if there is one, else a fresh state.
pub fn reopen<T: Default>(draft: &mut Option<T>) -> T {
    draft.take().unwrap_or_default()
}

/// Which popover of its owner (a pane or window view) is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Studies,
    Timeframe,
    Account,
    /// A pane, tab, column or detached-pane menu (`crate::menu`); a main window's prompt (the
    /// command palette, Open, Save as, Rename tab, Go to, a list) with its menu; a pane's symbol
    /// picker (`crate::picker_view`). None of them is a chart's own popover.
    Menu,
    /// A chart's drawing style editor (`crate::style_editor`).
    StyleEditor,
    /// The orders of a chart's group tag (`crate::order_group_view`).
    OrderGroup,
    /// The journal's tag editor (`crate::journal_tags`).
    JournalTags,
}

/// The one open popover, as a pure value: `K` names a popover (owner and kind).
#[derive(Debug)]
pub struct Slot<K> {
    open: Option<K>,
}

impl<K> Default for Slot<K> {
    fn default() -> Self {
        Slot { open: None }
    }
}

impl<K: Copy + PartialEq> Slot<K> {
    /// `k` opened: the popover to close, if another one was open.
    pub fn open(&mut self, k: K) -> Option<K> {
        self.open.replace(k).filter(|prev| *prev != k)
    }

    /// `k` closed (no change if another one is open now).
    pub fn close(&mut self, k: K) {
        if self.open == Some(k) {
            self.open = None;
        }
    }

    pub fn current(&self) -> Option<K> {
        self.open
    }
}

type Key = (EntityId, Kind);
type Closer = Box<dyn FnOnce(&mut App)>;
type Probe = Box<dyn Fn(&App) -> bool>;

/// The app's open popover and how to close it.
#[derive(Default)]
struct Open {
    slot: Slot<Key>,
    close: Option<Closer>,
    /// Whether the slot's popover is really still open: its view's own state, read through
    /// `opened`'s `is_open` (an entry can be stale: a popover shut by a path that skipped
    /// [`closed`]).
    is_open: Option<Probe>,
    /// The OS window it opened in (the window of the input that opened it,
    /// [`note_input_window`]); `None` when unknown, read as "could be this one".
    window: Option<gpui::WindowId>,
}

impl Global for Open {}

thread_local! {
    /// The window of the latest press or key (noted by each window's root before its panes see
    /// it): where a popover opening now opens, and where a press now lands.
    static INPUT_WINDOW: std::cell::Cell<Option<gpui::WindowId>> =
        const { std::cell::Cell::new(None) };
}

/// A press or key is reaching window `id` (each window's root calls this in its capture
/// phase, before any pane sees the input).
pub fn note_input_window(id: gpui::WindowId) {
    INPUT_WINDOW.with(|w| w.set(Some(id)));
}

fn input_window() -> Option<gpui::WindowId> {
    INPUT_WINDOW.with(|w| w.get())
}

/// What a press on an order control (or a DOM, chart or chain) does with a popover open in
/// `popover`'s window when the press lands in `press`'s: `true` consumes it (same window, or
/// either unknown: the safe reading), `false` lets it act (another OS window: nothing of that
/// popover is under the pointer here).
pub fn press_is_covered(popover: Option<gpui::WindowId>, press: Option<gpui::WindowId>) -> bool {
    match (popover, press) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Window `id` deactivated or minimized: its open popover closes (a menu left open behind
/// another window would take a later press there).
pub fn window_deactivated(id: gpui::WindowId, cx: &mut App) {
    if cx
        .try_global::<Open>()
        .is_some_and(|g| g.close.is_some() && g.window == Some(id))
    {
        close_any(cx);
    }
}

/// The view's popover `kind` just opened: any other open popover (this view's, another pane's,
/// another window's) closes. `close` closes this one when the next popover opens; it must do
/// nothing if this one is already shut. It runs after the current update (never re-entrantly).
/// `is_open` reads, from the view's own state, whether this popover is still open: a press
/// elsewhere asks it before treating the press as a dismiss ([`press_closes_popover`]).
pub fn opened<V: 'static>(
    cx: &mut Context<V>,
    kind: Kind,
    close: fn(&mut V, &mut Context<V>),
    is_open: fn(&V) -> bool,
) {
    let probe = cx.weak_entity();
    opened_with(cx, kind, close, move |cx: &App| {
        probe.upgrade().is_some_and(|v| is_open(v.read(cx)))
    });
}

/// [`opened`] with the open state read some other way (a part of the view, the symbol picker,
/// that keeps its own: `is_open` must not read the view itself, which may be updating).
pub fn opened_with<V: 'static>(
    cx: &mut Context<V>,
    kind: Kind,
    close: fn(&mut V, &mut Context<V>),
    is_open: impl Fn(&App) -> bool + 'static,
) {
    let key = (cx.entity_id(), kind);
    let weak = cx.weak_entity();
    let probe = weak.clone();
    let g = cx.default_global::<Open>();
    let prev = g.slot.open(key).and(g.close.take());
    g.window = input_window();
    g.close = Some(Box::new(move |cx: &mut App| {
        let _ = weak.update(cx, close);
    }));
    // A dropped view's popover is never open, whatever `is_open` kept (a closed pane's picker).
    g.is_open = Some(Box::new(move |cx: &App| {
        probe.upgrade().is_some() && is_open(cx)
    }));
    if let Some(prev) = prev {
        cx.defer(prev);
    }
}

/// The view's popover `kind` closed (keeps the slot exact; a stale entry is harmless, since
/// closing a shut popover does nothing).
pub fn closed<V: 'static>(cx: &mut Context<V>, kind: Kind) {
    mark_moved_under_pointer();
    let key = (cx.entity_id(), kind);
    if let Some(g) = cx.try_global::<Open>()
        && g.slot.current() == Some(key)
    {
        let g = cx.global_mut::<Open>();
        g.slot.close(key);
        g.close = None;
        g.is_open = None;
        g.window = None;
    }
}

/// A handler that closes a popover (from `cx.listener`).
pub type OnDismiss = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;

/// Call in prepaint, just before deferring a popover at `priority`: a transparent backdrop
/// over the whole window, under the popover and over everything else, that takes any press
/// outside `rects` and closes the popover with `dismiss` (consumed: [`outside_click`]).
pub fn defer_backdrop(
    window: &mut Window,
    cx: &mut App,
    priority: usize,
    rects: &[Rect],
    dismiss: OnDismiss,
) {
    let rects: Vec<Rect> = rects.to_vec();
    let v = window.viewport_size();
    let mut backdrop = div()
        .occlude()
        .w(v.width)
        .h(v.height)
        .on_any_mouse_down(move |ev: &MouseDownEvent, window, cx| {
            let p = (f32::from(ev.position.x), f32::from(ev.position.y));
            if let Some(d) = outside_click(true, p, &rects) {
                if d.consume {
                    cx.stop_propagation();
                }
                mark_dismissing();
                dismiss(ev, window, cx);
            }
        })
        .into_any_element();
    backdrop.layout_as_root(
        size(
            AvailableSpace::Definite(v.width),
            AvailableSpace::Definite(v.height),
        ),
        window,
        cx,
    );
    window.defer_draw(backdrop, point(px(0.0), px(0.0)), priority, None);
}

thread_local! {
    static DISMISSING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Where and when a first press landed.
type FirstPress = (f32, f32, std::time::Instant);

thread_local! {
    /// Where the last first press that reached an order control landed, until something under the
    /// pointer goes or moves.
    static FIRST_PRESS: std::cell::Cell<Option<FirstPress>> = const { std::cell::Cell::new(None) };
}

/// Note that what was under the pointer has gone or moved (a list closed, a menu item ran, a pane
/// changed size): a double-click's second press was aimed at it, not at what is there now.
pub fn mark_moved_under_pointer() {
    FIRST_PRESS.with(|f| f.set(None));
}

/// How far apart a double-click's presses can be (the system's own limit is a few pixels).
const SAME_SPOT: f32 = 8.0;

/// How old a first press can be and still be this double-click's. Generous for a normal
/// double-click; a slower one's second press does nothing, the safe way to be wrong.
const FIRST_PRESS_AGE: std::time::Duration = std::time::Duration::from_secs(1);

/// One press's verdict: whether to do nothing. A first press always acts and is remembered. A
/// second may act only if a first press that reached an order control landed on the same spot just
/// now and nothing has moved since. Anything else is safe by default: a list or button that closed
/// on the first press, or a control that has taken its place, needs no list of its own here.
///
/// An order control stays refused for the whole run of presses, until a pause makes the next a
/// first press again. An exit (`exit`) is refused only once: the refused press is remembered, so a
/// trader pressing Flatten again and again after a near miss gets it on the next press.
fn refuse_press(
    first: &mut Option<FirstPress>,
    click_count: usize,
    at: (f32, f32),
    now: std::time::Instant,
    exit: bool,
) -> bool {
    if click_count <= 1 {
        *first = Some((at.0, at.1, now));
        return false;
    }
    let refused = !first.is_some_and(|(x, y, when)| {
        (x - at.0).abs() <= SAME_SPOT
            && (y - at.1).abs() <= SAME_SPOT
            && now.saturating_duration_since(when) <= FIRST_PRESS_AGE
    });
    if !refused || exit {
        *first = Some((at.0, at.1, now));
    }
    refused
}

fn press_verdict(click_count: usize, at: gpui::Point<gpui::Pixels>, exit: bool) -> bool {
    let at = (f32::from(at.x), f32::from(at.y));
    FIRST_PRESS.with(|f| {
        let mut first = f.get();
        let refused = refuse_press(&mut first, click_count, at, std::time::Instant::now(), exit);
        f.set(first);
        refused
    })
}

/// Called by every press that can send an order or set what one uses: whether to do nothing.
pub fn second_press(click_count: usize, at: gpui::Point<gpui::Pixels>) -> bool {
    press_verdict(click_count, at, false)
}

/// The same for Flatten and Cancel all, which are refused at most once in a run of presses.
pub fn second_press_exit(click_count: usize, at: gpui::Point<gpui::Pixels>) -> bool {
    press_verdict(click_count, at, true)
}

/// A backdrop just took a press: its release is the dismiss's too, and finishes nothing (a
/// drawing waiting for its second point). Cleared by the next press a pane sees.
pub fn mark_dismissing() {
    mark_moved_under_pointer();
    DISMISSING.with(|d| d.set(true));
}

/// Whether the press now being released was a dismiss ([`mark_dismissing`]).
pub fn dismissing() -> bool {
    DISMISSING.with(|d| d.get())
}

/// A pane took a press of its own: releases are its again.
pub fn clear_dismissing() {
    DISMISSING.with(|d| d.set(false));
}

/// Close whatever popover is open, in any pane or window (Flatten or Cancel all from its key,
/// an order control's press). Whether one was open.
pub fn close_any(cx: &mut App) -> bool {
    if cx.try_global::<Open>().is_some_and(|g| g.close.is_some()) {
        mark_moved_under_pointer();
        let g = cx.global_mut::<Open>();
        let close = g.close.take();
        g.is_open = None;
        g.window = None;
        g.slot = Slot::default();
        if let Some(close) = close {
            cx.defer(close);
        }
        return true;
    }
    false
}

/// An order control's press (Flatten, Cancel all, Buy, Sell, Stop all, a position's Flatten),
/// or a press on a DOM or chart, with another view's popover open (another pane's, another
/// window's). In the popover's own window its backdrop takes the press first; this covers the
/// rest. Asks the popover's view whether it is really open (a stale entry is dropped and the
/// press acts).
///
/// - The popover is in this press's OS window (or either window is unknown): the press only
///   closes it and does nothing else, its release included (owner, 2026-11-10). `true`: stop.
/// - It is in another OS window: it closes and the press acts at once (`false`), with nothing
///   remembered against it, so Flatten or Cancel all here is one press: nothing of that popover
///   is under the pointer here.
///
/// The view's own popover is left to its backdrop and its own fallback.
pub fn press_closes_popover<V: 'static>(cx: &mut Context<V>) -> bool {
    let here = cx.entity_id();
    let Some(g) = cx.try_global::<Open>() else {
        return false;
    };
    let Some((owner, _)) = g.slot.current() else {
        return false;
    };
    if owner == here {
        return false;
    }
    // The popover's view isn't the one being updated here, so it can be read.
    let open = g.is_open.as_ref().is_some_and(|f| f(cx));
    let covered = press_is_covered(g.window, input_window());
    if !open {
        let g = cx.global_mut::<Open>();
        g.slot = Slot::default();
        g.close = None;
        g.is_open = None;
        g.window = None;
        return false;
    }
    close_any(cx);
    if !covered {
        return false;
    }
    mark_dismissing();
    true
}

// ---- floating panels ----------------------------------------------------------------------

/// A pop-up panel, drawn by [`floating`] with a title bar (grip, title, ×) that drags it.
/// Each kind remembers where it was dragged to (`Settings::panel_places`, window logical px),
/// shared by every pane and window, and is kept inside the window every frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Panel {
    Palette,
    Picker,
    OpenWorkspace,
    SaveAs,
    Studies,
    StyleEditor,
    OrderGroup,
    /// The replay bar's Go to (`crate::replay_bar`).
    GoTo,
    /// Rename tab.
    RenameTab,
    /// The journal's tag editor (`crate::journal_tags`).
    JournalTags,
    /// In-app agent connection approval card (decision 0040, M1).
    AgentApproval,
}

impl Panel {
    /// Every kind (screenshots' `--panel-at`, tests).
    #[cfg_attr(not(any(test, feature = "screenshot")), allow(dead_code))]
    pub const ALL: [Panel; 11] = [
        Panel::Palette,
        Panel::Picker,
        Panel::OpenWorkspace,
        Panel::SaveAs,
        Panel::Studies,
        Panel::StyleEditor,
        Panel::OrderGroup,
        Panel::GoTo,
        Panel::RenameTab,
        Panel::JournalTags,
        Panel::AgentApproval,
    ];

    /// Its key in `Settings::panel_places`.
    pub fn key(self) -> &'static str {
        match self {
            Panel::Palette => "palette",
            Panel::Picker => "picker",
            Panel::OpenWorkspace => "open_workspace",
            Panel::SaveAs => "save_as",
            Panel::Studies => "studies",
            Panel::StyleEditor => "style_editor",
            Panel::OrderGroup => "order_group",
            Panel::GoTo => "go_to",
            Panel::RenameTab => "rename_tab",
            Panel::JournalTags => "journal_tags",
            Panel::AgentApproval => "agent_approval",
        }
    }
}

/// Whole rows a wheel moves a panel's list by: `dy` (px, positive = up) added to what earlier
/// small deltas left over (`carry`), a row per `line` px. Positive rows move down the list.
pub fn wheel_steps(carry: &mut f32, dy: f32, line: f32) -> isize {
    if line <= 0.0 {
        return 0;
    }
    *carry += dy;
    let n = (*carry / line).trunc();
    *carry -= n * line;
    -(n as isize)
}

/// What earlier small wheel deltas left over, kept apart per kind of delta: a pixel leftover
/// is never read as lines (a touchpad, which reports pixels, then a smooth wheel, lines).
/// Lines a high-resolution wheel's fractions add up to per physical notch (the system's
/// default 3 lines per notch; GPUI reports a smooth wheel's notch as that many lines in
/// fractions).
pub const NOTCH_LINES: f32 = 3.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WheelCarry {
    px: f32,
    lines: f32,
}

impl WheelCarry {
    /// A line-based event (`lines` > 0: up; a mouse wheel, smooth or not) as rows: a notch is
    /// one row, whatever the system's lines per notch. A classic wheel reports a whole notch
    /// at once ([`NOTCH_LINES`] or more, or at least a line): one row. A high-resolution wheel
    /// reports a notch in fractions (0.25 to 0.75 lines, adding up to the system's 3 lines):
    /// they add up, a row per [`NOTCH_LINES`].
    pub fn lines(&mut self, lines: f32) -> isize {
        self.px = 0.0;
        if lines.abs() >= 1.0 {
            self.lines = 0.0;
            return if lines > 0.0 { -1 } else { 1 };
        }
        // A turn the other way starts afresh.
        if self.lines * lines < 0.0 {
            self.lines = 0.0;
        }
        wheel_steps(&mut self.lines, lines, NOTCH_LINES)
    }

    /// A pixel-based event (`dy` px, > 0: up; a precision touchpad) as rows, a row per `line`
    /// px.
    pub fn pixels(&mut self, dy: f32, line: f32) -> isize {
        self.lines = 0.0;
        wheel_steps(&mut self.px, dy, line)
    }
}

thread_local! {
    static WHEEL_CARRY: std::cell::Cell<WheelCarry> =
        const { std::cell::Cell::new(WheelCarry { px: 0.0, lines: 0.0 }) };
}

/// A wheel event over a panel's list as rows ([`WheelCarry`]).
pub fn wheel_rows(ev: &gpui::ScrollEvent, window: &Window) -> isize {
    WHEEL_CARRY.with(|c| {
        let mut carry = c.get();
        let n = match ev.delta {
            gpui::ScrollDelta::Lines(l) => carry.lines(l.y),
            gpui::ScrollDelta::Pixels(p) => {
                carry.pixels(f32::from(p.y), f32::from(window.line_height()))
            }
        };
        c.set(carry);
        n
    })
}

/// A 16 px fade over the bottom of a panel's list (`bg`: the list's background) while rows go
/// on past its end: a scroll cue, not a UI state (no state token), as a dropdown's list has.
/// The list is its positioned parent.
pub fn bottom_fade(bg: gpui::Hsla) -> gpui::Div {
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .h(crate::zoom::ui(16.0))
        .bg(gpui::linear_gradient(
            180.0,
            gpui::linear_color_stop(gpui::Hsla { a: 0.0, ..bg }, 0.0),
            gpui::linear_color_stop(bg, 1.0),
        ))
}

/// The title bar's height at 100 % (logical px): the × keeps its 20 px hit box.
pub const TITLE_H: f32 = 24.0;

/// The title bar's height at the UI zoom (never under [`TITLE_H`]).
pub fn title_h() -> f32 {
    crate::zoom::f(TITLE_H).max(TITLE_H)
}

/// `origin` moved so a panel of `size` lies inside `window` (all logical px). A panel bigger
/// than the window keeps its top-left (the title bar) on screen.
pub fn clamp_place(origin: (f32, f32), size: (f32, f32), window: (f32, f32)) -> (f32, f32) {
    let fit = |at: f32, len: f32, room: f32| at.min(room - len).max(0.0);
    (
        fit(origin.0, size.0, window.0),
        fit(origin.1, size.1, window.1),
    )
}

/// Where a panel goes: where it was dragged to (`saved`), else where it opens (`natural`),
/// kept inside the window.
pub fn panel_place(
    saved: Option<(f32, f32)>,
    natural: (f32, f32),
    size: (f32, f32),
    window: (f32, f32),
) -> (f32, f32) {
    clamp_place(saved.unwrap_or(natural), size, window)
}

/// A drag in progress: the panel, the pointer's offset from its top-left, and where it is.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PanelDrag {
    panel: Panel,
    grab: (f32, f32),
    at: (f32, f32),
    /// Where the press was, and whether the pointer has since gone further than a click's slop.
    press: (f32, f32),
    moved: bool,
    /// The panel's size and the window's, as last drawn: a release keeps the place clamped.
    room: Option<((f32, f32), (f32, f32))>,
}

/// How far a press may wander and stay a click (logical px): a click on the title bar keeps
/// no place.
const DRAG_SLOP: f32 = 3.0;

impl PanelDrag {
    fn start(panel: Panel, pointer: (f32, f32), at: (f32, f32)) -> PanelDrag {
        PanelDrag {
            panel,
            grab: (pointer.0 - at.0, pointer.1 - at.1),
            at,
            press: pointer,
            moved: false,
            room: None,
        }
    }

    /// The pointer moved with the left button held: the panel follows it, once it has gone
    /// past a click's slop.
    fn follow(self, pointer: (f32, f32)) -> PanelDrag {
        let far = (pointer.0 - self.press.0)
            .abs()
            .max((pointer.1 - self.press.1).abs())
            > DRAG_SLOP;
        if !(self.moved || far) {
            return self;
        }
        PanelDrag {
            at: (pointer.0 - self.grab.0, pointer.1 - self.grab.1),
            moved: true,
            ..self
        }
    }

    /// The drag ended (a release, or a move with no button held: a release the window
    /// missed): the place to keep, only if it moved, kept inside the window as last drawn.
    fn end(self) -> Option<(i32, i32)> {
        if !self.moved {
            return None;
        }
        let at = match self.room {
            Some((size, window)) => clamp_place(self.at, size, window),
            None => self.at,
        };
        Some((at.0.round() as i32, at.1.round() as i32))
    }
}

/// Forget any drag in progress (Reset pop-up panel positions: a drag whose release was missed
/// must not bring a place back).
pub fn forget_drag() {
    PANEL_DRAG.with(|d| d.set(None));
}

/// End `panel`'s drag, keeping its place if it moved.
fn end_drag(panel: Panel, cx: &mut App) {
    let Some(d) = dragged(panel) else {
        return;
    };
    PANEL_DRAG.with(|c| c.set(None));
    if let Some(at) = d.end() {
        crate::picker_view::update_settings(cx, |s| {
            s.panel_places.insert(panel.key().to_owned(), at);
        });
    }
}

thread_local! {
    static PANEL_DRAG: std::cell::Cell<Option<PanelDrag>> = const { std::cell::Cell::new(None) };
}

fn dragged(panel: Panel) -> Option<PanelDrag> {
    PANEL_DRAG.with(|d| d.get()).filter(|d| d.panel == panel)
}

fn saved_place(panel: Panel, cx: &App) -> Option<(f32, f32)> {
    if let Some(d) = dragged(panel) {
        return Some(d.at);
    }
    crate::picker_view::settings(cx)
        .panel_places
        .get(panel.key())
        .map(|&(x, y)| (x as f32, y as f32))
}

type Dismisser = std::rc::Rc<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;

thread_local! {
    /// Where each floating panel was last drawn (window px).
    static PLACED: std::cell::RefCell<Vec<(Panel, Rect)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Where `panel` was last drawn (window px), if it has been.
pub fn placed(panel: Panel) -> Option<Rect> {
    PLACED.with_borrow(|p| p.iter().find(|(q, _)| *q == panel).map(|(_, r)| *r))
}

/// `content` in a panel frame: a title bar above it (a grip and `title`, draggable; a × that
/// closes it with `dismiss`), drawn over the window at `dropdown::PRIORITY` with
/// [`defer_backdrop`] under it, so a press outside closes it too and does nothing else. A drag
/// never closes it. Where `content`'s own style puts it (e.g. absolute in a pane) is where it
/// opens until it is dragged ([`panel_place`]).
pub fn floating(
    panel: Panel,
    title: impl Into<gpui::SharedString>,
    theme: &crate::theme::Theme,
    content: impl IntoElement,
    dismiss: OnDismiss,
) -> Floating {
    Floating {
        panel,
        title: title.into(),
        theme: *theme,
        content: Some(content.into_any_element()),
        dismiss: Some(std::rc::Rc::from(dismiss)),
        priority: crate::dropdown::PRIORITY,
    }
}

pub struct Floating {
    priority: usize,
    panel: Panel,
    title: gpui::SharedString,
    theme: crate::theme::Theme,
    content: Option<AnyElement>,
    dismiss: Option<Dismisser>,
}

impl IntoElement for Floating {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

/// Where a panel drawn at `priority` puts its backdrop: just under it, never below
/// `dropdown::BACKDROP_PRIORITY`.
pub fn backdrop_priority(priority: usize) -> usize {
    priority
        .saturating_sub(1)
        .max(crate::dropdown::BACKDROP_PRIORITY)
}

impl Floating {
    /// Drawn at this deferred priority instead of `dropdown::PRIORITY` (the workspace's
    /// prompts sit above header dropdowns).
    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }

    fn title_bar(&self, width: Pixels, at: (f32, f32), dismiss: Dismisser) -> AnyElement {
        use gpui::{MouseButton, ParentElement};
        let t = self.theme;
        let panel = self.panel;
        div()
            .id(("panel-title", panel as u64))
            .occlude()
            .w(width)
            .h(px(title_h()))
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .pl_2()
            .pr(px(2.0))
            .bg(t.panel)
            .border_1()
            .border_b_0()
            .border_color(t.axis_line)
            .rounded_t_md()
            .text_size(crate::zoom::ui(12.0))
            .cursor_grab()
            .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, _| {
                let p = (f32::from(ev.position.x), f32::from(ev.position.y));
                PANEL_DRAG.with(|d| d.set(Some(PanelDrag::start(panel, p, at))));
                window.refresh();
            })
            // A click released before the frame that listens for the drag: nothing to keep.
            .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                end_drag(panel, cx);
                window.refresh();
            })
            .child(div().flex_none().text_color(t.text_dim).child("⠿"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(t.text_main)
                    .child(self.title.clone()),
            )
            .child(
                crate::icons::button(
                    ("panel-close", panel as u64),
                    crate::icons::Icon::Close,
                    &format!("Close {}", self.title),
                    None,
                    false,
                    &t,
                )
                .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                    cx.stop_propagation();
                    mark_dismissing();
                    PANEL_DRAG.with(|d| d.set(None));
                    dismiss(ev, window, cx);
                }),
            )
            .into_any_element()
    }
}

impl Element for Floating {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let content = self.content.as_mut().expect("laid out once");
        (content.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let (Some(content), Some(dismiss)) = (self.content.take(), self.dismiss.take()) else {
            return;
        };
        let v = window.viewport_size();
        let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let natural = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
        let at = panel_place(
            saved_place(self.panel, cx),
            natural,
            (w, h + title_h()),
            (f32::from(v.width), f32::from(v.height)),
        );
        // A drag keeps the place as drawn (inside the window), which is what a release saves.
        if let Some(mut d) = dragged(self.panel) {
            d.at = at;
            d.room = Some((
                (w, h + title_h()),
                (f32::from(v.width), f32::from(v.height)),
            ));
            PANEL_DRAG.with(|c| c.set(Some(d)));
        }
        let rect = Rect::new(at.0, at.1, w, h + title_h());
        let placed = self.panel;
        PLACED.with_borrow_mut(|p| {
            p.retain(|(q, _)| *q != placed);
            p.push((placed, rect));
        });
        let close = dismiss.clone();
        let panel = self.panel;
        let close: OnDismiss = Box::new(move |ev, window, cx| {
            if dragged(panel).is_some() {
                PANEL_DRAG.with(|d| d.set(None));
            }
            close(ev, window, cx)
        });
        // Just under the panel: a panel raised above the header lists (a prompt) has its
        // backdrop over them too, so nothing draws between the two.
        let priority = self.priority;
        defer_backdrop(window, cx, backdrop_priority(priority), &[rect], close);
        let mut bar = self.title_bar(bounds.size.width, at, dismiss);
        bar.layout_as_root(
            size(
                AvailableSpace::Definite(bounds.size.width),
                AvailableSpace::Definite(px(title_h())),
            ),
            window,
            cx,
        );
        window.defer_draw(bar, point(px(at.0), px(at.1)), priority, None);
        // As `gpui::deferred`, moved from where its own layout put it to under the title bar.
        let offset =
            window.element_offset() + point(px(at.0 - natural.0), px(at.1 + title_h() - natural.1));
        window.defer_draw(content, offset, priority, None);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        _cx: &mut App,
    ) {
        // While this panel is dragged it follows the pointer anywhere in the window; a release
        // keeps the place (the drag never reaches the backdrop: a move or release isn't a press).
        let panel = self.panel;
        if dragged(panel).is_none() {
            return;
        }
        window.on_mouse_event(move |ev: &gpui::MouseMoveEvent, phase, window, cx| {
            if phase != gpui::DispatchPhase::Capture {
                return;
            }
            let Some(g) = dragged(panel) else {
                return;
            };
            if ev.pressed_button != Some(gpui::MouseButton::Left) {
                // The release never reached the window (it closed mid-drag, focus left).
                end_drag(panel, cx);
            } else {
                let p = (f32::from(ev.position.x), f32::from(ev.position.y));
                PANEL_DRAG.with(|d| d.set(Some(g.follow(p))));
            }
            window.refresh();
        });
        window.on_mouse_event(move |_: &gpui::MouseUpEvent, phase, window, cx| {
            if phase != gpui::DispatchPhase::Capture || dragged(panel).is_none() {
                return;
            }
            end_drag(panel, cx);
            window.refresh();
        });
    }
}

#[cfg(test)]
mod panel_tests {
    use super::*;

    /// A panel stays inside the window: pulled back from every edge, and one bigger than the
    /// window keeps its title bar on screen.
    #[test]
    fn a_panel_is_kept_inside_the_window() {
        let win = (1000.0, 600.0);
        assert_eq!(
            clamp_place((100.0, 50.0), (300.0, 200.0), win),
            (100.0, 50.0)
        );
        assert_eq!(
            clamp_place((900.0, 500.0), (300.0, 200.0), win),
            (700.0, 400.0)
        );
        assert_eq!(clamp_place((-40.0, -10.0), (300.0, 200.0), win), (0.0, 0.0));
        assert_eq!(clamp_place((50.0, 50.0), (1200.0, 900.0), win), (0.0, 0.0));
        // After the window shrinks (or moves to a smaller monitor) the same place is pulled in.
        assert_eq!(
            clamp_place((700.0, 400.0), (300.0, 200.0), (800.0, 500.0)),
            (500.0, 300.0)
        );
    }

    /// Where it was dragged wins over where it opens; with none, where it opens.
    #[test]
    fn a_dragged_place_is_remembered() {
        let win = (1000.0, 600.0);
        let size = (300.0, 200.0);
        assert_eq!(panel_place(None, (20.0, 30.0), size, win), (20.0, 30.0));
        assert_eq!(
            panel_place(Some((400.0, 100.0)), (20.0, 30.0), size, win),
            (400.0, 100.0)
        );
        assert_eq!(
            panel_place(Some((990.0, 590.0)), (20.0, 30.0), size, win),
            (700.0, 400.0)
        );
    }

    /// A wheel notch is a row; a trackpad's small deltas add up to one.
    #[test]
    fn the_wheel_moves_whole_rows() {
        let mut carry = 0.0;
        assert_eq!(wheel_steps(&mut carry, -20.0, 20.0), 1, "down a row");
        assert_eq!(wheel_steps(&mut carry, 40.0, 20.0), -2, "up two");
        assert_eq!(wheel_steps(&mut carry, -7.0, 20.0), 0);
        assert_eq!(wheel_steps(&mut carry, -7.0, 20.0), 0);
        assert_eq!(
            wheel_steps(&mut carry, -7.0, 20.0),
            1,
            "small deltas add up"
        );
        assert_eq!(wheel_steps(&mut carry, -7.0, 0.0), 0);
    }

    /// A notch is one row whatever the system's lines per notch.
    #[test]
    fn a_notch_is_one_row() {
        let mut c = WheelCarry::default();
        assert_eq!(c.lines(3.0), -1);
        assert_eq!(c.lines(-3.0), 1);
        assert_eq!(c.lines(0.0), 0);
        // A high-resolution wheel's quarter lines: twelve make a notch, one row.
        let steps: isize = (0..24).map(|_| c.lines(-0.25)).sum();
        assert_eq!(steps, 2);
        // A whole notch after a partial one: one row, the partial dropped.
        c.lines(-0.5);
        assert_eq!(c.lines(-1.0), 1);
        assert_eq!(c, WheelCarry::default());
    }

    /// A high-resolution notch in uneven fractions (0.25 to 0.75 lines, adding up to 3): one
    /// row per notch, never three.
    #[test]
    fn a_high_resolution_notch_is_one_row() {
        let mut c = WheelCarry::default();
        for notch in 1..=4 {
            let steps: isize = [-0.75, -0.25, -0.5, -0.75, -0.25, -0.5]
                .into_iter()
                .map(|l| c.lines(l))
                .sum();
            assert_eq!(steps, 1, "notch {notch}");
        }
        // Up: the other way, one row per notch, the leftover of the other way dropped.
        c.lines(-0.5);
        let steps: isize = [0.75, 0.75, 0.75, 0.75]
            .into_iter()
            .map(|l| c.lines(l))
            .sum();
        assert_eq!(steps, -1);
    }

    /// A touchpad's pixel leftover is never read as lines: a wheel step after it moves by its
    /// own measure (not 14 rows the other way).
    #[test]
    fn pixel_and_line_leftovers_stay_apart() {
        let mut c = WheelCarry::default();
        assert_eq!(c.pixels(15.0, 20.0), 0, "under a row");
        assert_eq!(c.lines(-0.125), 0);
        assert_eq!(
            c.pixels(-15.0, 20.0),
            0,
            "the line leftover isn't read as pixels"
        );
        assert_eq!(c.pixels(-25.0, 20.0), 2);
    }

    /// A drag follows the pointer by where it was grabbed; only one that moved keeps a place
    /// (a click on the title bar keeps none).
    #[test]
    fn a_drag_keeps_a_place_only_when_it_moved() {
        let d = PanelDrag::start(Panel::Palette, (110.0, 60.0), (100.0, 50.0));
        assert_eq!(d.end(), None, "a click");
        let d = d.follow((112.0, 61.0));
        assert_eq!(d.end(), None, "within the slop");
        assert_eq!(d.at, (100.0, 50.0), "and it doesn't move");
        let d = d.follow((310.0, 260.0));
        assert_eq!(d.at, (300.0, 250.0), "the grab offset is kept");
        assert_eq!(d.end(), Some((300, 250)));
        // Back where it started: still a move.
        assert_eq!(d.follow((110.0, 60.0)).end(), Some((100, 50)));
        // Released past the window's edge before a frame clamped it: kept inside.
        let d = PanelDrag {
            room: Some(((400.0, 300.0), (1000.0, 600.0))),
            ..d.follow((1210.0, 60.0))
        };
        assert_eq!(d.end(), Some((600, 50)));
    }

    #[test]
    fn every_panel_has_its_own_key() {
        let all = Panel::ALL;
        let keys: std::collections::BTreeSet<_> = all.iter().map(|p| p.key()).collect();
        assert_eq!(keys.len(), all.len());
    }
}

#[cfg(all(test, feature = "screenshot"))]
mod cover_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A second press acts only after a guarded first press on the same spot with nothing moved
    /// since: double-clicking a control still repeats it, and everything else is refused.
    #[test]
    fn a_second_press_acts_only_after_its_own_first() {
        let spot = (100.0, 200.0);
        let now = std::time::Instant::now();
        let later = now + FIRST_PRESS_AGE + std::time::Duration::from_millis(1);
        for exit in [false, true] {
            // Double-click on a control: both presses act, as a click twice does. For an exit
            // that sends one order: the core places no second Flatten while the first is open.
            let mut first = None;
            assert!(
                !refuse_press(&mut first, 1, spot, now, exit),
                "a first press"
            );
            assert!(!refuse_press(&mut first, 2, spot, now, exit));
            assert!(
                !refuse_press(&mut first, 3, (103.0, 198.0), now, exit),
                "a few px off"
            );
            // An old press on this spot is not this double-click's first.
            assert!(refuse_press(
                &mut Some((spot.0, spot.1, now)),
                2,
                spot,
                later,
                exit
            ));
            // The first press went elsewhere: nothing remembered, or something far away.
            assert!(refuse_press(&mut None, 2, spot, now, exit));
            assert!(refuse_press(
                &mut Some((400.0, 200.0, now)),
                2,
                spot,
                now,
                exit
            ));
            // A pause makes the next a first press, whatever came before.
            assert!(!refuse_press(&mut None, 1, spot, now, exit));
        }
    }

    /// A triple-click after a list closed: Sell or a ladder row stays refused for the whole run,
    /// while an exit pressed again is never dead.
    #[test]
    fn a_run_of_presses_refuses_orders_throughout_and_an_exit_once() {
        let spot = (100.0, 200.0);
        let now = std::time::Instant::now();
        let mut order = None;
        assert!(refuse_press(&mut order, 2, spot, now, false));
        assert!(refuse_press(&mut order, 3, spot, now, false));
        assert!(refuse_press(&mut order, 4, spot, now, false));
        assert!(
            !refuse_press(&mut order, 1, spot, now, false),
            "after a pause"
        );
        let mut exit = None;
        assert!(refuse_press(&mut exit, 2, spot, now, true));
        assert!(!refuse_press(&mut exit, 3, spot, now, true));
        assert!(!refuse_press(&mut exit, 4, spot, now, true));
    }

    /// A list under a header chip.
    const LIST: Rect = Rect {
        x: 200.0,
        y: 52.0,
        w: 150.0,
        h: 300.0,
    };

    #[test]
    fn an_outside_click_closes_and_is_consumed() {
        for p in [(10.0, 10.0), (199.9, 60.0), (350.0, 60.0), (220.0, 352.0)] {
            assert_eq!(
                outside_click(true, p, &[LIST]),
                Some(Dismiss { consume: true }),
                "{p:?}"
            );
        }
    }

    #[test]
    fn an_inside_click_is_left_to_the_popover() {
        for p in [(200.0, 52.0), (275.0, 200.0), (349.9, 351.9)] {
            assert_eq!(outside_click(true, p, &[LIST]), None, "{p:?}");
        }
        // Any of its parts (a list and its editor).
        let editor = Rect::new(360.0, 52.0, 200.0, 100.0);
        assert_eq!(outside_click(true, (400.0, 60.0), &[LIST, editor]), None);
        assert!(outside_click(true, (400.0, 200.0), &[LIST, editor]).is_some());
    }

    #[test]
    fn nothing_open_dismisses_nothing() {
        assert_eq!(outside_click(false, (10.0, 10.0), &[LIST]), None);
        assert_eq!(outside_click(false, (10.0, 10.0), &[]), None);
    }

    #[test]
    fn esc_closes() {
        assert!(closes_on_key("escape"));
        for k in ["enter", "backspace", "up", "a", "space"] {
            assert!(!closes_on_key(k), "{k}");
        }
    }

    #[test]
    fn a_closed_popover_keeps_its_draft_for_the_next_open() {
        let (mut open, mut draft) = (Some(String::from("half typed")), None);
        assert!(shut(&mut open, &mut draft));
        assert_eq!(
            (open.as_deref(), draft.as_deref()),
            (None, Some("half typed"))
        );
        // Closing again changes nothing (a stale close from another popover opening).
        assert!(!shut(&mut open, &mut draft));
        assert_eq!(draft.as_deref(), Some("half typed"));
        assert_eq!(reopen(&mut draft), "half typed");
        assert_eq!(draft, None);
        // No draft: a fresh state.
        assert_eq!(reopen::<String>(&mut draft), "");
    }

    #[test]
    fn only_one_popover_is_open_at_a_time() {
        let mut s = Slot::default();
        assert_eq!(s.open((1, Kind::Timeframe)), None);
        // Another pane's list: the first one closes.
        assert_eq!(s.open((2, Kind::Account)), Some((1, Kind::Timeframe)));
        // The same pane's other popover: the list closes.
        assert_eq!(s.open((2, Kind::Studies)), Some((2, Kind::Account)));
        // The workspace's menu: the studies menu closes.
        assert_eq!(s.open((0, Kind::Menu)), Some((2, Kind::Studies)));
        // Reopening the open one closes nothing.
        assert_eq!(s.open((0, Kind::Menu)), None);
        assert_eq!(s.current(), Some((0, Kind::Menu)));
    }

    /// Draw order: every backdrop under the lists and menus, the window's overlays on top.
    /// Nothing draws over a backdrop but a popover (owner, 2026-11-10).
    #[test]
    fn backdrops_draw_under_lists_and_lists_under_overlays() {
        use crate::dropdown::{BACKDROP_PRIORITY, NESTED_PRIORITY, OVERLAY_PRIORITY, PRIORITY};
        const { assert!(BACKDROP_PRIORITY < PRIORITY) };
        const { assert!(PRIORITY < OVERLAY_PRIORITY) };
        // A list inside a popover: its backdrop over the popover, it over that, both under
        // the window's overlays.
        const { assert!(PRIORITY < NESTED_PRIORITY - 1) };
        const { assert!(NESTED_PRIORITY < OVERLAY_PRIORITY) };
    }

    /// A popover covers presses only in its own OS window; with either window unknown, the
    /// press is covered (the safe reading).
    #[test]
    fn a_popover_covers_only_its_own_window() {
        let (a, b) = (gpui::WindowId::from(1), gpui::WindowId::from(2));
        assert!(press_is_covered(Some(a), Some(a)));
        assert!(!press_is_covered(Some(a), Some(b)));
        assert!(press_is_covered(None, Some(b)));
        assert!(press_is_covered(Some(a), None));
        assert!(press_is_covered(None, None));
    }

    /// A panel's backdrop is just under the panel: a prompt raised over the header lists has
    /// its backdrop over them too.
    #[test]
    fn a_panel_backdrop_sits_just_under_it() {
        use crate::dropdown::{BACKDROP_PRIORITY, OVERLAY_PRIORITY, PRIORITY};
        assert_eq!(backdrop_priority(PRIORITY), PRIORITY - 1);
        assert!(backdrop_priority(OVERLAY_PRIORITY) >= PRIORITY);
        assert_eq!(backdrop_priority(OVERLAY_PRIORITY), OVERLAY_PRIORITY - 1);
        assert_eq!(backdrop_priority(0), BACKDROP_PRIORITY);
    }

    #[test]
    fn closing_clears_only_its_own_popover() {
        let mut s = Slot::default();
        s.open((1, Kind::Timeframe));
        s.open((2, Kind::Menu));
        // A stale close of the replaced list leaves the menu open.
        s.close((1, Kind::Timeframe));
        assert_eq!(s.current(), Some((2, Kind::Menu)));
        s.close((2, Kind::Menu));
        assert_eq!(s.current(), None);
        assert_eq!(s.open((1, Kind::Timeframe)), None);
    }
}
