//! The copier's thread end to end on paper (roadmap 14, brief B4–B8): a real `Trading` (paper
//! core, pump, cache) with the `lines-copier` thread copying the leader through the same send
//! path a person's order takes. Manual clock: time moves only with `advance_to` and the
//! market data, so nothing here waits on the wall clock.

use std::collections::BTreeMap;
use std::time::Instant;

use lines_core::{ContractKey, Month, Price, Qty, UtcMillis};
use lines_feed::FeedConfig;
use lines_feed::Source as FeedSource;
use lines_feed::catalog;
use lines_feed::registry::FeedRegistry;
use lines_trading::copier::drift::Drift;
use lines_trading::copier::origins;
use lines_trading::group::{
    Ceiling, CeilingBase, ContractMap, CopyMode, CopySettings, FollowerPolicy, MemberSize, OnReach,
    Tier,
};
use lines_trading::rules::{DrawdownMode, RulePreset, TrailingDrawdown};
use lines_trading::service::Clock;
use lines_trading::{
    AccountConfig, AccountId, Command as TradeCommand, MarketInput, Money, OrderKind, OrderSpec,
    PaperConfig, Side, Source,
};

use super::{Trading, TradingSetup};

fn es() -> ContractKey {
    ContractKey::monthly(catalog::ES, 2026, Month::new(12).unwrap())
}

fn mes() -> ContractKey {
    ContractKey::monthly(catalog::MES, 2026, Month::new(12).unwrap())
}

fn px(p: f64) -> Price {
    Price((p * 100.0).round() as i64)
}

fn id(s: &str) -> AccountId {
    AccountId::new(s)
}

const OPEN: &str = "2026-11-10T15:00:00Z";

/// Prop rules with a profit target and a trailing drawdown, nothing that blocks here.
fn rules(target: i64, dd: i64) -> RulePreset {
    RulePreset {
        name: "copier test".into(),
        label: lines_trading::rules::APPROXIMATION.into(),
        account_size: 50_000,
        trailing_drawdown: Some(TrailingDrawdown {
            amount: dd,
            mode: DrawdownMode::Intraday,
            lock_at_start_plus: None,
        }),
        daily_loss_limit: None,
        max_micro_contracts: None,
        profit_target: Some(target),
        consistency: None,
        liquidate_on_breach: false,
        on_breach: Default::default(),
        news: None,
    }
}

/// Leader `l`, followers `f` (prop rules: $3,000 target, $2,000 trailing) and `g`.
fn setup(file: Option<std::path::PathBuf>) -> TradingSetup {
    let paper = PaperConfig {
        latency_ms: 25,
        ..Default::default()
    };
    let mut f = AccountConfig::paper("f", 50_000);
    f.rules = Some(rules(3_000, 2_000));
    TradingSetup {
        file,
        clock: Clock::Manual,
        paper,
        accounts: Some(vec![
            AccountConfig::paper("l", 50_000),
            f,
            AccountConfig::paper("g", 50_000),
        ]),
        check_sessions: true,
        guardrails: BTreeMap::new(),
        max_order_qty: BTreeMap::new(),
        max_order_flag: None,
        prop_rules: BTreeMap::new(),
        journal: None,
        source: String::new(),
        brokers: Vec::new(),
        venue_marks_always: false,
        venue_dir: None,
    }
}

struct Rig {
    t: Trading,
    now: i64,
}

impl Rig {
    fn new(file: Option<std::path::PathBuf>) -> Rig {
        let base = FeedConfig::new(FeedSource::Replay {
            path: "unused.lfr".into(),
            speed: 0.0,
            stop_at: None,
        });
        let t = Trading::start(setup(file), FeedRegistry::new(), base);
        let mut r = Rig {
            t,
            now: UtcMillis::parse_iso(OPEN).unwrap().0,
        };
        r.t.handle().advance_to(UtcMillis(r.now));
        r.book(6000.0);
        r
    }

