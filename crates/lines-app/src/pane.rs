//! What every pane shares: it is given a [`PaneFeed`] and a theme, owns its own view state,
//! and redraws only when its own store changed.
//!
//! Each pane polls *its* store's atomic revision on the UI thread every 8 ms and notifies only
//! itself (decision 0001: never per tick). The workspace renders panes as cached views, so a
//! pane whose market didn't move replays its previous frame instead of repainting: N panes
//! don't cost N× when one market ticks. The same poll notices a live feed going quiet
//! (`ChartStore::stale_for`, lock-free) and redraws the pane with its stale marker. A pane
//! that isn't visible (a background tab, a
//! minimised window) doesn't notify at all, so it does no paint work; it catches up on the
//! first poll after it is shown again (decision 0016).
//!
//! The workspace tells a pane its link group (shown as a coloured letter in the header) and
//! whether it is visible; panes never reference each other.

use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Context, Div, EventEmitter, FocusHandle, FontWeight, InteractiveElement, KeyDownEvent,
    MouseButton, MouseDownEvent, ParentElement, Styled, div,
};
use lines_core::CivilDate;
use lines_feed::store::ChartStore;

use crate::feeds::PaneFeed;
use crate::layout::{LinkGroup, PaneKind, link_letter};
use crate::theme::Theme;
use crate::wsdoc::PaneDoc;

/// A pane switched itself to another feed (e.g. its symbol picker). The workspace forwards it
/// to the other panes in the same link group.
#[derive(Clone)]
pub struct FeedChanged(pub PaneFeed);

/// State the workspace sets on every pane.
#[derive(Clone, Debug)]
pub struct PaneCommon {
    /// Shown in a visible window's active tab. Hidden panes skip their poll's notify.
    pub visible: bool,
    pub link: LinkGroup,
    /// Frames painted (the benchmark checks hidden panes paint nothing).
    pub paints: u64,
    /// Offer the one-click switch when unavailable (off when the tab offers it once for
    /// every pane).
    pub offer_switch: bool,
}

impl Default for PaneCommon {
    fn default() -> Self {
        PaneCommon {
            visible: true,
            link: None,
            paints: 0,
            offer_switch: true,
        }
    }
}

pub trait Pane: EventEmitter<FeedChanged> + Sized + 'static {
    fn store(&self) -> &Arc<ChartStore>;
    fn feed(&self) -> &PaneFeed;
    fn common(&mut self) -> &mut PaneCommon;
    /// The revision this pane last drew.
    fn seen_revision(&mut self) -> &mut u64;
    /// The store revision this pane redraws on. Default: every change. Panes that don't
    /// show depth use `ChartStore::chart_revision`, so a busy book repaints only the DOM.
    fn revision(&self) -> u64 {
        self.store().revision()
    }
    /// Follow another feed (a linked pane switched). Resets per-market view state.
    fn set_feed(&mut self, feed: PaneFeed, cx: &mut Context<Self>);
    /// Called on every poll tick while visible (e.g. rate counters); default nothing.
    fn on_tick(&mut self) {}
    /// Called on every poll tick while hidden: bookkeeping only (a few atomics), never paint
    /// work. Default nothing.
    fn on_hidden_tick(&mut self) {}
    /// Something besides the store changed (e.g. indicator values from the indicator
    /// thread); polled every visible tick, redraws when true. Default: nothing.
    fn changed(&mut self) -> bool {
        false
    }
    /// Where keyboard input goes when this pane has focus.
    fn focus_handle(&self) -> &FocusHandle;
    /// Write this pane's view state into its saved form.
    fn save_state(&self, doc: &mut PaneDoc);
    /// The one-click action on an unavailable pane: show the source's own symbol here (a
    /// deliberate switch, saved and followed by the link group like the picker's).
    fn show_suggested(&mut self, cx: &mut Context<Self>) {
        match crate::sources::to_suggested(self.feed(), cx) {
            Ok(feed) => {
                self.set_feed(feed.clone(), cx);
                cx.emit(FeedChanged(feed));
            }
            Err(e) => tracing::warn!("{e:#}"),
        }
    }
}

/// Start the pane's revision poll: notify when its store changed, nothing otherwise, and
/// nothing at all while hidden.
pub fn watch_store<V: Pane>(cx: &mut Context<V>) {
    cx.spawn(async move |this, cx| {
        // Whole seconds the feed has been stale (redraw when it changes: the marker counts).
        let mut stale_secs: Option<u64> = None;
        // The store whose refused login this pane already acted on (shown or hidden).
        // (Weak: it keeps the allocation, so a later store never reuses its address.)
        let mut refusal_seen: std::sync::Weak<ChartStore> = std::sync::Weak::new();
        // The run's disconnects and connects seen (Settings › Connections).
        let mut disconnects_seen = crate::sources::disconnects();
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(8))
                .await;
            let alive = this.update(cx, |pane, cx| {
                // Its source refused the login: move to the next one serving the symbol, the
                // link group following as after a pick (decision 0030; once per store, one
                // atomic load otherwise).
                if pane.store().logon_refused()
                    && !std::ptr::eq(refusal_seen.as_ptr(), Arc::as_ptr(pane.store()))
                {
                    refusal_seen = Arc::downgrade(pane.store());
                    if let Some(feed) = crate::sources::off_refused(pane.feed(), cx) {
                        pane.set_feed(feed.clone(), cx);
                        cx.emit(FeedChanged(feed));
                    }
                    cx.notify();
                }
                // A source disconnected or connected again: move off it, or start again on it.
                let d = crate::sources::disconnects();
                if d != disconnects_seen {
                    disconnects_seen = d;
                    if let Some(feed) = crate::sources::after_disconnects(pane.feed(), cx) {
                        pane.set_feed(feed.clone(), cx);
                        cx.emit(FeedChanged(feed));
                    }
                    cx.notify();
                }
                if !pane.common().visible {
                    pane.on_hidden_tick();
                    return;
                }
                pane.on_tick();
                let rev = pane.revision();
                let seen = pane.seen_revision();
                if rev != *seen {
                    *seen = rev;
                    cx.notify();
                }
                let stale = pane.store().stale_for().map(|d| d.as_secs());
                if stale != stale_secs {
                    stale_secs = stale;
                    cx.notify();
                }
                if pane.changed() {
                    cx.notify();
                }
            });
            if alive.is_err() {
                break;
            }
        }
    })
    .detach();
}

/// One hover control in a pane header: an icon button with its action's name (tooltip and
/// accessible label) and command.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Control {
    pub icon: crate::icons::Icon,
    pub name: &'static str,
    pub cmd: crate::commands::Command,
}

const fn control(
    icon: crate::icons::Icon,
    name: &'static str,
    cmd: crate::commands::Command,
) -> Control {
    Control { icon, name, cmd }
}

