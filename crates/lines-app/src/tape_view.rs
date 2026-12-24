//! The time & sales pane (roadmap 5): the newest prints, newest on top.
//!
//! Each row: time (the display zone, ms), price, size, and the aggressor shown by colour *and* a marker
//! (▲ buyer lifted the offer, ▼ seller hit the bid, · unknown), so it never relies on colour
//! alone (docs/design.md §4). Prints at or above the large-print size get a highlighted row
//! and bold text.
//!
//! Prints come from the store's bounded ring (`lines_core::Tape`). Paint copies the visible
//! rows into a fixed buffer under a `try_lock` and draws them with cached glyphs: no
//! allocation.
//!
//! Typing a symbol (or Ctrl+K) opens the symbol picker, as on the chart. A slim header row names
//! the columns (time, price, size, side); its dividers resize them (drag, double-click to fit)
//! and right-clicking it shows or hides them (`crate::pane_columns`). The time sits beside the
//! price, right-aligned in the column that takes the leftover width: no gap between them.
//!
//! - **Sweeps** (on unless turned off): prints of one millisecond with the same known aggressor
//!   are one row of their total size, at the price the sweep reached (`lines_core::RowRule`), so a
//!   50 lot through twenty-five resting 2s reads, and highlights, as the 50 it was.
//! - **The header's `large ≥ N ▾`** is a field: its list sets the large-print size, a least
//!   size below which rows are left out (`min ≥ N` then shows beside it), and sweeps on or off.
//! - **Scrollback:** the wheel goes back through the ring (8,192 prints). The rows then hold
//!   still as prints arrive, under a `SCROLLBACK · N newer (Home / Live)` bar in the warning
//!   color, so a paused tape never reads as live (`docs/design.md` §7); Home, a press on the bar,
//!   or the wheel back to the top goes live again.

use std::fmt::Write as _;
use std::sync::Arc;

use gpui::{
    App, Bounds, Context, EventEmitter, FocusHandle, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, Styled,
    Window, canvas, div, fill, point, prelude::*, px, size,
};
use lines_core::tape::{RowRule, TapeRow, write_tape_time};
use lines_core::{Aggressor, FixedStr, Product, Qty};
use lines_feed::catalog::Target;
use lines_feed::store::ChartStore;

use crate::feeds::PaneFeed;
use crate::pane::{self, FeedChanged, Pane, PaneCommon};
use crate::pane_columns::{
    self, ColumnCmd, ColumnMenu, Columns, HeaderHit, Table, TapeCol, header_row_h,
};
use crate::picker_view::{PickerKey, PickerUi};
use crate::text::{Glyphs, f};
use crate::theme::Theme;
use crate::wsdoc::{PaneDoc, TapeState};

const MAX_ROWS: usize = 256;
const ROW_H_100: f32 = 17.0;
/// [`ROW_H_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn row_h() -> f32 {
    crate::zoom::f(ROW_H_100)
}
const TEXT_PX: f32 = 12.0;
const PAD_100: f32 = 8.0;
/// [`PAD_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn pad() -> f32 {
    crate::zoom::f(PAD_100)
}

#[derive(Clone, Debug, Default)]
pub struct TapeOptions {
    /// Prints of at least this size are highlighted. `None`: 10 contracts, or 1 unit of a
    /// fractional product.
    pub large_print: Option<Qty>,
}

/// The default large-print threshold for a product.
pub fn default_large_print(p: &Product) -> Qty {
    if p.qty.decimals > 0 {
        Qty(10i64.pow(p.qty.decimals as u32))
    } else {
        Qty(10)
    }
}

/// What a row of the header field's list sets.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TapePick {
    /// The large-print size (`None`: the product's default).
    Large(Option<Qty>),
    /// The least size shown.
    Least(Qty),
    /// Combine sweeps: a switch.
    Sweeps,
}

struct ListRow {
    pick: TapePick,
    label: String,
    on: bool,
    /// The section it starts.
    section: Option<&'static str>,
}

pub struct TapeView {
    /// The pane's width as last painted (0: not yet): which header parts fit.
    pane_w: f32,
    feed: PaneFeed,
    common: PaneCommon,
    picker: PickerUi,
    focus: FocusHandle,
    /// Screenshot mode: contract choices use the replay's date.
    frozen: bool,
    store: Arc<ChartStore>,
    theme: Theme,
    seen_revision: u64,
    product: Product,
    large: Qty,
    custom_large: Option<Qty>,
    /// The rows in view (capacity [`MAX_ROWS`]: filling never allocates).
    prints: Vec<TapeRow>,
    /// How prints become rows: sweeps combined, the least size shown.
    rule: RowRule,
    /// Scrollback: prints back from the newest when it began (`back`), and the ring's count of
    /// prints then (`anchor`): the rows hold still as prints arrive. `None`: live.
    anchor: Option<u64>,
    back: usize,
    /// Prints back from the newest, as last painted (0: live).
    skip: usize,
    wheel: crate::popover::WheelCarry,
    /// The header field's list (large print, least size, sweeps) is open.
    list_open: bool,
    /// The list's row the keys are on.
    lit: crate::drop_list::Lit<TapePick>,
    list_scroll: gpui::ScrollHandle,
    /// The scrollback bar's bottom, as last painted (window y; 0: none): a press there goes
    /// live.
    banner_bottom: f32,
    glyphs: Glyphs,
    /// Column widths and visibility, and this frame's layout.
    cols: Columns,
    /// The table's bounds in the last frame (for header-row hits).
    bounds: Bounds<Pixels>,
}

