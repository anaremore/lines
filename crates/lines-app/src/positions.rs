//! The Positions pane's content, without GPUI: every open position on every account, what it
//! is worth now, its exits, which columns fit, and what its Flatten sends; and its other list,
//! every working, pending, held and unresolved order, with what its Cancel sends. The core
//! decides everything; the money here is the core's own (`PositionView::unrealised`), so
//! nothing is computed twice. The last price is read back from that P&L, for display.

use std::fmt::Write;

use lines_core::{ContractKey, Price, Product, Qty, UtcMillis};
use lines_trading::trigger::{TriggerKind, TriggerView};
use lines_trading::types::ContractSpec;
use lines_trading::{
    AccountId, Command, Money, Order, OrderId, OrderKind, OrderState, PositionView, Role, Side,
};

pub use crate::wsdoc::PositionsList as List;

/// One open position, as the pane shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub account: AccountId,
    /// The account's name, as the trading header shows it.
    pub name: String,
    /// PAPER, SIM or LIVE, as the journal and the trading header say it.
    pub badge: &'static str,
    pub contract: ContractKey,
    pub qty: i64,
    pub avg: Option<f64>,
    pub last: Option<f64>,
    pub pnl: Money,
    /// When the price the P&L was taken at was seen.
    pub marked_at: Option<UtcMillis>,
    pub stop: Exit,
    pub target: Exit,
}

/// A working exit on the position: an order's price, or a trigger's level on the underlying.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub enum Exit {
    #[default]
    None,
    /// A working order at this price, and how many more there are.
    Order(Price, usize),
    /// An option's trigger at this price of its underlying.
    Trigger(Price),
}

/// An account the pane may list: its id, badge and name.
pub type Listed = (AccountId, &'static str, String);

/// What one price unit of one contract is worth, in whole currency.
fn per_unit(product: &Product, contract: ContractKey) -> Option<f64> {
    let spec = ContractSpec::new(product.clone(), contract, Money::ZERO)?;
    let m = spec.money(1, 1);
    let per = m.0 as f64 / Money::UNITS_PER_WHOLE as f64;
    (per != 0.0).then_some(per)
}

/// The price the core's open P&L was taken at: average plus P&L per contract per unit.
pub fn last_price(
    product: &Product,
    contract: ContractKey,
    qty: i64,
    avg: Option<f64>,
    pnl: Money,
) -> Option<f64> {
    let avg = avg?;
    if qty == 0 {
        return None;
    }
    let per = per_unit(product, contract)?;
    let pnl = pnl.0 as f64 / Money::UNITS_PER_WHOLE as f64;
    Some(avg + pnl / (qty as f64 * per))
}

/// A position's stop and target: working orders on the side that closes it (a bracket's legs, an
/// exit, a DOM's plain stop), or, for an option, its triggers. A bracket's legs wait for their
/// entry: while it's open they aren't this position's.
pub fn exits<'a>(
    orders: impl Iterator<Item = &'a Order>,
    triggers: impl Iterator<Item = &'a TriggerView>,
    position: i64,
    entry_open: impl Fn(OrderId) -> bool,
) -> (Exit, Exit) {
    let (mut stop, mut target) = (Exit::None, Exit::None);
    let add = |e: &mut Exit, p: Price| {
        *e = match *e {
            Exit::Order(first, more) => Exit::Order(first, more + 1),
            _ => Exit::Order(p, 0),
        }
    };
    for o in orders {
        // A leg still held for its entry (not working yet) isn't this position's; once the
        // entry has filled at all, its legs work for what filled.
        let held = matches!(o.state, OrderState::Submitted | OrderState::Acked)
            && o.parent.is_some_and(&entry_open);
        if o.side.sign() != -position.signum() || held {
            continue;
        }
        let Some(p) = o.kind.prices().next() else {
            continue;
        };
        let stop_kind = matches!(
            o.kind,
            lines_trading::OrderKind::Stop { .. } | lines_trading::OrderKind::StopLimit { .. }
        );
        match o.role {
            Role::StopLoss => add(&mut stop, p),
            Role::TakeProfit => add(&mut target, p),
            Role::Flatten | Role::Entry => {}
            _ if stop_kind => add(&mut stop, p),
            _ if o.reduce_only => add(&mut target, p),
            _ => {}
        }
    }
    for t in triggers {
        match t.kind {
            TriggerKind::Stop if stop == Exit::None => stop = Exit::Trigger(t.level),
            TriggerKind::Target if target == Exit::None => target = Exit::Trigger(t.level),
            _ => {}
        }
    }
    (stop, target)
}

/// The pane's rows from the trading state: the listed accounts (one, with a filter), positions
/// that aren't flat, the most real accounts first (LIVE before SIM before PAPER), then by contract.
pub fn rows(
    st: &crate::trading::TradeState,
    accounts: &[Listed],
    filter: Option<&AccountId>,
) -> Vec<Row> {
    let mut out = Vec::new();
    for (account, badge, name) in accounts {
        if filter.is_some_and(|f| f != account) {
            continue;
        }
        for p in st.positions_of(account).filter(|p| p.qty != 0) {
            out.push(row(st, account, badge, name, p));
        }
    }
    out.sort_by(|a, b| {
        rank(a.badge)
            .cmp(&rank(b.badge))
            .then(a.account.0.cmp(&b.account.0))
            .then(a.contract.cmp(&b.contract))
    });
    out
}

fn rank(badge: &str) -> u8 {
    match badge {
        "LIVE" => 0,
        "SIM" => 1,
        _ => 2,
    }
}

/// The header's tag: what kind of money the pane shows, in words. On one account, that
/// account's kind; on all accounts, the kinds of the accounts whose positions are listed, most
/// real first ("SIM", "LIVE + SIM"), so a Sim position never sits under a LIVE tag because a
/// live account with nothing open is connected; `None` with no position listed.
pub fn header_badge(
    accounts: &[Listed],
    rows: &[Row],
    filter: Option<&AccountId>,
) -> Option<String> {
    header_badge_of(accounts, rows.iter().map(|r| r.badge), filter)
}

/// [`header_badge`] from the listed rows' badges (positions' or orders').
pub fn header_badge_of(
    accounts: &[Listed],
    badges: impl Iterator<Item = &'static str>,
    filter: Option<&AccountId>,
) -> Option<String> {
    let mut kinds: Vec<&str> = badges.collect();
    kinds.sort_by_key(|b| rank(b));
    kinds.dedup();
    if !kinds.is_empty() {
        return Some(kinds.join(" + "));
    }
    // One account with nothing open: its kind (an id two venues share: the most real).
    filter.and_then(|f| {
        accounts
            .iter()
            .filter(|(a, _, _)| a == f)
            .map(|(_, b, _)| *b)
            .min_by_key(|b| rank(b))
            .map(str::to_owned)
    })
}