/// The hover controls a pane's header shows, in drawing order: in a main window, or in its
/// own window when popped out (`detached`). The workspace and the pane window draw them and
/// run their commands; they live here so every header keeps room for them.
pub fn controls(kind: PaneKind, detached: bool) -> &'static [Control] {
    use crate::commands::Command as C;
    use crate::icons::Icon as I;
    const DETACHED: [Control; 3] = [
        control(I::Dock, "Dock beside chart", C::DockBesideChart),
        control(I::Reattach, "Re-attach", C::Reattach),
        control(I::Menu, "Pane menu", C::Menu),
    ];
    const CHART: [Control; 3] = [
        control(I::ChartOnly, "Chart only", C::ChartOnly),
        control(I::PopOut, "Pop out", C::PopOut),
        control(I::Menu, "Pane menu", C::Menu),
    ];
    // Hide away from the menu: a near miss on ⋯ never hides the pane.
    const OTHER: [Control; 3] = [
        control(I::Hide, "Hide", C::HidePane),
        control(I::PopOut, "Pop out", C::PopOut),
        control(I::Menu, "Pane menu", C::Menu),
    ];
    match (kind, detached) {
        (_, true) => &DETACHED,
        (PaneKind::Chart, false) => &CHART,
        (
            PaneKind::Dom
            | PaneKind::Tape
            | PaneKind::Journal
            | PaneKind::Strategies
            | PaneKind::Chain
            | PaneKind::Positions
            | PaneKind::Calendar,
            false,
        ) => &OTHER,
    }
}

/// Below this pane width (logical px) a header's hover controls are only the pane menu ⋯ (its
/// other commands are all in that menu), so a narrow chart header keeps its contract and its
/// PAPER/LIVE badge whole.
pub const NARROW_CONTROLS_W: f32 = 360.0;

/// [`controls`] for a pane `width` logical px wide: only ⋯ below [`NARROW_CONTROLS_W`] (0 or
/// less: not laid out yet, all of them, as [`controls_gutter_at`]).
pub fn controls_at(kind: PaneKind, detached: bool, width: f32) -> &'static [Control] {
    let all = controls(kind, detached);
    if width > 0.0 && width < NARROW_CONTROLS_W {
        &all[all.len() - 1..]
    } else {
        all
    }
}

/// [`controls_gutter`] for a pane `width` logical px wide (0 or less: not laid out yet, the
/// full gutter).
pub fn controls_gutter_at(kind: PaneKind, width: f32) -> f32 {
    if width > 0.0 && width < NARROW_CONTROLS_W {
        gutter_for(1.0)
    } else {
        controls_gutter(kind)
    }
}

fn gutter_for(n: f32) -> f32 {
    n * crate::icons::HIT + (n - 1.0) * CONTROL_GAP + 2.0 * CONTROL_PAD
}

/// A pane header's height (logical px): its padding, one line of its text and its bottom
/// border (charts use the larger `text_sm`). The hover controls are centered on it.
pub fn header_height(kind: PaneKind) -> f32 {
    match kind {
        PaneKind::Chart => 33.0,
        PaneKind::Dom | PaneKind::Tape | PaneKind::Journal | PaneKind::Calendar => 27.0,
        // Its Flatten and Cancel buttons (20 px) set the line, shown or not.
        PaneKind::Chain => 29.0,
        // Its Stop all button (20 px) sets the line; Cancel all and Flatten all likewise.
        PaneKind::Strategies | PaneKind::Positions => 30.0,
    }
}

/// Gap between header icons and the row's padding (logical px).
pub const CONTROL_GAP: f32 = 4.0;
pub const CONTROL_PAD: f32 = 4.0;

/// Logical px every pane header keeps free at its right end, where the hover controls draw:
/// header content never reaches it (`header_content` clips there), so the controls never
/// cover anything (the account chip, status text). Sized for the most icons any header shows.
pub fn controls_gutter(kind: PaneKind) -> f32 {
    gutter_for(controls(kind, false).len().max(controls(kind, true).len()) as f32)
}

/// The chip's timeframe: "233t", with "∞" when tick bars run continuously ("1000t ∞").
pub fn chip_timeframe(tf: lines_core::Timeframe, continuous: bool) -> String {
    match tf {
        tf if continuous && tf.bar_kind().is_some() => format!("{tf} ∞"),
        _ => tf.to_string(),
    }
}

/// The chip's quiet part: a forming bar's distance to done, in its kind's unit (" · 41 left":
/// trades of a tick bar, contracts of a volume bar, ticks of a range bar).
pub fn chip_to_go(n: u32) -> String {
    format!(" · {n} left")
}

/// The whole chip ("233t · 41 left ▾", "1000t ∞ ▾"): what the header layout and the layout
/// lint measure.
pub fn chip_text(tf: lines_core::Timeframe, continuous: bool, to_go: Option<u32>) -> String {
    let rest = to_go.map(chip_to_go).unwrap_or_default();
    format!("{}{rest} ▾", chip_timeframe(tf, continuous))
}

/// A timeframe as lists and the palette name it: "5m", "233-trade bars", "500-volume bars",
/// "10-tick range bars", "30-second bars" (the chip's short "233t", "500v", "10r", "30s" spelled
/// out: "t" also means price ticks elsewhere).
pub fn timeframe_name(tf: lines_core::Timeframe) -> String {
    use lines_core::Timeframe as T;
    match tf {
        T::Ticks(n) => format!("{n}-trade bars"),
        T::Volume(n) => format!("{n}-volume bars"),
        T::Range(n) => format!("{n}-tick range bars"),
        T::Seconds(n) => format!("{n}-second bars"),
        _ => tf.to_string(),
    }
}

/// A pane header's content row: left and right groups, clipped to the header's content box
/// (the header's right padding is the controls' gutter).
pub fn header_content() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .justify_between()
        .items_center()
        .gap_2()
}

/// Line height of a DOM or time & sales header's text at 100 % (its 12 px text).
const SMALL_HEADER_LINE_100: f32 = 18.0;

/// Such a header's content height: its text's line, or a chip (a hit target) where that is
/// taller, at a small UI zoom.
pub fn small_header_line() -> gpui::Pixels {
    crate::zoom::ui(SMALL_HEADER_LINE_100).max(gpui::px(20.0))
}

/// Its padding above and below: what the line leaves of the height it has at any zoom.
pub fn small_header_pad() -> gpui::Pixels {
    (crate::zoom::ui(SMALL_HEADER_LINE_100) + gpui::px(8.0) - small_header_line()) * 0.5
}

/// The text line of a chip there: with its 1 px edges it fills the header's line.
pub fn small_chip_line() -> gpui::Pixels {
    small_header_line() - gpui::px(2.0)
}

/// A DOM or time & sales header item that shows whole or not at all: it wraps onto a hidden
/// second line when the row is too narrow, never cut mid-word or shown as a bare "…".
/// `end`: right-aligned (the header's right group); else it follows the item before it with
/// its own leading gap, so nothing is left behind when it goes.
pub fn whole_or_none(text: impl Into<gpui::SharedString>, color: gpui::Hsla, end: bool) -> Div {
    whole_or_none_at(text, color, end, None)
}