impl EventEmitter<FeedChanged> for TapeView {}
impl EventEmitter<ColumnMenu> for TapeView {}

impl Pane for TapeView {
    fn store(&self) -> &Arc<ChartStore> {
        &self.store
    }

    fn feed(&self) -> &PaneFeed {
        &self.feed
    }

    fn common(&mut self) -> &mut PaneCommon {
        &mut self.common
    }

    fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    fn save_state(&self, doc: &mut PaneDoc) {
        let columns = self.cols.save(&TapeCol::ALL);
        doc.tape = (self.custom_large.is_some() || !columns.is_empty()).then(|| TapeState {
            large_print: self.custom_large.map(|q| q.0),
            columns,
        });
    }

    fn seen_revision(&mut self) -> &mut u64 {
        &mut self.seen_revision
    }

    /// Prints only (depth below the touch doesn't change the tape), and the display zone.
    fn revision(&self) -> u64 {
        self.store
            .chart_revision()
            .wrapping_add(lines_core::display_tz::epoch() << 48)
    }

    fn set_feed(&mut self, feed: PaneFeed, cx: &mut Context<Self>) {
        self.picker.close();
        self.store = feed.store().clone();
        let product = self.store.read().product.clone();
        // A large-print size is in the last product's units too: another product starts on its
        // own default.
        if product.symbol != self.product.symbol {
            self.custom_large = None;
        }
        self.product = product;
        self.large = self
            .custom_large
            .unwrap_or_else(|| default_large_print(&self.product));
        self.feed = feed;
        self.prints.clear();
        self.go_live();
        // A least size is in the last product's units: it doesn't carry over.
        self.rule.min_qty = Qty(0);
        self.seen_revision = u64::MAX;
        cx.notify();
    }
}

