//! Ratchet-only stops (`Guardrails::ratchet_stops`): while a position is open, the stops that
//! protect it only move toward profit and never stop covering it.
//!
//! - **Protective stop**: a live (not a held bracket exit) untriggered stop or stop-limit on
//!   the position's closing side, other than a bracket's entry: a bracket's stop loss, a
//!   reduce-only exit, or a plain stop of any size (a stop-and-reverse covers the position too;
//!   counting only stops no larger than it would let one escape by growing). Each covers at
//!   most the position.
//! - **Whose commands**: every source but the core's own (`Source::Rule`) and strategies. A
//!   strategy acts only on its own orders (`cancel_scope`) and manages its own exits (one
//!   canceling its stop to exit with a market order must not be left with the stop working on a
//!   flat contract). An agent or the API acts for the person and is held to it.
//! - **Modify**: a new trigger further from profit (lower for a long's sell stop, higher for a
//!   short's buy stop) is refused; so is a smaller quantity that leaves the position less
//!   covered by stops at least as tight as this one was. Breakeven, trailing and dragging
//!   toward profit pass.
//! - **Cancel**: refused unless other protective stops, at least as tight, acknowledged by the
//!   broker and not already being canceled, cover the whole position (place the tighter stop first, then cancel the old one).
//!   Cancel All cancels everything else and keeps these stops (`ratchet_keeps`).
//! - **Position bracket**: switching to one, when it would replace a tighter stop with its own
//!   wider one, is refused.
//! - **Never blocked**: Flatten, Reverse, a strategy stop with flatten, a reset, OCO and flat
//!   cancels, position-bracket resizes and re-placements, and any `Source::Rule` command: the
//!   core's own cancels don't come through here. A flat contract has no protective stop.
//!   Option Stop triggers (decision 0029) are core-held, not orders: not covered (known gap).
//!
//! Turning it off is a loosening: it waits for the next trade date (`GuardrailTracker::request`).

use std::collections::BTreeSet;

use lines_core::{ContractKey, Price, Qty, UtcMillis};

use super::TradingCore;
use crate::command::{Envelope, Reject, RejectCode, Source};
use crate::order::{Order, OrderState, Role};
use crate::types::{AccountId, OrderId, OrderKind, Side};

/// The refusals' words.
pub(super) const WIDER: &str = "Ratchet-only stops: stop can only move toward profit";
pub(super) const CANCEL: &str = "Ratchet-only stops: flatten the position to remove its stop";
pub(super) const SHRINK: &str = "Ratchet-only stops: the stop must still cover the position";
pub(super) const BRACKET: &str =
    "Ratchet-only stops: the position bracket's stop would be wider than the one working";

/// A stop's trigger while it is still a stop (a triggered stop-limit rests as a limit).
fn trigger(o: &Order) -> Option<Price> {
    match o.kind {
        OrderKind::Stop { trigger } => Some(trigger),
        OrderKind::StopLimit { trigger, .. } if !o.triggered => Some(trigger),
        _ => None,
    }
}

/// How tight a trigger is for a position: larger is closer to profit (a long's sell stop
/// higher, a short's buy stop lower).
fn tightness(position: i64, trigger: Price) -> i64 {
    if position > 0 { trigger.0 } else { -trigger.0 }
}

impl TradingCore {
    /// Whether ratchet-only stops hold for this command: the account's guardrail in force, and
    /// not the core's own command, a fired trigger's exit or a strategy's.
    fn ratchet_on(&mut self, now: UtcMillis, env: &Envelope, account: &AccountId) -> bool {
        if matches!(env.source, Source::Rule | Source::Strategy(_)) || self.triggers.exempt {
            return false;
        }
        // A new trade date first: a looser setting waiting for it applies.
        self.roll_day(now, account);
        self.accounts
            .get(account)
            .is_some_and(|a| a.guard.active.ratchet_stops)
    }

    /// `o` is a stop protecting `position` (see the module's definition).
    fn ratchet_protects(&self, o: &Order, position: i64) -> bool {
        let exit = match position.signum() {
            1 => o.side == Side::Sell,
            -1 => o.side == Side::Buy,
            _ => false,
        };
        o.is_open() && o.role != Role::Entry && !self.exit_held(o) && trigger(o).is_some() && exit
    }

    /// What the account's other protective stops at least as tight as `level` cover, less any
    /// being canceled: each counts its remaining quantity, at most the position.
    fn ratchet_cover(
        &self,
        account: &AccountId,
        contract: ContractKey,
        position: i64,
        except: OrderId,
        level: i64,
    ) -> i64 {
        self.open_orders(account)
            .filter(|o| o.contract == contract && o.id != except)
            .filter(|o| self.ratchet_protects(o, position) && !self.cancel_pending(o.id))
            // Acknowledged: a stop the broker may still refuse covers nothing yet.
            .filter(|o| matches!(o.state, OrderState::Working | OrderState::PartiallyFilled))
            .filter(|o| trigger(o).is_some_and(|t| tightness(position, t) >= level))
            .map(|o| o.remaining().0.min(position.abs()))
            .sum()
    }

