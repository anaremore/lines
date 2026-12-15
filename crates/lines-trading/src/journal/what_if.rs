//! Counterfactual ("what if") replays of closed trades: the same round trips under rules the
//! trader didn't follow (stop after N losses, a daily loss cap, a cap on trades per day, a
//! cooldown after a loss, hours left out, a stop at N ticks), compared with what happened.
//!
//! Pure and exact: no clock, no I/O, no floats. Money is [`Money`] throughout, so the baseline
//! and the counterfactual net, and their difference, are exact to the unit.
//!
//! **How a rule decides.** Trades are taken in entry order (entry time, then id). A rule can
//! only use what was known when the trade was entered: the trades it kept that had *closed* by
//! then (exit time ≤ entry time), in exit order. Days are the trade's account and trade date
//! (rules are an account's rules, as the prop presets'): two accounts never share a day.
//! - `max_daily_loss`: once the day's kept net (after fees) has reached `−limit`, the rest of
//!   that day's entries are skipped.
//! - `max_consecutive_losses`: once N kept trades in a row have lost (net < 0; a scratch breaks
//!   the run), the rest of that day's entries are skipped.
//! - `max_trades_per_day`: entries after the first N kept ones that day are skipped.
//! - `cooldown_after_loss_ms`: an entry within that long after a kept losing trade closed (on
//!   the same account, any date) is skipped.
//! - `exclude_hours`: an entry in one of these hours (the exchange's local time, as the
//!   journal's By-hour groups) is skipped.
//! - `stop_cap_ticks`: a kept trade whose adverse excursion reached N ticks per contract is
//!   counted as stopped there, exactly `−N × tick value × largest size` before fees, the fees
//!   unchanged (no slippage is modeled: a real stop can fill worse). Only a trade the journal
//!   measured (MAE/MFE covered by market data) with one entry size and one exit (every entry
//!   fill before every exit fill, the largest size its full entry, every exit fill at the exit
//!   time) can be judged; any other is **unmeasured** and keeps its real result, never a guess.
//!
//! A skipped trade counts zero (neither its P&L nor its fees). Filters (`account`, `product`,
//! `include_tag`, `exclude_tag`, `last_trades`) choose which trades are compared at all: the
//! baseline is those trades as they happened.

use std::collections::HashMap;

use lines_core::{CivilDate, ProductId, UtcMillis};
use serde::Serialize;

use super::{Trade, stats};
use crate::types::{AccountId, ContractSpec, Money};

/// The rules to replay the trades under. Every rule is optional; none at all replays the
/// trades as they happened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WhatIfRules {
    /// Positive: skip the rest of a day's entries once its kept net reached `−limit`.
    pub max_daily_loss: Option<Money>,
    pub max_trades_per_day: Option<u32>,
    pub max_consecutive_losses: Option<u32>,
    pub cooldown_after_loss_ms: Option<i64>,
    /// Exchange local hours, `0..24`; others are ignored.
    pub exclude_hours: Vec<u8>,
    /// Positive ticks per contract.
    pub stop_cap_ticks: Option<i64>,
    pub account: Option<AccountId>,
    pub product: Option<ProductId>,
    /// Only trades with this tag (ASCII case ignored).
    pub include_tag: Option<String>,
    /// Never trades with this tag (ASCII case ignored).
    pub exclude_tag: Option<String>,
    /// Only the newest N trades (by exit time) left after the filters above.
    pub last_trades: Option<usize>,
}

impl WhatIfRules {
    /// Any rule that can change a trade's result (not just a filter).
    pub fn changes_anything(&self) -> bool {
        self.max_daily_loss.is_some_and(|m| m > Money::ZERO)
            || self.max_trades_per_day.is_some()
            || self.max_consecutive_losses.is_some_and(|n| n > 0)
            || self.cooldown_after_loss_ms.is_some_and(|ms| ms > 0)
            || self.exclude_hours.iter().any(|&h| h < 24)
            || self.stop_cap_ticks.is_some_and(|t| t > 0)
    }