    /// The group "Copy" of l, f and g with these copy settings.
    fn copy(&mut self, s: CopySettings) {
        if self.t.cache.read().groups().is_empty() {
            self.send(TradeCommand::CreateGroup {
                name: "Copy".into(),
                members: vec![id("l"), id("f"), id("g")],
            });
        }
        self.send(TradeCommand::SetCopy {
            group: "Copy".into(),
            settings: s,
        });
        self.t.settle();
    }

    fn send(&self, c: TradeCommand) {
        self.t.submit(Source::Palette, Instant::now(), c);
    }

    /// Both contracts quote around `mid` and print a trade there (marks open P&L).
    fn book(&mut self, mid: f64) {
        self.now += 1;
        for k in [es(), mes()] {
            self.t.handle().market(
                k,
                vec![
                    MarketInput::BookClear,
                    MarketInput::Book {
                        side: lines_core::Side::Bid,
                        price: px(mid - 0.25),
                        qty: Qty(500),
                    },
                    MarketInput::Book {
                        side: lines_core::Side::Ask,
                        price: px(mid),
                        qty: Qty(500),
                    },
                    MarketInput::Trade {
                        time: UtcMillis(self.now),
                        price: px(mid),
                        qty: Qty(1),
                    },
                ],
            );
        }
        self.t.settle();
    }

    /// Time passes past the paper broker's latency, three times (a copy's own ack too).
    fn wait(&mut self) {
        for _ in 0..3 {
            self.t.settle();
            self.now += 100;
            self.t.handle().advance_to(UtcMillis(self.now));
            self.t.settle();
        }
    }

    fn order(&mut self, account: &str, side: Side, qty: i64, kind: OrderKind) {
        self.t.submit(
            Source::Dom,
            Instant::now(),
            TradeCommand::PlaceOrder(OrderSpec {
                account: id(account),
                contract: es(),
                side,
                qty: Qty(qty),
                kind,
            }),
        );
        self.wait();
    }

    fn pos(&self, a: &str, k: ContractKey) -> i64 {
        self.t.cache.read().position(&id(a), k).map_or(0, |p| p.qty)
    }

    fn view(&self, a: &str) -> crate::copier_host::FollowerView {
        self.t.copier().sync();
        self.t
            .copier()
            .snapshot()
            .follower("Copy", &id(a))
            .cloned()
            .expect("a follower row")
    }

    fn reply(&self, request: u64) -> Result<String, String> {
        self.t.copier().sync();
        self.t
            .copier()
            .snapshot()
            .reply(request)
            .cloned()
            .expect("answered")
    }
}

fn leader_only() -> CopySettings {
    CopySettings {
        leader: Some(id("l")),
        ..Default::default()
    }
}

/// Fills mode through the app: the leader's market order is copied to each follower at its
/// ratio and product map (ES 2 → g at 1:2 = ES 1; f mapped ES → MES at 1:1 = MES 20), every
/// copy as `Source::Copier`, and the rows read in line. The leader going flat closes them.
#[test]
fn the_copier_thread_copies_fills_at_ratio_and_map() {
    let mut r = Rig::new(None);
    let mut s = leader_only();
    s.sizing.insert(id("g"), MemberSize { num: 1, den: 2 });
    s.maps.insert(
        id("f"),
        ContractMap([("ES".to_owned(), "MES".to_owned())].into()),
    );
    r.copy(s);
    r.order("l", Side::Buy, 2, OrderKind::Market);
    r.wait();
    assert_eq!(r.pos("l", es()), 2);
    assert_eq!(r.pos("g", es()), 1);
    assert_eq!(r.pos("f", mes()), 20);
    assert_eq!(r.pos("f", es()), 0);
    let f = r.view("f");
    assert!(f.connected);
    assert_eq!(f.status.paused, None);
    assert_eq!(f.drift.len(), 1);
    assert_eq!(f.drift[0].leader, es());
    assert_eq!(f.drift[0].follower, mes());
    assert_eq!(f.drift[0].view.drift, Drift::Exact(0));
    // The followers' fills: one copy each.
    let copies =
        r.t.cache
            .read()
            .fills()
            .filter(|x| x.account != id("l"))
            .count();
    assert_eq!(copies, 2);
    r.order("l", Side::Sell, 2, OrderKind::Market);
    r.wait();
    assert_eq!((r.pos("g", es()), r.pos("f", mes())), (0, 0));
}