fn row(
    st: &crate::trading::TradeState,
    account: &AccountId,
    badge: &'static str,
    name: &str,
    p: &PositionView,
) -> Row {
    let product = lines_feed::catalog::get(p.contract.product);
    // No price yet: no Last to read back (the P&L is a placeholder zero).
    let last = product
        .as_ref()
        .filter(|_| p.marked_at.is_some())
        .and_then(|pr| last_price(pr, p.contract, p.qty, p.avg_price, p.unrealised));
    let (stop, target) = exits(
        st.open_orders(account, p.contract),
        st.triggers()
            .filter(|t| &t.account == account && t.contract == p.contract),
        p.qty,
        |id| st.order(id).is_some_and(|o| o.is_open()),
    );
    Row {
        account: account.clone(),
        name: name.to_owned(),
        badge,
        contract: p.contract,
        qty: p.qty,
        avg: p.avg_price,
        last,
        pnl: p.unrealised,
        marked_at: p.marked_at,
        stop,
        target,
    }
}

/// What became of a Flatten's market order sent from the pane: `Some(word)` when it ended
/// without closing (said in the header, the broker's own reason when it gave one), `None` when
/// it closed or is still working. `open`: the position is still open; `replaced`: another
/// Flatten works on it now.
pub fn flatten_outcome(state: &OrderState, open: bool, replaced: bool) -> Option<String> {
    match state {
        OrderState::Rejected { reason } => Some(format!("couldn't close: {reason}")),
        OrderState::Cancelled if open && !replaced => {
            Some("Flatten canceled: the position is still open".to_owned())
        }
        _ => None,
    }
}

/// A press on a row's Flatten (or Cancel) counts only once the pointer has moved since the
/// rows last changed: a row that closes or comes in slides the others, and a still pointer
/// would be over another position (or order) than the one it was aimed at.
#[derive(Clone, Debug)]
pub struct PressGuard<K = (AccountId, ContractKey)> {
    rows: Vec<K>,
    changed: bool,
}

impl<K> Default for PressGuard<K> {
    fn default() -> Self {
        PressGuard {
            rows: Vec::new(),
            changed: false,
        }
    }
}

impl PressGuard {
    /// The rows as they stand, each render.
    pub fn see(&mut self, rows: &[Row]) {
        self.see_keys(rows.iter().map(|r| (r.account.clone(), r.contract)));
    }
}

impl PressGuard<OrderId> {
    /// The order rows as they stand, each render.
    pub fn see_orders(&mut self, rows: &[OrderRow]) {
        self.see_keys(rows.iter().map(|r| r.id));
    }
}

impl<K: PartialEq> PressGuard<K> {
    fn see_keys(&mut self, now: impl Iterator<Item = K>) {
        let now: Vec<K> = now.collect();
        if now != self.rows {
            self.rows = now;
            self.changed = true;
        }
    }

    pub fn pointer_moved(&mut self) {
        self.changed = false;
    }

    /// Whether a press now means what's under it.
    pub fn may_press(&self) -> bool {
        !self.changed
    }
}

/// Why an option's Flatten can't close it on this account: options trade on paper only here
/// (decision 0028), and the core's Flatten would cancel its orders and close nothing.
pub fn option_flatten_off(contract: ContractKey, paper: bool) -> Option<&'static str> {
    (contract.option_key().is_some() && !paper)
        .then_some("options close on paper only here: close it at the broker")
}

/// How many are open, and their P&L together.
pub fn totals(rows: &[Row]) -> (usize, Money) {
    let pnl = rows.iter().fold(Money::ZERO, |a, r| Money(a.0 + r.pnl.0));
    (rows.len(), pnl)
}

/// `3 positions`, `1 position`.
pub fn count_words(n: usize) -> String {
    if n == 1 {
        "1 position".to_owned()
    } else {
        format!("{n} positions")
    }
}

/// Flatten all's question: `Flatten 3 positions?`.
pub fn flatten_prompt(n: usize) -> String {
    format!("Flatten {}?", count_words(n))
}

/// A row's Flatten: the DOM's Flatten for that account and contract (cancel everything, then
/// close; the owner's rule).
pub fn flatten(row: &Row) -> Command {
    Command::Flatten {
        account: row.account.clone(),
        contract: Some(row.contract),
    }
}

/// Flatten all: each listed position's own Flatten, nothing else.
pub fn flatten_all(rows: &[Row]) -> Vec<Command> {
    rows.iter().map(flatten).collect()
}

/// Whether a row's P&L is older than its market allows: an option's quote age limit by expiry,
/// anything else a few seconds without a price (a feed that stopped). No price yet is stale too.
pub fn stale(row: &Row, now: UtcMillis) -> bool {
    let limit = if row.contract.option_key().is_some() {
        lines_trading::risk::option_quote_stale_ms(row.contract, now)
    } else {
        STALE_MS
    };
    row.marked_at.is_none_or(|t| now.0 - t.0 > limit)
}

/// A future's or crypto's P&L with no price for this long reads stale (twice the feed's own
/// stale limit, as a trigger's underlying).
pub const STALE_MS: i64 = lines_trading::risk::DEFAULT_TRIGGER_STALE_MS;

/// Where a click on a row takes the link group: a future's own contract, and an option's
/// underlying (charts and DOMs show the underlying, and its chain the option).
pub fn target_of(contract: ContractKey) -> lines_feed::catalog::Target {
    use lines_feed::catalog::Target;
    if contract.option_key().is_some() {
        Target::Product(contract.product)
    } else {
        Target::Contract(contract)
    }
}

/// `▲ Long`, `▼ Short`: the side in a shape and a word, never color alone.
pub fn side_word(qty: i64) -> &'static str {
    if qty > 0 { "▲ Long" } else { "▼ Short" }
}

/// An exit as text: `5809.50`, `5809.50 +1`, `SPY 682.50`; nothing when there's none.
pub fn write_exit(
    out: &mut impl Write,
    exit: Exit,
    product: Option<&Product>,
    underlying: Option<&Product>,
) -> std::fmt::Result {
    match exit {
        Exit::None => Ok(()),
        Exit::Order(p, more) => {
            match product {
                Some(pr) => pr.price.write(p, out)?,
                None => write!(out, "{}", p.0)?,
            }
            if more > 0 {
                write!(out, " +{more}")?;
            }
            Ok(())
        }
        Exit::Trigger(level) => match underlying {
            Some(u) => {
                write!(out, "{} ", u.symbol)?;
                u.price.write(level, out)
            }
            None => write!(out, "{}", level.0),
        },
    }
}