impl TapeView {
    /// A new look (the Settings window's appearance).
    pub(crate) fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }
    pub fn new(
        feed: PaneFeed,
        theme: Theme,
        frozen: bool,
        opts: TapeOptions,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = feed.store().clone();
        let product = store.read().product.clone();
        pane::watch_store(cx);
        TapeView {
            feed,
            common: PaneCommon::default(),
            picker: PickerUi::new(None, cx),
            focus: cx.focus_handle(),
            frozen,
            store,
            theme,
            seen_revision: u64::MAX,
            pane_w: 0.0,
            large: opts
                .large_print
                .unwrap_or_else(|| default_large_print(&product)),
            custom_large: opts.large_print,
            product,
            prints: Vec::with_capacity(MAX_ROWS),
            rule: RowRule::default(),
            anchor: None,
            back: 0,
            skip: 0,
            wheel: crate::popover::WheelCarry::default(),
            list_open: false,
            lit: Default::default(),
            list_scroll: gpui::ScrollHandle::new(),
            banner_bottom: 0.0,
            glyphs: Glyphs::new(TEXT_PX),
            cols: Columns::new(Table::Tape),
            bounds: Bounds::default(),
        }
    }

    /// Restore saved view state (a custom large-print size, columns).
    pub fn restore(&mut self, state: &TapeState) {
        if let Some(q) = state.large_print.filter(|&q| q > 0) {
            self.custom_large = Some(Qty(q));
            self.large = Qty(q);
        }
        self.cols.load(&TapeCol::ALL, &state.columns);
    }

    /// A column command on this tape (decision 0018).
    pub fn column_command(
        &mut self,
        cmd: ColumnCmd,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        self.cols.apply(cmd)?;
        cx.notify();
        Ok(())
    }

    /// The columns (for the column menu).
    pub fn columns(&self) -> &Columns {
        &self.cols
    }

    /// Back to the newest prints, following them.
    fn go_live(&mut self) {
        self.anchor = None;
        self.back = 0;
        self.skip = 0;
    }

    /// The wheel: back through the ring a row a notch, or toward the newest; at the newest it
    /// is live again.
    fn on_wheel(&mut self, ev: &gpui::ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_open() {
            return;
        }
        let n = match ev.delta {
            gpui::ScrollDelta::Lines(l) => self.wheel.lines(l.y),
            gpui::ScrollDelta::Pixels(p) => self.wheel.pixels(f(p.y), row_h()),
        };
        if n == 0 {
            return;
        }
        let Some(d) = self.store.try_read() else {
            return;
        };
        // From where the rows are now, prints that came since the last paint included.
        let skip = self.skip_now(d.tape.pushed(), d.tape.len());
        let to = if n > 0 {
            skip + d.tape.prints_older(skip, self.rule, n as usize)
        } else {
            skip - d.tape.prints_newer(skip, self.rule, n.unsigned_abs())
        }
        .min(d.tape.len().saturating_sub(1));
        let pushed = d.tape.pushed();
        drop(d);
        if to == 0 {
            self.go_live();
        } else {
            self.anchor = Some(pushed);
            self.back = to;
            self.skip = to;
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// How many prints the rows start back from: the scroll plus every print since it, so the
    /// rows hold still as prints arrive. Live: 0.
    fn skip_now(&self, pushed: u64, len: usize) -> usize {
        match self.anchor {
            Some(a) => (self.back as u64)
                .saturating_add(pushed.saturating_sub(a))
                .min(len.saturating_sub(1) as u64) as usize,
            None => 0,
        }
    }

    /// Open or close the header field's list.
    fn toggle_list(&mut self, cx: &mut Context<Self>) {
        if self.list_open {
            return self.close_list(cx);
        }
        self.list_open = true;
        self.lit = Default::default();
        self.list_scroll = gpui::ScrollHandle::new();
        let rows = self.list_rows();
        if let Some(i) = rows.iter().position(|r| r.on) {
            self.reveal(&rows, i);
        }
        crate::popover::opened(
            cx,
            crate::popover::Kind::Menu,
            |v: &mut Self, cx| v.close_list(cx),
            |v: &Self| v.list_open,
        );
        cx.notify();
    }

    fn close_list(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.list_open) {
            crate::popover::closed(cx, crate::popover::Kind::Menu);
            cx.notify();
        }
    }

    /// The large-print size (`None`: the product's default). Saved with the pane.
    fn set_large(&mut self, q: Option<Qty>) {
        self.custom_large = q;
        self.large = q.unwrap_or_else(|| default_large_print(&self.product));
    }

    /// The header field's list, drawn and walked by the keys alike: the large-print size, the
    /// least size shown, sweeps.
    fn list_rows(&self) -> Vec<ListRow> {
        let unit = default_large_print(&self.product).0;
        let words = |q: i64| {
            let mut s = FixedStr::<32>::new();
            let _ = self.product.qty.write(Qty(q), &mut s);
            s.as_str().to_owned()
        };
        let default = default_large_print(&self.product);
        let mut rows = Vec::new();
        for (n, m) in [1, 2, 5, 10, 25].into_iter().enumerate() {
            let q = Qty(unit * m);
            let label = if q == default {
                format!("≥ {} (default)", words(q.0))
            } else {
                format!("≥ {}", words(q.0))
            };
            rows.push(ListRow {
                pick: TapePick::Large((q != default).then_some(q)),
                label,
                on: self.large == q,
                section: (n == 0).then_some("Large print"),
            });
        }
        for (n, m) in [0, 2, 5, 10].into_iter().enumerate() {
            let q = Qty(unit * m / if unit > 1 { 10 } else { 1 });
            let label = if m == 0 {
                "All".to_owned()
            } else {
                format!("≥ {} only", words(q.0))
            };
            rows.push(ListRow {
                pick: TapePick::Least(q),
                label,
                on: self.rule.min_qty == q,
                section: (n == 0).then_some("Show sizes"),
            });
        }
        rows.push(ListRow {
            pick: TapePick::Sweeps,
            label: "Combine sweeps".to_owned(),
            on: self.rule.sweeps,
            section: None,
        });
        rows
    }

    /// A row pressed or entered: sweeps is a switch and leaves the list open.
    fn pick(&mut self, p: TapePick, cx: &mut Context<Self>) {
        match p {
            TapePick::Large(q) => self.set_large(q),
            TapePick::Least(q) => {
                self.rule.min_qty = q;
                self.go_live();
            }
            TapePick::Sweeps => {
                self.rule.sweeps = !self.rule.sweeps;
                self.go_live();
            }
        }
        if p != TapePick::Sweeps {
            self.close_list(cx);
        }
        cx.notify();
    }

    /// Scroll row `i` of the open list into view.
    fn reveal(&self, rows: &[ListRow], i: usize) {
        // Its section names and the divider above sweeps are children too.
        let above = rows[..=i]
            .iter()
            .filter(|r| r.section.is_some() || r.pick == TapePick::Sweeps)
            .count();
        self.list_scroll.scroll_to_item(i + above);
    }

    fn list_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        use crate::drop_list::LitKey;
        let rows = self.list_rows();
        let now = rows.iter().position(|r| r.on);
        // Letters go by the words ("c": Combine sweeps), digits by the sizes.
        let named: Vec<(TapePick, String)> = rows
            .iter()
            .map(|r| (r.pick, r.label.trim_start_matches("≥ ").to_owned()))
            .collect();
        let k = &ev.keystroke;
        let at = std::time::Instant::now();
        match self.lit.key(&named, now, &k.key, k.key_char.as_deref(), at) {
            LitKey::Close => self.close_list(cx),
            LitKey::Pick(p) if !ev.is_held => self.pick(p, cx),
            LitKey::Flip(TapePick::Sweeps) if !ev.is_held => self.pick(TapePick::Sweeps, cx),
            LitKey::Moved => {
                if let Some(i) = self.lit.row(&named, now) {
                    self.reveal(&rows, i);
                }
                cx.notify();
            }
            LitKey::Pick(_) | LitKey::Flip(_) | LitKey::Kept => {}
        }
    }

    fn list(&self, cx: &mut Context<Self>) -> Option<crate::dropdown::OpenList> {
        if !self.list_open {
            return None;
        }
        let t = self.theme;
        let rows = self.list_rows();
        let now = rows.iter().position(|r| r.on);
        let named: Vec<_> = rows.iter().map(|r| (r.pick, String::new())).collect();
        let at = self.lit.row(&named, now);
        let mut list = div()
            .id("tape-list")
            .block_mouse_except_scroll()
            .w(crate::zoom::ui(200.0))
            .flex()
            .flex_col()
            .py_1()
            .bg(t.panel)
            .border_1()
            .border_color(t.accent)
            .rounded_sm()
            .text_size(crate::zoom::ui(12.0));
        for (i, r) in rows.into_iter().enumerate() {
            let (lit, sweeps, pick) = (at == Some(i), r.pick == TapePick::Sweeps, r.pick);
            if let Some(title) = r.section {
                list = list.child(
                    div()
                        .flex_none()
                        .px_2()
                        .pt(crate::zoom::ui(4.0))
                        .pb(crate::zoom::ui(2.0))
                        .text_size(crate::zoom::ui(11.0))
                        .text_color(t.text_dim)
                        .font_weight(gpui::FontWeight::BOLD)
                        .child(title),
                );
            }
            if sweeps {
                list = list.child(div().my_1().h(px(1.0)).flex_none().bg(t.axis_line));
            }
            let check = if r.on { "✓" } else { "" };
            let mark = if sweeps {
                // A switch: a box, as in the menus.
                div()
                    .size(crate::zoom::ui(11.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_color(t.control_edge)
                    .rounded_sm()
                    .text_size(crate::zoom::ui(10.0))
                    .child(check)
            } else {
                div().child(check)
            };
            list = list.child(
                div()
                    .id(("tape-row", i))
                    .h(crate::zoom::ui(22.0))
                    .flex_none()
                    .px_2()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .text_color(t.text_main)
                    .border_l_2()
                    .border_color(if lit {
                        t.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .when(lit, |d| d.bg(t.ghost_selected))
                    .hover(move |d| d.bg(t.ghost_hover))
                    .child(div().w(crate::zoom::ui(12.0)).flex_none().child(mark))
                    .child(r.label)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.pick(pick, cx);
                        }),
                    ),
            );
        }
        Some((list, self.list_scroll.clone(), f32::MAX, t.panel))
    }

    /// The header field's list is open: the plain keys are its own.
    pub fn list_open(&self) -> bool {
        self.list_open
    }

    /// A window position in table coordinates (from the header row's top-left).
    fn table_xy(&self, p: Point<Pixels>) -> (f32, f32) {
        (f(p.x - self.bounds.origin.x), f(p.y - self.bounds.origin.y))
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        if self.picker.close() {
            cx.notify();
        }
        // The scrollback bar: back to live.
        if self.anchor.is_some()
            && f(ev.position.y) >= f(self.bounds.origin.y) + header_row_h()
            && f(ev.position.y) < self.banner_bottom
        {
            self.go_live();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let (x, y) = self.table_xy(ev.position);
        match self.cols.hit(x, y, ev.click_count) {
            HeaderHit::Divider(d) => {
                self.cols.start_drag(d, x);
                cx.stop_propagation();
                cx.notify();
            }
            HeaderHit::AutoFit(c) => {
                let _ = self.column_command(ColumnCmd::AutoFit(c), cx);
                cx.stop_propagation();
            }
            HeaderHit::Row | HeaderHit::Outside => {}
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.cols.drag.is_none() {
            return;
        }
        if ev.pressed_button != Some(MouseButton::Left) {
            self.cols.drag = None;
            cx.notify();
            return;
        }
        let (x, _) = self.table_xy(ev.position);
        if let Some(cmd) = self.cols.drag_to(x) {
            let _ = self.column_command(cmd, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.cols.drag.take().is_some() {
            cx.notify();
        }
    }

    /// Right-click on the header row: the column menu (the workspace shows it, window-wide).
    fn on_right_down(&mut self, ev: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (x, y) = self.table_xy(ev.position);
        if self.cols.hit(x, y, 1) != HeaderHit::Outside {
            cx.emit(ColumnMenu(ev.position));
            cx.stop_propagation();
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.picker.is_open() && !self.list_open() && pane::unavailable_key(self, ev, cx) {
            return;
        }
        let k = &ev.keystroke;
        let m = k.modifiers;
        // The open list takes the plain keys; shortcuts go on.
        if self.list_open && !(m.control || m.alt || m.platform) {
            self.list_key(ev, cx);
            cx.stop_propagation();
            return;
        }
        if !self.picker.is_open() && k.key == "home" && self.anchor.is_some() {
            self.go_live();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.picker.is_open() {
            let today = pane::today(self.frozen, &self.store);
            let outcome = self
                .picker
                .key(ev, today, &crate::sources::pick(&self.feed, cx), cx);
            self.picked(outcome, cx);
        } else if let Some(letter) = k.key_char.as_deref().filter(|c| {
            !m.control
                && !m.alt
                && !m.platform
                && c.len() == 1
                && c.as_bytes()[0].is_ascii_alphabetic()
        }) {
            self.picker.open(letter, cx);
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The symbol picker, empty (`Command::ChangeSymbol`, the header's symbol). One already
    /// open keeps what is typed in it.
    pub fn change_symbol(&mut self, cx: &mut Context<Self>) {
        if !self.picker.is_open() {
            self.close_list(cx);
            self.picker.open("", cx);
            cx.notify();
        }
    }

    pub fn picker_open(&self) -> bool {
        self.picker.is_open()
    }

    fn picker_click(&mut self, row: usize, cx: &mut Context<Self>) {
        let today = pane::today(self.frozen, &self.store);
        let outcome = self
            .picker
            .click(row, today, &crate::sources::pick(&self.feed, cx));
        self.picked(outcome, cx);
    }

    fn picked(&mut self, outcome: PickerKey, cx: &mut Context<Self>) {
        let PickerKey::Confirm(target, product) = outcome else {
            return;
        };
        match self.switch_to(target, cx) {
            Ok(()) => self.picker.switched(product, cx),
            Err(e) => self.picker.error = Some(format!("{e:#}")),
        }
    }

    fn switch_to(&mut self, target: Target, cx: &mut Context<Self>) -> anyhow::Result<()> {
        let feed = crate::sources::retarget(&self.feed, target, cx)?;
        self.set_feed(feed.clone(), cx);
        cx.emit(FeedChanged(feed));
        Ok(())
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        self.common.paints += 1;
        self.bounds = bounds;
        let mut rows = (((f(bounds.size.height) - header_row_h()) / row_h()).floor() as usize)
            .clamp(1, MAX_ROWS);
        if let Some(d) = self.store.try_read() {
            // Scrolled back: the rows hold still as prints arrive (they're counted as newer).
            self.skip = self.skip_now(d.tape.pushed(), d.tape.len());
            // The bar takes the first row's place.
            if self.skip > 0 {
                rows = rows.saturating_sub(1).max(1);
            }
            // Within capacity: no allocation.
            d.tape
                .rows_into(self.skip, self.rule, rows, &mut self.prints);
        }
        self.draw(bounds, rows, window, cx);
        pane::paint_stale_veil(&self.store, bounds, &self.theme, window);
    }

    fn draw(&mut self, bounds: Bounds<Pixels>, rows: usize, window: &mut Window, cx: &mut App) {
        let t = self.theme;
        let hair = 1.0 / window.scale_factor();
        let (ox, top) = (f(bounds.origin.x), f(bounds.origin.y));
        let w = f(bounds.size.width);
        let h = f(bounds.size.height);
        self.pane_w = w;
        window.paint_quad(fill(bounds, t.bg));
        let fmt = self.product.price;
        let qf = self.product.qty;
        let mut s = FixedStr::<48>::new();
        let zone = lines_core::display_tz::current();

        // What each column must hold this frame: its title and its widest text (large prints
        // are bold, the wider face). Columns are laid out from these: never narrower.
        self.cols.name_zone(
            self.prints
                .first()
                .map_or_else(lines_feed::now_utc, |p| p.print.time),
        );
        self.cols
            .measure_headers(&mut self.glyphs, &t, pad(), window);
        let n = self.prints.len().min(rows);
        for i in 0..n {
            let p = self.prints[i].print;
            s.clear();
            let _ = write_tape_time(p.time, &zone, &mut s);
            let tw = self.glyphs.width(s.as_str(), t.text_dim, false, window);
            self.cols.need(TapeCol::Time.index(), tw, pad());
            s.clear();
            let _ = fmt.write(p.price, &mut s);
            let pw = self.glyphs.width(s.as_str(), t.text_main, true, window);
            self.cols.need(TapeCol::Price.index(), pw, pad());
            s.clear();
            let _ = qf.write(p.qty, &mut s);
            let qw = self.glyphs.width(s.as_str(), t.text_main, true, window);
            self.cols.need(TapeCol::Size.index(), qw, pad());
        }
        let mw = self.glyphs.width("▲", t.text_main, false, window);
        self.cols.need(TapeCol::Side.index(), mw, pad() * 0.5);
        let side_w = mw + pad();
        // Narrow: every column narrows to what its numbers need, then the time gives way;
        // price, size and the side marker (direction is never color alone) stay whole.
        self.cols.layout_tape(w);
        self.cols.paint_header(
            &mut self.glyphs,
            &t,
            bounds,
            pad(),
            // The time beside the price, as its cells are (no gap between them).
            &[false, false, false, false],
            window,
            cx,
        );
        let cell = |c: TapeCol| self.cols.cell(c.index(), ox);
        let (time, price, qty, side) = (
            cell(TapeCol::Time),
            cell(TapeCol::Price),
            cell(TapeCol::Size),
            cell(TapeCol::Side),
        );
        let mut oy = top + header_row_h();
        let body = Bounds::new(point(px(ox), px(oy)), size(px(w), px(h - header_row_h())));
        self.banner_bottom = 0.0;
        if self.skip > 0 {
            // Paused: never looks live (`docs/design.md` §7).
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(oy)), size(px(w), px(row_h()))),
                t.warn,
            ));
            s.clear();
            let _ = write!(s, "SCROLLBACK · {} newer (Home / Live)", self.skip);
            let fits = self.glyphs.width(s.as_str(), t.on_warn, true, window) + 2.0 * pad() <= w;
            if !fits {
                s.clear();
                let _ = write!(s, "SCROLLBACK · {} newer", self.skip);
            }
            self.glyphs.paint(
                s.as_str(),
                ox + pad(),
                oy,
                row_h(),
                t.on_warn,
                true,
                window,
                cx,
            );
            oy += row_h();
            self.banner_bottom = oy;
        }
        if self.prints.is_empty() {
            // Filtered to nothing is not "no trades": it says which.
            let empty = if self.rule.min_qty.0 > 0 {
                "no prints at this size"
            } else {
                "no trades yet"
            };
            self.glyphs.paint(
                empty,
                ox + pad(),
                oy + 4.0,
                row_h(),
                t.text_dim,
                false,
                window,
                cx,
            );
            return;
        }
        for i in 0..n {
            let p = self.prints[i].print;
            let y = oy + i as f32 * row_h();
            let large = p.qty >= self.large;
            if large {
                window.paint_quad(fill(
                    Bounds::new(point(px(ox), px(y)), size(px(w), px(row_h()))),
                    t.large_print,
                ));
            }
            let (color, marker) = match p.aggressor {
                Some(Aggressor::Buy) => (t.up, "▲"),
                Some(Aggressor::Sell) => (t.down, "▼"),
                None => (t.text_main, "·"),
            };
            if let Some((x, cw)) = time {
                s.clear();
                let _ = write_tape_time(p.time, &zone, &mut s);
                // Right-aligned: beside the price however wide the column is.
                self.glyphs.paint_right(
                    s.as_str(),
                    x + cw - pad(),
                    y,
                    row_h(),
                    t.text_dim,
                    false,
                    window,
                    cx,
                );
            }
            if let Some((x, cw)) = price {
                s.clear();
                let _ = fmt.write(p.price, &mut s);
                self.glyphs.paint_right(
                    s.as_str(),
                    x + cw - pad(),
                    y,
                    row_h(),
                    color,
                    large,
                    window,
                    cx,
                );
            }
            if let Some((x, cw)) = qty {
                s.clear();
                let _ = qf.write(p.qty, &mut s);
                self.glyphs.paint_right(
                    s.as_str(),
                    x + cw - pad(),
                    y,
                    row_h(),
                    color,
                    large,
                    window,
                    cx,
                );
            }
            if let Some((x, cw)) = side {
                // At its own width from the left: beside the size even when the column takes
                // the leftover (the time gave way and the side column fills).
                self.glyphs.paint_right(
                    marker,
                    x + cw.min(side_w) - pad() * 0.5,
                    y,
                    row_h(),
                    color,
                    false,
                    window,
                    cx,
                );
            }
            window.paint_quad(fill(
                Bounds::new(point(px(ox), px(y + row_h() - hair)), size(px(w), px(hair))),
                t.grid,
            ));
        }
        self.cols.paint_rules(&t, body, window);
    }

    fn header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let mut left = String::with_capacity(48);
        let mut word = None;
        // The source's tag sits between the contract and "Time & sales", in the secondary
        // color.
        let mut tag = None;
        let mut contract = String::new();
        if let Some(title) = pane::unavailable_title(&self.feed) {
            let _ = write!(left, "{title}  Time & sales");
        } else if let Some(d) = self.store.try_read() {
            word = pane::status_word(&d.status);
            contract = pane::contract_text(&d);
            tag = crate::sources::header_tag(&self.feed, cx).map(|s| pane::source_tag(&s));
            pane::keep_refused(&mut contract, &mut tag, self.feed.store().logon_refused());
            left.push_str(&contract);
        }
        let mut right = String::with_capacity(32);
        let mut q = FixedStr::<32>::new();
        let _ = self.product.qty.write(self.large, &mut q);
        if let Some(n) = pane::adopted_note(&self.feed) {
            let _ = write!(right, "{n}  ·  ");
        }
        // The least size shown, when there is one: a filtered tape says so.
        if self.rule.min_qty.0 > 0 {
            let mut m = FixedStr::<32>::new();
            let _ = self.product.qty.write(self.rule.min_qty, &mut m);
            let _ = write!(right, "min ≥ {m}  ·  ");
        }
        let _ = write!(right, "large ≥ {q} ▾");
        // A narrow header drops the source tag first; the contract and words never.
        let tw = pane::text_px(window, crate::zoom::ui(12.0));
        // A narrow pane shows only ⋯, so its header keeps only that gutter free.
        // An unavailable pane paints no canvas, so its last width may be stale: the full gutter.
        let gutter = if pane::unavailable_title(&self.feed).is_some() {
            pane::controls_gutter(crate::layout::PaneKind::Tape)
        } else {
            pane::controls_gutter_at(crate::layout::PaneKind::Tape, self.pane_w)
        };
        // In 100 % units, as `text_px` and the fit's gaps are (the gutter doesn't zoom); 0 or
        // less until the pane is laid out.
        let room = (self.pane_w - gutter) / crate::zoom::get();
        if let Some(tg) = &tag {
            // In 100 % units, as `text_px` and the fit's gaps are (the gutter doesn't zoom).
            let rest = pane::side_header_px(
                true, // a market pane always shows its link marker
                &pane::symbol_words(&contract),
                "Time & sales",
                word,
                self.store.stale_for().is_some(),
                &right,
                &tw,
            );
            let rest = rest + pane::SYMBOL_CHIP_PAD;
            if !pane::source_tag_fits(room, rest, tg, &tw) {
                tag = None;
            }
        }
        let has_contract = !contract.is_empty();
        let stale = self.store.stale_for().is_some();
        // The pane's word only when it fits whole beside everything that never gives way (the
        // right-hand text goes first); else left out, with its gap.
        // The left group's least width: all of it but the pane's word, which gives way first.
        let keep_with = |contract: &str| {
            pane::side_header_keep_px(true, contract, tag.as_deref(), word, None, stale, &tw)
        };
        // The contract is a chip where its box fits beside the rest.
        let as_chip = keep_with(&pane::symbol_words(&left)) + pane::SYMBOL_CHIP_PAD;
        let chip = has_contract && (room <= 0.0 || as_chip <= room);
        let keep = if chip { as_chip } else { keep_with(&left) };
        // The pane's word only when it fits whole beside all that; else left out, with its gap.
        let shows_name =
            has_contract && pane::side_header_shows_name(keep, tw("Time & sales"), room);
        div()
            .flex()
            .flex_row()
            .justify_between()
            .gap_2()
            .whitespace_nowrap()
            .overflow_hidden()
            .px_2()
            .pr(px(gutter))
            .py(pane::small_header_pad())
            .bg(t.panel)
            .border_b_1()
            .border_t_1()
            .border_color(t.axis_line)
            .text_size(crate::zoom::ui(12.0))
            .child(
                pane::header_content()
                    .min_h(pane::small_header_line())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .items_center()
                            .min_w(crate::zoom::ui(keep.ceil() + 1.0))
                            .child(pane::market_link_chip(self.common.link, &t))
                            // The contract (and the tag, when it fits) never gives way; the
                            // pane's name after them is the only item that shrinks: it gives way
                            // first, whole, its gap with it.
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .min_w_0()
                                    .items_center()
                                    .child(if has_contract {
                                        pane::symbol_chip(&left, chip, &t)
                                            .line_height(pane::small_chip_line())
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|v, _: &MouseDownEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    v.change_symbol(cx);
                                                }),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex_shrink_0()
                                            .text_color(t.text_main)
                                            .relative()
                                            .children(crate::layout_rec::text_marker(&left))
                                            .child(left)
                                            .into_any_element()
                                    })
                                    .children(tag.map(|tg| {
                                        div()
                                            .flex_shrink_0()
                                            .ml_2()
                                            .text_color(t.text_dim)
                                            .relative()
                                            .children(crate::layout_rec::text_marker(&tg))
                                            .child(tg)
                                    }))
                                    .when(shows_name, |d| {
                                        d.child(pane::whole_or_none_at(
                                            "Time & sales",
                                            t.text_main,
                                            false,
                                            Some(tw("Time & sales")),
                                        ))
                                    }),
                            )
                            // Every state but live is a word beside the contract that never
                            // gives way, as on the chart: an ended or failed feed must not
                            // read as live (docs/design.md §7).
                            .children(word.map(|w| {
                                div()
                                    .flex_shrink_0()
                                    .text_color(t.text_main)
                                    .relative()
                                    .children(crate::layout_rec::text_marker(w))
                                    .child(w)
                            }))
                            .children(pane::stale_badge(&self.store, &t)),
                    )
                    // Whole or not at all, never cut to a bare "l…". A field: its list sets the
                    // large-print size, the least size shown and sweeps.
                    .child(
                        crate::dropdown::dropdown_list(
                            div()
                                .id("tape-field")
                                .flex()
                                .min_w_0()
                                .cursor_pointer()
                                .rounded_sm()
                                .when(self.list_open, |d| d.bg(t.element_selected))
                                .hover(move |d| d.bg(t.element_hover))
                                .child(pane::whole_or_none(right, t.text_dim, true))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_list(cx);
                                    }),
                                ),
                            self.list(cx),
                        )
                        .on_dismiss(Box::new(cx.listener(
                            |this: &mut Self, _: &MouseDownEvent, _, cx| this.close_list(cx),
                        )))
                        .lint_trigger("large ≥"),
                    ),
            )
    }
}