    fn keeps(&self, t: &Trade) -> bool {
        let has = |tag: &str| t.tags.iter().any(|x| x.eq_ignore_ascii_case(tag.trim()));
        self.account.as_ref().is_none_or(|a| &t.account == a)
            && self.product.is_none_or(|p| t.contract.product == p)
            && self.include_tag.as_deref().is_none_or(has)
            && !self.exclude_tag.as_deref().is_some_and(has)
    }
}

/// Why a trade was left out.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    ExcludedHour,
    MaxTradesPerDay,
    DailyLossLimit,
    ConsecutiveLosses,
    Cooldown,
}

impl SkipReason {
    /// A row's note in the journal pane.
    pub fn pane_label(self) -> &'static str {
        match self {
            SkipReason::ExcludedHour => "skipped: excluded hour",
            SkipReason::MaxTradesPerDay => "skipped: max trades a day",
            SkipReason::DailyLossLimit => "skipped: daily loss cap",
            SkipReason::ConsecutiveLosses => "skipped: losses in a row",
            SkipReason::Cooldown => "skipped: cooldown after a loss",
        }
    }

    /// In words, for the pane and agents.
    pub fn label(self) -> &'static str {
        match self {
            SkipReason::ExcludedHour => "excluded hour",
            SkipReason::MaxTradesPerDay => "max trades per day",
            SkipReason::DailyLossLimit => "daily loss limit",
            SkipReason::ConsecutiveLosses => "consecutive losses",
            SkipReason::Cooldown => "cooldown after a loss",
        }
    }
}

/// What the stop cap made of a kept trade.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapCheck {
    /// Its excursion reached the cap: counted as stopped there.
    Capped,
    /// Measured, and it never got that far.
    NotReached,
    /// It can't be judged (see the module docs): kept as it happened.
    Unmeasured,
}

