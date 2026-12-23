//! The agent gate inside `TradingCore` (decision 0040, M2).
//!
//! Enforces fail-closed [`AgentLimits`], paper/sim-only accounts (`AccountKind::Unknown` treated
//! as live), forbidden-command rejection, rate limits, daily loss auto-stop, and
//! `Command::StopAgent` (`always_allowed`) before any broker dispatch.

use std::collections::{HashMap, HashSet, VecDeque};

use lines_core::{CivilDate, ContractKey, Price, Qty, UtcMillis};

use super::TradingCore;
use crate::agent::{AgentId, AgentLimits, AgentState};
use crate::broker::Origin;
use crate::command::{BracketSpec, Command, Envelope, OrderSpec, Reject, RejectCode, Source};
use crate::extension::AccountKind;
use crate::position::Position;
use crate::types::{AccountId, Money, OrderId, OrderKind, Side};

const RATE_WINDOW_MS: i64 = 60_000;

/// The price an order's notional is judged at (none for a market order: the mark).
fn order_ref_price(kind: OrderKind) -> Option<Price> {
    match kind {
        OrderKind::Limit { price } => Some(price),
        OrderKind::Stop { trigger } => Some(trigger),
        OrderKind::StopLimit { limit, .. } => Some(limit),
        OrderKind::Market => None,
    }
}

fn deny(message: impl Into<String>) -> Reject {
    Reject::new(RejectCode::Agent, message)
}

/// State owned by `TradingCore` to enforce [`AgentLimits`] and `StopAgent`.
pub(super) struct AgentGateState {
    pub(super) limits: AgentLimits,
    pub(super) stopped: bool,
    pub(super) stop_reason: Option<String>,
    /// Orders placed by `Source::Agent` (used to attribute fills/PnL and cancel on `StopAgent`).
    pub(super) orders: HashSet<OrderId>,
    /// What agent orders opened and nothing has closed yet (exact lots), per account and
    /// contract ([`TradingCore::agent_on_fill`]). Beside a person's opposite lots it can differ
    /// in size and side from the account's own position, which is the net of both.
    pub(super) positions: HashMap<(AccountId, ContractKey), Position>,
    /// Realised PnL (net of fees) on those positions for `day`, whoever closed them.
    pub(super) realised_today: Money,
    pub(super) day: Option<CivilDate>,
    pub(super) submits: VecDeque<UtcMillis>,
    pub(super) modifies: VecDeque<UtcMillis>,
    /// Explicit account kinds (paper accounts default to `Simulated`; everything else defaults
    /// to `Unknown`, which is treated as live and denied under `allow_live == false`).
    pub(super) account_kinds: HashMap<AccountId, AccountKind>,
}

impl Default for AgentGateState {
    fn default() -> Self {
        AgentGateState {
            limits: AgentLimits::default(),
            stopped: false,
            stop_reason: None,
            orders: HashSet::new(),
            positions: HashMap::new(),
            realised_today: Money::ZERO,
            day: None,
            submits: VecDeque::new(),
            modifies: VecDeque::new(),
            account_kinds: HashMap::new(),
        }
    }
}

/// A bracket's protective legs must sit on the protective side of a priced entry: below it
/// (stop) and above it (target) for a buy, the reverse for a sell. A market entry has no price
/// to compare against here, but its two legs must still be in order (a buy's stop below its
/// target).
fn check_bracket_sides(b: &BracketSpec) -> Result<(), Reject> {
    let entry = match b.entry.kind {
        OrderKind::Limit { price } => price,
        OrderKind::Stop { trigger } => trigger,
        OrderKind::StopLimit { limit, .. } => limit,
        OrderKind::Market => {
            if let (Some(s), Some(t)) = (b.stop_loss, b.take_profit) {
                let ok = if b.entry.side == Side::Buy {
                    s < t
                } else {
                    s > t
                };
                if !ok {
                    return Err(deny("bracket stop loss and take profit are inverted"));
                }
            }
            return Ok(());
        }
    };
    let (stop_ok, target_ok) = match b.entry.side {
        Side::Buy => (
            b.stop_loss.is_none_or(|s| s < entry),
            b.take_profit.is_none_or(|t| t > entry),
        ),
        Side::Sell => (
            b.stop_loss.is_none_or(|s| s > entry),
            b.take_profit.is_none_or(|t| t < entry),
        ),
    };
    let side = match b.entry.side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    };
    if !stop_ok {
        let want = if b.entry.side == Side::Buy {
            "below"
        } else {
            "above"
        };
        return Err(deny(format!(
            "bracket stop loss must be {want} the entry price for a {side}"
        )));
    }
    if !target_ok {
        let want = if b.entry.side == Side::Buy {
            "above"
        } else {
            "below"
        };
        return Err(deny(format!(
            "bracket take profit must be {want} the entry price for a {side}"
        )));
    }
    Ok(())
}