/// Working-orders mode: the leader's resting limit is mirrored at the follower (same price),
/// and canceling it cancels the mirror.
#[test]
fn working_orders_are_mirrored_and_canceled() {
    let mut r = Rig::new(None);
    r.copy(CopySettings {
        copy: Some(CopyMode::WorkingOrders),
        ..leader_only()
    });
    r.order("l", Side::Buy, 1, OrderKind::Limit { price: px(5990.0) });
    r.wait();
    let mirrored = |r: &Rig| {
        r.t.cache
            .read()
            .all_open_orders()
            .filter(|o| o.account == id("g") && o.kind == OrderKind::Limit { price: px(5990.0) })
            .count()
    };
    assert_eq!(mirrored(&r), 1, "g's mirror rests at the leader's price");
    let leader =
        r.t.cache
            .read()
            .all_open_orders()
            .find(|o| o.account == id("l"))
            .map(|o| o.id)
            .unwrap();
    r.t.submit(
        Source::Dom,
        Instant::now(),
        TradeCommand::CancelOrder {
            account: id("l"),
            order: leader,
        },
    );
    r.wait();
    r.wait();
    assert_eq!(mirrored(&r), 0, "the mirror is canceled with it");
}

/// The consistency ceiling (10 % of the $3,000 target = $300 today) pauses f's entries; the
/// row shows today's figure for the confirm; "Resume copying" lifts it for the rest of the
/// day, and the next entry is copied again.
#[test]
fn a_ceiling_pause_resumes_only_when_asked() {
    let mut r = Rig::new(None);
    let mut s = leader_only();
    s.throttle.insert(
        id("f"),
        FollowerPolicy {
            consistency_ceiling: Some(Ceiling {
                pct: 10,
                of: CeilingBase::ProfitTarget,
                on_reach: OnReach::Pause,
            }),
            ..Default::default()
        },
    );
    r.copy(s);
    r.order("l", Side::Buy, 2, OrderKind::Market);
    r.wait();
    assert_eq!(r.pos("f", es()), 2);
    // +4 points × 2 × $50 = $400 open on f: past $300.
    r.book(6004.0);
    r.wait();
    let f = r.view("f");
    let paused = f.status.paused.clone().expect("paused at the ceiling");
    assert!(paused.contains("consistency ceiling"), "{paused}");
    assert!(
        f.today.is_some_and(|d| d > Money::whole(300)),
        "{:?}",
        f.today
    );
    assert!(
        f.ceiling_pct.is_some_and(|p| p >= 10),
        "{:?}",
        f.ceiling_pct
    );
    // An entry isn't copied to f (g still copies).
    r.order("l", Side::Buy, 1, OrderKind::Market);
    r.wait();
    assert_eq!((r.pos("f", es()), r.pos("g", es())), (2, 3));
    // Asked: the pause is lifted; the next entry copies (and the gap stays until Match).
    let req = r.t.copier().resume("Copy", &id("f"));
    assert!(r.reply(req).is_ok());
    assert_eq!(r.view("f").status.paused, None);
    r.order("l", Side::Buy, 1, OrderKind::Market);
    r.wait();
    assert_eq!(
        r.pos("f", es()),
        4,
        "the cumulative owed: 4 − 2 + 2 working"
    );
}