/// [`whole_or_none`] with its measured width (`text_px`, 100 % units) as its basis, plus 2 px of
/// slack: given that much it never wraps away for sub-pixel rounding, and drops only when the
/// row squeezes it.
pub fn whole_or_none_at(
    text: impl Into<gpui::SharedString>,
    color: gpui::Hsla,
    end: bool,
    measured: Option<f32>,
) -> Div {
    use gpui::prelude::FluentBuilder as _;
    let text = text.into();
    let line = crate::zoom::ui(SMALL_HEADER_LINE_100);
    let lead = if end { 0.0 } else { 8.0 };
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .when(end, |d| d.flex_1().justify_end())
        .when_some(measured, |d, w| {
            d.flex_basis(crate::zoom::ui(w + lead + 2.0))
        })
        .min_w_0()
        .h(line)
        .line_height(line)
        .items_center()
        .overflow_hidden()
        // A zero-width first item: the text can wrap away too (a line's first item never wraps).
        .child(div().w(gpui::px(0.0)).h(line))
        .child(
            div()
                .flex_shrink_0()
                .when(!end, |d| d.pl_2())
                .text_color(color)
                .relative()
                .children(crate::layout_rec::text_marker(&text))
                .child(text),
        )
}

/// The pane header's contract text: the active contract is always shown (decision 0013);
/// unknown is labelled, not hidden.
pub fn contract_text(d: &lines_feed::ChartData) -> String {
    match d.contract_label() {
        Some(c) => c.to_string(),
        None => format!("{} (contract unknown)", d.product.symbol),
    }
}

/// What the symbol chip adds to its text in a header (100 % units), its ▾ aside.
pub const SYMBOL_CHIP_PAD: f32 = HEADER_CHIP_PAD;

/// The contract as its header chip shows it.
pub fn symbol_words(contract: &str) -> String {
    format!("{contract} ▾")
}

/// The contract in a market pane's header, which opens the symbol picker (the caller's press).
/// `chip`: with its box and ▾ ([`symbol_words`]); else, where the header has no room for them,
/// the contract alone, a button all the same.
pub fn symbol_chip(contract: &str, chip: bool, theme: &Theme) -> gpui::Stateful<Div> {
    use gpui::prelude::FluentBuilder as _;
    let accent = theme.accent;
    let text = if chip {
        symbol_words(contract)
    } else {
        contract.to_owned()
    };
    let d = div()
        .id("symbol")
        .flex_shrink_0()
        .cursor_pointer()
        .text_color(theme.text_main)
        .relative()
        .when(chip, |d| {
            d.px_1()
                .rounded_sm()
                .border_1()
                .border_color(theme.axis_line)
                .hover(move |s| s.border_color(accent))
        })
        .children(if chip {
            crate::layout_rec::on()
                .then(|| {
                    crate::layout_rec::bordered(
                        lines_core::layout_lint::Kind::Chip,
                        text.clone(),
                        0,
                        "",
                        1.0,
                    )
                })
                .flatten()
        } else {
            crate::layout_rec::text_marker(&text)
        })
        .child(text);
    crate::tooltip::tip_div(
        d,
        "Change the symbol",
        Some(crate::commands::Command::ChangeSymbol),
        theme,
    )
}

/// The link group marker for a pane header: a colour swatch plus the group's letter, so the
/// group never relies on colour alone. Nothing for unlinked panes.
pub fn link_chip(link: LinkGroup, theme: &Theme) -> Option<Div> {
    let g = link?;
    Some(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .child(
                div()
                    .w(crate::zoom::ui(8.0))
                    .h(crate::zoom::ui(8.0))
                    .rounded_sm()
                    .bg(theme.link[g as usize % theme.link.len()]),
            )
            .child(
                div()
                    .text_color(theme.text_dim)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(link_letter(link)),
            ),
    )
}

/// A market pane's link marker (chart, DOM, T&S, chain): its group, or, unlinked, a hollow
/// swatch and "–" with a tooltip, so a pane that follows no other says so (a new tab with every
/// group in use is unlinked, `layout::first_free_group`).
pub fn market_link_chip(link: LinkGroup, theme: &Theme) -> gpui::AnyElement {
    use gpui::IntoElement;
    if let Some(chip) = link_chip(link, theme) {
        return chip.into_any_element();
    }
    crate::tooltip::tip_div(
        div().id("unlinked"),
        "Unlinked: this pane follows no other",
        None,
        theme,
    )
    .flex()
    .flex_row()
    .items_center()
    .gap_1()
    .child(
        div()
            .w(crate::zoom::ui(8.0))
            .h(crate::zoom::ui(8.0))
            .rounded_sm()
            .border_1()
            .border_color(theme.text_dim),
    )
    .child(
        div()
            .text_color(theme.text_dim)
            .font_weight(FontWeight::SEMIBOLD)
            .child("–"),
    )
    .into_any_element()
}

/// Whether an unavailable pane's reason is fixed in Settings › Connections (a source not set
/// up, or switched off), so its body offers "Open Connections…".
pub fn reason_needs_connections(reason: &str) -> bool {
    reason.contains("Settings › Connections") || reason.contains(" is off or not in this build")
}

