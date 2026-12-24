//! The Positions pane: every open position on every account, or (its header's other tab) every
//! working, pending, held and unresolved order (`positions.rs` builds the rows). A row's Flatten
//! and the header's Flatten all are the DOM's own Flatten for the listed account and contract,
//! behind the same second-press guard; Flatten all asks first. An order row's Cancel (also its
//! right-click menu's) and the header's Cancel all are the DOM's own cancel for each listed
//! order, behind the same guards; Cancel all asks first. A Flatten that can't close, or a
//! cancel the core refuses, is said in the header, as the DOM and the chain say it. A click on
//! a row switches the pane's link group to it. Built from the trading cache's revisions, never
//! the market's, and once a second for a P&L going stale.

use std::sync::Arc;
use std::time::Instant;

use gpui::{
    AnyElement, Context, EventEmitter, FocusHandle, FontWeight, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, Render, SharedString, Styled, Window, canvas, div, prelude::*,
    px,
};
use lines_core::ContractKey;
use lines_feed::store::ChartStore;
use lines_trading::{AccountId, CommandId, OrderId, Role, Source};

use crate::feeds::PaneFeed;
use crate::pane::{self, FeedChanged, Pane, PaneCommon};
use crate::pnl;
use crate::positions::{self as model, Col, List, OrderCol, OrderRow, OrderStatus, Row};
use crate::theme::Theme;
use crate::trading::{TradeCache, Trading};
use crate::wsdoc::{PaneDoc, PositionsState};

const MIN_HIT: f32 = 20.0;
const ROW_H: f32 = 22.0;
/// A press refused because the rows moved under a still pointer.
const ROWS_MOVED: &str = "The rows just changed: check the row and press again";

/// A Flatten sent from here, until its outcome is known (or a minute passes with none).
struct Asked {
    id: CommandId,
    label: String,
    at: Instant,
    /// A cancel's order: refused because it already ended (an entry's cancel took its held
    /// exits with it), it isn't said.
    order: Option<OrderId>,
}

/// A Flatten's market order, watched until it closes or ends without closing.
struct Watching {
    order: OrderId,
    label: String,
    account: AccountId,
    contract: ContractKey,
}

pub struct PositionsView {
    feed: PaneFeed,
    common: PaneCommon,
    focus: FocusHandle,
    store: Arc<ChartStore>,
    theme: Theme,
    cache: Option<Arc<TradeCache>>,
    seen_revision: u64,
    rows: Vec<Row>,
    /// The accounts listed, for the filter and the header's tag.
    accounts: Vec<model::Listed>,
    /// One account, or all.
    filter: Option<AccountId>,
    filter_list: Option<crate::drop_view::Picker<Option<AccountId>>>,
    /// Flatten all asked; waiting for the answer.
    confirm: bool,
    asked: Vec<Asked>,
    watching: Vec<Watching>,
    /// A refusal, a "press again" or what couldn't close, until the next press.
    note: Option<String>,
    /// The pane's width as last drawn, for the columns that fit.
    width: f32,
    /// Accounts that can't be traded through Lines, and why.
    read_only: Vec<(AccountId, String)>,
    /// Paper accounts (options close only there).
    paper: Vec<AccountId>,
    /// A row's Flatten waits for the pointer after the rows move.
    press_guard: model::PressGuard,
    /// Which list the pane shows (saved with the workspace).
    list: List,
    /// Every open and unresolved order of the listed accounts.
    orders: Vec<OrderRow>,
    /// Cancel all asked; waiting for the answer.
    cancel_confirm: bool,
    /// A row's Cancel waits for the pointer after the order rows move.
    order_guard: model::PressGuard<OrderId>,
    /// The order row the last right click was on, for its menu (once).
    menu_object: Option<crate::pane_menu::MenuObject>,
}

impl EventEmitter<FeedChanged> for PositionsView {}

impl Pane for PositionsView {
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
        doc.positions = (!self.list.is_positions()).then_some(PositionsState { list: self.list });
    }

    fn seen_revision(&mut self) -> &mut u64 {
        &mut self.seen_revision
    }

    /// Every account's trading revision, the account list's and the P&L display's: atomics
    /// only, never the market's. And the second, so a P&L going stale is said.
    fn revision(&self) -> u64 {
        let mut r = crate::trading::accounts_epoch().wrapping_mul(1_000_003);
        if let Some(c) = &self.cache {
            r = r.wrapping_add(c.any_revision());
        }
        let second = (lines_feed::now_utc().0 / 1_000) as u64;
        r.wrapping_add(pnl::display_epoch() << 44)
            .wrapping_add(second.wrapping_mul(7_919))
    }

    fn set_feed(&mut self, feed: PaneFeed, cx: &mut Context<Self>) {
        self.store = feed.store().clone();
        self.feed = feed;
        cx.notify();
    }
}

impl PositionsView {
    pub fn new(feed: PaneFeed, theme: Theme, cx: &mut Context<Self>) -> Self {
        let store = feed.store().clone();
        pane::watch_store(cx);
        PositionsView {
            feed,
            common: PaneCommon::default(),
            focus: cx.focus_handle(),
            store,
            theme,
            cache: Trading::try_global(cx).map(|t| t.cache.clone()),
            seen_revision: u64::MAX,
            rows: Vec::new(),
            accounts: Vec::new(),
            filter: None,
            filter_list: None,
            confirm: false,
            asked: Vec::new(),
            watching: Vec::new(),
            note: None,
            width: 0.0,
            read_only: Vec::new(),
            paper: Vec::new(),
            press_guard: model::PressGuard::default(),
            list: List::Positions,
            orders: Vec::new(),
            cancel_confirm: false,
            order_guard: model::PressGuard::default(),
            menu_object: None,
        }
    }

    /// A saved pane's list.
    pub fn restore(&mut self, s: &PositionsState) {
        self.list = s.list;
    }