/// The header's state, beside every tab: `3 open`. Nothing when nothing is.
pub fn open_label(count: usize) -> Option<String> {
    (count > 0).then(|| format!("{count} open"))
}

/// The pane's columns, left to right.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Col {
    Symbol,
    Account,
    Side,
    Qty,
    Avg,
    Last,
    Exits,
    Pnl,
    Flatten,
}

impl Col {
    pub const ALL: [Col; 9] = [
        Col::Symbol,
        Col::Account,
        Col::Side,
        Col::Qty,
        Col::Avg,
        Col::Last,
        Col::Exits,
        Col::Pnl,
        Col::Flatten,
    ];

    /// Width, logical px.
    pub fn width(self) -> f32 {
        match self {
            Col::Symbol => 132.0,
            Col::Account => 96.0,
            Col::Side => 70.0,
            Col::Qty => 44.0,
            Col::Avg => 80.0,
            Col::Last => 80.0,
            Col::Exits => 150.0,
            Col::Pnl => 96.0,
            Col::Flatten => 64.0,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Col::Symbol => "Symbol",
            Col::Account => "Account",
            Col::Side => "Side",
            Col::Qty => "Qty",
            Col::Avg => "Avg",
            Col::Last => "Last",
            Col::Exits => "Stop / Target",
            Col::Pnl => "Open P&L",
            Col::Flatten => "",
        }
    }

    /// Numbers sit right.
    pub fn right(self) -> bool {
        matches!(self, Col::Qty | Col::Avg | Col::Last | Col::Pnl)
    }
}

/// Which columns go first when the pane is narrow: right to left, Symbol, Qty, P&L and
/// Flatten last of all.
const DROP: [Col; 5] = [Col::Exits, Col::Last, Col::Avg, Col::Side, Col::Account];

/// The columns that fit `width` px, in order.
/// The columns a pane `width` px wide shows at UI zoom `zoom`: the columns are drawn `zoom`
/// times their width, so they are fitted in 100 % units (the row's 16 px of padding and
/// slack stay as they are).
pub fn shown_at(width: f32, zoom: f32) -> Vec<Col> {
    shown((width - 16.0) / zoom.max(0.01))
}

pub fn shown(width: f32) -> Vec<Col> {
    let mut cols = Col::ALL.to_vec();
    let total = |cols: &[Col]| cols.iter().map(|c| c.width()).sum::<f32>();
    for d in DROP {
        if total(&cols) <= width {
            break;
        }
        cols.retain(|c| *c != d);
    }
    cols
}

// ---- working orders ----------------------------------------------------------------------

/// An order's state, as the Orders list says it (docs/design.md §3: a word and a look each,
/// never borrowed from another).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OrderStatus {
    /// Sent, not acknowledged.
    Pending,
    /// Acknowledged but not active: a bracket exit waiting for its entry to fill.
    Held,
    Working,
    /// Part of it has filled; the rest works.
    PartFilled,
    /// Sent with no known outcome (the app stopped or reconnected before the broker answered):
    /// never shown as working, and never cancelled from here.
    Unresolved,
}

impl OrderStatus {
    /// The status of an order the list shows; `None` for a finished one.
    pub fn of(o: &Order) -> Option<OrderStatus> {
        let s = match o.state {
            OrderState::Submitted => OrderStatus::Pending,
            OrderState::Acked => OrderStatus::Held,
            OrderState::Working => OrderStatus::Working,
            OrderState::PartiallyFilled => OrderStatus::PartFilled,
            OrderState::Unresolved => OrderStatus::Unresolved,
            OrderState::Filled | OrderState::Cancelled | OrderState::Rejected { .. } => {
                return None;
            }
        };
        // A bracket exit with nothing left to close is inactive at the broker (as the DOM
        // draws it): held.
        Some(if o.remaining().0 == 0 && s != OrderStatus::Unresolved {
            OrderStatus::Held
        } else {
            s
        })
    }

    pub fn word(self) -> &'static str {
        match self {
            OrderStatus::Pending => "Pending",
            OrderStatus::Held => "Held",
            OrderStatus::Working => "Working",
            OrderStatus::PartFilled => "Part-filled",
            OrderStatus::Unresolved => "Unresolved",
        }
    }
}

/// One open order, as the Orders list shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderRow {
    pub id: OrderId,
    pub account: AccountId,
    pub name: String,
    pub badge: &'static str,
    pub contract: ContractKey,
    pub side: Side,
    pub kind: OrderKind,
    pub role: Role,
    pub reduce_only: bool,
    /// One leg of a one-cancels-other pair.
    pub oco: bool,
    /// A stop-limit that has triggered (rests at its limit).
    pub triggered: bool,
    pub qty: Qty,
    pub filled: Qty,
    pub status: OrderStatus,
}

/// The Orders list from the trading state: every open and unresolved order of the listed
/// accounts (one, with a filter), the most real accounts first, then by contract, then in the
/// order they were sent.
pub fn order_rows(
    st: &crate::trading::TradeState,
    accounts: &[Listed],
    filter: Option<&AccountId>,
) -> Vec<OrderRow> {
    let mut out = Vec::new();
    let listed = |a: &AccountId| {
        if filter.is_some_and(|f| f != a) {
            return None;
        }
        accounts
            .iter()
            .filter(|(x, _, _)| x == a)
            .min_by_key(|(_, b, _)| rank(b))
    };
    for o in st.all_open_orders().chain(st.all_unresolved_orders()) {
        if let Some((_, badge, name)) = listed(&o.account)
            && let Some(r) = order_row(o, badge, name.as_str())
        {
            out.push(r);
        }
    }
    out.sort_by(|a, b| {
        rank(a.badge)
            .cmp(&rank(b.badge))
            .then(a.account.0.cmp(&b.account.0))
            .then(a.contract.cmp(&b.contract))
            .then(a.id.0.cmp(&b.id.0))
    });
    out.dedup_by_key(|r| r.id);
    out
}