/// Drawdown tiers: a cushion below 75 % steps f down to 1/2 at once (the size shown), and an
/// open copy is never trimmed.
#[test]
fn a_tier_steps_down_without_trimming() {
    let mut r = Rig::new(None);
    let mut s = leader_only();
    s.throttle.insert(
        id("f"),
        FollowerPolicy {
            buffer_tiers: Tier::defaults(),
            ..Default::default()
        },
    );
    r.copy(s);
    r.order("l", Side::Buy, 2, OrderKind::Market);
    r.wait();
    assert_eq!(r.pos("f", es()), 2);
    assert_eq!(r.view("f").status.size, Some(MemberSize::ONE));
    // −6 points × 2 × $50 = −$600 on a $2,000 cushion: 70 %.
    r.book(5994.0);
    r.wait();
    let f = r.view("f");
    assert_eq!(f.status.size, Some(MemberSize { num: 1, den: 2 }));
    assert!(
        f.cushion_pct.is_some_and(|c| (50..75).contains(&c)),
        "{:?}",
        f.cushion_pct
    );
    assert_eq!(r.pos("f", es()), 2, "never trimmed");
    assert_eq!(
        f.drift[0].locked,
        Some(MemberSize::ONE),
        "locked at its size"
    );
}

/// A person's trade on a follower drifts it; the row shows the drift, and Match leader
/// (through the copier) closes it. A drift of zero refuses another match.
#[test]
fn manual_drift_and_match_leader() {
    let mut r = Rig::new(None);
    r.copy(leader_only());
    r.order("l", Side::Buy, 2, OrderKind::Market);
    r.wait();
    assert_eq!(r.pos("g", es()), 2);
    r.order("g", Side::Sell, 1, OrderKind::Market);
    r.wait();
    let g = r.view("g");
    assert_eq!(g.drift[0].view.drift, Drift::Exact(1));
    let req = r.t.copier().match_leader("Copy", &id("g"), es());
    assert!(r.reply(req).is_ok());
    r.wait();
    assert_eq!(r.pos("g", es()), 2);
    assert_eq!(r.view("g").drift[0].view.drift, Drift::Exact(0));
    let req = r.t.copier().match_leader("Copy", &id("g"), es());
    assert_eq!(
        r.reply(req),
        Err("already matches the leader".to_owned()),
        "nothing to match"
    );
    // A person's pause holds an opening match.
    let mut s = CopySettings::of(&r.t.cache.read().groups()[0]);
    s.paused_followers.insert(id("g"));
    r.copy(s);
    r.order("g", Side::Sell, 2, OrderKind::Market);
    r.wait();
    let req = r.t.copier().match_leader("Copy", &id("g"), es());
    assert!(r.reply(req).is_err(), "opening while paused");
}

/// The published row carries the order Match leader sends (the size in force now) beside the
/// drift (the open copies' size): g long 1 of a copied 2, then its ratio set to 2:1.
#[test]
fn a_changed_ratio_publishes_the_order_match_leader_sends() {
    let mut r = Rig::new(None);
    r.copy(leader_only());
    r.order("l", Side::Buy, 2, OrderKind::Market);
    r.order("g", Side::Sell, 1, OrderKind::Market);
    let mut s = CopySettings::of(&r.t.cache.read().groups()[0]);
    s.sizing.insert(id("g"), MemberSize { num: 2, den: 1 });
    r.copy(s);
    let g = r.view("g");
    assert_eq!(g.drift[0].view.drift, Drift::Exact(1));
    assert_eq!(g.drift[0].matched, Drift::Exact(3));
    let req = r.t.copier().match_leader("Copy", &id("g"), es());
    assert!(r.reply(req).is_ok());
    r.wait();
    assert_eq!(r.pos("g", es()), 4, "sent what it showed");
}

