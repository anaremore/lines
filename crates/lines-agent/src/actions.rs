//! Paper acting proposals, in-app order approval gate, and [`ActionProvider`] (decision 0040, M2).
//!
//! Every order-mutating action from an agent goes through:
//! 1. [`ActionProvider::prepare_place_order`] (validates a Lines paper account, symbol, captures reference price).
//! 2. [`OrderApprovalGate::request`] (shows in-app approval card with TTL; click-outside / Esc / timeout denies).
//! 3. [`ActionProvider::execute_action`] (re-checks market price drift vs `max_drift_ticks`, then
//!    dispatches `Source::Agent` to `TradingCore`, where fail-closed `AgentLimits` enforce independently).
//!
//! `stop_agent` is the emergency kill switch and executes immediately without waiting on approval.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::approval::ApprovalOutcome;
use crate::ipc::PeerInfo;

/// Default and maximum TTL for an in-app order approval card.
pub const DEFAULT_ORDER_TTL_SECS: u64 = 30;
pub const MIN_ORDER_TTL_SECS: u64 = 5;
pub const MAX_ORDER_TTL_SECS: u64 = 60;
/// Default maximum market price drift (in ticks) allowed between proposal and approval.
pub const DEFAULT_MAX_DRIFT_TICKS: u32 = 8;

/// Arguments parsed from MCP `stage_order`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StageOrderArgs {
    pub account: String,
    pub symbol: String,
    pub side: String,
    pub kind: String,
    pub qty: String,
    pub price: Option<String>,
    pub stop_price: Option<String>,
    /// Optional bracket stop loss: an exact price (`"7690.00"`) or an offset from the entry
    /// (`"10pt"`, `"40t"`). With either leg the order goes as one bracket.
    #[serde(default)]
    pub stop_loss: Option<String>,
    /// Optional bracket take profit, as `stop_loss`.
    #[serde(default)]
    pub take_profit: Option<String>,
    pub ttl_secs: Option<u64>,
    pub max_drift_ticks: Option<u32>,
}

/// Validated order proposal shown in the in-app approval card.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OrderProposal {
    pub account: String,
    pub account_badge: String,
    pub symbol: String,
    pub contract: String,
    pub side: String,
    pub kind: String,
    pub qty: String,
    pub price: Option<String>,
    pub stop_price: Option<String>,
    /// The bracket's stop loss, resolved to an exact price on the product's tick grid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    /// The bracket's take profit, resolved to an exact price on the product's tick grid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    pub reference_price: Option<f64>,
    pub max_drift_ticks: u32,
    pub ttl_secs: u64,
}

/// One agent action awaiting explicit human approval in Lines.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ActionProposal {
    /// Boxed: the order (with its bracket legs) is far larger than the other actions.
    PlaceOrder(Box<OrderProposal>),
    CancelOrder {
        account: String,
        order_id: u64,
    },
    /// `symbol`: one contract's orders (as asked, then its exact label once prepared); `None`:
    /// every contract's.
    CancelAll {
        account: String,
        symbol: Option<String>,
    },
    /// `symbol` as in `CancelAll`.
    Flatten {
        account: String,
        symbol: Option<String>,
    },
}

/// Snapshot of a pending order/action approval shown in the in-app card.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingAction {
    pub id: u64,
    pub peer_pid: Option<u32>,
    pub proposal: ActionProposal,
    pub summary: String,
    pub requested_at: Instant,
    pub expires_at: Instant,
}

struct ActionEntry {
    info: PendingAction,
    tx: oneshot::Sender<bool>,
}

/// Thread-safe bridge between the MCP server and the in-app order approval card.
pub struct OrderApprovalGate {
    require_approval: bool,
    next_id: AtomicU64,
    queue: Mutex<VecDeque<ActionEntry>>,
}

impl OrderApprovalGate {
    pub fn require_approval() -> Self {
        OrderApprovalGate {
            require_approval: true,
            next_id: AtomicU64::new(1),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Headless / deterministic test mode: auto-approves without a UI.
    pub fn auto_approve() -> Self {
        OrderApprovalGate {
            require_approval: false,
            next_id: AtomicU64::new(1),
            queue: Mutex::new(VecDeque::new()),
        }
    }

    pub async fn request(
        &self,
        peer: &PeerInfo,
        proposal: ActionProposal,
        summary: String,
        ttl: Duration,
    ) -> ApprovalOutcome {
        if !self.require_approval {
            return ApprovalOutcome::Approved;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let (tx, rx) = oneshot::channel();
        let info = PendingAction {
            id,
            peer_pid: peer.pid,
            proposal,
            summary,
            requested_at: now,
            expires_at: now + ttl,
        };
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(ActionEntry { info, tx });
        }
        // However this wait ends (answered, timed out, or the caller dropped: a closed
        // connection, the server shutting down), the card leaves the queue with it.
        let _leave = crate::approval::LeaveQueue::new(&self.queue, id, |e: &ActionEntry| e.info.id);
        match tokio::time::timeout(ttl, rx).await {
            Ok(Ok(true)) => ApprovalOutcome::Approved,
            Ok(Ok(false)) | Ok(Err(_)) => ApprovalOutcome::Denied,
            Err(_) => ApprovalOutcome::TimedOut,
        }
    }

    pub fn current_pending(&self) -> Option<PendingAction> {
        let q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.front().map(|e| e.info.clone())
    }

    pub fn decide(&self, id: u64, allow: bool) -> bool {
        let entry = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let pos = q.iter().position(|e| e.info.id == id);
            pos.and_then(|i| q.remove(i))
        };
        if let Some(e) = entry {
            let _ = e.tx.send(allow);
            true
        } else {
            false
        }
    }

    pub fn deny_all_pending(&self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(e) = q.pop_front() {
            let _ = e.tx.send(false);
        }
    }
}

/// GPUI-free execution interface implemented by `lines-app` (Lines paper accounts only in M2).
pub trait ActionProvider: Send + Sync {
    /// Whether M2 paper acting is currently enabled in Settings.
    fn paper_acting_enabled(&self) -> bool;