    pub fn list(&self) -> List {
        self.list
    }

    /// Show positions or working orders (the header's tabs, the pane menu, the palette).
    pub fn set_list(&mut self, list: List, cx: &mut Context<Self>) {
        if self.list != list {
            self.list = list;
            self.confirm = false;
            self.cancel_confirm = false;
            // The note stays: a Flatten that couldn't close is still said on either list.
            self.seen_revision = u64::MAX;
        }
        cx.notify();
    }

    /// How many orders the Orders tab lists.
    pub fn order_count(&self) -> usize {
        self.orders.len()
    }

    /// The order row the last right click was on, for its menu (once).
    pub fn take_menu_object(&mut self) -> Option<crate::pane_menu::MenuObject> {
        self.menu_object.take()
    }

    /// An order row menu's Cancel (`crate::pane_menu::object_items`).
    pub fn order_command(&mut self, c: crate::commands::OrderCmd, cx: &mut Context<Self>) {
        if let crate::commands::OrderCmd::Cancel(id) = c {
            match self.orders.iter().find(|r| r.id.0 == id).cloned() {
                Some(r) => self.cancel(std::slice::from_ref(&r), cx),
                None => self.note = Some("That order is no longer open".to_owned()),
            }
            cx.notify();
        }
    }

    /// The screenshot's order menu (`--context-menu order`): the first order row's.
    pub fn first_order_object(&self) -> Option<crate::pane_menu::MenuObject> {
        self.orders.first().map(|r| self.order_object(r))
    }