/// One trade's fate.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case", tag = "decision", content = "reason")]
pub enum Decision {
    Kept,
    Skipped(SkipReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeOutcome {
    /// The journal's trade id.
    pub id: String,
    pub actual_net: Money,
    /// Zero when skipped.
    pub what_if_net: Money,
    pub decision: Decision,
    /// `None` without a stop cap, or when skipped.
    pub cap: Option<CapCheck>,
}

/// Totals over the trades taken.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub trades: u32,
    pub wins: u32,
    pub losses: u32,
    /// Before fees.
    pub gross: Money,
    pub fees: Money,
    pub net: Money,
    /// Largest fall of the running net from a previous high, in exit order (≥ 0).
    pub max_drawdown: Money,
}

impl Totals {
    /// From (exit time, id, gross, fees), any order.
    fn of(mut v: Vec<(UtcMillis, &str, Money, Money)>) -> Totals {
        v.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let mut s = Totals::default();
        let (mut run, mut peak) = (Money::ZERO, Money::ZERO);
        for (_, _, gross, fees) in v {
            let n = gross - fees;
            s.trades += 1;
            s.gross += gross;
            s.fees += fees;
            s.net += n;
            if n > Money::ZERO {
                s.wins += 1;
            } else if n < Money::ZERO {
                s.losses += 1;
            }
            run += n;
            peak = peak.max(run);
            s.max_drawdown = s.max_drawdown.max(peak - run);
        }
        s
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WhatIfReport {
    pub baseline: Totals,
    pub what_if: Totals,
    /// `what_if.net − baseline.net`, exact.
    pub net_delta: Money,
    pub kept: u32,
    pub skipped: u32,
    /// Kept trades the stop cap stopped.
    pub capped: u32,
    /// Kept trades the stop cap couldn't judge (kept as they happened).
    pub unmeasured: u32,
    /// Skips by reason, in [`SkipReason`] order, zero counts left out.
    pub skipped_by: Vec<(SkipReason, u32)>,
    /// Every compared trade, in entry order.
    pub outcomes: Vec<TradeOutcome>,
}

/// The stop cap's verdict on `t` and, when capped, its gross P&L.
pub fn cap_check(t: &Trade, cap_ticks: i64) -> (CapCheck, Money) {
    let Some(per_tick) = unscaled_tick_value(t) else {
        return (CapCheck::Unmeasured, t.realized);
    };
    let Some((mae, _)) = t.excursion() else {
        return (CapCheck::Unmeasured, t.realized);
    };
    let limit = Money(per_tick.0 * i128::from(cap_ticks));
    if -mae.0 >= limit.0 {
        (CapCheck::Capped, Money(-limit.0))
    } else {
        (CapCheck::NotReached, t.realized)
    }
}

/// What one tick is worth at the trade's size, when the trade is one entry size and one exit
/// (see the module docs), measured, and of a product the catalog knows.
fn unscaled_tick_value(t: &Trade) -> Option<Money> {
    if t.incomplete || t.excursion_unavailable || t.fills.is_empty() {
        return None;
    }
    if t.entry_qty != t.max_qty || t.exit_qty != t.max_qty || t.max_qty <= 0 {
        return None;
    }
    // One entry and one exit: every entry fill at one time (an add later is a scale-in, whose
    // MAE at the largest size says nothing exact about a stop on the first size), every exit
    // fill at one later time.
    let one_time = |mut times: Box<dyn Iterator<Item = UtcMillis> + '_>| {
        let first = times.next()?;
        times.all(|at| at == first).then_some(first)
    };
    let entry = one_time(Box::new(
        t.fills.iter().filter(|f| f.side == t.side).map(|f| f.at),
    ))?;
    let exit = one_time(Box::new(
        t.fills.iter().filter(|f| f.side != t.side).map(|f| f.at),
    ))?;
    if exit < entry {
        return None;
    }
    let product = lines_feed::catalog::get(t.contract.product)?;
    let spec = ContractSpec::new(product, t.contract, Money::ZERO)?;
    let per_tick = spec.money(i128::from(spec.tick()), i128::from(t.max_qty));
    (per_tick > Money::ZERO).then_some(per_tick)
}

/// One kept trade, as the rules see it once it has closed.
struct Closed {
    exit: UtcMillis,
    id: String,
    net: Money,
}

/// Replay `trades` (any order) under `rules`.
pub fn simulate<'a>(
    trades: impl IntoIterator<Item = &'a Trade>,
    rules: &WhatIfRules,
) -> WhatIfReport {
    let mut chosen: Vec<&Trade> = trades.into_iter().filter(|t| rules.keeps(t)).collect();
    if let Some(n) = rules.last_trades {
        chosen.sort_by(|a, b| (b.exit_time, &b.id).cmp(&(a.exit_time, &a.id)));
        chosen.truncate(n);
    }
    chosen.sort_by(|a, b| (a.entry_time, &a.id).cmp(&(b.entry_time, &b.id)));

    let daily_loss = rules.max_daily_loss.filter(|m| *m > Money::ZERO);
    let losses_cap = rules.max_consecutive_losses.filter(|&n| n > 0);
    let cooldown = rules.cooldown_after_loss_ms.filter(|&ms| ms > 0);
    let cap_ticks = rules.stop_cap_ticks.filter(|&t| t > 0);

    let mut days: HashMap<(&AccountId, CivilDate), Vec<Closed>> = HashMap::new();
    // Each account's kept losing trades' exit times, for the cooldown.
    let mut loss_exits: HashMap<&AccountId, Vec<UtcMillis>> = HashMap::new();
    let mut report = WhatIfReport::default();
    let mut skipped_by: HashMap<SkipReason, u32> = HashMap::new();
    let mut taken: Vec<(UtcMillis, &str, Money, Money)> = Vec::new();

    for t in &chosen {
        let day = days.entry((&t.account, t.trade_date)).or_default();
        let skip = skip_reason(
            t,
            day,
            loss_exits.get(&t.account).map_or(&[][..], Vec::as_slice),
            rules,
            daily_loss,
            losses_cap,
            cooldown,
        );
        let outcome = match skip {
            Some(why) => {
                *skipped_by.entry(why).or_default() += 1;
                report.skipped += 1;
                TradeOutcome {
                    id: t.id.clone(),
                    actual_net: t.net(),
                    what_if_net: Money::ZERO,
                    decision: Decision::Skipped(why),
                    cap: None,
                }
            }
            None => {
                let (cap, gross) = match cap_ticks {
                    Some(n) => {
                        let (c, g) = cap_check(t, n);
                        (Some(c), g)
                    }
                    None => (None, t.realized),
                };
                match cap {
                    Some(CapCheck::Capped) => report.capped += 1,
                    Some(CapCheck::Unmeasured) => report.unmeasured += 1,
                    _ => {}
                }
                let net = gross - t.fees;
                report.kept += 1;
                day.push(Closed {
                    exit: t.exit_time,
                    id: t.id.clone(),
                    net,
                });
                if net < Money::ZERO {
                    loss_exits.entry(&t.account).or_default().push(t.exit_time);
                }
                taken.push((t.exit_time, t.id.as_str(), gross, t.fees));
                TradeOutcome {
                    id: t.id.clone(),
                    actual_net: t.net(),
                    what_if_net: net,
                    decision: Decision::Kept,
                    cap,
                }
            }
        };
        report.outcomes.push(outcome);
    }

    report.baseline = Totals::of(
        chosen
            .iter()
            .map(|t| (t.exit_time, t.id.as_str(), t.realized, t.fees))
            .collect(),
    );
    report.what_if = Totals::of(taken);
    report.net_delta = report.what_if.net - report.baseline.net;
    report.skipped_by = [
        SkipReason::ExcludedHour,
        SkipReason::MaxTradesPerDay,
        SkipReason::DailyLossLimit,
        SkipReason::ConsecutiveLosses,
        SkipReason::Cooldown,
    ]
    .into_iter()
    .filter_map(|r| skipped_by.get(&r).map(|&n| (r, n)))
    .collect();
    report
}

/// The first rule that skips `t`, given the kept trades of its day and its account's kept
/// losses' exit times.
fn skip_reason(
    t: &Trade,
    day: &[Closed],
    loss_exits: &[UtcMillis],
    rules: &WhatIfRules,
    daily_loss: Option<Money>,
    losses_cap: Option<u32>,
    cooldown: Option<i64>,
) -> Option<SkipReason> {
    if !rules.exclude_hours.is_empty() && rules.exclude_hours.contains(&stats::entry_hour(t)) {
        return Some(SkipReason::ExcludedHour);
    }
    if let Some(n) = rules.max_trades_per_day
        && day.len() >= n as usize
    {
        return Some(SkipReason::MaxTradesPerDay);
    }
    if daily_loss.is_some() || losses_cap.is_some() {
        // What was known at the entry: the day's kept trades closed by then, in exit order.
        let mut closed: Vec<&Closed> = day.iter().filter(|c| c.exit <= t.entry_time).collect();
        closed.sort_by(|a, b| (a.exit, &a.id).cmp(&(b.exit, &b.id)));
        let (mut run, mut streak) = (Money::ZERO, 0u32);
        let (mut hit_loss, mut hit_streak) = (false, false);
        for c in closed {
            run += c.net;
            streak = if c.net < Money::ZERO { streak + 1 } else { 0 };
            hit_loss |= daily_loss.is_some_and(|l| run.0 <= -l.0);
            hit_streak |= losses_cap.is_some_and(|n| streak >= n);
        }
        if hit_loss {
            return Some(SkipReason::DailyLossLimit);
        }
        if hit_streak {
            return Some(SkipReason::ConsecutiveLosses);
        }
    }
    if let Some(ms) = cooldown
        && loss_exits
            .iter()
            .any(|&x| x <= t.entry_time && t.entry_time.0 < x.0.saturating_add(ms))
    {
        return Some(SkipReason::Cooldown);
    }
    None
}

#[cfg(test)]
mod tests {
    use lines_core::{ContractKey, Month, Price, Qty};
    use lines_feed::catalog;