    /// A `ModifyOrder` of `o` to `qty` / `price`: refused if it widens a protective stop or
    /// leaves the position less covered.
    pub(super) fn ratchet_modify(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
        o: &Order,
        qty: Option<Qty>,
        price: Option<Price>,
    ) -> Result<(), Reject> {
        if !self.ratchet_on(now, env, &o.account) {
            return Ok(());
        }
        let position = self.position(&o.account, o.contract);
        if !self.ratchet_protects(o, position) {
            return Ok(());
        }
        let Some(old) = trigger(o) else {
            return Ok(());
        };
        // A move asked for and not answered yet counts as made (the broker applies both in turn).
        let old = match self.ratchet_asked.get(&o.id) {
            Some(&a) if tightness(position, a) > tightness(position, old) => a,
            _ => old,
        };
        let new = price.unwrap_or(old);
        if tightness(position, new) < tightness(position, old) {
            return Err(Reject::new(RejectCode::Guardrail, WIDER));
        }
        if let Some(q) = qty
            && q.0 < o.qty.0
        {
            // Judged at this stop's old level: the new trigger is at least as tight, so it
            // still counts there.
            let pos = position.abs();
            let others = self.ratchet_cover(
                &o.account,
                o.contract,
                position,
                o.id,
                tightness(position, old),
            );
            let before = o.remaining().0.min(pos) + others;
            let after = (q.0 - o.filled.0).min(pos) + others;
            // Already short of the position: it may not get shorter.
            if after < pos.min(before) {
                return Err(Reject::new(RejectCode::Guardrail, SHRINK));
            }
        }
        Ok(())
    }

    /// A stop's move passed every check and is going to the broker: until it answers, the next
    /// modify is judged against it (a refused modify records nothing).
    pub(super) fn ratchet_sent(&mut self, o: &Order, price: Option<Price>) {
        if let Some(p) = price
            && trigger(o).is_some()
        {
            self.ratchet_asked.insert(o.id, p);
        }
    }

    /// The broker answered a modify of `id` (`Some`: the trigger it now has) or refused
    /// something on it, or the order ended: a move answered is the order's own trigger again.
    pub(super) fn ratchet_answered(&mut self, id: OrderId, now: Option<Price>) {
        if now.is_none() || self.ratchet_asked.get(&id) == now.as_ref() {
            self.ratchet_asked.remove(&id);
        }
    }

    /// A `CancelOrder` of `id`: a protective stop goes only when stops at least as tight still
    /// cover the position.
    pub(super) fn ratchet_cancel(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
        account: &AccountId,
        id: OrderId,
    ) -> Result<(), Reject> {
        if !self.ratchet_on(now, env, account) {
            return Ok(());
        }
        let Some(o) = self.orders.get(&id) else {
            return Ok(());
        };
        let position = self.position(account, o.contract);
        if !self.ratchet_protects(o, position) {
            return Ok(());
        }
        let Some(t) = trigger(o) else {
            return Ok(());
        };
        let cover = self.ratchet_cover(account, o.contract, position, id, tightness(position, t));
        if cover < position.abs() {
            return Err(Reject::new(RejectCode::Guardrail, CANCEL));
        }
        Ok(())
    }

    /// The protective stops a Cancel All keeps (it cancels everything else), or `None` when
    /// ratchet-only stops are off.
    pub(super) fn ratchet_keeps(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
        account: &AccountId,
    ) -> Option<BTreeSet<OrderId>> {
        if !self.ratchet_on(now, env, account) {
            return None;
        }
        Some(
            self.open_orders(account)
                .filter(|o| self.ratchet_protects(o, self.position(account, o.contract)))
                .map(|o| o.id)
                .collect(),
        )
    }

    /// Switching to a position bracket that cancels `exits` and places its own stop at `stop`:
    /// refused when a canceled protective stop is tighter.
    pub(super) fn ratchet_bracket(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
        account: &AccountId,
        contract: ContractKey,
        exits: &[OrderId],
        stop: Price,
    ) -> Result<(), Reject> {
        if !self.ratchet_on(now, env, account) {
            return Ok(());
        }
        let position = self.position(account, contract);
        let wider = exits
            .iter()
            .filter_map(|id| self.orders.get(id))
            .filter(|o| self.ratchet_protects(o, position))
            .filter_map(trigger)
            .any(|t| tightness(position, t) > tightness(position, stop));
        if wider {
            return Err(Reject::new(RejectCode::Guardrail, BRACKET));
        }
        Ok(())
    }
}