    fn order_object(&self, r: &OrderRow) -> crate::pane_menu::MenuObject {
        crate::pane_menu::MenuObject::ListedOrder {
            id: r.id.0,
            title: Self::order_label(r),
            off: self.cancel_reason(r),
        }
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// The account list is open: the plain keys are its own.
    pub fn list_open(&self) -> bool {
        self.filter_list.is_some()
    }

    /// Nothing here takes typed text.
    pub fn takes_text(&self) -> bool {
        false
    }

    /// The rows from the trading state, and what the Flattens sent from here came to; busy
    /// this instant: last time's.
    fn refresh(&mut self, cx: &gpui::App) -> bool {
        let Some(t) = Trading::try_global(cx) else {
            self.rows.clear();
            self.orders.clear();
            return true;
        };
        let infos = t.accounts();
        self.read_only = infos
            .iter()
            .filter_map(|a| a.read_only.clone().map(|why| (a.id.clone(), why)))
            .collect();
        self.paper = infos
            .iter()
            .filter(|a| a.paper)
            .map(|a| a.id.clone())
            .collect();
        self.accounts = infos.into_iter().map(|a| (a.id, a.badge, a.name)).collect();
        if self
            .filter
            .as_ref()
            .is_some_and(|f| !self.accounts.iter().any(|(a, _, _)| a == f))
        {
            self.filter = None;
        }
        let Some(st) = t.cache.try_read() else {
            return false;
        };
        self.rows = model::rows(&st, &self.accounts, self.filter.as_ref());
        self.press_guard.see(&self.rows);
        let orders = model::order_rows(&st, &self.accounts, self.filter.as_ref());
        // Cancel all's question is about the orders it counted: a list that changed under it
        // asks again rather than cancel one that came in since.
        if self.cancel_confirm && !model::same_orders(&self.orders, &orders) {
            self.cancel_confirm = false;
        }
        self.orders = orders;
        self.order_guard.see_orders(&self.orders);
        let mut notes = Vec::new();
        let mut watch = Vec::new();
        self.asked.retain(|a| match st.result(a.id) {
            Some(Err(e)) => {
                let ended = a
                    .order
                    .and_then(|id| st.order(id))
                    .is_some_and(|o| o.state.is_terminal());
                if !ended {
                    notes.push(format!("{}: {}", a.label, e.message));
                }
                false
            }
            Some(Ok(ids)) => {
                for id in ids {
                    if let Some(o) = st.order(*id).filter(|o| o.role == Role::Flatten) {
                        watch.push(Watching {
                            order: *id,
                            label: a.label.clone(),
                            account: o.account.clone(),
                            contract: o.contract,
                        });
                    }
                }
                false
            }
            // An answer that has left the cache's list isn't coming back to us.
            None => a.at.elapsed() < std::time::Duration::from_secs(60),
        });
        self.watching.extend(watch);
        // Accepted isn't closed: the broker can reject the market order, or it can end with
        // nothing to fill on. Said as the chain says it, with the broker's own words.
        self.watching.retain(|w| {
            let Some(o) = st.order(w.order) else {
                return false;
            };
            if !o.state.is_terminal() {
                return true;
            }
            let open = st
                .position(&w.account, w.contract)
                .is_some_and(|p| p.qty != 0);
            let replaced = st
                .open_orders(&w.account, w.contract)
                .any(|x| x.role == Role::Flatten && x.id != w.order);
            if let Some(why) = model::flatten_outcome(&o.state, open, replaced) {
                notes.push(format!("{}: {why}", w.label));
            }
            false
        });
        if !notes.is_empty() {
            // After what Flatten all left, not over it.
            let mut all: Vec<String> = self.note.take().into_iter().collect();
            all.extend(notes);
            self.note = Some(all.join("; "));
        }
        true
    }

    /// A press that sends: refused once after something moved under the pointer, as Flatten
    /// and Cancel all are everywhere (`popover::second_press_exit`), and said.
    fn guarded(&mut self, ev: &MouseDownEvent) -> bool {
        if crate::popover::second_press_exit(ev.click_count, ev.position) {
            self.note = Some("Press again: that press followed a change here".to_owned());
            return false;
        }
        self.note = None;
        true
    }

    /// Why a row's Flatten can't close it here (`None`: it can): a read-only account, or an
    /// option on an account that isn't paper (options trade on paper only; the core's Flatten
    /// would cancel the option's orders, its stop too, and close nothing).
    fn off_reason(&self, row: &Row) -> Option<String> {
        if let Some((_, why)) = self.read_only.iter().find(|(a, _)| *a == row.account) {
            return Some(why.clone());
        }
        let paper = self.paper.contains(&row.account);
        model::option_flatten_off(row.contract, paper).map(str::to_owned)
    }

    /// `ESZ6 · Paper`: what a note names.
    fn label(row: &Row) -> String {
        let product = lines_feed::catalog::get(row.contract.product);
        let name = product.map_or_else(
            || format!("{:?}", row.contract),
            |p| row.contract.label(&p).as_str().to_owned(),
        );
        format!("{name} · {}", row.name)
    }

    fn flatten(&mut self, rows: &[Row], cx: &mut Context<Self>) {
        let Some(t) = Trading::try_global(cx) else {
            self.note = Some("trading isn't running".to_owned());
            return;
        };
        // A row drawn before its position closed: flat now, so nothing goes (a Flatten with
        // nothing to close would cancel that contract's other orders).
        let open: Vec<Row> = match t.cache.try_read() {
            Some(st) => rows
                .iter()
                .filter(|r| {
                    st.position(&r.account, r.contract)
                        .is_some_and(|p| p.qty != 0)
                })
                .cloned()
                .collect(),
            None => rows.to_vec(),
        };
        // What can't close here is left, and said (its orders untouched).
        let (open, off): (Vec<Row>, Vec<Row>) =
            open.into_iter().partition(|r| self.off_reason(r).is_none());
        if let Some(r) = off.first() {
            let why = self.off_reason(r).unwrap_or_default();
            self.note = Some(match off.len() {
                1 => format!("{}: {why}", Self::label(r)),
                n => format!("{n} positions not flattened: {why}"),
            });
        }
        if open.is_empty() {
            if off.is_empty() {
                self.note = Some("Already flat".to_owned());
            }
            return;
        }
        let rows = &open;
        for (r, cmd) in rows.iter().zip(model::flatten_all(rows)) {
            let id = t.submit(Source::Dom, Instant::now(), cmd);
            self.asked.push(Asked {
                id,
                label: Self::label(r),
                at: Instant::now(),
                order: None,
            });
        }
    }

    /// Why a row's Cancel can't cancel it here (`None`: it can): a read-only account, or an
    /// unresolved order (no known state to cancel).
    fn cancel_reason(&self, r: &OrderRow) -> Option<String> {
        if let Some((_, why)) = self.read_only.iter().find(|(a, _)| *a == r.account) {
            return Some(why.clone());
        }
        model::cancel_off(r).map(str::to_owned)
    }

    /// `▲ Buy limit 2 @ 6010.00 · ESZ6 · Paper`: what a note names.
    fn order_label(r: &OrderRow) -> String {
        let product = lines_feed::catalog::get(r.contract.product);
        format!("{} · {}", model::order_title(r, product.as_ref()), r.name)
    }

    /// Each order's own cancel, as the DOM sends it; what can't be canceled here is left and
    /// said, and an order that ended since it was drawn sends nothing.
    fn cancel(&mut self, rows: &[OrderRow], cx: &mut Context<Self>) {
        let Some(t) = Trading::try_global(cx) else {
            self.note = Some("trading isn't running".to_owned());
            return;
        };
        let open: Vec<OrderRow> = match t.cache.try_read() {
            Some(st) => rows
                .iter()
                .filter(|r| {
                    r.status == OrderStatus::Unresolved
                        || st.order(r.id).is_some_and(|o| o.is_open())
                })
                .cloned()
                .collect(),
            None => rows.to_vec(),
        };
        let (open, off): (Vec<OrderRow>, Vec<OrderRow>) = open
            .into_iter()
            .partition(|r| self.cancel_reason(r).is_none());
        if let Some(r) = off.first() {
            let why = self.cancel_reason(r).unwrap_or_default();
            let same = off
                .iter()
                .all(|o| self.cancel_reason(o).as_ref() == Some(&why));
            self.note = Some(match off.len() {
                1 => format!("{}: {why}", Self::order_label(r)),
                n if same => format!("{n} orders not canceled: {why}"),
                n => format!("{n} orders not canceled: each row's Cancel off says why"),
            });
        }
        if open.is_empty() {
            if off.is_empty() {
                self.note = Some(match rows {
                    [r] => format!("{}: no longer open", Self::order_label(r)),
                    _ => "No working orders to cancel".to_owned(),
                });
            }
            return;
        }
        for (r, cmd) in open.iter().zip(model::cancel_all(&open)) {
            let id = t.submit(Source::Dom, Instant::now(), cmd);
            self.asked.push(Asked {
                id,
                label: Self::order_label(r),
                at: Instant::now(),
                order: Some(r.id),
            });
        }
    }

    /// The link group goes to the row: a future's contract, an option's underlying.
    fn switch_to(&mut self, contract: ContractKey, cx: &mut Context<Self>) {
        let target = model::target_of(contract);
        match crate::sources::retarget(&self.feed, target, cx) {
            Ok(feed) => {
                self.set_feed(feed.clone(), cx);
                cx.emit(FeedChanged(feed));
            }
            Err(e) => self.note = Some(format!("Can't show it: {e:#}")),
        }
    }

    fn button(&self, id: SharedString, word: &'static str) -> gpui::Stateful<gpui::Div> {
        let t = self.theme;
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .h(crate::zoom::hit(MIN_HIT))
            .min_w(crate::zoom::hit(MIN_HIT))
            .px_1()
            .rounded_sm()
            .border_1()
            .border_color(t.control_edge)
            .text_color(t.text_main)
            .cursor_pointer()
            .child(word)
    }

    /// Flatten all, or its question: outlined in the warning color, as the DOM's Flatten.
    fn flatten_all(&self, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let amber = |b: gpui::Stateful<gpui::Div>| crate::trade_bar::flatten_look(b, &t);
        if !self.confirm {
            return amber(self.button("positions-flatten-all".into(), "Flatten all"))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        // A popover open anywhere: this press only closes it.
                        if crate::popover::press_closes_popover(cx) {
                            cx.notify();
                            return;
                        }
                        if this.guarded(ev) && !this.rows.is_empty() {
                            this.confirm = true;
                            // The question's buttons appear under the pointer: a double-click's
                            // second press lands on one, and must not answer it.
                            crate::popover::mark_moved_under_pointer();
                        }
                        cx.notify();
                    }),
                )
                .into_any_element();
        }
        div()
            .flex()
            .flex_row()
            .gap_1()
            .items_center()
            .flex_shrink_0()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(model::flatten_prompt(count)),
            )
            .child(
                amber(self.button("positions-flatten-yes".into(), "Flatten")).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if crate::popover::press_closes_popover(cx) {
                            cx.notify();
                            return;
                        }
                        if ev.click_count > 1 {
                            this.note = Some("Press Flatten once to flatten them".to_owned());
                        } else if this.guarded(ev) {
                            this.confirm = false;
                            let rows = this.rows.clone();
                            this.flatten(&rows, cx);
                        }
                        cx.notify();
                    }),
                ),
            )
            .child(
                self.button("positions-flatten-no".into(), "Keep")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.confirm = false;
                            cx.notify();
                        }),
                    ),
            )
            .into_any_element()
    }

    /// Cancel all, or its question, as Flatten all: each listed order's own cancel.
    fn cancel_all(&self, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        if !self.cancel_confirm {
            return self
                .button("positions-cancel-all".into(), "Cancel all")
                .border_color(t.axis_line)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        // A popover open anywhere: this press only closes it.
                        if crate::popover::press_closes_popover(cx) {
                            cx.notify();
                            return;
                        }
                        if this.guarded(ev) && !this.orders.is_empty() {
                            this.cancel_confirm = true;
                            // The question's buttons appear under the pointer: a double-click's
                            // second press lands on one, and must not answer it.
                            crate::popover::mark_moved_under_pointer();
                        }
                        cx.notify();
                    }),
                )
                .into_any_element();
        }
        div()
            .flex()
            .flex_row()
            .gap_1()
            .items_center()
            .flex_shrink_0()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(model::cancel_prompt(count)),
            )
            .child(
                self.button("positions-cancel-yes".into(), "Cancel orders")
                    .border_color(t.destructive)
                    .text_color(t.destructive)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if crate::popover::press_closes_popover(cx) {
                                cx.notify();
                                return;
                            }
                            if ev.click_count > 1 {
                                this.note =
                                    Some("Press Cancel orders once to cancel them".to_owned());
                            } else if this.guarded(ev) {
                                this.cancel_confirm = false;
                                let rows = this.orders.clone();
                                this.cancel(&rows, cx);
                            }
                            cx.notify();
                        }),
                    ),
            )
            .child(
                self.button("positions-cancel-no".into(), "Keep")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.cancel_confirm = false;
                            cx.notify();
                        }),
                    ),
            )
            .into_any_element()
    }

    /// The header's tabs: `Positions 3` and `Orders 4`, the one shown on the selected fill with
    /// an accent edge.
    fn tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let tab = |list: List, n: usize| {
            let on = self.list == list;
            div()
                .id(SharedString::from(match list {
                    List::Positions => "positions-tab-positions",
                    List::Orders => "positions-tab-orders",
                }))
                .flex()
                .items_center()
                .flex_shrink_0()
                .h(crate::zoom::hit(MIN_HIT))
                .px_2()
                .rounded_sm()
                .border_1()
                .cursor_pointer()
                .map(|d| {
                    if on {
                        d.bg(t.element_selected)
                            .border_color(t.accent)
                            .font_weight(FontWeight::SEMIBOLD)
                    } else {
                        d.border_color(t.control_edge)
                            .hover(|s| s.bg(t.element_hover))
                    }
                })
                .child(model::tab_label(list, n))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if crate::popover::press_closes_popover(cx) {
                            cx.notify();
                            return;
                        }
                        this.set_list(list, cx);
                    }),
                )
        };
        div()
            .flex()
            .flex_row()
            .gap_1()
            .flex_shrink_0()
            .child(tab(List::Positions, self.rows.len()))
            .child(tab(List::Orders, self.orders.len()))
    }

    /// The account filter: `All accounts ▾`, or one account's name.
    fn filter_chip(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let word = match &self.filter {
            Some(f) => self
                .accounts
                .iter()
                .find(|(a, _, _)| a == f)
                .map_or_else(|| f.0.clone(), |(_, _, n)| n.clone()),
            None => "All accounts".to_owned(),
        };
        let trigger = div()
            .id("positions-filter")
            .flex_shrink_0()
            .px_1()
            .rounded_sm()
            .border_1()
            .border_color(t.control_edge)
            .cursor_pointer()
            .child(format!("{word} ▾"))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.toggle_filter(cx);
                }),
            );
        let list = self.filter_list.as_ref().map(|l| {
            l.draw(
                "positions-filter-list",
                &t,
                cx,
                |this: &mut Self, k, _, cx| {
                    if let Some(l) = this.filter_list.as_mut() {
                        let p = l.click(k);
                        this.filter_picked(p, cx);
                    }
                },
            )
        });
        let dismiss: crate::popover::OnDismiss =
            Box::new(cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_filter(cx)));
        crate::dropdown::dropdown_list(trigger, list)
            .on_dismiss(dismiss)
            .into_any_element()
    }

    /// Open (or close) the account filter's list: every account, then each one listed.
    fn toggle_filter(&mut self, cx: &mut Context<Self>) {
        use crate::drop_list::Entry;
        if self.filter_list.is_some() {
            self.close_filter(cx);
            return;
        }
        let mut rows = vec![(None, Entry::new("All accounts"))];
        let accounts = self.accounts.iter();
        rows.extend(accounts.map(|(a, _, name)| (Some(a.clone()), Entry::new(name.clone()))));
        self.filter_list = Some(crate::drop_view::Picker::new(rows, &self.filter));
        crate::popover::opened(
            cx,
            crate::popover::Kind::Account,
            |v: &mut Self, cx| v.close_filter(cx),
            |v: &Self| v.filter_list.is_some(),
        );
        cx.notify();
    }

    fn close_filter(&mut self, cx: &mut Context<Self>) {
        if self.filter_list.take().is_some() {
            crate::popover::closed(cx, crate::popover::Kind::Account);
            cx.notify();
        }
    }

    fn filter_picked(
        &mut self,
        p: crate::drop_view::Picked<Option<AccountId>>,
        cx: &mut Context<Self>,
    ) {
        use crate::drop_view::Picked;
        if let Picked::Pick(f) = &p {
            self.filter = f.clone();
            self.confirm = false;
            self.cancel_confirm = false;
            self.seen_revision = u64::MAX;
        }
        if p != Picked::Open {
            self.close_filter(cx);
        }
        cx.notify();
    }

    /// Keys while the filter's list is open: it takes them; shortcuts go on.
    fn on_key_down(&mut self, ev: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        if let Some(l) = self.filter_list.as_mut() {
            let p = l.key(ev);
            cx.stop_propagation();
            self.filter_picked(p, cx);
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let orders = self.list == List::Orders;
        // Flatten all's count: what it can close here (a row whose Flatten is off isn't asked);
        // Cancel all's: what it can cancel here.
        let count = if orders {
            self.orders
                .iter()
                .filter(|r| self.cancel_reason(r).is_none())
                .count()
        } else {
            self.rows
                .iter()
                .filter(|r| self.off_reason(r).is_none())
                .count()
        };
        let badge = if orders {
            model::header_badge_of(
                &self.accounts,
                self.orders.iter().map(|r| r.badge),
                self.filter.as_ref(),
            )
        } else {
            model::header_badge(&self.accounts, &self.rows, self.filter.as_ref())
        };
        let asking = if orders {
            self.cancel_confirm
        } else {
            self.confirm
        };
        div()
            .flex()
            .flex_row()
            .whitespace_nowrap()
            .overflow_hidden()
            .px_2()
            .pr(px(pane::controls_gutter(
                crate::layout::PaneKind::Positions,
            )))
            .py_1()
            .bg(t.panel)
            .border_b_1()
            .border_t_1()
            .border_color(t.axis_line)
            .text_size(crate::zoom::ui(12.0))
            .child(
                pane::header_content()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .items_center()
                            .min_w_0()
                            .overflow_hidden()
                            .children(pane::link_chip(self.common.link, &t))
                            .child(self.tabs(cx))
                            .children(badge.map(|b| {
                                div()
                                    .flex_shrink_0()
                                    .px_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(t.control_edge)
                                    .text_size(crate::zoom::ui(10.0))
                                    .child(b)
                            }))
                            .child(self.filter_chip(cx))
                            .children(self.note.clone().map(|n| {
                                div().min_w_0().truncate().text_color(t.text_main).child(n)
                            })),
                    )
                    // Present while anything it can act on is listed, so it never appears under
                    // a pointer mid-run of presses that had nothing to act on.
                    .when(count > 0 || asking, |d| {
                        if orders {
                            d.child(self.cancel_all(count, cx))
                        } else {
                            d.child(self.flatten_all(count, cx))
                        }
                    }),
            )
    }

    fn cell(col: Col) -> gpui::Div {
        let d = div()
            .flex_shrink_0()
            .w(crate::zoom::ui(col.width()))
            .px_1()
            .overflow_hidden()
            .whitespace_nowrap();
        if col.right() { Self::number(d) } else { d }
    }

    /// A number column: right-aligned Plex Mono (docs/design.md §4, §5).
    fn number(d: gpui::Div) -> gpui::Div {
        d.flex().justify_end().font_family(crate::fonts::MONO)
    }

    fn order_cell(col: OrderCol) -> gpui::Div {
        let d = div()
            .flex_shrink_0()
            .w(crate::zoom::ui(col.width()))
            .px_1()
            .overflow_hidden()
            .whitespace_nowrap();
        if col.right() { Self::number(d) } else { d }
    }

    fn order_titles(&self, cols: &[OrderCol]) -> impl IntoElement {
        let t = self.theme;
        let mut row = div()
            .flex()
            .flex_row()
            .h(crate::zoom::ui(ROW_H))
            .items_center()
            .px_1()
            .text_color(t.text_dim)
            .border_b_1()
            .border_color(t.grid);
        for &c in cols {
            if c == OrderCol::Cancel {
                row = row.child(div().flex_1());
            }
            row = row.child(
                Self::order_cell(c)
                    .font_family(crate::fonts::ui_family())
                    .child(c.title()),
            );
        }
        row
    }

    /// The state as a word on its own look (docs/design.md §3): working filled, part-filled
    /// half filled, pending outlined, held dashed, unresolved outlined in the warning color.
    fn status_chip(&self, s: OrderStatus) -> gpui::Div {
        let t = self.theme;
        let chip = div()
            .relative()
            .flex()
            .items_center()
            .px_1()
            .rounded_sm()
            .border_1()
            .overflow_hidden();
        let chip = match s {
            OrderStatus::Working => chip
                .bg(t.element_selected)
                .border_color(t.control_edge)
                .text_color(t.text_main),
            OrderStatus::PartFilled => chip
                .border_color(t.control_edge)
                .text_color(t.text_main)
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(gpui::relative(0.5))
                        .bg(t.element_selected),
                ),
            OrderStatus::Pending => chip.border_color(t.control_edge).text_color(t.text_dim),
            // 2 px, as a dimmed control's dash: it reads as dashed at DPI 1.0.
            OrderStatus::Held => chip
                .border_2()
                .border_dashed()
                .border_color(t.border_disabled)
                .text_color(t.text_dim),
            OrderStatus::Unresolved => chip.border_color(t.warn).text_color(t.text_main),
        };
        chip.child(div().relative().child(s.word()))
    }

    fn order_row_el(
        &self,
        n: usize,
        cols: &[OrderCol],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme;
        let r = self.orders[n].clone();
        let product = lines_feed::catalog::get(r.contract.product);
        let side_color = match r.side {
            lines_trading::Side::Buy => t.up,
            lines_trading::Side::Sell => t.down,
        };
        let mut el = div()
            .id(SharedString::from(format!("order-{n}")))
            .flex()
            .flex_row()
            .h(crate::zoom::ui(ROW_H))
            .items_center()
            .px_1()
            .border_b_1()
            .border_color(t.grid)
            .cursor_pointer()
            // As the position rows: raised to the panel (the side's up/down is AA there).
            .hover(|s| s.bg(t.panel));
        let side_shown = cols.contains(&OrderCol::Side);
        // Account dropped while the listed kinds differ: the row's kind stays, by its symbol.
        let kind_badge =
            !cols.contains(&OrderCol::Account) && self.orders.iter().any(|o| o.badge != r.badge);
        let badge = |b: &'static str| {
            div()
                .flex_shrink_0()
                .px_0p5()
                .rounded_sm()
                .border_1()
                .border_color(t.control_edge)
                .text_size(crate::zoom::ui(10.0))
                .text_color(t.text_main)
                .child(b)
        };
        for &c in cols {
            if c == OrderCol::Cancel {
                el = el.child(div().flex_1());
            }
            el = el.child(match c {
                OrderCol::Symbol => {
                    let mut name = String::new();
                    if let Some(p) = &product {
                        name.push_str(r.contract.label(p).as_str());
                    }
                    Self::order_cell(c)
                        .flex()
                        .gap_1()
                        .items_center()
                        .when(kind_badge, |d| d.child(badge(r.badge)))
                        .child(div().min_w_0().truncate().child(name))
                }
                OrderCol::Account => Self::order_cell(c)
                    .flex()
                    .gap_1()
                    .items_center()
                    .child(badge(r.badge))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(t.text_dim)
                            .child(r.name.clone()),
                    ),
                OrderCol::Side => Self::order_cell(c)
                    .text_color(side_color)
                    .child(model::order_side_word(r.side)),
                OrderCol::Type => {
                    let mut role = String::new();
                    let _ = model::write_role(&mut role, &r);
                    Self::order_cell(c)
                        .flex()
                        .gap_1()
                        .child(model::kind_word(&r.kind))
                        .when(!role.is_empty(), |d| {
                            d.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(t.text_dim)
                                    .child(role),
                            )
                        })
                }
                OrderCol::Qty => {
                    let mut q = String::new();
                    let _ = model::write_order_qty(&mut q, &r, product.as_ref());
                    Self::order_cell(c)
                        .gap_1()
                        // A dropped Side column: its shape stays, in the side's color.
                        .when(!side_shown, |d| {
                            d.child(
                                div()
                                    .font_family(crate::fonts::ui_family())
                                    .text_color(side_color)
                                    .child(model::side_glyph(r.side)),
                            )
                        })
                        .child(q)
                }
                OrderCol::Price => {
                    let mut p = String::new();
                    let _ =
                        model::write_order_price(&mut p, &r.kind, r.triggered, product.as_ref());
                    if p.is_empty() {
                        Self::order_cell(c)
                            .font_family(crate::fonts::ui_family())
                            .text_color(t.text_dim)
                            .child("at market")
                    } else {
                        Self::order_cell(c).child(p)
                    }
                }
                OrderCol::Status => Self::order_cell(c).child(self.status_chip(r.status)),
                OrderCol::Cancel => {
                    let row = r.clone();
                    let off = self.cancel_reason(&r);
                    let word = if off.is_some() {
                        "Cancel off"
                    } else {
                        "Cancel"
                    };
                    Self::order_cell(c).flex().justify_end().child(
                        self.button(SharedString::from(format!("order-cancel-{n}")), word)
                            .when(off.is_some(), |b| b.text_color(t.text_dim))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if crate::popover::press_closes_popover(cx) {
                                        cx.notify();
                                        return;
                                    }
                                    if let Some(why) = this.cancel_reason(&row) {
                                        this.note =
                                            Some(format!("{}: {why}", Self::order_label(&row)));
                                    } else if !this.order_guard.may_press() {
                                        // Said once; the next press is the trader's own.
                                        this.order_guard.pointer_moved();
                                        this.note = Some(ROWS_MOVED.to_owned());
                                    } else if this.guarded(ev) {
                                        this.cancel(std::slice::from_ref(&row), cx);
                                    }
                                    cx.notify();
                                }),
                            ),
                    )
                }
            });
        }
        let row = r.clone();
        let menu_row = r.clone();
        el.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                this.focus.focus(window, cx);
                if ev.click_count <= 1 {
                    this.switch_to(row.contract, cx);
                }
                cx.notify();
            }),
        )
        // The order's own menu (docs/design.md §6 Menus rule 5); the pane's container opens it.
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _: &MouseDownEvent, _, _| {
                this.menu_object = Some(this.order_object(&menu_row));
            }),
        )
    }

    /// `4 orders`, under the Symbol column.
    fn order_total_row(&self, cols: &[OrderCol]) -> impl IntoElement {
        let t = self.theme;
        let mut el = div()
            .flex()
            .flex_row()
            .h(crate::zoom::ui(ROW_H))
            .items_center()
            .px_1()
            .border_t_1()
            .border_color(t.axis_line)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.text_main);
        if let Some(&c) = cols.first() {
            el = el.child(Self::order_cell(c).child(model::order_count_words(self.orders.len())));
        }
        el
    }

    fn titles(&self, cols: &[Col]) -> impl IntoElement {
        let t = self.theme;
        let mut row = div()
            .flex()
            .flex_row()
            .h(crate::zoom::ui(ROW_H))
            .items_center()
            .px_1()
            .text_color(t.text_dim)
            .border_b_1()
            .border_color(t.grid);
        for &c in cols {
            if c == Col::Flatten {
                row = row.child(div().flex_1());
            }
            row = row.child(
                Self::cell(c)
                    .font_family(crate::fonts::ui_family())
                    .child(c.title()),
            );
        }
        row
    }

    /// A P&L as text, `stale` after it when its price is old: never shown frozen as live. With
    /// no price at all: `no price`, never a zero.
    fn pnl_cell(
        &self,
        col: Col,
        pnl: lines_trading::Money,
        stale: bool,
        money: bool,
        priced: bool,
    ) -> gpui::Div {
        let t = self.theme;
        if money && !priced {
            return Self::cell(col)
                .font_family(crate::fonts::ui_family())
                .text_color(t.text_dim)
                .child("no price");
        }
        let mut s = String::new();
        if money {
            let _ = pnl::write_money(&mut s, pnl);
        }
        let color = if stale || !money {
            t.text_dim
        } else if pnl.0 < 0 {
            t.down
        } else {
            t.text_main
        };
        Self::cell(col)
            .gap_1()
            .text_color(color)
            .when(stale && money, |d| {
                d.child(div().font_family(crate::fonts::ui_family()).child("stale"))
            })
            .child(s)
    }

    fn exits_cell(&self, r: &Row) -> gpui::Div {
        let t = self.theme;
        let product = lines_feed::catalog::get(r.contract.product);
        let underlying = r
            .contract
            .option_key()
            .and_then(|_| lines_feed::catalog::get(r.contract.product));
        let text = |e| {
            let mut s = String::new();
            let _ = model::write_exit(&mut s, e, product.as_ref(), underlying.as_ref());
            s
        };
        let part = |e: model::Exit, color| {
            if e == model::Exit::None {
                div().text_color(t.text_dim).child("none")
            } else {
                div().text_color(color).child(text(e))
            }
        };
        if r.stop == model::Exit::None && r.target == model::Exit::None {
            return Self::cell(Col::Exits).text_color(t.text_dim).child("none");
        }
        Self::cell(Col::Exits)
            .flex()
            .flex_row()
            .gap_1()
            .child(part(r.stop, t.down))
            .child(div().text_color(t.text_dim).child("/"))
            .child(part(r.target, t.order_target))
    }

    fn row_el(
        &self,
        n: usize,
        cols: &[Col],
        money: bool,
        now: Option<lines_core::UtcMillis>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = self.theme;
        let r = self.rows[n].clone();
        let product = lines_feed::catalog::get(r.contract.product);
        let price = |v: Option<f64>| {
            let mut s = String::new();
            if let (Some(v), Some(p)) = (v, &product) {
                let _ = crate::trade_bar::write_avg(&mut s, p, v);
            }
            s
        };
        let stale = now.is_some_and(|now| model::stale(&r, now));
        let mut el = div()
            .id(SharedString::from(format!("position-{n}")))
            .flex()
            .flex_row()
            .h(crate::zoom::ui(ROW_H))
            .items_center()
            .px_1()
            .border_b_1()
            .border_color(t.grid)
            .cursor_pointer()
            // Raised to the panel, not a state token: the row's P&L is in up/down, AA on
            // `panel` but not on the light themes' tinted states.
            .hover(|s| s.bg(t.panel));
        for &c in cols {
            // The Flatten column sits at the pane's right edge, under Flatten all.
            if c == Col::Flatten {
                el = el.child(div().flex_1());
            }
            el = el.child(match c {
                Col::Symbol => {
                    let mut name = String::new();
                    if let Some(p) = &product {
                        name.push_str(r.contract.label(p).as_str());
                    }
                    Self::cell(c).child(name)
                }
                Col::Account => Self::cell(c).text_color(t.text_dim).child(r.name.clone()),
                Col::Side => Self::cell(c)
                    .text_color(if r.qty > 0 { t.up } else { t.down })
                    .child(model::side_word(r.qty)),
                Col::Qty => {
                    let mut q = String::new();
                    match &product {
                        Some(p) => {
                            let _ = p.qty.write(lines_core::Qty(r.qty.abs()), &mut q);
                        }
                        None => q = r.qty.abs().to_string(),
                    }
                    Self::cell(c).child(q)
                }
                Col::Avg => Self::cell(c).child(price(r.avg)),
                Col::Last => Self::cell(c)
                    .when(stale, |d| d.text_color(t.text_dim))
                    .child(price(r.last)),
                Col::Exits => self.exits_cell(&r),
                Col::Pnl => self.pnl_cell(c, r.pnl, stale, money, r.marked_at.is_some()),
                Col::Flatten => {
                    let row = r.clone();
                    // A read-only account (a venue that can't be traded here) says so, and a
                    // press says why, as the DOM's Flatten does.
                    let off = self.off_reason(&r);
                    let word = if off.is_some() {
                        "Flatten off"
                    } else {
                        "Flatten"
                    };
                    Self::cell(c).flex().justify_end().child(
                        self.button(SharedString::from(format!("position-flatten-{n}")), word)
                            .when(off.is_some(), |b| b.text_color(t.text_dim))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    if crate::popover::press_closes_popover(cx) {
                                        cx.notify();
                                        return;
                                    }
                                    if let Some(why) = this.off_reason(&row) {
                                        this.note = Some(why);
                                    } else if !this.press_guard.may_press() {
                                        // Said once; the next press is the trader's own.
                                        this.press_guard.pointer_moved();
                                        this.note = Some(ROWS_MOVED.to_owned());
                                    } else if this.guarded(ev) {
                                        this.flatten(std::slice::from_ref(&row), cx);
                                    }
                                    cx.notify();
                                }),
                            ),
                    )
                }
            });
        }
        let row = r.clone();
        el.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                this.focus.focus(window, cx);
                // A double-click's second press does nothing more.
                if ev.click_count <= 1 {
                    this.switch_to(row.contract, cx);
                }
                cx.notify();
            }),
        )
    }

    /// `3 positions` and their P&L together, under the P&L column.
    fn total_row(
        &self,
        cols: &[Col],
        money: bool,
        now: Option<lines_core::UtcMillis>,
    ) -> impl IntoElement {
        let t = self.theme;
        let (count, total) = model::totals(&self.rows);
        let stale = now.is_some_and(|now| self.rows.iter().any(|r| model::stale(r, now)));
        let mut el = div()
            .flex()
            .flex_row()
            .h(crate::zoom::ui(ROW_H))
            .items_center()
            .px_1()
            .border_t_1()
            .border_color(t.axis_line)
            .font_weight(FontWeight::SEMIBOLD);
        for (i, &c) in cols.iter().enumerate() {
            if c == Col::Flatten {
                el = el.child(div().flex_1());
            }
            el = el.child(match c {
                _ if i == 0 => Self::cell(c).child(model::count_words(count)),
                Col::Pnl => self.pnl_cell(
                    c,
                    total,
                    stale,
                    money,
                    self.rows.iter().all(|r| r.marked_at.is_some()),
                ),
                _ => Self::cell(c),
            });
        }
        el.text_color(t.text_main)
    }
}