/// One order's row; `None` for a finished one.
pub fn order_row(o: &Order, badge: &'static str, name: &str) -> Option<OrderRow> {
    Some(OrderRow {
        id: o.id,
        account: o.account.clone(),
        name: name.to_owned(),
        badge,
        contract: o.contract,
        side: o.side,
        kind: o.kind,
        role: o.role,
        reduce_only: o.reduce_only,
        oco: o.oco.is_some(),
        triggered: o.triggered,
        qty: o.qty,
        filled: o.filled,
        status: OrderStatus::of(o)?,
    })
}

/// `▲ Buy`, `▼ Sell`: the side in a shape and a word, never color alone.
pub fn order_side_word(side: Side) -> &'static str {
    match side {
        Side::Buy => "▲ Buy",
        Side::Sell => "▼ Sell",
    }
}

/// The side's shape alone, for a Qty cell standing in for a dropped Side column.
pub fn side_glyph(side: Side) -> &'static str {
    match side {
        Side::Buy => "▲",
        Side::Sell => "▼",
    }
}

/// `Market`, `Limit`, `Stop`, `Stop-limit`.
pub fn kind_word(kind: &OrderKind) -> &'static str {
    match kind {
        OrderKind::Market => "Market",
        OrderKind::Limit { .. } => "Limit",
        OrderKind::Stop { .. } => "Stop",
        OrderKind::StopLimit { .. } => "Stop-limit",
    }
}

/// What the order is for, beside its type: a bracket's `Entry`, `Target` or `Stop loss`, a
/// Flatten's order, a reduce-only `Exit`; and `OCO` on one leg of a pair. Empty for a plain
/// order.
pub fn write_role(out: &mut impl Write, r: &OrderRow) -> std::fmt::Result {
    let role = match r.role {
        Role::Entry => Some("Entry"),
        Role::TakeProfit => Some("Target"),
        Role::StopLoss => Some("Stop loss"),
        Role::Flatten => Some("Flatten"),
        Role::Single if r.reduce_only => Some("Exit"),
        Role::Single => None,
    };
    let mut sep = "";
    if let Some(w) = role {
        out.write_str(w)?;
        sep = " · ";
    }
    if r.oco {
        write!(out, "{sep}OCO")?;
    }
    Ok(())
}

fn write_price(out: &mut impl Write, p: Price, product: Option<&Product>) -> std::fmt::Result {
    match product {
        Some(pr) => pr.price.write(p, out),
        None => write!(out, "{}", p.0),
    }
}

/// The order's price in the instrument's format: a limit's price, a stop's trigger, a
/// stop-limit's trigger → limit (a triggered one rests at its limit: `→ 6011.00`); a market
/// order has none.
pub fn write_order_price(
    out: &mut impl Write,
    kind: &OrderKind,
    triggered: bool,
    product: Option<&Product>,
) -> std::fmt::Result {
    match *kind {
        OrderKind::Market => Ok(()),
        OrderKind::Limit { price } => write_price(out, price, product),
        OrderKind::Stop { trigger } => write_price(out, trigger, product),
        OrderKind::StopLimit { trigger, limit } => {
            if !triggered {
                write_price(out, trigger, product)?;
                out.write_str(" ")?;
            }
            out.write_str("→ ")?;
            write_price(out, limit, product)
        }
    }
}

/// What is left of it, and of how many once part has filled: `2`, `1/3`.
pub fn write_order_qty(
    out: &mut impl Write,
    r: &OrderRow,
    product: Option<&Product>,
) -> std::fmt::Result {
    let left = Qty((r.qty.0 - r.filled.0).max(0));
    write_qty(out, left, product)?;
    if r.filled.0 > 0 {
        out.write_str("/")?;
        write_qty(out, r.qty, product)?;
    }
    Ok(())
}

fn write_qty(out: &mut impl Write, q: Qty, product: Option<&Product>) -> std::fmt::Result {
    match product {
        Some(p) => p.qty.write(q, out),
        None => write!(out, "{}", q.0),
    }
}

/// An order's menu header, in the chart menu's words, and its contract: `▲ Buy limit 2 @
/// 6010.00 · ESZ6`, `▼ Sell market 1 · ESZ6`.
pub fn order_title(r: &OrderRow, product: Option<&Product>) -> String {
    let mut s = String::new();
    // The chart menu's word order: the side's shape and word, then the type.
    let _ = write!(
        s,
        "{} {} ",
        order_side_word(r.side),
        kind_word(&r.kind).to_lowercase()
    );
    let _ = write_order_qty(&mut s, r, product);
    if r.kind != OrderKind::Market {
        s.push_str(" @ ");
        let _ = write_order_price(&mut s, &r.kind, r.triggered, product);
    }
    if let Some(p) = product {
        let _ = write!(s, " · {}", r.contract.label(p).as_str());
    }
    s
}

/// Why this list can't cancel the order (`None`: it can): an unresolved one has no known
/// state to cancel.
pub fn cancel_off(r: &OrderRow) -> Option<&'static str> {
    (r.status == OrderStatus::Unresolved).then_some("no answer from the broker yet; check it there")
}

/// A row's Cancel: the DOM's and the chart's own cancel for that order.
pub fn cancel(r: &OrderRow) -> Command {
    Command::CancelOrder {
        account: r.account.clone(),
        order: r.id,
    }
}

/// Cancel all: each listed order's own cancel, nothing else (an order sent since isn't
/// touched).
pub fn cancel_all(rows: &[OrderRow]) -> Vec<Command> {
    rows.iter().map(cancel).collect()
}

/// Whether the rows list more than one account (the Orders columns keep Account then).
pub fn many_accounts(rows: &[OrderRow]) -> bool {
    rows.windows(2)
        .any(|w| w[0].account != w[1].account || w[0].badge != w[1].badge)
}

/// Whether Cancel all's question still stands: it is about the orders it counted, so a list
/// that changed under it (one came in, ended or moved) drops it rather than cancel one sent
/// since.
pub fn same_orders(asked: &[OrderRow], now: &[OrderRow]) -> bool {
    asked.len() == now.len() && asked.iter().zip(now).all(|(a, b)| a.id == b.id)
}

/// `3 orders`, `1 order`.
pub fn order_count_words(n: usize) -> String {
    if n == 1 {
        "1 order".to_owned()
    } else {
        format!("{n} orders")
    }
}

/// Cancel all's question: `Cancel 3 orders?`.
pub fn cancel_prompt(n: usize) -> String {
    format!("Cancel {}?", order_count_words(n))
}

/// The header's tab for a list: `Positions 3`, `Orders 4`.
pub fn tab_label(list: List, n: usize) -> String {
    match list {
        List::Positions => format!("Positions {n}"),
        List::Orders => format!("Orders {n}"),
    }
}

