//! The copier's pure parts: exact ceiling and tier boundaries, hysteresis, drift and Match
//! leader, and the origin journal file (torn tail, newer version, pruning).

use lines_core::{CivilDate, ContractKey, Month, Qty, UtcMillis};
use lines_feed::catalog;

use super::drift::{Drift, drift, match_leader_orders, split};
use super::origins::{
    self, CopyResult, LeaderCause, OriginRecord, OriginStore, last_failure, next_origin, parse,
};
use super::policy::{self, CeilingLevel, ceiling, ceiling_level, step, tier_for, tier_rank};
use crate::event::{AccountLimits, AccountView};
use crate::group::{Ceiling, CeilingBase, MemberSize, OnReach, Tier};
use crate::rules::{DrawdownMode, RulePreset, RuleStatus, RuleTracker, TrailingDrawdown};
use crate::types::{AccountId, Money, OrderId, Side};

fn d(day: u8) -> CivilDate {
    CivilDate::new(2026, 11, day).unwrap()
}

fn preset(target: Option<i64>, dd: Option<(i64, DrawdownMode, Option<i64>)>) -> RulePreset {
    RulePreset {
        profit_target: target,
        trailing_drawdown: dd.map(|(amount, mode, lock)| TrailingDrawdown {
            amount,
            mode,
            lock_at_start_plus: lock,
        }),
        daily_loss_limit: None,
        ..crate::rules::presets().remove(0)
    }
}

fn view(rules: RuleStatus, preset: RulePreset, unrealised: Money) -> AccountView {
    AccountView {
        account: AccountId::new("f"),
        balance: Money::whole(50_000),
        unrealised,
        equity: Money::whole(50_000) + unrealised,
        day_pnl: rules.today.unwrap_or_default(),
        rules: Some(rules),
        blocked: None,
        trading: Default::default(),
        limits: Box::new(AccountLimits {
            account_size: 50_000,
            rules_in_force: Some(preset),
            ..Default::default()
        }),
    }
}

/// `D × 100 ≥ pct × B` triggers exactly at equality; the warning band starts at `pct − 3`.
#[test]
fn ceiling_boundaries_are_exact() {
    let b = Money::whole(3_000);
    // 28 % of 3,000 = 840.
    assert_eq!(
        ceiling_level(Money::whole(840), 28, b),
        CeilingLevel::Reached
    );
    assert_eq!(
        ceiling_level(Money::whole(840) - Money(1), 28, b),
        CeilingLevel::Warn,
        "one 1e-10 below"
    );
    assert_eq!(
        ceiling_level(Money::whole(900), 28, b),
        CeilingLevel::Reached
    );
    // 25 % of 3,000 = 750: the warning band's edge.
    assert_eq!(ceiling_level(Money::whole(750), 28, b), CeilingLevel::Warn);
    assert_eq!(
        ceiling_level(Money::whole(750) - Money(1), 28, b),
        CeilingLevel::Clear
    );
    assert_eq!(
        ceiling_level(Money::ZERO, 2, b),
        CeilingLevel::Clear,
        "no profit, no warning"
    );
    assert_eq!(
        ceiling_level(Money::whole(-500), 28, b),
        CeilingLevel::Clear
    );
}