impl TapeView {
    /// Taking typed text now (the symbol picker): the workspace leaves plain and Alt keys
    /// to it (`commands::runs_while_typing`).
    pub fn takes_text(&self) -> bool {
        self.picker.is_open()
    }
}

impl Render for TapeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let t = self.theme;
        let today = pane::today(self.frozen, &self.store);
        let overlay = self.picker.overlay(
            &t,
            &crate::sources::pick_if(self.picker.is_open(), &self.feed, cx),
            today,
            Self::picker_click,
            cx,
        );
        let offer = self.common.offer_switch;
        let body = match pane::unavailable_body(&self.feed, &t, offer, cx) {
            Some(b) => b.into_any_element(),
            None => {
                let e = entity.clone();
                canvas(
                    // Resize cursors over the column dividers (last frame's layout).
                    move |bounds, window, cx| e.read(cx).cols.divider_hitboxes(bounds, window),
                    move |bounds, hitboxes, window, cx| {
                        pane_columns::set_divider_cursors(&hitboxes, window);
                        entity.update(cx, |view, cx| {
                            let was = view.pane_w;
                            view.paint(bounds, window, cx);
                            // The header's source tag fits by this width: lay it out again
                            // after a resize, even on a quiet feed.
                            if view.pane_w != was {
                                cx.notify();
                            }
                        });
                    },
                )
            }
            .size_full()
            .into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg)
            .child(self.header(window, cx))
            .child(
                div()
                    .id("tape-body")
                    .relative()
                    .flex_1()
                    .size_full()
                    .track_focus(&self.focus)
                    .on_scroll(cx.listener(Self::on_wheel))
                    .on_key_down(cx.listener(Self::on_key_down))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_down))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .child(body)
                    .when_some(overlay, |d, o| d.child(o)),
            )
    }
}