/// The Orders list's columns, left to right.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OrderCol {
    Symbol,
    Account,
    Side,
    Type,
    Qty,
    Price,
    Status,
    Cancel,
}

impl OrderCol {
    pub const ALL: [OrderCol; 8] = [
        OrderCol::Symbol,
        OrderCol::Account,
        OrderCol::Side,
        OrderCol::Type,
        OrderCol::Qty,
        OrderCol::Price,
        OrderCol::Status,
        OrderCol::Cancel,
    ];

    /// Width, logical px. Price holds a stop-limit's two prices of a six-digit market
    /// (`104250.00 → 104260.00`, 21 mono digits) with its padding, so no price is ever cut.
    pub fn width(self) -> f32 {
        match self {
            OrderCol::Symbol => 132.0,
            OrderCol::Account => 112.0,
            OrderCol::Side => 64.0,
            OrderCol::Type => 128.0,
            OrderCol::Qty => 64.0,
            OrderCol::Price => 160.0,
            OrderCol::Status => 84.0,
            OrderCol::Cancel => 64.0,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            OrderCol::Symbol => "Symbol",
            OrderCol::Account => "Account",
            OrderCol::Side => "Side",
            OrderCol::Type => "Type",
            OrderCol::Qty => "Qty",
            OrderCol::Price => "Price",
            OrderCol::Status => "Status",
            OrderCol::Cancel => "",
        }
    }

    /// Numbers sit right.
    pub fn right(self) -> bool {
        matches!(self, OrderCol::Qty | OrderCol::Price)
    }
}

/// Which Orders columns go first when the pane is narrow. With one account listed, Account
/// (the filter and the header name it); with several, Side first (its shape goes into the Qty
/// cell, `▲ 2`), so each row keeps its account. Then the other of the two, then Type (when
/// Account is gone and the listed kinds differ, the kind goes into the Symbol cell). Symbol,
/// Qty, Price, Status and Cancel never go.
fn order_drop(many_accounts: bool) -> [OrderCol; 3] {
    if many_accounts {
        [OrderCol::Side, OrderCol::Account, OrderCol::Type]
    } else {
        [OrderCol::Account, OrderCol::Side, OrderCol::Type]
    }
}

/// The Orders columns a pane `width` px wide shows at UI zoom `zoom` (as [`shown_at`]), with
/// orders of one account listed or of several.
pub fn order_cols_at(width: f32, zoom: f32, many_accounts: bool) -> Vec<OrderCol> {
    order_cols((width - 16.0) / zoom.max(0.01), many_accounts)
}

pub fn order_cols(width: f32, many_accounts: bool) -> Vec<OrderCol> {
    let mut cols = OrderCol::ALL.to_vec();
    let total = |cols: &[OrderCol]| cols.iter().map(|c| c.width()).sum::<f32>();
    for d in order_drop(many_accounts) {
        if total(&cols) <= width {
            break;
        }
        cols.retain(|c| *c != d);
    }
    cols
}

#[cfg(test)]
mod tests {
    use super::*;

    /// At 150 % a pane fits the columns it would at two thirds of its width at 100 %: a
    /// 1000 px pane drops columns rather than run Open P&L and Flatten past its edge.
    #[test]
    fn columns_are_fitted_at_the_ui_zoom() {
        assert_eq!(shown_at(1000.0, 1.0), shown(984.0));
        assert_eq!(shown_at(1000.0, 1.5), shown(656.0));
        let at = shown_at(1000.0, 1.5);
        assert!(at.len() < Col::ALL.len(), "some go");
        let drawn: f32 = at.iter().map(|c| c.width() * 1.5).sum();
        assert!(drawn <= 1000.0 - 16.0 + 0.01, "{drawn}");
    }
    use lines_core::{CivilDate, Qty, Right};
    use lines_feed::catalog;
    use lines_trading::trigger::{Direction, TriggerId, TriggerState};
    use lines_trading::{OrderId, OrderKind, OrderState, Side};

    fn es() -> ContractKey {
        lines_feed::front_month(&catalog::get(catalog::ES).unwrap(), None).unwrap()
    }

    fn call() -> ContractKey {
        ContractKey::option(
            catalog::SPY,
            CivilDate::new(2026, 11, 9).unwrap(),
            Price(68_400),
            Right::Call,
        )
    }

    /// The last price read back from the core's P&L, with the multiplier: ES is $50 a point,
    /// an option 100 shares.
    #[test]
    fn the_last_price_is_the_one_the_pnl_was_taken_at() {
        let es_p = catalog::get(catalog::ES).unwrap();
        // Long 2 from 5800.00, +$250: 5802.50.
        let scale = es_p.price.scale;
        let units = |whole: f64| whole * scale.den() as f64 / scale.num() as f64;
        let last = last_price(&es_p, es(), 2, Some(units(5800.0)), Money::whole(250)).unwrap();
        assert!((last - units(5802.5)).abs() < 1e-6, "{last}");
        // Short: the same P&L means a lower price.
        let last = last_price(&es_p, es(), -2, Some(units(5800.0)), Money::whole(250)).unwrap();
        assert!((last - units(5797.5)).abs() < 1e-6, "{last}");
        let spy = catalog::get(catalog::SPY).unwrap();
        // Long 2 calls from 0.65, +$72: 1.01.
        let last = last_price(&spy, call(), 2, Some(65.0), Money::whole(72)).unwrap();
        assert!((last - 101.0).abs() < 1e-6, "{last}");
        assert_eq!(last_price(&spy, call(), 0, Some(65.0), Money::ZERO), None);
        assert_eq!(last_price(&spy, call(), 2, None, Money::ZERO), None);
    }

    fn order(role: Role, price: i64) -> Order {
        Order {
            id: OrderId(price as u64),
            account: AccountId::new("paper"),
            contract: es(),
            side: Side::Sell,
            qty: Qty(1),
            filled: Qty(0),
            kind: OrderKind::Limit {
                price: Price(price),
            },
            role,
            state: OrderState::Working,
            fill_value: 0,
            parent: None,
            oco: None,
            triggered: false,
            created: lines_core::UtcMillis(0),
            updated: lines_core::UtcMillis(0),
            reduce_only: false,
            overfill: Qty(0),
        }
    }

    fn trigger(kind: TriggerKind, level: i64) -> TriggerView {
        TriggerView {
            id: TriggerId(1),
            account: AccountId::new("paper"),
            contract: call(),
            kind,
            level: Price(level),
            direction: Direction::AtOrBelow,
            state: TriggerState::Armed,
            armed_by: None,
            stale: false,
            restored: false,
            note: None,
            reason: None,
        }
    }