#[test]
fn ceiling_bases_from_the_account_event() {
    let p = preset(Some(3_000), None);
    let c = |of| Ceiling {
        pct: 28,
        of,
        on_reach: OnReach::Pause,
    };
    // Total so far: balance − start = 3,000 − 500 = 2,500, plus 1,500 open = 4,000 > target.
    let st = RuleStatus {
        today: Some(Money::whole(1_000)),
        to_profit_target: Some(Money::whole(500)),
        ..Default::default()
    };
    let v = view(st.clone(), p.clone(), Money::whole(1_500));
    let pt = ceiling(&c(CeilingBase::ProfitTarget), &v).unwrap();
    assert_eq!(pt.base, Money::whole(3_000));
    assert_eq!(pt.level, CeilingLevel::Reached, "1,000 ≥ 840");
    let tp = ceiling(&c(CeilingBase::TotalProfit), &v).unwrap();
    assert_eq!(tp.base, Money::whole(4_000));
    assert_eq!(
        tp.level,
        CeilingLevel::Warn,
        "under 28 % of 4,000 (1,120), exactly 25 % (1,000)"
    );
    // A total below the target: the target is the base.
    let low = view(st, p.clone(), Money::ZERO);
    assert_eq!(
        ceiling(&c(CeilingBase::TotalProfit), &low).unwrap().base,
        Money::whole(3_000)
    );
    // No profit target: can't be judged (fail closed upstream).
    let none = view(RuleStatus::default(), preset(None, None), Money::ZERO);
    assert!(ceiling(&c(CeilingBase::ProfitTarget), &none).is_err());
}

/// `C × 100 ≥ min_pct × A` at each default boundary.
#[test]
fn tier_boundaries_are_exact() {
    let tiers = policy::sorted(&Tier::defaults());
    let a = Money::whole(2_000);
    let rank = |c: Money| tier_rank(&tiers, c, a);
    assert_eq!(rank(Money::whole(2_000)), 0);
    assert_eq!(rank(Money::whole(1_500)), 0, "75 % exactly");
    assert_eq!(rank(Money::whole(1_500) - Money(1)), 1);
    assert_eq!(rank(Money::whole(1_000)), 1, "50 %");
    assert_eq!(rank(Money::whole(1_000) - Money(1)), 2);
    assert_eq!(rank(Money::whole(500)), 2, "25 %");
    assert_eq!(rank(Money::whole(500) - Money(1)), 3, "below: paused");
    assert_eq!(rank(Money::whole(-10)), 3);
    assert_eq!(tiers[1].factor, MemberSize { num: 1, den: 2 });
}

/// Down at once on any mark; up only on a new trade date.
#[test]
fn tiers_step_down_at_once_and_up_only_on_a_new_date() {
    let mut cur = None;
    for (date, raw, want) in [
        (d(10), 0, 0),
        (d(10), 2, 2),
        (d(10), 0, 2),
        (d(10), 1, 2),
        (d(10), 3, 3),
        (d(11), 1, 1),
        (d(11), 0, 1),
        (d(12), 0, 0),
    ] {
        let r = step(cur, date, raw);
        assert_eq!(r, want, "{date} raw {raw}");
        cur = Some((date, r));
    }
}