    use super::*;
    use crate::journal::{TradeFill, new_trade};
    use crate::types::Side;

    fn es() -> ContractKey {
        ContractKey::monthly(catalog::ES, 2026, Month::new(12).unwrap())
    }

    /// 2026-11-05 15:00 UTC (10:00 ET, trade date 2026-11-05) plus `min` minutes.
    fn at(min: i64) -> UtcMillis {
        UtcMillis(UtcMillis::parse_iso("2026-11-05T15:00:00Z").unwrap().0 + min * 60_000)
    }

    fn date(d: u8) -> CivilDate {
        CivilDate::new(2026, 11, d).unwrap()
    }

    /// One ES contract long, in at `entry` and out at `exit` (minutes), `cents` realized
    /// before a $2.50 round-trip fee, MAE `mae_cents`.
    fn tr(id: &str, entry: i64, exit: i64, cents: i64, mae_cents: i64) -> Trade {
        let mut t = new_trade(
            id.into(),
            AccountId::new("paper"),
            es(),
            Side::Buy,
            at(entry),
            date(5),
            Price(600_000),
        );
        t.exit_time = at(exit);
        t.max_qty = 1;
        t.entry_qty = 1;
        t.exit_qty = 1;
        t.realized = Money::cents(cents);
        t.fees = Money::cents(250);
        t.mae = Money::cents(mae_cents.min(0));
        t.mfe = Money::cents(cents.max(0));
        let f = |side, at, id: &str| TradeFill {
            trade_id: id.into(),
            at,
            side,
            price: Price(600_000),
            qty: Qty(1),
            fee: Money::cents(125),
            source: None,
            reconciled: false,
            fee_estimated: false,
        };
        t.fills = vec![
            f(Side::Buy, at(entry), &format!("{id}-in")),
            f(Side::Sell, at(exit), &format!("{id}-out")),
        ];
        t
    }

