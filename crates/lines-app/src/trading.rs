//! The app ↔ trading core bridge (roadmap 7; decisions 0012, 0018).
//!
//! The trading core runs on its own thread (`lines_trading::TradingService`); the app holds a
//! [`Trading`] global with its handle. UI actions **send commands** and return at once: a click
//! is a channel send stamped with the click's `Instant` (the click → order-sent metric), never
//! a wait. Nothing here takes a lock the core holds.
//!
//! **Events in, like market data:** a pump thread reads the core's event stream into a
//! [`TradeState`] cache (behind its own mutex, never shared with the core) and bumps a lock-free
//! revision per account. A pane polls its account's revision with its store's (8 ms, only
//! while visible), redraws when it moved, and `try_lock`s the cache in paint, so a busy core
//! never stalls a frame and a pane only redraws for its own account.
//!
//! **Market data for paper fills:** a pane showing a contract makes the core follow that
//! pane's running feed (`FeedBridge::follow_store`), so the paper broker sees exactly what the
//! DOM shows, from the same connection or replay.
//!
//! **Accounts:** paper, plus the accounts of each registered broker extension (decision 0020;
//! decision 0018: the account decides the broker and the rules). Each extension's broker runs in
//! its own core and service, with its own event pump into the same [`TradeCache`]; a watcher
//! thread adds the accounts it discovers after connecting, keeps their badge, connection state
//! and read-only reason current, and asks its core to rebuild from the broker whenever the
//! venue changed. An account the extension marks not tradable is **read-only**: every command on
//! it (orders, cancels, Flatten and Cancel All too) is refused here, never sent, and shown as
//! DENIED with the extension's reason.
//!
//! The paper state lives in `<config dir>/paper/<source>.json` per data source (paper
//! fills on one source's prices never mark against another's); replays and screenshots keep
//! theirs in memory only (market time runs in the past). A damaged file is moved aside, never
//! overwritten, and reported.
//!
//! **Journal** (roadmap 8c): the trading thread also feeds `lines_trading::journal` (round
//! trips from fills, MAE/MFE from the same market batches), saved append-only to
//! `<journal>/<source>.jsonl` (`crate::data_dir::Locations`: the data folder's `journal/`, or the
//! config folder's on an install from before the data folder), under the same rule: replays
//! and screenshots keep it in memory. A journal this build can't read (newer, damaged
//! header) is left as it is and nothing is written to it this run. A saved journal's trades
//! also get a trade snapshot in `<journal>/shots/` (`crate::journal_shots`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use gpui::{App, Global};
use lines_core::{ContractKey, Price, Qty};
use lines_feed::FeedConfig;
use lines_feed::registry::FeedRegistry;
use lines_feed::store::ChartStore;
use lines_trading::core::EXTERNAL_ORDER;
use lines_trading::extension::{
    AccountKind, AccountSource, BrokerExtension, VenueContract, VenueStatus,
};
use lines_trading::order::Order;
use lines_trading::persist;
use lines_trading::rules;
use lines_trading::service::{Clock, Observer};
use lines_trading::strategy::{StrategyId, StrategyState};
use lines_trading::{
    AccountConfig, AccountId, AccountView, Command as TradeCommand, CommandId, Event, FeedBridge,
    MarketInput, OrderId, OrderKind, PaperBroker, PaperConfig, PositionView, Reject, RulePreset,
    Source, TradingCore, TradingHandle, TradingService,
};
use lines_trading::{GuardState, Guardrails, Journal, JournalShared, RejectCode};

/// How long a rejection stays on screen where it happened.
pub const FLASH: Duration = Duration::from_secs(4);
/// Command results kept for drag ghosts (newest last).
const KEEP_RESULTS: usize = 256;
/// Finished orders kept (a ghost may need to learn its order filled).
const KEEP_FINISHED: usize = 256;

/// One account as the UI shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountInfo {
    pub id: AccountId,
    pub name: String,
    /// A paper account (Lines' own simulation).
    pub paper: bool,
    /// The prop preset, for the rule strip's limits.
    pub rules: Option<RulePreset>,
    /// The option guard the core applies (the chain's ticket asks it before sending).
    pub option_guard: lines_trading::risk::OptionGuard,
    /// The broker extension the account belongs to (index into the venues; `None`: paper).
    pub venue: Option<usize>,
    /// The badge beside its name: PAPER, SIM (the venue's simulation) or LIVE (real money, or a
    /// mode the venue didn't say: never shown as simulated).
    pub badge: &'static str,
    /// Why Lines can't trade the account (`None`: it can). Every command on it is refused here.
    pub read_only: Option<String>,
    /// A paper account's starting balance (whole units): what a reset puts it back to.
    pub start_balance: Option<i64>,
}

impl AccountInfo {
    pub(crate) fn paper(id: AccountId, name: String, rules: Option<RulePreset>) -> AccountInfo {
        AccountInfo {
            id,
            name,
            paper: true,
            rules,
            option_guard: Default::default(),
            venue: None,
            badge: "PAPER",
            read_only: None,
            start_balance: None,
        }
    }
}

/// The badge for an extension account's kind.
pub fn badge(kind: AccountKind) -> &'static str {
    match kind {
        AccountKind::Simulated => "SIM",
        AccountKind::Live | AccountKind::Unknown => "LIVE",
    }
}

/// Whose refusal a flash reports (docs/inspiration.md: denied is not rejected).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FlashKind {
    /// Refused by the trading core (validation, risk, prop rules): never sent.
    Denied,
    /// Sent, refused by the broker.
    Rejected,
    /// Something the broker did that shouldn't happen (an overfill).
    Warning,
    /// Held for a second press, never sent yet (cross-source price sanity).
    Confirm,
}

impl FlashKind {
    pub fn label(self) -> &'static str {
        match self {
            FlashKind::Denied => "DENIED",
            FlashKind::Rejected => "REJECTED",
            FlashKind::Warning => "WARNING",
            FlashKind::Confirm => "CONFIRM",
        }
    }
}

/// A refusal shown inline where it happened.
#[derive(Clone, Debug, PartialEq)]
pub struct Flash {
    pub kind: FlashKind,
    pub account: AccountId,
    pub contract: Option<ContractKey>,
    /// The order's price, to show it on its row (none: the header).
    pub price: Option<Price>,
    pub message: String,
    pub at: Instant,
}

/// What the UI remembers about a command it sent, to place the answer.
#[derive(Clone, Debug)]
struct Note {
    account: AccountId,
    contract: Option<ContractKey>,
    price: Option<Price>,
    /// Its refusal isn't a DENIED flash: the pane that sent it shows the answer itself (the
    /// bracket mode: a confirmation, or its own message).
    silent: bool,
    /// A modify asked to move the bracket's held exits too (`move_bracket`): when the broker
    /// moved only the entry, it says so once.
    move_bracket: bool,
}

/// The UI's copy of the trading state, built from events only.
#[derive(Default)]
pub struct TradeState {
    /// Open orders.
    orders: BTreeMap<OrderId, Order>,
    /// Sent with no known outcome (after a restart or reconnect): listed, never drawn as
    /// working.
    unresolved: BTreeMap<OrderId, Order>,
    finished: VecDeque<Order>,
    positions: HashMap<(AccountId, ContractKey), PositionView>,
    accounts: HashMap<AccountId, AccountView>,
    flashes: VecDeque<Flash>,
    results: VecDeque<(CommandId, Result<Vec<OrderId>, Reject>)>,
    notes: HashMap<CommandId, Note>,
    /// The triggers the core has alive (decision 0029).
    triggers: BTreeMap<lines_trading::trigger::TriggerId, lines_trading::trigger::TriggerView>,
    /// The last few that ended, for their reasons, and how many have ever ended.
    triggers_ended: std::collections::VecDeque<lines_trading::trigger::TriggerView>,
    triggers_ended_count: u64,
    /// Underlyings of live triggers with no feed to be had.
    trigger_feeds_missing: std::collections::BTreeSet<lines_core::ProductId>,
    /// Rebuilds seen (from the broker after a (re)connect).
    pub rebuilds: u64,
    /// Each account's guardrail state (roadmap 8b), from `Event::Guardrail`.
    guards: HashMap<AccountId, GuardView>,
    /// Each strategy instance's state, reason and account, from `Event::Strategy` (decision
    /// 0025): the core enforces it, so the strategy panel shows this over the host's view and
    /// the DOM's switch counts the armed ones on its account.
    strategies: HashMap<StrategyId, (StrategyState, Option<String>, AccountId)>,
    /// The newest fills (`strategy_marks::KEEP_FILLS`), for the chart's strategy markers.
    fills: VecDeque<lines_trading::FillEvent>,
    /// Bumped on every fill (charts rebuild their strategy markers on it).
    pub fills_seen: u64,
    /// Paper accounts whose reset waits for its flatten (`Event::ResetWaiting`).
    resets_waiting: HashSet<AccountId>,
    /// The account groups, in the order they were created (`Event::Groups`).
    groups: Vec<lines_trading::group::AccountGroup>,
    /// The newest group commands' per-member results (`Event::GroupCommand`), by the group
    /// command's id: the pane that sent one says how it went.
    group_results: VecDeque<(CommandId, String, Vec<lines_trading::group::MemberResult>)>,
    /// Group commands split by venue, waiting for their parts (`group_fanout`).
    fanout: group_fanout::GroupFanout,
}

/// A pane's position over its accounts (one account, or a group's members): quantities and
/// open P&L summed; the average price only while every member holding one is on the same side
/// (quantity-weighted, display only).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ViewPosition {
    pub qty: i64,
    pub avg_price: Option<f64>,
    pub unrealised: lines_trading::Money,
    /// Some accounts long and some short: `qty` is their sum, which reads as one position
    /// that none of them holds (shown as mixed, never as that sum).
    pub mixed: bool,
}

/// An account's guardrail state as the UI shows it: a cooldown or lockout, why, and until when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardView {
    pub state: GuardState,
    pub reason: Option<String>,
    pub until: Option<lines_core::UtcMillis>,
}

impl TradeState {
    /// Apply one event; returns the account it concerns.
    fn apply(&mut self, e: Event, now: Instant) -> Option<AccountId> {
        // A part of a group command split by venue: merged, never seen on its own.
        if let Some(merged) = self.fanout.take(&e) {
            for m in merged {
                self.apply(m, now);
            }
            return None;
        }
        match e {
            Event::Command { id, result, .. } => {
                let note = self.notes.remove(&id);
                if let (Ok(ids), Some(n)) = (&result, note.as_ref()) {
                    self.only_the_entry(n, ids, now);
                }
                if let (Err(r), Some(n)) = (&result, note.as_ref().filter(|n| !n.silent)) {
                    self.flashes.push_back(Flash {
                        kind: FlashKind::Denied,
                        account: n.account.clone(),
                        contract: n.contract,
                        price: n.price,
                        message: r.message.clone(),
                        at: now,
                    });
                }
                // A split group command answered again (a late venue) replaces its first
                // answer in place, as its per-member results do: one entry per command.
                if let Some(kept) = self.results.iter_mut().find(|(i, _)| *i == id) {
                    kept.1 = result;
                } else {
                    if self.results.len() == KEEP_RESULTS {
                        self.results.pop_front();
                    }
                    self.results.push_back((id, result));
                }
                note.map(|n| n.account)
            }
            Event::Order(o) => {
                let account = o.account.clone();
                if let lines_trading::OrderState::Rejected { reason } = &o.state {
                    self.flashes.push_back(Flash {
                        kind: FlashKind::Rejected,
                        account: o.account.clone(),
                        contract: Some(o.contract),
                        price: crate::dom_trade::order_price(&o),
                        message: reason.clone(),
                        at: now,
                    });
                }
                if o.state == lines_trading::OrderState::Unresolved {
                    self.orders.remove(&o.id);
                    self.unresolved.insert(o.id, o);
                } else if o.is_open() {
                    self.unresolved.remove(&o.id);
                    self.orders.insert(o.id, o);
                } else {
                    self.unresolved.remove(&o.id);
                    self.orders.remove(&o.id);
                    if self.finished.len() == KEEP_FINISHED {
                        self.finished.pop_front();
                    }
                    self.finished.push_back(o);
                }
                Some(account)
            }
            Event::Fill(f) => {
                let account = f.account.clone();
                if self.fills.len() == crate::strategy_marks::KEEP_FILLS {
                    self.fills.pop_front();
                }
                self.fills.push_back(f);
                self.fills_seen += 1;
                Some(account)
            }
            Event::Position(p) => {
                let account = p.account.clone();
                self.positions.insert((p.account.clone(), p.contract), p);
                Some(account)
            }
            Event::Account(a) => {
                let account = a.account.clone();
                self.accounts.insert(a.account.clone(), a);
                Some(account)
            }
            Event::Breach { account, .. } => Some(account),
            Event::CancelFailed {
                account,
                contract,
                order,
                reason,
                ..
            } => {
                let price = self.orders.get(&order).and_then(|o| first_price(&o.kind));
                self.flashes.push_back(Flash {
                    kind: FlashKind::Warning,
                    account: account.clone(),
                    contract: Some(contract),
                    price,
                    message: reason,
                    at: now,
                });
                Some(account)
            }
            // (Kept for the chain's armed rows and lines, decision 0029.) A restored one's notice.
            Event::Trigger(t) => {
                let account = t.account.clone();
                if t.state == lines_trading::trigger::TriggerState::Ended {
                    self.triggers.remove(&t.id);
                    if self.triggers_ended.len() == 32 {
                        self.triggers_ended.pop_front();
                    }
                    self.triggers_ended.push_back(t);
                    self.triggers_ended_count += 1;
                } else {
                    self.triggers.insert(t.id, t);
                }
                Some(account)
            }
            Event::Strategy {
                id,
                account,
                state,
                reason,
                removed,
            } => {
                if removed {
                    self.strategies.remove(&id);
                } else {
                    self.strategies.insert(id, (state, reason, account));
                }
                None
            }
            Event::Guardrail {
                account,
                state,
                reason,
                until,
            } => {
                self.guards.insert(
                    account.clone(),
                    GuardView {
                        state,
                        reason,
                        until,
                    },
                );
                Some(account)
            }
            Event::Rebuilt { .. } => {
                self.rebuilds += 1;
                None
            }
            Event::Groups { groups } => {
                self.groups = groups;
                None
            }
            // A group command's member commands answer as their own commands; its results
            // are kept for the pane that sent it.
            // A split group command answered again (a late venue) replaces its first answer.
            Event::GroupCommand {
                id, group, results, ..
            } => {
                if let Some(kept) = self.group_results.iter_mut().find(|(i, _, _)| *i == id) {
                    *kept = (id, group, results);
                    return None;
                }
                if self.group_results.len() == KEEP_RESULTS {
                    self.group_results.pop_front();
                }
                self.group_results.push_back((id, group, results));
                None
            }
            // The account list itself is the pump's to change (`spawn_pump`).
            Event::AccountAdded { .. } => None,
            Event::AccountRemoved { account } => {
                self.accounts.remove(&account);
                self.guards.remove(&account);
                self.resets_waiting.remove(&account);
                None
            }
            Event::ResetWaiting { account } => {
                self.resets_waiting.insert(account.clone());
                Some(account)
            }
            Event::ResetDropped { account, reason } => {
                self.resets_waiting.remove(&account);
                // Said where the account's refusals are (the DOM's header).
                self.flashes.push_back(Flash {
                    kind: FlashKind::Warning,
                    account: account.clone(),
                    contract: None,
                    price: None,
                    message: reason,
                    at: now,
                });
                Some(account)
            }
            Event::AccountReset { account, .. } => {
                self.resets_waiting.remove(&account);
                Some(account)
            }
            Event::Overfill {
                account,
                order,
                excess,
                recorded,
            } => {
                self.flashes.push_back(Flash {
                    kind: FlashKind::Warning,
                    account: account.clone(),
                    contract: None,
                    price: None,
                    message: format!(
                        "order {} filled {} more than its quantity ({})",
                        order.0,
                        excess.0,
                        if recorded { "recorded" } else { "refused" }
                    ),
                    at: now,
                });
                Some(account)
            }
        }
    }

    /// A command refused before it was sent (a read-only account): its result and a DENIED
    /// flash, as if the core had refused it.
    fn deny(&mut self, id: CommandId, n: Note, message: String, now: Instant) {
        self.deny_as(FlashKind::Denied, id, n, message, now);
    }

    /// [`TradeState::deny`], flashed as `kind` (a CONFIRM is refused the same way: unsent).
    fn deny_as(&mut self, kind: FlashKind, id: CommandId, n: Note, message: String, now: Instant) {
        if !n.silent {
            self.flashes.push_back(Flash {
                kind,
                account: n.account,
                contract: n.contract,
                price: n.price,
                message: message.clone(),
                at: now,
            });
        }
        self.results
            .push_back((id, Err(Reject::new(RejectCode::Invalid, message))));
        while self.results.len() > KEEP_RESULTS {
            self.results.pop_front();
        }
    }

    /// A command refused before it was sent, with no account to flash on (a group command
    /// the app refused whole): its result only.
    fn refuse(&mut self, id: CommandId, r: Reject) {
        self.results.push_back((id, Err(r)));
        while self.results.len() > KEEP_RESULTS {
            self.results.pop_front();
        }
    }

    /// Split group commands whose wait ran out by `now`: answered, the silent venues'
    /// members pending. Returns whether any was.
    fn expire_groups(&mut self, now: Instant) -> bool {
        let out = self.fanout.expire(now);
        let any = !out.is_empty();
        for e in out {
            self.apply(e, now);
        }
        any
    }

    /// What the UI sent with command `id`. If the answer is already here (the note lost the
    /// race) and was a refusal, it flashes now. Returns whether it did.
    fn note(&mut self, id: CommandId, n: Note, now: Instant) -> bool {
        match self.result(id) {
            Some(Err(_)) if n.silent => false,
            Some(Err(r)) => {
                let message = r.message.clone();
                self.flashes.push_back(Flash {
                    kind: FlashKind::Denied,
                    account: n.account,
                    contract: n.contract,
                    price: n.price,
                    message,
                    at: now,
                });
                true
            }
            Some(Ok(ids)) => {
                let ids = ids.clone();
                self.only_the_entry(&n, &ids, now);
                false
            }
            None => {
                self.notes.insert(id, n);
                false
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        while self
            .flashes
            .front()
            .is_some_and(|f| now.duration_since(f.at) > FLASH)
        {
            self.flashes.pop_front();
        }
    }

    /// The account's open positions, on every contract.
    pub fn positions_of<'a>(
        &'a self,
        account: &'a AccountId,
    ) -> impl Iterator<Item = &'a PositionView> + 'a {
        self.positions
            .iter()
            .filter(move |((a, _), p)| a == account && p.qty != 0)
            .map(|(_, p)| p)
    }

    /// All open positions across all accounts (agent M1 read-only view).
    pub fn all_positions(&self) -> impl Iterator<Item = &PositionView> {
        self.positions.values().filter(|p| p.qty != 0)
    }

    /// All open orders across all accounts.
    pub fn all_open_orders(&self) -> impl Iterator<Item = &Order> {
        self.orders.values()
    }

    /// All unresolved orders across all accounts.
    pub fn all_unresolved_orders(&self) -> impl Iterator<Item = &Order> {
        self.unresolved.values()
    }

    /// Recently finished orders (newest last).
    pub fn all_finished_orders(&self) -> impl DoubleEndedIterator<Item = &Order> {
        self.finished.iter()
    }

    /// The account's open orders, on every contract.
    pub fn open_orders_of<'a>(
        &'a self,
        account: &'a AccountId,
    ) -> impl Iterator<Item = &'a Order> + 'a {
        self.orders.values().filter(move |o| &o.account == account)
    }

    pub fn open_orders<'a>(
        &'a self,
        account: &'a AccountId,
        contract: ContractKey,
    ) -> impl Iterator<Item = &'a Order> + 'a {
        self.orders
            .values()
            .filter(move |o| &o.account == account && o.contract == contract)
    }

    /// A bracket move the broker made for the entry alone (it names only the entry while the
    /// entry still has held exits): said once, on the entry's row.
    fn only_the_entry(&mut self, n: &Note, ids: &[OrderId], now: Instant) {
        if n.move_bracket
            && let [entry] = ids
            && self.held_legs(*entry).iter().any(Option::is_some)
        {
            self.flashes.push_back(Flash {
                kind: FlashKind::Warning,
                account: n.account.clone(),
                contract: self.orders.get(entry).map(|o| o.contract),
                price: n.price,
                message: "only the entry moved; this broker left its stop and target".into(),
                at: now,
            });
        }
    }

    /// The held exits of entry `entry` that move with it (`Command::ModifyOrder::move_bracket`):
    /// its stop and target while it has no fill and they are held. Their ids and prices.
    pub fn held_legs(&self, entry: OrderId) -> [Option<(OrderId, Price)>; 2] {
        let mut out = [None; 2];
        let Some(e) = self.orders.get(&entry) else {
            return out;
        };
        if e.role != lines_trading::Role::Entry || e.filled.0 != 0 {
            return out;
        }
        let legs = self.orders.values().filter(|x| {
            x.parent == Some(entry)
                && matches!(
                    x.role,
                    lines_trading::Role::TakeProfit | lines_trading::Role::StopLoss
                )
                && matches!(
                    x.state,
                    lines_trading::OrderState::Submitted | lines_trading::OrderState::Acked
                )
        });
        for (slot, x) in out.iter_mut().zip(legs) {
            *slot = lines_trading::broker::modified_price(x).map(|p| (x.id, p));
        }
        out
    }

    /// An order, open or recently finished.
    pub fn order(&self, id: OrderId) -> Option<&Order> {
        self.orders
            .get(&id)
            .or_else(|| self.finished.iter().rev().find(|o| o.id == id))
    }

    pub fn position(&self, account: &AccountId, contract: ContractKey) -> Option<&PositionView> {
        self.positions
            .get(&(account.clone(), contract))
            .filter(|p| p.qty != 0)
    }

    /// What an order on `side` may still close, as the core counts it: the position less what
    /// open orders already close (an OCO pair once; a held bracket exit not at all).
    pub fn closable(
        &self,
        account: &AccountId,
        contract: ContractKey,
        side: lines_trading::Side,
    ) -> i64 {
        use lines_trading::{OrderState, Role, Side};
        let held = match (side, self.position(account, contract).map_or(0, |p| p.qty)) {
            (Side::Sell, q) if q > 0 => q,
            (Side::Buy, q) if q < 0 => -q,
            _ => return 0,
        };
        let waits = |o: &Order| {
            matches!(o.role, Role::TakeProfit | Role::StopLoss)
                && (matches!(o.state, OrderState::Submitted | OrderState::Acked)
                    || o.remaining().0 == 0)
                && o.parent
                    .and_then(|p| self.orders.get(&p))
                    .is_some_and(Order::is_open)
        };
        let closing: i64 = self
            .open_orders(account, contract)
            .filter(|o| o.is_open() && o.side == side && !waits(o))
            .map(|o| {
                let sibling = o
                    .oco
                    .and_then(|i| self.orders.get(&i))
                    .filter(|x| x.is_open() && x.side == o.side && !waits(x));
                match sibling {
                    Some(x) if x.id < o.id => 0, // counted with the pair's first
                    Some(x) => o.remaining().0.max(x.remaining().0),
                    None => o.remaining().0,
                }
            })
            .sum();
        (held - closing).max(0)
    }

    /// How many of the account's orders have no known outcome.
    pub fn unresolved(&self, account: &AccountId) -> usize {
        self.unresolved
            .values()
            .filter(|o| &o.account == account)
            .count()
    }

    pub fn account(&self, account: &AccountId) -> Option<&AccountView> {
        self.accounts.get(account)
    }

    /// The newest fills, oldest first.
    pub fn fills(&self) -> impl Iterator<Item = &lines_trading::FillEvent> + Clone {
        self.fills.iter()
    }

    /// Instances the core last reported Armed or Paused: they own their contract's position.
    pub fn owning_strategies(&self) -> Vec<StrategyId> {
        let mut v: Vec<StrategyId> = self
            .strategies
            .iter()
            .filter(|(_, (s, ..))| matches!(s, StrategyState::Armed | StrategyState::Paused))
            .map(|(id, _)| *id)
            .collect();
        v.sort();
        v
    }

    /// A strategy instance's state and reason as the core last reported them.
    pub fn strategy(&self, id: StrategyId) -> Option<(StrategyState, Option<&str>)> {
        self.strategies.get(&id).map(|(s, r, _)| (*s, r.as_deref()))
    }

    /// How many strategy instances the core last reported Armed on this account: they may
    /// enter whatever a DOM's trading switch says.
    pub fn strategies_armed(&self, account: &AccountId) -> usize {
        self.strategies
            .values()
            .filter(|(s, _, a)| *s == StrategyState::Armed && a == account)
            .count()
    }

    /// The account's guardrail lockout, if one is in force (`None`: active).
    pub fn guard(&self, account: &AccountId) -> Option<&GuardView> {
        self.guards
            .get(account)
            .filter(|g| g.state != GuardState::Active)
    }

    /// The underlyings with a trigger alive.
    fn trigger_products(&self) -> std::collections::BTreeSet<lines_core::ProductId> {
        self.triggers.values().map(|t| t.contract.product).collect()
    }

    /// Underlyings of live triggers with no feed to be had.
    pub fn trigger_feeds_missing(&self) -> &std::collections::BTreeSet<lines_core::ProductId> {
        &self.trigger_feeds_missing
    }

    /// How many triggers have ever ended, to compare with [`Self::triggers_ended_since`].
    pub fn triggers_ended_count(&self) -> u64 {
        self.triggers_ended_count
    }

    /// The triggers that ended after `seen` had (the last few only), oldest first.
    pub fn triggers_ended_since(
        &self,
        seen: u64,
    ) -> impl Iterator<Item = &lines_trading::trigger::TriggerView> {
        let new = self.triggers_ended_count.saturating_sub(seen) as usize;
        let skip = self.triggers_ended.len().saturating_sub(new);
        self.triggers_ended.iter().skip(skip)
    }

    /// The triggers the core has alive, as last reported.
    pub fn triggers(&self) -> impl Iterator<Item = &lines_trading::trigger::TriggerView> {
        self.triggers.values()
    }

    pub fn result(&self, id: CommandId) -> Option<&Result<Vec<OrderId>, Reject>> {
        self.results
            .iter()
            .rev()
            .find(|(c, _)| *c == id)
            .map(|(_, r)| r)
    }

    /// Whether the account's reset waits for its flatten to fill.
    /// The account groups, in the order they were created.
    pub fn groups(&self) -> &[lines_trading::group::AccountGroup] {
        &self.groups
    }

    /// A group command's per-member results, once it answered.
    pub fn group_result(
        &self,
        id: CommandId,
    ) -> Option<(&str, &[lines_trading::group::MemberResult])> {
        self.group_results
            .iter()
            .rev()
            .find(|(i, _, _)| *i == id)
            .map(|(_, g, r)| (g.as_str(), r.as_slice()))
    }

    /// Open orders of any of `view`'s accounts on `contract`.
    pub fn open_orders_in<'a>(
        &'a self,
        view: &'a [AccountId],
        contract: ContractKey,
    ) -> impl Iterator<Item = &'a Order> + 'a {
        self.orders
            .values()
            .filter(move |o| o.contract == contract && view.contains(&o.account))
    }

    /// The position over `view`'s accounts on `contract` (`None`: none of them has one).
    pub fn position_in(&self, view: &[AccountId], contract: ContractKey) -> Option<ViewPosition> {
        let mut out: Option<ViewPosition> = None;
        let mut weighted = 0.0;
        let mut sides = (false, false);
        let mut priced = true;
        // No key built (paint path): the positions held are few.
        let held = self
            .positions
            .iter()
            .filter(|((a, k), _)| *k == contract && view.contains(a));
        for (_, p) in held {
            let v = out.get_or_insert(ViewPosition {
                qty: 0,
                avg_price: None,
                unrealised: lines_trading::Money::ZERO,
                mixed: false,
            });
            v.qty += p.qty;
            v.unrealised += p.unrealised;
            if p.qty != 0 {
                if p.qty > 0 {
                    sides.0 = true;
                } else {
                    sides.1 = true;
                }
                match p.avg_price {
                    Some(px) => weighted += px * p.qty.unsigned_abs() as f64,
                    None => priced = false,
                }
            }
        }
        if let Some(v) = out.as_mut() {
            v.mixed = sides.0 && sides.1;
        }
        if let Some(v) = out.as_mut()
            && v.qty != 0
            && priced
            && !(sides.0 && sides.1)
        {
            v.avg_price = Some(weighted / v.qty.unsigned_abs() as f64);
        }
        out
    }

    /// Refusals of any of `view`'s accounts (see [`TradeState::flashes`]).
    pub fn flashes_in<'a>(
        &'a self,
        view: &'a [AccountId],
        contract: Option<ContractKey>,
        now: Instant,
    ) -> impl Iterator<Item = &'a Flash> + 'a {
        self.flashes.iter().filter(move |f| {
            view.contains(&f.account)
                && (f.contract.is_none() || f.contract == contract)
                && now.duration_since(f.at) <= FLASH
        })
    }

    pub fn resetting(&self, account: &AccountId) -> bool {
        self.resets_waiting.contains(account)
    }

    /// Recent rejections for this account (and contract, or the account's header).
    pub fn flashes<'a>(
        &'a self,
        account: &'a AccountId,
        contract: Option<ContractKey>,
        now: Instant,
    ) -> impl Iterator<Item = &'a Flash> + 'a {
        self.flashes.iter().filter(move |f| {
            &f.account == account
                && (f.contract.is_none() || f.contract == contract)
                && now.duration_since(f.at) <= FLASH
        })
    }
}

