//! The automatic trade journal (roadmap 8c, phase 1): trades built from the fill stream, with
//! exact P&L, MAE/MFE, tags and notes, statistics ([`stats`]) and an append-only file
//! ([`store`]).
//!
//! **A trade** is one round trip per account and contract, flat → position → flat, the same
//! definition the guardrails count ([`RoundTrip`]): partial fills, adds and scale-outs stay in
//! one trade; a reversal (long → short in one fill) closes one trade and opens the next, the
//! fill's quantity and fee split between them (the fee pro rata, the remainder to the closing
//! side, so nothing is lost or invented).
//!
//! - **Exact money.** Realized P&L comes from the journal's own FIFO lots ([`Position`], the
//!   core's algorithm), so it is exact and also right for fills the core learned of by
//!   reconciliation (which carry no P&L of their own). Fees are the fills' fees.
//! - **Never double-counted.** Fills are keyed by their `trade_id`; a fill seen again in this
//!   run (a reconciled fill re-reported, the same execution delivered twice) is ignored. A
//!   broker account's ([`Journal::add_venue`]) execution ids are the broker's own and stable,
//!   so for those accounts a fill whose id a saved trade already holds is ignored too (a
//!   reconnect or restart that reports an execution again). Reconciled fills (`recon-…`, made
//!   by the core when it learned of a fill without its execution) never count as known across
//!   runs: their ids come from Lines' order ids, which restart. Paper ids aren't unique across
//!   runs either (paper order ids restart when the paper file is reset), so paper dedupes
//!   within a run only; the core never re-emits an earlier run's paper fills.
//! - **Fees**: the fill's fee as the broker reports it. A broker that doesn't report fees
//!   ([`crate::extension::BrokerExtension::reports_fees`]), and every reconciled fill, gets the
//!   product fee table's fee ([`FeeTable`]) when its fee is zero, marked
//!   [`TradeFill::fee_estimated`] so the pane and the CSV can say so.
//! - **MAE/MFE** (maximum adverse/favorable excursion): the worst and best the open trade's
//!   P&L (realized so far plus open, before fees) got while it was open, from the same market
//!   batches the paper broker sees (trade and last prices) and the fills themselves; plus the
//!   price range seen, for excursions in ticks from the average entry. A broker account's
//!   fills aren't Lines' market data, so its trade is measured only when Lines' own prints of
//!   the contract cover the whole trade: a print within [`FEED_GAP_MS`] before or after the
//!   entry and no longer gap until the exit. Otherwise (no pane on the contract, a stale feed,
//!   a replay's prices) the trade says [`Trade::excursion_unavailable`] and its MAE/MFE are
//!   never shown, rather than a guess from its fills. A trade seeded after a restart (its entry
//!   unknown) is unavailable too. A broker trade judged this way says so
//!   ([`Trade::cover_checked`]); one saved by an older build without that check loads as
//!   unavailable once its account is known to be a broker's ([`Journal::add_venue`]). An
//!   unavailable trade is measured later from stored or fetched prints that cover it
//!   ([`measure`], the same rule), and the result saved as an [`Edit`] carrying an
//!   [`Excursion`] (an optional field of the existing edit record).
//! - **Repairs**: the journal asks the snapshot thread ([`ShotMsg::Repair`]) to redraw a
//!   snapshot drawn without data and to measure an unavailable trade, at start for its recent
//!   trades, when a broker's accounts join, as an unmeasured trade closes, and when the app
//!   asks ([`JournalShared::repair`]); the answers come back as [`MeasureSink`] messages.
//! - **Source of each fill**: the source of the command that created its order (DOM, chart,
//!   hotkey, rule, …), learned from the command results in the same stream.
//! - **Trade date**: the session's trade date of the entry (`disk::partition::trade_date`).
//! - **Open trades** live only in memory. After a restart a position the journal didn't see
//!   open is seeded from the core's position report and its trade is marked `incomplete`.
//!
//! **Trade snapshots** (phase 2): a saved journal names one file per trade as it closes and
//! asks for it ([`ShotRequest`]). The name goes into [`Trade::screenshots`] and so is saved with
//! the trade (an optional field: no format change). The journal only names and asks; the app
//! draws the file on its own thread. A trade loaded from the file or seeded from a position
//! asks for nothing.
//!
//! [`Journal`] is pure: no I/O, no clock. It runs on its own thread ([`JournalShared`]): the
//! trading thread only sends it messages ([`JournalObserver`]), and the UI reads a published
//! snapshot (an `Arc` swapped in; no lock is held while formatting), so the journal never
//! shares a lock with the trading core or holds one the UI waits on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use lines_core::{CivilDate, ContractKey, Price, Qty, UtcMillis};
use serde::{Deserialize, Serialize};

use crate::command::Source;
use crate::event::{Event, FillEvent, PositionView};
use crate::guardrails::RoundTrip;
use crate::market::MarketInput;
use crate::position::Position;
use crate::service::Observer;
use crate::types::{
    AccountId, ContractSpec, Money, OrderId, Side, contract_serde, price_serde, qty_serde,
    time_serde,
};

pub mod stats;
pub mod store;
pub mod what_if;

/// One fill as part of a trade (a reversal's fill appears in both trades, split).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeFill {
    /// The broker's execution id (`recon-…` for reconciled fills).
    pub trade_id: String,
    #[serde(with = "time_serde")]
    pub at: UtcMillis,
    pub side: Side,
    #[serde(with = "price_serde")]
    pub price: Price,
    #[serde(with = "qty_serde")]
    pub qty: Qty,
    pub fee: Money,
    /// Where the order came from; `None` if the journal didn't see its command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconciled: bool,
    /// `fee` is the product fee table's, not the broker's (it reported none).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fee_estimated: bool,
}

/// A round trip.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Trade {
    /// Unique in the journal: the first fill's `trade_id` (a reversal's second trade adds
    /// `/r`; a trade seeded after a restart starts `seed-`), `@` the entry time in ms, and
    /// `#n` if that still collides. Edits refer to it.
    pub id: String,
    pub account: AccountId,
    #[serde(with = "contract_serde")]
    pub contract: ContractKey,
    /// The position's side: `Buy` = long.
    pub side: Side,
    #[serde(with = "time_serde")]
    pub entry_time: UtcMillis,
    #[serde(with = "time_serde")]
    pub exit_time: UtcMillis,
    #[serde(with = "date_serde")]
    pub trade_date: CivilDate,
    /// Largest open quantity.
    pub max_qty: i64,
    /// Opening fills: quantity and Σ price × quantity (exact; average = value / qty).
    pub entry_qty: i64,
    pub entry_value: i128,
    /// Closing fills, likewise.
    pub exit_qty: i64,
    pub exit_value: i128,
    /// Realized P&L before fees (exact).
    pub realized: Money,
    pub fees: Money,
    /// Worst and best P&L while open (realized + open, before fees): `mae <= 0 <= mfe`.
    pub mae: Money,
    pub mfe: Money,
    /// Price range seen while open (fills and market prices).
    #[serde(with = "price_serde")]
    pub low: Price,
    #[serde(with = "price_serde")]
    pub high: Price,
    pub fills: Vec<TradeFill>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// The trade snapshot's file name in the `shots/` folder beside the journal (roadmap 8c
    /// phase 2): a name, never a path (a path would hold the OS user name). Named when asked
    /// for: the file can be missing if drawing it failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub screenshots: Vec<String>,
    /// Opened before the journal saw it (seeded from a position after a restart): the entry
    /// side is approximate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
    /// Lines' market data didn't cover the trade (see the module docs): `mae` and `mfe` (and
    /// `low`/`high`) hold only what was seen and are never shown as the trade's excursion.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excursion_unavailable: bool,
    /// A broker trade whose MAE/MFE were judged by the coverage rule (measured or not). A
    /// broker trade without it was saved by an older build, from its fills alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cover_checked: bool,
}