/// A market bracket's legs against the live `mark`: a buy's stop below it and target above
/// it, a sell's the reverse (whichever legs are present).
fn check_legs_against(b: &BracketSpec, mark: Price) -> Result<(), Reject> {
    let buy = b.entry.side == Side::Buy;
    let stop_ok = b
        .stop_loss
        .is_none_or(|s| if buy { s < mark } else { s > mark });
    let target_ok = b
        .take_profit
        .is_none_or(|t| if buy { t > mark } else { t < mark });
    if !stop_ok {
        return Err(deny(format!(
            "bracket stop loss must be {} the live market for a market {}",
            if buy { "below" } else { "above" },
            if buy { "buy" } else { "sell" }
        )));
    }
    if !target_ok {
        return Err(deny(format!(
            "bracket take profit must be {} the live market for a market {}",
            if buy { "above" } else { "below" },
            if buy { "buy" } else { "sell" }
        )));
    }
    Ok(())
}

/// What someone else's signed `fill` closes of the agent's signed `mine`, the account holding
/// `before` (the net of the agent's lots and everyone else's): how much is closed, and how much
/// of it by the fill's own quantity (for its fee).
///
/// - A fill that grows the account, or opens it from flat, closes nothing.
/// - One that shrinks it closes the others' lots first, then the agent's.
/// - One that takes it to flat, or through it, closes all the agent has.
fn others_fill_closes(mine: i64, before: i64, fill: i64) -> (i64, i64) {
    let closes = |held: i64, fill: i64| {
        if held.signum() == -fill.signum() {
            held.abs().min(fill.abs())
        } else {
            0
        }
    };
    let off = closes(before, fill);
    if off == 0 {
        return (0, 0);
    }
    let left = fill.abs() - closes(before - mine, fill);
    let hit = closes(mine, fill.signum() * left);
    let closed = if off == before.abs() { mine.abs() } else { hit };
    (closed, hit)
}

impl TradingCore {
    /// Current fail-closed agent limits.
    pub fn agent_limits(&self) -> &AgentLimits {
        &self.agent.limits
    }

