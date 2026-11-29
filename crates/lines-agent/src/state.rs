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

pub const DEFAULT_POSITIONS: usize = 100;
pub const DEFAULT_ORDERS: usize = 100;
pub const DEFAULT_FILLS: usize = 50;
pub const DEFAULT_BARS: usize = 100;
pub const DEFAULT_DEPTH_LEVELS: usize = 5;
pub const DEFAULT_LOGS: usize = 50;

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
    pub realised_pnl: String,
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