    /// Working exit orders by role; an option's triggers when there's no order.
    #[test]
    fn exits_come_from_orders_or_triggers() {
        let orders = [
            order(Role::StopLoss, 580_000),
            order(Role::TakeProfit, 582_000),
            order(Role::TakeProfit, 583_000),
            order(Role::Entry, 579_000),
        ];
        let none = |_| false;
        let (stop, target) = exits(orders.iter(), [].iter(), 1, none);
        assert_eq!(stop, Exit::Order(Price(580_000), 0));
        assert_eq!(target, Exit::Order(Price(582_000), 1), "and one more");
        let triggers = [
            trigger(TriggerKind::Stop, 68_250),
            trigger(TriggerKind::Target, 68_600),
        ];
        let (stop, target) = exits([].iter(), triggers.iter(), 1, none);
        assert_eq!(stop, Exit::Trigger(Price(68_250)));
        assert_eq!(target, Exit::Trigger(Price(68_600)));
        assert_eq!(
            exits([].iter(), [].iter(), 1, none),
            (Exit::None, Exit::None)
        );
        // A DOM's plain stop on the closing side is the stop; one on the other side isn't.
        let mut plain = order(Role::Single, 579_500);
        plain.kind = OrderKind::Stop {
            trigger: Price(579_500),
        };
        let (stop, _) = exits(std::iter::once(&plain), [].iter(), 1, none);
        assert_eq!(stop, Exit::Order(Price(579_500), 0));
        let (stop, _) = exits(std::iter::once(&plain), [].iter(), -1, none);
        assert_eq!(stop, Exit::None, "a sell stop doesn't close a short");
        // A bracket's leg whose entry is still open isn't this position's.
        let mut leg = order(Role::StopLoss, 578_000);
        leg.parent = Some(OrderId(1));
        leg.state = OrderState::Acked;
        let (stop, _) = exits(std::iter::once(&leg), [].iter(), 1, |_| true);
        assert_eq!(stop, Exit::None, "held for its entry");
        // Its entry partly filled: the leg works for what filled.
        leg.state = OrderState::Working;
        let (stop, _) = exits(std::iter::once(&leg), [].iter(), 1, |_| true);
        assert_eq!(stop, Exit::Order(Price(578_000), 0));
        let (stop, _) = exits(std::iter::once(&leg), [].iter(), 1, none);
        assert_eq!(stop, Exit::Order(Price(578_000), 0));
    }

    /// A Flatten from the pane that ends without closing is said, in the broker's words; one
    /// that closed, still works, or was replaced by another Flatten isn't.
    #[test]
    fn a_flatten_that_cant_close_is_said() {
        let rejected = OrderState::Rejected {
            reason: "market closed".into(),
        };
        assert_eq!(
            flatten_outcome(&rejected, true, false).as_deref(),
            Some("couldn't close: market closed")
        );
        assert_eq!(
            flatten_outcome(&OrderState::Cancelled, true, false).as_deref(),
            Some("Flatten canceled: the position is still open")
        );
        assert_eq!(
            flatten_outcome(&OrderState::Cancelled, false, false),
            None,
            "flat"
        );
        assert_eq!(
            flatten_outcome(&OrderState::Cancelled, true, true),
            None,
            "replaced"
        );
        assert_eq!(flatten_outcome(&OrderState::Filled, false, false), None);
        assert_eq!(flatten_outcome(&OrderState::Working, true, false), None);
    }

    #[test]
    fn exits_read_as_prices_and_underlying_levels() {
        let es_p = catalog::get(catalog::ES).unwrap();
        let spy = catalog::get(catalog::SPY).unwrap();
        let text = |e, p: Option<&Product>, u: Option<&Product>| {
            let mut s = String::new();
            write_exit(&mut s, e, p, u).unwrap();
            s
        };
        assert_eq!(
            text(Exit::Order(Price(580_950), 0), Some(&es_p), None),
            "5809.50"
        );
        assert_eq!(
            text(Exit::Order(Price(580_950), 2), Some(&es_p), None),
            "5809.50 +2"
        );
        assert_eq!(
            text(Exit::Trigger(Price(68_250)), None, Some(&spy)),
            "SPY 682.50"
        );
        assert_eq!(text(Exit::None, Some(&es_p), None), "");
    }

    #[test]
    fn the_side_is_a_shape_and_a_word() {
        assert_eq!(side_word(2), "▲ Long");
        assert_eq!(side_word(-1), "▼ Short");
    }

    fn a_row(account: &str, contract: ContractKey, pnl: i64) -> Row {
        Row {
            account: AccountId::new(account),
            name: account.to_owned(),
            badge: "PAPER",
            contract,
            qty: 1,
            avg: None,
            last: None,
            pnl: Money::whole(pnl),
            marked_at: Some(UtcMillis(1_000)),
            stop: Exit::None,
            target: Exit::None,
        }
    }

    /// A row's Flatten and Flatten all are the DOM's Flatten for each listed account and
    /// contract, and the total is theirs.
    #[test]
    fn flatten_and_totals_cover_what_is_listed() {
        let rows = [a_row("paper", es(), 250), a_row("sim", call(), -72)];
        assert_eq!(totals(&rows), (2, Money::whole(178)));
        assert_eq!(totals(&[]), (0, Money::ZERO));
        assert_eq!(
            flatten(&rows[0]),
            Command::Flatten {
                account: AccountId::new("paper"),
                contract: Some(es()),
            }
        );
        assert_eq!(
            flatten_all(&rows),
            vec![
                Command::Flatten {
                    account: AccountId::new("paper"),
                    contract: Some(es()),
                },
                Command::Flatten {
                    account: AccountId::new("sim"),
                    contract: Some(call()),
                },
            ]
        );
        assert!(flatten_all(&[]).is_empty(), "nothing listed, nothing sent");
        assert_eq!(flatten_prompt(3), "Flatten 3 positions?");
        assert_eq!(flatten_prompt(1), "Flatten 1 position?");
        assert_eq!(count_words(0), "0 positions");
    }

    /// A future switches the group to its contract; an option to its underlying.
    #[test]
    fn a_click_switches_to_what_charts_show() {
        use lines_feed::catalog::Target;
        assert_eq!(target_of(es()), Target::Contract(es()));
        assert_eq!(target_of(call()), Target::Product(catalog::SPY));
    }