/// MAE/MFE measured after the fact ([`measure`]), with the price range they saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excursion {
    pub mae: Money,
    pub mfe: Money,
    #[serde(with = "price_serde")]
    pub low: Price,
    #[serde(with = "price_serde")]
    pub high: Price,
}

/// MAE/MFE of `t` from `prints` (time, price; any order), by the journal's coverage rule: a
/// print within [`FEED_GAP_MS`] before or after the entry, no longer gap between prints (or the
/// last print and the exit) until the exit. `None` when they don't cover it, for a trade seeded
/// after a restart, or a product the catalog doesn't know. Exact: the trade's own FIFO lots,
/// fills applied in time order with the prints between them.
pub fn measure(t: &Trade, prints: &[(UtcMillis, Price)]) -> Option<Excursion> {
    if t.incomplete || t.fills.is_empty() {
        return None;
    }
    let product = lines_feed::catalog::get(t.contract.product)?;
    let spec = ContractSpec::new(product, t.contract, Money::ZERO)?;
    let (entry, exit) = (t.entry_time.0, t.exit_time.0);
    let mut ps: Vec<(UtcMillis, Price)> = prints
        .iter()
        .copied()
        .filter(|(at, _)| at.0 >= entry - FEED_GAP_MS && at.0 <= exit)
        .collect();
    ps.sort_by_key(|(at, _)| at.0);
    // Coverage.
    let mut last: Option<i64> = None;
    for (at, _) in &ps {
        if at.0 >= entry {
            let from = last.map_or(entry, |l| l.max(entry - FEED_GAP_MS));
            if at.0 - from > FEED_GAP_MS {
                return None;
            }
        }
        last = Some(at.0);
    }
    let last = last?;
    if exit - last > FEED_GAP_MS {
        return None;
    }
    // Replay: fills and in-span prints in time order (a fill first at the same instant).
    let mut fills: Vec<&TradeFill> = t.fills.iter().collect();
    fills.sort_by_key(|f| f.at.0);
    let mut pos = Position::default();
    let mut realized = Money::ZERO;
    let (mut mae, mut mfe) = (Money::ZERO, Money::ZERO);
    let (mut low, mut high) = (t.fills[0].price, t.fills[0].price);
    let mut see = |pos: &Position, realized: Money, p: Price| {
        low = Price(low.0.min(p.0));
        high = Price(high.0.max(p.0));
        let r = realized + spec.money(pos.unrealised(p), 1);
        mae = mae.min(r);
        mfe = mfe.max(r);
    };
    let mut fi = fills.into_iter().peekable();
    for (at, p) in ps.iter().filter(|(at, _)| at.0 >= entry) {
        while let Some(f) = fi.next_if(|f| f.at.0 <= at.0) {
            realized += spec.money(pos.apply_fill(f.side, f.price, f.qty), 1);
            see(&pos, realized, f.price);
        }
        if pos.qty() != 0 {
            see(&pos, realized, *p);
        }
    }
    for f in fi {
        realized += spec.money(pos.apply_fill(f.side, f.price, f.qty), 1);
        see(&pos, realized, f.price);
    }
    Some(Excursion {
        mae,
        mfe,
        low,
        high,
    })
}

impl Trade {
    /// Realized P&L after fees.
    pub fn net(&self) -> Money {
        self.realized - self.fees
    }

    /// Some of the fees are the product fee table's, not the broker's.
    pub fn fees_estimated(&self) -> bool {
        self.fills.iter().any(|f| f.fee_estimated)
    }

    /// MAE and MFE, when measured.
    pub fn excursion(&self) -> Option<(Money, Money)> {
        (!self.excursion_unavailable).then_some((self.mae, self.mfe))
    }

    /// Average entry price (price units; display).
    pub fn avg_entry(&self) -> Option<f64> {
        (self.entry_qty > 0).then(|| self.entry_value as f64 / self.entry_qty as f64)
    }

    pub fn avg_exit(&self) -> Option<f64> {
        (self.exit_qty > 0).then(|| self.exit_value as f64 / self.exit_qty as f64)
    }

    fn dir(&self) -> f64 {
        self.side.sign() as f64
    }

    /// Ticks captured per contract: (average exit − average entry) in the trade's direction.
    pub fn ticks(&self, tick: i64) -> Option<f64> {
        Some((self.avg_exit()? - self.avg_entry()?) * self.dir() / tick.max(1) as f64)
    }

    /// MAE and MFE in ticks per contract at the trade's largest size: the position's dollars over
    /// what one tick was worth at `max_qty`, so dollars = ticks × quantity × tick value on every
    /// trade. Not a price excursion: `low` and `high` include prices from before a later add, and
    /// a contract held for only part of the move would make them disagree with the dollars.
    pub fn excursion_ticks(&self, product: &lines_core::Product) -> Option<(f64, f64)> {
        let (mae, mfe) = self.excursion()?;
        let spec = ContractSpec::new(product.clone(), self.contract, Money::ZERO)?;
        let per_tick = spec.money(i128::from(spec.tick()), i128::from(self.max_qty));
        (per_tick.0 > 0).then(|| {
            (
                mae.0 as f64 / per_tick.0 as f64,
                mfe.0 as f64 / per_tick.0 as f64,
            )
        })
    }

    pub fn duration_ms(&self) -> i64 {
        (self.exit_time.0 - self.entry_time.0).max(0)
    }
}

/// A user edit of a trade's tags and note (saved as its own record; the last one wins).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    pub id: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub note: String,
    /// MAE/MFE measured after the trade closed ([`measure`]); older builds ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excursion: Option<Excursion>,
}

/// What the journal file holds after its header, one per line: `{"trade":{…}}` or
/// `{"edit":{…}}`. Externally tagged on purpose: serde's internally tagged enums buffer their
/// content, which can't hold the `i128` of `Money`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Record {
    Trade(Box<Trade>),
    Edit(Edit),
}

/// A trade snapshot to draw now: its file name, and the trade as it closed with its ids,
/// account, tags and note blanked (a broker's ids can hold the account; the drawing can't write
/// what it was never given). `account` is for looking up the account's kind only (the file says
/// PAPER or LIVE in words); it is never drawn.
#[derive(Clone, Debug)]
pub struct ShotRequest {
    pub file: String,
    pub trade: Trade,
    pub account: AccountId,
}