    fn ids(r: &WhatIfReport, d: Decision) -> Vec<&str> {
        r.outcomes
            .iter()
            .filter(|o| o.decision == d)
            .map(|o| o.id.as_str())
            .collect()
    }

    #[test]
    fn no_rules_replay_what_happened_exactly() {
        let trades = [
            tr("a", 0, 5, 10_000, -2_500),
            tr("b", 10, 15, -5_000, -6_000),
        ];
        let r = simulate(&trades, &WhatIfRules::default());
        assert_eq!(r.baseline, r.what_if);
        assert_eq!(r.net_delta, Money::ZERO);
        assert_eq!((r.kept, r.skipped, r.capped), (2, 0, 0));
        assert_eq!(r.baseline.net, Money::cents(10_000 - 5_000 - 500));
        assert_eq!(r.baseline.fees, Money::cents(500));
        assert_eq!(r.baseline.gross, Money::cents(5_000));
        assert_eq!((r.baseline.wins, r.baseline.losses), (1, 1));
        assert_eq!(r.baseline.max_drawdown, Money::cents(5_250));
        assert!(!WhatIfRules::default().changes_anything());
    }

    #[test]
    fn stop_after_two_losses_skips_the_rest_of_the_day() {
        let trades = [
            tr("a", 0, 5, -5_000, -5_000),
            tr("b", 10, 15, -2_500, -2_500),
            tr("c", 20, 25, 20_000, 0),
            tr("d", 30, 35, -1_000, -1_000),
        ];
        let rules = WhatIfRules {
            max_consecutive_losses: Some(2),
            ..Default::default()
        };
        let r = simulate(&trades, &rules);
        assert_eq!(
            ids(&r, Decision::Skipped(SkipReason::ConsecutiveLosses)),
            ["c", "d"]
        );
        // Exact: the skipped trades' nets, fees included, come off.
        assert_eq!(
            r.net_delta,
            -(Money::cents(20_000 - 250) + Money::cents(-1_000 - 250))
        );
        assert_eq!(r.skipped_by, vec![(SkipReason::ConsecutiveLosses, 2)]);
        // A scratch or a win breaks the run.
        let mixed = [
            tr("a", 0, 5, -5_000, -5_000),
            tr("b", 10, 15, 250, 0), // net zero: a scratch
            tr("c", 20, 25, -5_000, -5_000),
            tr("d", 30, 35, 1_000, 0),
        ];
        assert_eq!(simulate(&mixed, &rules).skipped, 0);
    }