    #[test]
    fn the_open_label_says_only_when_something_is() {
        assert_eq!(open_label(0), None);
        assert_eq!(open_label(3), Some("3 open".to_owned()));
    }

    /// A narrow pane gives up columns right to left; Symbol, Qty, P&L and Flatten last of all.
    #[test]
    fn narrow_panes_drop_columns_right_to_left() {
        let full: f32 = Col::ALL.iter().map(|c| c.width()).sum();
        assert_eq!(shown(full), Col::ALL.to_vec());
        let without_exits = shown(full - 1.0);
        assert!(!without_exits.contains(&Col::Exits));
        assert!(without_exits.contains(&Col::Last));
        let narrow = shown(200.0);
        assert_eq!(narrow, vec![Col::Symbol, Col::Qty, Col::Pnl, Col::Flatten]);
        // Narrower still: the four stay (the pane clips rather than lose the Flatten).
        assert_eq!(shown(50.0), narrow);
    }

    /// A P&L with no price for longer than its market allows reads stale, never silently frozen.
    #[test]
    fn a_pnl_with_no_recent_price_is_stale() {
        let t = UtcMillis::parse_iso("2026-11-09T15:00:00Z").unwrap();
        let mut r = a_row("paper", es(), 10);
        r.marked_at = Some(t);
        assert!(!stale(&r, UtcMillis(t.0 + STALE_MS)));
        assert!(stale(&r, UtcMillis(t.0 + STALE_MS + 1)));
        r.marked_at = None;
        assert!(stale(&r, t), "no price yet");
        // An option by its expiry's limit: 10 s on the day it expires.
        let mut o = a_row("paper", call(), 10);
        o.marked_at = Some(t);
        assert!(!stale(&o, UtcMillis(t.0 + 10_000)));
        assert!(stale(&o, UtcMillis(t.0 + 10_001)));
    }

    /// An option on an account that isn't paper can't be flattened here; anything else can.
    #[test]
    fn an_option_off_paper_says_why_its_flatten_is_off() {
        assert!(option_flatten_off(call(), false).is_some());
        assert_eq!(option_flatten_off(call(), true), None);
        assert_eq!(option_flatten_off(es(), false), None);
    }

    /// Rows that move under a still pointer hold a press until it moves.
    #[test]
    fn a_press_waits_for_the_pointer_after_the_rows_move() {
        let mut g = PressGuard::default();
        let rows = [a_row("paper", es(), 0), a_row("paper", call(), 0)];
        g.see(&rows);
        g.pointer_moved();
        assert!(g.may_press());
        g.see(&rows);
        assert!(g.may_press(), "the same rows");
        g.see(&rows[1..]);
        assert!(!g.may_press(), "one closed: the other slid up");
        g.pointer_moved();
        assert!(g.may_press());
    }