impl crate::picker_view::PickerHost for TapeView {
    fn picker_ui(&mut self) -> &mut crate::picker_view::PickerUi {
        &mut self.picker
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_feed::catalog;

    #[test]
    fn large_print_defaults_follow_the_quantity_unit() {
        assert_eq!(
            default_large_print(&catalog::get(catalog::NQ).unwrap()),
            Qty(10)
        );
        let btc = catalog::get(catalog::BTC_USD).unwrap();
        assert_eq!(
            default_large_print(&btc),
            Qty(10i64.pow(btc.qty.decimals as u32))
        );
    }
}

#[cfg(all(test, feature = "screenshot"))]
mod list_tests {
    use gpui::{AppContext, TestAppContext};

    use super::*;

    /// The size field's list from the keyboard; no letter reaches the symbol picker.
    #[gpui::test]
    fn the_size_list_takes_the_keys(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(crate::picker_view::AppSettings::ephemeral()));
        let feed = crate::chart_view::symbol_studies_tests::feed(lines_feed::catalog::ES);
        let theme = Theme::dark(Default::default());
        let v = cx.new(|cx| TapeView::new(feed, theme, true, Default::default(), cx));
        let cx = cx.add_empty_window();
        let key = |k: &'static str| KeyDownEvent {
            keystroke: gpui::Keystroke {
                key_char: (k.len() == 1).then(|| k.to_owned()),
                ..gpui::Keystroke::parse(k).unwrap()
            },
            is_held: false,
            prefer_character_input: false,
        };
        cx.update(|window, cx| {
            v.update(cx, |v, cx| {
                v.feed.unavailable = None;
                let (large, sweeps) = (v.large, v.rule.sweeps);
                v.toggle_list(cx);
                for k in ["c", "space"] {
                    v.on_key_down(&key(k), window, cx);
                }
                assert!(v.list_open && !v.picker.is_open());
                assert_ne!(v.rule.sweeps, sweeps, "a switch leaves it open");
                for k in ["home", "down", "space"] {
                    v.on_key_down(&key(k), window, cx);
                }
                assert!(v.list_open && v.large == large, "Space picks nothing");
                v.on_key_down(&key("enter"), window, cx);
                assert!(!v.list_open);
                assert_eq!(v.large, Qty(large.0 * 2));
            });
        });
    }
}