/// The cache and its revisions, shared by the pump thread and the UI.
pub struct TradeCache {
    state: Mutex<TradeState>,
    /// One per account (fixed at start, so reads are lock-free).
    revisions: HashMap<AccountId, AtomicU64>,
    /// Bumped by anything account-independent (rebuilds).
    global: AtomicU64,
}

/// What a pane draws from the trading cache this frame: `fresh` read under the lock (`None`:
/// the lock was busy, the pump applying events), else the last frame's copy. A busy lock never
/// blanks what was drawn (the owner's Sierra chart, 2026-11-20: orders and the position
/// flashed off with every re-read).
pub fn fresh_or_last<T: Clone>(fresh: Option<Option<T>>, last: &mut Option<T>) -> Option<T> {
    if let Some(v) = fresh {
        *last = v;
    }
    last.clone()
}

impl TradeCache {
    /// Tests: a cache holding what `events` leave (as the pump applies them).
    #[cfg(test)]
    pub(crate) fn for_test(events: Vec<Event>) -> TradeCache {
        let c = TradeCache::new(&[]);
        let now = Instant::now();
        for e in events {
            c.read().apply(e, now);
        }
        c
    }

    fn new(accounts: &[AccountInfo]) -> TradeCache {
        TradeCache {
            state: Mutex::default(),
            revisions: accounts
                .iter()
                .map(|a| (a.id.clone(), AtomicU64::new(0)))
                .collect(),
            global: AtomicU64::new(0),
        }
    }

    /// Every account's revision and the global one together (lock-free): changes whenever any
    /// account's orders, positions or P&L did.
    pub fn any_revision(&self) -> u64 {
        self.revisions.values().fold(
            self.global
                .load(Ordering::Acquire)
                .wrapping_mul(0x9e37_79b9),
            |r, a| r.wrapping_mul(31).wrapping_add(a.load(Ordering::Acquire)),
        )
    }

    /// The account's revision (lock-free): changes whenever its orders, positions, P&L or
    /// rule state did.
    pub fn revision(&self, account: &AccountId) -> u64 {
        self.global.load(Ordering::Acquire)
            + self
                .revisions
                .get(account)
                .map_or(0, |r| r.load(Ordering::Acquire))
    }

    /// For paint: never waits.
    pub fn try_read(&self) -> Option<MutexGuard<'_, TradeState>> {
        self.state.try_lock().ok()
    }

    /// Off the paint path (tests, screenshots).
    pub fn read(&self) -> MutexGuard<'_, TradeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bump(&self, account: Option<&AccountId>) {
        match account.and_then(|a| self.revisions.get(a)) {
            Some(r) => r.fetch_add(1, Ordering::AcqRel),
            None => self.global.fetch_add(1, Ordering::AcqRel),
        };
    }
}

/// An account's largest order at start: `--max-order-qty` (every account, this run) over its
/// setting (saved under its name, else its id).
pub fn wanted_max_order(
    flag: Option<i64>,
    saved: &BTreeMap<String, i64>,
    name: &str,
    id: &str,
) -> Option<i64> {
    flag.or_else(|| saved.get(name).or_else(|| saved.get(id)).copied())
}

/// Where the trading state comes from and goes.
pub struct TradingSetup {
    /// Paper state file (`None`: in memory only).
    pub file: Option<PathBuf>,
    pub clock: Clock,
    pub paper: PaperConfig,
    /// Accounts for a fresh state (default: [`default_accounts`]).
    pub accounts: Option<Vec<AccountConfig>>,
    /// Whether the paper broker refuses orders while the product's exchange session is
    /// closed. Applied over a saved paper file's setting too. Off for the mock: it is
    /// synthetic and trades around the clock, so the exchange's hours don't apply to it.
    pub check_sessions: bool,
    /// The trader's guardrails per account, keyed by account name (else id), from
    /// `settings.json` (roadmap 8b). Asked for at every start: tighter ones apply at once,
    /// looser ones with the next trade date; a saved lockout stays.
    pub guardrails: BTreeMap<String, Guardrails>,
    /// The trader's prop rules per account, keyed by account name (else id), from
    /// `settings.json` (resolved; `None`: no prop rules). Sent at start like guardrails:
    /// tighter now, looser from the next trade date.
    pub prop_rules: BTreeMap<String, Option<lines_trading::rules::RulePreset>>,
    /// The largest order per paper account, keyed by name (else id), from `settings.json`.
    /// Sent at start through the command path, like guardrails.
    pub max_order_qty: BTreeMap<String, i64>,
    /// `--max-order-qty`: every paper account's largest order this run, over the setting.
    pub max_order_flag: Option<i64>,
    /// The trade journal's file and the source label in its header (`None`: in memory).
    pub journal: Option<(PathBuf, String)>,
    /// The data source's name (`mock`, `databento`; empty: none), as a reset names the
    /// account: "Reset Paper (mock)".
    pub source: String,
    /// Broker extensions (decision 0020): each runs its own core beside the paper one.
    pub brokers: Vec<Arc<dyn BrokerExtension>>,
    /// Feed venues' cores the panes' market data even when the source isn't live (the
    /// synthetic screenshot venue, tests). Otherwise a replay's or the mock's prices would mark
    /// a real venue's positions.
    pub venue_marks_always: bool,
    /// Where broker venues keep their accounts' guardrail progress (`<name>.guardrails.json`):
    /// a venue is a real broker, so this doesn't depend on the data source (replays too).
    /// `None`: nothing is saved (screenshots, tests).
    pub venue_dir: Option<PathBuf>,
}

impl TradingSetup {
    /// Live sources keep paper state per source; replays, the mock with `--record`, and
    /// screenshots don't persist. `dirs`: where paper accounts and the journal live
    /// (`crate::data_dir::Locations`; `None`: nothing is saved).
    pub fn for_source(
        dirs: Option<&crate::data_dir::Locations>,
        source: &str,
        replay: bool,
    ) -> TradingSetup {
        let paper = dirs.and_then(|d| d.paper.clone());
        let journal = dirs.and_then(|d| d.journal.clone());
        TradingSetup {
            file: (!replay)
                .then(|| paper.as_ref().map(|d| d.join(format!("{source}.json"))))
                .flatten(),
            clock: if replay { Clock::Market } else { Clock::Wall },
            paper: PaperConfig::default(),
            accounts: None,
            check_sessions: true,
            guardrails: BTreeMap::new(),
            max_order_qty: BTreeMap::new(),
            max_order_flag: None,
            prop_rules: BTreeMap::new(),
            brokers: Vec::new(),
            venue_marks_always: false,
            venue_dir: paper,
            source: source.to_owned(),
            journal: (!replay)
                .then(|| journal.map(|d| (d.join(format!("{source}.jsonl")), source.to_owned())))
                .flatten(),
        }
    }

    /// The app's setup for its data source.
    pub fn for_live(
        dirs: Option<&crate::data_dir::Locations>,
        source: &lines_feed::Source,
    ) -> TradingSetup {
        use lines_feed::Source as S;
        let (label, replay) = match source {
            S::CqgMock(_) => ("mock".to_owned(), false),
            S::Coinbase { .. } => ("coinbase".to_owned(), false),
            S::Kraken { .. } => ("kraken".to_owned(), false),
            S::Replay { .. } => ("replay".to_owned(), true),
            // A provider extension (decision 0020): its own file, named after it.
            S::Extension(e) => (
                e.name()
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() {
                            c.to_ascii_lowercase()
                        } else {
                            '-'
                        }
                    })
                    .collect(),
                false,
            ),
            #[allow(unreachable_patterns)]
            _ => ("cqg".to_owned(), false),
        };
        let mut setup = TradingSetup::for_source(dirs, &label, replay);
        // The mock is synthetic and never closes: CME's hours don't apply to it. Real sources
        // keep the check (wall clock), replays too (market clock: the recorded session).
        setup.check_sessions = !matches!(source, S::CqgMock(_));
        setup
    }

    /// Screenshots and tests: in memory, time moves only with market data and `advance_to`.
    pub fn manual() -> TradingSetup {
        TradingSetup {
            file: None,
            clock: Clock::Manual,
            paper: PaperConfig::default(),
            accounts: None,
            check_sessions: true,
            guardrails: BTreeMap::new(),
            max_order_qty: BTreeMap::new(),
            max_order_flag: None,
            prop_rules: BTreeMap::new(),
            journal: None,
            source: String::new(),
            brokers: Vec::new(),
            venue_marks_always: false,
            venue_dir: None,
        }
    }
}

/// The paper accounts a fresh install starts with: a plain one, and one with a prop preset
/// (so the rule strip has something to show; the preset is labelled an approximation).
pub fn default_accounts() -> Vec<(AccountConfig, Option<lines_trading::RuleTracker>)> {
    let mut plain = AccountConfig::paper("paper", 50_000);
    plain.name = "Paper".into();
    let mut eval = AccountConfig::paper("paper-eval", 50_000);
    eval.name = "Paper 50K eval".into();
    eval.rules = rules::presets().into_iter().nth(1);
    vec![(plain, None), (eval, None)]
}

/// The app's trading core.
pub struct Trading {
    handle: TradingHandle,
    /// Removed paper accounts' ids.
    retired: Retired,
    /// Dropped with the global at exit: stops the thread after a last save.
    _service: Arc<TradingService>,
    bridge: FeedBridge,
    /// Paper accounts first, then each venue's (they change while venues connect).
    accounts: Arc<RwLock<Vec<AccountInfo>>>,
    venues: Vec<Venue>,
    /// Ids for commands refused before they were sent (never the core's); shared with the
    /// copier's thread ([`Router`]), so no such id is given twice.
    local_ids: Arc<AtomicU64>,
    /// Whether panes' feeds reach the venues' cores (see `TradingSetup::venue_marks_always`).
    venue_marks: bool,
    pub cache: Arc<TradeCache>,
    notes: Sender<(CommandId, Note)>,
    #[cfg_attr(not(any(test, feature = "screenshot")), allow(dead_code))]
    barrier: Sender<Sender<()>>,
    /// A problem loading the paper file (shown once in the workspace's status).
    pub report: Option<String>,
    /// Screenshot fixture (`--enable-trading`): DOMs start with trading enabled. Never set in
    /// the app (there, the switch is saved per pane).
    pub start_armed: bool,
    /// Screenshot fixture (`--enable-hotkeys`): DOMs start with order hotkeys on. Never set
    /// in the app (there, the hotkeys switch is saved per pane).
    pub start_hotkeys: bool,
    /// Screenshot fixture (`--order-controls`): the first single-order mark and tag show their
    /// resize control, as if hovered. Never set in the app.
    pub start_order_controls: bool,
    /// Screenshot fixture (`--account-menu`): charts and DOMs start with the account list
    /// open. Never set in the app.
    pub start_account_menu: bool,
    /// Screenshot fixture (`--journal-tags`): the journal opens its tag editor on its newest
    /// trade, two older trades tagged first. Never set in the app.
    pub start_journal_tags: bool,
    /// Screenshot fixture (`--journal-what-if`): journals start with what-if on. Never set in
    /// the app.
    pub start_journal_what_if: bool,
    /// Screenshot fixture (`--drag-order PRICE`): charts and DOMs hold their newest working
    /// entry dragged to this price (`dom_orders::DragOrder::fixture`). Never set in the app.
    pub start_drag_order: Option<String>,
    /// Screenshot fixture (`--panel-menu qty|bracket`): DOMs start with that trade panel list
    /// open. Never set in the app.
    pub start_panel_menu: Option<crate::trade_bar::PanelMenu>,
    /// Screenshot fixture: chain panes open this ticket (`--chain-ticket`).
    pub start_chain_ticket: Option<crate::chain_ticket::ShotTicket>,
    /// Screenshot fixture (`--bracket-editor`): DOMs open their bracket-preset editor.
    pub start_editor: bool,
    /// Screenshot fixture: panes switch to one bracket for the whole position, once the
    /// fixture's script has run (`settled`).
    pub start_bracket_switch: bool,
    /// Screenshot fixture: `settle` has run (the script's events reached the cache).
    pub settled: std::sync::atomic::AtomicBool,
    /// The paper broker refuses orders while the product's session is closed (the switch's
    /// "market closed" badge follows it; off for the mock).
    pub check_sessions: bool,
    /// Screenshot fixture (a `--paper` script's first `account`): the panes' account.
    pub start_account: Option<AccountId>,
    /// Screenshot fixture (a `--paper` script's `pane-group NAME`): the panes' group.
    pub start_group: Option<String>,
    /// The trade journal (roadmap 8c), fed on the trading thread.
    pub journal: Arc<JournalShared>,
    /// The data source's name, as a paper reset names its account ("Paper (mock)").
    pub source: String,
    /// A paper reset's first press, waiting for the second (`crate::paper_reset`).
    pub reset_arm: Mutex<Option<crate::paper_reset::Arm>>,
    /// A cross-source order held by price sanity, waiting for its second press.
    sanity_arm: Mutex<crate::cross_source::SanityArm>,
    /// The folder of the journal's trade snapshots (`None`: the journal has no file).
    pub shots_dir: Option<PathBuf>,
    /// The feeds panes trade from, for the journal's trade snapshots.
    shot_stores: crate::journal_shots::Stores,
    /// The core's clock kind, so the UI reads time the way the core does (`now`).
    clock: Clock,
    /// Manual clock: the newest time a script advanced the core to (ms; `i64::MIN`: none).
    advanced: Arc<std::sync::atomic::AtomicI64>,
    /// The trade copier's thread (roadmap 14; `copier_host`): every core's events in, follower
    /// commands out through a [`Router`].
    copier: crate::copier_host::CopierHost,
}

impl Global for Trading {}

/// A broker extension's core, as the app runs it.
struct Venue {
    label: String,
    /// `BrokerExtension::short_label`: the account list's section headers.
    short: String,
    handle: TradingHandle,
    _service: Arc<TradingService>,
    #[cfg_attr(not(feature = "screenshot"), allow(dead_code))]
    source: Arc<dyn AccountSource>,
    /// The source's status as the watcher last read it (the UI never calls the extension).
    status: Arc<RwLock<Option<VenueStatus>>>,
    /// `BrokerExtension::data_source`: the source its own prices come through (`None`: none).
    data_source: Option<String>,
    /// `AccountSource::contracts` as the watcher last read it (contract alignment).
    contracts: Arc<RwLock<Vec<VenueContract>>>,
    /// Its ids in the shared cache (see [`VenueIds`]).
    ids: Arc<Mutex<VenueIds>>,
    /// The panes' feeds into its core: it marks the venue's positions (open P&L).
    bridge: FeedBridge,
    notes: Sender<(CommandId, Note)>,
    #[cfg_attr(not(any(test, feature = "screenshot")), allow(dead_code))]
    barrier: Sender<Sender<()>>,
    /// Its watcher looks now and rebuilds if anything changed, then answers (`settle`).
    /// Only `settle` sends, but every build needs it kept: the watcher stops once it's dropped.
    #[cfg_attr(not(any(test, feature = "screenshot")), allow(dead_code))]
    look: Sender<Sender<()>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Trading {
    fn drop(&mut self) {
        for v in &self.venues {
            v.stop.store(true, Ordering::Release);
        }
    }
}

/// How the copier's thread sends a follower's command (`copier_host`): the way
/// [`Trading::submit`] does with no pane, so every check that holds a person's order holds the
/// copier's too (read-only and not-listed accounts refused before sending, a venue account's
/// order on a contract its venue defines otherwise refused, venue ids translated). Never
/// blocks on the UI: it reads the account list and the venues' cached contracts only.
#[derive(Clone)]
pub(crate) struct Router {
    handle: TradingHandle,
    notes: Sender<(CommandId, Note)>,
    venues: Vec<RouteVenue>,
    accounts: Arc<RwLock<Vec<AccountInfo>>>,
    cache: Arc<TradeCache>,
    local_ids: Arc<AtomicU64>,
}

#[derive(Clone)]
struct RouteVenue {
    handle: TradingHandle,
    ids: Arc<Mutex<VenueIds>>,
    notes: Sender<(CommandId, Note)>,
    contracts: Arc<RwLock<Vec<VenueContract>>>,
    status: Arc<RwLock<Option<VenueStatus>>>,
}

impl Router {
    fn account(&self, id: &AccountId) -> Option<AccountInfo> {
        self.accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|a| &a.id == id)
            .cloned()
    }

    /// Whether the account's prices and position can be trusted now: paper always; a venue's
    /// while it lists the account and its source says it is connected.
    pub(crate) fn connected(&self, id: &AccountId) -> bool {
        let Some(a) = self.account(id) else {
            return false;
        };
        if a.read_only.as_deref() == Some(NOT_LISTED) {
            return false;
        }
        match a.venue.and_then(|v| self.venues.get(v)) {
            None => a.venue.is_none(),
            Some(v) => v
                .status
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_none_or(|s| s.connected),
        }
    }

    /// The command sent (its id in the shared cache's space), or refused here with the reason
    /// (`Err`, under an id no core gives; the copier answers itself with it).
    pub(crate) fn submit(
        &self,
        source: Source,
        cmd: TradeCommand,
    ) -> (CommandId, Result<(), String>) {
        let issued = Instant::now();
        let Some(note) = note_for(&cmd) else {
            return (self.handle.submit_at(source, issued, cmd), Ok(()));
        };
        let info = self.account(&note.account);
        let reason = match &info {
            Some(a) => a.read_only.clone(),
            None => (!self.venues.is_empty()).then(|| NOT_LISTED.to_owned()),
        };
        let reason = reason.or_else(|| {
            let a = info.as_ref()?;
            let v = self.venues.get(a.venue?)?;
            let opens = match &cmd {
                TradeCommand::PlaceOrder(o) => Some(o.contract),
                TradeCommand::ModifyOrder {
                    order,
                    qty: Some(q),
                    ..
                } => self
                    .cache
                    .read()
                    .order(*order)
                    .filter(|o| q.0 > o.qty.0)
                    .map(|o| o.contract),
                _ => None,
            }?;
            let defs = v.contracts.read().unwrap_or_else(|e| e.into_inner());
            let p = lines_feed::catalog::get(opens.product)?;
            if defs.is_empty() {
                return None;
            }
            crate::cross_source::check_contract(&defs, opens, p.symbol, p.price.scale)
                .err()
                .map(str::to_owned)
        });
        if let Some(reason) = reason {
            let id = CommandId(u64::MAX - self.local_ids.fetch_add(1, Ordering::Relaxed));
            let account = note.account.clone();
            self.cache
                .read()
                .deny(id, note, reason.clone(), Instant::now());
            self.cache.bump(Some(&account));
            return (id, Err(reason));
        }
        if let Some(v) = info.and_then(|a| a.venue).and_then(|v| self.venues.get(v)) {
            let (cmd, tag) = {
                let ids = v.ids.lock().unwrap_or_else(|e| e.into_inner());
                (ids.to_local(cmd), ids.tag)
            };
            let id = v.handle.submit_at(source, issued, cmd);
            let _ = v.notes.send((id, note));
            return (venue_command(tag, id), Ok(()));
        }
        let id = self.handle.submit_at(source, issued, cmd);
        let _ = self.notes.send((id, note));
        (id, Ok(()))
    }

    /// Repaint panes and Settings (a follower's state changed).
    pub(crate) fn repaint(&self) {
        self.cache.bump(None);
    }

    /// The owner's copier permissions to every venue's core (paper followers need none).
    pub(crate) fn set_copier_permissions(&self, p: &lines_trading::CopierPermissions) {
        for v in &self.venues {
            v.handle.set_copier_permissions(p.clone());
        }
    }
}

/// How often a venue's watcher looks at its account source.
const VENUE_POLL: Duration = Duration::from_millis(250);
/// At most one rebuild from a venue's broker this often (the snapshot is the truth).
const VENUE_REBUILD: Duration = Duration::from_millis(500);
/// Moves whenever a venue's watcher changes the account list (a broker joins, an account's
/// name or kind changes, one stops being listed), so panes that show account kinds repaint.
static ACCOUNTS_EPOCH: AtomicU64 = AtomicU64::new(0);

/// The account list's generation ([`ACCOUNTS_EPOCH`]).
pub fn accounts_epoch() -> u64 {
    ACCOUNTS_EPOCH.load(Ordering::Acquire)
}

/// Why a broker account the broker doesn't list right now (disconnected, or not yet
/// connected after a start) can't be used.
pub const NOT_LISTED: &str = "not listed by its broker now (disconnected?)";