/// The cushion comes from the tracker as it is: an end-of-day drawdown moves its threshold
/// only at the close, and a locked threshold stops trailing while the cushion still shrinks.
#[test]
fn tiers_read_end_of_day_and_locked_thresholds() {
    let sorted = policy::sorted(&Tier::defaults());
    let start = Money::whole(50_000);
    // End of day: an intraday peak doesn't raise the threshold.
    let p = preset(Some(3_000), Some((2_000, DrawdownMode::EndOfDay, None)));
    let mut t = RuleTracker::new(start);
    t.roll_day(&p, d(10), start);
    t.on_equity(&p, start, Money::whole(52_000));
    let st = t.status(&p, start, Money::whole(52_000), 0);
    assert_eq!(st.to_drawdown, Some(Money::whole(4_000)));
    let v = view(st, p.clone(), Money::whole(2_000));
    assert_eq!(tier_for(&sorted, &v), Ok(0));
    // Falls to 49,000: cushion 1,000 of 2,000 = 50 %.
    let st = t.status(&p, start, Money::whole(49_000), 0);
    assert_eq!(
        tier_for(&sorted, &view(st, p.clone(), Money::whole(-1_000))),
        Ok(1)
    );
    // The close at 51,000 raises the threshold to 49,000: cushion 2,000 → 100 %, then a drop to
    // 49,800 is 800 = 40 %.
    t.roll_day(&p, d(11), Money::whole(51_000));
    let st = t.status(&p, Money::whole(51_000), Money::whole(49_800), 0);
    assert_eq!(st.to_drawdown, Some(Money::whole(800)));
    assert_eq!(tier_for(&sorted, &view(st, p.clone(), Money::ZERO)), Ok(2));
    // Locked at break-even: the threshold stops at 50,000; equity falling still narrows it.
    let pl = preset(Some(3_000), Some((2_000, DrawdownMode::Intraday, Some(0))));
    let mut t = RuleTracker::new(start);
    t.roll_day(&pl, d(10), start);
    t.on_equity(&pl, start, Money::whole(53_000));
    assert!(t.locked);
    let st = t.status(&pl, start, Money::whole(55_000), 0);
    assert_eq!(
        st.to_drawdown,
        Some(Money::whole(5_000)),
        "no longer trails up"
    );
    let st = t.status(&pl, start, Money::whole(50_400), 0);
    assert_eq!(
        tier_for(&sorted, &view(st, pl.clone(), Money::ZERO)),
        Ok(3),
        "20 %: paused"
    );
    // No trailing drawdown: tiers can't be judged.
    let none = view(RuleStatus::default(), preset(Some(1), None), Money::ZERO);
    assert!(tier_for(&sorted, &none).is_err());
}

fn nq() -> ContractKey {
    ContractKey::monthly(catalog::NQ, 2026, Month::new(12).unwrap())
}

#[test]
fn drift_is_signed_exact_or_unknown() {
    let (nqp, mnq) = (
        catalog::by_symbol("NQ").unwrap(),
        catalog::by_symbol("MNQ").unwrap(),
    );
    let one = MemberSize::ONE;
    assert_eq!(
        drift(Some(2), Some(0), one, &nqp, &mnq),
        Ok(Drift::Exact(20))
    );
    assert_eq!(
        drift(Some(0), Some(5), one, &nqp, &mnq),
        Ok(Drift::Exact(-5)),
        "leader flat"
    );
    assert_eq!(drift(None, Some(5), one, &nqp, &mnq), Ok(Drift::Unknown));
    assert_eq!(drift(Some(1), None, one, &nqp, &mnq), Ok(Drift::Unknown));
    let half = MemberSize { num: 1, den: 2 };
    assert_eq!(
        drift(Some(1), Some(0), half, &nqp, &nqp),
        Ok(Drift::NonWhole { num: 1, den: 2 })
    );
}

/// Closing first when the sign flips; refused when unknown, not whole or zero.
#[test]
fn match_leader_closes_then_opens() {
    assert_eq!(split(3, -5), (-3, -2));
    assert_eq!(split(3, -2), (-2, 0));
    assert_eq!(split(0, 4), (0, 4));
    assert_eq!(split(-2, -1), (0, -1));
    let a = AccountId::new("f");
    let o = match_leader_orders(Drift::Exact(-5), 3, &a, nq()).unwrap();
    assert_eq!(
        o.iter().map(|s| (s.side, s.qty)).collect::<Vec<_>>(),
        vec![(Side::Sell, Qty(3)), (Side::Sell, Qty(2))]
    );
    assert!(match_leader_orders(Drift::Exact(0), 3, &a, nq()).is_err());
    assert!(match_leader_orders(Drift::Unknown, 3, &a, nq()).is_err());
    assert!(match_leader_orders(Drift::NonWhole { num: 1, den: 2 }, 0, &a, nq()).is_err());
}

fn rec(origin: u64, day: u8, result: CopyResult, reason: Option<&str>) -> OriginRecord {
    OriginRecord {
        origin,
        at: UtcMillis(1_000 * i64::from(day)),
        date: d(day),
        group: "Copy".into(),
        leader_event: LeaderCause {
            account: AccountId::new("l"),
            fill: Some(OrderId(7)),
            order: None,
        },
        follower: AccountId::new("f"),
        command: None,
        orders: vec![OrderId(100 + origin)],
        result,
        reason: reason.map(str::to_owned),
    }
}