    /// The header's tag names the money shown: on all accounts, the kinds of the positions
    /// listed (a live account with nothing open never tags a Sim position LIVE); on one
    /// account, its kind.
    #[test]
    fn the_header_badge_names_the_positions_shown() {
        let accounts: Vec<Listed> = vec![
            (AccountId::new("paper"), "PAPER", "Paper".into()),
            (AccountId::new("sim12"), "SIM", "Sierra Sim12".into()),
            (AccountId::new("live1"), "LIVE", "Sierra ******16".into()),
        ];
        let row = |account: &str, badge: &'static str| Row {
            account: AccountId::new(account),
            name: account.into(),
            badge,
            contract: ContractKey::monthly(
                lines_feed::catalog::MNQ,
                2026,
                lines_core::Month::new(12).unwrap(),
            ),
            qty: 1,
            avg: None,
            last: None,
            pnl: Money::ZERO,
            marked_at: None,
            stop: Exit::None,
            target: Exit::None,
        };
        // The owner's case: only a Sim position, live accounts connected.
        let sim = [row("sim12", "SIM")];
        assert_eq!(header_badge(&accounts, &sim, None).as_deref(), Some("SIM"));
        let mixed = [
            row("paper", "PAPER"),
            row("live1", "LIVE"),
            row("sim12", "SIM"),
        ];
        assert_eq!(
            header_badge(&accounts, &mixed, None).as_deref(),
            Some("LIVE + SIM + PAPER")
        );
        assert_eq!(header_badge(&accounts, &[], None), None, "nothing shown");
        // One account: its positions' kind, else its own.
        assert_eq!(
            header_badge(&accounts, &[], Some(&AccountId::new("live1"))).as_deref(),
            Some("LIVE")
        );
        // An id two venues share, filtered: its LIVE rows are never tagged SIM.
        let clash: Vec<Listed> = vec![
            (AccountId::new("A1"), "SIM", "a".into()),
            (AccountId::new("A1"), "LIVE", "b".into()),
        ];
        let a1 = Some(AccountId::new("A1"));
        assert_eq!(
            header_badge(&clash, &[row("A1", "LIVE")], a1.as_ref()).as_deref(),
            Some("LIVE")
        );
        assert_eq!(
            header_badge(&clash, &[], a1.as_ref()).as_deref(),
            Some("LIVE")
        );
    }
    fn an_order_row(id: u64, kind: OrderKind, state: OrderState) -> OrderRow {
        let mut o = order(Role::Single, 600_000);
        o.id = OrderId(id);
        o.kind = kind;
        o.state = state;
        order_row(&o, "PAPER", "Paper").unwrap()
    }

    /// Each open state reads as its own word; finished orders aren't listed; a bracket exit
    /// with nothing left to close reads held, as the DOM draws it.
    #[test]
    fn order_states_read_as_distinct_words() {
        let mut o = order(Role::TakeProfit, 600_000);
        let word = |o: &Order| OrderStatus::of(o).map(OrderStatus::word);
        for (state, w) in [
            (OrderState::Submitted, Some("Pending")),
            (OrderState::Acked, Some("Held")),
            (OrderState::Working, Some("Working")),
            (OrderState::PartiallyFilled, Some("Part-filled")),
            (OrderState::Unresolved, Some("Unresolved")),
            (OrderState::Filled, None),
            (OrderState::Cancelled, None),
            (OrderState::Rejected { reason: "x".into() }, None),
        ] {
            o.state = state;
            assert_eq!(word(&o), w);
        }
        o.state = OrderState::Working;
        o.filled = o.qty;
        assert_eq!(word(&o), Some("Held"), "nothing left to close");
    }

    /// Type, role, side, quantity and price as the list and the menu header write them.
    #[test]
    fn an_order_reads_by_type_role_side_qty_and_price() {
        let es_p = catalog::get(catalog::ES).unwrap();
        let mut r = an_order_row(
            1,
            OrderKind::Limit {
                price: Price(601_000),
            },
            OrderState::Working,
        );
        r.side = Side::Buy;
        r.qty = Qty(2);
        assert_eq!(
            order_title(&r, Some(&es_p)),
            format!("▲ Buy limit 2 @ 6010.00 · {}", es().label(&es_p).as_str())
        );
        let role = |r: &OrderRow| {
            let mut s = String::new();
            write_role(&mut s, r).unwrap();
            s
        };
        assert_eq!(role(&r), "");
        r.role = Role::TakeProfit;
        r.oco = true;
        assert_eq!(role(&r), "Target · OCO");
        r.role = Role::Single;
        r.reduce_only = true;
        r.oco = false;
        assert_eq!(role(&r), "Exit");
        // Part filled: what is left of how many.
        r.qty = Qty(3);
        r.filled = Qty(1);
        let mut q = String::new();
        write_order_qty(&mut q, &r, Some(&es_p)).unwrap();
        assert_eq!(q, "2/3");
        let price = |k: &OrderKind, trig: bool| {
            let mut s = String::new();
            write_order_price(&mut s, k, trig, Some(&es_p)).unwrap();
            s
        };
        let sl = OrderKind::StopLimit {
            trigger: Price(601_000),
            limit: Price(601_100),
        };
        assert_eq!(price(&sl, false), "6010.00 → 6011.00");
        assert_eq!(price(&sl, true), "→ 6011.00");
        assert_eq!(price(&OrderKind::Market, false), "");
        assert_eq!(kind_word(&sl), "Stop-limit");
        let mut m = an_order_row(2, OrderKind::Market, OrderState::Submitted);
        m.side = Side::Sell;
        assert!(order_title(&m, Some(&es_p)).starts_with("▼ Sell market 1 · "));
        assert_eq!(order_side_word(Side::Buy), "▲ Buy");
        assert_eq!(order_side_word(Side::Sell), "▼ Sell");
    }

    /// A row's Cancel and Cancel all are each listed order's own cancel; an unresolved order
    /// can't be canceled here and says why.
    #[test]
    fn cancel_and_cancel_all_cover_what_is_listed() {
        let a = an_order_row(
            5,
            OrderKind::Stop {
                trigger: Price(599_000),
            },
            OrderState::Working,
        );
        let b = an_order_row(6, OrderKind::Market, OrderState::Unresolved);
        assert_eq!(
            cancel(&a),
            Command::CancelOrder {
                account: AccountId::new("paper"),
                order: OrderId(5),
            }
        );
        assert_eq!(cancel_all(std::slice::from_ref(&a)), vec![cancel(&a)]);
        assert!(cancel_all(&[]).is_empty());
        assert_eq!(cancel_off(&a), None);
        assert!(cancel_off(&b).is_some());
        assert_eq!(cancel_prompt(1), "Cancel 1 order?");
        assert_eq!(cancel_prompt(4), "Cancel 4 orders?");
        assert_eq!(tab_label(List::Orders, 4), "Orders 4");
        assert_eq!(tab_label(List::Positions, 0), "Positions 0");
    }

    /// A narrow pane drops Account then Side (one account), or Side then Account (several),
    /// then Type; Symbol, Qty, Price, Status and Cancel stay. Fitted at the UI zoom.
    #[test]
    fn narrow_panes_drop_order_columns_least_needed_first() {
        let full: f32 = OrderCol::ALL.iter().map(|c| c.width()).sum();
        for many in [false, true] {
            assert_eq!(order_cols(full, many), OrderCol::ALL.to_vec());
        }
        let one = order_cols(full - 1.0, false);
        assert!(!one.contains(&OrderCol::Account) && one.contains(&OrderCol::Side));
        let several = order_cols(full - 1.0, true);
        assert!(several.contains(&OrderCol::Account) && !several.contains(&OrderCol::Side));
        // A 760 px pane keeps the type (a stop never reads as a target), and with several
        // accounts listed, each row's account.
        let narrow = order_cols_at(760.0, 1.0, false);
        assert!(narrow.contains(&OrderCol::Type) && narrow.contains(&OrderCol::Side));
        let narrow = order_cols_at(760.0, 1.0, true);
        assert!(narrow.contains(&OrderCol::Type) && narrow.contains(&OrderCol::Account));
        let least = vec![
            OrderCol::Symbol,
            OrderCol::Qty,
            OrderCol::Price,
            OrderCol::Status,
            OrderCol::Cancel,
        ];
        assert_eq!(order_cols(100.0, false), least);
        assert_eq!(order_cols(100.0, true), least);
        assert_eq!(order_cols_at(1000.0, 1.5, true), order_cols(656.0, true));
        let drawn: f32 = order_cols_at(1000.0, 1.5, false)
            .iter()
            .map(|c| c.width() * 1.5)
            .sum();
        assert!(drawn <= 1000.0 - 16.0 + 0.01, "{drawn}");
    }

    /// Cancel all's question holds only while the same orders are listed; several accounts
    /// (or kinds) listed keep the Account column.
    #[test]
    fn cancel_alls_question_is_about_the_orders_it_counted() {
        let w = |id| an_order_row(id, OrderKind::Market, OrderState::Working);
        let asked = [w(1), w(2)];
        assert!(same_orders(&asked, &[w(1), w(2)]));
        assert!(!same_orders(&asked, &[w(1), w(2), w(3)]), "one came in");
        assert!(!same_orders(&asked, &[w(1)]), "one ended");
        assert!(
            !same_orders(&asked, &[w(1), w(3)]),
            "one ended, one came in"
        );
        assert!(!many_accounts(&asked));
        let mut other = w(3);
        other.account = AccountId::new("sim12");
        assert!(many_accounts(&[w(1), other]));
    }

    /// Order rows that move under a still pointer hold a press until it moves.
    #[test]
    fn an_order_press_waits_for_the_pointer_after_the_rows_move() {
        let mut g = PressGuard::<OrderId>::default();
        let rows = [
            an_order_row(1, OrderKind::Market, OrderState::Working),
            an_order_row(2, OrderKind::Market, OrderState::Working),
        ];
        g.see_orders(&rows);
        g.pointer_moved();
        g.see_orders(&rows);
        assert!(g.may_press());
        g.see_orders(&rows[1..]);
        assert!(!g.may_press());
        g.pointer_moved();
        assert!(g.may_press());
    }
}