/// A connected venue that sent nothing for this long is shown stale.
pub const VENUE_STALE_AFTER_S: i64 = 15;

/// A venue's order and command ids as the shared cache and the journal see them. Every core
/// numbers its own commands and orders from 1, and a venue's broker picks its own order ids,
/// so ids from two cores would collide in the cache shared with paper. A venue's ids are
/// translated to ids no other core uses (the venue's tag in the top 16 bits; paper's stay
/// below it), and back for commands sent to the venue. One entry per order seen.
struct VenueIds {
    tag: u64,
    next: u64,
    global: HashMap<OrderId, OrderId>,
    local: HashMap<OrderId, OrderId>,
}

const VENUE_TAG_SHIFT: u32 = 48;

/// Inside a venue's tag: the ids of commands its core issued itself (`INTERNAL_COMMAND_IDS`
/// and up) have this bit set, so they never meet an ordinary command's id after the mask.
const VENUE_INTERNAL_BIT: u64 = 1 << (VENUE_TAG_SHIFT - 1);

/// A venue's command id in the shared cache.
fn venue_command(tag: u64, id: CommandId) -> CommandId {
    if id.0 >= lines_trading::INTERNAL_COMMAND_IDS {
        let n = id.0 - lines_trading::INTERNAL_COMMAND_IDS;
        return CommandId(tag | VENUE_INTERNAL_BIT | (n & (VENUE_INTERNAL_BIT - 1)));
    }
    CommandId(tag | (id.0 & (VENUE_INTERNAL_BIT - 1)))
}

impl VenueIds {
    fn new(index: usize) -> VenueIds {
        VenueIds {
            tag: (index as u64 + 1) << VENUE_TAG_SHIFT,
            next: 1,
            global: HashMap::new(),
            local: HashMap::new(),
        }
    }

    fn order(&mut self, id: OrderId) -> OrderId {
        if id == EXTERNAL_ORDER {
            return id;
        }
        if let Some(g) = self.global.get(&id) {
            return *g;
        }
        let g = OrderId(self.tag | self.next);
        self.next += 1;
        self.global.insert(id, g);
        self.local.insert(g, id);
        g
    }

    /// A command for the venue's core, in its own ids.
    fn to_local(&self, mut cmd: TradeCommand) -> TradeCommand {
        if let TradeCommand::CancelOrder { order, .. } | TradeCommand::ModifyOrder { order, .. } =
            &mut cmd
            && let Some(l) = self.local.get(order)
        {
            *order = *l;
        }
        cmd
    }

    fn event(&mut self, mut e: Event) -> Event {
        match &mut e {
            Event::Command { id, result, .. } => {
                *id = venue_command(self.tag, *id);
                if let Ok(orders) = result {
                    for o in orders {
                        *o = self.order(*o);
                    }
                }
            }
            Event::Order(o) => {
                o.id = self.order(o.id);
                o.parent = o.parent.map(|p| self.order(p));
                o.oco = o.oco.map(|p| self.order(p));
            }
            Event::Fill(f) => f.order = self.order(f.order),
            Event::Overfill { order, .. } | Event::CancelFailed { order, .. } => {
                *order = self.order(*order)
            }
            Event::GroupCommand { .. } => self.group_to_global(&mut e),
            _ => {}
        }
        e
    }

    /// A group command's answer in the shared ids: its own id, each member's command and the
    /// order ids each names.
    fn group_to_global(&mut self, e: &mut Event) {
        if let Event::GroupCommand { id, results, .. } = e {
            *id = venue_command(self.tag, *id);
            for m in results {
                m.command = venue_command(self.tag, m.command);
                if let Ok(orders) = &mut m.result {
                    for o in orders {
                        *o = self.order(*o);
                    }
                }
            }
        }
    }
}

/// The journal on a venue's thread, seeing the venue's events in the shared ids.
///
/// For a broker that reports external fills, the journal follows a venue account's position
/// from its fills alone: position reports pass only in the batch where the account joins (to
/// seed what was open then). A later report can reach the core before the execution that
/// made it, and seeding from it would count that execution twice.
struct TaggedObserver {
    ids: Arc<Mutex<VenueIds>>,
    inner: Box<dyn Observer>,
    fills_only: bool,
    joined: std::collections::HashSet<AccountId>,
}

impl Observer for TaggedObserver {
    // The paper core's observer already forwards every followed feed to the journal, in its
    // own order; a venue thread forwarding the same batches would interleave them out of order.
    fn market(&mut self, _contract: ContractKey, _inputs: &[MarketInput]) {}
    fn events(&mut self, events: &[Event]) {
        let mut mapped: Vec<Event> = {
            let mut ids = self.ids.lock().unwrap_or_else(|e| e.into_inner());
            events.iter().cloned().map(|e| ids.event(e)).collect()
        };
        if self.fills_only {
            let joined = &self.joined;
            mapped.retain(|e| !matches!(e, Event::Position(p) if joined.contains(&p.account)));
            for e in events {
                if let Event::Account(a) = e {
                    self.joined.insert(a.account.clone());
                }
            }
        }
        self.inner.events(&mapped);
    }
}

/// Whether a venue's watcher rebuilds its core now: after a change (`pending`), at most every
/// `VENUE_REBUILD` (a change inside it waits, never dropped), or at once when `asked`.
fn rebuild_due(pending: bool, asked: bool, last: Option<Instant>, now: Instant) -> bool {
    pending && (asked || last.is_none_or(|t| now.duration_since(t) >= VENUE_REBUILD))
}

/// What the account chip shows of a venue's status: connected, detail, and how stale (in
/// 5 s steps, 0 while fresh). The watcher repaints when it changes.
fn status_key(s: &Option<VenueStatus>) -> Option<(bool, String, i64, Option<String>)> {
    let s = s.as_ref()?;
    let silent = s
        .last_message
        .map_or(0, |m| (lines_feed::now_utc().0 - m.0) / 1000);
    let stale = if s.connected && silent >= VENUE_STALE_AFTER_S {
        1 + silent / 5
    } else {
        0
    };
    Some((s.connected, s.detail.clone(), stale, s.warning.clone()))
}

/// The UI's view of a venue's accounts.
fn venue_accounts(index: usize, source: &dyn AccountSource) -> Vec<AccountInfo> {
    source
        .accounts()
        .into_iter()
        .map(|a| AccountInfo {
            id: a.id,
            name: a.label,
            paper: false,
            rules: None,
            option_guard: Default::default(),
            venue: Some(index),
            badge: badge(a.kind),
            read_only: a.tradable.err(),
            start_balance: None,
        })
        .collect()
}

/// A venue's status as its watcher last read it.
type VenueShown = Arc<RwLock<Option<VenueStatus>>>;

