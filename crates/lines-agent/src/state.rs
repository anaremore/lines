//! GPUI-free read-only state DTOs and [`ReadProvider`] trait (decision 0040, M1).
//!
//! Every external or user-authored string is wrapped in [`Untrusted`] before leaving the
//! control layer, and every collection query enforces hard upper bounds.

use serde::Serialize;

use crate::control::Untrusted;

/// Hard upper bounds for M1 read-only tools.
pub const MAX_POSITIONS: usize = 200;
pub const MAX_ORDERS: usize = 200;
pub const MAX_FILLS: usize = 200;
pub const MAX_BARS: usize = 500;
pub const MAX_DEPTH_LEVELS: usize = 20;
pub const MAX_LOGS: usize = 200;
pub const MAX_TEXT_BYTES: usize = 2048;
pub const MAX_JOURNAL_TRADES: usize = 200;
/// Per-trade outcomes a what-if report lists at most (the totals always cover every trade).
pub const MAX_WHAT_IF_OUTCOMES: usize = 200;
/// Tags per trade and bytes per tag, as returned (a note is bounded by [`MAX_TEXT_BYTES`]).
pub const MAX_JOURNAL_TAGS: usize = 20;
pub const MAX_TAG_BYTES: usize = 64;
/// Charts `get_chart_indicators` lists at most, indicators per chart, names per indicator.
pub const MAX_CHARTS: usize = 32;
pub const MAX_CHART_INDICATORS: usize = 200;
pub const MAX_SPOKEN: usize = 24;

pub const DEFAULT_POSITIONS: usize = 100;
pub const DEFAULT_ORDERS: usize = 100;
pub const DEFAULT_FILLS: usize = 50;
pub const DEFAULT_BARS: usize = 100;
pub const DEFAULT_DEPTH_LEVELS: usize = 5;
pub const DEFAULT_LOGS: usize = 50;
pub const DEFAULT_JOURNAL_TRADES: usize = 50;
pub const DEFAULT_WHAT_IF_OUTCOMES: usize = 50;

/// Bounded summary of one trading account.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountSummary {
    pub id: String,
    pub name: Untrusted<String>,
    pub badge: String,
    pub paper: bool,
    pub read_only_reason: Option<Untrusted<String>>,
    pub balance: Option<String>,
    pub realised_pnl: Option<String>,
    pub unrealised_pnl: Option<String>,
    pub equity: Option<String>,
    pub open_orders: usize,
    pub unresolved_orders: usize,
    pub strategies_armed: usize,
    pub guard_tripped: Option<Untrusted<String>>,
}

/// Bounded summary of one open or flat position.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PositionSummary {
    pub account: String,
    pub contract: String,
    pub qty: String,
    pub avg_price: Option<String>,
    pub unrealised_pnl: Option<String>,
    /// `None`: not reported per position (the core keeps realised P&L per account: the
    /// account's day `realised_pnl` in `get_accounts`), never a made-up zero.
    pub realised_pnl: Option<String>,
    /// The price the open P&L was taken at (`None`: no price seen yet).
    pub mark_price: Option<String>,
}

/// Bounded summary of one order.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OrderSummary {
    pub id: u64,
    pub account: String,
    pub contract: String,
    pub side: String,
    pub kind: String,
    pub qty: String,
    pub filled: String,
    pub remaining: String,
    pub price: Option<String>,
    pub stop_price: Option<String>,
    pub state: String,
    pub unresolved: bool,
    pub origin: String,
    pub reject_reason: Option<Untrusted<String>>,
}

/// Bounded summary of one fill.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FillSummary {
    pub order_id: u64,
    pub account: String,
    pub contract: String,
    pub side: String,
    pub qty: String,
    pub price: String,
    pub fee: String,
    pub time_ms: i64,
    pub origin: String,
}

/// One aggregated order-book level.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BookLevel {
    pub price: String,
    pub qty: String,
}

/// Bounded quote and top-of-book snapshot for one subscribed symbol.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QuoteSnapshot {
    pub symbol: String,
    pub contract: Option<String>,
    pub provider: String,
    pub status: String,
    pub last_trade: Option<String>,
    pub bid: Option<String>,
    pub ask: Option<String>,
    pub market_time_ms: Option<i64>,
    pub stale_secs: Option<u64>,
    pub bids: Vec<BookLevel>,
    pub asks: Vec<BookLevel>,
}

/// One OHLCV bar.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BarItem {
    pub time_ms: i64,
    pub open: String,
    pub high: String,
    pub low: String,
    pub close: String,
    pub volume: String,
}