/// A scratch folder (removed when dropped) and the journal's path in it.
fn scratch(name: &str) -> (lines_core::scratch::Scratch, std::path::PathBuf) {
    let dir = lines_core::scratch::Scratch::new(name);
    let path = dir.join("copier").join("origins.jsonl");
    (dir, path)
}

#[test]
fn origin_records_have_the_briefs_shape() {
    let r = rec(5, 10, CopyResult::Refused, Some("daily loss"));
    let json = serde_json::to_string(&r).unwrap();
    assert_eq!(
        json,
        r#"{"origin":5,"at":10000,"date":"2026-11-10","group":"Copy","leader_event":{"account":"l","fill":7},"follower":"f","orders":[105],"result":"refused","reason":"daily loss"}"#
    );
    assert_eq!(serde_json::from_str::<OriginRecord>(&json).unwrap(), r);
}

/// A torn last line is dropped on read and cut before the next append; a newer version is
/// refused and left as it is.
#[test]
fn the_origin_journal_survives_a_torn_tail_and_refuses_newer_versions() {
    let (_dir, path) = scratch("copier-torn");
    {
        let (mut s, l) = OriginStore::open(path.clone()).unwrap();
        assert_eq!(l.records, vec![]);
        s.append(&[rec(1, 10, CopyResult::Placed, None)]).unwrap();
    }
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(br#"{"origin":2,"at":"#);
    std::fs::write(&path, &bytes).unwrap();
    let l = parse(&std::fs::read(&path).unwrap()).unwrap();
    assert!(l.torn);
    assert_eq!(l.records.len(), 1);
    {
        let (mut s, l) = OriginStore::open(path.clone()).unwrap();
        assert!(l.torn);
        s.append(&[rec(3, 10, CopyResult::Refused, Some("x"))])
            .unwrap();
    }
    let l = origins::read(&path).unwrap().unwrap();
    assert!(!l.torn);
    assert_eq!(l.skipped, 0);
    assert_eq!(
        l.records.iter().map(|r| r.origin).collect::<Vec<_>>(),
        vec![1, 3]
    );
    assert_eq!(next_origin(&l.records, 1), 4);
    assert_eq!(origins::origin_of(&l.records, OrderId(103)), Some(3));
    assert_eq!(
        last_failure(&l.records, "copy", &AccountId::new("f")).as_deref(),
        Some("copy refused: x")
    );
    // Newer: refused, untouched.
    let newer = b"{\"copier_origins\":2}\n{\"whatever\":1}\n".to_vec();
    std::fs::write(&path, &newer).unwrap();
    assert!(OriginStore::open(path.clone()).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), newer);
}

/// Pruning keeps the newest 30 trade dates, rewritten through a temporary file, and appending
/// carries on after it.
#[test]
fn pruning_keeps_the_newest_trade_dates() {
    let (_dir, path) = scratch("copier-prune");
    let (mut s, _) = OriginStore::open(path.clone()).unwrap();
    let base = d(1);
    let recs: Vec<OriginRecord> = (0..40u64)
        .map(|i| OriginRecord {
            date: base.add_days(i as i64),
            ..rec(i, 1, CopyResult::Placed, None)
        })
        .collect();
    s.append(&recs).unwrap();
    assert_eq!(s.prune(origins::KEEP_TRADE_DATES).unwrap(), 10);
    assert_eq!(
        s.prune(origins::KEEP_TRADE_DATES).unwrap(),
        0,
        "nothing more"
    );
    s.append(&[rec(99, 1, CopyResult::Placed, None)]).unwrap();
    let l = origins::read(&path).unwrap().unwrap();
    assert_eq!(l.records.len(), 31);
    assert_eq!(l.records[0].date, base.add_days(10));
    assert!(!path.with_extension("jsonl.tmp").exists());
    drop(s);
}

