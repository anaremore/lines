//! Drift and "Match leader" (brief B5), pure: for each follower and contract the position the
//! leader's maps to (`map_position`, signed, 0 for a flat leader) less the follower's own.

use lines_core::{ContractKey, Product, Qty};

use crate::command::{OrderSpec, Reject, RejectCode};
use crate::group::{Mapped, MemberSize, map_position};
use crate::types::{AccountId, OrderKind, Side};

/// A follower's drift on one contract.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Drift {
    /// Expected minus held, in the follower's contracts (0: in line).
    Exact(i64),
    /// The leader's position doesn't map to a whole number: "can't mirror exactly"
    /// (`num / den` is the position it maps to). Never a rounded drift.
    NonWhole { num: i128, den: i128 },
    /// The leader's or the follower's position isn't known (a venue not connected, positions
    /// not loaded yet). Never read as zero.
    Unknown,
}

/// A drift with the last copy failure that may explain it (the origin journal's, or the
/// engine's own since the start).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriftView {
    pub drift: Drift,
    pub cause: Option<String>,
}

/// The drift for known (or unknown) positions. `Err` only when there is no mapping.
pub fn drift(
    leader: Option<i64>,
    follower: Option<i64>,
    size: MemberSize,
    from: &Product,
    to: &Product,
) -> Result<Drift, Reject> {
    let (Some(l), Some(f)) = (leader, follower) else {
        return Ok(Drift::Unknown);
    };
    Ok(match map_position(l, size, from, to)? {
        Mapped::Whole(e) => Drift::Exact(
            e.checked_sub(f)
                .ok_or_else(|| Reject::new(RejectCode::Invalid, "the drift is out of range"))?,
        ),
        Mapped::NotWhole { num, den } => Drift::NonWhole { num, den },
    })
}

/// `owed` from a position `cur`, split into the part that reduces `cur` toward zero and the
/// part that opens beyond it (a sign flip: close first, then open).
pub fn split(cur: i64, owed: i64) -> (i64, i64) {
    if cur == 0 || owed == 0 || cur.signum() == owed.signum() {
        return (0, owed);
    }
    // |reduce| ≤ |owed| with the same sign, so `owed − reduce` can't overflow; `unsigned_abs`
    // keeps i64::MIN exact.
    let mag = owed.unsigned_abs().min(cur.unsigned_abs());
    let reduce = i64::try_from(mag).map_or(owed, |m| owed.signum() * m);
    (reduce, owed - reduce)
}

fn market(account: &AccountId, contract: ContractKey, signed: i64) -> OrderSpec {
    OrderSpec {
        account: account.clone(),
        contract,
        side: if signed > 0 { Side::Buy } else { Side::Sell },
        qty: Qty(signed.saturating_abs()),
        kind: OrderKind::Market,
    }
}

/// The market orders that close a drift: the reducing one first when the sign flips. Refused
/// (with the reason the button shows) when the drift is unknown, not whole, or zero.
pub fn match_leader_orders(
    drift: Drift,
    follower_position: i64,
    account: &AccountId,
    contract: ContractKey,
) -> Result<Vec<OrderSpec>, Reject> {
    let d = match drift {
        Drift::Unknown => {
            return Err(Reject::new(
                RejectCode::Invalid,
                "the positions aren't known, so there is nothing to match yet",
            ));
        }
        Drift::NonWhole { .. } => {
            return Err(Reject::new(
                RejectCode::Invalid,
                "the leader's position can't be mirrored exactly at this size",
            ));
        }
        Drift::Exact(0) => {
            return Err(Reject::new(
                RejectCode::Invalid,
                "already matches the leader",
            ));
        }
        Drift::Exact(d) => d,
    };
    let (reduce, open) = split(follower_position, d);
    Ok([reduce, open]
        .into_iter()
        .filter(|q| *q != 0)
        .map(|q| market(account, contract, q))
        .collect())
}