/// Bounded bar series snapshot for one subscribed symbol.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BarsSnapshot {
    pub symbol: String,
    pub contract: Option<String>,
    pub provider: String,
    pub period_ms: i64,
    pub total_available: usize,
    pub truncated: bool,
    pub bars: Vec<BarItem>,
}

/// Bounded summary of one strategy instance.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StrategySummary {
    pub id: u64,
    pub label: Untrusted<String>,
    pub strategy: String,
    pub version: String,
    pub account: String,
    pub contract: String,
    pub state: String,
    pub reason: Option<Untrusted<String>>,
    pub fault: Option<Untrusted<String>>,
    pub rolled: bool,
    pub decisions_count: usize,
}

/// Bounded summary of one open pane in the workspace.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PaneSummary {
    pub kind: String,
    pub symbol: Option<String>,
    pub source: Option<String>,
    pub link_group: Option<u8>,
    pub active: bool,
}

/// Bounded summary of the live workspace (never includes credentials, raw settings, or paid levels).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WorkspaceSummary {
    pub workspace_name: Option<Untrusted<String>>,
    pub window_count: usize,
    pub tab_count: usize,
    pub pane_count: usize,
    pub panes: Vec<PaneSummary>,
    pub active_feeds: Vec<String>,
}

/// One built-in indicator or level on an open chart (`get_chart_indicators`): its label, its
/// price on the product's tick grid as an exact decimal (none while it has no usable value,
/// with why), and the names a trader may type or say for it in an order.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ChartIndicator {
    pub label: String,
    /// What draws it (`ETH VWAP`, `Session levels`, `Volume profile`).
    pub study: String,
    /// Exact decimal on the tick grid (`6948.50`); a zone's lower edge.
    pub price: Option<String>,
    /// A zone's upper edge.
    pub upper: Option<String>,
    /// Why it has no price now (too few bars, a partial window).
    pub unavailable: Option<String>,
    pub spoken: Vec<String>,
}

/// One open chart's indicators. External level sources' levels are never exported (paid or
/// private data); only how many were withheld.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ChartIndicators {
    pub symbol: String,
    pub contract: Option<String>,
    pub indicators: Vec<ChartIndicator>,
    pub indicators_truncated: bool,
    pub external_levels_withheld: usize,
}

/// Which journal trades to list (`get_journal_trades`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JournalTradesQuery {
    pub account: Option<String>,
    /// A product symbol (`ES`) or a contract label (`ESZ26`).
    pub symbol: Option<String>,
    /// Only trades with this tag (ASCII case ignored).
    pub tag: Option<String>,
    pub limit: usize,
}

/// One closed round trip from the trade journal. Money is an exact decimal string in the
/// account's currency (never rounded through a float); user-authored text (tags, note, the
/// account's name) and broker-made ids are [`Untrusted`].
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct JournalTradeSummary {
    pub id: Untrusted<String>,
    pub account: String,
    pub account_name: Option<Untrusted<String>>,
    pub contract: String,
    /// `long` or `short`.
    pub side: String,
    pub max_qty: String,
    pub entry_time_ms: i64,
    pub exit_time_ms: i64,
    /// The session's trade date, `YYYY-MM-DD`.
    pub trade_date: String,
    pub duration_ms: i64,
    /// Before fees.
    pub gross_pnl: String,
    pub fees: String,
    /// Some fees are the product fee table's estimate (the broker reported none).
    pub fees_estimated: bool,
    pub net_pnl: String,
    /// Worst and best P&L while open (before fees); `None` when Lines' market data didn't
    /// cover the trade (never a guess).
    pub mae: Option<String>,
    pub mfe: Option<String>,
    /// Opened before the journal saw it (after a restart): the entry side is approximate.
    pub incomplete: bool,
    /// Where its orders came from (`dom`, `chart`, `hotkey`, …), each once; `unknown` when the
    /// journal didn't see the command.
    pub fill_sources: Vec<String>,
    pub fill_count: usize,
    pub tags: Vec<Untrusted<String>>,
    pub note: Option<Untrusted<String>>,
}

/// Counterfactual rules for `simulate_journal_what_if`, already validated. Money limits are
/// whole cents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WhatIfQuery {
    pub max_daily_loss_cents: Option<i64>,
    pub max_trades_per_day: Option<u32>,
    pub max_consecutive_losses: Option<u32>,
    pub cooldown_after_loss_ms: Option<i64>,
    pub exclude_hours: Vec<u8>,
    pub stop_cap_ticks: Option<i64>,
    pub account: Option<String>,
    pub symbol: Option<String>,
    pub include_tag: Option<String>,
    pub exclude_tag: Option<String>,
    /// Only the newest N trades after the filters.
    pub last_trades: Option<usize>,
    pub outcomes_limit: usize,
}

