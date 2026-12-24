//! The DOM pane (roadmap 5; order entry roadmap 7): a price ladder of fixed rows indexed by
//! integer ticks.
//!
//! Columns, left to right: the trader's own orders, bid size, price, ask size, traded volume.
//!
//! Trading (`crate::dom_trade` decides, `crate::dom_orders` draws, `crate::trade_bar` is the
//! header): in an **armed** DOM a click in the bid column buys and in the ask column sells, at
//! the row's displayed price (limit; Shift: stop market). Working orders sit in the orders
//! column at their price: drag one to another row to move it (a ghost shows until the broker
//! confirms), right-click it to cancel. Moving and cancelling don't need arming (they never
//! add exposure). Every action is a command sent to the trading core with the click's time;
//! the DOM never waits for an answer. Sizes are numbers with a
//! subtle depth bar behind them; numbers use tabular digits, right-aligned. A slim header row
//! names the columns; its dividers resize them (drag, double-click to fit) and right-clicking
//! it shows or hides them (`crate::pane_columns`). A column is never narrower than its widest
//! current number.
//!
//! Frame flow: the pane polls its store's revision (8 ms) and redraws only on change, so a
//! burst of depth updates coalesces into one frame (decision 0001). Paint `try_lock`s the
//! store, builds the visible rows into a fixed buffer (`lines_core::ladder`, allocation-free,
//! work bounded by the visible price range) and draws them with cached glyphs (`crate::text`).
//!
//! Centring follows the inside market, but never while the pointer is over the ladder
//! (docs/design.md §7); C re-centres, the wheel moves by rows, G / Shift+G change the price
//! grouping (1, 2, 5, 10, 25 ticks, or any value via `--dom-grouping`). Ctrl+K opens the
//! symbol picker (letters are DOM commands here, so typing a symbol needs Ctrl+K first).

use std::fmt::Write as _;
use std::sync::Arc;

use gpui::{
    App, Bounds, Context, EventEmitter, FocusHandle, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render,
    ScrollEvent, Styled, Window, canvas, div, fill, point, prelude::*, px, size,
};
use lines_core::ladder::{
    self, GROUPING_PRESETS, Inside, LadderRow, LadderStats, LadderView, build_ladder, inside_row,
};
use lines_core::{FixedStr, Product};
use lines_feed::catalog::Target;
use lines_feed::store::ChartStore;

use crate::dom_orders::{DragOrder, OrdersLayer};
use crate::dom_trade::{self, DomColumn, EntryCtx, Ghost, Refusal};
use crate::dom_trail::DomTrail;
use crate::feeds::PaneFeed;
use crate::pane::{self, FeedChanged, Pane, PaneCommon};
use crate::pane_columns::{
    self, ColumnCmd, ColumnMenu, Columns, DomCol, HeaderHit, Table, header_row_h,
};
use crate::picker_view::{PickerKey, PickerUi};
use crate::text::{Glyphs, f};
use crate::theme::Theme;
use crate::trade_bar::{self, PaneTrade, TradeDoc, TradePane};
use crate::trading::Trading;
use crate::wsdoc::{DomState, PaneDoc};

/// Most rows a ladder shows (the row buffer is allocated once at this size).
const MAX_ROWS: usize = 256;
const ROW_H_100: f32 = 18.0;
/// [`ROW_H_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn row_h() -> f32 {
    crate::zoom::f(ROW_H_100)
}
/// A ladder row's height, for the trade panel's reckoning of what a short pane holds.
pub(crate) const LADDER_ROW_H: f32 = ROW_H_100;
const TEXT_PX: f32 = 12.0;
const PAD_100: f32 = 6.0;
/// [`PAD_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn pad() -> f32 {
    crate::zoom::f(PAD_100)
}

#[derive(Clone, Debug)]
pub struct DomOptions {
    /// Ticks per row.
    pub grouping: u32,
    /// Start with the price trail on (`--dom-trail`; a DOM's saved `trail` wins).
    pub trail: bool,
    /// `--dom-grouping` was given: it wins over Settings › DOM for this run.
    pub grouping_from_cli: bool,
    /// `--dom-trail` was given.
    pub trail_from_cli: bool,
    /// What the Volume column counts (`--dom-volume`; a DOM's saved choice wins).
    pub volume: lines_core::VapWindow,
}

impl Default for DomOptions {
    fn default() -> Self {
        DomOptions {
            grouping: 1,
            trail: false,
            grouping_from_cli: false,
            trail_from_cli: false,
            volume: lines_core::VapWindow::All,
        }
    }
}

pub struct DomView {
    feed: PaneFeed,
    common: PaneCommon,
    picker: PickerUi,
    store: Arc<ChartStore>,
    theme: Theme,
    /// Screenshot mode: no pointer, nothing time-dependent.
    frozen: bool,
    seen_revision: u64,
    product: Product,
    has_depth: bool,
    /// Whether the source gives the best bid and ask (which book note shows without depth).
    has_bbo: bool,
    /// Why there is no depth, from the source (shown in the empty ladder).
    depth_note: Option<String>,
    /// The ladder's bottom-row note while it shows rows ([`book_note`]): the source's reason,
    /// else "No depth" or "Top of book only" when the source gives none, so empty bid and ask
    /// columns never read as a thin market.
    book_note: Option<String>,
    grouping: u32,
    view: LadderView,
    rows: Vec<LadderRow>,
    stats: LadderStats,
    inside: Inside,
    bounds: Bounds<Pixels>,
    /// Unapplied wheel movement, in rows.
    scroll_rows: f32,
    focus: FocusHandle,
    glyphs: Glyphs,
    /// Column widths and visibility, and this frame's layout.
    cols: Columns,
    /// Account, quantity, bracket, arming (roadmap 7).
    trade: PaneTrade,
    /// This frame's own orders, position and rejections; drags and their ghosts.
    orders: OrdersLayer,
    /// Whether the trading header was last rendered with its narrow labels.
    header_narrow: Option<bool>,
    /// Settings › DOM shows the trade panel's Join buttons (read at each render): a row of the
    /// panel's layout (`trade_bar::panel_rows`).
    joins: bool,
    /// The whole pane's height (last frame's layout; 0 with `pane_w` 0: not laid out yet): which of
    /// the trade panel's rows it has room for.
    pane_h: f32,
    /// The whole pane's width: the ladder's bounds aren't known while its feed is unavailable.
    pane_w: f32,
    /// Whether the columns have been measured once: a ladder first painted under the pointer has
    /// to be.
    cols_measured: bool,
    /// The UI zoom generation the columns were measured at (`crate::zoom`).
    cols_zoom: u32,
    /// Whether the bracket editor was open as last painted: its closing moves rows.
    was_editing: bool,
    /// Whether this pane has a trade panel, whose rows decide if the ladder shows.
    has_panel: bool,
    /// Where price just traded (`crate::dom_trail`), off by default.
    trail: DomTrail,
    /// Which trades the Volume column counts (all by default; saved per pane).
    vap_window: lines_core::VapWindow,
    /// The window the Volume column's title names now (`Session` without a calendar counts
    /// every trade, so it reads as all).
    vap_shown: lines_core::VapWindow,
}

impl EventEmitter<FeedChanged> for DomView {}
impl EventEmitter<ColumnMenu> for DomView {}

impl TradePane for DomView {
    fn trade(&mut self) -> &mut PaneTrade {
        &mut self.trade
    }
    fn trade_ref(&self) -> &PaneTrade {
        &self.trade
    }
    fn trade_store(&self) -> &Arc<ChartStore> {
        &self.store
    }
    fn trade_product(&self) -> &lines_core::Product {
        &self.product
    }
    fn trade_focus(&self) -> &FocusHandle {
        &self.focus
    }
    fn shows_size(&self) -> bool {
        // A short pane's quantity row can have gone.
        self.keys_free() && self.panel_rows().entry
    }
    fn keys_free(&self) -> bool {
        self.trade.bracket_confirm.is_none()
            && self.trade.editor.is_none()
            && !self.picker.is_open()
    }
    fn resize_drawn(&self, order: lines_trading::OrderId) -> bool {
        // A narrow pane can shed the orders column.
        self.cols.cell(DomCol::Orders.index(), 0.0).is_some()
            && self.orders.drawn_alone(order, &self.rows, self.row_units())
    }
    fn send_resize(
        &mut self,
        order: lines_trading::OrderId,
        step: crate::order_resize::SizeStep,
        one_leg: bool,
        cx: &mut Context<Self>,
    ) {
        let issued = std::time::Instant::now();
        let plan = trade_bar::resize_plan(order, step, one_leg, cx);
        let (plan, Some(t)) = (plan, Trading::try_global(cx)) else {
            return;
        };
        // More quantity is more exposure: refused as a new order would be (a stale feed, a
        // misaligned contract); less never is.
        let grow_refused = trade_bar::grow_refusal(
            plan.as_ref().is_ok_and(|p| p.grows),
            self.store.stale_for().is_some(),
            || trade_bar::misaligned(self, cx),
        );
        match plan {
            Err(why) => self.trade.flash(why),
            // More quantity is more exposure: the switch, as for a new order.
            Ok(p) if p.grows && !self.trade.arming.is_armed() => {
                self.trade.flash(dom_trade::ENABLE_TO_TRADE);
            }
            Ok(_) if let Some(why) = grow_refused => {
                self.trade.flash(why);
            }
            Ok(p) => {
                for leg in p.commands {
                    let command = t.submit(lines_trading::Source::Dom, issued, leg.command);
                    self.orders
                        .ghosts
                        .retain(|g| g.order != leg.order || g.qty.is_none());
                    self.orders.ghosts.push(Ghost {
                        order: leg.order,
                        price: leg.price,
                        command,
                        qty: Some(leg.qty),
                        leg: None,
                    });
                }
            }
        }
        cx.notify();
    }
    fn trade_unavailable(&self) -> bool {
        self.feed.unavailable.is_some()
    }
    fn trade_feed(&self) -> Option<&crate::feeds::PaneFeed> {
        Some(&self.feed)
    }
    fn trade_frozen(&self) -> bool {
        self.frozen
    }
}