    /// Validate a `stage_order` request against active accounts/symbols and capture the current
    /// reference price for drift checking. Does NOT submit an order.
    fn prepare_place_order(&self, args: &StageOrderArgs)
    -> Result<(OrderProposal, String), String>;

    /// Validate a cancel/flatten request before showing the approval card: the action to approve
    /// and execute, a symbol in it replaced by the one contract it means, and its summary. A
    /// symbol that means no contract, or several, is an error, never every contract.
    fn prepare_action(&self, proposal: ActionProposal) -> Result<(ActionProposal, String), String>;

    /// Execute an already-approved action (re-checking price drift for `PlaceOrder`) via
    /// `Source::Agent` into `TradingCore`.
    fn execute_action(&self, proposal: &ActionProposal) -> Result<Value, String>;

    /// Emergency kill switch (`Command::StopAgent`): executes immediately without UI approval.
    fn stop_agent(&self, flatten: bool) -> Result<Value, String>;
}

/// Default read-only action provider that rejects all acting tools.
#[derive(Default)]
pub struct ReadOnlyActionProvider;

impl ActionProvider for ReadOnlyActionProvider {
    fn paper_acting_enabled(&self) -> bool {
        false
    }
    fn prepare_place_order(
        &self,
        _args: &StageOrderArgs,
    ) -> Result<(OrderProposal, String), String> {
        Err("agent paper trading is disabled".into())
    }
    fn prepare_action(
        &self,
        _proposal: ActionProposal,
    ) -> Result<(ActionProposal, String), String> {
        Err("agent paper trading is disabled".into())
    }
    fn execute_action(&self, _proposal: &ActionProposal) -> Result<Value, String> {
        Err("agent paper trading is disabled".into())
    }
    fn stop_agent(&self, _flatten: bool) -> Result<Value, String> {
        Err("agent paper trading is disabled".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_order_args_take_optional_bracket_legs() {
        let plain: StageOrderArgs = serde_json::from_value(serde_json::json!({
            "account": "paper", "symbol": "MES", "side": "buy", "kind": "limit",
            "qty": "1", "price": "7700.00", "stop_price": null,
            "ttl_secs": null, "max_drift_ticks": null
        }))
        .unwrap();
        assert_eq!((plain.stop_loss, plain.take_profit), (None, None));
        let bracket: StageOrderArgs = serde_json::from_value(serde_json::json!({
            "account": "paper", "symbol": "MES", "side": "buy", "kind": "limit",
            "qty": "1", "price": "7700.00", "stop_price": null,
            "stop_loss": "10pt", "take_profit": "7710.00",
            "ttl_secs": null, "max_drift_ticks": null
        }))
        .unwrap();
        assert_eq!(bracket.stop_loss.as_deref(), Some("10pt"));
        assert_eq!(bracket.take_profit.as_deref(), Some("7710.00"));
    }

    #[tokio::test]
    async fn order_gate_approves_denies_and_expires() {
        let gate = std::sync::Arc::new(OrderApprovalGate::require_approval());
        let prop = ActionProposal::CancelOrder {
            account: "paper".into(),
            order_id: 7,
        };
        // Timeout -> TimedOut (denied).
        let res = gate
            .request(
                &PeerInfo { pid: Some(10) },
                prop.clone(),
                "Cancel #7".into(),
                Duration::from_millis(25),
            )
            .await;
        assert_eq!(res, ApprovalOutcome::TimedOut);
        assert!(gate.current_pending().is_none());

        // Explicit approve.
        let g = gate.clone();
        let p = prop.clone();
        let h = tokio::spawn(async move {
            g.request(
                &PeerInfo { pid: Some(11) },
                p,
                "Cancel #7".into(),
                Duration::from_secs(5),
            )
            .await
        });
        tokio::task::yield_now().await;
        let pending = gate.current_pending().unwrap();
        assert!(gate.decide(pending.id, true));
        assert_eq!(h.await.unwrap(), ApprovalOutcome::Approved);
    }

    /// A staged action whose waiter is dropped (the agent's connection closed, the server
    /// stopping) leaves the queue, so the card can't approve an order nobody waits for.
    #[tokio::test]
    async fn a_dropped_action_request_leaves_the_queue() {
        let gate = std::sync::Arc::new(OrderApprovalGate::require_approval());
        let g = gate.clone();
        let h = tokio::spawn(async move {
            g.request(
                &PeerInfo { pid: Some(12) },
                ActionProposal::CancelOrder {
                    account: "paper".into(),
                    order_id: 8,
                },
                "Cancel #8".into(),
                Duration::from_secs(60),
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(gate.current_pending().is_some());
        h.abort();
        let _ = h.await;
        assert!(gate.current_pending().is_none());
    }
}
