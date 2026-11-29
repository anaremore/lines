//! In-app Agent Access runtime and read-only state bridge (decision 0040, M1).
//!
//! - [`AppReadProvider`] implements [`lines_agent::ReadProvider`] using only thread-safe handles
//!   (`Arc<RwLock<Vec<AccountInfo>>>`, `Arc<TradeCache>`, `FeedRegistry`, `StrategySource`,
//!   `crate::logs`, and a shared `Arc<RwLock<WorkspaceSummary>>`). It never touches GPUI.
//! - [`AgentRuntime`] is a GPUI `Global` that owns the live [`AgentServer`] lifecycle (started
//!   or stopped live from Settings › General › Agent access or `--agent-ipc`) and exposes the
//!   [`ConnectionGate`] so `WindowView` can render the in-app connection approval card.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::{Result, anyhow};
use gpui::{App, Global};
use lines_agent::{
    AccountSummary, ActionProposal, ActionProvider, AgentServer, AppMeta, AuditLog, BarItem,
    BarsSnapshot, BookLevel, ConnectionGate, ControlLayer, DEFAULT_MAX_DRIFT_TICKS,
    DEFAULT_ORDER_TTL_SECS, Endpoint, FillSummary, MAX_ORDER_TTL_SECS, MAX_TEXT_BYTES,
    MIN_ORDER_TTL_SECS, OrderApprovalGate, OrderProposal, OrderSummary, PendingAction,
    PendingConnection, PositionSummary, QuoteSnapshot, ReadProvider, ServerConfig, StageOrderArgs,
    StrategySummary, Untrusted, WorkspaceSummary, default_audit_path, default_endpoint,
    default_token_path,
};
use lines_core::{ContractKey, Price, ProductId, Side as BookSide};
use lines_feed::catalog;
use lines_feed::registry::FeedRegistry;
use lines_trading::order::{Order, OrderState};
use lines_trading::{
    AccountId, AgentId, AgentLimits, Command as TradeCommand, Money, OrderId, OrderKind, OrderSpec,
    Side, Source as TradeSource, TradingHandle,
};

use crate::strategy_panel::StrategySource;
use crate::trading::{AccountInfo, TradeCache, Trading};

/// Format a [`Money`] amount cleanly as a decimal string (e.g. `125.50`, `-25.00`).
fn fmt_money(m: Money) -> String {
    format!("{:.2}", m.to_f64())
}

/// Format a [`Price`] using the product's price format when known, else raw price units.
fn fmt_price(p: Price, product: Option<&lines_core::Product>) -> String {
    match product {
        Some(prod) => prod.price.format::<32>(p).as_str().to_owned(),
        None => format!("{}", p.0),
    }
}

/// Format a [`lines_core::Qty`] using the product's quantity decimals (e.g. `"12"` for futures,
/// `"0.04792579"` for 8-decimal spot crypto).
fn fmt_qty(q: lines_core::Qty, product: Option<&lines_core::Product>) -> String {
    match product {
        Some(prod) => {
            let mut s = String::new();
            let _ = prod.qty.write(q, &mut s);
            s
        }
        None => q.0.to_string(),
    }
}

/// Format a [`ContractKey`] using the catalog product when known.
fn fmt_contract(c: ContractKey) -> String {
    if let Some(prod) = catalog::get(c.product) {
        c.label(&prod).as_str().to_owned()
    } else {
        format!("{c:?}")
    }
}