/// The body of a pane whose target the source can't serve: the symbol and the reason, greyed,
/// (when `offer`) a one-click switch to the source's own symbol, also on Enter, and, when the
/// reason is a source not set up or off, a button opening Settings › Connections.
pub fn unavailable_body<V: Pane>(
    feed: &PaneFeed,
    theme: &Theme,
    offer: bool,
    cx: &mut Context<V>,
) -> Option<Div> {
    let u = feed.unavailable.as_ref()?;
    let button = feed.suggest.as_ref().filter(|_| offer).map(|s| {
        div()
            .id("show-source")
            .mt_2()
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.accent)
            .text_size(crate::zoom::ui(12.0))
            .text_color(theme.text_main)
            .hover(|d| d.bg(theme.element_hover))
            .child(format!("Show {} here  (Enter)", s.label))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|v: &mut V, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    v.show_suggested(cx);
                }),
            )
    });
    let connections = reason_needs_connections(&u.reason).then(|| {
        div()
            .id("open-connections")
            .mt_2()
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.axis_line)
            .text_size(crate::zoom::ui(12.0))
            .text_color(theme.text_main)
            .cursor_pointer()
            .hover(|d| d.bg(theme.element_hover))
            .child("Open Connections…")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_: &mut V, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    // After this update: opening (or raising) Settings updates its window.
                    cx.defer(|cx| {
                        crate::settings_view::open_section(
                            crate::settings_schema::Section::Connections,
                            cx,
                        )
                    });
                }),
            )
    });
    Some(
        div()
            .flex_1()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_1()
            .bg(theme.bg)
            .text_color(theme.text_dim)
            .child(
                div()
                    .text_size(crate::zoom::ui(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(u.symbol.clone()),
            )
            .child(
                div()
                    .max_w(crate::zoom::ui(420.0))
                    .px_4()
                    .text_center()
                    .whitespace_normal()
                    .text_size(crate::zoom::ui(12.0))
                    .child(format!("unavailable: {}", u.reason)),
            )
            .children(button)
            .children(connections)
            .child(div().text_size(crate::zoom::ui(11.0)).child(
                match crate::commands::hint(crate::commands::Command::ChangeSymbol) {
                    k if k.is_empty() => "Choose another symbol from this pane's menu".into(),
                    k => format!("{k}: choose another symbol"),
                },
            )),
    )
}

/// Enter on an unavailable pane: the one-click switch. `true` if it handled the key.
pub fn unavailable_key<V: Pane>(v: &mut V, ev: &KeyDownEvent, cx: &mut Context<V>) -> bool {
    let k = &ev.keystroke;
    let m = k.modifiers;
    let offered =
        v.feed().unavailable.is_some() && v.feed().suggest.is_some() && v.common().offer_switch;
    if offered && k.key == "enter" && !(m.control || m.alt || m.platform || m.shift) {
        v.show_suggested(cx);
        cx.stop_propagation();
        return true;
    }
    false
}

/// The header note of a pane showing the replay's contract for this run.
pub fn adopted_note(feed: &PaneFeed) -> Option<String> {
    feed.adopted
        .as_ref()
        .map(|a| format!("replay: {} (workspace: {})", a.shown, a.workspace))
}

/// The header's left text for an unavailable pane.
pub fn unavailable_title(feed: &PaneFeed) -> Option<String> {
    feed.unavailable
        .as_ref()
        .map(|u| format!("{}  ·  unavailable", u.symbol))
}

/// The date contract choices are computed for: the replay's market date when the clock is
/// frozen (screenshots, reproducible), else today (UTC).
pub fn today(frozen: bool, store: &ChartStore) -> CivilDate {
    let market = frozen
        .then(|| store.try_read().and_then(|d| d.market_time))
        .flatten();
    CivilDate::from_utc(market.unwrap_or_else(lines_feed::now_utc))
}

/// The stale marker for a pane header (docs/design.md §7): shown while the pane's live feed
/// has delivered nothing for longer than its cadence, so a frozen pane never looks live.
pub fn stale_badge(store: &ChartStore, t: &Theme) -> Option<gpui::AnyElement> {
    use gpui::IntoElement;
    let quiet = store.stale_for()?;
    Some(
        div()
            .px_1()
            .bg(t.last)
            .text_color(t.on_last)
            .font_weight(FontWeight::BOLD)
            .child(format!("STALE · no data {} s", quiet.as_secs()))
            .into_any_element(),
    )
}

/// Dim a stale pane's content (paint after the content).
pub fn paint_stale_veil(
    store: &ChartStore,
    bounds: gpui::Bounds<gpui::Pixels>,
    t: &Theme,
    window: &mut gpui::Window,
) {
    if store.stale_for().is_some() {
        window.paint_quad(gpui::fill(bounds, t.bg.opacity(0.55)));
    }
}

/// Logical px the chart header's left group takes through its chips, as the renderer lays it
/// out: row padding, link chip, contract text, timeframe chip, account chip (and its PAPER
/// badge), at `char_px` a character. The quotes and status that follow may be clipped at the
/// controls' gutter; the chips must fit before it (`CHART_HEADER_MIN_W`).
#[cfg(test)]
fn chart_header_chips_px(
    linked: bool,
    contract: &str,
    timeframe: &str,
    account: Option<HeaderAccount>,
    char_px: f32,
) -> f32 {
    let tw = |s: &str| s.chars().count() as f32 * char_px;
    let mut w = header_base_px(linked, contract, &tw) + header_chip_px(timeframe, &tw);
    if let Some(a) = account {
        w += header_account_px(a, &tw);
    }
    w
}

/// Width of a header text in logical px: measured from the shaped text by the chart, a
/// fixed glyph width in tests.
pub type TextPx<'a> = &'a dyn Fn(&str) -> f32;

const HEADER_GAP: f32 = 8.0; // gap_2 between the left group's items
const HEADER_CHIP_PAD: f32 = 10.0; // px_1 each side + a 1 px border each side
/// The PAPER/LIVE badges are bold: their text is measured regular and widened by this.
const BOLD: f32 = 1.12;

/// Row padding, link chip and contract: the part of the left group that never gives way.
fn header_base_px(linked: bool, contract: &str, tw: TextPx) -> f32 {
    let mut w = 12.0 + tw(contract); // px_3
    if linked {
        w += 8.0 + 4.0 + tw("A") + HEADER_GAP; // swatch, gap_1, letter
    }
    w
}

/// A bordered chip ("5m ▾") after a gap.
fn header_chip_px(text: &str, tw: TextPx) -> f32 {
    HEADER_GAP + tw(text) + HEADER_CHIP_PAD
}

/// The chart header's account as drawn (`trade_bar::chart_chip`): its chip text ("Name ▾"),
/// its kind's badge (PAPER, SIM or LIVE) and, trading on another source's prices, that
/// source's name for the prices badge (decision 0018), and whether it follows a copy group's
/// leader (the COPY badge, roadmap 14).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeaderAccount<'a> {
    pub name: &'a str,
    pub badge: &'a str,
    pub prices: Option<&'a str>,
    pub copy: bool,
}

/// The COPY badge's words (`trade_bar::copy_badge`): beside the kind badge on a follower's pane.
pub const COPY_BADGE: &str = "⇉ COPY";

const BADGE_GAP: f32 = 4.0; // gap_1 between the badge, the prices badge and the chip

/// A kind badge (bold; px_1, and LIVE's 1 px border, counted for every word).
fn kind_badge_px(word: &str, tw: TextPx) -> f32 {
    tw(word) * BOLD + HEADER_CHIP_PAD
}

/// The prices badge ("⚠ prices from Replay"; `narrow`: "⚠ Replay"), bold with px_1, after its
/// gap_1.
fn prices_badge_px(source: &str, narrow: bool, tw: TextPx) -> f32 {
    BADGE_GAP + tw(&crate::cross_source::badge_text(source, narrow)) * BOLD + 8.0
}

/// The COPY badge after its gap_1 (bold, px_1 and a 1 px border; never dropped: a follower's
/// pane always says so).
fn copy_badge_px(a: HeaderAccount, tw: TextPx) -> f32 {
    if a.copy {
        BADGE_GAP + kind_badge_px(COPY_BADGE, tw)
    } else {
        0.0
    }
}

/// What the header keeps when the account chip gives way, after a gap: the kind badge and
/// the short prices badge (paper vs live, and another source's prices, never drop).
fn header_badge_px(a: HeaderAccount, tw: TextPx) -> f32 {
    HEADER_GAP
        + kind_badge_px(a.badge, tw)
        + copy_badge_px(a, tw)
        + a.prices.map_or(0.0, |src| prices_badge_px(src, true, tw))
}

/// The whole account chip, after a gap: the kind badge, the full prices badge, then the
/// (bold) name chip, gap_1 between them.
fn header_account_px(a: HeaderAccount, tw: TextPx) -> f32 {
    HEADER_GAP
        + kind_badge_px(a.badge, tw)
        + copy_badge_px(a, tw)
        + a.prices.map_or(0.0, |src| prices_badge_px(src, false, tw))
        + BADGE_GAP
        + tw(a.name) * BOLD
        + HEADER_CHIP_PAD
}

/// What the chart header shows whole beside the hover controls' gutter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderFit {
    /// The account chip; without it the header shows only the PAPER or LIVE badge.
    pub account: bool,
    pub timeframe: bool,
    /// The status word whole; else it truncates with "…" (only when even the badge and the
    /// contract leave no room for it).
    pub status: bool,
    /// The link chip; it gives way (the pane menu still shows the group) before the status
    /// word truncates.
    pub link: bool,
}