impl Pane for DomView {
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
        doc.dom = Some(DomState {
            grouping: self.grouping,
            columns: self.cols.save(&DomCol::ALL),
            trail: self.trail.doc(),
            volume: (self.vap_window != lines_core::VapWindow::All)
                .then(|| self.vap_window.key().to_owned()),
        });
        doc.trade = self.trade.doc();
    }

    fn on_hidden_tick(&mut self) {
        self.trade.hidden_tick();
    }

    fn changed(&mut self) -> bool {
        // A source can refuse depth while the feed runs (read here, off the paint path); a
        // change repaints even a quiet feed.
        let mut note = false;
        if let Some(d) = self.store.try_read()
            && (d.depth_note != self.depth_note
                || d.capabilities.depth != self.has_depth
                || d.capabilities.bbo != self.has_bbo)
        {
            self.has_depth = d.capabilities.depth;
            self.has_bbo = d.capabilities.bbo;
            self.depth_note.clone_from(&d.depth_note);
            self.book_note = book_note(&d.capabilities, d.depth_note.as_deref());
            note = true;
        }
        let shown = self.cols.set.is_shown(DomCol::Trail.index());
        note | self.trade.changed() | self.trail.wants_frame(&self.store, shown)
    }

    fn seen_revision(&mut self) -> &mut u64 {
        &mut self.seen_revision
    }

    fn set_feed(&mut self, feed: PaneFeed, cx: &mut Context<Self>) {
        self.picker.close();
        self.store = feed.store().clone();
        {
            let d = self.store.read();
            self.product = d.product.clone();
            self.has_depth = d.capabilities.depth;
            self.has_bbo = d.capabilities.bbo;
            self.depth_note.clone_from(&d.depth_note);
            self.book_note = book_note(&d.capabilities, d.depth_note.as_deref());
        }
        let follow = feed.sub.is_some();
        self.orders = OrdersLayer::default();
        self.feed = feed;
        self.trade.feed_changed(&self.store, follow, cx);
        self.view = LadderView::default();
        self.rows.clear();
        self.stats = LadderStats::default();
        self.inside = Inside::Empty;
        self.seen_revision = u64::MAX;
        self.trail.reset();
        cx.notify();
    }
}

impl DomView {
    /// This DOM's link group (read-only: `PaneHandle::link` needs `&mut App`).
    pub fn link_group(&self) -> crate::layout::LinkGroup {
        self.common.link
    }