    #[test]
    fn a_daily_loss_cap_counts_net_after_fees_and_resets_each_day() {
        let mut next_day = tr("e", 0, 5, 1_000, 0);
        next_day.trade_date = date(6);
        let trades = [
            tr("a", 0, 5, -30_000, -30_000),
            tr("b", 10, 15, -19_500, -19_500), // day net −500.00 exactly, fees included
            tr("c", 20, 25, 40_000, 0),
            next_day,
        ];
        let rules = WhatIfRules {
            max_daily_loss: Some(Money::whole(500)),
            ..Default::default()
        };
        let r = simulate(&trades, &rules);
        assert_eq!(
            ids(&r, Decision::Skipped(SkipReason::DailyLossLimit)),
            ["c"]
        );
        assert_eq!(r.what_if.net, Money::cents(-50_000 + 1_000 - 250));
        // A cent short of the limit is not the limit.
        let mut b = trades[1].clone();
        b.realized = Money::cents(-19_499);
        let r = simulate([&trades[0], &b, &trades[2]], &rules);
        assert_eq!(r.skipped, 0);
    }

    #[test]
    fn rules_only_know_trades_closed_before_the_entry() {
        // b opens while a is still open: a's loss can't stop b.
        let trades = [tr("a", 0, 30, -5_000, -5_000), tr("b", 10, 40, 8_000, 0)];
        let rules = WhatIfRules {
            max_consecutive_losses: Some(1),
            cooldown_after_loss_ms: Some(3_600_000),
            ..Default::default()
        };
        assert_eq!(simulate(&trades, &rules).skipped, 0);
    }

    #[test]
    fn trades_per_day_count_per_account_and_date() {
        let mut other = tr("x", 1, 2, 100, 0);
        other.account = AccountId::new("sim");
        let trades = [
            tr("a", 0, 5, 1_000, 0),
            tr("b", 10, 15, 1_000, 0),
            tr("c", 20, 25, 1_000, 0),
            other,
        ];
        let rules = WhatIfRules {
            max_trades_per_day: Some(2),
            ..Default::default()
        };
        let r = simulate(&trades, &rules);
        assert_eq!(
            ids(&r, Decision::Skipped(SkipReason::MaxTradesPerDay)),
            ["c"]
        );
        assert_eq!(r.kept, 3);
    }

    #[test]
    fn cooldown_after_a_loss_and_excluded_hours() {
        let trades = [
            tr("a", 0, 5, -1_000, -1_000),
            tr("b", 9, 12, 5_000, 0),  // 4 minutes after the loss closed
            tr("c", 15, 20, 5_000, 0), // 10 minutes after
        ];
        let rules = WhatIfRules {
            cooldown_after_loss_ms: Some(5 * 60_000),
            ..Default::default()
        };
        let r = simulate(&trades, &rules);
        assert_eq!(ids(&r, Decision::Skipped(SkipReason::Cooldown)), ["b"]);
        // The entries' hour on the exchange's clock (ES: Chicago, 09).
        let hour = stats::entry_hour(&trades[0]);
        assert_eq!(hour, 9);
        let rules = WhatIfRules {
            exclude_hours: vec![hour],
            ..Default::default()
        };
        assert_eq!(simulate(&trades, &rules).skipped, 3);
        let rules = WhatIfRules {
            exclude_hours: vec![hour + 1, 99],
            ..Default::default()
        };
        assert_eq!(simulate(&trades, &rules).skipped, 0);
    }