/// Watch a venue: new accounts join its core, changes rebuild it from the broker, and the
/// shared account list follows. Runs until `stop`. A request on `looks` makes it look at once
/// and rebuild without waiting for `VENUE_REBUILD`; it's answered once the rebuild is sent.
/// `unmarked`: the journal, when the app's prices aren't the venue's market (a replay or the
/// mock): the venue's accounts are added to its unmarked set (no MAE/MFE from those prices).
/// Every venue's accounts are told to the journal as a broker's (`Journal::add_venue`), with
/// whether the broker reports fees. Whenever the list changes, the paper core (`home`, which
/// keeps the groups) learns every venue's accounts, so a group may name them.
#[allow(clippy::too_many_arguments)]
fn spawn_watcher(
    index: usize,
    source: Arc<dyn AccountSource>,
    (status, contracts): (VenueShown, Arc<RwLock<Vec<VenueContract>>>),
    (handle, home): (TradingHandle, TradingHandle),
    accounts: Arc<RwLock<Vec<AccountInfo>>>,
    cache: Arc<TradeCache>,
    unmarked: Option<Arc<JournalShared>>,
    (venue_journal, estimate_fees): (Arc<JournalShared>, bool),
    looks: Receiver<Sender<()>>,
    stop: Arc<AtomicBool>,
) {
    let spawned = std::thread::Builder::new()
        .name("lines-venue-watch".into())
        .spawn(move || {
            let mut seen_rev = u64::MAX;
            let mut known: Vec<AccountId> = Vec::new();
            let mut last_rebuild: Option<Instant> = None;
            let mut pending = false;
            let mut shown = None;
            let mut asked: Vec<Sender<()>> = Vec::new();
            while !stop.load(Ordering::Acquire) {
                let st = source.status();
                let key = status_key(&st);
                *status.write().unwrap_or_else(|e| e.into_inner()) = st;
                if key != shown {
                    shown = key;
                    cache.bump(None);
                }
                // The venue's contract definitions (alignment): read with its status.
                let defs = source.contracts();
                let defs_changed = {
                    let mut held = contracts.write().unwrap_or_else(|e| e.into_inner());
                    let changed = *held != defs;
                    if changed {
                        *held = defs;
                    }
                    changed
                };
                if defs_changed {
                    cache.bump(None);
                }
                let rev = source.revision();
                if rev != seen_rev {
                    seen_rev = rev;
                    let mut infos = venue_accounts(index, source.as_ref());
                    let new: Vec<AccountConfig> = infos
                        .iter()
                        .filter(|a| !known.contains(&a.id))
                        .map(|a| {
                            let mut c = AccountConfig::paper(&a.id.0, 0);
                            c.name = a.name.clone();
                            c
                        })
                        .collect();
                    let listed_changed = {
                        let mut all = accounts.write().unwrap_or_else(|e| e.into_inner());
                        // An account the venue stops listing (a disconnect) stays, read-only,
                        // with its badge: never shown as another kind or as tradable.
                        for a in all.iter().filter(|a| a.venue == Some(index)) {
                            if !infos.iter().any(|i| i.id == a.id) {
                                let mut kept = a.clone();
                                kept.read_only = Some(NOT_LISTED.to_owned());
                                infos.push(kept);
                            }
                        }
                        known = infos.iter().map(|a| a.id.clone()).collect();
                        // A venue's revision also moves for orders and fills: the generation
                        // moves only when its accounts really changed.
                        let changed = !all
                            .iter()
                            .filter(|a| a.venue == Some(index))
                            .eq(infos.iter());
                        all.retain(|a| a.venue != Some(index));
                        all.extend(infos);
                        if changed {
                            ACCOUNTS_EPOCH.fetch_add(1, Ordering::AcqRel);
                            // Sent under the list's lock: no one reads the new list (and asks
                            // the paper core to add one of them to a group) before it is told.
                            home.set_foreign_accounts(
                                all.iter()
                                    .filter(|a| a.venue.is_some())
                                    .map(|a| a.id.clone())
                                    .collect(),
                            );
                        }
                        changed
                    };
                    if let Some(j) = &unmarked {
                        j.add_unmarked(known.clone());
                    }
                    // Before they join: their fills reach the journal only after.
                    venue_journal.add_venue(known.clone(), estimate_fees);
                    if !new.is_empty() {
                        handle.add_accounts(new);
                    }
                    // Every change re-reads the broker (a reconnect lists the same accounts
                    // again: the core already has them, the snapshot is new). The re-read
                    // publishes only what really changed, and panes repaint for those events:
                    // a venue revision alone (each of Sierra's position reads) repaints nothing.
                    pending = true;
                    if listed_changed {
                        cache.bump(None);
                    }
                }
                let now = Instant::now();
                if rebuild_due(pending, !asked.is_empty(), last_rebuild, now) {
                    handle.refresh();
                    last_rebuild = Some(now);
                    pending = false;
                }
                for tx in asked.drain(..) {
                    let _ = tx.send(());
                }
                match looks.recv_timeout(VENUE_POLL) {
                    Ok(tx) => {
                        asked.push(tx);
                        asked.extend(looks.try_iter());
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
    if let Err(e) = spawned {
        tracing::error!("can't start a broker venue watcher: {e}");
    }
}
impl Trading {
    /// Build the paper core (from the setup's file, else the default accounts), start it and
    /// the event pump.
    pub fn start(mut setup: TradingSetup, registry: FeedRegistry, base: FeedConfig) -> Trading {
        let check_sessions = setup.check_sessions;
        let mut report = None;
        let journal_file = setup.journal.take();
        let source = std::mem::take(&mut setup.source);
        let shots_dir = journal_file
            .as_ref()
            .and_then(|(p, _)| p.parent())
            .map(|d| d.join("shots"));
        let shot_stores = crate::journal_shots::Stores::default();
        // Filled below: no trade can close before the service starts.
        let shot_kinds = crate::journal_shots::Kinds::default();
        let (journal, journal_report) = open_journal(
            journal_file.as_ref(),
            &shot_stores,
            &shot_kinds,
            shot_fetch(&registry, &base),
        );
        let loaded = match &setup.file {
            Some(path) => match persist::load(path) {
                Ok(f) => f,
                Err(e) => {
                    report = Some(set_aside(path, &e));
                    None
                }
            },
            None => None,
        };
        let (mut core, paper) = match loaded {
            Some(f) => {
                let mut paper = f.paper.clone();
                paper.check_sessions = setup.check_sessions;
                let mut core = TradingCore::new(Box::new(PaperBroker::from_state(paper, f.broker)));
                for a in f.accounts {
                    let id = a.config.id.clone();
                    let rules = a.config.rules.clone();
                    core.add_account(a.config, Some(a.tracker));
                    // A lockout survives the restart, and so do looser prop rules waiting
                    // for the next trade date.
                    core.restore_guardrails(&id, a.guardrails);
                    core.restore_rules(&id, rules, a.pending_rules);
                }
                core.set_next_order_id(f.next_order_id);
                // Sent before the app stopped, no answer: unresolved until the broker says.
                core.restore_in_flight(f.in_flight);
                // A position's Stop and Target come back armed, and say so (decision 0029).
                core.restore_triggers(f.triggers);
                // Account groups (name and members) as they were saved.
                core.restore_groups(f.groups);
                core.restore_retired(f.retired_accounts);
                (core, f.paper)
            }
            None => {
                let mut paper = setup.paper.clone();
                paper.check_sessions = setup.check_sessions;
                let mut broker = PaperBroker::new(paper);
                let accounts = match setup.accounts {
                    Some(a) => a.into_iter().map(|c| (c, None)).collect(),
                    None => default_accounts(),
                };
                for (cfg, _) in &accounts {
                    broker.open_account(
                        cfg.id.clone(),
                        lines_trading::Money::whole(cfg.starting_balance),
                    );
                }
                let mut core = TradingCore::new(Box::new(broker));
                for (cfg, t) in accounts {
                    core.add_account(cfg, t);
                }
                (core, setup.paper)
            }
        };
        // A broker that reports no fees gets the paper broker's fee table, as an estimate.
        journal.set_fee_table(lines_trading::journal::FeeTable::of(&paper));
        // The wall time live; a replay (market or manual clock) has no time until its first
        // data, so nothing at startup rolls its trade date (the service's first rebuild reads
        // the same `BEFORE_DATA` from its clock).
        let at = if setup.clock == Clock::Wall {
            lines_feed::now_utc()
        } else {
            TradingCore::BEFORE_DATA
        };
        // News blackouts read the calendar the UI shows.
        core.set_econ_schedule(Some(crate::econ_ui::schedule()));
        // A paper account added this run starts with the run's limits and the guardrails
        // settings ask for its name, as those at start do.
        core.set_new_paper_limits(lines_trading::RiskLimits {
            max_order_qty: setup.max_order_flag,
            ..Default::default()
        });
        core.set_join_guardrails(setup.guardrails.clone(), BTreeMap::new());
        let retired: Retired = Arc::new(RwLock::new(core.retired().cloned().collect()));
        // Orders the broker still holds (brackets survive restarts) come back through rebuild,
        // with the account's real balance: only then are settings applied.
        core.rebuild(at);
        // What settings asked for and the core refused (wrong size, already past a limit):
        // reported at start, like a setting that doesn't resolve.
        let mut sent: Vec<(lines_trading::CommandId, String)> = Vec::new();
        // The trader's guardrails from settings, through the command path (tighter now, looser
        // with the next trade date; a saved lockout is never cleared).
        let wanted: Vec<(AccountId, Guardrails)> = core
            .accounts()
            .filter_map(|(c, _)| {
                setup
                    .guardrails
                    .get(&c.name)
                    .or_else(|| setup.guardrails.get(c.id.0.as_str()))
                    .map(|g| (c.id.clone(), g.clone()))
            })
            .collect();
        for (account, guardrails) in wanted {
            let name = format!("guardrails for {account}");
            let id = core.submit(
                at,
                Source::Api,
                Instant::now(),
                TradeCommand::SetGuardrails {
                    account,
                    guardrails,
                },
            );
            sent.push((id, name));
        }
        // The largest order per paper account: `--max-order-qty` for every account this run,
        // else the account's setting; sent for every account, so the setting (none included)
        // is what holds, never a value an earlier run left in the paper file.
        let wanted: Vec<(AccountId, Option<i64>)> = core
            .accounts()
            .map(|(c, _)| {
                (
                    c.id.clone(),
                    wanted_max_order(
                        setup.max_order_flag,
                        &setup.max_order_qty,
                        &c.name,
                        c.id.0.as_str(),
                    ),
                )
            })
            .collect();
        for (account, max) in wanted {
            let name = if setup.max_order_flag.is_some() {
                format!("--max-order-qty for {account}")
            } else {
                format!("largest order for {account}")
            };
            let id = core.submit(
                at,
                Source::Api,
                Instant::now(),
                TradeCommand::SetMaxOrderQty { account, max },
            );
            sent.push((id, name));
        }
        // The trader's prop rules from settings, the same way.
        let wanted: Vec<(AccountId, Option<lines_trading::rules::RulePreset>)> = core
            .accounts()
            .filter_map(|(c, _)| {
                setup
                    .prop_rules
                    .get(&c.name)
                    .or_else(|| setup.prop_rules.get(c.id.0.as_str()))
                    .map(|r| (c.id.clone(), r.clone()))
            })
            .collect();
        for (account, rules) in wanted {
            let name = format!("prop rules for {account}");
            let id = core.submit(
                at,
                Source::Api,
                Instant::now(),
                TradeCommand::SetRules { account, rules },
            );
            sent.push((id, name));
        }
        for e in core.drain() {
            if let lines_trading::Event::Command {
                id, result: Err(r), ..
            } = e
                && let Some((_, name)) = sent.iter().find(|(s, _)| *s == id)
            {
                let msg = format!("Settings: {name} not applied ({})", r.message);
                tracing::warn!("{msg}");
                report = Some(match report {
                    Some(p) => format!("{p}  ·  {msg}"),
                    None => msg,
                });
            }
        }
        let accounts: Vec<AccountInfo> = core.accounts().map(|(c, _)| paper_info(c)).collect();
        let brokers = std::mem::take(&mut setup.brokers);
        let venue_marks = setup.venue_marks_always
            || !matches!(
                base.source,
                lines_feed::Source::Replay { .. } | lines_feed::Source::CqgMock(_)
            );
        let clock = setup.clock;
        let guards_dir = setup.venue_dir.clone();
        // The saved groups, in the cache before any pane is restored (a pane saved on a group
        // finds it; Settings › Groups lists them), not only once the first events arrive.
        let groups_at_start = core.groups().to_vec();
        // The copier's origin journal beside the trading file (a persisted run only).
        let origins_path = setup
            .file
            .as_deref()
            .map(lines_trading::copier::origins::path_beside);
        let service = TradingService::start_observed(
            core,
            setup.file.map(|p| (p, paper)),
            setup.clock,
            vec![Box::new(journal.observer())],
        )
        .expect("spawn the trading thread");
        let mut report = match (report, journal_report) {
            (Some(a), Some(b)) => Some(format!("{a}  ·  {b}")),
            (a, b) => a.or(b),
        };
        let handle = service.handle();
        // A refreshed calendar reaches this core too.
        crate::econ_ui::follow(handle.clone());
        let cache = Arc::new(TradeCache::new(&accounts));
        cache.read().groups = groups_at_start.clone();
        // The copier's inbox exists before any pump, so it sees every core's first events.
        let (copier_tx, copier_rx) = mpsc::channel();
        let (notes, notes_rx) = mpsc::channel();
        let (barrier, barrier_rx) = mpsc::channel();
        let bridge = FeedBridge::new(registry.clone(), base.clone());
        *shot_kinds.write().unwrap_or_else(|e| e.into_inner()) = accounts;
        let accounts = shot_kinds;
        spawn_pump(
            handle.subscribe(),
            notes_rx,
            barrier_rx,
            cache.clone(),
            None,
            Some((bridge.clone(), handle.clone())),
            Some((accounts.clone(), retired.clone())),
            copier_tx.clone(),
        );
        // The full state as the first events.
        handle.rebuild();
        let mut venues = Vec::new();
        for ext in brokers {
            let broker = match ext.open() {
                Ok(b) => b,
                Err(e) => {
                    let msg = format!("{}: not started ({e:#})", ext.label());
                    report = Some(match report {
                        Some(r) => format!("{r}  ·  {msg}"),
                        None => msg,
                    });
                    continue;
                }
            };
            // Accounts join when the broker discovers them (the watcher), each with its saved
            // guardrail progress (a lockout survives a restart) and the trader's settings.
            let mut core = TradingCore::new(broker);
            core.set_econ_schedule(Some(crate::econ_ui::schedule()));
            let mut guards_path = guards_dir
                .as_ref()
                .map(|d| d.join(format!("{}.guardrails.json", ext.name())));
            let saved = match guards_path.as_deref().map(persist::load_guards) {
                Some(Ok(Some(f))) => f.accounts,
                Some(Err(e)) => {
                    let path = guards_path.take().expect("loaded from it");
                    let aside =
                        path.with_extension(format!("unreadable-{}.json", lines_feed::now_utc().0));
                    let msg = match std::fs::rename(&path, &aside) {
                        Ok(()) => {
                            guards_path = Some(path);
                            format!(
                                "{}: guardrails file unreadable ({e:#}); moved to {}, settings apply",
                                ext.label(),
                                aside.display()
                            )
                        }
                        Err(re) => format!(
                            "{}: guardrails file unreadable ({e:#}) and couldn't be moved aside ({re}); guardrail progress is not saved this run",
                            ext.label()
                        ),
                    };
                    tracing::warn!("{msg}");
                    report = Some(match report {
                        Some(r) => format!("{r}  ·  {msg}"),
                        None => msg,
                    });
                    BTreeMap::new()
                }
                _ => BTreeMap::new(),
            };
            core.set_join_guardrails(setup.guardrails.clone(), saved);
            let ids = Arc::new(Mutex::new(VenueIds::new(venues.len())));
            // A venue's time is the wall's (in a replay its market data, if any, is no clock).
            let vclock = match clock {
                Clock::Market => Clock::Wall,
                c => c,
            };
            let service = match TradingService::start_venue(
                core,
                vclock,
                vec![Box::new(TaggedObserver {
                    ids: ids.clone(),
                    inner: Box::new(journal.observer()),
                    fills_only: ext.capabilities().external_fills,
                    joined: Default::default(),
                })],
                guards_path,
            ) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("{}: can't start its trading thread: {e}", ext.label());
                    continue;
                }
            };
            let vh = service.handle();
            crate::econ_ui::follow(vh.clone());
            let (vnotes, vnotes_rx) = mpsc::channel();
            let (vbarrier, vbarrier_rx) = mpsc::channel();
            spawn_pump(
                vh.subscribe(),
                vnotes_rx,
                vbarrier_rx,
                cache.clone(),
                Some(ids.clone()),
                // Triggers are paper only.
                None,
                None,
                copier_tx.clone(),
            );
            let source = ext.accounts();
            let status = Arc::new(RwLock::new(None));
            let contracts = Arc::new(RwLock::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let (look, looks) = mpsc::channel();
            spawn_watcher(
                venues.len(),
                source.clone(),
                (status.clone(), contracts.clone()),
                (vh.clone(), handle.clone()),
                accounts.clone(),
                cache.clone(),
                (!venue_marks).then(|| journal.clone()),
                (journal.clone(), !ext.reports_fees()),
                looks,
                stop.clone(),
            );
            venues.push(Venue {
                label: ext.label().to_owned(),
                short: ext.short_label().to_owned(),
                handle: vh,
                _service: Arc::new(service),
                source,
                status,
                data_source: ext.data_source().map(str::to_owned),
                contracts,
                ids,
                bridge: FeedBridge::new(registry.clone(), base.clone()),
                notes: vnotes,
                barrier: vbarrier,
                look,
                stop,
            });
        }
        let local_ids = Arc::new(AtomicU64::new(0));
        let advanced = Arc::new(std::sync::atomic::AtomicI64::new(i64::MIN));
        let router = Router {
            handle: handle.clone(),
            notes: notes.clone(),
            venues: venues
                .iter()
                .map(|v| RouteVenue {
                    handle: v.handle.clone(),
                    ids: v.ids.clone(),
                    notes: v.notes.clone(),
                    contracts: v.contracts.clone(),
                    status: v.status.clone(),
                })
                .collect(),
            accounts: accounts.clone(),
            cache: cache.clone(),
            local_ids: local_ids.clone(),
        };
        let copier = crate::copier_host::CopierHost::start(
            crate::copier_host::HostSetup {
                router,
                groups: groups_at_start,
                origins: origins_path,
                clock,
                advanced: advanced.clone(),
            },
            copier_tx,
            copier_rx,
        );
        if let Some(problem) = copier.problem() {
            report = Some(match report {
                Some(r) => format!("{r}  ·  {problem}"),
                None => problem,
            });
        }
        Trading {
            retired,
            bridge,
            handle,
            _service: Arc::new(service),
            accounts,
            venues,
            local_ids,
            venue_marks,
            cache,
            notes,
            barrier,
            report,
            start_armed: false,
            start_hotkeys: false,
            start_order_controls: false,
            start_account_menu: false,
            start_journal_tags: false,
            start_journal_what_if: false,
            start_drag_order: None,
            start_panel_menu: None,
            start_chain_ticket: None,
            start_editor: false,
            start_bracket_switch: false,
            settled: std::sync::atomic::AtomicBool::new(false),
            check_sessions,
            start_account: None,
            start_group: None,
            journal,
            source,
            reset_arm: Mutex::new(None),
            sanity_arm: Mutex::default(),
            shots_dir,
            shot_stores,
            clock: setup.clock,
            advanced,
            copier,
        }
    }

    /// Now, as the core sees it, for time left on screen (a cooldown): the wall clock live;
    /// in replays the market time plus the silence since (`ChartStore::market_clock`, as the
    /// core's market clock runs, also after the replay ends); with a manual clock
    /// (screenshots, tests) the newer of the frozen feed clock and the scripted time.
    pub fn now(&self, store: &ChartStore) -> Option<lines_core::UtcMillis> {
        use std::sync::atomic::Ordering;
        match self.clock {
            Clock::Wall => Some(lines_feed::now_utc()),
            Clock::Market => store.market_clock(),
            Clock::Manual => {
                let a = self.advanced.load(Ordering::Acquire);
                let f = store.feed_clock().map_or(i64::MIN, |t| t.0);
                (a.max(f) != i64::MIN).then(|| lines_core::UtcMillis(a.max(f)))
            }
        }
    }

    /// Advance a manual-clock core (scripts), remembering the time for [`Trading::now`].
    #[cfg(any(test, feature = "screenshot"))]
    fn advance_to(&self, t: lines_core::UtcMillis) {
        self.advanced
            .fetch_max(t.0, std::sync::atomic::Ordering::AcqRel);
        self.handle.advance_to(t);
    }

    pub fn try_global(cx: &App) -> Option<&Trading> {
        cx.try_global::<Trading>()
    }

    /// The latency HUD's order windows (roadmap 6b): read with `try_lock` only.
    pub fn order_latency(&self) -> &Arc<std::sync::Mutex<lines_trading::OrderLatency>> {
        self.handle.order_latency()
    }

    /// The paper core's handle (the strategy host submits through it).
    pub fn handle(&self) -> &TradingHandle {
        &self.handle
    }

    /// Every account: paper first, then each venue's (as discovered so far).
    pub fn accounts(&self) -> Vec<AccountInfo> {
        self.accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The account list itself (panes notice a removed paper account from it).
    pub(crate) fn account_list(&self) -> Arc<RwLock<Vec<AccountInfo>>> {
        self.accounts.clone()
    }

    /// Whether broker venues are configured.
    pub fn has_venues(&self) -> bool {
        !self.venues.is_empty()
    }

    /// A listed account's venue (`Some(None)`: paper), without copying the rest (render paths).
    pub fn venue_of(&self, id: &AccountId) -> Option<Option<usize>> {
        self.accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|a| &a.id == id)
            .map(|a| a.venue)
    }

    /// The account's core's clock, given the market's ([`Trading::now`]): a venue's core runs on
    /// the wall clock also in a replay.
    pub fn account_now(
        &self,
        id: &AccountId,
        market: Option<lines_core::UtcMillis>,
    ) -> Option<lines_core::UtcMillis> {
        match self.venue_of(id) {
            Some(Some(_)) if self.clock == Clock::Market => Some(lines_feed::now_utc()),
            _ => market,
        }
    }

    /// Whether the account is read-only (no copy: render paths call this). An account no one
    /// lists while brokers are configured is a broker account not connected yet: read-only.
    pub fn is_read_only(&self, id: &AccountId) -> bool {
        match self
            .accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|a| &a.id == id)
        {
            Some(a) => a.read_only.is_some(),
            None => !self.venues.is_empty(),
        }
    }

    /// Why the account is read-only, if it is (see [`Trading::is_read_only`]).
    pub fn read_only_reason(&self, id: &AccountId) -> Option<String> {
        match self.account(id) {
            Some(a) => a.read_only,
            None => (!self.venues.is_empty()).then(|| NOT_LISTED.to_owned()),
        }
    }

    /// Whether a pane restored on this account keeps it: a listed account, or (brokers
    /// configured) a broker account not listed yet, since brokers connect after start. It
    /// then shows as waiting and read-only until listed; the saved choice is never replaced.
    pub fn keeps_saved_account(&self, id: &AccountId) -> bool {
        // As `trade_bar::moved_to`: listed, or a broker account not listed yet (never a
        // removed paper account's id).
        self.account(id).is_some() || (!self.venues.is_empty() && !self.is_retired(id))
    }

    /// Whether the id is a removed paper account's.
    pub fn is_retired(&self, id: &AccountId) -> bool {
        self.retired
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
    }

    /// The removed paper accounts' ids (panes notice one from it).
    pub(crate) fn retired_list(&self) -> Retired {
        self.retired.clone()
    }

    pub fn account(&self, id: &AccountId) -> Option<AccountInfo> {
        self.accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|a| &a.id == id)
            .cloned()
    }

    /// A venue's warning ([`VenueStatus::warning`]), as the watcher last read it.
    pub fn venue_warning(&self, venue: usize) -> Option<String> {
        let v = self.venues.get(venue)?;
        v.status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|s| s.warning.clone())
    }

    /// A venue's short name (the account list's section headers).
    pub fn venue_short(&self, venue: usize) -> Option<String> {
        self.venues.get(venue).map(|v| v.short.clone())
    }

    /// A venue's name and connection state (for the account chip).
    pub fn venue_status(&self, venue: usize) -> Option<(String, Option<VenueStatus>)> {
        let v = self.venues.get(venue)?;
        let status = v.status.read().unwrap_or_else(|e| e.into_inner()).clone();
        Some((v.label.clone(), status))
    }

    /// A venue's own data source (`BrokerExtension::data_source`; `None`: it has none).
    pub fn venue_source(&self, venue: usize) -> Option<&str> {
        self.venues.get(venue)?.data_source.as_deref()
    }

    /// Whether a new order on `contract` agrees with the account's venue's own definition of
    /// it (decision 0024, generalized by 0042 §3). Paper accounts, and a contract the venue
    /// hasn't defined yet, always do.
    pub fn alignment(
        &self,
        account: &AccountId,
        contract: ContractKey,
    ) -> Result<(), &'static str> {
        let Some(v) = self
            .account(account)
            .and_then(|a| a.venue)
            .and_then(|v| self.venues.get(v))
        else {
            return Ok(());
        };
        let defs = v.contracts.read().unwrap_or_else(|e| e.into_inner());
        if defs.is_empty() {
            return Ok(());
        }
        let Some(p) = lines_feed::catalog::get(contract.product) else {
            return Ok(());
        };
        crate::cross_source::check_contract(&defs, contract, p.symbol, p.price.scale)
    }

    /// Why a venue account's command waits or is refused before it is sent: a new order on a
    /// contract the venue defines otherwise (DENIED), or, from a pane on another source
    /// (`check`), a price far from the broker's last one asking for its second press
    /// (CONFIRM). Flatten, Cancel all and cancels are never held here.
    fn held(
        &self,
        cmd: &TradeCommand,
        info: &AccountInfo,
        check: Option<PaneCheck>,
    ) -> Option<(FlashKind, String)> {
        info.venue?;
        let opens = match cmd {
            TradeCommand::PlaceOrder(o) | TradeCommand::PlaceExit(o) => Some(o.contract),
            TradeCommand::PlaceBracket(b) => Some(b.entry.contract),
            TradeCommand::Reverse { contract, .. } => Some(*contract),
            TradeCommand::ArmTrigger(t) => Some(t.contract),
            // A larger size is more exposure, like a new order.
            TradeCommand::ModifyOrder {
                order,
                qty: Some(q),
                ..
            } => self
                .cache
                .read()
                .order(*order)
                .filter(|o| q.0 > o.qty.0)
                .map(|o| o.contract),
            _ => None,
        };
        if let Some(c) = opens
            && let Err(why) = self.alignment(&info.id, c)
        {
            return Some((FlashKind::Denied, why.to_owned()));
        }
        let check = check.filter(|c| c.cross_source && c.max_ticks > 0)?;
        // Every price the order carries (a stop-limit's trigger and its limit both).
        let (contract, prices, order) = match cmd {
            TradeCommand::PlaceOrder(o) | TradeCommand::PlaceExit(o) => {
                (o.contract, both_prices(&o.kind), None)
            }
            TradeCommand::PlaceBracket(b) => (b.entry.contract, both_prices(&b.entry.kind), None),
            TradeCommand::ModifyOrder {
                order,
                price: Some(p),
                ..
            } => (
                self.cache.read().order(*order)?.contract,
                [Some(*p), None],
                Some(*order),
            ),
            _ => return None,
        };
        if matches!(contract.delivery, lines_core::Delivery::Option(_)) {
            return None;
        }
        let tick = lines_feed::catalog::get(contract.product)?.price.tick;
        let reference = {
            let c = self.cache.read();
            let fill = c
                .fills()
                .filter(|f| f.account == info.id && f.contract == contract)
                .last()
                .map(|f| f.price);
            crate::cross_source::reference_price(
                fill,
                // Only what the broker has acknowledged: never an order Lines sent from the
                // other source's prices that the broker hasn't spoken of yet.
                c.all_open_orders()
                    .filter(|o| o.account == info.id && o.contract == contract)
                    .filter(|o| {
                        matches!(
                            o.state,
                            lines_trading::OrderState::Working
                                | lines_trading::OrderState::PartiallyFilled
                        )
                    })
                    .map(|o| (o.id, first_price(&o.kind))),
            )
        }?;
        let ticks = prices
            .into_iter()
            .flatten()
            .map(|p| crate::cross_source::ticks_away(p, reference, tick))
            .max()?;
        if ticks <= u64::from(check.max_ticks) {
            return None;
        }
        let sent = self
            .sanity_arm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .press(cmd.clone(), Instant::now());
        (!sent).then(|| {
            (
                FlashKind::Confirm,
                crate::cross_source::sanity_message(ticks, order.is_some()),
            )
        })
    }

    /// How the paper core reads time (a replay's market clock, the wall clock live).
    pub fn clock(&self) -> Clock {
        self.clock
    }

    /// The account a new pane trades on.
    pub fn default_account(&self) -> Option<AccountId> {
        let all = self.accounts();
        self.start_account
            .clone()
            .filter(|a| all.iter().any(|x| &x.id == a))
            .or_else(|| all.first().map(|a| a.id.clone()))
    }

    /// The account after `id` (wrapping), for the selector's hotkey.
    pub fn next_account(&self, id: Option<&AccountId>) -> Option<AccountId> {
        let all = self.accounts();
        let i = id.and_then(|id| all.iter().position(|a| &a.id == id));
        let next = i.map_or(0, |i| (i + 1) % all.len().max(1));
        all.get(next).map(|a| a.id.clone())
    }

    /// Paper fills see the pane's own feed (once per feed). With a live source each venue's core
    /// sees it too, to mark its positions (its broker gets the data but needs none); a replay's
    /// or the mock's prices never mark a real venue's positions.
    pub fn follow(&self, store: &Arc<ChartStore>) {
        crate::journal_shots::remember(&self.shot_stores, store);
        self.bridge.follow_store(store, &self.handle);
        if self.venue_marks {
            for v in &self.venues {
                v.bridge.follow_store(store, &v.handle);
            }
        }
    }

    /// Wait until everything sent so far is handled by the core and in the cache. Each venue's
    /// watcher first looks at its accounts and rebuilds at once if they changed (not waiting
    /// for `VENUE_REBUILD`). Blocks: screenshots and tests only, never the UI's trading path.
    #[cfg(any(test, feature = "screenshot"))]
    pub fn settle(&self) {
        // Each venue's watcher looks at its accounts now: the list and the rebuild it sends
        // match the venue's state as of this call (synced below).
        for v in &self.venues {
            let (tx, rx) = mpsc::channel();
            if v.look.send(tx).is_ok()
                && let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(10))
            {
                tracing::warn!("{}: its account watcher didn't answer within 10 s", v.label);
            }
        }
        let pumps = || {
            self.handle.sync();
            let (tx, rx) = mpsc::channel();
            if self.barrier.send(tx).is_ok() {
                let _ = rx.recv_timeout(Duration::from_secs(10));
            }
            for v in &self.venues {
                v.handle.sync();
                let (tx, rx) = mpsc::channel();
                if v.barrier.send(tx).is_ok() {
                    let _ = rx.recv_timeout(Duration::from_secs(10));
                }
            }
        };
        pumps();
        // The copier saw those events; what it sent reaches the cores and the cache, a few
        // rounds (a copy's answer can make another).
        for _ in 0..3 {
            self.copier.sync();
            pumps();
        }
        self.copier.sync();
        // The journal applied every event the core sent before the sync above.
        self.journal.sync();
        self.settled
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Screenshots: a DENIED refusal on `account` and `contract` at `price`, as a broker's
    /// refusal before sending reads (`--dom-flash`).
    #[cfg(feature = "screenshot")]
    pub fn screenshot_deny(
        &self,
        account: AccountId,
        contract: ContractKey,
        price: Price,
        message: String,
    ) {
        self.cache.read().flashes.push_back(Flash {
            kind: FlashKind::Denied,
            account: account.clone(),
            contract: Some(contract),
            price: Some(price),
            message,
            at: Instant::now(),
        });
        self.cache.bump(Some(&account));
    }

    /// Wait (bounded, 5 s) until every venue's accounts are listed and its core has rebuilt
    /// from the broker. Blocks: screenshots only.
    #[cfg(feature = "screenshot")]
    pub fn wait_for_venues(&self) {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let listed = self.accounts();
            let all = self.venues.iter().all(|v| {
                v.source
                    .accounts()
                    .iter()
                    .all(|a| listed.iter().any(|l| l.id == a.id))
            });
            if all {
                // The join's rebuild (the watcher looks now), then its events in the cache.
                self.settle();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A press of Reset paper account for `account` (`journal`: its journal too). The first
    /// arms it and returns its confirmation (`Ok(Some)`); a second within
    /// `paper_reset::CONFIRM` sends it (`Ok(None)`): the core flattens and cancels first, then
    /// resets. A broker account is refused (`Err`), never armed.
    pub fn press_reset(
        &self,
        account: &AccountId,
        journal: bool,
        source: Source,
    ) -> Result<Option<String>, String> {
        self.press_reset_at(account, journal, source, Instant::now())
    }

    /// [`Trading::press_reset`] at a given time (tests and scripts: no sleeps).
    pub fn press_reset_at(
        &self,
        account: &AccountId,
        journal: bool,
        source: Source,
        now: Instant,
    ) -> Result<Option<String>, String> {
        use crate::paper_reset::{self, Press};
        let Some(info) = self.account(account) else {
            return Err("no account".into());
        };
        if !info.paper {
            return Err(paper_reset::broker_refusal(&info.name));
        }
        let press = {
            let mut arm = self.reset_arm.lock().unwrap_or_else(|e| e.into_inner());
            paper_reset::press(&mut arm, account, journal, now, || {
                paper_reset::confirm_text(&info.name, &self.source, info.start_balance, journal)
            })
        };
        match press {
            Press::Confirm(text) => Ok(Some(text)),
            Press::Go => {
                // The core keeps the last one asked: a plain reset keeps the journal even if
                // one that clears it was sent before it.
                self.submit(
                    source,
                    Instant::now(),
                    TradeCommand::ResetPaper {
                        account: account.clone(),
                        clear_journal: journal,
                    },
                );
                Ok(None)
            }
        }
    }

    /// Whether this reset's first press is waiting for its second.
    pub fn reset_armed(&self, account: &AccountId, journal: bool) -> bool {
        let arm = self.reset_arm.lock().unwrap_or_else(|e| e.into_inner());
        crate::paper_reset::armed(&arm, account, journal, Instant::now())
    }

    /// Send a command; returns at once. `issued`: the input event's time (the click).
    ///
    /// A command on a read-only account is refused here and never sent (DENIED, with the
    /// account's reason): orders, modifies, cancels, and Flatten and Cancel All too. A venue
    /// account's new order on a contract the venue defines otherwise is refused too.
    pub fn submit(&self, source: Source, issued: Instant, cmd: TradeCommand) -> CommandId {
        self.submit_checked(source, issued, cmd, None).0
    }

    /// [`Trading::submit`] from a pane: `check` says whether its account trades on prices from
    /// another source, for price sanity (`Trading::held`).
    pub fn submit_checked(
        &self,
        source: Source,
        issued: Instant,
        cmd: TradeCommand,
        check: Option<PaneCheck>,
    ) -> (CommandId, SubmitOutcome) {
        // A group with members beyond the paper core: split by venue.
        if let Some(res) = self.submit_group(source, issued, &cmd, check) {
            return res;
        }
        // Strategy controls name an instance, not an account: the paper core's (decision 0025).
        let Some(note) = note_for(&cmd) else {
            return (
                self.handle.submit_at(source, issued, cmd),
                SubmitOutcome::Sent,
            );
        };
        let info = self.account(&note.account);
        let reason = match &info {
            Some(a) => a.read_only.clone(),
            None => (!self.venues.is_empty()).then(|| NOT_LISTED.to_owned()),
        };
        if let Some(reason) = reason {
            let id = self.local_id();
            let account = note.account.clone();
            self.cache
                .read()
                .deny(id, note, reason.clone(), Instant::now());
            self.cache.bump(Some(&account));
            return (id, SubmitOutcome::Denied(reason));
        }
        if let Some((kind, why)) = info.as_ref().and_then(|a| self.held(&cmd, a, check)) {
            let id = self.local_id();
            let account = note.account.clone();
            self.cache
                .read()
                .deny_as(kind, id, note, why.clone(), Instant::now());
            self.cache.bump(Some(&account));
            let outcome = match kind {
                FlashKind::Confirm => SubmitOutcome::Confirm(why),
                _ => SubmitOutcome::Denied(why),
            };
            return (id, outcome);
        }
        // Anything else sent: a price-sanity question still waiting no longer applies.
        self.clear_sanity();
        // The pump pairs the note with the answer whichever arrives first.
        if let Some(v) = info.and_then(|a| a.venue).and_then(|v| self.venues.get(v)) {
            let (cmd, tag) = {
                let ids = v.ids.lock().unwrap_or_else(|e| e.into_inner());
                (ids.to_local(cmd), ids.tag)
            };
            let id = v.handle.submit_at(source, issued, cmd);
            let _ = v.notes.send((id, note));
            return (venue_command(tag, id), SubmitOutcome::Sent);
        }
        let id = self.handle.submit_at(source, issued, cmd);
        let _ = self.notes.send((id, note));
        (id, SubmitOutcome::Sent)
    }

    /// An id for a command refused (or split) here, never one a core hands out: from the top
    /// of the range, the same counter for every such id so none is given twice.
    fn local_id(&self) -> CommandId {
        CommandId(u64::MAX - self.local_ids.fetch_add(1, Ordering::Relaxed))
    }

    /// Whether any group has a copy leader (scripts settle the copier before an ack).
    #[cfg(any(test, feature = "screenshot"))]
    fn copying(&self) -> bool {
        self.cache
            .read()
            .groups()
            .iter()
            .any(|g| g.copy_leader().is_some())
    }

    /// The trade copier's thread (follower states, drift, Pause, Resume and Match leader).
    pub fn copier(&self) -> &crate::copier_host::CopierHost {
        &self.copier
    }

    /// Whether `account` follows a copy group's leader (the COPY badge): from the copier's
    /// snapshot, so a paint never waits on the cache.
    pub fn is_follower(&self, account: &AccountId) -> bool {
        self.copier()
            .snapshot()
            .followers
            .keys()
            .any(|(_, f)| f == account)
    }

    /// A group Place, Cancel All or Flatten whose group has a member that isn't a paper
    /// account (a venue's, listed or not): split by venue (docs/briefs/copier.md B1). Each
    /// core gets its own members' part; a member refused here (read-only, not listed, misaligned,
    /// or a size that isn't whole) never reaches one. The parts' answers merge into one under the
    /// id returned (`group_fanout`). `None`: not such a command, sent as before (a paper-only
    /// group, or one the cache doesn't know: the paper core answers).
    fn submit_group(
        &self,
        source: Source,
        issued: Instant,
        cmd: &TradeCommand,
        check: Option<PaneCheck>,
    ) -> Option<(CommandId, SubmitOutcome)> {
        enum Act<'a> {
            Place(&'a lines_trading::GroupOrder),
            CancelAll(Option<ContractKey>),
            Flatten(Option<ContractKey>),
        }
        let (name, act, seen) = match cmd {
            TradeCommand::GroupPlace {
                group,
                order,
                members,
            } => (group, Act::Place(order), members.as_slice()),
            TradeCommand::GroupCancelAll { group, contract } => {
                (group, Act::CancelAll(*contract), &[][..])
            }
            TradeCommand::GroupFlatten { group, contract } => {
                (group, Act::Flatten(*contract), &[][..])
            }
            _ => return None,
        };
        // Held from the group's lookup until the parts are sent (lock order: cache, then
        // accounts), so the members split are the group's as sent and no part's answer is
        // applied before its run is known (the pumps take this lock for every event).
        let mut s = self.cache.read();
        let g = s
            .groups()
            .iter()
            .find(|g| lines_trading::group::same_name(&g.name, name))
            .cloned()?;
        let listed = self.accounts();
        let info = |m: &AccountId| listed.iter().find(|a| &a.id == m);
        if g.members
            .iter()
            .all(|m| info(m).is_some_and(|a| a.venue.is_none()))
        {
            return None;
        }
        // Sent for the members the sender saw: the group's now, or nothing.
        let same = seen.len() == g.members.len() && seen.iter().all(|m| g.members.contains(m));
        if !seen.is_empty() && !same {
            let id = self.local_id();
            s.refuse(
                id,
                Reject::new(
                    RejectCode::Invalid,
                    format!("{}'s members changed: check them and send again", g.name),
                ),
            );
            drop(s);
            self.cache.bump(None);
            return Some((id, SubmitOutcome::Sent));
        }
        // Each member: refused here, or its core's (`None`: paper) with its size.
        /// A member's core (`None`: paper) and size, or why it is refused here.
        type Decided = Result<(Option<usize>, Qty), Reject>;
        let mut decided: Vec<(AccountId, Decided)> = Vec::new();
        for m in &g.members {
            let a = info(m);
            let why = match a {
                None => Some(NOT_LISTED.to_owned()),
                Some(a) => a.read_only.clone().or_else(|| {
                    a.venue
                        .filter(|v| self.venues.get(*v).is_none())
                        .map(|_| NOT_LISTED.to_owned())
                }),
            };
            let d = match (why, a) {
                (Some(why), _) => Err(Reject::new(RejectCode::Invalid, why)),
                (None, Some(a)) => match &act {
                    Act::Place(o) => self
                        .alignment(m, o.contract())
                        .map_err(|w| Reject::new(RejectCode::Invalid, w.to_owned()))
                        .and_then(|()| {
                            lines_trading::group::sized(o.qty(), g.size_of(m)).map(|q| (a.venue, q))
                        }),
                    _ => Ok((a.venue, Qty(0))),
                },
                (None, None) => unreachable!("an unlisted member has a reason"),
            };
            decided.push((m.clone(), d));
        }
        if let Act::Place(o) = &act
            && let Some(chk) = check.filter(|c| c.cross_source && c.max_ticks > 0)
        {
            let contract = o.contract();
            if !matches!(contract.delivery, lines_core::Delivery::Option(_))
                && let Some(prod) = lines_feed::catalog::get(contract.product)
            {
                let prices = match o {
                    lines_trading::GroupOrder::Order(s) => both_prices(&s.kind),
                    lines_trading::GroupOrder::Bracket(b) => both_prices(&b.entry.kind),
                };
                let far = decided
                    .iter()
                    .filter(|(_, d)| matches!(d, Ok((Some(_), _))))
                    .find_map(|(m, _)| {
                        let fill = s
                            .fills()
                            .filter(|f| &f.account == m && f.contract == contract)
                            .last()
                            .map(|f| f.price);
                        let reference = crate::cross_source::reference_price(
                            fill,
                            s.all_open_orders()
                                .filter(|ord| &ord.account == m && ord.contract == contract)
                                .filter(|ord| {
                                    matches!(
                                        ord.state,
                                        lines_trading::OrderState::Working
                                            | lines_trading::OrderState::PartiallyFilled
                                    )
                                })
                                .map(|ord| (ord.id, first_price(&ord.kind))),
                        )?;
                        let ticks = prices
                            .into_iter()
                            .flatten()
                            .map(|p| crate::cross_source::ticks_away(p, reference, prod.price.tick))
                            .max()?;
                        (ticks > u64::from(chk.max_ticks)).then(|| (m.clone(), ticks))
                    });
                if let Some((member, ticks)) = far {
                    let sent = self
                        .sanity_arm
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .press(cmd.clone(), Instant::now());
                    if !sent {
                        let id = self.local_id();
                        let why = crate::cross_source::sanity_message(ticks, false);
                        let note = Note {
                            account: member.clone(),
                            contract: Some(contract),
                            price: prices.into_iter().flatten().next(),
                            silent: false,
                            move_bracket: false,
                        };
                        s.deny_as(FlashKind::Confirm, id, note, why.clone(), Instant::now());
                        drop(s);
                        self.cache.bump(Some(&member));
                        return Some((id, SubmitOutcome::Confirm(why)));
                    }
                }
            }
        }
        self.clear_sanity();
        let origin = self.local_id();
        // One part per core, its members in the group's order.
        let mut cores: Vec<Option<usize>> = Vec::new();
        for (_, d) in &decided {
            if let Ok((v, _)) = d
                && !cores.contains(v)
            {
                cores.push(*v);
            }
        }
        let mut parts: Vec<(Option<usize>, CommandId)> = Vec::new();
        for core in &cores {
            let here = decided.iter().filter_map(|(m, d)| match d {
                Ok((v, q)) if v == core => Some((m.clone(), *q)),
                _ => None,
            });
            let part = match &act {
                Act::Place(o) => TradeCommand::GroupPlaceMembers {
                    origin,
                    group: g.name.clone(),
                    order: (*o).clone(),
                    members: here
                        .map(|(account, qty)| lines_trading::MemberOrder {
                            account,
                            contract: o.contract(),
                            qty,
                        })
                        .collect(),
                },
                Act::CancelAll(contract) => TradeCommand::GroupCancelMembers {
                    origin,
                    group: g.name.clone(),
                    contract: *contract,
                    members: here.map(|(m, _)| m).collect(),
                },
                Act::Flatten(contract) => TradeCommand::GroupFlattenMembers {
                    origin,
                    group: g.name.clone(),
                    contract: *contract,
                    members: here.map(|(m, _)| m).collect(),
                },
            };
            let id = match core.and_then(|v| self.venues.get(v)) {
                Some(v) => {
                    let (part, tag) = {
                        let ids = v.ids.lock().unwrap_or_else(|e| e.into_inner());
                        (ids.to_local(part), ids.tag)
                    };
                    venue_command(tag, v.handle.submit_at(source, issued, part))
                }
                None => self.handle.submit_at(source, issued, part),
            };
            parts.push((*core, id));
        }
        let members = decided
            .into_iter()
            .map(|(m, d)| {
                let slot = match d {
                    Ok((v, _)) => group_fanout::Slot::Part(
                        parts.iter().find(|(c, _)| *c == v).expect("sent").1,
                    ),
                    Err(r) => group_fanout::Slot::App(lines_trading::group::MemberResult::new(
                        m.clone(),
                        self.local_id(),
                        Err(r),
                    )),
                };
                (m, slot)
            })
            .collect();
        let now = Instant::now();
        let answered = s.fanout.start(
            origin,
            g.name.clone(),
            source,
            members,
            parts.into_iter().map(|(_, id)| id).collect(),
            now,
        );
        for e in answered {
            s.apply(e, now);
        }
        drop(s);
        self.cache.bump(None);
        Some((origin, SubmitOutcome::Sent))
    }

    /// A price-sanity question waiting for its second press is dropped (Esc, or another
    /// command sent): the next press of that order asks again.
    pub fn clear_sanity(&self) {
        self.sanity_arm
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// What became of a command [`Trading::submit_checked`] took: sent (to a core; its answer
/// comes later), held for a second press (CONFIRM, price sanity) or refused before it was sent
/// (DENIED: a read-only account, a misaligned contract). Each with its words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Sent,
    Confirm(String),
    Denied(String),
}

impl SubmitOutcome {
    /// Held or refused: its flash word (`FlashKind::label`) and reason. `None`: sent.
    pub fn held(&self) -> Option<(&'static str, &str)> {
        match self {
            SubmitOutcome::Sent => None,
            SubmitOutcome::Confirm(why) => Some((FlashKind::Confirm.label(), why)),
            SubmitOutcome::Denied(why) => Some((FlashKind::Denied.label(), why)),
        }
    }

    /// The words a pane showing only its own flash (the chart) shows: "CONFIRM: why".
    pub fn flash_text(&self) -> Option<String> {
        self.held().map(|(word, why)| format!("{word}: {why}"))
    }
}

/// What a pane's order brings to [`Trading::submit_checked`]: whether its account trades on
/// prices from another source than its broker's own, and price sanity's ticks (0: off).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneCheck {
    pub cross_source: bool,
    pub max_ticks: u32,
}

/// The note for a command: its account, contract and price (`None`: strategy controls, which
/// name an instance and show in the strategy panel, decision 0025). It routes the command to
/// its account's core and refuses it on a read-only account.
fn note_for(cmd: &TradeCommand) -> Option<Note> {
    let (account, contract, price) = match cmd {
        TradeCommand::PlaceOrder(o) | TradeCommand::PlaceExit(o) => {
            (o.account.clone(), Some(o.contract), first_price(&o.kind))
        }
        TradeCommand::PlaceBracket(b) => (
            b.entry.account.clone(),
            Some(b.entry.contract),
            first_price(&b.entry.kind),
        ),
        TradeCommand::ModifyOrder { account, price, .. } => (account.clone(), None, *price),
        TradeCommand::CancelOrder { account, .. } => (account.clone(), None, None),
        TradeCommand::CancelAll { account, contract }
        | TradeCommand::Flatten { account, contract } => (account.clone(), *contract, None),
        TradeCommand::ResetPaper { account, .. } => (account.clone(), None, None),
        TradeCommand::SetGuardrails { account, .. }
        | TradeCommand::SetRules { account, .. }
        | TradeCommand::SetMaxOrderQty { account, .. } => (account.clone(), None, None),
        TradeCommand::ArmTrigger(t) => (t.account.clone(), Some(t.contract), None),
        TradeCommand::Reverse {
            account, contract, ..
        } => (account.clone(), Some(*contract), None),
        TradeCommand::CancelTrigger {
            account, contract, ..
        } => (account.clone(), Some(*contract), None),
        TradeCommand::MoveTrigger {
            account, contract, ..
        } => (account.clone(), Some(*contract), None),
        TradeCommand::SetBracketMode {
            account, contract, ..
        } => {
            return Some(Note {
                account: account.clone(),
                contract: Some(*contract),
                price: None,
                silent: true,
                move_bracket: false,
            });
        }
        TradeCommand::AddStrategy(_)
        | TradeCommand::RemoveStrategy { .. }
        | TradeCommand::ArmStrategy { .. }
        | TradeCommand::PauseStrategy { .. }
        | TradeCommand::StopStrategies { .. } => return None,
        // Group commands name no one account: the paper core keeps the groups, and a group
        // spanning venues was split before this (`Trading::submit_group`). So do paper
        // accounts added or removed; Settings shows their answers itself.
        TradeCommand::AddPaperAccount { .. } | TradeCommand::RemovePaperAccount { .. } => {
            return None;
        }
        TradeCommand::GroupPlace { .. }
        | TradeCommand::CreateGroup { .. }
        | TradeCommand::RenameGroup { .. }
        | TradeCommand::DeleteGroup { .. }
        | TradeCommand::SetGroupMembers { .. }
        | TradeCommand::SetCopy { .. }
        | TradeCommand::GroupCancelAll { .. }
        | TradeCommand::GroupFlatten { .. }
        | TradeCommand::GroupPlaceMembers { .. }
        | TradeCommand::GroupCancelMembers { .. }
        | TradeCommand::GroupFlattenMembers { .. }
        | TradeCommand::StopAgent { .. }
        | TradeCommand::SetAgentLimits { .. }
        | TradeCommand::ResumeAgent { .. } => return None,
    };
    Some(Note {
        account,
        contract,
        price,
        silent: false,
        move_bracket: matches!(
            cmd,
            TradeCommand::ModifyOrder {
                move_bracket: true,
                ..
            }
        ),
    })
}

fn first_price(k: &OrderKind) -> Option<Price> {
    k.prices().next()
}

/// Every price of an order: a stop-limit's trigger and limit, a limit's or stop's one.
fn both_prices(k: &OrderKind) -> [Option<Price>; 2] {
    let mut p = k.prices();
    [p.next(), p.next()]
}

/// The journal from its file (if any): its trades and edits, and a writer appending to it.
/// A file this build can't read is left alone and not written this run (reported). Only a
/// journal being saved takes trade snapshots, in `shots/` beside its file, from `stores`' bars.
/// Where trade snapshots and later measurements find data no pane shows: the source's local
/// store, and (a live source only) a short-lived feed of the contract on it.
fn shot_fetch(registry: &FeedRegistry, base: &FeedConfig) -> crate::journal_shots::Fetch {
    // A replay's or the mock's prices are never a broker's market (nor "now").
    let live = !matches!(
        base.source,
        lines_feed::Source::Replay { .. } | lines_feed::Source::CqgMock(_)
    );
    crate::journal_shots::Fetch {
        store: base
            .store
            .as_ref()
            .map(|s| (s.root.clone(), s.source.clone())),
        feed: live.then(|| (registry.clone(), base.clone())),
    }
}

fn open_journal(
    file: Option<&(PathBuf, String)>,
    stores: &crate::journal_shots::Stores,
    kinds: &crate::journal_shots::Kinds,
    fetch: crate::journal_shots::Fetch,
) -> (Arc<JournalShared>, Option<String>) {
    use lines_trading::journal::store::{self, JournalWriter};
    let Some((path, source)) = file else {
        return (JournalShared::start(Journal::new(), None), None);
    };
    match store::read(path) {
        Ok(loaded) => {
            let mut report = loaded
                .as_ref()
                .filter(|l| l.skipped > 0)
                .map(|l| format!("journal: skipped {} unreadable lines", l.skipped));
            let writer = match JournalWriter::open(path.clone(), source, loaded.as_ref()) {
                Ok(w) => Some(w),
                Err(e) => {
                    report = Some(format!(
                        "journal {} can't be written ({e:#}); not saved this run",
                        path.display()
                    ));
                    None
                }
            };
            let journal = Journal::from_records(loaded.map(|l| l.records).unwrap_or_default());
            let shots = path.parent().filter(|_| writer.is_some()).and_then(|d| {
                crate::journal_shots::spawn(stores.clone(), kinds.clone(), d.join("shots"), fetch)
            });
            (
                JournalShared::start_with_shots(journal, writer, shots),
                report,
            )
        }
        Err(e) => (
            JournalShared::start(Journal::new(), None),
            Some(format!(
                "journal {} not read ({e:#}); left as it is, not saved this run",
                path.display()
            )),
        ),
    }
}

/// Move a damaged paper file aside (never overwrite it) and say so.
fn set_aside(path: &Path, e: &anyhow::Error) -> String {
    let ms = lines_feed::now_utc().0;
    let aside = path.with_extension(format!("unreadable-{ms}.json"));
    match std::fs::rename(path, &aside) {
        Ok(()) => format!(
            "paper trading file unreadable ({e:#}); moved to {} and started fresh",
            aside.display()
        ),
        Err(re) => format!(
            "paper trading file unreadable ({e:#}) and couldn't be moved aside ({re}); paper state is not saved this run"
        ),
    }
}

/// Ids of removed paper accounts (the paper core's, restored from its file and followed from
/// `Event::AccountRemoved`): a pane never keeps one, venues or not.
pub type Retired = Arc<RwLock<HashSet<AccountId>>>;

/// The app's account list after a paper account was added or removed (the paper core's
/// `Event::AccountAdded` / `AccountRemoved`). A new one is listed among the paper accounts in
/// id order (as after a restart), before any venue's.
fn paper_account_listed(
    list: &RwLock<Vec<AccountInfo>>,
    retired: &RwLock<HashSet<AccountId>>,
    e: &Event,
) {
    if !matches!(e, Event::AccountAdded { .. } | Event::AccountRemoved { .. }) {
        return;
    }
    let mut l = list.write().unwrap_or_else(|e| e.into_inner());
    match e {
        Event::AccountAdded { config: c } => {
            if l.iter().any(|a| a.id == c.id) {
                return;
            }
            // In id order among the paper accounts, as the core lists them after a restart.
            let at = l
                .iter()
                .take_while(|a| a.venue.is_none() && a.id < c.id)
                .count();
            l.insert(at, paper_info(c));
        }
        Event::AccountRemoved { account } => {
            retired
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(account.clone());
            l.retain(|a| a.venue.is_some() || &a.id != account);
        }
        _ => return,
    }
    drop(l);
    ACCOUNTS_EPOCH.fetch_add(1, Ordering::AcqRel);
}

/// A paper account as the UI lists it.
fn paper_info(c: &AccountConfig) -> AccountInfo {
    AccountInfo {
        option_guard: c.limits.option_guard.clone().unwrap_or_default(),
        start_balance: Some(c.starting_balance),
        ..AccountInfo::paper(c.id.clone(), c.name.clone(), c.rules.clone())
    }
}

/// The pump: core events → cache, then the touched accounts' revisions.
#[allow(clippy::too_many_arguments)]
fn spawn_pump(
    events: Receiver<Event>,
    notes: Receiver<(CommandId, Note)>,
    barriers: Receiver<Sender<()>>,
    cache: Arc<TradeCache>,
    ids: Option<Arc<Mutex<VenueIds>>>,
    trigger_feeds: Option<(FeedBridge, TradingHandle)>,
    paper_accounts: Option<(Arc<RwLock<Vec<AccountInfo>>>, Retired)>,
    copier: Sender<crate::copier_host::Msg>,
) {
    let paper = ids.is_none();
    // A venue's ids, translated into the shared cache's.
    let tag = ids
        .as_ref()
        .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).tag);
    let note_in = move |(id, n): (CommandId, Note)| match tag {
        Some(tag) => (venue_command(tag, id), n),
        None => (id, n),
    };
    let event_in = move |e: Event| {
        // A paper account added or removed: the account list follows, before the event
        // reaches the cache (a pane may pick it as soon as it is listed).
        if let Some((list, retired)) = &paper_accounts {
            paper_account_listed(list, retired, &e);
        }
        let e = match &ids {
            Some(m) => m.lock().unwrap_or_else(|e| e.into_inner()).event(e),
            None => e,
        };
        // The copier sees every core's events in the shared ids, as the cache does.
        if crate::copier_host::wants(&e) {
            let _ = copier.send(crate::copier_host::Msg::Event(Box::new(e.clone()), paper));
        }
        e
    };
    let spawned = std::thread::Builder::new()
        .name("lines-trading-ui".into())
        .spawn(move || {
            // A trigger's underlying keeps its feed from the moment one is alive until the last
            // one ends, so a Stop fires with no pane open. A restored one arrives here too.
            // Only when an event came, or to try again for one with no feed (a source that
            // wasn't ready), every few seconds.
            let mut wanted = std::collections::BTreeSet::new();
            let mut retry_at: Option<Instant> = None;
            let mut hold_feeds = |touched: &mut Vec<Option<AccountId>>| {
                let Some((bridge, handle)) = &trigger_feeds else {
                    return;
                };
                let retry = retry_at.is_some_and(|at| Instant::now() >= at);
                if touched.is_empty() && !retry {
                    return;
                }
                let now_wanted = cache.read().trigger_products();
                if now_wanted != wanted || retry {
                    let missing = bridge.hold_underlyings(&now_wanted, handle);
                    retry_at =
                        (!missing.is_empty()).then(|| Instant::now() + Duration::from_secs(5));
                    cache.read().trigger_feeds_missing = missing;
                    wanted = now_wanted;
                    if !touched.contains(&None) {
                        touched.push(None);
                    }
                }
            };
            loop {
                let first = match events.recv_timeout(Duration::from_millis(20)) {
                    Ok(e) => Some(e),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let now = Instant::now();
                let mut touched: Vec<Option<AccountId>> = Vec::new();
                {
                    let mut s = cache.read();
                    while let Ok((id, n)) = notes.try_recv().map(note_in) {
                        if s.note(id, n, now) {
                            touched.push(None);
                        }
                    }
                    let before = s.flashes.len();
                    s.prune(now);
                    if s.flashes.len() != before {
                        touched.push(None);
                    }
                    // A split group command whose venue went quiet answers as pending.
                    if s.expire_groups(now) && !touched.contains(&None) {
                        touched.push(None);
                    }
                    let mut next = first;
                    while let Some(e) = next {
                        let a = s.apply(event_in(e), now);
                        if !touched.contains(&a) {
                            touched.push(a);
                        }
                        next = events.try_recv().ok();
                    }
                }
                hold_feeds(&mut touched);
                for a in &touched {
                    cache.bump(a.as_ref());
                }
                // A barrier was sent after the events it waits for: drain once more, then
                // answer.
                let waiting: Vec<Sender<()>> = barriers.try_iter().collect();
                if !waiting.is_empty() {
                    let now = Instant::now();
                    let mut touched: Vec<Option<AccountId>> = Vec::new();
                    {
                        let mut s = cache.read();
                        while let Ok((id, n)) = notes.try_recv().map(note_in) {
                            if s.note(id, n, now) {
                                touched.push(None);
                            }
                        }
                        while let Ok(e) = events.try_recv() {
                            let a = s.apply(event_in(e), now);
                            if !touched.contains(&a) {
                                touched.push(a);
                            }
                        }
                    }
                    hold_feeds(&mut touched);
                    for a in &touched {
                        cache.bump(a.as_ref());
                    }
                    for w in waiting {
                        let _ = w.send(());
                    }
                }
            }
        });
    if let Err(e) = spawned {
        tracing::error!("can't start the trading event pump: {e}");
    }
}

// ---- scripted sessions (screenshots, tests) -----------------------------------------------

/// A script's `copy` line's settings (see `parse_script`).
#[cfg(any(test, feature = "screenshot"))]
fn copy_settings(
    leader: &str,
    opts: &[&str],
) -> anyhow::Result<lines_trading::group::CopySettings> {
    use anyhow::{anyhow, bail};
    use lines_trading::group::{
        Ceiling, CeilingBase, CopyMode, CopySettings, MemberSize, OnReach, Tier,
    };
    let mut s = CopySettings {
        leader: (leader != "none").then(|| AccountId::new(leader)),
        ..Default::default()
    };
    for o in opts {
        let parts: Vec<&str> = o.split(':').collect();
        match parts.as_slice() {
            ["orders"] => s.copy = Some(CopyMode::WorkingOrders),
            ["paused"] => s.paused = true,
            ["pause", a] => {
                s.paused_followers.insert(AccountId::new(a));
            }
            ["ratio", a, r] => {
                let (n, d) = r
                    .split_once('/')
                    .ok_or_else(|| anyhow!("ratio {r:?}: N/D"))?;
                s.sizing.insert(
                    AccountId::new(a),
                    MemberSize {
                        num: n.parse().map_err(|_| anyhow!("ratio {r:?}: N/D"))?,
                        den: d.parse().map_err(|_| anyhow!("ratio {r:?}: N/D"))?,
                    },
                );
            }
            ["map", a, m] => {
                let (from, to) = m
                    .split_once('>')
                    .ok_or_else(|| anyhow!("map {m:?}: FROM>TO"))?;
                s.maps
                    .entry(AccountId::new(a))
                    .or_default()
                    .0
                    .insert(from.to_owned(), to.to_owned());
            }
            ["ceiling", a, pct, of, on] => {
                let c = Ceiling {
                    pct: pct
                        .parse()
                        .map_err(|_| anyhow!("ceiling {pct:?}: percent"))?,
                    of: match *of {
                        "target" => CeilingBase::ProfitTarget,
                        "total" => CeilingBase::TotalProfit,
                        _ => bail!("ceiling of {of:?}: target or total"),
                    },
                    on_reach: match *on {
                        "pause" => OnReach::Pause,
                        "flatten" => OnReach::PauseAndFlatten,
                        _ => bail!("ceiling on {on:?}: pause or flatten"),
                    },
                };
                s.throttle
                    .entry(AccountId::new(a))
                    .or_default()
                    .consistency_ceiling = Some(c);
            }
            ["tiers", a] => {
                s.throttle
                    .entry(AccountId::new(a))
                    .or_default()
                    .buffer_tiers = Tier::defaults();
            }
            _ => bail!("copy option {o:?}"),
        }
    }
    Ok(s)
}

#[cfg(any(test, feature = "screenshot"))]
/// One step of a scripted paper session (`--paper` in screenshot mode).
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Command(TradeCommand),
    /// Let the paper broker's acks happen (time moves on by its latency).
    Ack,
    /// Use this account from here on.
    Account(AccountId),
    /// Panes trade this account group, and the script's orders, Flatten and Cancel all from
    /// here on are the group's (`pane-group NAME`).
    PaneGroup(String),
    /// Send the following commands from this source (`strategy N`: as that instance;
    /// `manual`: as a person, the default).
    Source(Source),
    /// Market time moves on (ms).
    Wait(i64),
    /// A synthetic market trade the trading core sees (paper fills, the journal's MAE/MFE);
    /// the panes don't (screenshots and tests only).
    Print(ContractKey, Price, lines_core::Qty),
    /// Tag the newest closed trade (the journal's by-tag view).
    Tag(Vec<String>),
    /// Move the account's newest working entry to this price, with its held stop and target
    /// (as a drag does with "Move stop and target with the entry" on).
    Move(AccountId, Price),
    /// A press of Reset paper account (`crate::paper_reset`): once arms it, twice sends it.
    Reset {
        account: AccountId,
        journal: bool,
    },
}