    /// A new look (the Settings window's appearance).
    pub(crate) fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }
    pub fn new(
        feed: PaneFeed,
        theme: Theme,
        frozen: bool,
        opts: DomOptions,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = feed.store().clone();
        let (product, has_depth, has_bbo, depth_note, book_note) = {
            let d = store.read();
            (
                d.product.clone(),
                d.capabilities.depth,
                d.capabilities.bbo,
                d.depth_note.clone(),
                book_note(&d.capabilities, d.depth_note.as_deref()),
            )
        };
        pane::watch_store(cx);
        if feed.sub.is_some()
            && let Some(t) = Trading::try_global(cx)
        {
            t.follow(&store);
        }
        let trade = PaneTrade::new(None, cx);
        let mut trail = DomTrail::new(i64::from(opts.grouping.max(1)) * product.price.tick);
        trail.set_enabled(opts.trail);
        let mut cols = Columns::new(Table::Dom);
        sync_trail_column(&mut cols, &trail, false);
        DomView {
            feed,
            common: PaneCommon::default(),
            picker: PickerUi::new(None, cx),
            store,
            theme,
            frozen,
            seen_revision: u64::MAX,
            product,
            has_depth,
            has_bbo,
            depth_note,
            book_note,
            grouping: opts.grouping.max(1),
            view: LadderView::default(),
            rows: Vec::with_capacity(MAX_ROWS),
            stats: LadderStats::default(),
            inside: Inside::Empty,
            bounds: Bounds::default(),
            scroll_rows: 0.0,
            focus: cx.focus_handle(),
            glyphs: Glyphs::new(TEXT_PX),
            cols,
            trade,
            orders: OrdersLayer::default(),
            header_narrow: None,
            joins: true,
            pane_h: 0.0,
            pane_w: 0.0,
            was_editing: false,
            cols_measured: false,
            cols_zoom: crate::zoom::generation(),
            has_panel: false,
            trail,
            vap_window: opts.volume,
            vap_shown: lines_core::VapWindow::All,
        }
    }

    /// Restore the pane's trading choices (account, quantity, bracket, the trading switch:
    /// sticky, as saved). The screenshot fixtures `--enable-trading` and `--enable-hotkeys`
    /// turn the switch and the order hotkeys on too.
    pub fn restore_trade(&mut self, doc: Option<&TradeDoc>, cx: &mut Context<Self>) {
        self.trade = PaneTrade::new(doc, cx);
        if let Some(t) = Trading::try_global(cx) {
            let (on, editor) = (t.start_armed, t.start_editor);
            self.trade.switch_pending = t.start_bracket_switch;
            if on && !self.trade.arming.is_armed() {
                self.trade.arm_event(crate::dom_trade::ArmEvent::Toggle, cx);
            }
            if t.start_hotkeys {
                self.trade.hotkeys = true;
            }
            if editor {
                trade_bar::run(
                    self,
                    crate::commands::TradeCmd::EditBrackets,
                    std::time::Instant::now(),
                    cx,
                );
            }
        }
    }

    /// A new DOM (not restored): hide the columns Settings › DOM › Columns hides.
    pub fn hide_new_columns(&mut self, hidden: &[DomCol]) {
        let specs = self.cols.specs();
        for c in hidden.iter().filter(|c| specs[c.index()].hideable) {
            let _ = self.cols.set.set_shown(specs, c.index(), false);
        }
    }

    /// Restore saved view state (price grouping, columns).
    pub fn restore(&mut self, state: &DomState) {
        self.set_grouping(state.grouping.clamp(1, 10_000));
        self.cols.load(&DomCol::ALL, &state.columns);
        if state.trail.is_some() {
            self.trail.restore(state.trail);
        }
        self.vap_window = restored_window(state.volume.as_deref(), self.vap_window);
        let hidden = state.columns.get(&DomCol::Trail).and_then(|c| c.shown) == Some(false);
        sync_trail_column(&mut self.cols, &self.trail, hidden);
    }

    /// Turn the price trail on or off (its column comes and goes with it).
    pub fn toggle_trail(&mut self, cx: &mut Context<Self>) -> bool {
        let on = !self.trail.enabled();
        self.trail.set_enabled(on);
        sync_trail_column(&mut self.cols, &self.trail, false);
        cx.notify();
        on
    }

    /// The next trail half-life preset; returns it (ms).
    pub fn cycle_trail_half_life(&mut self, cx: &mut Context<Self>) -> u32 {
        let ms = self.trail.cycle_half_life();
        cx.notify();
        ms
    }

    /// The trail's half-life, chosen (the menu's and the palette's presets).
    pub fn set_trail_half_life(&mut self, ms: u32, cx: &mut Context<Self>) {
        self.trail.set_half_life(ms);
        cx.notify();
    }

    /// Count the Volume column over `w` (session, last N minutes, or all).
    pub fn set_vap_window(&mut self, w: lines_core::VapWindow, cx: &mut Context<Self>) {
        self.vap_window = w;
        cx.notify();
    }

    pub fn vap_window(&self) -> lines_core::VapWindow {
        self.vap_window
    }

    pub fn trail(&self) -> &DomTrail {
        &self.trail
    }

    /// A column command on this DOM (decision 0018).
    pub fn column_command(
        &mut self,
        cmd: ColumnCmd,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        // The trail column is the trail: showing it turns the trail on, hiding it off.
        if cmd == ColumnCmd::Toggle(pane_columns::Column::Dom(DomCol::Trail)) {
            self.toggle_trail(cx);
            return Ok(());
        }
        self.cols.apply(cmd)?;
        cx.notify();
        Ok(())
    }

    /// The columns (for the column menu).
    pub fn columns(&self) -> &Columns {
        &self.cols
    }

    /// The symbol picker, empty (`Command::ChangeSymbol`, the header's symbol). One already
    /// open keeps what is typed in it.
    pub fn change_symbol(&mut self, cx: &mut Context<Self>) {
        if !self.picker.is_open() {
            trade_bar::close_account_menu(self, cx);
            // The panel's preset editor goes too: the picker takes the keys.
            self.trade.editor = None;
            self.trade.editor_msg = None;
            self.picker.open("", cx);
            cx.notify();
        }
    }

    /// One of the header's or panel's lists is open: the plain keys are its own.
    pub fn list_open(&self) -> bool {
        self.trade.menu_open()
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

    /// The picker confirmed a target: switch and tell linked panes.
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

    fn row_units(&self) -> i64 {
        self.grouping as i64 * self.product.price.tick
    }

    fn visible_rows(&self) -> usize {
        (((f(self.bounds.size.height) - header_row_h()) / row_h()).floor() as usize)
            .clamp(1, MAX_ROWS)
    }

    /// A window position in table coordinates (from the header row's top-left).
    fn table_xy(&self, p: Point<Pixels>) -> (f32, f32) {
        (f(p.x - self.bounds.origin.x), f(p.y - self.bounds.origin.y))
    }

    // ---- input ---------------------------------------------------------------------

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A popover open in another window: this press only closes it (never an order).
        if crate::popover::press_closes_popover(cx) {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let second = crate::popover::second_press(ev.click_count, ev.position);
        // A click that closes a list (the account list, the picker) does only that: never
        // also an order on the ladder under it. The account list (a popover) takes no focus
        // either; it normally takes the press on its backdrop (`crate::popover`), this is the
        // fallback.
        if self.trade.menu_open() {
            trade_bar::close_account_menu(self, cx);
            cx.stop_propagation();
            return;
        }
        self.focus.focus(window, cx);
        if second {
            // Aimed at what has moved: a ladder row now under the pointer is no order's aim.
            cx.stop_propagation();
            return;
        }
        if !self.ladder_showing() {
            // No ladder shows: no column divider or row to press.
            self.picker.close();
            cx.notify();
            return;
        }
        if self.picker.close() {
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
            HeaderHit::Row => {}
            HeaderHit::Outside => self.body_down(ev, cx),
        }
    }

    /// The ladder row under a window point: its displayed price.
    fn row_at(&self, p: Point<Pixels>) -> Option<lines_core::Price> {
        let (_, y) = self.table_xy(p);
        let y = y - header_row_h();
        if y < 0.0 {
            return None;
        }
        self.rows.get((y / row_h()) as usize).map(|r| r.price)
    }

    /// The column under a window point.
    fn column_at(&self, p: Point<Pixels>) -> Option<DomColumn> {
        let (x, ox) = (f(p.x), f(self.bounds.origin.x));
        [
            (DomCol::Orders, DomColumn::Orders),
            (DomCol::Bid, DomColumn::Bid),
            (DomCol::Price, DomColumn::Price),
            (DomCol::Ask, DomColumn::Ask),
            (DomCol::Volume, DomColumn::Volume),
        ]
        .into_iter()
        .find(|(c, _)| {
            self.cols
                .cell(c.index(), ox)
                .is_some_and(|(cx, w)| x >= cx && x < cx + w)
        })
        .map(|(_, d)| d)
    }

    /// The mark a press in the orders column is on.
    fn mark_pressed(
        &self,
        price: lines_core::Price,
        p: Point<Pixels>,
    ) -> crate::dom_orders::MarkPress {
        let cell = self
            .cols
            .cell(DomCol::Orders.index(), f(self.bounds.origin.x));
        let (cx, w) = cell.unwrap_or((f(p.x), 0.0));
        self.orders
            .press_at(price, self.row_units(), f(p.x) - cx, w)
    }

    /// The step of the hovered mark's − or + under a point, if it is on one.
    fn hover_step(
        &self,
        p: Point<Pixels>,
    ) -> Option<(lines_trading::OrderId, crate::order_resize::SizeStep)> {
        use crate::order_resize::{ResizeHit, SizeStep};
        let id = self.orders.hover?;
        let price = self.orders.price_of(id)?;
        let units = self.row_units();
        let row = self.rows.iter().position(|r| {
            dom_trade::row_of(r.price.0, units) == dom_trade::row_of(price.0, units)
        })?;
        let (_, y) = self.table_xy(p);
        let top = header_row_h() + row as f32 * row_h();
        if y < top - 1.0 || y >= top + row_h() + 1.0 {
            return None;
        }
        let (found, hit) = self.zone_pressed(price, p)?;
        match hit {
            ResizeHit::Down if found == id => Some((id, SizeStep::Down)),
            ResizeHit::Up if found == id => Some((id, SizeStep::Up)),
            _ => None,
        }
    }

    /// The resize control's piece under a point on a row of the orders column.
    fn zone_pressed(
        &self,
        price: lines_core::Price,
        p: Point<Pixels>,
    ) -> Option<(lines_trading::OrderId, crate::order_resize::ResizeHit)> {
        let (cx, w) = self
            .cols
            .cell(DomCol::Orders.index(), f(self.bounds.origin.x))?;
        self.orders.zone_at(price, self.row_units(), f(p.x) - cx, w)
    }

    /// What a click needs (`trade_bar::entry_ctx`, shared with the header's buttons).
    fn entry_ctx(&self, cx: &App) -> Result<EntryCtx, &'static str> {
        trade_bar::entry_ctx(self, cx)
    }

    /// A left press in the ladder: place an order (bid/ask columns, armed), or grab one of
    /// the trader's orders to move it (orders column).
    fn body_down(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        let issued = std::time::Instant::now();
        // A press on the ladder leaves a size being typed (not entered, so the buttons' size is
        // what a click sends).
        let typing = self.trade.resize_edit.take().is_some();
        if self.trade.qty_edit.take().is_some() || typing {
            cx.notify();
        }
        // The hovered mark's − and +: only what is drawn, and it reaches a pixel past its row.
        if let Some((id, step)) = self.hover_step(ev.position) {
            self.send_resize(id, step, ev.modifiers.alt, cx);
            cx.stop_propagation();
            return;
        }
        // An edge marker (`↑ 2 Sell`): centre the ladder on the nearest order past that edge. The
        // rows move because the trader asked; a double-click's second press lands on nothing.
        if let Some(p) = self.orders.edge_at(f(ev.position.x), f(ev.position.y)) {
            self.view
                .recentre(Some(dom_trade::row_of(p.0, self.row_units())));
            crate::popover::mark_moved_under_pointer();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let (Some(price), Some(col)) = (self.row_at(ev.position), self.column_at(ev.position))
        else {
            return;
        };
        if col == DomColumn::Orders {
            let width = f(self.bounds.size.width) / crate::zoom::get();
            let pressed = self.mark_pressed(price, ev.position);
            // A mark for several orders on a pane trading a group: the stack moves as one
            // (`trade_bar::stack_drag`); elsewhere such a mark keeps its refusal.
            if matches!(pressed, crate::dom_orders::MarkPress::Many(_))
                && self.trade.group.is_some()
            {
                self.stack_press(price, ev.position, cx);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            match pressed.order(width) {
                Ok(Some(order)) => {
                    // An unfilled entry's held legs move with it (the setting on): previewed.
                    let legs = match Trading::try_global(cx) {
                        Some(t) if crate::picker_view::settings(cx).move_bracket() => {
                            t.cache.read().held_legs(order)
                        }
                        _ => [None; 2],
                    };
                    let from = Trading::try_global(cx)
                        .and_then(|t| t.cache.read().order(order).and_then(dom_trade::order_price))
                        .unwrap_or(price);
                    // At the order's own price until the pointer moves (with rows grouped, the
                    // pressed row's start would preview a move the release won't send).
                    self.orders.drag = Some(DragOrder::new(order, from, legs));
                }
                Ok(None) => return,
                Err(why) => self.trade.flash(why),
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if !matches!(col, DomColumn::Bid | DomColumn::Ask) {
            return;
        }
        match self.entry_ctx(cx) {
            Err(why) => self.trade.flash(why),
            Ok(ctx) => {
                match dom_trade::click(col, price, ev.modifiers.shift, self.trade.arming, &ctx) {
                    Ok(cmd) => match trade_bar::size_refusal(self, &cmd, cx) {
                        Some(why) => self.trade.flash(why),
                        None => {
                            trade_bar::send(self, lines_trading::Source::Dom, issued, cmd, cx);
                        }
                    },
                    Err(Refusal(why)) => self.trade.flash(why),
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Release after dragging an order: move it to the row under the pointer (unless that is
    /// its own row), with a ghost until the broker confirms.
    /// A press on a mark for several orders, on a pane trading a group: grab the stack if
    /// every order is the group's and at one price; else say why.
    fn stack_press(
        &mut self,
        price: lines_core::Price,
        p: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let (cell_x, w) = self
            .cols
            .cell(DomCol::Orders.index(), f(self.bounds.origin.x))
            .unwrap_or((f(p.x), 0.0));
        let ids = self
            .orders
            .stack_at(price, self.row_units(), f(p.x) - cell_x, w);
        let Some(t) = Trading::try_global(cx) else {
            return;
        };
        let orders: Vec<lines_trading::Order> = {
            let c = t.cache.read();
            ids.iter().filter_map(|id| c.order(*id).cloned()).collect()
        };
        let refs: Vec<&lines_trading::Order> = orders.iter().collect();
        match trade_bar::stack_drag(&self.trade, &refs) {
            Ok(true) => {
                let Some(from) = orders.first().and_then(dom_trade::order_price) else {
                    return;
                };
                self.orders.drag = Some(DragOrder {
                    count: orders.len(),
                    ..DragOrder::new(orders[0].id, from, [None; 2])
                });
                self.orders.drag_stack = orders.iter().map(|o| o.id).collect();
            }
            Ok(false) => {}
            Err(why) => self.trade.flash(why),
        }
    }

    fn drop_order(&mut self, d: DragOrder, cx: &mut Context<Self>) {
        let issued = std::time::Instant::now();
        // A stack: every order to the new row's price, one modify each.
        let stack = std::mem::take(&mut self.orders.drag_stack);
        if d.count > 1 && !stack.is_empty() {
            let units = self.row_units();
            if dom_trade::row_of(d.from.0, units) == dom_trade::row_of(d.to.0, units) {
                return;
            }
            let ghosts =
                trade_bar::move_stack(self, &stack, d.to, lines_trading::Source::Dom, issued, cx);
            self.orders.ghosts.extend(ghosts);
            return;
        }
        let units = self.row_units();
        let Some(t) = Trading::try_global(cx) else {
            return;
        };
        let order = t.cache.read().order(d.order).cloned();
        let Some(o) = order else {
            return;
        };
        let Some(from) = dom_trade::order_price(&o) else {
            return;
        };
        if dom_trade::row_of(from.0, units) == dom_trade::row_of(d.to.0, units) {
            return;
        }
        // A stop never moves across the market (it would trigger at once): refused here, shown
        // as a rejected drag, nothing sent.
        if let Some(why) = trade_bar::stop_move_check(&self.store, &o, d.to) {
            self.trade.flash(why);
            return;
        }
        let with_legs = crate::picker_view::settings(cx).move_bracket();
        let legs = if with_legs {
            t.cache.read().held_legs(o.id)
        } else {
            [None; 2]
        };
        if let Some(cmd) = dom_trade::drag_command(&o, d.to, with_legs) {
            // A broker account on another source's prices: price sanity (`cross_source`).
            let check = trade_bar::pane_check(self, cx);
            let (id, outcome) =
                t.submit_checked(lines_trading::Source::Dom, issued, cmd, Some(check));
            // Its legs move with it (the setting on): their ghosts too. Held (CONFIRM: drag
            // again) or refused before sending: none, so its flash stands.
            self.orders
                .ghosts
                .extend(dom_trade::drag_ghosts(&outcome, legs, o.id, from, d.to, id));
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.trade.resize_armed = true;
        // On the hovered mark's − or + (a pixel past its row) it stays hovered.
        let hover = if self.hover_step(ev.position).is_some() {
            self.orders.hover
        } else {
            (self.column_at(ev.position) == Some(DomColumn::Orders))
                .then(|| self.row_at(ev.position))
                .flatten()
                .and_then(|price| self.zone_pressed(price, ev.position))
                .map(|(id, _)| id)
        };
        if hover != self.orders.hover {
            self.orders.hover = hover;
            cx.notify();
        }
        if let Some(d) = self.orders.drag {
            if ev.pressed_button != Some(MouseButton::Left) {
                self.orders.drag = None;
            } else if let Some(row) = self.row_at(ev.position)
                // On the order's own row (rows grouped): its own price, as the release sends
                // nothing there.
                && let units = self.row_units()
                && let to = if dom_trade::row_of(row.0, units) == dom_trade::row_of(d.from.0, units) {
                    d.from
                } else {
                    row
                }
                && to != d.to
            {
                self.orders.drag = Some(DragOrder { to, ..d });
            } else {
                return;
            }
            cx.notify();
            return;
        }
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

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(d) = self.orders.drag.take() {
            // Released on a ladder row: move there; on its own row, a click: type its size.
            // Anywhere else in the pane: abort.
            if let Some(at) = self.row_at(ev.position) {
                if self.orders.on_row(d.order, at, self.row_units()) {
                    // A stack's mark has no size of one order to type: a click on it does
                    // nothing (moving it is the drag).
                    if d.count > 1 {
                        self.orders.drag_stack.clear();
                    } else {
                        trade_bar::open_resize_field(self, d.order);
                    }
                } else {
                    self.drop_order(d, cx);
                }
            }
            self.orders.drag_stack.clear();
            cx.notify();
        }
        if self.cols.drag.take().is_some() {
            cx.notify();
        }
    }

    /// A release outside the ladder: an order drag is aborted (nothing sent); a column drag
    /// ends.
    fn on_mouse_up_out(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.orders.drag.take().is_some() {
            self.orders.drag_stack.clear();
            cx.notify();
        }
        if self.cols.drag.take().is_some() {
            cx.notify();
        }
    }

    /// Right-click on the header row: the column menu (the workspace shows it, window-wide).
    fn on_right_down(&mut self, ev: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if crate::popover::second_press(ev.click_count, ev.position) || !self.ladder_showing() {
            return;
        }
        let (x, y) = self.table_xy(ev.position);
        if self.cols.hit(x, y, 1) != HeaderHit::Outside {
            cx.emit(ColumnMenu(ev.position));
            cx.stop_propagation();
            return;
        }
        // Right-click one of the trader's orders: cancel it (never needs arming).
        if self.column_at(ev.position) == Some(DomColumn::Orders)
            && let Some(price) = self.row_at(ev.position)
        {
            let width = f(self.bounds.size.width) / crate::zoom::get();
            match self.mark_pressed(price, ev.position).order(width) {
                Ok(Some(order)) => {
                    // The order's own account (on a group, each member's order is its own).
                    let t = Trading::try_global(cx);
                    let account =
                        t.and_then(|t| t.cache.read().order(order).map(|o| o.account.clone()));
                    if let (Some(account), Some(t)) = (account, t) {
                        t.submit(
                            lines_trading::Source::Dom,
                            std::time::Instant::now(),
                            lines_trading::Command::CancelOrder { account, order },
                        );
                    }
                }
                Ok(None) => return,
                Err(why) => self.trade.flash(why),
            }
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        // An order being dragged goes where the pointer last put it: the rows hold still under it,
        // and the wheel never changes its size.
        if !self.ladder_showing() || self.orders.drag.is_some() {
            return;
        }
        // Under the pointer now, and hovered since the pointer last moved.
        let hovered = (self.column_at(ev.position) == Some(DomColumn::Orders))
            .then(|| self.row_at(ev.position))
            .flatten()
            .and_then(|price| self.zone_pressed(price, ev.position))
            .map(|(id, _)| id)
            .filter(|id| self.orders.hover == Some(*id));
        if trade_bar::wheel_resize(self, hovered, ev, window, cx) {
            return;
        }
        // The ladder moves under the pointer: the next mark isn't hovered until it moves.
        if self.orders.hover.take().is_some() {
            cx.notify();
        }
        let dy = f(ev.delta.pixel_delta(window.line_height()).y);
        // Wheel up shows higher prices.
        self.scroll_rows += dy / row_h();
        let whole = self.scroll_rows.trunc();
        if whole != 0.0 {
            self.scroll_rows -= whole;
            self.view.scroll(whole as i64);
            // A row under a still pointer is another price now.
            crate::popover::mark_moved_under_pointer();
            cx.notify();
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.picker.is_open() && !self.list_open() && pane::unavailable_key(self, ev, cx) {
            return;
        }
        let k = &ev.keystroke;
        // Escape drops a price-sanity question (`cross_source`): the next press asks again.
        if k.key == "escape"
            && let Some(t) = Trading::try_global(cx)
        {
            t.clear_sanity();
        }
        // Escape aborts an order drag (nothing sent).
        if self.orders.drag.is_some() && k.key == "escape" {
            self.orders.drag = None;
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
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.trade.menu_open() && crate::popover::closes_on_key(&k.key) {
            trade_bar::close_account_menu(self, cx);
            cx.stop_propagation();
            return;
        }
        if trade_bar::list_key(self, ev, window, cx) {
            cx.stop_propagation();
            return;
        }
        if trade_bar::editor_key(self, ev, cx) {
            cx.stop_propagation();
            return;
        }
        // A working order's size being typed (Alt+Enter: one leg of a linked pair).
        if !(k.modifiers.control || k.modifiers.platform)
            && trade_bar::resize_key(self, k.key.as_str(), k.modifiers.alt, cx)
        {
            cx.stop_propagation();
            return;
        }
        // A size being typed takes the plain keys (digits, Enter, Esc), only while its field is
        // on screen (`qty_key`).
        if !(k.modifiers.control || k.modifiers.alt || k.modifiers.platform)
            && trade_bar::qty_key(self, k.key.as_str(), cx)
        {
            cx.stop_propagation();
            return;
        }
        if k.modifiers.control || k.modifiers.alt || k.modifiers.platform {
            return;
        }
        match k.key.as_str() {
            // Not under an order being dragged: the release would send it to the price the
            // pointer left (as the wheel).
            "c" | "g" if self.orders.drag.is_some() => {}
            "c" => {
                let units = self.row_units();
                let inside = self
                    .store
                    .try_read()
                    .and_then(|d| inside_row(&d.book, d.last_trade, units));
                self.view.recentre(inside);
            }
            "g" => self.set_grouping(next_grouping(self.grouping, k.modifiers.shift)),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn set_grouping(&mut self, g: u32) {
        let old = self.row_units();
        self.grouping = g.max(1);
        self.view.regroup(old, self.row_units());
    }

    // ---- paint ---------------------------------------------------------------------

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        // The header's labels depend on the pane's width, known only after layout: if this
        // frame's width calls for the other label set, render the header again.
        let narrow = trade_bar::is_narrow(f(bounds.size.width) / crate::zoom::get());
        if self.header_narrow != Some(narrow) {
            self.header_narrow = Some(narrow);
            cx.notify();
        }
        self.common.paints += 1;
        self.bounds = bounds;
        // A short pane's ladder: enough to show the market, or nothing, and nothing left to press
        // (what was last drawn is no market to aim at).
        if !self.ladder_showing() {
            self.rows.clear();
            self.orders.forget_edges();
            self.orders.hover = None;
            return;
        }
        let rows = self.visible_rows();
        // Hit-tested here, after layout, from the pointer's actual position: nothing the
        // trader aims at moves while the pointer is over the ladder.
        let hovered =
            !self.frozen && window.is_window_hovered() && bounds.contains(&window.mouse_position());
        let units = self.row_units();
        if let Some(d) = self.store.try_read() {
            self.trail.prepare(&d, units, self.store.feed_clock());
            let inside = inside_row(&d.book, d.last_trade, units);
            self.view.follow(inside, rows, hovered);
            self.inside = ladder::inside(&d.book);
            // The Volume column's window; a session without a calendar is every trade.
            let shown = shown_window(self.vap_window, d.vap_windows.has_sessions());
            if shown != self.vap_shown {
                self.vap_shown = shown;
                // Its title changes width: measured again, hovered or not (only after the
                // trader's own choice, from a menu or the palette, or a symbol change). A column
                // may move under a still pointer: a double-click's second press does nothing.
                self.cols_measured = false;
                crate::popover::mark_moved_under_pointer();
            }
            self.cols.set_volume_header(match shown {
                lines_core::VapWindow::All => "",
                w => w.title(),
            });
            let vap = d.vap_windows.get(shown).unwrap_or(&d.vap);
            match self.view.top_row(rows) {
                Some(top) => {
                    self.stats = build_ladder(
                        &d.book,
                        vap,
                        d.last_trade,
                        units,
                        top,
                        // The note takes the bottom row: the rows above keep their prices.
                        rows - usize::from(self.book_note.is_some() && rows > 1),
                        &mut self.rows,
                    )
                }
                None => self.rows.clear(),
            }
        }
        self.draw(bounds, window, cx);
        pane::paint_stale_veil(&self.store, bounds, &self.theme, window);
    }

    fn draw(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let t = self.theme;
        let hair = 1.0 / window.scale_factor();
        let (ox, top) = (f(bounds.origin.x), f(bounds.origin.y));
        let w = f(bounds.size.width);
        let h = f(bounds.size.height);
        let rect =
            |x: f32, y: f32, w: f32, h: f32| Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
        window.paint_quad(fill(bounds, t.bg));
        // Drawn again below if this frame paints the orders.
        self.orders.forget_edges();
        let fmt = self.product.price;
        let qf = self.product.qty;
        let mut s = FixedStr::<48>::new();

        // What each column must hold this frame: its title and its widest number (bold is
        // the wider face). Columns are laid out from these: never narrower.
        // Not while the pointer rests on the ladder: a column narrowing as a size changes would
        // slide Ask under it, and the next press would sell. A wider number waits, cut, until the
        // pointer leaves.
        let hovered =
            !self.frozen && window.is_window_hovered() && bounds.contains(&window.mouse_position());
        // Every row moves on a zoom change anyway: measure again, hovered or not.
        if self.cols_zoom != crate::zoom::generation() {
            self.cols_zoom = crate::zoom::generation();
            self.cols_measured = false;
        }
        let measure = measures_columns(hovered, self.cols_measured);
        self.cols_measured |= measure;
        if measure {
            self.cols
                .measure_headers(&mut self.glyphs, &t, pad(), window);
        }
        for i in 0..if measure { self.rows.len() } else { 0 } {
            let r = self.rows[i];
            s.clear();
            let _ = fmt.write(r.price, &mut s);
            let pw = self.glyphs.width(s.as_str(), t.text_main, true, window);
            self.cols.need(DomCol::Price.index(), pw, pad());
            for (q, c) in [
                (r.bid, DomCol::Bid),
                (r.ask, DomCol::Ask),
                (r.volume, DomCol::Volume),
            ] {
                if q.0 > 0 {
                    s.clear();
                    let _ = qf.write(q, &mut s);
                    let qw = self.glyphs.width(s.as_str(), t.text_main, true, window);
                    self.cols.need(c.index(), qw, pad());
                }
            }
        }
        // The orders column holds two orders per row, each `S10+` or `10/25` at most.
        if measure {
            let ow = self.glyphs.width("S88+", t.text_main, true, window);
            self.cols
                .need(DomCol::Orders.index(), 2.0 * (ow + 6.0), pad());
        }
        // Narrow: volume, then the trail give way, then the rest narrow to their numbers;
        // only then working orders (the panel still counts them; Cancel all reaches them):
        // bid, price and ask stay whole.
        self.cols.layout_fitting(
            w,
            &[DomCol::Volume.index(), DomCol::Trail.index()],
            &[DomCol::Orders.index()],
        );
        self.cols
            .paint_header(&mut self.glyphs, &t, bounds, pad(), &[false; 5], window, cx);
        let cell = |c: DomCol| self.cols.cell(c.index(), ox);
        let (orders, bid, price, ask, vol) = (
            cell(DomCol::Orders),
            cell(DomCol::Bid),
            cell(DomCol::Price),
            cell(DomCol::Ask),
            cell(DomCol::Volume),
        );
        let oy = top + header_row_h();
        let body_h = h - header_row_h();
        if let Some((x, cw)) = price {
            crate::layout_rec::reserved(window, (x, oy, cw, body_h), "dom-price");
        }
        if let Some((x, cw)) = orders {
            window.paint_quad(fill(rect(x, oy, cw, body_h), t.panel));
        }
        // The ladder's own columns (everything but the orders slot).
        let table_l = [bid, price, ask, vol]
            .into_iter()
            .flatten()
            .map(|c| c.0)
            .fold(f32::INFINITY, f32::min)
            .min(ox + w);
        let body = Bounds::new(point(px(ox), px(oy)), size(px(w), px(body_h)));

        if self.rows.is_empty() {
            let msg = empty_ladder_text(self.has_depth, self.depth_note.as_deref());
            // The ladder's own empty state, across its (empty) price column.
            crate::layout_rec::set_owner("dom-price");
            self.glyphs.paint(
                msg,
                table_l + pad(),
                oy + pad(),
                row_h(),
                t.text_dim,
                false,
                window,
                cx,
            );
            crate::layout_rec::set_owner("");
            return;
        }

        let (max_size, max_vol) = (self.stats.max_size.0.max(1), self.stats.max_volume.0.max(1));
        let flagged = matches!(self.inside, Inside::Locked | Inside::Crossed);
        // A locked or crossed book outlines the inside rows across bid, price and ask.
        let span = match (bid.or(price).or(ask), ask.or(price).or(bid)) {
            (Some(l), Some(r)) => Some((l.0, r.0 + r.1)),
            _ => None,
        };
        for i in 0..self.rows.len() {
            let r = self.rows[i];
            let y = oy + i as f32 * row_h();
            if y + row_h() > top + h + 0.5 {
                break;
            }
            // Bid: inside tint, then a bar growing from the price side outwards.
            if let Some((x, cw)) = bid {
                if r.best_bid {
                    window.paint_quad(fill(rect(x, y, cw, row_h()), t.inside_bid));
                }
                if r.bid.0 > 0 {
                    let bw = (cw * (r.bid.0 as f32 / max_size as f32)).max(hair);
                    window.paint_quad(fill(
                        rect(x + cw - bw, y + 1.0, bw, row_h() - 2.0),
                        t.bid_bar,
                    ));
                    s.clear();
                    let _ = qf.write(r.bid, &mut s);
                    self.glyphs.paint_right(
                        s.as_str(),
                        x + cw - pad(),
                        y,
                        row_h(),
                        t.text_main,
                        r.best_bid,
                        window,
                        cx,
                    );
                }
            }
            if let Some((x, cw)) = ask {
                if r.best_ask {
                    window.paint_quad(fill(rect(x, y, cw, row_h()), t.inside_ask));
                }
                if r.ask.0 > 0 {
                    let aw = (cw * (r.ask.0 as f32 / max_size as f32)).max(hair);
                    window.paint_quad(fill(rect(x, y + 1.0, aw, row_h() - 2.0), t.ask_bar));
                    s.clear();
                    let _ = qf.write(r.ask, &mut s);
                    self.glyphs.paint_right(
                        s.as_str(),
                        x + cw - pad(),
                        y,
                        row_h(),
                        t.text_main,
                        r.best_ask,
                        window,
                        cx,
                    );
                }
            }
            // Price: the last trade's row is tagged like the chart's last-price tag, and it is
            // the only price emphasized (one last-price treatment, as on the chart); the inside
            // market is marked in the bid and ask columns.
            if let Some((x, cw)) = price {
                let (pfg, bold) = if r.last {
                    window.paint_quad(fill(rect(x, y, cw, row_h()), t.last));
                    (t.on_last, true)
                } else {
                    (t.text_main, false)
                };
                s.clear();
                let _ = fmt.write(r.price, &mut s);
                crate::layout_rec::set_owner("dom-price");
                self.glyphs.paint_right(
                    s.as_str(),
                    x + cw - pad(),
                    y,
                    row_h(),
                    pfg,
                    bold,
                    window,
                    cx,
                );
                crate::layout_rec::set_owner("");
            }
            if flagged
                && (r.best_bid || r.best_ask)
                && let Some((l, rr)) = span
            {
                window.paint_quad(fill(rect(l, y, rr - l, hair), t.text_main));
                window.paint_quad(fill(rect(l, y + row_h() - hair, rr - l, hair), t.text_main));
            }
            // Traded volume.
            if let Some((x, cw)) = vol
                && r.volume.0 > 0
            {
                let vw = ((cw - pad()).max(1.0) * (r.volume.0 as f32 / max_vol as f32)).max(hair);
                window.paint_quad(fill(rect(x, y + 2.0, vw, row_h() - 4.0), t.volume_bar));
                s.clear();
                let _ = qf.write(r.volume, &mut s);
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
            window.paint_quad(fill(
                rect(table_l, y + row_h() - hair, ox + w - table_l, hair),
                t.grid,
            ));
        }
        self.trail.paint(
            &self.rows,
            cell(DomCol::Trail),
            oy,
            row_h(),
            top + h,
            &t,
            window,
        );
        // The trader's orders, the position marker and rejections, over the rows.
        if let Some(tr) = Trading::try_global(cx) {
            let contract = trade_bar::contract_of(&self.store);
            for (p, why) in self.orders.prepare(&tr.cache, self.trade.view(), contract) {
                self.trade
                    .flash(format!("{}: {why}", fmt.format::<32>(p).as_str()));
            }
            let units = self.row_units();
            // Screenshot fixture: the newest working entry held dragged (nothing sent).
            if self.orders.drag.is_none()
                && let Some(at) = tr.start_drag_order.as_deref()
                && let (Some(account), Some(contract)) = (self.trade.account.as_ref(), contract)
                && let Ok(p) = self.product.price.scale.parse_decimal(at)
            {
                let with_legs = crate::picker_view::settings(cx).move_bracket();
                if let Some(s) = tr.cache.try_read() {
                    self.orders.drag =
                        DragOrder::fixture(&s, account, contract, lines_core::Price(p), with_legs);
                    // On a group: the stack it stands in (`trade_bar::stack_drag`).
                    if self.trade.group.is_some()
                        && let Some(d) = self.orders.drag.as_mut()
                    {
                        self.orders.drag_stack = d.widen_to_stack(&s, self.trade.view(), contract);
                    }
                }
            }
            if tr.start_order_controls && self.orders.hover.is_none() {
                self.orders.hover = self.orders.first_single(units);
                window.refresh();
            }
            self.orders.paint(
                &mut self.glyphs,
                &t,
                &self.rows,
                units,
                self.product.price.tick,
                orders,
                price,
                oy,
                row_h(),
                hair,
                &self.product.price,
                self.trade
                    .resize_edit
                    .as_ref()
                    .map(|(id, digits)| (*id, digits.as_str())),
                window,
                cx,
            );
        }
        self.cols.paint_rules(&t, body, window);
        // A thin or missing book must not read as the market's real depth: say so on the
        // bottom row (one muted line), so no price the trader aims at moves when it comes or
        // goes.
        if let Some(note) = self.book_note.as_deref()
            && !self.rows.is_empty()
        {
            let note_y = oy + self.rows.len() as f32 * row_h();
            window.paint_quad(fill(rect(ox, note_y, w, top + h - note_y), t.bg));
            // Under the empty Bid column, where the eye looks for the book; from the pane's
            // edge when it would not fit from there.
            let nw = self.glyphs.width(note, t.text_dim, false, window);
            let note_x = bid
                .map(|(x, _)| x + pad())
                .filter(|x| x + nw + pad() <= ox + w)
                .unwrap_or(ox + pad());
            crate::layout_rec::set_owner("dom-price");
            self.glyphs
                .paint(note, note_x, note_y, row_h(), t.text_dim, false, window, cx);
            crate::layout_rec::set_owner("");
        }
    }

    fn header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let mut left = String::with_capacity(64);
        let mut right = String::with_capacity(64);
        let mut word = None;
        // The source's tag sits between the contract and "DOM", in the secondary color.
        let mut tag = None;
        let mut contract = String::new();
        if let Some(title) = pane::unavailable_title(&self.feed) {
            let _ = write!(left, "{title}  DOM");
        } else if let Some(d) = self.store.try_read() {
            word = pane::status_word(&d.status);
            contract = pane::contract_text(&d);
            tag = crate::sources::header_tag(&self.feed, cx).map(|s| pane::source_tag(&s));
            pane::keep_refused(&mut contract, &mut tag, self.feed.store().logon_refused());
            left.push_str(&contract);
        }
        let ticks = if self.grouping == 1 { "tick" } else { "ticks" };
        if let Some(n) = pane::adopted_note(&self.feed) {
            let _ = write!(right, "{n}  ·  ");
        }
        let _ = write!(right, "{} {ticks}/row", self.grouping);
        let state = match self.inside {
            Inside::Locked => Some("locked"),
            Inside::Crossed => Some("crossed"),
            Inside::OneSided => Some("one-sided"),
            _ => None,
        };
        // A narrow header drops the source tag first; the contract and words never.
        let tw = pane::text_px(window, crate::zoom::ui(12.0));
        // A narrow pane shows only ⋯, so its header keeps only that gutter free.
        // An unavailable pane paints no canvas, so its last width may be stale: the full gutter.
        let gutter = if pane::unavailable_title(&self.feed).is_some() {
            pane::controls_gutter(crate::layout::PaneKind::Dom)
        } else {
            pane::controls_gutter_at(crate::layout::PaneKind::Dom, self.pane_w)
        };
        // In 100 % units, as `text_px` and the fit's gaps are (the gutter doesn't zoom); 0 or
        // less until the pane is laid out.
        let room = (self.pane_w - gutter) / crate::zoom::get();
        if let Some(tg) = &tag {
            // In 100 % units, as `text_px` and the fit's gaps are (the gutter doesn't zoom).
            let rest = pane::side_header_px(
                true, // a market pane always shows its link marker
                &pane::symbol_words(&contract),
                "DOM",
                word,
                self.store.stale_for().is_some(),
                &format!("{} {right}", state.unwrap_or("")),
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
            pane::side_header_keep_px(true, contract, tag.as_deref(), word, state, stale, &tw)
        };
        // The contract is a chip where its box fits beside the rest.
        let as_chip = keep_with(&pane::symbol_words(&left)) + pane::SYMBOL_CHIP_PAD;
        let chip = has_contract && (room <= 0.0 || as_chip <= room);
        let keep = if chip { as_chip } else { keep_with(&left) };
        // The pane's word only when it fits whole beside all that; else left out, with its gap.
        let shows_name = has_contract && pane::side_header_shows_name(keep, tw("DOM"), room);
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
                                            "DOM",
                                            t.text_main,
                                            false,
                                            Some(tw("DOM")),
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
                            // The book's state is text, not only colour, and never gives way:
                            // it's counted in the left group's least width.
                            .when_some(state, |d, s| {
                                d.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(t.text_main)
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .relative()
                                        .children(crate::layout_rec::text_marker(s))
                                        .child(s),
                                )
                            })
                            .children(pane::stale_badge(&self.store, &t)),
                    )
                    .child(
                        // Takes only what the left group leaves (zero basis): the contract and
                        // the status word never shrink for it.
                        div()
                            .flex()
                            .flex_row()
                            .flex_1()
                            .justify_end()
                            .gap_2()
                            .min_w_0()
                            .overflow_hidden()
                            .text_color(t.text_dim)
                            // Whole or not at all when the pane is narrow, never a bare "…".
                            .child(pane::whole_or_none(right, t.text_dim, true)),
                    ),
            )
    }
}

/// Whether this frame measures the ladder's columns from its numbers.
/// The Volume window a restored DOM counts: its saved one (a name this build doesn't know, a
/// newer one's, reads as all), else `current` (`--dom-volume`, or all). A DOM saved on all
/// saves nothing, so that flag wins over it.
fn restored_window(saved: Option<&str>, current: lines_core::VapWindow) -> lines_core::VapWindow {
    saved.map_or(current, |w| {
        lines_core::VapWindow::parse(w).unwrap_or_default()
    })
}

/// The window the Volume column shows and names: a session without a calendar is every trade,
/// so it reads plain "Vol".
fn shown_window(w: lines_core::VapWindow, has_sessions: bool) -> lines_core::VapWindow {
    match w {
        lines_core::VapWindow::Session if !has_sessions => lines_core::VapWindow::All,
        w => w,
    }
}

fn measures_columns(hovered: bool, measured: bool) -> bool {
    !hovered || !measured
}

/// What shows where a short pane's ladder would be: only a message the hidden status line can't
/// show (a closed editor's, a refused key's). A short pane shows what fits, with no hint about the
/// rest.
fn short_pane_message(flash: Option<&str>, status: bool, ladder: bool) -> Option<&str> {
    flash.filter(|_| !status && !ladder)
}

/// Whether the ladder shows: the panel's own decision, which keeps it with its quantity row, and
/// room for its header and enough rows for the inside market.
fn ladder_shows(has_panel: bool, rows_ladder: bool, height: f32) -> bool {
    (!has_panel || rows_ladder) && height >= trade_bar::LADDER_MIN_H
}

/// The ladder's bottom-row note while it shows rows: the source's own reason (a refused book,
/// a plan without depth); else, for a source that gives no depth, "Top of book only" when it
/// gives the best bid and ask, "No depth" when it gives neither (only volume rows); `None`
/// with depth.
fn book_note(caps: &lines_core::Capabilities, source: Option<&str>) -> Option<String> {
    match source {
        Some(n) => Some(n.to_owned()),
        None if caps.depth => None,
        None if caps.bbo => Some("Top of book only".to_owned()),
        None => Some("No depth".to_owned()),
    }
}

/// What an empty ladder says: the source's reason if it gave one.
fn empty_ladder_text(has_depth: bool, note: Option<&str>) -> &str {
    match note {
        Some(n) => n,
        None if has_depth => "no depth yet",
        None => "no depth from this source",
    }
}

/// The trail column is shown exactly while the trail is on (unless a saved file hid it).
fn sync_trail_column(cols: &mut Columns, trail: &DomTrail, hidden: bool) {
    let i = DomCol::Trail.index();
    let specs = cols.specs();
    let _ = cols.set.set_shown(specs, i, trail.enabled() && !hidden);
}

/// The next grouping preset after (or before, `back`) `g`; custom values rejoin the presets.
pub fn next_grouping(g: u32, back: bool) -> u32 {
    if back {
        GROUPING_PRESETS
            .iter()
            .rev()
            .copied()
            .find(|&p| p < g)
            .unwrap_or(GROUPING_PRESETS[GROUPING_PRESETS.len() - 1])
    } else {
        GROUPING_PRESETS
            .iter()
            .copied()
            .find(|&p| p > g)
            .unwrap_or(GROUPING_PRESETS[0])
    }
}

impl DomView {
    /// Taking typed text now (the symbol picker, the bracket editor, a size field): the
    /// workspace leaves plain and Alt keys to it (`commands::runs_while_typing`).
    pub fn takes_text(&self) -> bool {
        self.picker.is_open() || self.trade.takes_text()
    }
}

impl DomView {
    /// The trading panel's rows for this pane. The panel lays out in 100 % units
    /// (`crate::zoom`): the pane's size goes in at the zoom's scale.
    fn panel_rows(&self) -> trade_bar::PanelRows {
        let z = crate::zoom::get();
        trade_bar::panel_rows(
            self.pane_w / z,
            self.pane_h / z,
            trade_bar::panel_editing(&self.trade),
            self.joins,
        )
    }

    fn ladder_showing(&self) -> bool {
        ladder_shows(
            self.has_panel,
            self.panel_rows().ladder,
            f(self.bounds.size.height) / crate::zoom::get(),
        )
    }

    /// The pane's height is known only after layout: close the bracket editor if it has no room
    /// (however it was opened). Whether anything changed and needs another frame.
    fn set_pane_size(&mut self, w: f32, h: f32, cx: &mut Context<Self>) -> bool {
        let before = self.panel_rows();
        // A ladder row moves under a still pointer with any change of height too.
        let moved = self.pane_h != h;
        // Render takes every width decision from here.
        let mut changed = self.pane_w != w;
        self.pane_w = w;
        self.pane_h = h;
        changed |= self.panel_rows() != before;
        let z = crate::zoom::get();
        if trade_bar::panel_editing(&self.trade)
            && !trade_bar::editor_fits(w / z, h / z, self.joins)
        {
            trade_bar::close_editor_too_short(&mut self.trade);
            changed = true;
        }
        let editing = trade_bar::panel_editing(&self.trade);
        if moved || changed || editing != self.was_editing {
            // A double-click's second press must not land on what has moved under it.
            crate::popover::mark_moved_under_pointer();
        }
        self.was_editing = editing;
        if changed {
            cx.notify();
        }
        changed
    }
}

impl Render for DomView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let t = self.theme;
        let focus = self.focus.clone();
        PaneTrade::watch_focus(self, &focus, window, cx);
        // The switch is sticky: impossible trading (no contract, feed gone) shows on it as a
        // badge and denies orders; it never flips the switch.
        // The trading panel lays out in 100 % units (`crate::zoom`).
        let width = self.pane_w / crate::zoom::get();
        self.header_narrow = Some(trade_bar::is_narrow(width));
        self.joins = !crate::picker_view::settings(cx).hide_join_buttons;
        let rows = self.panel_rows();
        let trade = trade_bar::dom_bar(self, &self.product, width, rows, &t, cx);
        self.has_panel = trade.is_some();
        // What a short pane has left below the panel.
        let left_over = self.pane_h
            - crate::zoom::f(
                rows.height(width) + pane::header_height(crate::layout::PaneKind::Dom),
            );
        let hidden_note = short_pane_message(self.trade.local_flash(), rows.status, rows.ladder)
            .filter(|_| trade.is_some() && left_over >= row_h() && self.feed.unavailable.is_none())
            .map(|message| {
                div()
                    .absolute()
                    .left(px(8.0))
                    .right(px(8.0))
                    .top_0()
                    .h(px(row_h()))
                    .truncate()
                    .text_size(crate::zoom::ui(12.0))
                    .text_color(t.text_dim)
                    .child(message.to_owned())
            });
        let measure = entity.clone();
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
                        entity.update(cx, |view, cx| view.paint(bounds, window, cx));
                    },
                )
            }
            .size_full()
            .into_any_element(),
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, cx| {
                        let (w, h) = (f(bounds.size.width), f(bounds.size.height));
                        // A notify during paint draws nothing by itself: on a quiet feed the exits
                        // would stay out of view until something else drew.
                        if measure.update(cx, |v, cx| v.set_pane_size(w, h, cx)) {
                            window.request_animation_frame();
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(self.header(window, cx))
            .children(trade)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .size_full()
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::on_key_down))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_down))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up_out))
                    .on_mouse_exit(cx.listener(|v, _, _, cx| {
                        if v.orders.hover.take().is_some() {
                            cx.notify();
                        }
                    }))
                    .on_scroll(cx.listener(Self::on_scroll))
                    .child(body)
                    .children(hidden_note)
                    .when_some(overlay, |d, o| d.child(o)),
            )
    }
}

impl crate::picker_view::PickerHost for DomView {
    fn picker_ui(&mut self) -> &mut crate::picker_view::PickerUi {
        &mut self.picker
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ladder with rows but no book says so in one muted line: the source's own reason
    /// first, else "Top of book only" (best bid and ask only) or "No depth" (neither: only
    /// volume rows); nothing with depth.
    #[test]
    fn a_ladder_without_a_book_says_so() {
        let caps = |depth, bbo| lines_core::Capabilities {
            history: true,
            bbo,
            depth,
            fractional_qty: false,
            always_open: false,
        };
        assert_eq!(book_note(&caps(true, true), None), None);
        assert_eq!(
            book_note(&caps(false, true), None).as_deref(),
            Some("Top of book only")
        );
        assert_eq!(
            book_note(&caps(false, false), None).as_deref(),
            Some("No depth")
        );
        assert_eq!(
            book_note(&caps(true, true), Some("not on your plan")).as_deref(),
            Some("not on your plan")
        );
    }

    #[test]
    fn a_one_level_book_makes_a_whole_ladder_with_blank_rows() {
        use lines_core::{Price, Qty};
        let mut book = lines_core::OrderBook::default();
        book.set(lines_core::Side::Bid, Price(600_000), Qty(3), 1);
        book.set(lines_core::Side::Ask, Price(600_025), Qty(4), 1);
        let units = 25;
        let top = inside_row(&book, None, units).unwrap() + 5;
        let mut rows = Vec::with_capacity(MAX_ROWS);
        let vap = lines_core::VolumeAtPrice::default();
        build_ladder(&book, &vap, None, units, top, 11, &mut rows);
        // Every row is a price to click; only the inside has a size.
        assert_eq!(rows.len(), 11);
        assert!(
            rows.windows(2)
                .all(|w| w[0].price.0 - w[1].price.0 == units)
        );
        let sized: Vec<_> = rows
            .iter()
            .filter(|r| r.bid.0 > 0 || r.ask.0 > 0)
            .map(|r| (r.price, r.bid, r.ask, r.best_bid, r.best_ask))
            .collect();
        assert_eq!(
            sized,
            [
                (Price(600_025), Qty(0), Qty(4), false, true),
                (Price(600_000), Qty(3), Qty(0), true, false),
            ]
        );
    }

    #[test]
    fn an_empty_ladder_gives_the_sources_reason() {
        assert_eq!(empty_ladder_text(true, None), "no depth yet");
        assert_eq!(empty_ladder_text(false, None), "no depth from this source");
        assert_eq!(
            empty_ladder_text(false, Some("not on your plan")),
            "not on your plan"
        );
    }

    /// A short pane says nothing about what doesn't fit; a message with nowhere else to go shows.
    #[test]
    fn a_short_pane_shows_no_hint_only_a_message() {
        assert_eq!(short_pane_message(None, false, false), None, "no hint");
        assert_eq!(short_pane_message(Some("m"), false, false), Some("m"));
        assert_eq!(
            short_pane_message(Some("m"), true, false),
            None,
            "the status line has it"
        );
        assert_eq!(
            short_pane_message(Some("m"), false, true),
            None,
            "the ladder is there"
        );
    }

    /// Columns hold still under a resting pointer (Ask can't slide under it), once measured.
    #[test]
    fn columns_hold_still_under_the_pointer() {
        assert!(measures_columns(false, true));
        assert!(
            measures_columns(true, false),
            "first paint under the pointer"
        );
        assert!(!measures_columns(true, true));
    }

    #[test]
    fn a_ladder_needs_room_for_the_inside_market_and_its_quantity_row() {
        let room = crate::pane_columns::HEADER_ROW_H + 3.0 * ROW_H_100;
        assert!(!ladder_shows(true, true, 0.0));
        assert!(!ladder_shows(true, true, room - 1.0));
        assert!(ladder_shows(true, true, room));
        // Pane 312 px, width 420: the body has 85 px, and the panel's rows still rule it out.
        let rows = trade_bar::panel_rows(420.0, 312.0, false, true);
        assert!(!rows.ladder && !rows.entry);
        assert_eq!(312.0 - 27.0 - rows.height(420.0), 85.0);
        assert!(!ladder_shows(true, rows.ladder, 85.0));
        assert!(
            ladder_shows(false, rows.ladder, 85.0),
            "no panel: no quantity to hide"
        );
    }

    /// A saved window wins, an unknown one reads as all, none keeps the flag's; a session
    /// with no calendar shows as all.
    #[test]
    fn the_volume_window_restores_and_falls_back() {
        use lines_core::VapWindow as W;
        assert_eq!(restored_window(Some("15m"), W::All), W::Minutes(15));
        assert_eq!(restored_window(Some("session"), W::Minutes(5)), W::Session);
        assert_eq!(restored_window(Some("2h"), W::Minutes(5)), W::All);
        assert_eq!(restored_window(None, W::Minutes(30)), W::Minutes(30));
        assert_eq!(shown_window(W::Session, false), W::All);
        assert_eq!(shown_window(W::Session, true), W::Session);
        assert_eq!(shown_window(W::Minutes(60), false), W::Minutes(60));
    }

    #[test]
    fn grouping_cycles_through_presets() {
        assert_eq!(next_grouping(1, false), 2);
        assert_eq!(next_grouping(25, false), 1);
        assert_eq!(next_grouping(3, false), 5, "custom rejoins the presets");
        assert_eq!(next_grouping(1, true), 25);
        assert_eq!(next_grouping(10, true), 5);
    }
}

#[cfg(all(test, feature = "screenshot"))]
mod typing_tests {
    use gpui::{AppContext, TestAppContext};

    use super::*;

    /// The DOM takes typed text while its panel's Qty field is typed in, so the workspace
    /// leaves the replay's keys to it.
    #[gpui::test]
    fn a_dom_takes_text_while_a_size_is_typed(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(crate::picker_view::AppSettings::ephemeral()));
        let feed = crate::chart_view::symbol_studies_tests::feed(lines_feed::catalog::ES);
        let theme = Theme::dark(Default::default());
        let d = cx.new(|cx| DomView::new(feed, theme, true, Default::default(), cx));
        d.update(cx, |d, _| {
            assert!(!d.takes_text());
            d.trade.qty_edit = Some("3".into());
            assert!(d.takes_text());
        });
    }

    /// The narrow panel's limits are one of its lists: one open at a time, closed by the press
    /// that opened them and as every other list is (Esc, a press outside).
    #[gpui::test]
    fn the_limits_open_and_close_as_the_panels_lists(cx: &mut TestAppContext) {
        use crate::trade_bar::{PanelMenu, close_account_menu, toggle_panel_menu};
        cx.update(|cx| cx.set_global(crate::picker_view::AppSettings::ephemeral()));
        let feed = crate::chart_view::symbol_studies_tests::feed(lines_feed::catalog::ES);
        let theme = Theme::dark(Default::default());
        let d = cx.new(|cx| DomView::new(feed, theme, true, Default::default(), cx));
        let cx = cx.add_empty_window();
        let esc = KeyDownEvent {
            keystroke: gpui::Keystroke::parse("escape").unwrap(),
            is_held: false,
            prefer_character_input: false,
        };
        cx.update(|window, cx| {
            d.update(cx, |d, cx| {
                toggle_panel_menu(d, PanelMenu::Qty, cx);
                toggle_panel_menu(d, PanelMenu::Limits, cx);
                assert_eq!(d.trade.panel_menu, Some(PanelMenu::Limits));
                assert!(d.trade.menu_open());
                toggle_panel_menu(d, PanelMenu::Limits, cx);
                assert!(!d.trade.menu_open());
                toggle_panel_menu(d, PanelMenu::Limits, cx);
                d.on_key_down(&esc, window, cx);
                assert!(!d.trade.menu_open(), "Esc");
                toggle_panel_menu(d, PanelMenu::Limits, cx);
                close_account_menu(d, cx);
                assert!(!d.trade.menu_open(), "a press outside");
            });
        });
    }

    /// The wheel scrolls the ladder, but not under an order being dragged: the release would
    /// send it to the price the pointer left, not the one now under it.
    #[gpui::test]
    fn the_ladder_holds_still_while_an_order_is_dragged(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(crate::picker_view::AppSettings::ephemeral()));
        let feed = crate::chart_view::symbol_studies_tests::feed(lines_feed::catalog::ES);
        let theme = Theme::dark(Default::default());
        let d = cx.new(|cx| DomView::new(feed, theme, true, Default::default(), cx));
        let cx = cx.add_empty_window();
        // Half a row, so what it scrolled stays in `scroll_rows`.
        let half = ScrollEvent {
            delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(row_h() / 2.0))),
            ..Default::default()
        };
        cx.update(|window, cx| {
            d.update(cx, |d, cx| {
                d.bounds.size = size(px(400.0), px(900.0));
                assert!(d.ladder_showing());
                let order = lines_trading::OrderId(1);
                let at = lines_core::Price(602_000);
                d.orders.drag = Some(DragOrder::new(order, at, [None; 2]));
                d.on_scroll(&half, window, cx);
                assert_eq!(d.scroll_rows, 0.0);
                assert_eq!(d.orders.drag.map(|o| o.to), Some(at));
                // Nor its keys: G regroups the rows.
                let g = KeyDownEvent {
                    keystroke: gpui::Keystroke::parse("g").unwrap(),
                    is_held: false,
                    prefer_character_input: false,
                };
                let grouping = d.grouping;
                d.on_key_down(&g, window, cx);
                assert_eq!(d.grouping, grouping);
                d.orders.drag = None;
                d.on_key_down(&g, window, cx);
                assert_ne!(d.grouping, grouping);
                d.on_scroll(&half, window, cx);
                assert_eq!(d.scroll_rows, 0.5);
            });
        });
    }
    /// Change symbol with the panel's bracket editor open: what is typed is the picker's.
    #[gpui::test]
    fn the_picker_takes_the_keys_from_the_bracket_editor(cx: &mut TestAppContext) {
        cx.update(|cx| cx.set_global(crate::picker_view::AppSettings::ephemeral()));
        let feed = crate::chart_view::symbol_studies_tests::feed(lines_feed::catalog::ES);
        let theme = Theme::dark(Default::default());
        let d = cx.new(|cx| DomView::new(feed, theme, true, Default::default(), cx));
        let cx = cx.add_empty_window();
        cx.update(|_, cx| {
            d.update(cx, |d, cx| {
                d.feed.unavailable = None;
                d.trade.account = Some(lines_trading::AccountId("paper".into()));
                let edit = crate::commands::TradeCmd::EditBrackets;
                trade_bar::run(d, edit, std::time::Instant::now(), cx);
                assert!(d.trade.editor.is_some());
                d.change_symbol(cx);
                assert!(d.picker_open() && d.trade.editor.is_none());
            });
        });
    }

    /// Qty ▾ and Bracket ▾ from the keyboard: the arrows, Enter; a switch leaves its list
    /// open; no key reaches the DOM's own meanwhile.
    #[gpui::test]
    fn the_panels_lists_take_the_keys(cx: &mut TestAppContext) {
        use crate::trade_bar::{PanelMenu, toggle_panel_menu};
        cx.update(|cx| cx.set_global(crate::picker_view::AppSettings::ephemeral()));
        let feed = crate::chart_view::symbol_studies_tests::feed(lines_feed::catalog::ES);
        let theme = Theme::dark(Default::default());
        let d = cx.new(|cx| DomView::new(feed, theme, true, Default::default(), cx));
        let cx = cx.add_empty_window();
        let key = |k: &'static str, held: bool| KeyDownEvent {
            keystroke: gpui::Keystroke::parse(k).unwrap(),
            is_held: held,
            prefer_character_input: false,
        };
        cx.update(|window, cx| {
            d.update(cx, |d, cx| {
                // The test's feed never starts; a size is saved only for a served one.
                d.feed.unavailable = None;
                let grouping = d.grouping;
                toggle_panel_menu(d, PanelMenu::Qty, cx);
                d.on_key_down(&key("g", false), window, cx);
                assert_eq!(d.grouping, grouping, "the list's key");
                d.on_key_down(&key("home", false), window, cx);
                d.on_key_down(&key("down", false), window, cx);
                d.on_key_down(&key("enter", true), window, cx);
                assert!(d.trade.menu_open(), "a held Enter picks nothing");
                d.on_key_down(&key("enter", false), window, cx);
                assert!(!d.trade.menu_open());
                assert_eq!(
                    crate::trade_bar::pane_size(d, cx),
                    crate::dom_trade::QTY_PRESETS[1]
                );
                // Custom… types one.
                toggle_panel_menu(d, PanelMenu::Qty, cx);
                d.on_key_down(&key("end", false), window, cx);
                d.on_key_down(&key("enter", false), window, cx);
                assert!(!d.trade.menu_open() && d.trade.qty_edit.is_some());
                d.on_key_down(&key("escape", false), window, cx);
                // A bracket, then a switch.
                toggle_panel_menu(d, PanelMenu::Bracket, cx);
                d.on_key_down(&key("home", false), window, cx);
                d.on_key_down(&key("down", false), window, cx);
                d.on_key_down(&key("enter", false), window, cx);
                assert!(!d.trade.menu_open() && d.trade.bracket.is_some());
                toggle_panel_menu(d, PanelMenu::Bracket, cx);
                d.on_key_down(&key("d", false), window, cx);
                for k in ["end", "up", "enter"] {
                    d.on_key_down(&key(k, false), window, cx);
                }
                assert!(d.trade.menu_open(), "Distances in points: a switch");
                // Space only flips a switch.
                d.on_key_down(&key("home", false), window, cx);
                let was = d.trade.bracket;
                d.on_key_down(&key("space", false), window, cx);
                assert!(d.trade.menu_open() && d.trade.bracket == was);
            });
        });
    }
}