/// Where a repair's measurement goes: back to the journal thread. Weak: a snapshot thread still
/// holding one never keeps the journal (or its thread) alive.
#[derive(Clone)]
pub struct MeasureSink(std::sync::Weak<JournalShared>);

impl std::fmt::Debug for MeasureSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MeasureSink")
    }
}

impl MeasureSink {
    /// The trade `id` measured (applied and saved on the journal thread).
    pub fn send(&self, id: String, x: Excursion) {
        if let Some(j) = self.0.upgrade() {
            let _ = j.tx.send(Msg::Measured(id, x));
        }
    }
}

/// Mend a closed trade: draw its snapshot again if the file was drawn without data (or is
/// missing), and measure its MAE/MFE if they are unavailable.
#[derive(Debug)]
pub struct Repair {
    /// The snapshot to redraw if it lacks data (`ShotRequest`'s blanked trade).
    pub shot: Option<ShotRequest>,
    /// The trade to measure (its id kept: the answer names it; never drawn).
    pub measure: Option<Trade>,
    pub sink: MeasureSink,
    /// Asked for by the trader (a "view" of a snapshot without data): first in line.
    pub asked: bool,
}

/// What the journal thread sends the thread that draws trade snapshots.
#[derive(Debug)]
pub enum ShotMsg {
    Take(Box<ShotRequest>),
    Repair(Box<Repair>),
    /// Reply once everything sent before is written or given up on (quitting).
    Flush(Sender<()>),
}

/// The request to draw `t`'s snapshot into `file`: the trade with its ids, account, tags and note
/// blanked (the account kept beside it for its kind only).
pub fn shot_request(t: &Trade, file: String) -> ShotRequest {
    let mut trade = t.clone();
    let account = std::mem::replace(&mut trade.account, AccountId::new(""));
    trade.id.clear();
    trade.tags.clear();
    trade.note.clear();
    for f in &mut trade.fills {
        f.trade_id.clear();
    }
    ShotRequest {
        file,
        trade,
        account,
    }
}

/// A trade snapshot's file name: the trade date and a 64-bit FNV-1a of the trade id (stable across
/// builds and platforms; the name is saved). The id itself can hold an account (a broker's
/// fill ids), so it never appears.
pub fn shot_file_name(trade_date: CivilDate, id: &str) -> String {
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{trade_date}-{hash:016x}.svg")
}