    /// Current agent kill-switch state.
    pub fn agent_state(&self) -> AgentState {
        if self.agent.stopped {
            AgentState::Stopped {
                reason: self
                    .agent
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| "stopped".into()),
            }
        } else {
            AgentState::Active
        }
    }

    /// Explicitly record whether an account is Simulated, Live, or Unknown.
    pub fn set_account_kind(&mut self, account: AccountId, kind: AccountKind) {
        self.agent.account_kinds.insert(account, kind);
    }

    /// Account kind for agent-gate checks. PaperBroker accounts default to `Simulated`;
    /// all other accounts default to `Unknown` (fail-closed: treated as live).
    fn effective_account_kind(&self, account: &AccountId) -> AccountKind {
        if let Some(&k) = self.agent.account_kinds.get(account) {
            return k;
        }
        if self.broker.name().eq_ignore_ascii_case("paper") {
            AccountKind::Simulated
        } else {
            AccountKind::Unknown
        }
    }

    /// Handle agent control commands (`StopAgent`, `SetAgentLimits`, `ResumeAgent`) and reject
    /// forbidden commands from `Source::Agent` before any other handler runs.
    pub(super) fn agent_control(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
    ) -> Option<Result<Vec<OrderId>, Reject>> {
        // Handle explicit agent control commands first.
        match &env.command {
            Command::StopAgent { flatten, .. } => {
                // `StopAgent` is always_allowed (kill switch): any source may trigger it.
                return Some(Ok(self.trip_stop_agent(
                    now,
                    "stopped by command".into(),
                    *flatten,
                )));
            }
            Command::SetAgentLimits { limits } => {
                if Origin::of(env.source) != Origin::Manual {
                    return Some(Err(deny("only a human may change agent limits")));
                }
                if let Err(msg) = limits.validate() {
                    return Some(Err(deny(msg)));
                }
                self.agent.limits = limits.clone();
                return Some(Ok(Vec::new()));
            }
            Command::ResumeAgent { .. } => {
                if Origin::of(env.source) != Origin::Manual {
                    return Some(Err(deny("only a human may resume agent trading")));
                }
                self.agent.stopped = false;
                self.agent.stop_reason = None;
                return Some(Ok(Vec::new()));
            }
            _ => {}
        }

        // Enforce strict command allowlist for `Source::Agent` before group/account/strategy handlers.
        if matches!(env.source, Source::Agent(_)) {
            let allowed = matches!(
                env.command,
                Command::PlaceOrder(_)
                    | Command::PlaceBracket(_)
                    | Command::ModifyOrder { .. }
                    | Command::CancelOrder { .. }
                    | Command::CancelAll { .. }
                    | Command::Flatten { .. }
            );
            if !allowed {
                return Some(Err(deny(
                    "this command is never allowed from an agent (decision 0040)",
                )));
            }
        }
        None
    }

    /// Enforce [`AgentLimits`] for an order-mutating command from `Source::Agent`.
    pub(super) fn agent_gate(
        &mut self,
        now: UtcMillis,
        _agent_id: AgentId,
        account: &AccountId,
        cmd: &Command,
    ) -> Result<(), Reject> {
        // CancelOrder, CancelAll, and Flatten are risk-reducing — allowed even when stopped
        // (but still restricted to simulated accounts under allow_live == false).
        let is_reducing = matches!(
            cmd,
            Command::CancelOrder { .. } | Command::CancelAll { .. } | Command::Flatten { .. }
        );

        // Paper/sim-only enforcement (M2: allow_live is hard-false; Unknown treated as live).
        let kind = self.effective_account_kind(account);
        if kind != AccountKind::Simulated {
            return Err(deny(format!(
                "agent trading is restricted to paper/sim accounts (account {account} is {kind:?})"
            )));
        }
        if is_reducing {
            return Ok(());
        }

        if self.agent.stopped {
            let reason = self
                .agent
                .stop_reason
                .as_deref()
                .unwrap_or("agent trading is stopped");
            return Err(deny(format!("agent stopped: {reason}")));
        }

        self.agent_roll_day(now);

        // Check daily loss before accepting new risk.
        if self.agent_total_pnl_today() <= Money(-self.agent.limits.max_daily_loss.0) {
            let reason = format!(
                "agent daily loss limit (${:.2}) reached",
                self.agent.limits.max_daily_loss.to_f64()
            );
            self.trip_stop_agent(now, reason.clone(), false);
            return Err(deny(reason));
        }

        match cmd {
            Command::PlaceOrder(spec) => {
                self.check_agent_rate(now, false)?;
                self.check_agent_order(account, spec)?;
            }
            Command::PlaceBracket(b) => {
                check_bracket_sides(b)?;
                // A market entry fills near the live mark: each leg must sit strictly on its
                // protective side of it, or a leg the market already passed fills at once.
                if b.entry.kind == OrderKind::Market
                    && let Some(mark) = self.marks.get(&b.entry.contract).and_then(|m| m.price())
                {
                    check_legs_against(b, mark)?;
                }
                self.check_agent_rate(now, false)?;
                self.check_agent_order(account, &b.entry)?;
            }
            Command::ModifyOrder {
                order, qty, price, ..
            } => {
                self.check_agent_rate(now, true)?;
                if let Some(existing) = self.orders.get(order) {
                    if !self
                        .agent
                        .limits
                        .allowed_products
                        .contains(&existing.contract.product)
                    {
                        return Err(deny("product is not in agent allowed_products"));
                    }
                    let new_qty = qty.unwrap_or(existing.qty);
                    if new_qty.0 > self.agent.limits.max_order_qty {
                        return Err(deny(format!(
                            "order qty {} exceeds agent max_order_qty {}",
                            new_qty.0, self.agent.limits.max_order_qty
                        )));
                    }
                    // Grown: the projected position as a new order of what is left would be
                    // (this order's own remainder left out), so growing resting orders can't
                    // pass max_position.
                    if new_qty > existing.qty {
                        let left = (new_qty.0 - existing.filled.0).max(0);
                        self.check_agent_position(
                            account,
                            existing.contract,
                            existing.side,
                            left,
                            Some(existing.id),
                        )?;
                    }
                    // The notional at the new price, or at the order's own when it grows (a
                    // shrink only lowers it).
                    if price.is_some() || new_qty > existing.qty {
                        let at = price.or_else(|| order_ref_price(existing.kind));
                        self.check_agent_notional(existing.contract, new_qty, at)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn check_agent_rate(&mut self, now: UtcMillis, is_modify: bool) -> Result<(), Reject> {
        let cutoff = now.0 - RATE_WINDOW_MS;
        let (q, limit, label) = if is_modify {
            (
                &mut self.agent.modifies,
                self.agent.limits.max_modifies_per_min,
                "max_modifies_per_min",
            )
        } else {
            (
                &mut self.agent.submits,
                self.agent.limits.max_submits_per_min,
                "max_submits_per_min",
            )
        };
        while q.front().is_some_and(|t| t.0 <= cutoff) {
            q.pop_front();
        }
        if q.len() as u32 >= limit {
            return Err(deny(format!(
                "agent rate limit {label} ({limit}/min) reached"
            )));
        }
        Ok(())
    }

    fn check_agent_order(&self, account: &AccountId, spec: &OrderSpec) -> Result<(), Reject> {
        if !self
            .agent
            .limits
            .allowed_products
            .contains(&spec.contract.product)
        {
            return Err(deny(format!(
                "product {:?} is not in agent allowed_products",
                spec.contract.product
            )));
        }
        if spec.qty.0 <= 0 {
            return Err(deny("order qty must be positive"));
        }
        if spec.qty.0 > self.agent.limits.max_order_qty {
            return Err(deny(format!(
                "order qty {} exceeds agent max_order_qty {}",
                spec.qty.0, self.agent.limits.max_order_qty
            )));
        }
        self.check_agent_position(account, spec.contract, spec.side, spec.qty.0, None)?;
        self.check_agent_notional(spec.contract, spec.qty, order_ref_price(spec.kind))?;
        Ok(())
    }

    /// Worst-case position check: current signed position + open orders on the same side
    /// (`except` one being modified) + `qty` more on `side`.
    fn check_agent_position(
        &self,
        account: &AccountId,
        contract: ContractKey,
        side: Side,
        qty: i64,
        except: Option<OrderId>,
    ) -> Result<(), Reject> {
        let cur_pos = self
            .accounts
            .get(account)
            .and_then(|a| a.positions.get(&contract))
            .map_or(0, |p| p.qty());
        let open_same_side: i64 = self
            .orders
            .values()
            .filter(|o| {
                o.is_open()
                    && Some(o.id) != except
                    && &o.account == account
                    && o.contract == contract
                    && o.side == side
            })
            .map(|o| o.remaining().0)
            .sum();
        let projected = match side {
            Side::Buy => (cur_pos + open_same_side + qty).abs(),
            Side::Sell => (cur_pos - open_same_side - qty).abs(),
        };
        if projected > self.agent.limits.max_position {
            return Err(deny(format!(
                "projected position {projected} exceeds agent max_position {}",
                self.agent.limits.max_position
            )));
        }
        Ok(())
    }

    fn check_agent_notional(
        &self,
        contract: ContractKey,
        qty: Qty,
        order_price: Option<Price>,
    ) -> Result<(), Reject> {
        let Some(prod) = lines_feed::catalog::get(contract.product) else {
            return Ok(());
        };
        let px = order_price.or_else(|| self.marks.get(&contract).and_then(|m| m.price()));
        let Some(px) = px else {
            return Ok(());
        };
        let price_f = prod.price.scale.to_f64(px).abs();
        let pv = prod.point_value.num as f64 / prod.point_value.den.max(1) as f64;
        let qty_f = qty.0 as f64 / 10f64.powi(prod.qty.decimals as i32);
        let notional = price_f * pv * qty_f;
        let cap = self.agent.limits.max_notional.to_f64();
        if notional > cap {
            return Err(deny(format!(
                "order notional ${notional:.2} exceeds agent max_notional ${cap:.2}"
            )));
        }
        Ok(())
    }

    /// Record a successful agent command for rate-limiting and order ownership tracking.
    pub(super) fn agent_record(&mut self, now: UtcMillis, cmd: &Command, ids: &[OrderId]) {
        match cmd {
            Command::PlaceOrder(_) | Command::PlaceBracket(_) => {
                self.agent.submits.push_back(now);
                for &id in ids {
                    self.agent.orders.insert(id);
                }
            }
            Command::ModifyOrder { .. } => {
                self.agent.modifies.push_back(now);
            }
            _ => {}
        }
    }

    /// Count a fill toward the agent's daily PnL, and auto-trip `StopAgent` if `max_daily_loss`
    /// is breached (decision 0040 §4).
    ///
    /// The agent keeps its own book, apart from everyone else's lots on the account. Its orders
    /// (a bracket's exits too) fill into it whole. Any other fill, a Flatten's (its own
    /// included), a person's or a rule's, closes what [`others_fill_closes`] says, at the fill's
    /// price and with its share of the fee. So a loss counts whoever closes it.
    pub(super) fn agent_on_fill(
        &mut self,
        order: &crate::order::Order,
        price: Price,
        qty: Qty,
        fee: Money,
        after: i64,
        now: UtcMillis,
    ) {
        let key = (order.account.clone(), order.contract);
        let owned = self.agent.orders.contains(&order.id)
            || order.parent.is_some_and(|p| self.agent.orders.contains(&p));
        if !owned && !self.agent.positions.contains_key(&key) {
            return;
        }
        self.agent_roll_day(now);
        let Some(spec) = self.specs.get(&order.contract) else {
            return;
        };
        let pos = self.agent.positions.entry(key.clone()).or_default();
        let mut realised = Money::ZERO;
        if owned {
            realised += spec.money(pos.apply_fill(order.side, price, qty), 1) - fee;
        } else {
            let (mine, fill) = (pos.qty(), order.side.sign() * qty.0);
            let (closed, hit) = others_fill_closes(mine, after - fill, fill);
            if closed > 0 {
                let side = if mine > 0 { Side::Sell } else { Side::Buy };
                realised += spec.money(pos.apply_fill(side, price, Qty(closed)), 1);
                realised -= Money(fee.0 * hit as i128 / qty.0.max(1) as i128);
            }
        }
        if pos.is_flat() {
            self.agent.positions.remove(&key);
        }
        self.agent.realised_today += realised;

        if !self.agent.stopped
            && self.agent_total_pnl_today() <= Money(-self.agent.limits.max_daily_loss.0)
        {
            let reason = format!(
                "agent daily loss limit (${:.2}) breached",
                self.agent.limits.max_daily_loss.to_f64()
            );
            self.trip_stop_agent(now, reason, false);
        }
    }

    /// A paper reset takes the account's positions away with no fill: what the agent still has
    /// there (only beside a person's equal opposite lots, the account being flat) is realised at
    /// the mark, so a reset never erases its loss or leaves it a position.
    pub(super) fn agent_settle(&mut self, now: UtcMillis, account: &AccountId) {
        self.agent_roll_day(now);
        let (marks, specs) = (&self.marks, &self.specs);
        let mut realised = Money::ZERO;
        self.agent.positions.retain(|(a, k), pos| {
            if a != account {
                return true;
            }
            if let (Some(mark), Some(spec)) = (marks.get(k).and_then(|m| m.price()), specs.get(k)) {
                realised += spec.money(pos.unrealised(mark), 1);
            }
            false
        });
        self.agent.realised_today += realised;
    }

    /// Roll the daily PnL on a UTC day change.
    fn agent_roll_day(&mut self, now: UtcMillis) {
        let today = CivilDate::from_utc(now);
        if self.agent.day != Some(today) {
            self.agent.day = Some(today);
            self.agent.realised_today = Money::ZERO;
        }
    }

    /// Realised today plus open on every position the agent holds, each at its own prices.
    fn agent_total_pnl_today(&self) -> Money {
        let mut total = self.agent.realised_today;
        for ((_, contract), pos) in &self.agent.positions {
            if let (Some(mark), Some(spec)) = (
                self.marks.get(contract).and_then(|m| m.price()),
                self.specs.get(contract),
            ) {
                total += spec.money(pos.unrealised(mark), 1);
            }
        }
        total
    }

    /// Trip the agent kill switch, cancel all open agent orders, and optionally flatten
    /// agent-held positions.
    fn trip_stop_agent(&mut self, now: UtcMillis, reason: String, flatten: bool) -> Vec<OrderId> {
        self.agent.stopped = true;
        self.agent.stop_reason = Some(reason);
        let open_agent_orders: Vec<(AccountId, OrderId)> = self
            .agent
            .orders
            .iter()
            .filter_map(|&id| {
                self.orders
                    .get(&id)
                    .filter(|o| o.is_open())
                    .map(|o| (o.account.clone(), id))
            })
            .collect();
        let mut cancelled = Vec::with_capacity(open_agent_orders.len());
        for (account, order) in open_agent_orders {
            let _ =
                self.submit_internal(now, Source::Rule, Command::CancelOrder { account, order });
            cancelled.push(order);
        }
        if flatten {
            // Only where the account is on the agent's side: against a person's larger opposite
            // position, a Flatten would close theirs.
            let positions: Vec<(AccountId, ContractKey)> = self
                .agent
                .positions
                .iter()
                .filter(|((a, k), p)| self.position(a, *k).signum() == p.qty().signum())
                .map(|(k, _)| k.clone())
                .collect();
            for (account, contract) in positions {
                let _ = self.submit_internal(
                    now,
                    Source::Rule,
                    Command::Flatten {
                        account,
                        contract: Some(contract),
                    },
                );
            }
        }
        cancelled
    }
}

#[cfg(test)]
mod tests {
    use super::others_fill_closes;

    #[test]
    fn someone_elses_fill_closes_the_agents_lots_only_with_the_accounts() {
        for (mine, before, fill, want, why) in [
            (1, 1, -1, (1, 1), "the agent alone, closed"),
            (2, 2, -1, (1, 1), "the agent alone, reduced"),
            (1, 1, -2, (1, 1), "reversed"),
            (1, 1, 1, (0, 0), "added beside it"),
            (1, 3, -1, (0, 0), "theirs first"),
            (1, 3, -2, (0, 0), "theirs exactly"),
            (1, 3, -3, (1, 1), "theirs, then the agent's"),
            (1, 0, -1, (0, 0), "opened from an offset flat"),
            (1, 0, 1, (0, 0), "their offset bought back"),
            (1, -1, -1, (0, 0), "their short grown"),
            (1, -2, 1, (0, 0), "their short reduced"),
            (1, -1, 1, (1, 0), "flat by closing theirs: all of it"),
            (1, -1, 2, (1, 0), "through flat"),
            (3, 2, -1, (1, 1), "the agent reduced, their short kept"),
            (3, 2, -2, (3, 2), "flat beside their short"),
        ] {
            assert_eq!(others_fill_closes(mine, before, fill), want, "{why}");
            let mirrored = others_fill_closes(-mine, -before, -fill);
            assert_eq!(mirrored, want, "{why}, mirrored");
        }
    }
}