/// A hand-edited (deserialized) policy is checked where it is used, not only in Settings: a
/// ceiling outside 1 to 100 % and an unusable tier can't be judged, so entries wait.
#[test]
fn malformed_saved_policies_fail_closed() {
    let p = preset(Some(3_000), Some((2_000, DrawdownMode::Intraday, None)));
    let st = RuleStatus {
        today: Some(Money::ZERO),
        to_profit_target: Some(Money::whole(3_000)),
        to_drawdown: Some(Money::whole(2_000)),
        ..Default::default()
    };
    let v = view(st, p, Money::ZERO);
    for pct in [0u8, 101, 255] {
        let c: Ceiling = serde_json::from_str(&format!(
            r#"{{"pct":{pct},"of":"profit_target","on_reach":"pause_and_flatten"}}"#
        ))
        .unwrap();
        assert!(ceiling(&c, &v).is_err(), "{pct} %");
    }
    let ok: Ceiling =
        serde_json::from_str(r#"{"pct":28,"of":"profit_target","on_reach":"pause"}"#).unwrap();
    assert_eq!(ceiling(&ok, &v).unwrap().level, CeilingLevel::Clear);
    for bad in [
        r#"{"min_cushion_pct":50,"factor":{"num":0,"den":2}}"#,
        r#"{"min_cushion_pct":50,"factor":{"num":1,"den":0}}"#,
        r#"{"min_cushion_pct":101,"factor":{"num":1,"den":2}}"#,
    ] {
        let t: Tier = serde_json::from_str(bad).unwrap();
        let tiers = policy::sorted(&[Tier::defaults()[0], t]);
        assert!(tier_for(&tiers, &v).is_err(), "{bad}");
    }
    assert_eq!(tier_for(&policy::sorted(&Tier::defaults()), &v), Ok(0));
}

/// Products that overflow `i128` read as reached (ceiling) or not met (tier), never wrapped.
#[test]
fn policy_arithmetic_never_wraps() {
    let huge = Money(i128::MAX / 50);
    assert_eq!(
        ceiling_level(huge, 28, Money::whole(3_000)),
        CeilingLevel::Reached
    );
    let tiers = policy::sorted(&Tier::defaults());
    assert_eq!(tier_rank(&tiers, huge, Money(i128::MAX / 50)), tiers.len());
    let fig = policy::CeilingFigures {
        level: CeilingLevel::Reached,
        today: huge,
        base: Money::whole(1),
    };
    assert_eq!(fig.pct_now(), 0);
}

/// A drift that doesn't fit `i64` is refused, never wrapped.
#[test]
fn drift_never_wraps() {
    let nq = catalog::get(catalog::NQ).unwrap();
    let r = drift(Some(i64::MAX), Some(-1), MemberSize::ONE, &nq, &nq);
    assert!(r.is_err());
    assert_eq!(split(1, i64::MIN), (-1, i64::MIN + 1));
}

/// A header of version 0 and a date with extra parts are refused.
#[test]
fn origin_headers_and_dates_are_strict() {
    assert!(parse(b"{\"copier_origins\":0}\n").is_err());
    let line = |date: &str| {
        format!(
            "{{\"copier_origins\":1}}\n{{\"origin\":1,\"at\":10000,\"date\":\"{date}\",\"group\":\"Copy\",\"leader_event\":{{\"account\":\"l\"}},\"follower\":\"f\",\"result\":\"placed\"}}\n"
        )
    };
    let good = parse(line("2026-11-10").as_bytes()).unwrap();
    assert_eq!((good.records.len(), good.skipped), (1, 0));
    let bad = parse(line("2026-11-10-7").as_bytes()).unwrap();
    assert_eq!((bad.records.len(), bad.skipped), (0, 1));
}