/// Whether a saved name is a plain trade snapshot file name: a damaged or edited journal line must
/// not name a file elsewhere for the app to open.
pub fn is_shot_file_name(name: &str) -> bool {
    name.strip_suffix(".svg").is_some_and(|stem| {
        !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// The longest a broker account's trade may go without one of Lines' own prints of its contract
/// (between two prints, or a print and a fill) and still have its MAE/MFE measured.
pub const FEED_GAP_MS: i64 = 120_000;

/// A trade in progress.
#[derive(Clone, Debug)]
struct Open {
    trade: Trade,
    pos: Position,
    spec: ContractSpec,
    /// A broker account's trade: measured only while Lines' prints cover it.
    venue: bool,
    /// The latest of Lines' timed prints of the contract this trade has seen (one from just
    /// before the entry counts).
    last_print: Option<UtcMillis>,
}

impl Open {
    /// A timed print of the contract, or a fill's time (`fill`): a gap longer than
    /// [`FEED_GAP_MS`] since the last print, or from the entry to the first, leaves the trade
    /// unmeasured.
    fn covered_to(&mut self, at: UtcMillis, fill: bool) {
        if !self.venue {
            return;
        }
        // A late print from long before the entry (a backfill) covers nothing.
        if !fill && at.0 < self.trade.entry_time.0 - FEED_GAP_MS {
            return;
        }
        let from = self.last_print.unwrap_or(self.trade.entry_time);
        if at.0 - from.0 > FEED_GAP_MS {
            self.trade.excursion_unavailable = true;
        }
        if !fill {
            self.last_print = Some(UtcMillis(from.0.max(at.0)));
        }
    }

    /// Running P&L at `mark` (realized so far + open, before fees).
    fn running(&self, mark: Price) -> Money {
        self.trade.realized + self.spec.money(self.pos.unrealised(mark), 1)
    }

    fn saw(&mut self, p: Price) {
        let t = &mut self.trade;
        t.low = Price(t.low.0.min(p.0));
        t.high = Price(t.high.0.max(p.0));
        let r = self.running(p);
        let t = &mut self.trade;
        if r < t.mae {
            t.mae = r;
        }
        if r > t.mfe {
            t.mfe = r;
        }
    }
}

/// Order sources remembered (cleared when exceeded; a fill follows its command quickly).
const MAX_SOURCES: usize = 16_384;

#[derive(Default)]
pub struct Journal {
    open: BTreeMap<(AccountId, ContractKey), Open>,
    closed: Vec<Trade>,
    by_id: HashMap<String, usize>,
    /// Fill ids already counted in this run, by account (two brokers' ids can meet).
    seen: HashSet<(AccountId, String)>,
    /// Each order's command source (from the command results).
    sources: HashMap<OrderId, Source>,
    specs: HashMap<ContractKey, ContractSpec>,
    /// Accounts whose trades take no MAE/MFE from market batches (a broker venue's accounts
    /// while the app's prices aren't that venue's market: a replay or the mock).
    unmarked: HashSet<AccountId>,
    /// Whether trades closing from now on get a trade snapshot.
    shots: bool,
    /// Screenshots asked for and not yet taken by [`Journal::take_shot_requests`].
    shot_requests: Vec<ShotRequest>,
    /// Broker accounts ([`Journal::add_venue`]): stable fill ids, MAE/MFE only where Lines'
    /// prints cover a trade.
    venue: HashSet<AccountId>,
    /// Broker accounts whose fills carry no fee of their own.
    estimate_fees: HashSet<AccountId>,
    fee_table: FeeTable,
    /// Execution ids of the saved trades' fills (reconciled ones left out), by account.
    saved: HashSet<(AccountId, String)>,
    /// When each contract's latest timed print was (Lines' market data).
    feed_at: HashMap<ContractKey, UtcMillis>,
}

/// The product fee table: a fee per contract (quantity unit) per side by product id, and one for
/// every other product (the paper broker's, [`crate::PaperConfig`]). The journal puts it on
/// fills a broker reported no fee for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeeTable {
    pub fees: BTreeMap<u32, Money>,
    pub default_fee: Money,
}

impl FeeTable {
    pub fn of(cfg: &crate::PaperConfig) -> FeeTable {
        FeeTable {
            fees: cfg.fees.clone(),
            default_fee: cfg.default_fee,
        }
    }

    /// The fee for `qty` of `contract`.
    pub fn fee(&self, contract: ContractKey, qty: Qty) -> Money {
        let per = self
            .fees
            .get(&contract.product.0)
            .copied()
            .unwrap_or(self.default_fee);
        Money(per.0 * i128::from(qty.0))
    }
}

impl Journal {
    pub fn new() -> Journal {
        Journal::default()
    }

    /// Rebuild from saved records (trades and edits, in file order; the last edit wins).
    pub fn from_records(records: impl IntoIterator<Item = Record>) -> Journal {
        let mut j = Journal::new();
        for r in records {
            j.apply(r);
        }
        j
    }

    /// A saved record: a closed trade or an edit.
    pub fn apply(&mut self, r: Record) {
        match r {
            Record::Trade(t) => {
                for f in t
                    .fills
                    .iter()
                    .filter(|f| !f.reconciled && !f.trade_id.is_empty())
                {
                    self.saved.insert((t.account.clone(), f.trade_id.clone()));
                }
                self.push_closed(*t)
            }
            Record::Edit(e) => {
                let _ = self.edit(e);
            }
        }
    }

    /// Trades closing from now on get a trade snapshot (or not).
    pub fn set_shots(&mut self, on: bool) {
        self.shots = on;
    }

    /// The screenshots asked for since the last call, oldest first.
    pub fn take_shot_requests(&mut self) -> Vec<ShotRequest> {
        std::mem::take(&mut self.shot_requests)
    }

    /// Drop every trade of `account`, closed and open: a paper account reset with its journal
    /// cleared. Other accounts' trades, and their edits, stay. Returns how many closed trades went.
    pub fn clear_account(&mut self, account: &AccountId) -> usize {
        let before = self.closed.len();
        self.closed.retain(|t| &t.account != account);
        self.by_id = self
            .closed
            .iter()
            .enumerate()
            .map(|(i, t)| (t.id.clone(), i))
            .collect();
        self.open.retain(|(a, _), _| a != account);
        before - self.closed.len()
    }

    /// Closed trades, in the order they closed.
    pub fn trades(&self) -> &[Trade] {
        &self.closed
    }

    pub fn trade(&self, id: &str) -> Option<&Trade> {
        self.by_id.get(id).map(|&i| &self.closed[i])
    }

    /// Trades still open (oldest first by entry).
    pub fn open_trades(&self) -> impl Iterator<Item = &Trade> {
        self.open.values().map(|o| &o.trade)
    }

    /// Set a closed trade's tags and note. Tags are trimmed, empty ones dropped, duplicates
    /// removed (first kept). `None` if there is no such trade.
    pub fn edit(&mut self, mut e: Edit) -> Option<Edit> {
        let i = *self.by_id.get(&e.id)?;
        let mut seen = HashSet::new();
        e.tags = e
            .tags
            .iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty() && seen.insert(t.clone()))
            .collect();
        let t = &mut self.closed[i];
        t.tags = e.tags.clone();
        t.note = e.note.clone();
        if let Some(x) = e.excursion {
            t.mae = x.mae;
            t.mfe = x.mfe;
            t.low = x.low;
            t.high = x.high;
            t.excursion_unavailable = false;
            t.cover_checked = true;
        }
        Some(e)
    }

    /// Keep a closed trade. Ids are unique: a colliding one (two trades saved with one id)
    /// gets `#2`, `#3`… in file order, so edits keep applying to the first.
    fn push_closed(&mut self, mut t: Trade) {
        if self.by_id.contains_key(&t.id) {
            let base = t.id.clone();
            let mut n = 2;
            while self.by_id.contains_key(&format!("{base}#{n}")) {
                n += 1;
            }
            t.id = format!("{base}#{n}");
        }
        self.by_id.insert(t.id.clone(), self.closed.len());
        self.closed.push(t);
    }

    /// A trade that just closed: its final id (`@` entry time), kept; returns the kept copy.
    fn close(&mut self, mut t: Trade) -> Trade {
        t.id = format!("{}@{}", t.id, t.entry_time.0);
        self.push_closed(t);
        let shots = self.shots;
        let kept = self.closed.last_mut().expect("just pushed");
        // A seeded trade's entry is a guess from a position report: nothing to show it by.
        if shots && !kept.incomplete {
            let file = shot_file_name(kept.trade_date, &kept.id);
            kept.screenshots = vec![file.clone()];
            let req = shot_request(kept, file);
            self.shot_requests.push(req);
        }
        self.closed.last().cloned().expect("just pushed")
    }

    fn spec(&mut self, contract: ContractKey) -> Option<ContractSpec> {
        if let Some(s) = self.specs.get(&contract) {
            return Some(s.clone());
        }
        let p = lines_feed::catalog::get(contract.product)?;
        let s = ContractSpec::new(p, contract, Money::ZERO)?;
        self.specs.insert(contract, s.clone());
        Some(s)
    }

    /// Trades of these accounts take no MAE/MFE from market batches from now on (added to
    /// those already set).
    pub fn add_unmarked(&mut self, accounts: impl IntoIterator<Item = AccountId>) {
        self.unmarked.extend(accounts);
    }

    /// These are a broker's accounts (added to those already known): their fill ids are the
    /// broker's own and stable, so one a saved trade holds is never counted again, and their
    /// trades are measured only where Lines' prints cover them. `estimate_fees`: the broker
    /// reports no fees ([`crate::extension::BrokerExtension::reports_fees`]).
    ///
    /// A closed trade of these accounts saved without the coverage check (an older build's,
    /// MAE/MFE from its fills alone) becomes unavailable here. Returns the ids changed.
    pub fn add_venue(
        &mut self,
        accounts: impl IntoIterator<Item = AccountId>,
        estimate_fees: bool,
    ) -> Vec<String> {
        for a in accounts {
            if estimate_fees {
                self.estimate_fees.insert(a.clone());
            }
            self.venue.insert(a);
        }
        let mut changed = Vec::new();
        for t in &mut self.closed {
            if self.venue.contains(&t.account) && !t.cover_checked && !t.excursion_unavailable {
                t.excursion_unavailable = true;
                t.cover_checked = true;
                changed.push(t.id.clone());
            }
        }
        changed
    }

    /// Closed trades whose MAE/MFE are unavailable and could be measured later (not seeded),
    /// newest first.
    pub fn unmeasured(&self) -> impl Iterator<Item = &Trade> {
        self.closed
            .iter()
            .rev()
            .filter(|t| t.excursion_unavailable && !t.incomplete)
    }

    /// A measurement of a closed trade (a repair's answer): applied, and returned as the edit
    /// to save (with the trade's tags and note as they are). `None` for an unknown trade or one
    /// already measured.
    pub fn measured(&mut self, id: &str, x: Excursion) -> Option<Edit> {
        let t = self.trade(id)?;
        if !t.excursion_unavailable {
            return None;
        }
        let e = Edit {
            id: id.to_owned(),
            tags: t.tags.clone(),
            note: t.note.clone(),
            excursion: Some(x),
        };
        self.edit(e)
    }

    /// The fee table for fills a broker reported no fee for.
    pub fn set_fee_table(&mut self, t: FeeTable) {
        self.fee_table = t;
    }

    /// Market prices seen (the batches the paper broker sees): MAE/MFE of open trades, except
    /// those of `unmarked` accounts.
    pub fn on_market(&mut self, contract: ContractKey, inputs: &[MarketInput]) {
        if !self.open.keys().any(|(_, k)| *k == contract) {
            // Only the latest print's time, for a broker trade opening next.
            // An option quote with no usable price is no print (as in the loop below).
            if let Some(at) = inputs.iter().rev().find_map(|i| match *i {
                MarketInput::Trade { time, .. } => Some(time),
                MarketInput::OptionQuote {
                    bid,
                    ask,
                    last,
                    time,
                } => match (crate::market::quote_sides(bid, ask), last) {
                    ((Some(_), Some(_)), _) | (_, Some(_)) => Some(time),
                    _ => None,
                },
                _ => None,
            }) {
                let e = self.feed_at.entry(contract).or_insert(at);
                *e = UtcMillis(e.0.max(at.0));
            }
            return;
        }
        let unmarked = &self.unmarked;
        for i in inputs {
            let (p, at) = match *i {
                MarketInput::Trade { price, time, .. } => (price, Some(time)),
                // No time: it moves the excursion but covers no span.
                MarketInput::Last(price) => (price, None),
                // An option has no prints here: its mid (the lower unit on a half), else its
                // last.
                MarketInput::OptionQuote {
                    bid,
                    ask,
                    last,
                    time,
                } => match (crate::market::quote_sides(bid, ask), last) {
                    ((Some(b), Some(a)), _) => (Price((b.0 + a.0).div_euclid(2)), Some(time)),
                    (_, Some(l)) => (l, Some(time)),
                    _ => continue,
                },
                _ => continue,
            };
            if let Some(at) = at {
                let e = self.feed_at.entry(contract).or_insert(at);
                *e = UtcMillis(e.0.max(at.0));
            }
            for ((a, k), o) in self.open.iter_mut() {
                if *k == contract && !unmarked.contains(a) {
                    // A broker trade takes no price stamped long before its entry (a late
                    // backfill): it was never the trade's market.
                    if o.venue && at.is_some_and(|t| t.0 < o.trade.entry_time.0 - FEED_GAP_MS) {
                        continue;
                    }
                    o.saw(p);
                    if let Some(at) = at {
                        o.covered_to(at, false);
                    }
                }
            }
        }
    }

    /// One event of the core's stream. Returns the trades it closed (to save).
    pub fn on_event(&mut self, e: &Event) -> Vec<Trade> {
        match e {
            Event::Command {
                source,
                result: Ok(orders),
                ..
            } => {
                // Bounded: sources of the newest orders only (fills come soon after).
                if self.sources.len() > MAX_SOURCES {
                    self.sources.clear();
                }
                for o in orders {
                    self.sources.entry(*o).or_insert(*source);
                }
                Vec::new()
            }
            Event::Fill(f) => self.on_fill(f),
            Event::Position(p) => {
                self.seed(p);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// A position the journal doesn't know is open (a restart): start its trade from the
    /// core's report, marked incomplete. Positions the journal tracks are left alone.
    fn seed(&mut self, p: &PositionView) {
        let key = (p.account.clone(), p.contract);
        if p.qty == 0 || self.open.contains_key(&key) {
            return;
        }
        let (Some(spec), Some(avg)) = (self.spec(p.contract), p.avg_price) else {
            return;
        };
        let price = Price(avg.round() as i64);
        let side = if p.qty > 0 { Side::Buy } else { Side::Sell };
        let mut pos = Position::default();
        pos.apply_fill(side, price, Qty(p.qty.abs()));
        let at = UtcMillis(0);
        let mut trade = new_trade(
            format!(
                "seed-{}-{}",
                p.account.0,
                p.contract.label(&spec.product).as_str()
            ),
            p.account.clone(),
            p.contract,
            side,
            at,
            self.date(&spec, at),
            price,
        );
        trade.entry_qty = p.qty.abs();
        trade.entry_value = price.0 as i128 * p.qty.abs() as i128;
        trade.max_qty = p.qty.abs();
        trade.incomplete = true;
        // Its entry is unknown: nothing measured covers the whole trade.
        trade.excursion_unavailable = true;
        let venue = self.venue.contains(&p.account);
        self.open.insert(
            key,
            Open {
                trade,
                pos,
                spec,
                venue,
                last_print: None,
            },
        );
    }

    fn date(&self, spec: &ContractSpec, t: UtcMillis) -> CivilDate {
        lines_feed::disk::partition::trade_date(&spec.product, t)
    }

    fn on_fill(&mut self, f: &FillEvent) -> Vec<Trade> {
        if !f.trade_id.is_empty() && !self.seen.insert((f.account.clone(), f.trade_id.clone())) {
            return Vec::new(); // already counted
        }
        // A broker's execution a saved trade already holds (reported again after a reconnect or
        // restart). Never a reconciled fill's id: those restart with Lines' order ids.
        if !f.reconciled
            && self.venue.contains(&f.account)
            && self
                .saved
                .contains(&(f.account.clone(), f.trade_id.clone()))
        {
            tracing::info!("journal: a fill already in a saved trade was reported again; skipped");
            return Vec::new();
        }
        let Some(spec) = self.spec(f.contract) else {
            tracing::warn!("journal: no contract spec for a fill; skipped");
            return Vec::new();
        };
        let key = (f.account.clone(), f.contract);
        let before = self.open.get(&key).map_or(0, |o| o.pos.qty());
        let signed = f.qty.0 * f.side.sign();
        let after = before + signed;
        // No fee reported (a broker that reports none, or a reconciled fill): the table's.
        let fee_estimated =
            f.fee == Money::ZERO && (f.reconciled || self.estimate_fees.contains(&f.account));
        let fill = TradeFill {
            trade_id: f.trade_id.clone(),
            at: f.at,
            side: f.side,
            price: f.price,
            qty: f.qty,
            fee: if fee_estimated {
                self.fee_table.fee(f.contract, f.qty)
            } else {
                f.fee
            },
            source: self.sources.get(&f.order).copied(),
            reconciled: f.reconciled,
            fee_estimated,
        };
        let fee = fill.fee;
        let mut closed = Vec::new();
        match RoundTrip::of(before, after) {
            RoundTrip::None => {}
            RoundTrip::Opens => self.open_with(key, &spec, fill, ""),
            RoundTrip::Continues => {
                if let Some(o) = self.open.get_mut(&key) {
                    add_fill(o, fill);
                }
            }
            RoundTrip::Closes => {
                if let Some(mut o) = self.open.remove(&key) {
                    add_fill(&mut o, fill);
                    closed.push(self.finish(o));
                }
            }
            RoundTrip::Reverses => {
                // Split: the part that closes the old position, and the rest opens the next.
                let close_qty = before.abs();
                let open_qty = f.qty.0 - close_qty;
                // Pro rata, the remainder to the closing side (the opening share rounds down).
                let close_fee = fee - Money(fee.0 * open_qty as i128 / f.qty.0 as i128);
                let closing = TradeFill {
                    qty: Qty(close_qty),
                    fee: close_fee,
                    ..fill.clone()
                };
                let opening = TradeFill {
                    qty: Qty(open_qty),
                    fee: fee - close_fee,
                    ..fill
                };
                if let Some(mut o) = self.open.remove(&key) {
                    add_fill(&mut o, closing);
                    closed.push(self.finish(o));
                }
                self.open_with(key, &spec, opening, "/r");
            }
        }
        closed.into_iter().map(|t| self.close(t)).collect()
    }

    fn open_with(
        &mut self,
        key: (AccountId, ContractKey),
        spec: &ContractSpec,
        fill: TradeFill,
        suffix: &str,
    ) {
        let trade = new_trade(
            format!("{}{suffix}", fill.trade_id),
            key.0.clone(),
            key.1,
            fill.side,
            fill.at,
            self.date(spec, fill.at),
            fill.price,
        );
        let venue = self.venue.contains(&key.0);
        // A print of the contract near the entry starts the cover (Lines' feed was running);
        // none, or an older one, waits for one soon after it.
        let last_print = self
            .feed_at
            .get(&key.1)
            .copied()
            .filter(|p| venue && (fill.at.0 - p.0).abs() <= FEED_GAP_MS);
        let mut o = Open {
            trade,
            pos: Position::default(),
            spec: spec.clone(),
            venue,
            last_print,
        };
        add_fill(&mut o, fill);
        self.open.insert(key, o);
    }

    /// A trade that just closed, as it is kept: unmeasured when its account takes no MAE/MFE
    /// from the market, or (a broker's) when no print of Lines' covered it.
    fn finish(&self, o: Open) -> Trade {
        let mut t = o.trade;
        if self.unmarked.contains(&t.account) || (o.venue && o.last_print.is_none()) {
            t.excursion_unavailable = true;
        }
        t.cover_checked |= o.venue;
        t
    }

    /// Stats over closed trades matching `keep` (see [`stats`]).
    pub fn stats(&self, keep: impl Fn(&Trade) -> bool) -> stats::Stats {
        stats::Stats::of(self.closed.iter().filter(|t| keep(t)))
    }
}

fn new_trade(
    id: String,
    account: AccountId,
    contract: ContractKey,
    side: Side,
    at: UtcMillis,
    trade_date: CivilDate,
    price: Price,
) -> Trade {
    Trade {
        id,
        account,
        contract,
        side,
        entry_time: at,
        exit_time: at,
        trade_date,
        max_qty: 0,
        entry_qty: 0,
        entry_value: 0,
        exit_qty: 0,
        exit_value: 0,
        realized: Money::ZERO,
        fees: Money::ZERO,
        mae: Money::ZERO,
        mfe: Money::ZERO,
        low: price,
        high: price,
        fills: Vec::new(),
        tags: Vec::new(),
        note: String::new(),
        screenshots: Vec::new(),
        incomplete: false,
        excursion_unavailable: false,
        cover_checked: false,
    }
}

/// Apply one fill (never crossing flat: reversals are split before) to an open trade.
fn add_fill(o: &mut Open, f: TradeFill) {
    let realized = o.pos.apply_fill(f.side, f.price, f.qty);
    let t = &mut o.trade;
    if t.incomplete && t.fills.is_empty() {
        // Seeded after a restart (entry time unknown): it dates from the first fill seen.
        t.entry_time = f.at;
        t.trade_date = lines_feed::disk::partition::trade_date(&o.spec.product, f.at);
    }
    if f.side == t.side {
        t.entry_qty += f.qty.0;
        t.entry_value += f.price.0 as i128 * f.qty.0 as i128;
    } else {
        t.exit_qty += f.qty.0;
        t.exit_value += f.price.0 as i128 * f.qty.0 as i128;
    }
    t.realized += o.spec.money(realized, 1);
    t.fees += f.fee;
    t.exit_time = f.at;
    t.max_qty = t.max_qty.max(o.pos.qty().abs());
    let (p, at) = (f.price, f.at);
    t.fills.push(f);
    o.saw(p);
    // A fill after the entry (where the cover starts) must be near a print too.
    if o.trade.fills.len() > 1 {
        o.covered_to(at, true);
    }
}

/// Journal CSV: one row per trade (closed trades, in order), US number format, quoted where
/// needed. Prices are in price units converted with the product's display format. Money is the
/// whole position; `ticks`, `mae_ticks` and `mfe_ticks` are per contract, the pane's numbers
/// (`Trade::ticks`, `Trade::excursion_ticks`; the two excursions as magnitudes: ≥ 0).
///
/// The last two columns say where the fees came from (`broker`, `table` for the product fee
/// table's estimate, or `mixed`) and whether MAE/MFE were measured (`measured`, else
/// `unavailable` with the four excursion columns empty).
pub fn csv(trades: &[Trade]) -> String {
    let mut out = String::from(
        "id,account,contract,side,entry_time,exit_time,trade_date,max_qty,avg_entry,avg_exit,realized,fees,net,ticks,duration_s,mae,mfe,mae_ticks,mfe_ticks,fills,tags,note,fee_source,excursion\n",
    );
    for t in trades {
        let product = lines_feed::catalog::get(t.contract.product);
        let label = match &product {
            Some(p) => t.contract.label(p).as_str().to_owned(),
            None => format!("{:?}", t.contract),
        };
        let price = |v: Option<f64>| match (v, &product) {
            (Some(v), Some(p)) => decimal(price_value(p, v)),
            (Some(v), None) => decimal(v),
            _ => String::new(),
        };
        let num = |v: Option<f64>| v.map(|v| format!("{v:.2}")).unwrap_or_default();
        let excursion = product.as_ref().and_then(|p| t.excursion_ticks(p));
        let money = |m: Option<Money>| m.map(|m| m.to_string()).unwrap_or_default();
        let estimated = t.fills.iter().filter(|f| f.fee_estimated).count();
        let fee_source = match estimated {
            0 => "broker",
            n if n == t.fills.len() => "table",
            _ => "mixed",
        };
        let _ = writeln!(
            out,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            quote(&t.id),
            quote(&t.account.0),
            quote(&label),
            if t.side == Side::Buy { "long" } else { "short" },
            t.entry_time,
            t.exit_time,
            t.trade_date,
            t.max_qty,
            price(t.avg_entry()),
            price(t.avg_exit()),
            t.realized,
            t.fees,
            t.net(),
            num(product.as_ref().and_then(|p| t.ticks(p.price.tick))),
            t.duration_ms() / 1000,
            money(t.excursion().map(|e| e.0)),
            money(t.excursion().map(|e| e.1)),
            num(excursion.map(|e| e.0.abs())),
            num(excursion.map(|e| e.1)),
            t.fills.len(),
            quote(&t.tags.join(";")),
            quote(&t.note),
            fee_source,
            if t.excursion_unavailable {
                "unavailable"
            } else {
                "measured"
            },
        );
    }
    out
}

/// A price in price units (possibly fractional: an average) as the product's price.
pub fn price_value(product: &lines_core::Product, units: f64) -> f64 {
    units * product.price.scale.num() as f64 / product.price.scale.den() as f64
}

/// Up to six decimals, without trailing zeros.
fn decimal(v: f64) -> String {
    let s = format!("{v:.6}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A CSV field: quoted when it holds a comma, quote or line break; formula-like text is
/// prefixed so spreadsheets don't evaluate it.
fn quote(s: &str) -> String {
    let s = if s.starts_with(['=', '+', '-', '@']) {
        format!("'{s}")
    } else {
        s.to_owned()
    };
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// What the UI reads: the closed trades and the open count, as of the journal's revision.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub trades: Vec<Trade>,
    pub open: usize,
    /// Each open trade's account (one per open trade), for a view of some accounts.
    pub open_accounts: Vec<AccountId>,
}

enum Msg {
    Market(ContractKey, Vec<MarketInput>),
    Events(Vec<Event>),
    Edit(Edit),
    /// Write the closed trades as CSV to this path.
    Export(PathBuf),
    /// Reply once everything sent before is applied and published.
    Sync(Sender<()>),
    /// Reply once everything sent before is on disk (quitting).
    Flush(Sender<()>),
    /// See [`Journal::add_unmarked`].
    Unmarked(Vec<AccountId>),
    /// See [`Journal::add_venue`].
    Venue(Vec<AccountId>, bool),
    /// See [`Journal::set_fee_table`].
    FeeTable(FeeTable),
    /// A repair's measurement ([`MeasureSink`]).
    Measured(String, Excursion),
    /// Mend this trade's snapshot and MAE/MFE ([`JournalShared::repair`]).
    Repair(String),
}

/// The journal on its own thread (`lines-journal`). The trading thread sends it the core's
/// market batches and events ([`JournalObserver`]); the UI sends edits and exports and reads
/// [`Snapshot`]s. The only lock is the snapshot pointer, held for a swap or a clone.
pub struct JournalShared {
    tx: Sender<Msg>,
    published: Mutex<Arc<Snapshot>>,
    revision: AtomicU64,
    persistent: bool,
}

impl JournalShared {
    /// Start the journal thread with `journal` (loaded from its file) and its writer (`None`:
    /// in memory only).
    pub fn start(journal: Journal, writer: Option<store::JournalWriter>) -> Arc<JournalShared> {
        JournalShared::start_with_shots(journal, writer, None)
    }

    /// [`JournalShared::start`], asking `shots` for a trade snapshot of each trade that
    /// closes. Only a saved journal takes them: without a writer, none are asked for.
    pub fn start_with_shots(
        mut journal: Journal,
        writer: Option<store::JournalWriter>,
        shots: Option<Sender<ShotMsg>>,
    ) -> Arc<JournalShared> {
        let shots = shots.filter(|_| writer.is_some());
        journal.set_shots(shots.is_some());
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(JournalShared {
            tx,
            published: Mutex::new(Arc::new(Snapshot::default())),
            revision: AtomicU64::new(0),
            persistent: writer.is_some(),
        });
        shared.publish(&journal);
        // Weak: when the app drops the journal (and the trading service its observer), the
        // channel closes and the thread ends, dropping (so flushing) its writer.
        let s = Arc::downgrade(&shared);
        let spawned = thread::Builder::new()
            .name("lines-journal".into())
            .spawn(move || run(journal, writer, shots, rx, s));
        if let Err(e) = spawned {
            tracing::error!("journal thread failed to start: {e}");
        }
        shared
    }

    /// The trading service's view of it.
    pub fn observer(&self) -> JournalObserver {
        JournalObserver {
            tx: self.tx.clone(),
        }
    }

    /// Moves whenever a trade opens, closes or is edited (lock-free); never on market data or
    /// position reports alone.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// The latest snapshot. Never waits: `None` if it is being swapped this instant.
    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.published.try_lock().ok().map(|s| s.clone())
    }

    /// Trades of these accounts take no MAE/MFE from market batches ([`Journal::add_unmarked`]).
    pub fn add_unmarked(&self, accounts: Vec<AccountId>) {
        let _ = self.tx.send(Msg::Unmarked(accounts));
    }

    /// Mend trade `id`: redraw its snapshot if it was drawn without data, and measure its
    /// MAE/MFE if unavailable (a "view" of it). Saved journals only.
    pub fn repair(&self, id: String) {
        let _ = self.tx.send(Msg::Repair(id));
    }

    /// A broker's accounts ([`Journal::add_venue`]).
    pub fn add_venue(&self, accounts: Vec<AccountId>, estimate_fees: bool) {
        let _ = self.tx.send(Msg::Venue(accounts, estimate_fees));
    }

    /// The fee table for fills a broker reported no fee for ([`Journal::set_fee_table`]).
    pub fn set_fee_table(&self, t: FeeTable) {
        let _ = self.tx.send(Msg::FeeTable(t));
    }

    /// Edit a trade's tags and note (applied and saved on the journal thread).
    pub fn edit(&self, e: Edit) {
        let _ = self.tx.send(Msg::Edit(e));
    }

    /// Write the closed trades as CSV to `path` (on the journal thread; errors are logged).
    pub fn export(&self, path: PathBuf) {
        let _ = self.tx.send(Msg::Export(path));
    }

    /// Wait until everything sent so far is applied and published. Blocks: tests and
    /// screenshots only, never the UI's trading path.
    pub fn sync(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Msg::Sync(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(10));
        }
    }

    /// Wait (up to `timeout`) until everything sent so far is on disk, trade snapshots
    /// included. For quitting.
    pub fn flush(&self, timeout: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Msg::Flush(tx)).is_ok() && rx.recv_timeout(timeout).is_ok()
    }

    /// Saved to a file (else this run only).
    pub fn persistent(&self) -> bool {
        self.persistent
    }

    fn publish(&self, j: &Journal) {
        let snap = Arc::new(Snapshot {
            trades: j.trades().to_vec(),
            open: j.open_trades().count(),
            open_accounts: j.open_trades().map(|t| t.account.clone()).collect(),
        });
        *self.published.lock().unwrap_or_else(|e| e.into_inner()) = snap;
        self.revision.fetch_add(1, Ordering::Release);
    }
}

/// Repairs sent at once at most (the newest trades first): older ones wait for a "view".
const MAX_REPAIRS: usize = 50;

/// The repair `t` needs, if any: its snapshot (when it has one) and its measurement (when
/// unavailable).
fn repair_of(j: &Journal, t: &Trade, sink: &MeasureSink, asked: bool) -> Option<Repair> {
    let shot = t
        .screenshots
        .first()
        .filter(|f| is_shot_file_name(f))
        .map(|f| shot_request(t, f.clone()));
    // A broker account's only, once known as one (its venue's watcher says whether the app's
    // prices are its market first: never an unmarked account, a replay's or the mock's).
    let measure = (t.excursion_unavailable
        && !t.incomplete
        && j.venue.contains(&t.account)
        && !j.unmarked.contains(&t.account))
    .then(|| t.clone());
    (shot.is_some() || measure.is_some()).then(|| Repair {
        shot,
        measure,
        sink: sink.clone(),
        asked,
    })
}

fn run(
    mut j: Journal,
    writer: Option<store::JournalWriter>,
    shots: Option<Sender<ShotMsg>>,
    rx: Receiver<Msg>,
    shared: std::sync::Weak<JournalShared>,
) {
    let sink = MeasureSink(shared.clone());
    let publish = |j: &Journal| {
        if let Some(s) = shared.upgrade() {
            s.publish(j);
        }
    };
    let send = |r: Option<Repair>| {
        if let (Some(tx), Some(r)) = (&shots, r) {
            let _ = tx.send(ShotMsg::Repair(Box::new(r)));
        }
    };
    // At start: the newest trades' snapshots drawn without data, and their unmeasured MAE/MFE
    // (the snapshot thread looks at each file and skips those that are fine).
    for t in j.trades().iter().rev().take(MAX_REPAIRS) {
        send(repair_of(&j, t, &sink, false));
    }
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Market(k, inputs) => j.on_market(k, &inputs),
            Msg::Unmarked(accounts) => j.add_unmarked(accounts),
            Msg::Venue(accounts, estimate) => {
                let new: Vec<AccountId> = accounts
                    .iter()
                    .filter(|a| !j.venue.contains(a))
                    .cloned()
                    .collect();
                let changed = j.add_venue(accounts, estimate);
                if !changed.is_empty() {
                    tracing::info!(
                        "journal: {} older broker trades' MAE/MFE marked unavailable",
                        changed.len()
                    );
                    publish(&j);
                }
                // Accounts known as a broker's for the first time: measure their unmeasured
                // trades (the start sent their snapshots only).
                let ids: Vec<String> = j
                    .unmeasured()
                    .filter(|t| new.contains(&t.account) && !j.unmarked.contains(&t.account))
                    .take(MAX_REPAIRS)
                    .map(|t| t.id.clone())
                    .collect();
                for id in ids {
                    if let Some(t) = j.trade(&id) {
                        let r = repair_of(&j, t, &sink, false).map(|mut r| {
                            r.shot = None;
                            r
                        });
                        send(r.filter(|r| r.measure.is_some()));
                    }
                }
            }
            Msg::FeeTable(t) => j.set_fee_table(t),
            Msg::Measured(id, x) => {
                if let Some(e) = j.measured(&id, x) {
                    if let Some(w) = &writer {
                        w.append(Record::Edit(e));
                    }
                    publish(&j);
                }
            }
            Msg::Repair(id) => {
                if let Some(t) = j.trade(&id) {
                    send(repair_of(&j, t, &sink, true));
                }
            }
            Msg::Events(events) => {
                // Publish only when what the pane shows changed: a trade closed, or the open
                // count moved. The core reports positions on every market batch; those, and
                // fills that only grow an open trade, change nothing shown.
                let open = j.open_trades().count();
                let mut closed = false;
                let mut unmeasured = Vec::new();
                for e in &events {
                    for t in j.on_event(e) {
                        closed = true;
                        if t.excursion_unavailable && !t.incomplete {
                            unmeasured.push(t.clone());
                        }
                        if let Some(w) = &writer {
                            w.append(Record::Trade(Box::new(t)));
                        }
                    }
                    // A reset that clears its journal: here, in order, so trades after it stay.
                    if let Event::AccountReset {
                        account,
                        clear_journal: true,
                        ..
                    } = e
                    {
                        let n = j.clear_account(account);
                        tracing::info!("journal: cleared {n} trades of a reset paper account");
                        if let Some(w) = &writer {
                            w.rewrite(
                                j.trades()
                                    .iter()
                                    .map(|t| Record::Trade(Box::new(t.clone())))
                                    .collect(),
                            );
                        }
                        closed = true;
                    }
                }
                if closed || j.open_trades().count() != open {
                    publish(&j);
                }
                for r in j.take_shot_requests() {
                    if let Some(tx) = &shots {
                        let _ = tx.send(ShotMsg::Take(Box::new(r)));
                    }
                }
                // A trade no print of Lines' covered: measured once stored or fetched prints
                // cover it (its snapshot is the request just sent).
                for t in unmeasured
                    .into_iter()
                    .filter(|t| !j.unmarked.contains(&t.account))
                {
                    send(Some(Repair {
                        shot: None,
                        measure: Some(t),
                        sink: sink.clone(),
                        asked: false,
                    }));
                }
            }
            Msg::Edit(e) => {
                if let Some(e) = j.edit(e) {
                    if let Some(w) = &writer {
                        w.append(Record::Edit(e));
                    }
                    publish(&j);
                }
            }
            Msg::Export(path) => {
                let out = csv(j.trades());
                let written = path
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|_| std::fs::write(&path, out));
                match written {
                    Ok(()) => tracing::info!("journal exported to {}", path.display()),
                    Err(e) => tracing::error!("journal export to {} failed: {e}", path.display()),
                }
            }
            Msg::Sync(tx) => {
                let _ = tx.send(());
            }
            Msg::Flush(tx) => {
                if let Some(w) = &writer {
                    w.flush(Duration::from_secs(5));
                }
                if let Some(s) = &shots {
                    let (done, wait) = mpsc::channel();
                    if s.send(ShotMsg::Flush(done)).is_ok() {
                        let _ = wait.recv_timeout(Duration::from_secs(5));
                    }
                }
                let _ = tx.send(());
            }
        }
    }
}

