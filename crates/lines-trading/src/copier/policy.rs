//! A follower's throttles, evaluated from its account event (brief B6, B7). Pure and exact:
//! every comparison is in `Money` (`i128`), never a float or a rounded percentage.

use crate::event::AccountView;
use crate::group::{Ceiling, CeilingBase, Tier};
use crate::types::Money;

/// Where a follower stands against its consistency ceiling.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum CeilingLevel {
    #[default]
    Clear,
    /// Within 3 points of the ceiling (`D × 100 ≥ (pct − 3) × B`, with a profit today).
    Warn,
    /// `D × 100 ≥ pct × B`.
    Reached,
}

/// A ceiling's figures: today's P&L `d` against its base `b`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CeilingFigures {
    pub level: CeilingLevel,
    pub today: Money,
    pub base: Money,
}

impl CeilingFigures {
    /// Today's P&L as a whole percent of the base, toward zero (display only).
    pub fn pct_now(&self) -> i128 {
        if self.base.0 <= 0 {
            return 0;
        }
        self.today.0.checked_mul(100).map_or(0, |d| d / self.base.0)
    }
}

/// `D × 100 ≥ pct × B` and the warning band, exact. A product that overflows reads as
/// reached (fail closed); [`ceiling`] checks `pct` and `B` first.
pub fn ceiling_level(today: Money, pct: u8, base: Money) -> CeilingLevel {
    let (Some(d100), Some(at)) = (
        today.0.checked_mul(100),
        i128::from(pct).checked_mul(base.0),
    ) else {
        return CeilingLevel::Reached;
    };
    if d100 >= at {
        return CeilingLevel::Reached;
    }
    let warn = i128::from(pct.saturating_sub(3)).checked_mul(base.0);
    if today.0 > 0 && warn.is_none_or(|w| d100 >= w) {
        CeilingLevel::Warn
    } else {
        CeilingLevel::Clear
    }
}

/// The ceiling for a follower's account event. `Err` (with the reason, shown) when the account
/// can't be judged: no prop rules, no profit target, today's P&L unknown, or a saved ceiling
/// outside 1 to 100 % (a hand-edited file: checked here too, never only in Settings).
pub fn ceiling(c: &Ceiling, view: &AccountView) -> Result<CeilingFigures, String> {
    if !(1..=100).contains(&c.pct) {
        return Err("the consistency ceiling is 1 to 100 %".into());
    }
    let rules = view
        .rules
        .as_ref()
        .ok_or("the consistency ceiling needs prop rules on the account")?;
    let target = view
        .limits
        .rules_in_force
        .as_ref()
        .and_then(|p| p.profit_target)
        .filter(|t| *t > 0)
        .ok_or("the consistency ceiling needs the account's profit target")?;
    let today = rules.today.ok_or("today's P&L isn't known yet")?;
    let t = Money::whole(target);
    let base = match c.of {
        CeilingBase::ProfitTarget => t,
        CeilingBase::TotalProfit => {
            // Balance − start = target − what is still needed; open P&L on top. That total
            // already holds today, so today isn't added again.
            let to_target = rules
                .to_profit_target
                .ok_or("the account's total profit isn't known yet")?;
            let total =
                t.0.checked_sub(to_target.0)
                    .and_then(|x| x.checked_add(view.unrealised.0))
                    .ok_or("the account's total profit is out of range")?;
            t.max(Money(total))
        }
    };
    if base.0 <= 0 {
        return Err("the consistency ceiling's base isn't above zero".into());
    }
    Ok(CeilingFigures {
        level: ceiling_level(today, c.pct, base),
        today,
        base,
    })
}

/// Tiers from the largest cushion down (the order ranks are counted in).
pub fn sorted(tiers: &[Tier]) -> Vec<Tier> {
    let mut v = tiers.to_vec();
    v.sort_by_key(|t| std::cmp::Reverse(t.min_cushion_pct));
    v
}

/// The tier a cushion `c` of a drawdown `a` falls in: its index in [`sorted`] order, or
/// `tiers.len()` below the lowest (entries pause). `C × 100 ≥ min_pct × A`, exact; a product
/// that overflows doesn't meet the tier (fail toward smaller copies).
pub fn tier_rank(sorted: &[Tier], cushion: Money, amount: Money) -> usize {
    sorted
        .iter()
        .position(|t| {
            match (
                cushion.0.checked_mul(100),
                i128::from(t.min_cushion_pct).checked_mul(amount.0),
            ) {
                (Some(c), Some(need)) => c >= need,
                _ => false,
            }
        })
        .unwrap_or(sorted.len())
}

/// The raw tier rank for a follower's account event. `Err` (shown) when the cushion or the
/// drawdown isn't known, or a saved tier is unusable (a cushion over 100 %, a zero factor: a
/// hand-edited file, checked here too).
pub fn tier_for(sorted: &[Tier], view: &AccountView) -> Result<usize, String> {
    if sorted
        .iter()
        .any(|t| t.min_cushion_pct > 100 || t.factor.num == 0 || t.factor.den == 0)
    {
        return Err("a drawdown tier is unusable (cushion over 100 % or a zero size)".into());
    }
    let amount = view
        .limits
        .rules_in_force
        .as_ref()
        .and_then(|p| p.trailing_drawdown.as_ref())
        .map(|d| d.amount)
        .filter(|a| *a > 0)
        .ok_or("drawdown tiers need the account's trailing drawdown")?;
    let cushion = view
        .rules
        .as_ref()
        .and_then(|r| r.to_drawdown)
        .ok_or("the drawdown cushion isn't known yet")?;
    Ok(tier_rank(sorted, cushion, Money::whole(amount)))
}

/// A tier rank after a new mark under hysteresis: the same trade date steps only down (a
/// higher rank); a new trade date takes the mark's rank, up or down.
pub fn step(
    current: Option<(lines_core::CivilDate, usize)>,
    date: lines_core::CivilDate,
    raw: usize,
) -> usize {
    match current {
        Some((d, r)) if d == date => r.max(raw),
        _ => raw,
    }
}