impl PositionsView {
    /// The Orders list: titles, a row per order, the count; or "No working orders".
    fn orders_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        if self.orders.is_empty() {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(t.text_dim)
                .child("No working orders")
                .into_any_element();
        }
        // Not measured yet (the first frame): every column, until the width is known.
        let cols = if self.width > 0.0 {
            model::order_cols_at(
                self.width,
                crate::zoom::get(),
                model::many_accounts(&self.orders),
            )
        } else {
            OrderCol::ALL.to_vec()
        };
        let rows: Vec<_> = (0..self.orders.len())
            .map(|n| self.order_row_el(n, &cols, cx).into_any_element())
            .collect();
        div()
            .id("orders-table")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .on_mouse_move(cx.listener(|this, _: &gpui::MouseMoveEvent, _, _| {
                this.order_guard.pointer_moved();
            }))
            .child(self.order_titles(&cols))
            .children(rows)
            .child(self.order_total_row(&cols))
            .into_any_element()
    }
}

impl Render for PositionsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.refresh(cx) {
            // The trading cache was busy this instant: draw again on the next poll.
            self.seen_revision = u64::MAX;
        }
        self.common.paints += 1;
        let t = self.theme;
        let money = crate::picker_view::settings(cx).pnl_display.money();
        // The pane's clock (a replay's market time, a live source's wall time); with none,
        // nothing is called stale rather than judged on another clock.
        let now = Trading::try_global(cx).and_then(|tr| tr.now(&self.store));
        // Nothing left that Flatten all could close: its question goes.
        if !self.rows.iter().any(|r| self.off_reason(r).is_none()) {
            self.confirm = false;
        }
        // Nothing left that Cancel all could cancel: its question goes.
        if !self.orders.iter().any(|r| self.cancel_reason(r).is_none()) {
            self.cancel_confirm = false;
        }
        // Not measured yet (the first frame): every column, until the width is known.
        let cols = if self.width > 0.0 {
            // Fitted at the UI zoom (the columns are drawn at it).
            model::shown_at(self.width, crate::zoom::get())
        } else {
            Col::ALL.to_vec()
        };
        let body = if self.list == List::Orders {
            self.orders_body(cx)
        } else if self.rows.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(t.text_dim)
                .child("Flat")
                .into_any_element()
        } else {
            let rows: Vec<_> = (0..self.rows.len())
                .map(|n| self.row_el(n, &cols, money, now, cx).into_any_element())
                .collect();
            div()
                .id("positions-table")
                .flex_1()
                .min_h_0()
                .overflow_scroll()
                .on_mouse_move(cx.listener(|this, _: &gpui::MouseMoveEvent, _, _| {
                    this.press_guard.pointer_moved();
                }))
                .child(self.titles(&cols))
                .children(rows)
                .child(self.total_row(&cols, money, now))
                .into_any_element()
        };
        // The pane's width, for the columns that fit.
        let measure = {
            let entity = cx.entity();
            canvas(
                move |bounds, window, cx| {
                    let w = f32::from(bounds.size.width);
                    entity.update(cx, |v, cx| {
                        if (v.width - w).abs() > 0.5 {
                            let before = v.width;
                            v.width = w;
                            let z = crate::zoom::get();
                            if before <= 0.0
                                || model::shown_at(before, z) != model::shown_at(w, z)
                                || model::order_cols_at(before, z, true)
                                    != model::order_cols_at(w, z, true)
                                || model::order_cols_at(before, z, false)
                                    != model::order_cols_at(w, z, false)
                            {
                                // Other columns fit: drawn again with them.
                                v.seen_revision = u64::MAX;
                                cx.notify();
                                window.on_next_frame(|window, _| window.refresh());
                            }
                        }
                    });
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg)
            .text_size(crate::zoom::ui(12.0))
            .text_color(t.text_main)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(measure)
            .child(self.header(cx))
            .child(body)
    }
}

/// How many positions are open on every listed account: the workspace's `N open`.
pub fn open_count(cx: &gpui::App) -> Option<usize> {
    let t = Trading::try_global(cx)?;
    let accounts = t.accounts();
    let st = t.cache.try_read()?;
    Some(
        accounts
            .iter()
            .map(|a| st.positions_of(&a.id).filter(|p| p.qty != 0).count())
            .sum(),
    )
}