fn fmt_side(s: Side) -> &'static str {
    match s {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

fn fmt_order_state(s: &OrderState) -> (&'static str, Option<Untrusted<String>>) {
    match s {
        OrderState::Submitted => ("submitted", None),
        OrderState::Acked => ("acked", None),
        OrderState::Working => ("working", None),
        OrderState::PartiallyFilled => ("partially_filled", None),
        OrderState::Filled => ("filled", None),
        OrderState::Cancelled => ("cancelled", None),
        OrderState::Rejected { reason } => (
            "rejected",
            Some(Untrusted::sanitize(
                &crate::redact::text(reason),
                MAX_TEXT_BYTES,
            )),
        ),
        OrderState::Unresolved => ("unresolved", None),
    }
}

fn order_to_summary(o: &Order, unresolved: bool) -> OrderSummary {
    let prod = catalog::get(o.contract.product);
    let prod_ref = prod.as_ref();
    let (kind, price, stop_price) = match o.kind {
        OrderKind::Market => ("market", None, None),
        OrderKind::Limit { price } => ("limit", Some(fmt_price(price, prod_ref)), None),
        OrderKind::Stop { trigger } => ("stop", None, Some(fmt_price(trigger, prod_ref))),
        OrderKind::StopLimit { trigger, limit } => (
            "stop_limit",
            Some(fmt_price(limit, prod_ref)),
            Some(fmt_price(trigger, prod_ref)),
        ),
    };
    let (state, reject_reason) = fmt_order_state(&o.state);
    OrderSummary {
        id: o.id.0,
        account: o.account.0.clone(),
        contract: fmt_contract(o.contract),
        side: fmt_side(o.side).to_owned(),
        kind: kind.to_owned(),
        qty: fmt_qty(o.qty, prod_ref),
        filled: fmt_qty(o.filled, prod_ref),
        remaining: fmt_qty(o.remaining(), prod_ref),
        price,
        stop_price,
        state: state.to_owned(),
        unresolved,
        origin: format!("{:?}", o.role).to_lowercase(),
        reject_reason,
    }
}

/// Thread-safe, GPUI-free read provider backed by Lines' live app state.
pub struct AppReadProvider {
    accounts: Arc<RwLock<Vec<AccountInfo>>>,
    cache: Arc<TradeCache>,
    feeds: FeedRegistry,
    strategies: Arc<RwLock<Option<Arc<dyn StrategySource>>>>,
    workspace: Arc<RwLock<WorkspaceSummary>>,
}

impl AppReadProvider {
    pub fn new(
        accounts: Arc<RwLock<Vec<AccountInfo>>>,
        cache: Arc<TradeCache>,
        feeds: FeedRegistry,
        strategies: Arc<RwLock<Option<Arc<dyn StrategySource>>>>,
        workspace: Arc<RwLock<WorkspaceSummary>>,
    ) -> Self {
        AppReadProvider {
            accounts,
            cache,
            feeds,
            strategies,
            workspace,
        }
    }

    fn find_store(&self, symbol: &str) -> Option<Arc<lines_feed::store::ChartStore>> {
        let want = symbol.trim();
        if want.is_empty() {
            return None;
        }
        let stores = self.feeds.stores();
        // First pass: exact contract label match (e.g. "ESZ26") or product symbol match (e.g. "ES").
        for store in &stores {
            let data = store.read();
            if data.product.symbol.eq_ignore_ascii_case(want) {
                return Some(store.clone());
            }
            if let Some(label) = data.contract_label()
                && label.as_str().eq_ignore_ascii_case(want)
            {
                return Some(store.clone());
            }
        }
        None
    }
}

impl ReadProvider for AppReadProvider {
    fn accounts(&self) -> Vec<AccountSummary> {
        let list = self
            .accounts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let state = self.cache.read();
        list.into_iter()
            .map(|info| {
                let view = state.account(&info.id);
                let guard = state.guard(&info.id);
                let guard_tripped = guard.and_then(|g| {
                    g.reason
                        .as_deref()
                        .map(|r| Untrusted::sanitize(&crate::redact::text(r), MAX_TEXT_BYTES))
                });
                let realised = view.map(|v| fmt_money(v.day_pnl));
                AccountSummary {
                    id: info.id.0.clone(),
                    name: Untrusted::sanitize(&info.name, 256),
                    badge: info.badge.to_owned(),
                    paper: info.paper,
                    read_only_reason: info
                        .read_only
                        .as_deref()
                        .map(|r| Untrusted::sanitize(&crate::redact::text(r), MAX_TEXT_BYTES)),
                    balance: view.map(|v| fmt_money(v.balance)),
                    realised_pnl: realised,
                    unrealised_pnl: view.map(|v| fmt_money(v.unrealised)),
                    equity: view.map(|v| fmt_money(v.equity)),
                    open_orders: state.open_orders_of(&info.id).count(),
                    unresolved_orders: state.unresolved(&info.id),
                    strategies_armed: state.strategies_armed(&info.id),
                    guard_tripped,
                }
            })
            .collect()
    }

    fn positions(&self, account: Option<&str>, limit: usize) -> (Vec<PositionSummary>, bool) {
        let state = self.cache.read();
        let mut out = Vec::new();
        let mut truncated = false;
        for pos in state.all_positions() {
            if let Some(acct) = account
                && pos.account.0 != acct
            {
                continue;
            }
            if out.len() >= limit {
                truncated = true;
                break;
            }
            let prod = catalog::get(pos.contract.product);
            let avg_price = pos.avg_price.map(|p| match &prod {
                Some(pr) => pr
                    .price
                    .format::<32>(Price(p.round() as i64))
                    .as_str()
                    .to_owned(),
                None => format!("{p:.4}"),
            });
            out.push(PositionSummary {
                account: pos.account.0.clone(),
                contract: fmt_contract(pos.contract),
                qty: fmt_qty(lines_core::Qty(pos.qty), prod.as_ref()),
                avg_price,
                unrealised_pnl: Some(fmt_money(pos.unrealised)),
                realised_pnl: fmt_money(Money::ZERO),
                mark_price: pos.marked_at.map(|t| format!("{}ms", t.0)),
            });
        }
        (out, truncated)
    }

    fn orders(
        &self,
        account: Option<&str>,
        include_finished: bool,
        limit: usize,
    ) -> (Vec<OrderSummary>, bool) {
        let state = self.cache.read();
        let mut out = Vec::new();
        let mut truncated = false;

        let mut push_if = |o: &Order, unresolved: bool| -> bool {
            if let Some(acct) = account
                && o.account.0 != acct
            {
                return true;
            }
            if out.len() >= limit {
                truncated = true;
                return false;
            }
            out.push(order_to_summary(o, unresolved));
            true
        };

        for o in state.all_open_orders() {
            if !push_if(o, false) {
                return (out, truncated);
            }
        }
        for o in state.all_unresolved_orders() {
            if !push_if(o, true) {
                return (out, truncated);
            }
        }
        if include_finished {
            for o in state.all_finished_orders().rev() {
                if !push_if(o, false) {
                    return (out, truncated);
                }
            }
        }
        (out, truncated)
    }

    fn fills(&self, account: Option<&str>, limit: usize) -> (Vec<FillSummary>, bool) {
        let state = self.cache.read();
        let all: Vec<_> = state.fills().collect();
        let mut out = Vec::new();
        let mut truncated = false;
        for f in all.into_iter().rev() {
            if let Some(acct) = account
                && f.account.0 != acct
            {
                continue;
            }
            if out.len() >= limit {
                truncated = true;
                break;
            }
            let prod = catalog::get(f.contract.product);
            out.push(FillSummary {
                order_id: f.order.0,
                account: f.account.0.clone(),
                contract: fmt_contract(f.contract),
                side: fmt_side(f.side).to_owned(),
                qty: fmt_qty(f.qty, prod.as_ref()),
                price: fmt_price(f.price, prod.as_ref()),
                fee: fmt_money(f.fee),
                time_ms: f.at.0,
                origin: if f.reconciled {
                    "reconciled".to_owned()
                } else {
                    "execution".to_owned()
                },
            });
        }
        (out, truncated)
    }

    fn quote(&self, symbol: &str, depth_levels: usize) -> Option<QuoteSnapshot> {
        let store = self.find_store(symbol)?;
        let stale_secs = store.stale_for().map(|d| d.as_secs());
        let data = store.read();
        let prod = &data.product;
        let bids = data
            .book
            .levels(BookSide::Bid)
            .take(depth_levels)
            .map(|(p, lvl)| BookLevel {
                price: prod.price.format::<32>(p).as_str().to_owned(),
                qty: fmt_qty(lvl.qty, Some(prod)),
            })
            .collect();
        let asks = data
            .book
            .levels(BookSide::Ask)
            .take(depth_levels)
            .map(|(p, lvl)| BookLevel {
                price: prod.price.format::<32>(p).as_str().to_owned(),
                qty: fmt_qty(lvl.qty, Some(prod)),
            })
            .collect();
        Some(QuoteSnapshot {
            symbol: prod.symbol.to_owned(),
            contract: data.contract_label().map(|s| s.as_str().to_owned()),
            provider: data.provider.to_owned(),
            status: format!("{:?}", data.status),
            last_trade: data
                .last_trade
                .map(|p| prod.price.format::<32>(p).as_str().to_owned()),
            bid: data
                .bid
                .map(|p| prod.price.format::<32>(p).as_str().to_owned()),
            ask: data
                .ask
                .map(|p| prod.price.format::<32>(p).as_str().to_owned()),
            market_time_ms: data.market_time.map(|t| t.0),
            stale_secs,
            bids,
            asks,
        })
    }

    fn bars(&self, symbol: &str, limit: usize) -> Option<BarsSnapshot> {
        let store = self.find_store(symbol)?;
        let data = store.read();
        let prod = &data.product;
        let all = data.series.bars();
        let total = all.len();
        let start = total.saturating_sub(limit);
        let bars = all[start..]
            .iter()
            .map(|b| BarItem {
                time_ms: b.time.0,
                open: prod.price.format::<32>(b.open).as_str().to_owned(),
                high: prod.price.format::<32>(b.high).as_str().to_owned(),
                low: prod.price.format::<32>(b.low).as_str().to_owned(),
                close: prod.price.format::<32>(b.close).as_str().to_owned(),
                volume: fmt_qty(b.volume, Some(prod)),
            })
            .collect();
        Some(BarsSnapshot {
            symbol: prod.symbol.to_owned(),
            contract: data.contract_label().map(|s| s.as_str().to_owned()),
            provider: data.provider.to_owned(),
            period_ms: data.series.period_ms(),
            total_available: total,
            truncated: total > limit,
            bars,
        })
    }

    fn strategies(&self) -> Vec<StrategySummary> {
        let src = self
            .strategies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(src) = src else {
            return Vec::new();
        };
        let trade = self.cache.read();
        src.snapshot()
            .into_iter()
            .map(|s| {
                let (state_enum, reason_str) = trade
                    .strategy(s.id)
                    .map(|(st, r)| (st, r.map(str::to_owned)))
                    .unwrap_or((s.state, s.reason));
                StrategySummary {
                    id: u64::from(s.id.0),
                    label: Untrusted::sanitize(&s.label, 256),
                    strategy: s.strategy,
                    version: s.version,
                    account: s.account.0,
                    contract: fmt_contract(s.contract),
                    state: format!("{state_enum:?}").to_lowercase(),
                    reason: reason_str
                        .as_deref()
                        .map(|r| Untrusted::sanitize(&crate::redact::text(r), MAX_TEXT_BYTES)),
                    fault: s
                        .fault
                        .as_deref()
                        .map(|f| Untrusted::sanitize(&crate::redact::text(f), MAX_TEXT_BYTES)),
                    rolled: s.rolled.is_some(),
                    decisions_count: s.decisions.len(),
                }
            })
            .collect()
    }

    fn logs(&self, limit: usize, filter: Option<&str>) -> Vec<Untrusted<String>> {
        crate::logs::recent_redacted(limit, filter)
            .into_iter()
            .map(|line| Untrusted::sanitize(&line, MAX_TEXT_BYTES))
            .collect()
    }

    fn workspace_summary(&self) -> WorkspaceSummary {
        let mut ws = self
            .workspace
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        ws.active_feeds = self
            .feeds
            .stores()
            .into_iter()
            .map(|s| {
                let d = s.read();
                match d.contract_label() {
                    Some(c) => format!("{} ({})", c.as_str(), d.provider),
                    None => format!("{} ({})", d.product.symbol, d.provider),
                }
            })
            .collect();
        ws
    }
}

/// Thread-safe, GPUI-free M2 paper/sim action provider (decision 0040).
///
/// Validates proposals, enforces paper/sim-only accounts and price-drift checks, and submits
/// commands to `TradingHandle` tagged with `Source::Agent(AgentId(1))` where `TradingCore`'s
/// fail-closed `AgentLimits` enforce independently.
struct AppActionProvider {
    paper_acting: Arc<AtomicBool>,
    accounts: Arc<RwLock<Vec<AccountInfo>>>,
    feeds: FeedRegistry,
    trading_handle: TradingHandle,
    allowed_products: Arc<RwLock<Vec<ProductId>>>,
}

impl AppActionProvider {
    fn find_store(&self, symbol: &str) -> Option<Arc<lines_feed::store::ChartStore>> {
        let want = symbol.trim();
        if want.is_empty() {
            return None;
        }
        for store in self.feeds.stores() {
            let data = store.read();
            if data.product.symbol.eq_ignore_ascii_case(want) {
                return Some(store.clone());
            }
            if let Some(label) = data.contract_label()
                && label.as_str().eq_ignore_ascii_case(want)
            {
                return Some(store.clone());
            }
        }
        None
    }

    fn verify_paper_account(&self, account_id: &str) -> Result<AccountInfo, String> {
        let list = self.accounts.read().unwrap_or_else(|e| e.into_inner());
        let acct = list
            .iter()
            .find(|a| a.id.0 == account_id)
            .cloned()
            .ok_or_else(|| format!("unknown account '{account_id}'"))?;
        if !acct.paper && acct.badge != "SIM" {
            return Err(format!(
                "account '{account_id}' ({}) is not paper/sim; live agent acting is disabled in M2",
                acct.badge
            ));
        }
        if let Some(reason) = &acct.read_only {
            return Err(format!("account '{account_id}' is read-only: {reason}"));
        }
        Ok(acct)
    }

    fn current_ref_price(&self, symbol: &str) -> Option<(f64, lines_core::Product, ContractKey)> {
        let store = self.find_store(symbol)?;
        let data = store.read();
        let prod = data.product.clone();
        let contract = data.contract?;
        let px = data.last_trade.or(data.bid).or(data.ask)?;
        let px_f = prod.price.scale.to_f64(px);
        Some((px_f, prod, contract))
    }
}

impl ActionProvider for AppActionProvider {
    fn paper_acting_enabled(&self) -> bool {
        self.paper_acting.load(Ordering::Relaxed)
    }

    fn prepare_place_order(
        &self,
        args: &StageOrderArgs,
    ) -> Result<(OrderProposal, String), String> {
        let acct = self.verify_paper_account(&args.account)?;
        let store = self
            .find_store(&args.symbol)
            .ok_or_else(|| format!("no active feed subscription for symbol '{}'", args.symbol))?;
        let (prod, contract, ref_price) = {
            let data = store.read();
            let prod = data.product.clone();
            let contract = data.contract.ok_or_else(|| {
                format!("feed for '{}' has no resolved contract yet", args.symbol)
            })?;
            let px = data
                .last_trade
                .or(data.bid)
                .or(data.ask)
                .map(|p| prod.price.scale.to_f64(p));
            (prod, contract, px)
        };
        {
            let allowed = self
                .allowed_products
                .read()
                .unwrap_or_else(|e| e.into_inner());
            if !allowed.contains(&prod.id) {
                return Err(format!(
                    "product '{}' is not in Settings › General › Agent allowed products",
                    prod.symbol
                ));
            }
        }
        let side = match args.side.to_lowercase().as_str() {
            "buy" => "buy",
            "sell" => "sell",
            other => return Err(format!("invalid side '{other}' (expected buy or sell)")),
        };
        let qty = prod
            .qty
            .parse_decimal(&args.qty)
            .map_err(|e| format!("invalid qty '{}': {e}", args.qty))?;
        if qty.0 <= 0 {
            return Err("order qty must be positive".into());
        }
        let kind = args.kind.to_lowercase();
        match kind.as_str() {
            "market" => {}
            "limit" => {
                let raw = args
                    .price
                    .as_deref()
                    .ok_or_else(|| "limit order requires 'price'".to_owned())?;
                prod.price
                    .scale
                    .parse_decimal(raw)
                    .map_err(|e| format!("invalid limit price '{raw}': {e}"))?;
            }
            "stop" => {
                let raw = args
                    .stop_price
                    .as_deref()
                    .ok_or_else(|| "stop order requires 'stop_price'".to_owned())?;
                prod.price
                    .scale
                    .parse_decimal(raw)
                    .map_err(|e| format!("invalid stop_price '{raw}': {e}"))?;
            }
            other => {
                return Err(format!(
                    "invalid order kind '{other}' (expected market, limit, stop)"
                ));
            }
        }
        let ttl_secs = args
            .ttl_secs
            .unwrap_or(DEFAULT_ORDER_TTL_SECS)
            .clamp(MIN_ORDER_TTL_SECS, MAX_ORDER_TTL_SECS);
        let max_drift_ticks = args.max_drift_ticks.unwrap_or(DEFAULT_MAX_DRIFT_TICKS);
        let contract_label = fmt_contract(contract);
        let qty_str = fmt_qty(qty, Some(&prod));
        let price_desc = match kind.as_str() {
            "market" => "MKT".to_owned(),
            "limit" => format!("LMT @ {}", args.price.as_deref().unwrap_or("")),
            "stop" => format!("STP @ {}", args.stop_price.as_deref().unwrap_or("")),
            _ => kind.clone(),
        };
        let summary = format!(
            "{} {} {} {} on {} [{}]",
            side.to_uppercase(),
            qty_str,
            contract_label,
            price_desc,
            acct.name,
            acct.badge
        );
        let proposal = OrderProposal {
            account: acct.id.0,
            account_badge: acct.badge.to_owned(),
            symbol: prod.symbol.to_owned(),
            contract: contract_label,
            side: side.to_owned(),
            kind,
            qty: qty_str,
            price: args.price.clone(),
            stop_price: args.stop_price.clone(),
            reference_price: ref_price,
            max_drift_ticks,
            ttl_secs,
        };
        Ok((proposal, summary))
    }

    fn prepare_action(&self, proposal: &ActionProposal) -> Result<String, String> {
        match proposal {
            ActionProposal::PlaceOrder(p) => Ok(format!(
                "{} {} {} [{}]",
                p.side.to_uppercase(),
                p.qty,
                p.contract,
                p.account_badge
            )),
            ActionProposal::CancelOrder { account, order_id } => {
                let acct = self.verify_paper_account(account)?;
                Ok(format!(
                    "Cancel order #{order_id} on {} [{}]",
                    acct.name, acct.badge
                ))
            }
            ActionProposal::CancelAll { account, symbol } => {
                let acct = self.verify_paper_account(account)?;
                match symbol {
                    Some(s) => Ok(format!(
                        "Cancel all {s} orders on {} [{}]",
                        acct.name, acct.badge
                    )),
                    None => Ok(format!(
                        "Cancel ALL open orders on {} [{}]",
                        acct.name, acct.badge
                    )),
                }
            }
            ActionProposal::Flatten { account, symbol } => {
                let acct = self.verify_paper_account(account)?;
                match symbol {
                    Some(s) => Ok(format!("Flatten {s} on {} [{}]", acct.name, acct.badge)),
                    None => Ok(format!(
                        "Flatten ALL positions on {} [{}]",
                        acct.name, acct.badge
                    )),
                }
            }
        }
    }

    fn execute_action(&self, proposal: &ActionProposal) -> Result<serde_json::Value, String> {
        if !self.paper_acting_enabled() {
            return Err("agent paper trading was disabled before execution".into());
        }
        match proposal {
            ActionProposal::PlaceOrder(p) => {
                let _ = self.verify_paper_account(&p.account)?;
                let (now_px, prod, contract) = self
                    .current_ref_price(&p.symbol)
                    .ok_or_else(|| format!("feed for '{}' is no longer active", p.symbol))?;
                // Price-drift check (decision 0040 M2).
                if let Some(ref_px) = p.reference_price {
                    let tick_f = prod.price.tick as f64 * prod.price.scale.num() as f64
                        / prod.price.scale.den().max(1) as f64;
                    if tick_f > 0.0 {
                        let drift_ticks = ((now_px - ref_px).abs() / tick_f).round() as u32;
                        if drift_ticks > p.max_drift_ticks {
                            return Err(format!(
                                "price drifted {drift_ticks} ticks since proposal (max {}); order aborted",
                                p.max_drift_ticks
                            ));
                        }
                    }
                }
                let side = if p.side == "buy" {
                    Side::Buy
                } else {
                    Side::Sell
                };
                let qty = prod
                    .qty
                    .parse_decimal(&p.qty)
                    .map_err(|e| format!("invalid qty: {e}"))?;
                let kind = match p.kind.as_str() {
                    "market" => OrderKind::Market,
                    "limit" => {
                        let units = prod
                            .price
                            .scale
                            .parse_decimal(p.price.as_deref().unwrap_or(""))
                            .map_err(|e| format!("invalid limit price: {e}"))?;
                        OrderKind::Limit {
                            price: Price(units),
                        }
                    }
                    "stop" => {
                        let units = prod
                            .price
                            .scale
                            .parse_decimal(p.stop_price.as_deref().unwrap_or(""))
                            .map_err(|e| format!("invalid stop price: {e}"))?;
                        OrderKind::Stop {
                            trigger: Price(units),
                        }
                    }
                    other => return Err(format!("unsupported order kind '{other}'")),
                };
                let cmd_id = self.trading_handle.submit(
                    TradeSource::Agent(AgentId(1)),
                    TradeCommand::PlaceOrder(OrderSpec {
                        account: AccountId::new(&p.account),
                        contract,
                        side,
                        qty,
                        kind,
                    }),
                );
                Ok(serde_json::json!({
                    "submitted": true,
                    "command_id": cmd_id.0,
                    "account": p.account,
                    "contract": p.contract,
                    "side": p.side,
                    "qty": p.qty,
                    "kind": p.kind
                }))
            }
            ActionProposal::CancelOrder { account, order_id } => {
                let _ = self.verify_paper_account(account)?;
                let cmd_id = self.trading_handle.submit(
                    TradeSource::Agent(AgentId(1)),
                    TradeCommand::CancelOrder {
                        account: AccountId::new(account),
                        order: OrderId(*order_id),
                    },
                );
                Ok(serde_json::json!({
                    "submitted": true,
                    "command_id": cmd_id.0,
                    "cancelled_order_id": order_id
                }))
            }
            ActionProposal::CancelAll { account, symbol } => {
                let _ = self.verify_paper_account(account)?;
                let contract = symbol
                    .as_deref()
                    .and_then(|s| self.find_store(s))
                    .and_then(|st| st.read().contract);
                let cmd_id = self.trading_handle.submit(
                    TradeSource::Agent(AgentId(1)),
                    TradeCommand::CancelAll {
                        account: AccountId::new(account),
                        contract,
                    },
                );
                Ok(serde_json::json!({
                    "submitted": true,
                    "command_id": cmd_id.0
                }))
            }
            ActionProposal::Flatten { account, symbol } => {
                let _ = self.verify_paper_account(account)?;
                let contract = symbol
                    .as_deref()
                    .and_then(|s| self.find_store(s))
                    .and_then(|st| st.read().contract);
                let cmd_id = self.trading_handle.submit(
                    TradeSource::Agent(AgentId(1)),
                    TradeCommand::Flatten {
                        account: AccountId::new(account),
                        contract,
                    },
                );
                Ok(serde_json::json!({
                    "submitted": true,
                    "command_id": cmd_id.0
                }))
            }
        }
    }

    fn stop_agent(&self, flatten: bool) -> Result<serde_json::Value, String> {
        let cmd_id = self.trading_handle.submit(
            TradeSource::Agent(AgentId(1)),
            TradeCommand::StopAgent { id: None, flatten },
        );
        Ok(serde_json::json!({
            "stopped": true,
            "flatten": flatten,
            "command_id": cmd_id.0
        }))
    }
}

/// GPUI global owning the interactive Agent Access server and approval gates.
pub struct AgentRuntime {
    server: Option<AgentServer>,
    gate: Arc<ConnectionGate>,
    order_gate: Arc<OrderApprovalGate>,
    control: Arc<ControlLayer>,
    paper_acting: Arc<AtomicBool>,
    allowed_products: Arc<RwLock<Vec<ProductId>>>,
    trading_handle: TradingHandle,
    strategies: Arc<RwLock<Option<Arc<dyn StrategySource>>>>,
    workspace: Arc<RwLock<WorkspaceSummary>>,
    endpoint_override: Option<String>,
    last_error: Option<String>,
}

impl Global for AgentRuntime {}

impl AgentRuntime {
    /// Initialize the global runtime (does not bind IPC until [`Self::set_enabled`] is called).
    pub fn new(
        trading: &Trading,
        feeds: FeedRegistry,
        strategies: Option<Arc<dyn StrategySource>>,
        endpoint_override: Option<String>,
    ) -> Self {
        let strategies_slot = Arc::new(RwLock::new(strategies));
        let workspace_slot = Arc::new(RwLock::new(WorkspaceSummary::default()));
        let paper_acting = Arc::new(AtomicBool::new(false));
        let allowed_products = Arc::new(RwLock::new(Vec::new()));
        let trading_handle = trading.handle().clone();

        let reader = Arc::new(AppReadProvider::new(
            trading.account_list(),
            trading.cache.clone(),
            feeds.clone(),
            strategies_slot.clone(),
            workspace_slot.clone(),
        ));
        let actions = Arc::new(AppActionProvider {
            paper_acting: paper_acting.clone(),
            accounts: trading.account_list(),
            feeds,
            trading_handle: trading_handle.clone(),
            allowed_products: allowed_products.clone(),
        });
        let order_gate = Arc::new(OrderApprovalGate::require_approval());
        let audit = crate::data_dir::root()
            .and_then(|dir| AuditLog::open(default_audit_path(&dir)).ok())
            .map(Arc::new)
            .unwrap_or_else(|| Arc::new(AuditLog::noop()));

        let control = Arc::new(ControlLayer::with_providers(
            AppMeta::current(env!("CARGO_PKG_VERSION")),
            reader,
            actions,
            order_gate.clone(),
            audit,
        ));
        let gate = Arc::new(ConnectionGate::require_approval());
        AgentRuntime {
            server: None,
            gate,
            order_gate,
            control,
            paper_acting,
            allowed_products,
            trading_handle,
            strategies: strategies_slot,
            workspace: workspace_slot,
            endpoint_override,
            last_error: None,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.server.is_some()
    }

    pub fn active_clients(&self) -> usize {
        self.gate.active_clients()
    }

    pub fn pending_approval(&self) -> Option<PendingConnection> {
        self.gate.current_pending()
    }

    pub fn decide_approval(&self, id: u64, allow: bool) -> bool {
        self.gate.decide(id, allow)
    }

    pub fn pending_action(&self) -> Option<PendingAction> {
        self.order_gate.current_pending()
    }

    pub fn decide_action(&self, id: u64, allow: bool) -> bool {
        self.order_gate.decide(id, allow)
    }

    pub fn set_paper_acting(&self, enabled: bool) {
        self.paper_acting.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.order_gate.deny_all_pending();
        }
    }

    pub fn set_allowed_products(&self, symbols: &[String]) {
        let ids: Vec<ProductId> = symbols
            .iter()
            .filter_map(|s| catalog::by_symbol(s).map(|p| p.id))
            .collect();
        *self
            .allowed_products
            .write()
            .unwrap_or_else(|e| e.into_inner()) = ids.clone();
        let limits = AgentLimits {
            allowed_products: ids,
            ..AgentLimits::default()
        };
        let _ = self.trading_handle.submit(
            TradeSource::Palette,
            TradeCommand::SetAgentLimits { limits },
        );
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn update_workspace_summary(&self, summary: WorkspaceSummary) {
        *self.workspace.write().unwrap_or_else(|e| e.into_inner()) = summary;
    }

    pub fn set_strategies(&self, src: Option<Arc<dyn StrategySource>>) {
        *self.strategies.write().unwrap_or_else(|e| e.into_inner()) = src;
    }

    /// Start or stop the local IPC listener live (called from startup and Settings › General).
    pub fn set_enabled(&mut self, enabled: bool) -> Result<()> {
        if !enabled {
            self.gate.deny_all_pending();
            self.order_gate.deny_all_pending();
            self.server = None;
            self.last_error = None;
            return Ok(());
        }
        if self.server.is_some() {
            return Ok(());
        }
        let dir = crate::data_dir::root()
            .ok_or_else(|| anyhow!("cannot determine Lines data directory for agent access"))?;
        let endpoint = match self.endpoint_override.as_deref() {
            Some(raw) => Endpoint::from_override(raw)?,
            None => default_endpoint(&dir)?,
        };
        let token_path = default_token_path(&dir);
        match AgentServer::start_with_gate(
            ServerConfig {
                endpoint,
                token_path,
            },
            self.control.clone(),
            self.gate.clone(),
        ) {
            Ok(srv) => {
                self.server = Some(srv);
                self.last_error = None;
                Ok(())
            }
            Err(e) => {
                self.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    /// Helper for UI callers to toggle agent access live on the GPUI `App`.
    pub fn apply_enabled(cx: &mut App, enabled: bool) {
        if cx.has_global::<AgentRuntime>() {
            let rt = cx.global_mut::<AgentRuntime>();
            if let Err(e) = rt.set_enabled(enabled) {
                tracing::error!(error = %e, "failed to toggle agent access");
            }
        }
    }

    pub fn apply_paper_acting(cx: &mut App, enabled: bool) {
        if let Some(rt) = cx.try_global::<AgentRuntime>() {
            rt.set_paper_acting(enabled);
        }
    }

    pub fn apply_allowed_products(cx: &mut App, symbols: &[String]) {
        if let Some(rt) = cx.try_global::<AgentRuntime>() {
            rt.set_allowed_products(symbols);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_agent::{ClientKind, PeerInfo, Scope, protocol::Request};
    use serde_json::json;

    #[test]
    fn fmt_qty_formats_futures_and_fractional_crypto() {
        let es = catalog::by_symbol("ES").expect("ES in catalog");
        assert_eq!(fmt_qty(lines_core::Qty(12), Some(&es)), "12");
        let btc = catalog::by_symbol("BTC/USD").expect("BTC/USD in catalog");
        assert_eq!(
            fmt_qty(lines_core::Qty(4_792_579), Some(&btc)),
            "0.04792579"
        );
    }

    #[test]
    fn redaction_strips_secrets_from_logs_and_reject_reasons() {
        let secret_lines = [
            "INFO auth failed: Authorization: Bearer sk-live-SUPERSECRETTOKEN1234567890",
            "WARN connect password=MyTopSecretPassword99 user=trader@example.com",
            "ERROR api_key=abc123def456ghi789jkl012mno345pqr",
        ];
        for raw in secret_lines {
            let redacted = crate::redact::text(raw);
            let wrapped = Untrusted::sanitize(&redacted, MAX_TEXT_BYTES);
            assert_eq!(wrapped.trust, Untrusted::<String>::TRUST_LABEL);
            assert!(
                !wrapped.data.contains("SUPERSECRETTOKEN"),
                "token leaked: {}",
                wrapped.data
            );
            assert!(
                !wrapped.data.contains("MyTopSecretPassword99"),
                "password leaked: {}",
                wrapped.data
            );
            assert!(
                !wrapped.data.contains("trader@example.com"),
                "email leaked: {}",
                wrapped.data
            );
            assert!(
                !wrapped.data.contains("abc123def456ghi789jkl012mno345pqr"),
                "api_key leaked: {}",
                wrapped.data
            );
        }
    }

    #[test]
    fn control_layer_with_app_read_provider_serves_all_read_tools() {
        let accounts = Arc::new(RwLock::new(vec![AccountInfo::paper(
            lines_trading::AccountId("paper-1".into()),
            "Paper One".into(),
            None,
        )]));
        let cache = Arc::new(TradeCache::for_test(Vec::new()));
        let feeds = FeedRegistry::new();
        let strategies: Arc<RwLock<Option<Arc<dyn StrategySource>>>> = Arc::new(RwLock::new(None));
        let workspace = Arc::new(RwLock::new(WorkspaceSummary {
            workspace_name: Some(Untrusted::sanitize("Desk A", 64)),
            window_count: 1,
            tab_count: 2,
            pane_count: 3,
            panes: Vec::new(),
            active_feeds: Vec::new(),
        }));
        let provider = Arc::new(AppReadProvider::new(
            accounts, cache, feeds, strategies, workspace,
        ));
        let ctl = ControlLayer::with_reader(AppMeta::current("0.3.31-test"), provider);

        let resp = ctl
            .handle(
                ClientKind::Mcp,
                Scope::ReadOnly,
                &PeerInfo { pid: Some(77) },
                Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: "tools/call".into(),
                    params: Some(json!({ "name": "get_accounts", "arguments": {} })),
                },
            )
            .unwrap();
        let text = resp.result.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        let val: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(val["accounts"][0]["id"], "paper-1");
        assert_eq!(val["accounts"][0]["badge"], "PAPER");
        assert_eq!(
            val["accounts"][0]["name"]["trust"],
            "untrusted_external_data"
        );

        let ws_resp = ctl
            .handle(
                ClientKind::Mcp,
                Scope::ReadOnly,
                &PeerInfo { pid: Some(77) },
                Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(2)),
                    method: "tools/call".into(),
                    params: Some(json!({ "name": "get_workspace_summary", "arguments": {} })),
                },
            )
            .unwrap();
        let ws_text = ws_resp.result.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        let ws_val: serde_json::Value = serde_json::from_str(&ws_text).unwrap();
        assert_eq!(ws_val["pane_count"], 3);
        assert_eq!(ws_val["workspace_name"]["data"], "Desk A");
    }
}