#[cfg(any(test, feature = "screenshot"))]
/// Parse a script: steps separated by `;`.
///
/// - `buy 2 mkt`, `sell 1 @ 6000.25`, `buy 1 stop 6010.00`, with an optional
///   `bracket STOP/TARGET` (ticks) after a limit or stop, or `exit` (an exit for the open
///   position, reduce-only: `PlaceExit`);
/// - `ack` (acks arrive; orders sent after the last `ack` stay pending);
/// - `option YYYY-MM-DD STRIKE call|put`: the orders that follow are on that option series;
/// - `flatten`, `reverse`, `cancelall` (the contract), `account ID`, `tag A,B` (the newest closed trade's
///   tags in the journal);
/// - `guard trades N | streak LOSSES/MINUTES | loss MONEY | position N | close MINUTES |
///   pause SECONDS | afterloss N | ratchet on|off`: one guardrail for the account (roadmap 8b;
///   the others unchanged);
/// - `wait SECONDS` (market time moves on), `print PRICE [QTY]`: a synthetic market trade
///   only the trading core sees (resting orders fill, the journal's MAE/MFE move), for
///   round trips in a screenshot of a finished replay;
/// - `strategy N` (add instance N on the account and contract, arm it, send what follows as
///   it), `manual` (send as a person again), `halt N` (pause N at its daily loss), `future SYM`
///   (another product's front month from there on, to hold several at once);
/// - `move PRICE`: the account's newest working entry moves there, its held stop and target
///   by the same ticks (a drag with the setting on);
/// - `reset` / `reset journal`: a press of Reset paper account on the account (keeping, or
///   clearing, its journal): once shows its confirmation armed, twice sends it.
pub fn parse_script(
    s: &str,
    product: &lines_core::Product,
    contract: ContractKey,
    first_account: &AccountId,
) -> anyhow::Result<Vec<Step>> {
    use anyhow::{anyhow, bail};
    use lines_trading::{BracketSpec, OrderSpec, Side};
    let mut account = first_account.clone();
    let mut contract = contract;
    let mut product = product.clone();
    let mut out = Vec::new();
    let mut guards: HashMap<AccountId, Guardrails> = HashMap::new();
    for raw in s.split(';') {
        let w: Vec<&str> = raw.split_whitespace().collect();
        let price = |t: &str| -> anyhow::Result<Price> {
            let units = product
                .price
                .scale
                .parse_decimal(t)
                .map_err(|e| anyhow!("price {t:?}: {e}"))?;
            if units % product.price.tick != 0 {
                bail!("price {t} is not on the tick grid");
            }
            Ok(Price(units))
        };
        match w.as_slice() {
            [] => {}
            ["ack"] => out.push(Step::Ack),
            ["move", p] => out.push(Step::Move(account.clone(), price(p)?)),
            ["option", date, strike, right] => {
                let bad = || anyhow!("option expiry {date:?}: YYYY-MM-DD");
                let d: Vec<&str> = date.split('-').collect();
                let [y, m, dd] = d.as_slice() else {
                    return Err(bad());
                };
                let expiry = lines_core::CivilDate::new(
                    y.parse().map_err(|_| bad())?,
                    m.parse().map_err(|_| bad())?,
                    dd.parse().map_err(|_| bad())?,
                )
                .ok_or_else(bad)?;
                let right = match *right {
                    "call" => lines_core::Right::Call,
                    "put" => lines_core::Right::Put,
                    _ => bail!("{raw:?}: call or put"),
                };
                contract = ContractKey::option(contract.product, expiry, price(strike)?, right);
            }
            ["wait", s] => out.push(Step::Wait(
                (s.parse::<f64>()
                    .map_err(|_| anyhow!("wait {s:?}: seconds"))?
                    * 1000.0) as i64,
            )),
            // Another product's front month from here on (a screenshot holding several).
            ["future", sym] => {
                let p = lines_feed::catalog::by_symbol(sym)
                    .ok_or_else(|| anyhow!("future {sym:?}: not in the catalog"))?;
                contract = lines_feed::front_month(&p, None)
                    .ok_or_else(|| anyhow!("future {sym:?}: no front month"))?;
                product = p;
            }
            // The underlying of the option in hand, for a trigger to see.
            ["under", p] => out.push(Step::Print(
                ContractKey::equity(contract.product),
                price(p)?,
                lines_core::Qty(1),
            )),
            ["trigger", kind @ ("stop" | "target"), level] => {
                let kind = if *kind == "stop" {
                    lines_trading::trigger::TriggerKind::Stop
                } else {
                    lines_trading::trigger::TriggerKind::Target
                };
                out.push(Step::Command(TradeCommand::ArmTrigger(
                    lines_trading::trigger::TriggerSpec {
                        account: account.clone(),
                        contract,
                        kind,
                        level: price(level)?,
                    },
                )));
            }
            ["trigger", "entry", level, "max", max, qty] => {
                out.push(Step::Command(TradeCommand::ArmTrigger(
                    lines_trading::trigger::TriggerSpec {
                        account: account.clone(),
                        contract,
                        kind: lines_trading::trigger::TriggerKind::Entry {
                            qty: lines_core::Qty(
                                qty.parse()
                                    .map_err(|_| anyhow!("trigger quantity {qty:?}"))?,
                            ),
                            max_price: price(max)?,
                        },
                        level: price(level)?,
                    },
                )));
            }
            ["print", p, rest @ ..] => {
                let q = match rest {
                    [] => 1,
                    [q] => q.parse().map_err(|_| anyhow!("print quantity {q:?}"))?,
                    _ => bail!("{raw:?}: print PRICE [QTY]"),
                };
                out.push(Step::Print(contract, price(p)?, lines_core::Qty(q)));
            }
            ["tag", tags @ ..] if !tags.is_empty() => out.push(Step::Tag(
                tags.join(" ")
                    .split(',')
                    .map(|t| t.trim().to_owned())
                    .collect(),
            )),
            ["account", id] => {
                account = AccountId::new(id);
                out.push(Step::Account(account.clone()));
            }
            ["pane-group", name] => out.push(Step::PaneGroup(name.replace('_', " "))),
            // Strategies (decision 0025): add instance N on this account and contract (any
            // hours, max 10, daily loss 100), arm it, and send what follows as it; `halt N`
            // pauses it at its daily loss (the core's exact reason), as a person.
            ["strategy", n] => {
                let id = lines_trading::StrategyId(
                    n.parse()
                        .map_err(|_| anyhow!("strategy {n:?}: an instance number"))?,
                );
                let limits = lines_trading::StrategyLimits {
                    max_position: 10,
                    max_daily_loss: 100,
                    max_orders_per_min: 60,
                    hours: lines_trading::strategy::TradingHours {
                        tz: "UTC".into(),
                        windows: vec![lines_trading::strategy::HoursWindow::new("00:00", "23:59")],
                    },
                };
                out.push(Step::Source(Source::Test));
                out.push(Step::Command(TradeCommand::AddStrategy(
                    lines_trading::StrategyConfig {
                        id,
                        label: format!("strategy #{}", id.0),
                        account: account.clone(),
                        contract,
                        limits,
                    },
                )));
                out.push(Step::Command(TradeCommand::ArmStrategy { id }));
                out.push(Step::Source(Source::Strategy(id)));
            }
            ["manual"] => out.push(Step::Source(Source::Test)),
            // A new paper account (`_` for spaces), at a balance or with prop preset K (from 1).
            ["new-account", name, "preset", k] => {
                let rules = k
                    .parse::<usize>()
                    .ok()
                    .and_then(|k| k.checked_sub(1))
                    .and_then(|k| rules::presets().into_iter().nth(k))
                    .ok_or_else(|| {
                        anyhow!(
                            "new-account {name}: preset {k:?}: 1 to {}",
                            rules::presets().len()
                        )
                    })?;
                out.push(Step::Command(TradeCommand::AddPaperAccount {
                    name: name.replace('_', " "),
                    starting_balance: rules.account_size,
                    rules: Some(rules),
                }));
            }
            ["new-account", name, balance] => {
                out.push(Step::Command(TradeCommand::AddPaperAccount {
                    name: name.replace('_', " "),
                    starting_balance: balance
                        .parse()
                        .map_err(|_| anyhow!("new-account {name}: balance {balance:?}"))?,
                    rules: None,
                }));
            }
            // A group's copy settings (`_` for spaces in its name): its leader's id (`none`: a
            // plain group), then any of `orders` (working-orders mode), `ratio:ID:N/D`,
            // `map:ID:NQ>MNQ`, `ceiling:ID:PCT:target|total:pause|flatten`, `tiers:ID` (the
            // default drawdown tiers), `paused` (the whole group) and `pause:ID`.
            ["copy", name, leader, opts @ ..] => out.push(Step::Command(TradeCommand::SetCopy {
                group: name.replace('_', " "),
                settings: copy_settings(leader, opts)?,
            })),
            // An account group (`_` for spaces) of these account ids (`,` between).
            ["group", name, members] => out.push(Step::Command(TradeCommand::CreateGroup {
                name: name.replace('_', " "),
                members: members
                    .split(',')
                    .filter(|m| !m.is_empty())
                    .map(AccountId::new)
                    .collect(),
            })),
            ["reset"] => out.push(Step::Reset {
                account: account.clone(),
                journal: false,
            }),
            ["reset", "journal"] => out.push(Step::Reset {
                account: account.clone(),
                journal: true,
            }),
            ["halt", n] => {
                let id = lines_trading::StrategyId(
                    n.parse()
                        .map_err(|_| anyhow!("halt {n:?}: an instance number"))?,
                );
                out.push(Step::Source(Source::Test));
                out.push(Step::Command(TradeCommand::PauseStrategy {
                    id,
                    reason: lines_trading::strategy::DAILY_LOSS.into(),
                }));
            }
            ["flatten"] => out.push(Step::Command(TradeCommand::Flatten {
                account: account.clone(),
                contract: Some(contract),
            })),
            ["reverse"] => out.push(Step::Command(TradeCommand::Reverse {
                account: account.clone(),
                contract,
                take_profit: None,
                stop_loss: None,
            })),
            ["cancelall"] => out.push(Step::Command(TradeCommand::CancelAll {
                account: account.clone(),
                contract: Some(contract),
            })),
            ["guard", key, value] => {
                let n = |v: &str| -> anyhow::Result<i64> {
                    v.parse()
                        .map_err(|_| anyhow!("guard {key}: {v:?} is not a number"))
                };
                let g = guards.entry(account.clone()).or_default();
                match *key {
                    "trades" => g.max_trades_per_day = Some(n(value)? as u32),
                    "loss" => g.max_daily_loss = Some(n(value)?),
                    "position" => g.max_position = Some(n(value)?),
                    "close" => g.no_entries_before_close_min = Some(n(value)? as u32),
                    "pause" | "afterloss" if n(value)? < 1 => {
                        bail!("guard {key} {value}: at least 1")
                    }
                    "pause" => {
                        g.loss_cooldown_secs = Some(
                            u32::try_from(n(value)?)
                                .map_err(|_| anyhow!("guard pause {value}: too long"))?,
                        )
                    }
                    "afterloss" => g.post_loss_max_qty = Some(n(value)?),
                    "ratchet" => {
                        g.ratchet_stops = match *value {
                            "on" => true,
                            "off" => false,
                            v => anyhow::bail!("guard ratchet on|off, not {v:?}"),
                        }
                    }
                    "news" => {
                        use lines_trading::news::{NewsAction, NewsBlackout};
                        let action = match *value {
                            "warn" => NewsAction::Warn,
                            "block" => NewsAction::Block,
                            "flatten" => NewsAction::Flatten,
                            v => anyhow::bail!("guard news warn|block|flatten, not {v:?}"),
                        };
                        g.news = Some(NewsBlackout::new(action));
                    }
                    "streak" => {
                        let (l, m) = value
                            .split_once('/')
                            .ok_or_else(|| anyhow!("guard streak LOSSES/MINUTES"))?;
                        g.losing_streak = Some(lines_trading::LosingStreak {
                            losses: n(l)? as u32,
                            cooldown_min: n(m)? as u32,
                        });
                    }
                    _ => bail!(
                        "guard {key:?}: trades, streak, loss, position, close, pause, afterloss or ratchet"
                    ),
                }
                out.push(Step::Command(TradeCommand::SetGuardrails {
                    account: account.clone(),
                    guardrails: g.clone(),
                }));
            }
            [side @ ("buy" | "sell"), qty, rest @ ..] => {
                let side = if *side == "buy" {
                    Side::Buy
                } else {
                    Side::Sell
                };
                let qty = lines_core::Qty(qty.parse().map_err(|_| anyhow!("quantity {qty:?}"))?);
                let (kind, rest) = match rest {
                    ["mkt", rest @ ..] => (OrderKind::Market, rest),
                    ["@", p, rest @ ..] => (OrderKind::Limit { price: price(p)? }, rest),
                    ["stop", p, rest @ ..] => (OrderKind::Stop { trigger: price(p)? }, rest),
                    _ => bail!("{raw:?}: expected `mkt`, `@ PRICE` or `stop PRICE`"),
                };
                let spec = OrderSpec {
                    account: account.clone(),
                    contract,
                    side,
                    qty,
                    kind,
                };
                out.push(Step::Command(match rest {
                    [] => TradeCommand::PlaceOrder(spec),
                    ["exit"] => TradeCommand::PlaceExit(spec),
                    ["bracket", st] => {
                        let (stop, target) = st
                            .split_once('/')
                            .and_then(|(a, b)| {
                                Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?))
                            })
                            .ok_or_else(|| anyhow!("bracket {st:?}: STOP/TARGET ticks"))?;
                        let at = spec
                            .kind
                            .prices()
                            .next()
                            .ok_or_else(|| anyhow!("a market order can't carry a bracket"))?;
                        let s = side.sign();
                        let tick = product.price.tick;
                        TradeCommand::PlaceBracket(BracketSpec {
                            entry: spec,
                            take_profit: Some(Price(at.0 + s * target * tick)),
                            stop_loss: Some(Price(at.0 - s * stop * tick)),
                        })
                    }
                    _ => bail!("{raw:?}: unexpected {rest:?}"),
                }));
            }
            _ => bail!("{raw:?}: not a paper script step"),
        }
    }
    // After `pane-group`: orders, Flatten and Cancel all are the group's, as a pane on it
    // sends them.
    let mut group: Option<String> = None;
    for step in &mut out {
        match step {
            Step::PaneGroup(g) => group = Some(g.clone()),
            Step::Command(c) => {
                if let Some(g) = &group {
                    let pt_cmd = std::mem::replace(
                        c,
                        TradeCommand::DeleteGroup {
                            group: String::new(),
                        },
                    );
                    *c = match pt_cmd {
                        TradeCommand::PlaceOrder(o) => TradeCommand::GroupPlace {
                            group: g.clone(),
                            order: lines_trading::GroupOrder::Order(o),
                            members: Vec::new(),
                        },
                        TradeCommand::PlaceBracket(b) => TradeCommand::GroupPlace {
                            group: g.clone(),
                            order: lines_trading::GroupOrder::Bracket(b),
                            members: Vec::new(),
                        },
                        TradeCommand::Flatten { contract, .. } => TradeCommand::GroupFlatten {
                            group: g.clone(),
                            contract,
                        },
                        TradeCommand::CancelAll { contract, .. } => TradeCommand::GroupCancelAll {
                            group: g.clone(),
                            contract,
                        },
                        other => other,
                    };
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(any(test, feature = "screenshot"))]
impl Trading {
    /// Run a script on a manual-clock core starting at market time `start`, then wait until
    /// the cache shows the result.
    pub fn run_script(&self, steps: &[Step], start: lines_core::UtcMillis, latency_ms: i64) {
        let mut t = start;
        let mut source = Source::Test;
        let mut presses = 0u64;
        // A copy group now or one the script makes (the cache may not show it yet).
        let copying = self.copying()
            || steps
                .iter()
                .any(|s| matches!(s, Step::Command(TradeCommand::SetCopy { .. })));
        self.advance_to(t);
        for s in steps {
            match s {
                Step::Command(c) => {
                    self.submit(source, Instant::now(), c.clone());
                }
                Step::Source(s) => source = *s,
                Step::Ack => {
                    // With a copy group, the copier's orders reach the core before its clock
                    // moves, so a script acks them as it acks its own.
                    if copying {
                        self.settle();
                    }
                    t = lines_core::UtcMillis(t.0 + latency_ms + 1);
                    self.advance_to(t);
                }
                Step::Wait(ms) => {
                    t = lines_core::UtcMillis(t.0 + ms);
                    self.handle.advance_to(t);
                }
                Step::Print(k, price, qty) => {
                    self.handle.market(
                        *k,
                        vec![lines_trading::MarketInput::Trade {
                            time: t,
                            price: *price,
                            qty: *qty,
                        }],
                    );
                }
                Step::Tag(tags) => {
                    self.settle();
                    self.journal.sync();
                    if let Some(t) = self
                        .journal
                        .snapshot()
                        .and_then(|s| s.trades.last().cloned())
                    {
                        self.journal.edit(lines_trading::journal::Edit {
                            id: t.id,
                            tags: tags.clone(),
                            note: t.note,
                            excursion: None,
                        });
                    }
                }
                Step::Reset { account, journal } => {
                    // A second apart: a script's presses are never a double-click.
                    presses += 1;
                    let at = Instant::now() + Duration::from_secs(presses);
                    if let Err(e) = self.press_reset_at(account, *journal, Source::Palette, at) {
                        tracing::warn!("script reset: {e}");
                    }
                }
                Step::Move(account, to) => {
                    self.settle();
                    let entry = self
                        .cache
                        .read()
                        .orders
                        .values()
                        .filter(|o| &o.account == account && o.role == lines_trading::Role::Entry)
                        .map(|o| o.id)
                        .max();
                    match entry {
                        Some(order) => {
                            self.submit(
                                source,
                                Instant::now(),
                                TradeCommand::ModifyOrder {
                                    account: account.clone(),
                                    order,
                                    qty: None,
                                    price: Some(*to),
                                    move_bracket: true,
                                },
                            );
                        }
                        None => tracing::warn!("script move: no working entry"),
                    }
                }
                Step::Account(_) | Step::PaneGroup(_) => {}
            }
        }
        self.settle();
        self.journal.sync();
    }
}

#[cfg(test)]
mod tests {
    /// A refused trigger command flashes on its own option, not every pane of the account.
    #[test]
    fn a_trigger_commands_note_names_its_option() {
        let contract = ContractKey::spot(lines_core::ProductId(2001));
        let account = lines_trading::AccountId::new("paper");
        let id = lines_trading::trigger::TriggerId(1);
        for cmd in [
            TradeCommand::CancelTrigger {
                account: account.clone(),
                contract,
                id,
            },
            TradeCommand::MoveTrigger {
                account: account.clone(),
                contract,
                id,
                level: lines_core::Price(100),
            },
        ] {
            assert_eq!(note_for(&cmd).unwrap().contract, Some(contract));
        }
    }

    /// The bracket mode names its account and contract (so it goes to that account's core and
    /// is refused on a read-only one) but flashes no DENIED: the trade panel shows its answer.
    #[test]
    fn the_bracket_mode_is_routed_like_an_order_but_answered_by_the_panel() {
        use lines_core::{ContractKey, Month};
        let k = ContractKey::monthly(lines_feed::catalog::ES, 2026, Month::new(12).unwrap());
        let n = note_for(&TradeCommand::SetBracketMode {
            account: AccountId::new("venue-1"),
            contract: k,
            mode: lines_trading::BracketMode::PerEntry,
            replace: false,
        })
        .expect("routed by its account");
        assert_eq!(n.account, AccountId::new("venue-1"));
        assert_eq!(n.contract, Some(k));
        assert!(n.silent);
        let mut s = TradeState::default();
        s.deny(CommandId(9), n, "read-only".into(), Instant::now());
        assert!(s.flashes.is_empty(), "no DENIED flash");
        assert!(
            matches!(s.result(CommandId(9)), Some(Err(_))),
            "the panel reads it"
        );
    }

    /// On a venue the failed cancel names the shared id, never the venue's own, which could be a
    /// paper order's.
    #[test]
    fn a_failed_cancel_names_the_shared_id() {
        use lines_core::{ContractKey, Month, UtcMillis};
        let k = ContractKey::monthly(lines_feed::catalog::ES, 2026, Month::new(12).unwrap());
        let mut ids = VenueIds::new(0);
        let local = lines_trading::OrderId(7);
        let shared = ids.order(local);
        assert_ne!(shared, local);
        let e = ids.event(Event::CancelFailed {
            account: AccountId::new("venue-1"),
            contract: k,
            order: local,
            reason: "still working: no answer to 3 cancels".into(),
            at: UtcMillis(0),
        });
        let Event::CancelFailed { order, .. } = e else {
            panic!("{e:?}");
        };
        assert_eq!(order, shared);
    }

    /// A cancel that didn't happen reaches the person: the order is still live.
    #[test]
    fn a_failed_cancel_flashes() {
        use lines_core::{ContractKey, Month, UtcMillis};
        let k = ContractKey::monthly(lines_feed::catalog::ES, 2026, Month::new(12).unwrap());
        let mut s = TradeState::default();
        let account = AccountId::new("venue-1");
        let touched = s.apply(
            Event::CancelFailed {
                account: account.clone(),
                contract: k,
                order: lines_trading::OrderId(7),
                reason: "still working: cancel refused: too late to cancel".into(),
                at: UtcMillis(0),
            },
            Instant::now(),
        );
        assert_eq!(touched, Some(account));
        let f = s.flashes.back().expect("a flash");
        assert_eq!(
            f.kind,
            FlashKind::Warning,
            "the order isn't rejected: it is live"
        );
        assert_eq!(
            f.message,
            "still working: cancel refused: too late to cancel"
        );
    }

    /// A drag that asked to move the bracket, on a broker that moved only the entry (the
    /// result names only it while its exits are still held): one WARNING says so. Its held
    /// exits are what `held_legs` gives the chart and the DOM to preview.
    #[test]
    fn a_bracket_moved_without_its_legs_says_so_once() {
        use lines_core::{ContractKey, Month, Price, Qty, UtcMillis};
        use lines_trading::{Order, OrderId, OrderKind, OrderState, Role, Side};
        let k = ContractKey::monthly(lines_feed::catalog::ES, 2026, Month::new(12).unwrap());
        let account = AccountId::new("paper-1");
        let order = |id: u64, role, parent, kind, side| Order {
            id: OrderId(id),
            account: account.clone(),
            contract: k,
            side,
            qty: Qty(2),
            kind,
            state: if role == Role::Entry {
                OrderState::Working
            } else {
                OrderState::Acked
            },
            filled: Qty(0),
            fill_value: 0,
            role,
            parent,
            oco: None,
            triggered: false,
            created: UtcMillis(0),
            updated: UtcMillis(0),
            reduce_only: false,
            overfill: Qty(0),
        };
        let mut s = TradeState::default();
        let now = Instant::now();
        let lim = |p| OrderKind::Limit { price: Price(p) };
        s.apply(
            Event::Order(order(1, Role::Entry, None, lim(600_000), Side::Buy)),
            now,
        );
        s.apply(
            Event::Order(order(
                2,
                Role::TakeProfit,
                Some(OrderId(1)),
                lim(600_200),
                Side::Sell,
            )),
            now,
        );
        s.apply(
            Event::Order(order(
                3,
                Role::StopLoss,
                Some(OrderId(1)),
                OrderKind::Stop {
                    trigger: Price(599_800),
                },
                Side::Sell,
            )),
            now,
        );
        assert_eq!(
            s.held_legs(OrderId(1)),
            [
                Some((OrderId(2), Price(600_200))),
                Some((OrderId(3), Price(599_800)))
            ]
        );
        let cmd = TradeCommand::ModifyOrder {
            account: account.clone(),
            order: OrderId(1),
            qty: None,
            price: Some(Price(599_900)),
            move_bracket: true,
        };
        let n = note_for(&cmd).unwrap();
        assert!(n.move_bracket);
        // All three moved: nothing to say.
        s.note(CommandId(1), n.clone(), now);
        s.apply(
            Event::Command {
                id: CommandId(1),
                source: lines_trading::Source::Dom,
                at: UtcMillis(0),
                result: Ok(vec![OrderId(1), OrderId(2), OrderId(3)]),
            },
            now,
        );
        assert!(s.flashes.is_empty());
        // Only the entry: one WARNING, on its contract.
        s.note(CommandId(2), n, now);
        s.apply(
            Event::Command {
                id: CommandId(2),
                source: lines_trading::Source::Dom,
                at: UtcMillis(0),
                result: Ok(vec![OrderId(1)]),
            },
            now,
        );
        assert_eq!(s.flashes.len(), 1);
        let f = s.flashes.back().unwrap();
        assert_eq!(f.kind, FlashKind::Warning);
        assert!(
            f.message.starts_with("only the entry moved"),
            "{}",
            f.message
        );
        // A filled entry has no held legs to move.
        let mut filled = order(1, Role::Entry, None, lim(600_000), Side::Buy);
        filled.filled = Qty(1);
        s.apply(Event::Order(filled), now);
        assert_eq!(s.held_legs(OrderId(1)), [None, None]);
    }

    #[test]
    fn venue_command_ids_keep_internal_ones_apart() {
        let tag = 1u64 << VENUE_TAG_SHIFT;
        let first = venue_command(tag, CommandId(1));
        let internal = venue_command(tag, CommandId(lines_trading::INTERNAL_COMMAND_IDS + 1));
        assert_ne!(
            first, internal,
            "a core's own command never takes a person's id"
        );
        assert_eq!(first, CommandId(tag | 1));
        assert_eq!(internal, CommandId(tag | VENUE_INTERNAL_BIT | 1));
    }

    use std::time::Duration;

    use lines_core::{ContractKey, Month, Qty, UtcMillis};
    use lines_feed::native::{self, NativeEvent};
    use lines_feed::provider::Frame;
    use lines_feed::recording::{Direction, FORMAT_VERSION, Header, Writer};
    use lines_feed::{Source as FeedSource, catalog, new_store, run_feed};
    use lines_trading::market::{MarketInput, from_events};
    use lines_trading::{Money, OrderSpec, OrderState, RejectCode, RiskLimits, Side};

    use super::*;

    /// `--max-order-qty` wins over the setting for its run; else the setting, by name or id.
    #[test]
    fn the_flag_overrides_the_largest_order_setting() {
        let mut saved = BTreeMap::new();
        saved.insert("Paper".to_owned(), 5);
        saved.insert("paper-2".to_owned(), 7);
        assert_eq!(wanted_max_order(None, &saved, "Paper", "paper-1"), Some(5));
        assert_eq!(wanted_max_order(None, &saved, "Other", "paper-2"), Some(7));
        assert_eq!(wanted_max_order(None, &saved, "Other", "paper-3"), None);
        assert_eq!(
            wanted_max_order(Some(2), &saved, "Paper", "paper-1"),
            Some(2)
        );
        assert_eq!(
            wanted_max_order(Some(2), &BTreeMap::new(), "X", "x"),
            Some(2)
        );
    }
    use crate::dom_trade::{self, ArmEvent, ArmPrefs, Arming, DomColumn, EntryCtx};

    fn es() -> ContractKey {
        ContractKey::monthly(catalog::ES, 2026, Month::new(12).unwrap())
    }

    fn px(p: f64) -> Price {
        Price((p * 100.0).round() as i64)
    }

    fn start() -> UtcMillis {
        UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap()
    }

    /// Ten minutes of ES (a Tuesday afternoon, market open): a static book, a trade every
    /// second around 6000, a dip to 5999.25 at +150 s and a pop to 6001.00 at +300 s.
    fn recording(tag: &str) -> lines_core::scratch::Scratch {
        let path = lines_core::scratch::Scratch::file(&format!("app-trading-{tag}"), "es.lfr");
        let t0 = start();
        let mut w = Writer::create(
            &path,
            &Header {
                start_wall_ms: t0.0,
                provider: native::PROVIDER.into(),
                protocol: native::PROTOCOL.into(),
                product: "ES".into(),
                contract: Some(es()),
                version: FORMAT_VERSION,
            },
        )
        .unwrap();
        let us = |s: i64| (t0.0 + s * 1000) * 1000;
        let mut frame = |s: i64, evs: Vec<NativeEvent>| {
            let mut buf = Vec::new();
            for e in &evs {
                native::encode(e, &mut buf);
            }
            w.write(
                Direction::FromServer,
                Duration::from_secs(s as u64),
                &Frame::binary(buf),
            )
            .unwrap();
        };
        let level = |side, p: f64| NativeEvent::BookLevel {
            time_us: us(0),
            side,
            price: px(p),
            qty: Qty(10),
            orders: 0,
        };
        use lines_core::Side::{Ask, Bid};
        frame(
            0,
            vec![
                NativeEvent::BookClear { time_us: us(0) },
                level(Bid, 5999.75),
                level(Bid, 5999.50),
                level(Bid, 5999.25),
                level(Ask, 6000.00),
                level(Ask, 6000.25),
                level(Ask, 6000.50),
            ],
        );
        for s in 1..600 {
            let (p, q) = match s {
                150 => (5999.25, 3),
                300 => (6001.00, 5),
                s if s % 2 == 0 => (6000.00, 1),
                _ => (5999.75, 1),
            };
            frame(
                s,
                vec![NativeEvent::Trade {
                    time_us: us(s),
                    price: px(p),
                    qty: Qty(q),
                    aggressor: native::Aggressor::Unknown,
                }],
            );
        }
        w.finish().unwrap();
        path
    }

    /// The recording's feed batches, through the real feed driver.
    fn batches(tag: &str) -> Vec<Arc<[lines_feed::provider::MarketEvent]>> {
        let rec = recording(tag);
        let config = FeedConfig::new(FeedSource::Replay {
            path: rec.to_path_buf(),
            speed: 0.0,
            stop_at: None,
        });
        let store = new_store(&config).unwrap();
        let rx = lines_feed::listen::listen(store.feed_id());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_tx, srx) = tokio::sync::watch::channel(false);
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(30), run_feed(config, store, srx))
                .await
                .unwrap()
        });
        rx.try_iter().collect()
    }

    fn paper_setup(accounts: Vec<AccountConfig>) -> TradingSetup {
        let mut paper = PaperConfig {
            latency_ms: 25,
            ..Default::default()
        };
        paper.fees.insert(catalog::ES.0, Money::cents(100));
        TradingSetup {
            file: None,
            clock: Clock::Manual,
            paper,
            accounts: Some(accounts),
            check_sessions: true,
            guardrails: BTreeMap::new(),
            max_order_qty: BTreeMap::new(),
            max_order_flag: None,
            prop_rules: BTreeMap::new(),
            journal: None,
            source: String::new(),
            brokers: Vec::new(),
            venue_marks_always: false,
            venue_dir: None,
        }
    }

    fn trading(accounts: Vec<AccountConfig>) -> Trading {
        trading_with(paper_setup(accounts))
    }

    fn trading_with(setup: TradingSetup) -> Trading {
        let base = FeedConfig::new(FeedSource::Replay {
            path: "unused.lfr".into(),
            speed: 0.0,
            stop_at: None,
        });
        Trading::start(setup, FeedRegistry::new(), base)
    }

    /// The owner's report (live, `--source mock`, Friday 22:18 UTC): every paper order was
    /// refused "ES market is closed". The mock is synthetic and trades around the clock, so
    /// its paper broker doesn't apply the exchange's hours; real sources and replays do.
    #[test]
    fn mock_paper_trades_outside_exchange_hours() {
        let mock = TradingSetup::for_live(
            None,
            &FeedSource::CqgMock(lines_feed::cqg::mock::MockConfig::default()),
        );
        assert!(!mock.check_sessions, "the mock never closes");
        let replay = TradingSetup::for_live(
            None,
            &FeedSource::Replay {
                path: "x.lfr".into(),
                speed: 0.0,
                stop_at: None,
            },
        );
        assert!(
            replay.check_sessions,
            "replays keep the session check (market clock)"
        );

        // Friday 2026-11-06 22:18 UTC: CME is closed.
        let closed = UtcMillis::parse_iso("2026-11-06T22:18:00Z").unwrap();
        let account = AccountId::new("paper");
        for check in [false, true] {
            let mut setup = paper_setup(vec![AccountConfig::paper("paper", 50_000)]);
            setup.check_sessions = check;
            let t = trading_with(setup);
            t.handle().advance_to(closed);
            t.handle().market(
                es(),
                vec![
                    MarketInput::BookClear,
                    MarketInput::Book {
                        side: lines_core::Side::Bid,
                        price: px(5999.75),
                        qty: Qty(10),
                    },
                    MarketInput::Book {
                        side: lines_core::Side::Ask,
                        price: px(6000.00),
                        qty: Qty(10),
                    },
                ],
            );
            let cmd = dom_trade::click(
                DomColumn::Bid,
                px(5999.00),
                false,
                armed(),
                &entry("paper", 0, (5999.75, 6000.00)),
            )
            .unwrap();
            t.submit(Source::Dom, Instant::now(), cmd);
            t.handle().advance_to(UtcMillis(closed.0 + 100)); // past the ack latency
            t.settle();
            let s = t.cache.read();
            if check {
                assert_eq!(s.open_orders(&account, es()).count(), 0);
                let f: Vec<_> = s.flashes(&account, Some(es()), Instant::now()).collect();
                assert!(
                    f.iter().any(|f| f.message.contains("market is closed")),
                    "{f:?}"
                );
            } else {
                assert_eq!(
                    s.open_orders(&account, es())
                        .map(|o| o.state.clone())
                        .collect::<Vec<_>>(),
                    vec![lines_trading::OrderState::Working],
                    "accepted on the mock outside CME hours"
                );
            }
        }
    }

    /// Saved groups are in the cache as soon as trading starts again (a pane restored on a
    /// group finds it; Settings › Groups lists them), before any event arrives.
    #[test]
    fn saved_groups_are_in_the_cache_at_start() {
        let dir = lines_core::scratch::Scratch::new("trading-groups-restart");
        let file = dir.path().join("paper.json");
        {
            let mut setup = paper_setup(vec![
                AccountConfig::paper("a", 50_000),
                AccountConfig::paper("b", 50_000),
            ]);
            setup.file = Some(file.clone());
            let t = trading_with(setup);
            t.submit(
                Source::Test,
                Instant::now(),
                TradeCommand::CreateGroup {
                    name: "Evals".into(),
                    members: vec![AccountId::new("a"), AccountId::new("b")],
                },
            );
            t.settle();
        }
        let mut setup = paper_setup(Vec::new());
        setup.file = Some(file);
        let t = trading_with(setup);
        let groups = t.cache.read().groups().to_vec();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Evals");
        // And again from the rebuild's events (a subscriber that missed them).
        t.settle();
        assert_eq!(t.cache.read().groups().len(), 1);
    }

    /// A paper account added or removed by command: the app's list follows (after the other
    /// paper accounts), the epoch moves so panes look again, and groups reach the cache.
    #[test]
    fn paper_accounts_added_and_removed_reach_the_list() {
        let t = trading(vec![AccountConfig::paper("paper", 50_000)]);
        let epoch = accounts_epoch();
        let id = t.submit(
            Source::Test,
            Instant::now(),
            TradeCommand::AddPaperAccount {
                name: "Eval 2".into(),
                starting_balance: 25_000,
                rules: None,
            },
        );
        t.settle();
        assert_eq!(t.cache.read().result(id).cloned(), Some(Ok(Vec::new())));
        let new = AccountId::new("paper-eval-2");
        let listed = t.accounts();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].id, new);
        assert_eq!(listed[1].name, "Eval 2");
        assert_eq!(listed[1].start_balance, Some(25_000));
        assert!(listed[1].paper);
        assert!(accounts_epoch() > epoch);
        t.submit(
            Source::Test,
            Instant::now(),
            TradeCommand::CreateGroup {
                name: "Evals".into(),
                members: vec![AccountId::new("paper"), new.clone()],
            },
        );
        t.settle();
        assert_eq!(t.cache.read().groups().len(), 1);
        let epoch = accounts_epoch();
        let id = t.submit(
            Source::Test,
            Instant::now(),
            TradeCommand::RemovePaperAccount {
                account: new.clone(),
            },
        );
        t.settle();
        assert_eq!(t.cache.read().result(id).cloned(), Some(Ok(Vec::new())));
        assert!(t.account(&new).is_none());
        assert_eq!(t.accounts().len(), 1);
        assert!(accounts_epoch() > epoch);
        assert_eq!(
            t.cache.read().groups()[0].members,
            vec![AccountId::new("paper")]
        );
    }

    /// A stack of a group's orders dragged (`trade_bar::move_stack`'s commands): one modify per
    /// member order, all from one input instant; each member's own answer, so a refused one
    /// keeps its price while the other moves, and each ghost resolves on its own order.
    #[test]
    fn a_stack_moves_each_member_order_and_a_refusal_keeps_its_price() {
        use crate::dom_trade::{Ghost, GhostOutcome, ghost_outcome};
        let t = trading(vec![
            AccountConfig::paper("a", 50_000),
            AccountConfig::paper("b", 50_000),
        ]);
        let members = vec![AccountId::new("a"), AccountId::new("b")];
        t.submit(
            Source::Test,
            Instant::now(),
            TradeCommand::CreateGroup {
                name: "Evals".into(),
                members: members.clone(),
            },
        );
        let open = UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap();
        t.handle().advance_to(open);
        t.handle().market(
            es(),
            vec![
                MarketInput::BookClear,
                MarketInput::Book {
                    side: lines_core::Side::Bid,
                    price: px(5999.75),
                    qty: Qty(50),
                },
                MarketInput::Book {
                    side: lines_core::Side::Ask,
                    price: px(6000.0),
                    qty: Qty(50),
                },
            ],
        );
        t.settle();
        t.submit(
            Source::Dom,
            Instant::now(),
            TradeCommand::GroupPlace {
                group: "Evals".into(),
                order: lines_trading::GroupOrder::Order(lines_trading::OrderSpec {
                    account: AccountId::new("a"),
                    contract: es(),
                    side: lines_trading::Side::Buy,
                    qty: Qty(1),
                    kind: OrderKind::Limit { price: px(5990.0) },
                }),
                members: members.clone(),
            },
        );
        t.handle().advance_to(UtcMillis(open.0 + 1_000));
        t.settle();
        let stack: Vec<lines_trading::Order> = t
            .cache
            .read()
            .open_orders_in(&members, es())
            .cloned()
            .collect();
        assert_eq!(stack.len(), 2, "the stack: one order per member");
        // b's order ends before the drag lands (canceled meanwhile): its modify is refused,
        // a's goes.
        let b_order = stack.iter().find(|o| o.account == members[1]).unwrap().id;
        t.submit(
            Source::Test,
            Instant::now(),
            TradeCommand::CancelOrder {
                account: members[1].clone(),
                order: b_order,
            },
        );
        t.handle().advance_to(UtcMillis(open.0 + 2_000));
        t.settle();
        let cmds = crate::trade_bar::stack_commands(
            stack.iter().map(|o| (o.clone(), [None; 2])).collect(),
            px(5995.0),
            false,
        );
        assert_eq!(cmds.len(), 2);
        let issued = Instant::now();
        let ghosts: Vec<Ghost> = cmds
            .into_iter()
            .map(|(o, _, c)| Ghost {
                order: o.id,
                price: px(5995.0),
                command: t.submit(Source::Chart, issued, c),
                qty: None,
                leg: None,
            })
            .collect();
        t.handle().advance_to(UtcMillis(open.0 + 3_000));
        t.settle();
        let s = t.cache.read();
        let outcome = |g: &Ghost| ghost_outcome(g, s.order(g.order), s.result(g.command));
        let a = ghosts.iter().find(|g| g.order != b_order).unwrap();
        let b = ghosts.iter().find(|g| g.order == b_order).unwrap();
        assert_eq!(outcome(a), GhostOutcome::Acked, "a moved");
        assert!(
            matches!(outcome(b), GhostOutcome::Rejected(_)),
            "b kept its price"
        );
        assert!(matches!(s.result(b.command), Some(Err(_))));
    }

    /// A split group command in the cache: a venue's part that never answers reads as pending
    /// after the wait (time passed in, never slept), the command's result not refused; a late
    /// answer replaces the row, and the part's own events never show.
    #[test]
    fn a_stalled_venue_part_reads_pending_then_its_late_answer_shows() {
        use lines_trading::group::MemberResult;
        let mut s = TradeState::default();
        let t0 = Instant::now();
        let origin = CommandId(u64::MAX - 3);
        let (paper, venue) = (
            CommandId(5),
            venue_command(1 << VENUE_TAG_SHIFT, CommandId(1)),
        );
        let out = s.fanout.start(
            origin,
            "Copy".into(),
            Source::Dom,
            vec![
                (AccountId::new("p"), group_fanout::Slot::Part(paper)),
                (AccountId::new("v"), group_fanout::Slot::Part(venue)),
            ],
            vec![paper, venue],
            t0,
        );
        assert!(out.is_empty());
        let placed = MemberResult::new(AccountId::new("p"), CommandId(9), Ok(vec![OrderId(3)]));
        s.apply(
            Event::GroupCommand {
                id: paper,
                group: "Copy".into(),
                results: vec![placed.clone()],
                incomplete: false,
            },
            t0,
        );
        s.apply(
            Event::Command {
                id: paper,
                source: Source::Dom,
                at: UtcMillis(1),
                result: Ok(vec![OrderId(3)]),
            },
            t0,
        );
        assert!(s.group_result(origin).is_none(), "waits for the venue");
        assert!(s.result(paper).is_none(), "a part's own answer never shows");
        assert!(!s.expire_groups(t0 + Duration::from_millis(4_999)));
        assert!(s.expire_groups(t0 + group_fanout::FANOUT_WAIT));
        let (_, results) = s.group_result(origin).expect("answered");
        assert_eq!(results[0], placed);
        assert!(results[1].pending);
        assert_eq!(s.result(origin), Some(&Ok(vec![OrderId(3)])), "never Err");
        // The venue answers late: the row shows it.
        let late = MemberResult::new(AccountId::new("v"), CommandId(10), Ok(vec![OrderId(7)]));
        s.apply(
            Event::GroupCommand {
                id: venue,
                group: "Copy".into(),
                results: vec![late.clone()],
                incomplete: false,
            },
            t0 + Duration::from_secs(6),
        );
        let (_, results) = s.group_result(origin).unwrap();
        assert_eq!(results, &[placed, late][..]);
        assert_eq!(s.group_results.len(), 1, "replaced, not added");
        assert_eq!(s.result(origin), Some(&Ok(vec![OrderId(3), OrderId(7)])));
        // The command's own answer too: replaced in place, one entry, never two kept.
        assert_eq!(
            s.results.iter().filter(|(i, _)| *i == origin).count(),
            1,
            "{:?}",
            s.results
        );
    }

    /// A group order through the app: one order per member, the per-member results kept for
    /// the pane that sent it, the members' position summed over the group.
    #[test]
    fn group_orders_reach_every_member_and_their_results_the_cache() {
        let t = trading(vec![
            AccountConfig::paper("a", 50_000),
            AccountConfig::paper("b", 50_000),
        ]);
        let members = vec![AccountId::new("a"), AccountId::new("b")];
        t.submit(
            Source::Test,
            Instant::now(),
            TradeCommand::CreateGroup {
                name: "Evals".into(),
                members: members.clone(),
            },
        );
        let open = UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap();
        t.handle().advance_to(open);
        t.handle().market(
            es(),
            vec![
                MarketInput::BookClear,
                MarketInput::Book {
                    side: lines_core::Side::Bid,
                    price: px(5999.75),
                    qty: Qty(50),
                },
                MarketInput::Book {
                    side: lines_core::Side::Ask,
                    price: px(6000.0),
                    qty: Qty(50),
                },
            ],
        );
        t.settle();
        let id = t.submit(
            Source::Dom,
            Instant::now(),
            TradeCommand::GroupPlace {
                group: "Evals".into(),
                order: lines_trading::GroupOrder::Order(lines_trading::OrderSpec {
                    account: AccountId::new("a"),
                    contract: es(),
                    side: lines_trading::Side::Buy,
                    qty: Qty(2),
                    kind: OrderKind::Market,
                }),
                // As a pane sends it: the members it saw.
                members: members.clone(),
            },
        );
        t.handle().advance_to(UtcMillis(open.0 + 1_000));
        t.settle();
        let s = t.cache.read();
        let (group, results) = s.group_result(id).expect("results kept");
        assert_eq!(group, "Evals");
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|m| m.result.is_ok()), "{results:?}");
        let p = s.position_in(&members, es()).expect("a position");
        assert_eq!(p.qty, 4);
        assert!(p.avg_price.is_some());
    }

    /// Reset paper account: one press only arms it; the second sends it, the core flattens,
    /// then the account is back at its starting balance, and (asked for) its journal is
    /// cleared once the reset happened.
    #[test]
    fn a_second_press_resets_a_paper_account_and_clears_its_journal() {
        let account = AccountId::new("paper");
        let t = trading(vec![AccountConfig::paper("paper", 50_000)]);
        let open = UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap();
        let book = |mid: f64| {
            vec![
                MarketInput::BookClear,
                MarketInput::Book {
                    side: lines_core::Side::Bid,
                    price: px(mid - 0.25),
                    qty: Qty(50),
                },
                MarketInput::Book {
                    side: lines_core::Side::Ask,
                    price: px(mid),
                    qty: Qty(50),
                },
            ]
        };
        t.handle().advance_to(open);
        t.handle().market(es(), book(6000.00));
        let buy = |qty| {
            TradeCommand::PlaceOrder(lines_trading::OrderSpec {
                account: account.clone(),
                contract: es(),
                side: lines_trading::Side::Buy,
                qty: Qty(qty),
                kind: lines_trading::OrderKind::Market,
            })
        };
        // A closed round trip (a journal trade), then a position left open.
        t.submit(Source::Dom, Instant::now(), buy(1));
        t.handle().advance_to(UtcMillis(open.0 + 100));
        t.submit(
            Source::Dom,
            Instant::now(),
            TradeCommand::Flatten {
                account: account.clone(),
                contract: None,
            },
        );
        t.handle().advance_to(UtcMillis(open.0 + 200));
        t.submit(Source::Dom, Instant::now(), buy(2));
        t.handle().advance_to(UtcMillis(open.0 + 300));
        t.handle().market(es(), book(5990.00));
        t.settle();
        t.journal.sync();
        assert_eq!(t.journal.snapshot().unwrap().trades.len(), 1);
        assert_eq!(
            t.cache.read().position(&account, es()).map(|p| p.qty),
            Some(2)
        );

        let pressed = Instant::now();
        let first = t
            .press_reset_at(&account, true, Source::Palette, pressed)
            .unwrap();
        assert!(
            first.is_some_and(
                |s| s.starts_with("Reset paper: flattens, then resets the balance to $50,000")
            ),
            "the first press only arms it"
        );
        assert!(t.reset_armed(&account, true));
        t.settle();
        assert_eq!(
            t.cache.read().position(&account, es()).map(|p| p.qty),
            Some(2)
        );

        // A second later (a double-click's second press wouldn't send it).
        assert_eq!(
            t.press_reset_at(
                &account,
                true,
                Source::Palette,
                pressed + Duration::from_secs(1)
            ),
            Ok(None)
        );
        t.handle().advance_to(UtcMillis(open.0 + 400));
        t.settle();
        t.journal.sync();
        let s = t.cache.read();
        assert!(!s.resetting(&account));
        assert_eq!(s.position(&account, es()).map_or(0, |p| p.qty), 0);
        let v = s.account(&account).unwrap();
        assert_eq!(v.balance, Money::whole(50_000));
        assert_eq!(v.day_pnl, Money::ZERO);
        drop(s);
        assert_eq!(
            t.journal.snapshot().unwrap().trades.len(),
            0,
            "its journal cleared, the flatten's trade too"
        );
    }

    /// Prop rules from settings reach the core at start: a tighter contract cap denies the
    /// next order, and the account's view reports the rules in force.
    #[test]
    fn prop_rules_from_settings_reach_the_core() {
        let mut cfg = AccountConfig::paper("paper", 50_000);
        let eod = lines_trading::rules::presets()
            .into_iter()
            .find(|p| p.daily_loss_limit == Some(1_000))
            .unwrap();
        cfg.rules = Some(eod.clone());
        let mut setup = paper_setup(vec![cfg]);
        setup.prop_rules.insert(
            "paper".into(),
            Some(lines_trading::rules::RulePreset {
                max_micro_contracts: Some(10),
                ..eod
            }),
        );
        let base = FeedConfig::new(FeedSource::Replay {
            path: "unused.lfr".into(),
            speed: 0.0,
            stop_at: None,
        });
        let t = Trading::start(setup, FeedRegistry::new(), base);
        let account = AccountId::new("paper");
        let id = t.submit(
            Source::Dom,
            Instant::now(),
            TradeCommand::PlaceOrder(OrderSpec {
                account: account.clone(),
                contract: es(),
                side: Side::Buy,
                qty: Qty(2),
                kind: OrderKind::Limit { price: px(5990.00) },
            }),
        );
        t.settle();
        let s = t.cache.read();
        let Some(Err(r)) = s.result(id) else {
            panic!("not denied: {:?}", s.result(id))
        };
        assert_eq!(r.code, RejectCode::PropRule, "{r:?}");
        assert_eq!(
            s.account(&account)
                .and_then(|v| v.limits.rules_in_force.as_ref())
                .and_then(|r| r.max_micro_contracts),
            Some(10)
        );
    }

    /// Roadmap 8b: guardrails from settings reach the core at start, a guardrail denial reaches
    /// the DOM header as a short reason, and a lockout reaches the cache.
    #[test]
    /// A replay's start (manual or market clock) rolls no trade date: looser prop rules from
    /// settings wait through startup's rebuilds and the first data, for the next session.
    fn looser_settings_wait_through_a_replay_start() {
        let mut cfg = AccountConfig::paper("paper", 50_000);
        let eod = lines_trading::rules::presets()
            .into_iter()
            .find(|p| p.daily_loss_limit == Some(1_000))
            .unwrap();
        cfg.rules = Some(lines_trading::rules::RulePreset {
            max_micro_contracts: Some(10),
            ..eod.clone()
        });
        let mut setup = paper_setup(vec![cfg]);
        assert_eq!(setup.clock, Clock::Manual);
        setup.prop_rules.insert("paper".into(), Some(eod));
        let base = FeedConfig::new(FeedSource::Replay {
            path: "unused.lfr".into(),
            speed: 0.0,
            stop_at: None,
        });
        let t = Trading::start(setup, FeedRegistry::new(), base);
        let account = AccountId::new("paper");
        t.settle();
        let waiting = |t: &Trading| {
            let s = t.cache.read();
            let v = s.account(&account).expect("the account's view");
            (
                v.limits.rules_pending.is_some(),
                v.limits
                    .rules_in_force
                    .as_ref()
                    .and_then(|r| r.max_micro_contracts),
            )
        };
        assert_eq!(waiting(&t), (true, Some(10)), "after startup");
        // The first data's time: still today's rules.
        t.advance_to(lines_core::UtcMillis::parse_iso("2026-11-05T15:00:00Z").unwrap());
        let id = t.submit(
            Source::Dom,
            Instant::now(),
            TradeCommand::PlaceOrder(OrderSpec {
                account: account.clone(),
                contract: es(),
                side: Side::Buy,
                qty: Qty(2),
                kind: OrderKind::Limit { price: px(5990.00) },
            }),
        );
        t.settle();
        let s = t.cache.read();
        let Some(Err(r)) = s.result(id) else {
            panic!("20 of 10 micros allowed: {:?}", s.result(id))
        };
        assert_eq!(r.code, RejectCode::PropRule, "{r:?}");
        drop(s);
        assert_eq!(waiting(&t), (true, Some(10)), "after the first data");
    }

    #[test]
    fn guardrails_from_settings_deny_and_report() {
        let mut setup = paper_setup(vec![AccountConfig::paper("paper", 50_000)]);
        setup.guardrails.insert(
            "paper".into(),
            Guardrails {
                max_position: Some(1),
                ..Default::default()
            },
        );
        let base = FeedConfig::new(FeedSource::Replay {
            path: "unused.lfr".into(),
            speed: 0.0,
            stop_at: None,
        });
        let t = Trading::start(setup, FeedRegistry::new(), base);
        let account = AccountId::new("paper");
        let id = t.submit(
            Source::Dom,
            Instant::now(),
            TradeCommand::PlaceOrder(OrderSpec {
                account: account.clone(),
                contract: es(),
                side: Side::Buy,
                qty: Qty(2),
                kind: OrderKind::Limit { price: px(5990.00) },
            }),
        );
        t.settle();
        let s = t.cache.read();
        let Some(Err(r)) = s.result(id) else {
            panic!("not denied: {:?}", s.result(id))
        };
        assert_eq!(r.code, RejectCode::Guardrail);
        let flash = s
            .flashes(&account, Some(es()), Instant::now())
            .next()
            .unwrap();
        assert_eq!(flash.kind.label(), "DENIED");
        assert_eq!(flash.message, "Max position: would be 2, your limit is 1");
        assert_eq!(s.guard(&account), None, "a denial, not a lockout");
        drop(s);
        // A lockout as the pump receives it: shown until it ends.
        let mut st = TradeState::default();
        let until = UtcMillis(1_800_000_000_000);
        st.apply(
            Event::Guardrail {
                account: account.clone(),
                state: GuardState::Cooldown,
                reason: Some("3 losses in a row".into()),
                until: Some(until),
            },
            Instant::now(),
        );
        assert_eq!(
            st.guard(&account),
            Some(&GuardView {
                state: GuardState::Cooldown,
                reason: Some("3 losses in a row".into()),
                until: Some(until),
            })
        );
        st.apply(
            Event::Guardrail {
                account: account.clone(),
                state: GuardState::Active,
                reason: None,
                until: None,
            },
            Instant::now(),
        );
        assert_eq!(st.guard(&account), None);
    }

    fn entry(account: &str, position: i64, best: (f64, f64)) -> EntryCtx {
        EntryCtx {
            account: AccountId::new(account),
            contract: es(),
            qty: Qty(2),
            position,
            bracket: None,
            tick: 25,
            best_bid: Some(px(best.0)),
            best_ask: Some(px(best.1)),
            last: Some(px(best.0)),
        }
    }

    fn armed() -> Arming {
        let mut a = Arming::default();
        a.apply(ArmEvent::Toggle, ArmPrefs::default());
        a
    }

    /// The UI command path end to end: DOM clicks (`dom_trade::click`) → `Trading::submit`
    /// → the core on its thread → the event pump → the cache the panes read. Market data is
    /// a replayed session, so the fills and P&L are exact.
    #[test]
    fn replayed_session_through_the_ui_command_path_fills_exactly() {
        let t = trading(vec![AccountConfig::paper("paper", 50_000)]);
        let account = AccountId::new("paper");
        let t0 = start().0;
        // Clicks at session times: buy 2 at 5999.50 (bid column), later sell 2 at 6000.75
        // (ask column). Grouping 1: the row's price is the click's price.
        let clicks = [
            (60, DomColumn::Bid, 5999.50),
            (200, DomColumn::Ask, 6000.75),
        ];
        let mut next = 0;
        for batch in batches("ui") {
            let inputs = from_events(&batch);
            let time = inputs.iter().find_map(|i| match i {
                MarketInput::Trade { time, .. } => Some(time.0),
                _ => None,
            });
            if let Some(time) = time {
                while next < clicks.len() && t0 + clicks[next].0 * 1000 <= time {
                    let (_, col, p) = clicks[next];
                    let pos = t.cache.read().position(&account, es()).map_or(0, |p| p.qty);
                    let cmd = dom_trade::click(
                        col,
                        px(p),
                        false,
                        armed(),
                        &entry("paper", pos, (5999.75, 6000.00)),
                    )
                    .expect("an armed click places an order");
                    t.submit(Source::Dom, Instant::now(), cmd);
                    t.settle();
                    next += 1;
                }
            }
            t.handle().market(es(), inputs);
        }
        t.settle();
        let s = t.cache.read();
        assert!(s.position(&account, es()).is_none(), "flat again");
        let a = s.account(&account).expect("account state");
        // +1.25 points × 2 × $50 = $125, minus 4 × $1.00 fees: exactly.
        assert_eq!(
            a.balance,
            Money::whole(50_000) + Money::whole(125) - Money::whole(4)
        );
        let filled: Vec<(i64, Option<f64>)> = s
            .finished
            .iter()
            .filter(|o| o.state == OrderState::Filled)
            .map(|o| (o.filled.0, o.avg_fill()))
            .collect();
        assert_eq!(
            filled,
            vec![(2, Some(599_950.0)), (2, Some(600_075.0))],
            "both clicks filled at their limit"
        );
        // The click → order-sent metric saw both.
        let (p50, p99, n) = t.handle().latency();
        assert_eq!(n, 2);
        assert!(p50.is_some() && p99.is_some());
    }

    #[test]
    fn flatten_and_cancel_all_work_while_risk_blocks_new_orders() {
        let mut cfg = AccountConfig::paper("paper", 50_000);
        cfg.limits = RiskLimits {
            max_position: Some(2),
            ..Default::default()
        };
        let t = trading(vec![cfg]);
        let account = AccountId::new("paper");
        let feed: Vec<_> = batches("risk");
        // The book and the first minute of trades.
        for b in feed.iter().take(60) {
            t.handle().market(es(), from_events(b));
        }
        let click = |col, p: f64, pos| {
            dom_trade::click(
                col,
                px(p),
                false,
                armed(),
                &entry("paper", pos, (5999.75, 6000.00)),
            )
            .unwrap()
        };
        // Buy 2 through the market (fills on the ask), and a resting buy that risk refuses
        // (position 2 + 2 open > max 2), and a resting sell above.
        t.submit(
            Source::Dom,
            Instant::now(),
            click(DomColumn::Bid, 6000.00, 0),
        );
        t.settle();
        for b in feed.iter().skip(60).take(2) {
            t.handle().market(es(), from_events(b));
        }
        t.settle();
        assert_eq!(
            t.cache.read().position(&account, es()).map(|p| p.qty),
            Some(2)
        );
        let refused = t.submit(
            Source::Dom,
            Instant::now(),
            click(DomColumn::Bid, 5999.00, 2),
        );
        let resting = t.submit(
            Source::Dom,
            Instant::now(),
            click(DomColumn::Ask, 6002.00, 2),
        );
        t.settle();
        for b in feed.iter().skip(62).take(2) {
            t.handle().market(es(), from_events(b));
        }
        t.settle();
        {
            let s = t.cache.read();
            assert!(
                matches!(s.result(refused), Some(Err(r)) if r.code == RejectCode::Risk),
                "{:?}",
                s.result(refused)
            );
            // The refusal shows inline at its price, in this contract's DOM.
            let f: Vec<_> = s.flashes(&account, Some(es()), Instant::now()).collect();
            assert_eq!(f.len(), 1);
            assert_eq!(f[0].price, Some(px(5999.00)));
            assert!(matches!(s.result(resting), Some(Ok(_))));
            assert_eq!(s.open_orders(&account, es()).count(), 1);
        }
        // Cancel All and Flatten as the header and hotkeys send them: never blocked.
        t.submit(
            Source::Hotkey,
            Instant::now(),
            TradeCommand::CancelAll {
                account: account.clone(),
                contract: Some(es()),
            },
        );
        t.submit(
            Source::Hotkey,
            Instant::now(),
            TradeCommand::Flatten {
                account: account.clone(),
                contract: Some(es()),
            },
        );
        t.settle();
        for b in feed.iter().skip(64).take(2) {
            t.handle().market(es(), from_events(b));
        }
        t.settle();
        let s = t.cache.read();
        assert_eq!(s.open_orders(&account, es()).count(), 0, "cancelled");
        assert!(s.position(&account, es()).is_none(), "flattened");
    }

    /// Click → order sent through the DOM's path: `dom_trade::click` builds the command,
    /// `Trading::submit` stamps it with the click's time and sends it; the core records the
    /// time to `Broker::request`. A click every millisecond, alternating a resting order and
    /// Cancel All. Returns (p50 µs, p99 µs, samples).
    fn dom_click_latency(clicks: usize) -> (Option<u64>, Option<u64>, usize) {
        let t = trading(vec![AccountConfig::paper("paper", 50_000)]);
        let account = AccountId::new("paper");
        for b in batches(&format!("latency-{clicks}")).iter().take(30) {
            t.handle().market(es(), from_events(b));
        }
        t.settle();
        let ctx = entry("paper", 0, (5999.75, 6000.00));
        for i in 0..clicks {
            let issued = Instant::now();
            let cmd = if i % 2 == 0 {
                dom_trade::click(DomColumn::Bid, px(5999.00), false, armed(), &ctx).unwrap()
            } else {
                TradeCommand::CancelAll {
                    account: account.clone(),
                    contract: Some(es()),
                }
            };
            t.submit(Source::Dom, issued, cmd);
            std::thread::sleep(Duration::from_millis(1));
        }
        t.settle();
        t.handle().latency()
    }

    /// The header's order buttons go the same way as ladder clicks: built by
    /// `dom_trade::quick`, submitted with the click's `Instant`, timed by the core. Join bid
    /// rests at the bid; Buy Mkt fills at the ask; Reverse flips long 2 to short 2.
    #[test]
    fn header_buttons_are_timed_and_reach_the_core() {
        use crate::dom_trade::{QuickOrder, quick};
        let t = trading(vec![AccountConfig::paper("paper", 50_000)]);
        let account = AccountId::new("paper");
        let feed = batches("buttons");
        for b in feed.iter().take(30) {
            t.handle().market(es(), from_events(b));
        }
        t.settle();
        // Fresh market data after each press, so time moves past the paper ack latency.
        let next = std::cell::Cell::new(30);
        let press = |q, pos| {
            let mut ctx = entry("paper", pos, (5999.75, 6000.00));
            ctx.qty = Qty(2);
            let cmd = quick(q, armed(), &ctx).expect("armed: an order");
            t.submit(Source::Dom, Instant::now(), cmd);
            t.settle();
            for b in feed.iter().skip(next.get()).take(2) {
                t.handle().market(es(), from_events(b));
            }
            next.set(next.get() + 2);
            t.settle();
        };
        press(QuickOrder::JoinBid, 0);
        let resting: Vec<_> = t
            .cache
            .read()
            .open_orders(&account, es())
            .cloned()
            .collect();
        assert_eq!(resting.len(), 1);
        assert_eq!(
            resting[0].kind,
            lines_trading::OrderKind::Limit { price: px(5999.75) }
        );
        t.submit(
            Source::Hotkey,
            Instant::now(),
            TradeCommand::CancelAll {
                account: account.clone(),
                contract: Some(es()),
            },
        );
        t.settle();
        press(QuickOrder::BuyMarket, 0);
        assert_eq!(
            t.cache.read().position(&account, es()).map(|p| p.qty),
            Some(2)
        );
        press(QuickOrder::Reverse, 2);
        assert_eq!(
            t.cache.read().position(&account, es()).map(|p| p.qty),
            Some(-2),
            "a reduce-only close and a separate opening"
        );
        // Every order the buttons sent (and the cancel) carried a click time to the core:
        // Reverse sent two, its close and its opening.
        let (_, _, n) = t.handle().latency();
        assert_eq!(n, 5);
        // Disarmed: nothing is built, so nothing is sent.
        assert!(
            quick(
                QuickOrder::BuyMarket,
                Arming::default(),
                &entry("paper", 0, (1.0, 2.0))
            )
            .is_err()
        );
    }

    /// Every DOM click is timed (behaviour only; the budget is the perf test below).
    #[test]
    fn dom_clicks_record_click_to_order_sent() {
        let (p50, p99, n) = dom_click_latency(40);
        assert!(n >= 40, "{n}");
        assert!(p50.is_some() && p99.is_some());
    }

    /// The budget: under 1 ms from the DOM click to the order leaving the core. Perf test, run
    /// alone in release: `cargo test --release -p lines-app --lib -- --ignored
    /// dom_click_latency_budget --nocapture`.
    #[test]
    #[ignore = "perf: wall-clock budget; run alone in release"]
    fn dom_click_latency_budget() {
        let (p50, p99, n) = dom_click_latency(1000);
        println!("DOM click -> order sent: p50 {p50:?} us, p99 {p99:?} us over {n} commands");
        assert!(p99.unwrap() < 1_000, "p99 {p99:?} us");
    }

    /// The journal through the real service: a scripted paper session (two round trips, one
    /// a scale-out with a resting limit filled by a print) arrives as closed trades with
    /// exact P&L and fees, MAE/MFE from the prints, and the fills' source.
    #[test]
    fn paper_round_trips_reach_the_journal() {
        let t = trading(vec![AccountConfig::paper("paper", 50_000)]);
        let start = UtcMillis::parse_iso("2026-11-05T15:00:00Z").unwrap();
        t.handle().advance_to(start);
        t.handle().market(
            es(),
            vec![
                MarketInput::BookClear,
                MarketInput::Book {
                    side: lines_core::Side::Bid,
                    price: px(5999.75),
                    qty: Qty(50),
                },
                MarketInput::Book {
                    side: lines_core::Side::Ask,
                    price: px(6000.00),
                    qty: Qty(50),
                },
            ],
        );
        let es_product = catalog::get(catalog::ES).unwrap();
        let a = AccountId::new("paper");
        let steps = parse_script(
            "buy 2 mkt; ack; print 5998.00; wait 30; sell 1 @ 6002.00; ack; print 6002.25; wait 30; sell 1 mkt; ack; \
             wait 60; sell 1 mkt; ack; buy 1 mkt; ack",
            &es_product,
            es(),
            &a,
        )
        .unwrap();
        t.run_script(&steps, start, 25);
        let snap = t.journal.snapshot().unwrap();
        let trades = &snap.trades;
        assert_eq!(trades.len(), 2, "{trades:#?}");
        let first = &trades[0];
        // Bought 2 at 6000.00 (the ask); sold 1 at 6002.00 (resting, filled by the 6002.25
        // print) and 1 at 5999.75 (the bid): +2.00 − 0.25 points = $87.50; $1 fees per side.
        assert_eq!(first.realized, lines_trading::Money::cents(8750));
        assert_eq!(first.fees, lines_trading::Money::cents(400));
        assert_eq!((first.max_qty, first.fills.len()), (2, 3));
        // Worst: 2 × −2.00 at the 5998.00 print; best: 2 × +2.25 at 6002.25.
        assert_eq!(first.mae, lines_trading::Money::cents(-20_000));
        assert_eq!(first.mfe, lines_trading::Money::cents(22_500));
        assert!(first.fills.iter().all(|f| f.source == Some(Source::Test)));
        // Short 1 at the bid, back at the ask: −0.25 points.
        assert_eq!(trades[1].side, lines_trading::Side::Sell);
        assert_eq!(trades[1].realized, lines_trading::Money::cents(-1250));
        assert_eq!(snap.open, 0);
    }

    /// A saved journal through the real service: a scripted round trip leaves one trade snapshot in
    /// `shots/` beside the journal, named in the saved line, with no account in either. An
    /// in-memory journal has no folder and takes none.
    #[test]
    fn a_saved_journals_trade_leaves_a_chart_file() {
        let dir = lines_core::scratch::Scratch::new("trading-shots");
        let mut setup = paper_setup(vec![AccountConfig::paper("ACCT-DISTINCTIVE-42", 50_000)]);
        setup.journal = Some((dir.join("mock.jsonl"), "mock".to_owned()));
        let t = trading_with(setup);
        assert_eq!(t.shots_dir.as_deref(), Some(dir.join("shots").as_path()));
        let start = UtcMillis::parse_iso("2026-11-05T15:00:00Z").unwrap();
        t.handle().advance_to(start);
        t.handle().market(
            es(),
            vec![
                MarketInput::BookClear,
                MarketInput::Book {
                    side: lines_core::Side::Bid,
                    price: px(5999.75),
                    qty: Qty(50),
                },
                MarketInput::Book {
                    side: lines_core::Side::Ask,
                    price: px(6000.00),
                    qty: Qty(50),
                },
            ],
        );
        let product = catalog::get(catalog::ES).unwrap();
        let a = AccountId::new("ACCT-DISTINCTIVE-42");
        let steps = parse_script(
            "buy 1 mkt; ack; wait 30; sell 1 mkt; ack",
            &product,
            es(),
            &a,
        )
        .unwrap();
        t.run_script(&steps, start, 25);
        assert!(t.journal.flush(Duration::from_secs(30)));
        let snap = t.journal.snapshot().unwrap();
        let name = &snap.trades[0].screenshots[0];
        assert!(!name.contains("DISTINCTIVE") && !name.contains('/') && !name.contains('\\'));
        let svg = std::fs::read_to_string(dir.join("shots").join(name)).unwrap();
        assert!(svg.contains("No chart data"), "no pane followed: {svg}");
        assert!(!svg.contains("DISTINCTIVE"), "{svg}");
        assert!(svg.contains(">PAPER  ·  "), "the kind, in words: {svg}");
        let line = std::fs::read_to_string(dir.join("mock.jsonl")).unwrap();
        assert!(
            line.contains(&format!("\"screenshots\":[\"{name}\"]")),
            "{line}"
        );
        drop(t);

        let memory = trading(vec![AccountConfig::paper("paper", 50_000)]);
        assert_eq!(memory.shots_dir, None);
    }

    /// Review round 2: the core reports positions on every market batch while one is open.
    /// Those must not republish the journal (the pane would re-format every row per batch);
    /// only opening, closing or editing a trade does.
    #[test]
    fn market_batches_with_an_open_position_dont_republish_the_journal() {
        let t = trading(vec![AccountConfig::paper("paper", 50_000)]);
        let start = UtcMillis::parse_iso("2026-11-05T15:00:00Z").unwrap();
        t.handle().advance_to(start);
        let book = |bid: f64, ask: f64| {
            vec![
                MarketInput::BookClear,
                MarketInput::Book {
                    side: lines_core::Side::Bid,
                    price: px(bid),
                    qty: Qty(50),
                },
                MarketInput::Book {
                    side: lines_core::Side::Ask,
                    price: px(ask),
                    qty: Qty(50),
                },
            ]
        };
        t.handle().market(es(), book(5999.75, 6000.00));
        let es_product = catalog::get(catalog::ES).unwrap();
        let a = AccountId::new("paper");
        let open = parse_script("buy 1 mkt; ack", &es_product, es(), &a).unwrap();
        // `future SYM` moves the rest of a script to that product's front month, priced on its
        // own grid; an unknown symbol is refused.
        let nq = catalog::get(catalog::NQ).unwrap();
        let several = parse_script(
            "future NQ; print 21000.25; buy 1 mkt",
            &es_product,
            es(),
            &a,
        )
        .unwrap();
        assert!(several.iter().any(|s| matches!(
            s,
            Step::Print(k, _, _) if Some(*k) == lines_feed::front_month(&nq, None)
        )));
        assert!(parse_script("future XX", &es_product, es(), &a).is_err());
        t.run_script(&open, start, 25);
        let opened = t.journal.revision();
        assert_eq!(t.journal.snapshot().unwrap().open, 1);
        for i in 0..20 {
            let p = 6000.00 + f64::from(i) * 0.25;
            let mut batch = book(p - 0.25, p);
            batch.push(MarketInput::Trade {
                time: UtcMillis(start.0 + 100 + i64::from(i)),
                price: px(p),
                qty: Qty(1),
            });
            t.handle().market(es(), batch);
        }
        t.settle();
        assert_eq!(
            t.journal.revision(),
            opened,
            "market batches (and the core's position reports) don't publish"
        );
        let close = parse_script("sell 1 mkt; ack", &es_product, es(), &a).unwrap();
        t.run_script(&close, UtcMillis(start.0 + 1_000), 25);
        assert!(t.journal.revision() > opened, "a close publishes");
        let snap = t.journal.snapshot().unwrap();
        assert_eq!((snap.trades.len(), snap.open), (1, 0));
        assert!(
            snap.trades[0].mfe > lines_trading::Money::ZERO,
            "MAE/MFE still follow"
        ); // The script's `tag` tags the newest closed trade (the journal's by-tag view).
        let tag = parse_script("tag A+,breakout", &es_product, es(), &a).unwrap();
        t.run_script(&tag, UtcMillis(start.0 + 2_000), 25);
        assert_eq!(
            t.journal.snapshot().unwrap().trades[0].tags,
            ["A+", "breakout"]
        );
    }

    /// `guard news warn|block|flatten` sets the account's news blackout (screenshots).
    #[test]
    fn scripts_set_a_news_blackout() {
        let es_product = catalog::get(catalog::ES).unwrap();
        let a = AccountId::new("paper");
        let steps = parse_script("guard news block", &es_product, es(), &a).unwrap();
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Command(TradeCommand::SetGuardrails { guardrails, .. })
                    if guardrails.news.map(|n| n.action)
                        == Some(lines_trading::news::NewsAction::Block)
            )),
            "{steps:?}"
        );
        assert!(parse_script("guard news loud", &es_product, es(), &a).is_err());
    }

    /// `guard pause S | afterloss N | ratchet on|off` set the anti-tilt guardrails.
    #[test]
    fn scripts_set_the_anti_tilt_guardrails() {
        let es_product = catalog::get(catalog::ES).unwrap();
        let a = AccountId::new("paper");
        let steps = parse_script(
            "guard pause 30; guard afterloss 1; guard ratchet on",
            &es_product,
            es(),
            &a,
        )
        .unwrap();
        let last = steps
            .iter()
            .rev()
            .find_map(|s| match s {
                Step::Command(TradeCommand::SetGuardrails { guardrails, .. }) => Some(guardrails),
                _ => None,
            })
            .expect("guardrails set");
        assert_eq!(last.loss_cooldown_secs, Some(30));
        assert_eq!(last.post_loss_max_qty, Some(1));
        assert!(last.ratchet_stops);
        assert!(parse_script("guard ratchet maybe", &es_product, es(), &a).is_err());
        assert!(parse_script("guard pause soon", &es_product, es(), &a).is_err());
        assert!(parse_script("guard pause -5", &es_product, es(), &a).is_err());
        assert!(parse_script("guard afterloss 0", &es_product, es(), &a).is_err());
    }

    /// The DOM's switch counts the instances armed on its account: not paused or stopped ones,
    /// not another account's, not one removed.
    #[test]
    fn strategies_armed_counts_per_account() {
        let (a, b) = (AccountId::new("paper"), AccountId::new("paper-eval"));
        let mut s = TradeState::default();
        let event = |id, account: &AccountId, state, removed| Event::Strategy {
            id: StrategyId(id),
            account: account.clone(),
            state,
            reason: None,
            removed,
        };
        let now = Instant::now();
        assert_eq!(s.strategies_armed(&a), 0);
        s.apply(event(1, &a, StrategyState::Armed, false), now);
        s.apply(event(2, &a, StrategyState::Armed, false), now);
        s.apply(event(3, &b, StrategyState::Armed, false), now);
        s.apply(event(4, &a, StrategyState::Disarmed, false), now);
        assert_eq!((s.strategies_armed(&a), s.strategies_armed(&b)), (2, 1));
        s.apply(event(1, &a, StrategyState::Paused, false), now);
        assert_eq!(s.strategies_armed(&a), 1);
        s.apply(event(2, &a, StrategyState::Stopped, true), now);
        assert_eq!(s.strategies_armed(&a), 0);
    }

    #[test]
    fn scripts_parse_into_commands() {
        let es_product = catalog::get(catalog::ES).unwrap();
        let a = AccountId::new("paper");
        let steps = parse_script(
            "buy 2 mkt; ack; buy 1 @ 5999.50 bracket 8/16; sell 1 stop 5990.00; account paper-eval; flatten",
            &es_product,
            es(),
            &a,
        )
        .unwrap();
        assert_eq!(steps.len(), 6);
        assert_eq!(steps[1], Step::Ack);
        let Step::Command(TradeCommand::PlaceBracket(b)) = &steps[2] else {
            panic!("{:?}", steps[2])
        };
        assert_eq!(b.take_profit, Some(px(5999.50 + 4.0)));
        assert_eq!(b.stop_loss, Some(px(5999.50 - 2.0)));
        // `exit`: an exit for the open position (reduce-only).
        let exit = parse_script("sell 2 stop 5990.00 exit", &es_product, es(), &a).unwrap();
        assert!(matches!(
            &exit[0],
            Step::Command(TradeCommand::PlaceExit(o)) if o.qty.0 == 2 && o.side == Side::Sell
        ));
        assert!(matches!(
            &steps[5],
            Step::Command(TradeCommand::Flatten { account, .. }) if account.0 == "paper-eval"
        ));
        for bad in [
            "buy 1 @ 5999.10",
            "buy x mkt",
            "hold 1",
            "buy 1 mkt bracket 8/16",
        ] {
            assert!(parse_script(bad, &es_product, es(), &a).is_err(), "{bad}");
        }
        // `strategy N` adds a valid instance, arms it and sends what follows as it.
        let steps = parse_script(
            "strategy 3; buy 1 mkt; manual; halt 3",
            &es_product,
            es(),
            &a,
        )
        .unwrap();
        let Step::Command(TradeCommand::AddStrategy(cfg)) = &steps[1] else {
            panic!("{:?}", steps[1])
        };
        assert_eq!(cfg.limits.validate(), Ok(()));
        assert_eq!(cfg.contract, es());
        assert_eq!(
            steps[3],
            Step::Source(Source::Strategy(lines_trading::StrategyId(3)))
        );
        assert!(matches!(
            steps.last(),
            Some(Step::Command(TradeCommand::PauseStrategy { reason, .. }))
                if reason == lines_trading::strategy::DAILY_LOSS
        ));
    }
}

#[cfg(test)]
#[path = "trading_venue_tests.rs"]
pub(crate) mod venue_tests;

#[cfg(test)]
#[path = "copier_host_tests.rs"]
mod copier_host_tests;

#[path = "group_fanout.rs"]
mod group_fanout;
pub use group_fanout::NO_ANSWER;