/// A persisted run keeps `copier/origins.jsonl` beside its trading file, one record per copy;
/// a restart continues the origin ids after the file's and appends.
#[test]
fn origins_are_saved_and_continue_after_a_restart() {
    let dir = lines_core::scratch::Scratch::new("copier-origins");
    let file = dir.path().join("paper.json");
    let journal = origins::path_beside(&file);
    let first_max = {
        let mut r = Rig::new(Some(file.clone()));
        r.copy(leader_only());
        r.order("l", Side::Buy, 1, OrderKind::Market);
        r.wait();
        assert_eq!(r.pos("g", es()), 1);
        let loaded = origins::read(&journal)
            .unwrap()
            .expect("the journal exists");
        assert_eq!(loaded.version, origins::VERSION);
        assert_eq!(loaded.records.len(), 2, "one per follower");
        loaded.records.iter().map(|x| x.origin).max().unwrap()
    };
    let mut r = Rig::new(Some(file.clone()));
    r.t.settle();
    // The trading file kept the group; the leader closes, both followers copy it.
    assert!(r.t.cache.read().groups()[0].copy_leader().is_some());
    r.order("l", Side::Sell, 1, OrderKind::Market);
    r.wait();
    let loaded = origins::read(&journal).unwrap().unwrap();
    let newer: Vec<u64> = loaded
        .records
        .iter()
        .map(|x| x.origin)
        .filter(|o| *o > first_max)
        .collect();
    assert_eq!(newer.len(), 2, "{:?}", loaded.records);
}

/// Dropping `Trading` stops and joins the copier's thread: its journal is closed with every
/// record written, so the same folder can at once be opened again, pruned (a rename over the
/// file) and used by the next run.
#[test]
fn dropping_trading_closes_the_origin_journal() {
    let dir = lines_core::scratch::Scratch::new("copier-origins-drop");
    let file = dir.path().join("paper.json");
    let journal = origins::path_beside(&file);
    {
        let mut r = Rig::new(Some(file.clone()));
        r.copy(leader_only());
        r.order("l", Side::Buy, 1, OrderKind::Market);
        // The leader's exit: its copies are the last records before the drop.
        r.order("l", Side::Sell, 1, OrderKind::Market);
        assert_eq!((r.pos("f", es()), r.pos("g", es())), (0, 0));
    }
    let loaded = origins::read(&journal)
        .unwrap()
        .expect("the journal exists");
    assert_eq!(
        loaded.records.len(),
        4,
        "two per follower: {:?}",
        loaded.records
    );
    // Reopen and prune on the spot: an older trade date's record goes, the file is replaced.
    {
        let (mut store, _) = origins::OriginStore::open(journal.clone()).unwrap();
        let mut old = loaded.records[0].clone();
        old.date = old.date.add_days(-1);
        old.origin = 0;
        store.append(&[old]).unwrap();
        assert_eq!(store.prune(1).unwrap(), 1);
    }
    let after = origins::read(&journal).unwrap().unwrap();
    assert_eq!(after.records, loaded.records);
    // The next run on the same folder opens it and appends.
    let mut r = Rig::new(Some(file.clone()));
    r.t.settle();
    r.order("l", Side::Buy, 1, OrderKind::Market);
    drop(r);
    assert_eq!(origins::read(&journal).unwrap().unwrap().records.len(), 6);
}

/// A screenshot script that makes its copy group and trades in one run: each `ack` settles the
/// copier's orders too, though the cache doesn't show the group yet when the script starts.
#[test]
fn a_script_making_a_copy_group_acks_its_copies() {
    let mut r = Rig::new(None);
    let product = catalog::get(catalog::ES).unwrap();
    let steps = super::parse_script(
        "group G l,f,g; copy G l ratio:g:1/2; account l; buy 2 mkt; ack; ack; ack",
        &product,
        es(),
        &id("l"),
    )
    .unwrap();
    r.now += 30;
    r.t.run_script(&steps, UtcMillis(r.now), 25);
    assert_eq!(r.pos("l", es()), 2);
    assert_eq!(r.pos("f", es()), 2);
    assert_eq!(r.pos("g", es()), 1);
}