/// What the chart header shows in `room` logical px (the header's width less the controls'
/// gutter; 0 or less: not laid out yet, everything shows). The order of importance: link,
/// contract and the PAPER/LIVE badge never give way; then the feed's status word (truncated,
/// never dropped); then the account chip (dropped to its badge), then the timeframe chip. An
/// open timeframe list keeps its chip (the list hangs under it), taking the room from the
/// account chip.
#[allow(clippy::too_many_arguments)]
pub fn chart_header_fit(
    room: f32,
    linked: bool,
    contract: &str,
    status: Option<&str>,
    timeframe: &str,
    account: Option<HeaderAccount>,
    menu_open: bool,
    tw: TextPx,
) -> HeaderFit {
    if room <= 0.0 {
        return HeaderFit {
            account: true,
            timeframe: true,
            status: true,
            link: true,
        };
    }
    let badge = account.map_or(0.0, |a| header_badge_px(a, tw));
    let mut w =
        header_base_px(linked, contract, tw) + badge + status.map_or(0.0, |s| HEADER_GAP + tw(s));
    // Too narrow for the badge and the status word: the link chip goes first.
    let link = !linked || w <= room;
    if !link {
        w -= header_base_px(true, contract, tw) - header_base_px(false, contract, tw);
    }
    let status_fits = w <= room;
    let tf = header_chip_px(timeframe, tw);
    let reserve = if menu_open { tf } else { 0.0 };
    let full = account.map_or(0.0, |a| header_account_px(a, tw));
    let fits_account = account.is_none() || w - badge + full + reserve <= room;
    if fits_account {
        w += full - badge;
    }
    HeaderFit {
        account: fits_account,
        timeframe: menu_open || w + tf <= room,
        status: status_fits,
        link,
    }
}

/// The STALE badge's widest likely text, for the header fits: a feed quiet for a quarter hour
/// and more (the badge counts seconds).
const STALE_SAMPLE: &str = "STALE · no data 9999 s";

/// Whether a DOM or T&S header shows its pane's word (`name_px` wide): only when it fits whole
/// beside everything that never gives way (`keep`, [`side_header_keep_px`]), with the row's left
/// padding (px_2), the gap before the right group (there even when its text isn't), the word's
/// own gap and its basis' slack ([`whole_or_none_at`]); all in 100 % units. `room` 0 or less
/// is "not laid out yet": it shows.
pub fn side_header_shows_name(keep: f32, name_px: f32, room: f32) -> bool {
    room <= 0.0 || keep + 8.0 + HEADER_GAP + HEADER_GAP + 2.0 + name_px <= room
}

/// What a DOM or T&S header's left group never gives up, in 100 % units: the link chip, the
/// contract (or the unavailable title), the source tag when it shows, the feed's status word,
/// the DOM's book state (bold: "crossed") and the STALE badge while stale. Only the pane's word ("DOM") may go from it, so it is the left
/// group's least width: the contract is never drawn over the status word.
pub fn side_header_keep_px(
    linked: bool,
    contract: &str,
    tag: Option<&str>,
    status: Option<&str>,
    book: Option<&str>,
    stale: bool,
    tw: TextPx,
) -> f32 {
    // `header_base_px` counts the chart's px_3 row padding: not part of the group.
    header_base_px(linked, contract, tw) - 12.0
        + tag.map_or(0.0, |t| HEADER_GAP + tw(t))
        + status.map_or(0.0, |s| HEADER_GAP + tw(s))
        + book.map_or(0.0, |b| HEADER_GAP + tw(b) * BOLD)
        + if stale {
            HEADER_GAP + tw(STALE_SAMPLE) * BOLD + 8.0
        } else {
            0.0
        }
}

/// The width of a DOM or T&S header's parts, all but its source tag: the row's left padding,
/// the link chip, the contract, the pane's word ("DOM"), the feed's status word, the STALE
/// badge while stale, and the right group's text, each after a gap. The right padding is the
/// controls' gutter, which the caller's room already leaves out.
#[allow(clippy::too_many_arguments)]
pub fn side_header_px(
    linked: bool,
    contract: &str,
    pane_word: &str,
    status: Option<&str>,
    stale: bool,
    right: &str,
    tw: TextPx,
) -> f32 {
    // `header_base_px` counts the chart's px_3; these rows have px_2.
    header_base_px(linked, contract, tw) - 4.0
        + HEADER_GAP
        + tw(pane_word)
        + status.map_or(0.0, |s| HEADER_GAP + tw(s))
        + if stale {
            // STALE_SAMPLE, bold, px_1 each side.
            HEADER_GAP + tw(STALE_SAMPLE) * BOLD + 8.0
        } else {
            0.0
        }
        + HEADER_GAP
        + tw(right)
}

/// Whether a pane header's source tag ("(Databento)") shows: it is the first thing a narrow
/// header drops (the contract never is), so only when everything else (`rest` px) fits with
/// it in `room` (the header's width less the controls' gutter; 0 or less: not laid out yet,
/// shown).
pub fn source_tag_fits(room: f32, rest: f32, tag: &str, tw: TextPx) -> bool {
    room <= 0.0 || rest + HEADER_GAP + tw(tag) <= room
}

/// The room a source tag takes in a header: a gap and its text.
pub fn source_tag_px(tag: &str, tw: TextPx) -> f32 {
    HEADER_GAP + tw(tag)
}

/// The chart header's fit with its source tag (`tag_px`: the room it takes, `None`: no tag)
/// and whether the tag shows: only when everything else fits whole beside it, so it is the
/// first thing a narrow header drops. `room` 0 or less is "not laid out yet": all shown.
pub fn chart_fit_with_tag(
    room: f32,
    tag_px: Option<f32>,
    fit_in: impl Fn(f32) -> HeaderFit,
) -> (HeaderFit, bool) {
    if room <= 0.0 {
        return (fit_in(room), tag_px.is_some());
    }
    if let Some(px) = tag_px
        && room - px > 0.0
    {
        let f = fit_in(room - px);
        if f.account && f.timeframe && f.status && f.link {
            return (f, true);
        }
    }
    (fit_in(room), false)
}

/// A pane whose own login was refused says so in its header at every width: its tag
/// ("(Rithmic: login refused)") joins the contract text, in the main color, and is never
/// dropped.
pub fn keep_refused(contract: &mut String, tag: &mut Option<String>, refused: bool) {
    if refused && let Some(t) = tag.take() {
        contract.push(' ');
        contract.push_str(&t);
    }
}

/// The source tag as a header shows it: in parentheses, in the secondary text color.
pub fn source_tag(tag: &str) -> String {
    format!("({tag})")
}

/// A UI text's width at `size`, shaped as the header draws it, in 100 % units (logical px over
/// the UI zoom), as the header fit models count their gaps and paddings.
pub fn text_px(window: &gpui::Window, size: gpui::Pixels) -> impl Fn(&str) -> f32 + '_ {
    // The UI font in force (`fonts::ui`), as drawn: in render the window's style is GPUI's default.
    let font = crate::fonts::ui();
    move |s: &str| -> f32 {
        let run = gpui::TextRun {
            len: s.len(),
            font: font.clone(),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window.text_system().shape_line(
            gpui::SharedString::from(s.to_owned()),
            size,
            &[run],
            None,
        );
        // In 100 % units, as the fit's gaps and paddings are (they scale with the zoom).
        f32::from(line.width) / crate::zoom::get()
    }
}