/// Feeds a [`JournalShared`] from the trading service: messages only, so the trading thread
/// never takes a lock the journal or the UI holds.
pub struct JournalObserver {
    tx: Sender<Msg>,
}

impl Observer for JournalObserver {
    /// Only trade, last and option-quote prices (all MAE/MFE uses): a depth batch costs nothing
    /// here.
    fn market(&mut self, contract: ContractKey, inputs: &[MarketInput]) {
        let prices: Vec<MarketInput> = inputs
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    MarketInput::Trade { .. }
                        | MarketInput::Last(_)
                        | MarketInput::OptionQuote { .. }
                )
            })
            .copied()
            .collect();
        if !prices.is_empty() {
            let _ = self.tx.send(Msg::Market(contract, prices));
        }
    }

    fn events(&mut self, events: &[Event]) {
        if !events.is_empty() {
            let _ = self.tx.send(Msg::Events(events.to_vec()));
        }
    }
}

mod date_serde {
    use lines_core::CivilDate;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(d: &CivilDate, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&d.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<CivilDate, D::Error> {
        let s = String::deserialize(d)?;
        let mut it = s.split('-').map(|x| x.parse::<u32>().ok());
        (|| CivilDate::new(it.next()?? as u16, it.next()?? as u8, it.next()?? as u8))()
            .ok_or_else(|| D::Error::custom(format!("bad date {s:?}")))
    }
}

#[cfg(test)]
mod tests;