/// Totals over the trades taken (money exact, as decimal strings).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WhatIfTotals {
    pub trades: u32,
    pub wins: u32,
    pub losses: u32,
    pub gross_pnl: String,
    pub fees: String,
    pub net_pnl: String,
    pub max_drawdown: String,
}

/// One trade's fate under the rules.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WhatIfOutcome {
    pub id: Untrusted<String>,
    pub account: String,
    pub contract: String,
    pub trade_date: String,
    pub entry_time_ms: i64,
    pub actual_net: String,
    pub what_if_net: String,
    /// `kept` or `skipped`.
    pub decision: String,
    /// Why it was skipped.
    pub reason: Option<String>,
    /// With a stop cap: `capped`, `not_reached` or `unmeasured`.
    pub stop_cap: Option<String>,
}

/// The counterfactual next to what happened.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WhatIfSummary {
    pub baseline: WhatIfTotals,
    pub what_if: WhatIfTotals,
    /// `what_if.net_pnl − baseline.net_pnl`, exact.
    pub net_delta: String,
    pub kept: u32,
    pub skipped: u32,
    pub capped: u32,
    pub unmeasured: u32,
    /// Skips by reason.
    pub skipped_by: Vec<(String, u32)>,
    /// Newest first, at most the asked limit.
    pub outcomes: Vec<WhatIfOutcome>,
    pub outcomes_truncated: bool,
    /// How the rules were applied, in words.
    pub method: Vec<String>,
}

/// Thread-safe, GPUI-free read interface implemented by `lines-app` and mocked in tests.
pub trait ReadProvider: Send + Sync {
    fn accounts(&self) -> Vec<AccountSummary>;
    fn positions(&self, account: Option<&str>, limit: usize) -> (Vec<PositionSummary>, bool);
    fn orders(
        &self,
        account: Option<&str>,
        include_finished: bool,
        limit: usize,
    ) -> (Vec<OrderSummary>, bool);
    fn fills(&self, account: Option<&str>, limit: usize) -> (Vec<FillSummary>, bool);
    fn quote(&self, symbol: &str, depth_levels: usize) -> Option<QuoteSnapshot>;
    fn bars(&self, symbol: &str, limit: usize) -> Option<BarsSnapshot>;
    fn strategies(&self) -> Vec<StrategySummary>;
    fn logs(&self, limit: usize, filter: Option<&str>) -> Vec<Untrusted<String>>;
    fn workspace_summary(&self) -> WorkspaceSummary;
    /// Every open chart's built-in indicators and levels, bounded (none by default).
    fn chart_indicators(&self) -> Vec<ChartIndicators> {
        Vec::new()
    }
    /// Closed journal trades, newest first, at most `q.limit`; `true` if there were more.
    fn journal_trades(
        &self,
        _q: &JournalTradesQuery,
    ) -> Result<(Vec<JournalTradeSummary>, bool), String> {
        Err("the trade journal isn't available in this run".to_owned())
    }
    /// The journal's closed trades replayed under `q`'s rules.
    fn journal_what_if(&self, _q: &WhatIfQuery) -> Result<WhatIfSummary, String> {
        Err("the trade journal isn't available in this run".to_owned())
    }
}

/// Empty read provider used in M0 smoke tests and before an interactive workspace attaches.
#[derive(Default)]
pub struct NullReadProvider;

impl ReadProvider for NullReadProvider {
    fn accounts(&self) -> Vec<AccountSummary> {
        Vec::new()
    }
    fn positions(&self, _account: Option<&str>, _limit: usize) -> (Vec<PositionSummary>, bool) {
        (Vec::new(), false)
    }
    fn orders(
        &self,
        _account: Option<&str>,
        _include_finished: bool,
        _limit: usize,
    ) -> (Vec<OrderSummary>, bool) {
        (Vec::new(), false)
    }
    fn fills(&self, _account: Option<&str>, _limit: usize) -> (Vec<FillSummary>, bool) {
        (Vec::new(), false)
    }
    fn quote(&self, _symbol: &str, _depth_levels: usize) -> Option<QuoteSnapshot> {
        None
    }
    fn bars(&self, _symbol: &str, _limit: usize) -> Option<BarsSnapshot> {
        None
    }
    fn strategies(&self) -> Vec<StrategySummary> {
        Vec::new()
    }
    fn logs(&self, _limit: usize, _filter: Option<&str>) -> Vec<Untrusted<String>> {
        Vec::new()
    }
    fn workspace_summary(&self) -> WorkspaceSummary {
        WorkspaceSummary::default()
    }
}