/// The feed's state as one short word for the chart header, for every state but live. It
/// never gives way: an ended or failed feed must not read as live at any width.
pub fn status_word(s: &lines_feed::store::FeedStatus) -> Option<&'static str> {
    use lines_feed::store::FeedStatus as S;
    match s {
        S::Live => None,
        S::Connecting | S::LoggingOn => Some("connecting"),
        S::Reconnecting { .. } => Some("reconnecting"),
        S::ReplayFinished => Some("ended"),
        S::Failed(_) => Some("failed"),
        S::Stopped => Some("stopped"),
    }
}

/// Glyph width the header model tests assume (wide: the UI font's lowercase is narrower).
#[cfg(test)]
const HEADER_CHAR_PX: f32 = 7.0;

#[cfg(test)]
mod tests {
    use super::*;

    /// A pane unavailable because its source isn't set up or is off offers Settings ›
    /// Connections; one whose symbol the source doesn't serve doesn't.
    #[test]
    fn a_source_not_set_up_offers_connections() {
        // `sources::missing_reason`'s words.
        for why in [
            "Databento is not set up: no API key. Set it up in Settings › Connections",
            "Acme isn't set up: needs API key. Set it up in Settings › Connections",
        ] {
            assert!(reason_needs_connections(why), "{why}");
        }
        assert!(reason_needs_connections(
            "Kraken is off or not in this build"
        ));
        assert!(!reason_needs_connections("no such symbol on Coinbase"));
    }

    fn tw7(s: &str) -> f32 {
        s.chars().count() as f32 * HEADER_CHAR_PX
    }