    #[test]
    fn a_stop_cap_is_exact_and_never_guesses() {
        // ES: a tick is $12.50 a contract. MAE −$100.00 is 8 ticks.
        let reached = tr("a", 0, 5, -20_000, -10_000);
        let recovered = tr("b", 10, 15, 30_000, -10_000);
        let shallow = tr("c", 20, 25, -2_500, -2_500);
        let mut unmeasured = tr("d", 30, 35, -40_000, -40_000);
        unmeasured.excursion_unavailable = true;
        let mut scaled = tr("e", 40, 50, -40_000, -40_000);
        scaled.max_qty = 2;
        scaled.entry_qty = 2;
        scaled.exit_qty = 2;
        scaled.fills.insert(
            1,
            TradeFill {
                at: at(42),
                ..scaled.fills[0].clone()
            },
        );
        scaled.fills[2].at = at(45);
        scaled.fills.push(TradeFill {
            at: at(50),
            ..scaled.fills[2].clone()
        });
        // Scaled in: one contract, then (after a 10-tick dip) one more, out together. Its
        // MAE at the largest size is no measure of a stop on the first contract.
        let mut added = tr("f", 60, 70, 10_000, -12_500);
        added.max_qty = 2;
        added.entry_qty = 2;
        added.exit_qty = 2;
        added.fills.insert(
            1,
            TradeFill {
                at: at(65),
                ..added.fills[0].clone()
            },
        );
        let trades = [reached, recovered, shallow, unmeasured, scaled, added];
        let rules = WhatIfRules {
            stop_cap_ticks: Some(8),
            ..Default::default()
        };
        let r = simulate(&trades, &rules);
        let caps: Vec<_> = r.outcomes.iter().map(|o| o.cap).collect();
        assert_eq!(
            caps,
            [
                Some(CapCheck::Capped),
                Some(CapCheck::Capped),
                Some(CapCheck::NotReached),
                Some(CapCheck::Unmeasured),
                Some(CapCheck::Unmeasured),
                Some(CapCheck::Unmeasured),
            ]
        );
        assert_eq!(r.outcomes[0].what_if_net, Money::cents(-10_000 - 250));
        assert_eq!(r.outcomes[1].what_if_net, Money::cents(-10_000 - 250));
        // Unmeasured trades keep their real result.
        assert_eq!(r.outcomes[3].what_if_net, r.outcomes[3].actual_net);
        assert_eq!(r.outcomes[4].what_if_net, r.outcomes[4].actual_net);
        assert_eq!((r.capped, r.unmeasured), (2, 3));
        assert_eq!(
            r.net_delta,
            Money::cents((-10_000 - -20_000) + (-10_000 - 30_000))
        );
        // A cap one tick deeper isn't reached by an 8-tick MAE.
        let rules = WhatIfRules {
            stop_cap_ticks: Some(9),
            ..Default::default()
        };
        assert_eq!(simulate(&trades[..1], &rules).capped, 0);
    }

    #[test]
    fn filters_choose_the_trades_compared() {
        let mut tagged = tr("a", 0, 5, 1_000, 0);
        tagged.tags = vec!["Chase".into()];
        let mut other = tr("b", 10, 15, 2_000, 0);
        other.account = AccountId::new("sim");
        let trades = [
            tagged,
            other,
            tr("c", 20, 25, 3_000, 0),
            tr("d", 30, 35, 4_000, 0),
        ];
        let only = |rules: WhatIfRules| -> Vec<String> {
            simulate(&trades, &rules)
                .outcomes
                .into_iter()
                .map(|o| o.id)
                .collect()
        };
        assert_eq!(
            only(WhatIfRules {
                include_tag: Some("chase".into()),
                ..Default::default()
            }),
            ["a"]
        );
        assert_eq!(
            only(WhatIfRules {
                exclude_tag: Some("CHASE".into()),
                account: Some(AccountId::new("paper")),
                ..Default::default()
            }),
            ["c", "d"]
        );
        assert_eq!(
            only(WhatIfRules {
                last_trades: Some(2),
                ..Default::default()
            }),
            ["c", "d"]
        );
        assert!(
            only(WhatIfRules {
                product: Some(catalog::NQ),
                ..Default::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn money_stays_exact_at_any_size() {
        // Units no f64 can hold exactly: the sums and the delta are exact.
        let mut big = tr("a", 0, 5, 0, 0);
        big.realized = Money(123_456_789_012_345_678_901_234_567);
        big.fees = Money(1);
        let mut loss = tr("b", 10, 15, 0, 0);
        loss.realized = Money(-3);
        loss.fees = Money(1);
        let mut late = tr("c", 20, 25, 0, 0);
        late.realized = Money(7);
        late.fees = Money(0);
        let trades = [big, loss, late];
        let rules = WhatIfRules {
            cooldown_after_loss_ms: Some(60 * 60_000),
            ..Default::default()
        };
        let r = simulate(&trades, &rules);
        assert_eq!(
            r.baseline.net,
            Money(123_456_789_012_345_678_901_234_567 - 1 - 4 + 7)
        );
        assert_eq!(r.net_delta, Money(-7));
        assert_eq!(r.what_if.net.0 - r.baseline.net.0, r.net_delta.0);
    }
}