    /// A header account named `name`: PAPER, else LIVE; on its broker's own prices.
    fn acct(name: &str, paper: bool) -> HeaderAccount<'_> {
        HeaderAccount {
            name,
            badge: if paper { "PAPER" } else { "LIVE" },
            prices: None,
            copy: false,
        }
    }

    /// The chart header as `trade_bar::chart_chip` lays it out, measured from the elements
    /// (not the fit model's helpers): what fits must never reach the controls' gutter. Every
    /// kind badge (PAPER, SIM, LIVE) and the prices badge (narrow beside the kind badge when
    /// the chip gives way; full in the chip) are counted, at 100 % and 150 % UI zoom (the fit
    /// runs in 100 % units: room and text over the zoom).
    #[test]
    fn the_account_badges_never_overflow_the_header() {
        let contract = "ESZ26";
        let status = "reconnecting";
        let tf = "5m ▾";
        // Bold text, px_1 (4 px a side) and a 1 px border a side, gap_1 / gap_2 between.
        let bold = |s: &str| tw7(s) * 1.12;
        let chip = |s: &str| bold(s) + 4.0 * 2.0 + 2.0;
        let drawn = |a: HeaderAccount, f: HeaderFit| {
            let mut w = 12.0 + tw7(contract);
            if f.link {
                w += 8.0 + 4.0 + tw7("A") + 8.0;
            }
            w += 8.0 + chip(a.badge);
            if a.copy {
                w += 4.0 + chip(COPY_BADGE);
            }
            if let Some(src) = a.prices {
                w += 4.0 + bold(&crate::cross_source::badge_text(src, !f.account)) + 8.0;
            }
            if f.account {
                w += 4.0 + chip(a.name);
            }
            if f.status {
                w += 8.0 + tw7(status);
            }
            if f.timeframe {
                w += 8.0 + tw7(tf) + 10.0;
            }
            w
        };
        for (badge, copy) in ["PAPER", "SIM", "LIVE"]
            .into_iter()
            .flat_map(|b| [(b, false), (b, true)])
        {
            for prices in [None, Some("Databento"), Some("Replay")] {
                let a = HeaderAccount {
                    name: "Eval 50K ▾",
                    badge,
                    prices,
                    copy,
                };
                for z in [1.0_f32, 1.5] {
                    for px in (60..1200).map(|w| w as f32) {
                        let room = px / z;
                        let f = chart_header_fit(
                            room,
                            true,
                            contract,
                            Some(status),
                            tf,
                            Some(a),
                            false,
                            &tw7,
                        );
                        // Short of even the badges and the status word: it truncates (all
                        // else gone) — never more than the badges themselves.
                        if !f.status {
                            assert!(!f.account && !f.timeframe && !f.link);
                            continue;
                        }
                        let w = drawn(a, f) * z;
                        assert!(
                            w <= px + 0.01,
                            "{badge} copy {copy} {prices:?} at {z}: {f:?} draws {w} px in {px} px"
                        );
                    }
                }
            }
        }
        // The prices badge is counted in both forms, and so is LIVE/SIM in the full chip.
        let live = acct("Eval 50K ▾", false);
        let cross = HeaderAccount {
            prices: Some("Databento"),
            ..live
        };
        assert!(header_badge_px(cross, &tw7) > header_badge_px(live, &tw7) + tw7("⚠ Databento"));
        assert!(
            header_account_px(cross, &tw7)
                > header_account_px(live, &tw7) + tw7("⚠ prices from Databento")
        );
        assert!(header_account_px(live, &tw7) > 8.0 + chip("Eval 50K ▾") + chip("LIVE"));
        // COPY is counted in both forms, past its gap.
        let follower = HeaderAccount { copy: true, ..live };
        let copy_w = 4.0 + chip(COPY_BADGE);
        let more = |f: fn(HeaderAccount, TextPx) -> f32| f(follower, &tw7) - f(live, &tw7);
        assert!(more(header_badge_px) + 0.01 >= copy_w);
        assert!(more(header_account_px) + 0.01 >= copy_w);
    }

    /// A DOM or T&S header drops its source tag first: it shows only when everything else
    /// fits with it; the contract is never what gives way.
    #[test]
    fn the_source_tag_is_the_first_to_go() {
        let rest = side_header_px(
            true,
            "ESZ26",
            "DOM",
            Some("ended"),
            false,
            "1 tick/row",
            &tw7,
        );
        let stale = side_header_px(
            true,
            "ESZ26",
            "DOM",
            Some("ended"),
            true,
            "1 tick/row",
            &tw7,
        );
        assert!(stale > rest, "the STALE badge counts");
        let tag = source_tag("Databento");
        let need = rest + HEADER_GAP + tw7(&tag);
        assert!(source_tag_fits(need, rest, &tag, &tw7));
        assert!(!source_tag_fits(need - 1.0, rest, &tag, &tw7));
        assert!(
            source_tag_fits(0.0, rest, &tag, &tw7),
            "not laid out yet: shown"
        );
        assert!(
            rest > tw7("ESZ26"),
            "the contract is in the rest, never dropped"
        );
    }

    /// A refused login's tag joins the contract (never dropped); any other stays a tag.
    #[test]
    fn a_refused_login_is_never_dropped() {
        let mut c = "ESZ26".to_owned();
        let mut tag = Some(source_tag("Rithmic: login refused"));
        keep_refused(&mut c, &mut tag, true);
        assert_eq!(c, "ESZ26 (Rithmic: login refused)");
        assert_eq!(tag, None);
        let mut c = "ESZ26".to_owned();
        let mut tag = Some(source_tag("Databento"));
        keep_refused(&mut c, &mut tag, false);
        assert_eq!((c.as_str(), tag.as_deref()), ("ESZ26", Some("(Databento)")));
    }

    /// A chart drops its source tag before anything else gives way, and never keeps it on
    /// room the tag alone would fill (less than nothing left is not "not laid out").
    #[test]
    fn a_chart_drops_its_source_tag_first() {
        let fit_at = |r: f32| fit(r, Some(acct("Paper", true)), false);
        let all = need(Some(acct("Paper", true)), true, true);
        let tag = tw7("(Coinbase)") + HEADER_GAP;
        let (f, shown) = chart_fit_with_tag(all + tag, Some(tag), fit_at);
        assert!(shown && f.account && f.timeframe && f.status && f.link);
        let (f, shown) = chart_fit_with_tag(all + tag - 1.0, Some(tag), fit_at);
        assert!(!shown, "the tag goes first");
        assert!(f.account && f.timeframe && f.status && f.link);
        // Narrower than the tag: never kept, whatever a negative room would report.
        let (_, shown) = chart_fit_with_tag(tag - 5.0, Some(tag), fit_at);
        assert!(!shown);
        // Not laid out yet: shown; no tag: never.
        assert!(chart_fit_with_tag(0.0, Some(tag), fit_at).1);
        assert!(!chart_fit_with_tag(all + tag, None, fit_at).1);
    }

    fn fit(room: f32, account: Option<HeaderAccount>, menu_open: bool) -> HeaderFit {
        chart_header_fit(
            room,
            true,
            "ESZ26",
            Some("ended"),
            "5m ▾",
            account,
            menu_open,
            &tw7,
        )
    }

    /// Width at which exactly the given items fit (link, contract, badge, "ended", the rest).
    fn need(account: Option<HeaderAccount>, chip: bool, tf: bool) -> f32 {
        let mut w = header_base_px(true, "ESZ26", &tw7) + HEADER_GAP + tw7("ended");
        if let Some(a) = account {
            w += if chip {
                header_account_px(a, &tw7)
            } else {
                header_badge_px(a, &tw7)
            };
        }
        if tf {
            w += header_chip_px("5m ▾", &tw7);
        }
        w
    }

    const ALL: HeaderFit = HeaderFit {
        account: true,
        timeframe: true,
        status: true,
        link: true,
    };

    #[test]
    fn header_gives_way_in_order_timeframe_account_chip_status() {
        for paper in [true, false] {
            let a = Some(acct("Eval 50K ▾", paper));
            let wide = need(a, true, true);
            assert_eq!(fit(wide, a, false), ALL);
            // Just short of everything: the timeframe chip goes first.
            let f = fit(wide - 1.0, a, false);
            assert!(f.account && f.status && !f.timeframe, "paper {paper}");
            // Short of the account chip: it drops to its badge (PAPER or LIVE), and the
            // timeframe chip comes back only if it fits beside the badge.
            let chip = need(a, true, false);
            let f = fit(chip - 1.0, a, false);
            assert!(!f.account && f.status, "paper {paper}");
            assert_eq!(f.timeframe, need(a, false, true) <= chip - 1.0);
            // Short of the badge and the status word: the link chip goes, then (short of
            // even that) the status word truncates, last.
            let bare = need(a, false, false);
            let f = fit(bare - 1.0, a, false);
            assert!(
                !f.account && !f.timeframe && !f.link && f.status,
                "paper {paper}"
            );
            let link = header_base_px(true, "ESZ26", &tw7) - header_base_px(false, "ESZ26", &tw7);
            let f = fit(bare - link - 1.0, a, false);
            assert!(!f.link && !f.status, "paper {paper}");
        }
    }

    #[test]
    fn header_without_an_account_or_width_shows_what_fits() {
        assert_eq!(fit(0.0, Some(acct("A ▾", false)), false), ALL);
        let tf = need(None, false, true);
        assert_eq!(fit(tf, None, false), ALL);
        assert!(!fit(tf - 1.0, None, false).timeframe);
    }

    /// The timeframe list hangs under its chip: while open, the chip stays (a list opened from
    /// the palette is never invisible) and the account chip gives way to it instead.
    #[test]
    fn open_timeframe_list_keeps_its_chip() {
        let a = Some(acct("Eval 50K ▾", true));
        let f = fit(need(a, true, true) - 1.0, a, true);
        assert!(!f.account && f.timeframe);
        assert!(fit(10.0, None, true).timeframe);
    }

    #[test]
    fn every_state_but_live_has_a_status_word() {
        use lines_feed::store::FeedStatus as S;
        assert_eq!(status_word(&S::Live), None);
        for (s, w) in [
            (S::Connecting, "connecting"),
            (S::LoggingOn, "connecting"),
            (
                S::Reconnecting {
                    attempt: 1,
                    reason: "x".into(),
                },
                "reconnecting",
            ),
            (S::ReplayFinished, "ended"),
            (S::Failed("x".into()), "failed"),
            (S::Stopped, "stopped"),
        ] {
            assert_eq!(status_word(&s), Some(w));
        }
    }

    /// A DOM or T&S header's least width counts everything that never gives way, each after its
    /// gap: the contract, the tag, the status word, the book's state (bold) and STALE.
    #[test]
    fn a_side_header_keeps_its_contract_and_states() {
        let base = side_header_keep_px(true, "ESZ26", None, None, None, false, &tw7);
        assert_eq!(base, header_base_px(true, "ESZ26", &tw7) - 12.0);
        let all = side_header_keep_px(
            true,
            "ESZ26",
            Some("CQG"),
            Some("ended"),
            Some("crossed"),
            true,
            &tw7,
        );
        let want = base
            + (HEADER_GAP + tw7("CQG"))
            + (HEADER_GAP + tw7("ended"))
            + (HEADER_GAP + tw7("crossed") * BOLD)
            + (HEADER_GAP + tw7(STALE_SAMPLE) * BOLD + 8.0);
        assert!((all - want).abs() < 0.01, "{all} vs {want}");
    }

    /// The pane's word shows only when it fits whole beside what never gives way.
    #[test]
    fn a_side_header_shows_its_name_only_when_it_fits() {
        // keep 100, the word 30: 100 + 8 + 8 + 8 + 2 + 30 = 156.
        assert!(side_header_shows_name(100.0, 30.0, 156.0));
        assert!(!side_header_shows_name(100.0, 30.0, 155.0));
        assert!(side_header_shows_name(100.0, 30.0, 0.0), "not laid out yet");
    }

    /// A narrow pane's header shows only ⋯ (every other control is in the pane menu), and keeps
    /// only its gutter free: the 480 px window at 150 % has room for the contract and PAPER.
    #[test]
    fn a_narrow_pane_shows_only_the_menu_control() {
        for kind in [PaneKind::Chart, PaneKind::Dom, PaneKind::Tape] {
            for detached in [false, true] {
                let narrow = controls_at(kind, detached, NARROW_CONTROLS_W - 1.0);
                assert_eq!(narrow.len(), 1, "{kind:?}");
                assert_eq!(narrow[0].cmd, crate::commands::Command::Menu);
                assert_eq!(
                    controls_at(kind, detached, NARROW_CONTROLS_W),
                    controls(kind, detached)
                );
            }
            assert!(controls_gutter_at(kind, 200.0) < controls_gutter(kind));
            assert!(controls_gutter_at(kind, 200.0) >= crate::icons::HIT + 2.0 * CONTROL_PAD);
            // Not laid out yet: the full gutter and every control.
            assert_eq!(controls_gutter_at(kind, 0.0), controls_gutter(kind));
            assert_eq!(controls_at(kind, false, 0.0), controls(kind, false));
        }
    }

    /// The owner's report: "chart only" and "pop out" drew over the chart header's account
    /// chip. The controls draw in a fixed gutter at the header's right end, and the gutter
    /// must hold their labels even at a wide glyph width (11 px text: 7 px a character,
    /// wider than the UI font's lowercase average), plus each button's padding, the gaps and
    /// the row's padding as `workspace::header_controls` lays them out.
    #[test]
    fn hover_controls_fit_the_gutter_headers_keep_free() {
        for (kind, detached) in [
            PaneKind::Chart,
            PaneKind::Dom,
            PaneKind::Tape,
            PaneKind::Journal,
            PaneKind::Strategies,
            PaneKind::Chain,
            PaneKind::Positions,
            PaneKind::Calendar,
        ]
        .into_iter()
        .flat_map(|k| [(k, false), (k, true)])
        {
            let c = controls(kind, detached);
            let n = c.len() as f32;
            let need = n * crate::icons::HIT + CONTROL_GAP * (n - 1.0) + 2.0 * CONTROL_PAD;
            // Icons, not words: about 3 × 20 px plus gaps.
            assert!(controls_gutter(kind) <= 80.0, "{kind:?}");
            // Every control is named (tooltip, accessible label).
            assert!(c.iter().all(|c| !c.name.is_empty()));
            assert!(
                controls_gutter(kind) >= need,
                "{kind:?} (detached: {detached}): gutter {} < {need}",
                controls_gutter(kind)
            );
        }
    }

    /// The narrowest chart header (logical px, gutter included) that still shows its chips whole:
    /// a chart pane narrower than this clips them at the gutter (never draws under it).
    const CHART_HEADER_MIN_W: f32 = 700.0;

    /// The chart header's chips (timeframe, account) sit with the contract on the left and
    /// stay clear of the hover controls' gutter: for every catalog product, every timeframe
    /// and the default accounts, the group through the account chip fits before the gutter in
    /// a header `CHART_HEADER_MIN_W` wide (at the same wide glyph width as above).
    #[test]
    fn chart_header_chips_fit_before_the_gutter() {
        const CHAR: f32 = 7.0;
        let room = CHART_HEADER_MIN_W - controls_gutter(PaneKind::Chart);
        let mut widest: f32 = 0.0;
        for p in lines_feed::catalog::all() {
            // Contract label ("MNQZ26"; a spot product's is its symbol). The description
            // follows the chips and shrinks, so it isn't part of the group modelled here.
            let month = if p.is_spot() { "" } else { "Z26" };
            let contract = format!("{}{month}", p.symbol);
            // Every listed timeframe (tick presets included), and the widest chip: the largest
            // typed count with the most trades to go.
            let widest_tick = chip_text(
                lines_core::Timeframe::Ticks(lines_core::ticks::MAX_TICKS),
                true,
                Some(lines_core::ticks::MAX_TICKS - 1),
            );
            let chips = lines_core::Timeframe::ALL
                .into_iter()
                .map(|tf| chip_text(tf, false, None))
                .chain(lines_core::ticks::TICK_PRESETS.iter().flat_map(|n| {
                    [false, true]
                        .map(|c| chip_text(lines_core::Timeframe::Ticks(*n), c, Some(n - 1)))
                }))
                .chain([
                    chip_text(
                        lines_core::Timeframe::Ticks(lines_core::ticks::MAX_TICKS),
                        false,
                        None,
                    ),
                    widest_tick.clone(),
                    // The widest volume chip: the largest typed size, the most to go.
                    chip_text(
                        lines_core::Timeframe::Volume(lines_core::ticks::MAX_VOLUME),
                        true,
                        Some(lines_core::ticks::MAX_VOLUME - 1),
                    ),
                ]);
            for tf in chips {
                for account in ["Paper", "Paper 50K eval"] {
                    let w = chart_header_chips_px(
                        true,
                        &contract,
                        &tf,
                        Some(acct(&format!("{account} ▾"), true)),
                        CHAR,
                    );
                    assert!(
                        w <= room,
                        "{contract} {tf} {account}: {w} px > {room} px before the gutter"
                    );
                    widest = widest.max(w);
                }
            }
        }
        // The timeframe chip is counted: without it the group is narrower.
        let without = chart_header_chips_px(true, "ESZ26", "", None, CHAR);
        let with = chart_header_chips_px(
            true,
            "ESZ26",
            &chip_text(lines_core::Timeframe::Minutes(15), false, None),
            None,
            CHAR,
        );
        assert_eq!(with - without, 5.0 * CHAR);
        assert!(widest > 0.0);
        assert_eq!(
            chip_text(lines_core::Timeframe::Ticks(100_000), true, Some(99_999)),
            "100000t ∞ · 99999 left ▾"
        );
        assert_eq!(
            chip_text(lines_core::Timeframe::Ticks(233), false, Some(146)),
            "233t · 146 left ▾"
        );
        assert_eq!(
            chip_text(lines_core::Timeframe::Ticks(233), true, None),
            "233t ∞ ▾"
        );
        // Time charts never show the mark.
        assert_eq!(
            chip_text(lines_core::Timeframe::Minutes(5), true, None),
            chip_text(lines_core::Timeframe::Minutes(5), false, None)
        );
        assert_eq!(
            timeframe_name(lines_core::Timeframe::Ticks(233)),
            "233-trade bars"
        );
        assert_eq!(timeframe_name(lines_core::Timeframe::Minutes(5)), "5m");
    }

    /// The header gives the widest tick chip ("100000t ∞ · 99999 left ▾") its room like any
    /// other chip: at `CHART_HEADER_MIN_W` with the longest product, the chip shows.
    #[test]
    fn the_widest_tick_chip_fits_the_header_model() {
        let room = CHART_HEADER_MIN_W - controls_gutter(PaneKind::Chart);
        let chip = chip_text(lines_core::Timeframe::Ticks(100_000), true, Some(99_999));
        for status in [None, Some("reconnecting")] {
            let fit = chart_header_fit(
                room,
                true,
                "MNQZ26",
                status,
                &chip,
                Some(acct("Paper 50K eval ▾", true)),
                false,
                &tw7,
            );
            assert!(
                fit.timeframe && fit.status && fit.link,
                "{status:?}: {fit:?}"
            );
        }
    }
}
