//! The trade copier end to end on paper (roadmap 14, brief B3–B7): a real `TradingCore` with
//! the paper broker, its events pumped through `CopierEngine`, and the engine's actions
//! submitted back as `Source::Copier`. Deterministic: time and trade dates are passed in.

use std::collections::BTreeSet;
use std::time::Instant;

use lines_core::{CivilDate, ContractKey, Month, Price, Qty, Side as BookSide, UtcMillis};
use lines_feed::catalog;
use lines_trading::copier::origins::{CopyResult, OriginRecord};
use lines_trading::copier::{ActionKind, CopierAction, CopierEngine, drift::Drift};
use lines_trading::extension::AccountKind;
use lines_trading::group::{
    AccountGroup, Ceiling, CeilingBase, ContractMap, CopyMode, FollowerPolicy, MemberSize, OnReach,
    Tier,
};
use lines_trading::rules::{DrawdownMode, RulePreset, TrailingDrawdown};
use lines_trading::{
    AccountConfig, AccountId, Broker, BrokerCaps, BrokerEvent, BrokerRequest, BrokerSnapshot,
    Command, CopierPermissions, CopyGroupId, Event, FillEvent, FillModel, MarketInput, Money,
    OrderId, OrderKind, OrderSpec, OrderState, PaperBroker, PaperConfig, PositionView, RejectCode,
    Side, Source, TradingCore,
};

const LAT: i64 = 20;

fn nq() -> ContractKey {
    ContractKey::monthly(catalog::NQ, 2026, Month::new(12).unwrap())
}

fn mnq() -> ContractKey {
    ContractKey::monthly(catalog::MNQ, 2026, Month::new(12).unwrap())
}

fn px(p: f64) -> Price {
    Price((p * 100.0).round() as i64)
}

fn id(s: &str) -> AccountId {
    AccountId::new(s)
}

/// A prop preset with a profit target and a trailing drawdown, nothing that blocks here.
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

struct Rig {
    core: TradingCore,
    engine: CopierEngine,
    t: i64,
    date: CivilDate,
    events: Vec<Event>,
    log: Vec<CopierAction>,
    records: Vec<OriginRecord>,
}

impl Rig {
    /// Accounts `l` (leader), `f` and `g` (followers), $50,000 each, prop rules on the
    /// followers, and one copy group.
    fn new(group: AccountGroup) -> Rig {
        let paper = PaperConfig {
            latency_ms: LAT,
            fill_model: FillModel::TradeThrough,
            ..Default::default()
        };
        let mut b = PaperBroker::new(paper);
        for a in ["l", "f", "g"] {
            b.open_account(id(a), Money::whole(50_000));
        }
        let mut core = TradingCore::new(Box::new(b));
        for a in ["l", "f", "g"] {
            let mut cfg = AccountConfig::paper(a, 50_000);
            if a != "l" {
                cfg.rules = Some(rules(3_000, 2_000));
            }
            core.add_account(cfg, None);
        }
        core.restore_groups(vec![group]);
        let t = UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap().0;
        let mut r = Rig {
            core,
            engine: CopierEngine::new(1),
            t,
            date: CivilDate::new(2026, 11, 10).unwrap(),
            events: Vec::new(),
            log: Vec::new(),
            records: Vec::new(),
        };
        let groups = r.core.groups().to_vec();
        r.engine.set_groups(&groups);
        // The app seeds the engine with each account's latest view from its cache; here a
        // settings command publishes one (a flat account has no other event yet).
        for a in ["l", "f", "g"] {
            r.core.submit(
                r.now(),
                Source::Test,
                Instant::now(),
                Command::SetMaxOrderQty {
                    account: id(a),
                    max: None,
                },
            );
        }
        r.pump();
        r.market(nq(), 21_000.0);
        r.market(mnq(), 21_000.0);
        r
    }

    fn now(&self) -> UtcMillis {
        UtcMillis(self.t)
    }

    /// Core events through the engine, its actions back into the core, until quiet.
    fn pump(&mut self) {
        self.engine.tick(self.now(), self.date);
        loop {
            let actions = self.engine.take_actions();
            for a in &actions {
                let cid = self
                    .core
                    .submit(self.now(), a.source(), Instant::now(), a.command());
                self.engine.sent(a.origin, cid);
            }
            self.log.extend(actions);
            let evs = self.core.drain();
            if evs.is_empty() {
                break;
            }
            for e in &evs {
                self.engine.on_event(self.now(), self.date, e);
            }
            self.events.extend(evs);
        }
        self.records.extend(self.engine.take_records());
    }

    /// Core events into the engine only: its actions stay unsent (in flight, unanswered).
    fn feed(&mut self) {
        self.engine.tick(self.now(), self.date);
        for e in self.core.drain() {
            self.engine.on_event(self.now(), self.date, &e);
            self.events.push(e);
        }
    }

    fn submit(&mut self, c: Command) {
        self.core.submit(self.now(), Source::Dom, Instant::now(), c);
    }

    fn modify(&mut self, order: OrderId, qty: Option<i64>, price: Option<f64>) {
        self.submit(Command::ModifyOrder {
            account: id("l"),
            order,
            qty: qty.map(Qty),
            price: price.map(px),
            move_bracket: false,
        });
    }

    fn status(&self, a: &str) -> lines_trading::copier::FollowerStatus {
        self.engine.status("Copy", &id(a)).unwrap()
    }

    /// The next trade date, for the core (its clock) and the engine alike.
    fn next_day(&mut self) {
        self.t += 86_400_000;
        self.date = self.date.add_days(1);
    }

    fn market(&mut self, contract: ContractKey, last: f64) {
        self.t += 1;
        let t = UtcMillis(self.t);
        self.core.market(
            self.now(),
            contract,
            &[
                MarketInput::BookClear,
                MarketInput::Book {
                    side: BookSide::Bid,
                    price: px(last - 0.25),
                    qty: Qty(500),
                },
                MarketInput::Book {
                    side: BookSide::Ask,
                    price: px(last + 0.25),
                    qty: Qty(500),
                },
                MarketInput::Trade {
                    time: t,
                    price: px(last),
                    qty: Qty(1_000),
                },
            ],
        );
        self.pump();
    }

    /// Both contracts print `last`.
    fn both(&mut self, last: f64) {
        self.market(nq(), last);
        self.market(mnq(), last);
    }

    fn wait(&mut self) {
        for _ in 0..3 {
            self.t += LAT + 1;
            self.core.tick(self.now());
            self.pump();
        }
    }

    fn leader(&mut self, side: Side, qty: i64, kind: OrderKind) -> OrderId {
        let cid = self.core.submit(
            self.now(),
            Source::Dom,
            Instant::now(),
            Command::PlaceOrder(OrderSpec {
                account: id("l"),
                contract: nq(),
                side,
                qty: Qty(qty),
                kind,
            }),
        );
        self.pump();
        self.events
            .iter()
            .find_map(|e| match e {
                Event::Command {
                    id, result: Ok(o), ..
                } if *id == cid => Some(o[0]),
                _ => None,
            })
            .expect("the leader's order is accepted")
    }

    /// The leader's market order, filled.
    fn leader_market(&mut self, side: Side, qty: i64) {
        self.leader(side, qty, OrderKind::Market);
        self.wait();
    }

    fn pos(&self, a: &str, c: ContractKey) -> i64 {
        self.core.position(&id(a), c)
    }

    fn places_for(&self, a: &str) -> Vec<(Side, i64, ContractKey)> {
        self.log
            .iter()
            .filter(|x| x.follower == id(a))
            .filter_map(|x| match &x.kind {
                ActionKind::Place(s) => Some((s.side, s.qty.0, s.contract)),
                _ => None,
            })
            .collect()
    }
}

fn copy_group(sizing: &[(&str, MemberSize)]) -> AccountGroup {
    AccountGroup {
        name: "Copy".into(),
        members: vec![id("l"), id("f"), id("g")],
        sizing: sizing.iter().map(|(a, s)| (id(a), *s)).collect(),
        leader: Some(id("l")),
        ..Default::default()
    }
}

/// Fills mode sizes from the leader's whole position, not each fill: NQ 2 at 1:2 filling
/// 1 + 1 copies nothing after the first (1/2 isn't whole) and 1 after the second. The leader
/// going flat closes it. Every action is `Source::Copier`.
#[test]
fn fills_mode_copies_the_cumulative_position() {
    let half = MemberSize { num: 1, den: 2 };
    let mut r = Rig::new(copy_group(&[("f", half), ("g", MemberSize::ONE)]));
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("l", nq()), 1);
    assert_eq!(r.pos("f", nq()), 0, "1/2 isn't whole yet");
    assert_eq!(r.pos("g", nq()), 1);
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("f", nq()), 1);
    assert_eq!(r.pos("g", nq()), 2);
    r.leader_market(Side::Sell, 2);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 0));
    assert_eq!(
        r.places_for("f"),
        vec![(Side::Buy, 1, nq()), (Side::Sell, 1, nq())]
    );
    let gid = r.engine.group_id("copy").unwrap();
    assert!(r.log.iter().all(|a| a.source() == Source::Copier(gid)));
    assert!(r.events.iter().any(|e| matches!(
        e,
        Event::Command { source: Source::Copier(g), result: Ok(_), .. } if *g == gid
    )));
    // One origin record per follower action, every one placed, each naming the leader's
    // order whose fill it copies.
    assert_eq!(r.records.len(), r.log.len());
    assert!(r.records.iter().all(|x| x.result == CopyResult::Placed));
    let leader_fills: BTreeSet<OrderId> = r
        .events
        .iter()
        .filter_map(|e| match e {
            Event::Fill(f) if f.account == id("l") => Some(f.order),
            _ => None,
        })
        .collect();
    assert!(r.records.iter().all(|x| {
        x.leader_event.account == id("l")
            && x.leader_event
                .fill
                .is_some_and(|o| leader_fills.contains(&o))
    }));
    // In line now.
    let d = r.engine.drift("Copy", &id("f"), nq()).unwrap();
    assert_eq!(d.drift, Drift::Exact(0));
}

/// A contract map composes with the ratio: NQ 1 → MNQ 10 at 1:1.
#[test]
fn a_contract_map_copies_micros() {
    let mut g = copy_group(&[]);
    g.maps.insert(
        id("f"),
        ContractMap([("NQ".to_owned(), "MNQ".to_owned())].into()),
    );
    let mut r = Rig::new(g);
    r.leader_market(Side::Sell, 1);
    assert_eq!(r.pos("f", mnq()), -10);
    assert_eq!(r.pos("f", nq()), 0);
    assert_eq!(r.pos("g", nq()), -1);
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("f", mnq()), 0);
}

/// Drift shows the open copies' locked size; `match_drift` the size Match leader sends at
/// (the size in force now), so a label naming the order can read it: leader 4, follower 3
/// locked at 1:1, the ratio now 1:2 → drift +1, Match leader sells 1.
#[test]
fn match_drift_is_the_order_match_leader_sends() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 4);
    assert_eq!(r.pos("f", nq()), 4);
    r.core.submit(
        r.now(),
        Source::Dom,
        Instant::now(),
        Command::PlaceOrder(OrderSpec {
            account: id("f"),
            contract: nq(),
            side: Side::Sell,
            qty: Qty(1),
            kind: OrderKind::Market,
        }),
    );
    r.pump();
    r.wait();
    assert_eq!(r.pos("f", nq()), 3);
    r.engine
        .set_groups(&[copy_group(&[("f", MemberSize { num: 1, den: 2 })])]);
    assert_eq!(
        r.engine.drift("Copy", &id("f"), nq()).unwrap().drift,
        Drift::Exact(1)
    );
    assert_eq!(
        r.engine.match_drift("Copy", &id("f"), nq()).unwrap(),
        Drift::Exact(-1)
    );
    let before = r.log.len();
    r.engine.match_leader("Copy", &id("f"), nq()).unwrap();
    r.pump();
    r.wait();
    assert_eq!(
        r.log[before..]
            .iter()
            .filter_map(|a| match &a.kind {
                ActionKind::Place(s) => Some((s.side, s.qty.0)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![(Side::Sell, 1)]
    );
    assert_eq!(r.pos("f", nq()), 2);
}

/// The leader's own fill and position, as a venue reports a fill made outside Lines.
fn outside_fill(side: Side, qty: i64, at: UtcMillis) -> Event {
    Event::Fill(FillEvent {
        account: id("l"),
        order: lines_trading::core::EXTERNAL_ORDER,
        contract: nq(),
        side,
        price: px(21_000.0),
        qty: Qty(qty),
        fee: Money::ZERO,
        realised: Money::ZERO,
        trade_id: format!("ext-{}", at.0),
        reconciled: false,
        at,
    })
}

fn outside(delta: i64, at: UtcMillis) -> Event {
    let side = if delta > 0 { Side::Buy } else { Side::Sell };
    outside_fill(side, delta.abs(), at)
}

fn leader_position(qty: i64) -> Event {
    position_of("l", qty)
}

fn position_of(account: &str, qty: i64) -> Event {
    Event::Position(PositionView {
        account: id(account),
        contract: nq(),
        qty,
        avg_price: None,
        unrealised: Money::ZERO,
        marked_at: None,
    })
}

fn buys_sent(actions: &[CopierAction]) -> Vec<(AccountId, i64)> {
    actions
        .iter()
        .filter_map(|a| match &a.kind {
            ActionKind::Place(s) if s.side == Side::Buy => Some((a.follower.clone(), s.qty.0)),
            _ => None,
        })
        .collect()
}

fn sells_sent(actions: &[CopierAction]) -> Vec<(AccountId, i64)> {
    actions
        .iter()
        .filter_map(|a| match &a.kind {
            ActionKind::Place(s) if s.side == Side::Sell => Some((a.follower.clone(), s.qty.0)),
            _ => None,
        })
        .collect()
}

/// A close made in the broker's own software: its fill can come before the snapshot that
/// moves the leader's position, with position events still showing the old one between
/// (each market batch). The followers are closed when the position moves, once.
#[test]
fn an_outside_close_is_copied_when_its_position_comes_late() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (2, 2));
    let (now, date) = (r.now(), r.date);
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 2, now));
    r.engine.on_event(now, date, &leader_position(2));
    r.engine
        .on_event(UtcMillis(now.0 + 1), date, &leader_position(2));
    assert!(sells_sent(&r.engine.take_actions()).is_empty());
    r.engine
        .on_event(UtcMillis(now.0 + 500), date, &leader_position(0));
    assert_eq!(
        sells_sent(&r.engine.take_actions()),
        vec![(id("f"), 2), (id("g"), 2)]
    );
    // Later position events send nothing more.
    r.engine
        .on_event(UtcMillis(now.0 + 600), date, &leader_position(0));
    assert!(r.engine.take_actions().is_empty());
}

/// A follower out of line (trimmed by hand to 1 of the leader's 2) is sent nothing at an
/// outside fill whose position hasn't come yet (a buy to the old position would be a round
/// trip the leader never made), then closed when it comes.
#[test]
fn an_outside_fill_never_syncs_to_the_old_position() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    r.core.submit(
        r.now(),
        Source::Dom,
        Instant::now(),
        Command::PlaceOrder(OrderSpec {
            account: id("f"),
            contract: nq(),
            side: Side::Sell,
            qty: Qty(1),
            kind: OrderKind::Market,
        }),
    );
    r.pump();
    r.wait();
    assert_eq!(r.pos("f", nq()), 1);
    let (now, date) = (r.now(), r.date);
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 2, now));
    r.engine.on_event(now, date, &leader_position(2));
    assert!(r.engine.take_actions().is_empty());
    r.engine
        .on_event(UtcMillis(now.0 + 500), date, &leader_position(0));
    assert_eq!(
        sells_sent(&r.engine.take_actions()),
        vec![(id("f"), 1), (id("g"), 2)]
    );
}

/// A close in two outside fills whose snapshots come in steps (1, then 0): the followers
/// follow each step and end flat.
#[test]
fn an_outside_close_in_parts_is_copied_to_the_end() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    let (now, date) = (r.now(), r.date);
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 1, now));
    r.engine.on_event(
        UtcMillis(now.0 + 1),
        date,
        &outside_fill(Side::Sell, 1, now),
    );
    r.engine
        .on_event(UtcMillis(now.0 + 300), date, &leader_position(1));
    r.engine
        .on_event(UtcMillis(now.0 + 800), date, &leader_position(0));
    r.pump();
    r.wait();
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 0));
}

/// An outside wait that ran out never syncs a later move: fills that net to zero, then a
/// move a minute later sends nothing on their account.
#[test]
fn an_old_outside_wait_never_syncs_a_later_move() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    let (now, date) = (r.now(), r.date);
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 1, now));
    r.engine
        .on_event(now, date, &outside_fill(Side::Buy, 1, now));
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 1, now));
    r.engine
        .on_event(UtcMillis(now.0 + 60_000), date, &leader_position(0));
    assert!(r.engine.take_actions().is_empty());
}

/// A move with no fill waiting, then a Lines fill explaining it: a later outside fill waits
/// from the position now, not the move's old start (leader 2, snapshot 1, Lines fill, outside
/// sell 1, its snapshot 0: followers end flat).
#[test]
fn a_lines_fill_explains_an_earlier_move() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    let (now, date) = (r.now(), r.date);
    // A move seen first with no fill (a snapshot), then a Lines fill's own events.
    r.engine.on_event(now, date, &leader_position(1));
    r.engine.on_event(
        now,
        date,
        &Event::Fill(FillEvent {
            order: OrderId(999),
            ..match outside_fill(Side::Sell, 1, now) {
                Event::Fill(f) => f,
                _ => unreachable!(),
            }
        }),
    );
    r.engine.on_event(now, date, &leader_position(1));
    r.engine.on_event(
        UtcMillis(now.0 + 1),
        date,
        &outside_fill(Side::Sell, 1, now),
    );
    r.engine
        .on_event(UtcMillis(now.0 + 500), date, &leader_position(0));
    r.pump();
    r.wait();
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 0));
}

/// A Lines fill between an outside fill and its snapshot doesn't drop the outside one's wait:
/// leader 2, outside sell 1, a Lines sell 1 (position 1), then the snapshot (0).
#[test]
fn a_lines_fill_keeps_an_outside_fills_wait() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    let (now, date) = (r.now(), r.date);
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 1, now));
    r.leader_market(Side::Sell, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (1, 1));
    let t = r.now();
    r.engine
        .on_event(UtcMillis(t.0 + 1), r.date, &leader_position(0));
    r.pump();
    r.wait();
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 0));
}

/// The snapshot can also come first: the fill then syncs at once, and the position events
/// after it send nothing more.
#[test]
fn an_outside_close_after_its_position_is_copied_once() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    let (now, date) = (r.now(), r.date);
    r.engine.on_event(now, date, &leader_position(0));
    assert!(r.engine.take_actions().is_empty(), "no fill yet");
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 2, now));
    let mut sent = r.engine.take_actions();
    for dt in [1, 500, 20_000] {
        r.engine
            .on_event(UtcMillis(now.0 + dt), date, &leader_position(0));
        sent.extend(r.engine.take_actions());
    }
    assert_eq!(sells_sent(&sent), vec![(id("f"), 2), (id("g"), 2)]);
}

/// A rig whose engine has just started: every account loaded, no position seen yet.
fn just_loaded() -> Rig {
    let mut r = Rig::new(copy_group(&[]));
    let (now, date) = (r.now(), r.date);
    r.engine = CopierEngine::new(1);
    r.engine.set_groups(&[copy_group(&[])]);
    let accounts: Vec<Event> = r
        .events
        .iter()
        .filter(|e| matches!(e, Event::Account(_)))
        .cloned()
        .collect();
    assert!(!accounts.is_empty());
    for e in &accounts {
        r.engine.on_event(now, date, e);
    }
    r
}

/// A leader already long when its account loads: that position is no move. An outside close
/// whose fill comes before its snapshot sends a flat follower nothing.
#[test]
fn a_position_loaded_is_never_an_outside_fills_move() {
    let mut r = just_loaded();
    let (now, date) = (r.now(), r.date);
    r.engine.on_event(now, date, &leader_position(2));
    r.engine.on_event(
        UtcMillis(now.0 + 100),
        date,
        &outside_fill(Side::Sell, 2, now),
    );
    r.engine
        .on_event(UtcMillis(now.0 + 500), date, &leader_position(0));
    assert!(r.engine.take_actions().is_empty());
}

/// The same start with followers long: the close is copied when its snapshot comes first.
#[test]
fn an_outside_close_just_after_loading_is_copied() {
    let mut r = just_loaded();
    let (now, date) = (r.now(), r.date);
    for a in ["l", "f", "g"] {
        r.engine.on_event(now, date, &position_of(a, 2));
    }
    r.engine
        .on_event(UtcMillis(now.0 + 100), date, &leader_position(0));
    r.engine.on_event(
        UtcMillis(now.0 + 200),
        date,
        &outside_fill(Side::Sell, 2, now),
    );
    assert_eq!(
        sells_sent(&r.engine.take_actions()),
        vec![(id("f"), 2), (id("g"), 2)]
    );
}

/// A snapshot later than its fill's wait is still that fill's: a second outside fill waits for
/// its own, and the followers end flat with the leader.
#[test]
fn a_late_snapshot_is_never_the_next_fills() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    let (now, date) = (r.now(), r.date);
    let at = |ms: i64| UtcMillis(now.0 + ms);
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 1, now));
    r.engine.on_event(at(11_000), date, &leader_position(1));
    assert!(r.engine.take_actions().is_empty(), "too late to copy");
    r.engine
        .on_event(at(11_100), date, &outside_fill(Side::Sell, 1, at(11_100)));
    assert!(
        r.engine.take_actions().is_empty(),
        "its position hasn't come"
    );
    r.engine.on_event(at(11_500), date, &leader_position(0));
    assert_eq!(
        sells_sent(&r.engine.take_actions()),
        vec![(id("f"), 2), (id("g"), 2)]
    );
}

/// A move that doesn't fit the fill isn't its snapshot: nothing is sent at the fill, and the
/// fill's own move is copied when it comes.
#[test]
fn a_move_that_doesnt_fit_is_never_the_fills() {
    for (first, side, qty, last) in [(3, Side::Sell, 3, 0), (1, Side::Sell, 2, -1)] {
        let mut r = Rig::new(copy_group(&[]));
        r.leader_market(Side::Buy, 2);
        let (now, date) = (r.now(), r.date);
        r.engine.on_event(now, date, &leader_position(first));
        r.engine.on_event(now, date, &outside_fill(side, qty, now));
        assert!(r.engine.take_actions().is_empty(), "{first}: not moved yet");
        r.engine
            .on_event(UtcMillis(now.0 + 500), date, &leader_position(last));
        assert_eq!(
            sells_sent(&r.engine.take_actions())
                .iter()
                .filter(|(a, _)| *a == id("f"))
                .map(|(_, q)| q)
                .sum::<i64>(),
            2 - last,
            "{first}"
        );
    }
}

/// A contract the leader has never held: its first position, after the fill, is the entry.
#[test]
fn a_first_outside_entry_is_copied() {
    let mut r = just_loaded();
    let (now, date) = (r.now(), r.date);
    r.engine
        .on_event(now, date, &outside_fill(Side::Buy, 1, now));
    r.engine
        .on_event(UtcMillis(now.0 + 500), date, &leader_position(1));
    assert_eq!(
        buys_sent(&r.engine.take_actions()),
        vec![(id("f"), 1), (id("g"), 1)]
    );
}

/// Outside fills both ways, their snapshots in steps or at once: followers end where the
/// leader does.
#[test]
fn outside_fills_both_ways_are_each_followed() {
    use Side::{Buy, Sell};
    type Case = (i64, [(Side, i64); 2], &'static [i64], i64);
    let cases: [Case; 4] = [
        (2, [(Sell, 2), (Buy, 1)], &[0, 1], 1),
        (2, [(Sell, 2), (Buy, 1)], &[1], 1),
        (1, [(Buy, 2), (Sell, 1)], &[3, 2], 2),
        (1, [(Buy, 2), (Sell, 1)], &[2], 2),
    ];
    for (start, fills, snapshots, end) in cases {
        let mut r = Rig::new(copy_group(&[]));
        r.leader_market(Buy, start);
        let (now, date) = (r.now(), r.date);
        for (side, qty) in fills {
            r.engine.on_event(now, date, &outside_fill(side, qty, now));
        }
        for q in snapshots {
            let at = r.now();
            r.engine.on_event(at, date, &leader_position(*q));
            r.pump();
            r.wait();
        }
        assert_eq!(
            (r.pos("f", nq()), r.pos("g", nq())),
            (end, end),
            "{fills:?} {snapshots:?}"
        );
    }
}

/// Every order two or three outside fills and their snapshots can come in (each snapshot the
/// position after some of the fills, in order, the last always there): the followers end with
/// the leader, and are never sent past the positions it had. The same after an earlier round
/// trip no snapshot showed, and after a fill whose snapshot came late or not yet (that fill
/// alone isn't copied, so fills after it that cancel out may leave the followers where they
/// were).
#[test]
fn outside_fills_and_snapshots_in_any_order_end_with_the_leader() {
    let sizes = [-2_i64, -1, 1, 2];
    let mut fills: Vec<Vec<i64>> = Vec::new();
    for a in sizes {
        for b in sizes {
            fills.push(vec![a, b]);
            fills.extend([-1, 1].map(|c| vec![a, b, c]));
        }
    }
    // Outside fills 11 s or more before, and whether their snapshot came by then.
    let befores: [(&[i64], bool); 4] = [
        (&[], false),
        (&[-1, 1], false),
        (&[-1], true),
        (&[-1], false),
    ];
    let (mut n, mut bad) = (0, Vec::new());
    for (before, shown) in befores {
        for f in fills.iter().filter(|f| before.is_empty() || f.len() == 2) {
            let steps = f.len();
            // Which snapshots come (bit i: the one after fill i + 1), and the interleaving.
            for keep in (1_u32 << (steps - 1))..(1 << steps) {
                let start = 3 + before.iter().sum::<i64>();
                let mut at = start;
                let mut had = vec![3, start];
                let mut snaps = Vec::new();
                for (i, d) in f.iter().enumerate() {
                    at += d;
                    had.push(at);
                    if keep & (1 << i) != 0 {
                        snaps.push(at);
                    }
                }
                let total = steps + snaps.len();
                for order in 0_u32..(1 << total) {
                    if order.count_ones() as usize != snaps.len() {
                        continue;
                    }
                    n += 1;
                    let mut r = Rig::new(copy_group(&[]));
                    r.leader_market(Side::Buy, 3);
                    for d in before {
                        let (now, date) = (r.now(), r.date);
                        r.engine.on_event(now, date, &outside(*d, now));
                    }
                    r.t += 11_000;
                    if shown {
                        let (now, date) = (r.now(), r.date);
                        r.engine.on_event(now, date, &leader_position(start));
                    }
                    r.t += 9_000 * i64::from(before.len() == 2 || shown);
                    let (mut fi, mut si) = (f.iter(), snaps.iter());
                    let mut seen = vec![3];
                    for k in 0..total {
                        let (now, date) = (r.now(), r.date);
                        let e = if order & (1 << k) != 0 {
                            leader_position(*si.next().unwrap())
                        } else {
                            outside(*fi.next().unwrap(), now)
                        };
                        r.engine.on_event(now, date, &e);
                        r.pump();
                        r.wait();
                        seen.push(r.pos("f", nq()));
                    }
                    let end = r.pos("f", nq());
                    let late = before.len() == 1 && f.iter().sum::<i64>() == 0 && end == 3;
                    if (end != at && !late) || seen.iter().any(|q| !had.contains(q)) {
                        bad.push(format!(
                            "{before:?} {shown} {f:?} snaps {snaps:?} order {order:b}: {seen:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "{} of {n}:\n{}", bad.len(), bad.join("\n"));
}

/// One snapshot carrying two outside fills, before either: copied once, at the second.
#[test]
fn a_snapshot_before_its_two_fills_is_copied_once() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    let (now, date) = (r.now(), r.date);
    r.engine.on_event(now, date, &leader_position(0));
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 1, now));
    r.engine
        .on_event(now, date, &outside_fill(Side::Sell, 1, now));
    assert_eq!(
        sells_sent(&r.engine.take_actions()),
        vec![(id("f"), 2), (id("g"), 2)]
    );
}

/// Drift shows a follower out of line, with the copy's failure; Match leader closes it
/// through `Source::Copier`.
#[test]
fn drift_and_match_leader() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    assert_eq!(r.pos("f", nq()), 2);
    // A person closes one of f's contracts by hand: f drifts by 1.
    r.core.submit(
        r.now(),
        Source::Dom,
        Instant::now(),
        Command::PlaceOrder(OrderSpec {
            account: id("f"),
            contract: nq(),
            side: Side::Sell,
            qty: Qty(1),
            kind: OrderKind::Market,
        }),
    );
    r.pump();
    r.wait();
    assert_eq!(r.pos("f", nq()), 1);
    assert_eq!(
        r.engine.drift("Copy", &id("f"), nq()).unwrap().drift,
        Drift::Exact(1)
    );
    // Unknown while the follower's venue is down; never zero.
    r.engine.set_connected(&id("f"), false);
    assert_eq!(
        r.engine.drift("Copy", &id("f"), nq()).unwrap().drift,
        Drift::Unknown
    );
    assert!(r.engine.match_leader("Copy", &id("f"), nq()).is_err());
    r.engine.set_connected(&id("f"), true);
    r.engine.match_leader("Copy", &id("f"), nq()).unwrap();
    r.pump();
    r.wait();

    assert_eq!(r.pos("f", nq()), 2);
    let e = r.engine.match_leader("Copy", &id("f"), nq()).unwrap_err();
    assert_eq!(e.message, "already matches the leader");
}

fn with_policy(follower: &str, p: FollowerPolicy) -> AccountGroup {
    let mut g = copy_group(&[]);
    g.throttle.insert(id(follower), p);
    g
}

/// The consistency ceiling (10 % of a $3,000 target = $300 today) pauses entries on the mark
/// that crosses it, not only on a fill; exits are still copied; a new trade date resets it.
#[test]
fn the_consistency_ceiling_pauses_entries_but_not_exits() {
    let p = FollowerPolicy {
        consistency_ceiling: Some(Ceiling {
            pct: 10,
            of: CeilingBase::ProfitTarget,
            on_reach: OnReach::Pause,
        }),
        ..Default::default()
    };
    let mut r = Rig::new(with_policy("f", p));
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("f", nq()), 1);
    // NQ +10 points: $200 open on f: 6.67 % (warning band from 7 %: not yet).
    r.both(21_010.0);
    let s = r.engine.status("Copy", &id("f")).unwrap();
    assert_eq!((s.paused, s.warning), (None, None));
    // +14: $280 = 9.33 %: warning band.
    r.both(21_014.0);
    let s = r.engine.status("Copy", &id("f")).unwrap();
    assert!(s.paused.is_none());
    assert!(s.warning.unwrap().contains("pauses at 10 %"));
    // +15.5: $310 ≥ $300: paused on the mark.
    r.both(21_015.5);
    let s = r.engine.status("Copy", &id("f")).unwrap();
    assert_eq!(
        s.paused.as_deref(),
        Some("Paused: consistency ceiling (10 % of target today)")
    );
    // A new leader entry reaches g only.
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (1, 2));
    assert!(r.records.iter().any(|x| {
        x.follower == id("f")
            && x.result == CopyResult::Refused
            && x.reason
                .as_deref()
                .is_some_and(|m| m.contains("consistency ceiling"))
    }));
    // The exit still follows: f closes what it holds, never stranded.
    r.leader_market(Side::Sell, 2);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 0));
    // The next trade date: copying again.
    r.next_day();
    r.both(21_015.5);
    assert_eq!(r.engine.status("Copy", &id("f")).unwrap().paused, None);
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("f", nq()), 1);
}

/// A person's pause over a ceiling pause: `paused` names the person's pause, and
/// `ceiling_paused` still says the ceiling holds entries (what "Resume…" asks about).
#[test]
fn a_ceiling_pause_shows_under_a_persons_pause() {
    use lines_trading::group::CopySettings;
    let p = FollowerPolicy {
        consistency_ceiling: Some(Ceiling {
            pct: 10,
            of: CeilingBase::ProfitTarget,
            on_reach: OnReach::Pause,
        }),
        ..Default::default()
    };
    let mut r = Rig::new(with_policy("f", p));
    r.leader_market(Side::Buy, 1);
    assert!(!r.status("f").ceiling_paused);
    r.both(21_015.5);
    assert!(r.status("f").ceiling_paused);
    let mut s = CopySettings::of(&r.core.groups()[0]);
    s.paused_followers.insert(id("f"));
    r.core.submit(
        r.now(),
        Source::Palette,
        Instant::now(),
        Command::SetCopy {
            group: "Copy".into(),
            settings: s,
        },
    );
    r.pump();
    let st = r.status("f");
    assert_eq!(
        st.paused.as_deref(),
        Some(lines_trading::copier::PAUSED_FOLLOWER)
    );
    assert!(st.ceiling_paused);
    assert!(!r.status("g").ceiling_paused);
    // The person's pause lifted: the ceiling's own words again, still paused.
    let mut s = CopySettings::of(&r.core.groups()[0]);
    s.paused_followers.clear();
    r.core.submit(
        r.now(),
        Source::Palette,
        Instant::now(),
        Command::SetCopy {
            group: "Copy".into(),
            settings: s,
        },
    );
    r.pump();
    let st = r.status("f");
    assert!(st.ceiling_paused);
    assert!(
        st.paused
            .as_deref()
            .is_some_and(|p| p.starts_with("Paused: consistency ceiling"))
    );
}

/// "Resume copying" lifts the pause for the rest of the day; PauseAndFlatten flattens the
/// follower as `Source::Copier`.
#[test]
fn resume_and_pause_and_flatten() {
    let p = FollowerPolicy {
        consistency_ceiling: Some(Ceiling {
            pct: 10,
            of: CeilingBase::ProfitTarget,
            on_reach: OnReach::PauseAndFlatten,
        }),
        ..Default::default()
    };
    let mut r = Rig::new(with_policy("f", p));
    r.leader_market(Side::Buy, 1);
    r.both(21_016.0);
    r.wait();
    assert!(
        r.log
            .iter()
            .any(|a| a.follower == id("f") && a.kind == ActionKind::Flatten)
    );
    assert_eq!(r.pos("f", nq()), 0, "flattened");
    assert_eq!(r.pos("l", nq()), 1, "the leader is untouched");
    r.engine.resume("Copy", &id("f"), r.date).unwrap();
    assert_eq!(r.engine.status("Copy", &id("f")).unwrap().paused, None);
    // Resumed: still over the ceiling on the next mark, but not paused again today.
    r.both(21_016.0);
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("f", nq()), 2, "owes the whole position again");
}

/// Drawdown tiers: the follower's copies shrink as its cushion narrows. A step down never
/// trims an open copy (adds wait until flat); a new open is at the new tier; a step up only
/// comes with the next trade date.
#[test]
fn drawdown_tiers_step_down_without_trimming_and_up_next_day() {
    let p = FollowerPolicy {
        buffer_tiers: Tier::defaults(),
        ..Default::default()
    };
    let mut r = Rig::new(with_policy("f", p));
    r.both(21_000.0);
    assert_eq!(
        r.engine.status("Copy", &id("f")).unwrap().size,
        Some(MemberSize::ONE)
    );
    r.leader_market(Side::Buy, 4);
    assert_eq!(r.pos("f", nq()), 4);
    // NQ −15: f loses $1,200 (4 × 15 × $20): cushion 800 of 2,000 = 40 % → 1/4 at once.
    r.both(20_985.0);
    let s = r.engine.status("Copy", &id("f")).unwrap();
    assert_eq!(s.size, Some(MemberSize { num: 1, den: 4 }));
    assert_eq!(r.pos("f", nq()), 4, "never trimmed");
    // An add waits (the open copies are 1/1); the exit follows in full.
    r.leader_market(Side::Buy, 4);
    assert_eq!(r.pos("f", nq()), 4);
    assert!(
        r.engine
            .status("Copy", &id("f"))
            .unwrap()
            .last_failure
            .unwrap()
            .starts_with("Adds wait")
    );
    r.leader_market(Side::Sell, 8);
    assert_eq!(r.pos("f", nq()), 0);
    // A new position opens at the tier in force: 4 × 1/4 = 1.
    r.leader_market(Side::Buy, 4);
    assert_eq!(r.pos("f", nq()), 1);
    // A bounce the same day (+$2,300 open on f's one contract: the cushion is back to 100 %)
    // doesn't step up.
    r.both(21_100.0);
    assert_eq!(
        r.engine.status("Copy", &id("f")).unwrap().size,
        Some(MemberSize { num: 1, den: 4 })
    );
    r.leader_market(Side::Sell, 4);
    assert_eq!(r.pos("f", nq()), 0);
    // The next trade date does.
    r.next_day();
    r.both(21_100.0);
    assert_eq!(
        r.engine.status("Copy", &id("f")).unwrap().size,
        Some(MemberSize::ONE)
    );
}

/// Working-orders mode mirrors a leader's limit (mapped to micros), its move and its cancel;
/// a mirrored order that fills on both sides sends no market copy on top.
#[test]
fn working_orders_mode_mirrors_place_modify_cancel() {
    let mut g = copy_group(&[]);
    g.members = vec![id("l"), id("f")];
    g.copy = Some(CopyMode::WorkingOrders);
    g.maps.insert(
        id("f"),
        ContractMap([("NQ".to_owned(), "MNQ".to_owned())].into()),
    );
    let mut r = Rig::new(g);
    let lo = r.leader(
        Side::Buy,
        1,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    r.wait();
    let mirror = r.log.iter().find_map(|a| match &a.kind {
        ActionKind::Place(s) => Some(s.clone()),
        _ => None,
    });
    let mirror = mirror.expect("mirrored");
    assert_eq!(
        (mirror.contract, mirror.qty, mirror.kind),
        (
            mnq(),
            Qty(10),
            OrderKind::Limit {
                price: px(20_990.0)
            }
        )
    );
    // The leader moves it: the mirror moves.
    r.core.submit(
        r.now(),
        Source::Dom,
        Instant::now(),
        Command::ModifyOrder {
            account: id("l"),
            order: lo,
            qty: None,
            price: Some(px(20_995.0)),
            move_bracket: false,
        },
    );
    r.pump();
    r.wait();
    assert!(r.log.iter().any(|a| matches!(
        a.kind,
        ActionKind::Modify { price: Some(p), qty: None, .. } if p == px(20_995.0)
    )));
    // The leader cancels: the mirror is canceled.
    r.core.submit(
        r.now(),
        Source::Dom,
        Instant::now(),
        Command::CancelOrder {
            account: id("l"),
            order: lo,
        },
    );
    r.pump();
    r.wait();
    assert!(
        r.log
            .iter()
            .any(|a| matches!(a.kind, ActionKind::Cancel { .. }))
    );
    assert_eq!(r.core.open_orders(&id("f")).count(), 0);
    // A new limit, and the market trades through it on both contracts.
    r.leader(
        Side::Buy,
        1,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    r.wait();
    r.both(20_989.0);
    r.wait();
    assert_eq!((r.pos("l", nq()), r.pos("f", mnq())), (1, 10));
    let places = r.places_for("f");
    assert_eq!(places.len(), 2, "two mirrors, no market copy: {places:?}");
}

/// The same inputs copy the same way: actions and records are identical across two runs.
#[test]
fn the_engine_is_deterministic() {
    let run = || {
        let mut g = copy_group(&[("f", MemberSize { num: 1, den: 2 })]);
        g.throttle.insert(
            id("g"),
            FollowerPolicy {
                buffer_tiers: Tier::defaults(),
                ..Default::default()
            },
        );
        let mut r = Rig::new(g);
        for (side, q, px_) in [
            (Side::Buy, 1, 21_000.0),
            (Side::Buy, 3, 20_990.0),
            (Side::Sell, 2, 20_970.0),
            (Side::Sell, 2, 21_010.0),
        ] {
            r.both(px_);
            r.leader_market(side, q);
        }
        (r.log, r.records)
    };
    let (a, b) = (run(), run());
    assert!(!a.0.is_empty());
    assert_eq!(a, b);
}

// ---- the copier gate -----------------------------------------------------------------------

/// A venue broker that accepts every request silently.
struct Venue;

/// A venue that calls itself "paper" but isn't a simulation: still a venue to the gate.
struct NamedPaper;

impl Broker for NamedPaper {
    fn name(&self) -> &str {
        "paper"
    }
    fn capabilities(&self) -> BrokerCaps {
        Venue.capabilities()
    }
    fn request(&mut self, _now: UtcMillis, _req: BrokerRequest) {}
    fn market(&mut self, _now: UtcMillis, _c: ContractKey, _i: &MarketInput) {}
    fn poll(&mut self, _now: UtcMillis, _out: &mut Vec<BrokerEvent>) {}
    fn next_wake(&self) -> Option<UtcMillis> {
        None
    }
    fn snapshot(&self) -> BrokerSnapshot {
        BrokerSnapshot::default()
    }
}

impl Broker for Venue {
    fn name(&self) -> &str {
        "venue"
    }
    fn capabilities(&self) -> BrokerCaps {
        BrokerCaps {
            market_orders: true,
            stop_orders: true,
            modify: true,
            server_brackets: true,
            oco: true,
            fractional_qty: false,
            external_fills: false,
        }
    }
    fn request(&mut self, _now: UtcMillis, _req: BrokerRequest) {}
    fn market(&mut self, _now: UtcMillis, _c: ContractKey, _i: &MarketInput) {}
    fn poll(&mut self, _now: UtcMillis, _out: &mut Vec<BrokerEvent>) {}
    fn next_wake(&self) -> Option<UtcMillis> {
        None
    }
    fn snapshot(&self) -> BrokerSnapshot {
        BrokerSnapshot::default()
    }
}

fn result(
    core: &mut TradingCore,
    source: Source,
    c: Command,
) -> Result<Vec<OrderId>, lines_trading::Reject> {
    let t = UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap();
    let cid = core.submit(t, source, Instant::now(), c);
    core.drain()
        .into_iter()
        .find_map(|e| match e {
            Event::Command { id, result, .. } if id == cid => Some(result),
            _ => None,
        })
        .expect("a result")
}

fn place(account: &str) -> Command {
    Command::PlaceOrder(OrderSpec {
        account: id(account),
        contract: nq(),
        side: Side::Buy,
        qty: Qty(1),
        kind: OrderKind::Limit {
            price: px(21_000.0),
        },
    })
}

/// Paper followers are always allowed; a simulated venue follower needs the Sim switch; a
/// live one (or one whose venue doesn't say) needs the live gate and its own confirmation.
/// The copier's own Flatten is held too; a person's never is.
#[test]
fn the_copier_gate_holds_venue_followers() {
    let copier = Source::Copier(CopyGroupId(1));
    // Paper.
    let mut b = PaperBroker::new(PaperConfig::default());
    b.open_account(id("p"), Money::whole(50_000));
    let mut paper = TradingCore::new(Box::new(b));
    paper.add_account(AccountConfig::paper("p", 50_000), None);
    assert!(result(&mut paper, copier, place("p")).is_ok());

    let denied = |r: Result<Vec<OrderId>, lines_trading::Reject>| {
        r.expect_err("denied").code == RejectCode::Copier
    };
    // A venue named "paper" isn't paper: live, off.
    let mut named = TradingCore::new(Box::new(NamedPaper));
    named.add_account(AccountConfig::paper("n", 50_000), None);
    assert_eq!(
        named.copier_follower_kind(&id("n")),
        lines_trading::FollowerKind::Live
    );
    assert!(denied(result(&mut named, copier, place("n"))));

    let mut core = TradingCore::new(Box::new(Venue));
    core.add_account(AccountConfig::paper("v", 50_000), None);
    // Unknown kind: live, off.
    assert!(denied(result(&mut core, copier, place("v"))));
    assert!(denied(result(
        &mut core,
        copier,
        Command::Flatten {
            account: id("v"),
            contract: None
        }
    )));
    // A person's Flatten and Cancel all are never gated.
    assert!(
        result(
            &mut core,
            Source::Dom,
            Command::Flatten {
                account: id("v"),
                contract: None
            }
        )
        .is_ok()
    );
    assert!(
        result(
            &mut core,
            Source::Palette,
            Command::CancelAll {
                account: id("v"),
                contract: None
            }
        )
        .is_ok()
    );
    // Simulated: needs the Sim switch.
    core.set_account_kind(id("v"), AccountKind::Simulated);
    assert!(denied(result(&mut core, copier, place("v"))));
    core.set_copier_permissions(CopierPermissions {
        sim: true,
        ..Default::default()
    });
    assert!(result(&mut core, copier, place("v")).is_ok());
    // Live: the gate, then the follower's own confirmation.
    core.set_account_kind(id("v"), AccountKind::Live);
    assert!(denied(result(&mut core, copier, place("v"))));
    core.set_copier_permissions(CopierPermissions {
        sim: true,
        live: true,
        live_followers: BTreeSet::new(),
    });
    let e = result(&mut core, copier, place("v")).unwrap_err();
    assert!(e.message.contains("isn't confirmed"), "{}", e.message);
    core.set_copier_permissions(CopierPermissions {
        sim: true,
        live: true,
        live_followers: [id("v")].into(),
    });
    assert!(result(&mut core, copier, place("v")).is_ok());
}

/// The copier sends order actions on one account only: never brackets, reverses, group or
/// account commands, or controls (not even StopAgent).
#[test]
fn the_copier_never_sends_other_commands() {
    let copier = Source::Copier(CopyGroupId(1));
    let mut b = PaperBroker::new(PaperConfig::default());
    b.open_account(id("p"), Money::whole(50_000));
    let mut core = TradingCore::new(Box::new(b));
    core.add_account(AccountConfig::paper("p", 50_000), None);
    for c in [
        Command::Reverse {
            account: id("p"),
            contract: nq(),
            take_profit: None,
            stop_loss: None,
        },
        Command::CreateGroup {
            name: "x".into(),
            members: vec![id("p")],
        },
        Command::StopAgent {
            id: None,
            flatten: true,
        },
        Command::PlaceBracket(lines_trading::BracketSpec {
            entry: match place("p") {
                Command::PlaceOrder(s) => s,
                _ => unreachable!(),
            },
            take_profit: None,
            stop_loss: None,
        }),
    ] {
        let e = result(&mut core, copier, c).unwrap_err();
        assert_eq!(e.code, RejectCode::Copier);
    }
}

// ---- review round: throttles, locks, Match leader, mirrors --------------------------------

fn ceiling(pct: u8, on_reach: OnReach) -> FollowerPolicy {
    FollowerPolicy {
        consistency_ceiling: Some(Ceiling {
            pct,
            of: CeilingBase::ProfitTarget,
            on_reach,
        }),
        ..Default::default()
    }
}

/// A ceiling-only follower whose account event hasn't come yet can't be judged: its entries
/// wait (fail closed) while another follower copies. An account event that came before its
/// group is judged as soon as the group arrives.
#[test]
fn a_ceiling_not_judged_yet_fails_closed() {
    let mut r = Rig::new(with_policy("f", ceiling(10, OnReach::Pause)));
    // A fresh engine: the groups, but no account events yet.
    r.engine = CopierEngine::new(1);
    let groups = r.core.groups().to_vec();
    r.engine.set_groups(&groups);
    r.pump();
    assert_eq!(
        r.status("f").paused.as_deref(),
        Some("Paused: today's P&L isn't known yet")
    );
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 1));
    assert!(r.records.iter().any(|x| {
        x.follower == id("f")
            && x.result == CopyResult::Refused
            && x.reason.as_deref() == Some("Paused: today's P&L isn't known yet")
    }));

    // Account events first, then the groups: judged at once.
    let mut r = Rig::new(with_policy("f", ceiling(10, OnReach::Pause)));
    r.engine = CopierEngine::new(1);
    r.engine.tick(r.now(), r.date);
    for a in ["f", "g"] {
        r.submit(Command::SetMaxOrderQty {
            account: id(a),
            max: None,
        });
    }
    r.pump();
    let groups = r.core.groups().to_vec();
    r.engine.set_groups(&groups);
    assert_eq!(r.status("f").paused, None);
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("f", nq()), 1);
}

/// A ceiling on an account without prop rules pauses it as soon as its account event is seen.
#[test]
fn a_ceiling_without_prop_rules_pauses_at_once() {
    let mut g = copy_group(&[]);
    // The leader is g; l (no prop rules) follows with a ceiling.
    g.leader = Some(id("g"));
    g.throttle
        .insert(id("l"), ceiling(10, OnReach::PauseAndFlatten));
    let r = Rig::new(g);
    let s = r.engine.status("Copy", &id("l")).unwrap();
    assert!(s.paused.as_deref().unwrap().contains("prop rules"), "{s:?}");
}

/// Switching a paused ceiling off lifts its pause and warning at once; a new trade date ends
/// yesterday's warning even before a new account event.
#[test]
fn a_ceiling_switched_off_or_rolled_over_lets_go() {
    let mut r = Rig::new(with_policy("f", ceiling(10, OnReach::Pause)));
    r.leader_market(Side::Buy, 1);
    r.both(21_016.0);
    assert!(r.status("f").paused.is_some());
    // Off.
    r.core.restore_groups(vec![copy_group(&[])]);
    let groups = r.core.groups().to_vec();
    r.engine.set_groups(&groups);
    let s = r.status("f");
    assert_eq!((s.paused, s.warning), (None, None));
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("f", nq()), 2, "entries copy again");

    // A warning yesterday is gone today.
    let mut r = Rig::new(with_policy("f", ceiling(10, OnReach::Pause)));
    r.leader_market(Side::Buy, 1);
    r.both(21_014.0);
    assert!(r.status("f").warning.is_some());
    r.next_day();
    r.pump();
    assert_eq!(r.status("f").warning, None);
}

/// A copy that ends without filling (canceled here) lets go of its contract's size lock.
#[test]
fn an_unfilled_copy_releases_its_lock() {
    let mut g = copy_group(&[]);
    g.members = vec![id("l"), id("f")];
    g.copy = Some(CopyMode::WorkingOrders);
    let mut r = Rig::new(g);
    let lo = r.leader(
        Side::Buy,
        1,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    r.wait();
    assert_eq!(
        r.engine.locked_size("Copy", &id("f"), nq()),
        Some(MemberSize::ONE)
    );
    r.submit(Command::CancelOrder {
        account: id("l"),
        order: lo,
    });
    r.pump();
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 0);
    assert_eq!(r.engine.locked_size("Copy", &id("f"), nq()), None);
}

/// Match leader twice before the first fills is refused (it would double the position), and a
/// trim to a lower drawdown tier re-locks the copies at that tier's size.
#[test]
fn match_leader_waits_for_its_orders_and_relocks_a_trim() {
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 2);
    r.submit(Command::PlaceOrder(OrderSpec {
        account: id("f"),
        contract: nq(),
        side: Side::Sell,
        qty: Qty(1),
        kind: OrderKind::Market,
    }));
    r.pump();
    r.wait();
    assert_eq!(r.pos("f", nq()), 1);
    r.engine.match_leader("Copy", &id("f"), nq()).unwrap();
    let e = r.engine.match_leader("Copy", &id("f"), nq()).unwrap_err();
    assert_eq!(e.message, "copy orders are still working on this contract");
    r.pump();
    r.wait();
    assert_eq!(r.pos("f", nq()), 2, "matched once");

    // Tiers: 4 open at 1/1, then the cushion falls to 1/4.
    let p = FollowerPolicy {
        buffer_tiers: Tier::defaults(),
        ..Default::default()
    };
    let mut r = Rig::new(with_policy("f", p));
    r.both(21_000.0);
    r.leader_market(Side::Buy, 4);
    r.both(20_985.0);
    assert_eq!(r.status("f").size, Some(MemberSize { num: 1, den: 4 }));
    assert_eq!(
        r.engine.locked_size("Copy", &id("f"), nq()),
        Some(MemberSize::ONE)
    );
    r.engine.match_leader("Copy", &id("f"), nq()).unwrap();
    r.pump();
    r.wait();
    assert_eq!(r.pos("f", nq()), 1, "trimmed to 4 × 1/4");
    assert_eq!(
        r.engine.locked_size("Copy", &id("f"), nq()),
        Some(MemberSize { num: 1, den: 4 })
    );
    assert_eq!(
        r.engine.drift("Copy", &id("f"), nq()).unwrap().drift,
        Drift::Exact(0)
    );
}

fn working_group() -> AccountGroup {
    let mut g = copy_group(&[]);
    g.members = vec![id("l"), id("f")];
    g.copy = Some(CopyMode::WorkingOrders);
    g
}

/// A group change that leaves a mirror unfollowable (renamed, switched to fills, the follower
/// removed, the leader cleared) cancels it: it is never left working unlinked, to fill into a
/// position the leader never had.
#[test]
fn a_group_change_cancels_the_mirrors_it_leaves() {
    let changes: [Change; 6] = [
        ("renamed", |g| g.name = "Copy 2".into()),
        ("fills", |g| g.copy = Some(CopyMode::Fills)),
        ("removed", |g| g.members = vec![id("l"), id("g")]),
        ("no leader", |g| g.leader = None),
        ("another leader", |g| {
            g.members = vec![id("l"), id("f"), id("g")];
            g.leader = Some(id("g"));
        }),
        ("mapped to another contract", |g| {
            g.maps.insert(
                id("f"),
                ContractMap([("NQ".to_owned(), "MNQ".to_owned())].into()),
            );
        }),
    ];
    for (what, change) in changes {
        let mut r = Rig::new(working_group());
        r.leader(
            Side::Buy,
            1,
            OrderKind::Limit {
                price: px(20_990.0),
            },
        );
        r.wait();
        assert_eq!(r.core.open_orders(&id("f")).count(), 1, "{what}: mirrored");
        let mut g = working_group();
        change(&mut g);
        r.engine.set_groups(&[g]);
        r.pump();
        r.wait();
        assert!(
            !r.core.open_orders(&id("f")).any(|o| o.contract == nq()),
            "{what}: canceled"
        );
    }
    // Deleted.
    let mut r = Rig::new(working_group());
    r.leader(
        Side::Buy,
        1,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 1);
    r.engine.set_groups(&[]);
    r.pump();
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 0, "deleted: canceled");
}

/// The leader cancels while the mirror's place is unanswered, then the group changes in a way
/// that keeps the mirror (another follower paused): it is still canceled at its answer.
#[test]
fn a_group_change_keeps_a_waiting_cancel() {
    let mut r = Rig::new(working_group());
    r.submit(Command::PlaceOrder(OrderSpec {
        account: id("l"),
        contract: nq(),
        side: Side::Buy,
        qty: Qty(1),
        kind: OrderKind::Limit {
            price: px(20_990.0),
        },
    }));
    r.feed();
    for a in r.engine.take_actions() {
        let cid = r
            .core
            .submit(r.now(), a.source(), Instant::now(), a.command());
        r.engine.sent(a.origin, cid);
    }
    let lo = r.core.open_orders(&id("l")).next().unwrap().id;
    let mut o = leader_filled(&r, lo);
    if let Event::Order(o) = &mut o {
        o.filled = Qty(0);
        o.state = OrderState::Cancelled;
    }
    let (now, date) = (r.now(), r.date);
    r.engine.on_event(now, date, &o);
    let mut g = working_group();
    g.sizing.insert(id("f"), MemberSize { num: 2, den: 1 });
    r.engine.set_groups(&[g]);
    r.submit(Command::CancelOrder {
        account: id("l"),
        order: lo,
    });
    r.pump();
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 0);
}

/// Two changes in a row send one cancel for a mirror, not one each.
#[test]
fn a_second_group_change_sends_no_second_cancel() {
    let mut r = Rig::new(working_group());
    r.leader(
        Side::Buy,
        1,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    r.wait();
    let mut g = working_group();
    g.copy = Some(CopyMode::Fills);
    r.engine.set_groups(&[g.clone()]);
    let cancels = r.engine.take_actions().len();
    assert!(cancels > 0);
    r.engine.set_groups(&[g]);
    assert!(r.engine.take_actions().is_empty());
}

/// The leader's order as it stood, now filled (a venue leader fills on a touch, the paper
/// mirror still rests).
fn leader_filled(r: &Rig, lo: OrderId) -> Event {
    let mut o = r
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Order(o) if o.id == lo => Some(o.clone()),
            _ => None,
        })
        .expect("the leader's order");
    o.filled = o.qty;
    o.state = OrderState::Filled;
    Event::Order(o)
}

type Change = (&'static str, fn(&mut AccountGroup));

/// Changes a mirror can't be followed through.
fn mirror_ending_changes() -> [Change; 5] {
    [
        ("fills", |g| g.copy = Some(CopyMode::Fills)),
        ("another leader", |g| {
            g.members = vec![id("l"), id("f"), id("g")];
            g.leader = Some(id("g"));
        }),
        ("renamed", |g| g.name = "Copy 2".into()),
        ("removed", |g| g.members = vec![id("l"), id("g")]),
        ("mapped to another contract", |g| {
            g.maps.insert(
                id("f"),
                ContractMap([("NQ".to_owned(), "MNQ".to_owned())].into()),
            );
        }),
    ]
}

/// A mirror still resting after its leader order filled has no link: the same changes cancel it
/// as well, placed or not answered yet, and before the leader's position is known.
#[test]
fn a_group_change_cancels_a_filled_leaders_mirror() {
    for (what, change) in mirror_ending_changes() {
        for answered in [true, false] {
            let mut r = Rig::new(working_group());
            let limit = OrderKind::Limit {
                price: px(20_990.0),
            };
            let lo = if answered {
                let lo = r.leader(Side::Buy, 1, limit);
                r.wait();
                lo
            } else {
                r.submit(Command::PlaceOrder(OrderSpec {
                    account: id("l"),
                    contract: nq(),
                    side: Side::Buy,
                    qty: Qty(1),
                    kind: limit,
                }));
                r.feed();
                for a in r.engine.take_actions() {
                    let cid = r
                        .core
                        .submit(r.now(), a.source(), Instant::now(), a.command());
                    r.engine.sent(a.origin, cid);
                }
                r.core.open_orders(&id("l")).next().unwrap().id
            };
            let (now, date) = (r.now(), r.date);
            let filled = leader_filled(&r, lo);
            r.engine.on_event(now, date, &filled);
            let mut g = working_group();
            change(&mut g);
            r.engine.set_groups(&[g]);
            r.pump();
            r.wait();
            // The first mirror (a renamed group may mirror the leader's order again).
            let last = |order: OrderId| {
                r.events.iter().rev().find_map(|e| match e {
                    Event::Order(o) if o.id == order => Some(o.state.clone()),
                    _ => None,
                })
            };
            let mirror = r
                .events
                .iter()
                .filter_map(|e| match e {
                    Event::Order(o) if o.account == id("f") => Some(o.id),
                    _ => None,
                })
                .min()
                .expect("mirrored");
            assert_eq!(
                last(mirror),
                Some(OrderState::Cancelled),
                "{what}, answered {answered}"
            );
        }
    }
}

/// The same while the mirror's place is still unanswered: it is canceled when its answer
/// names the order.
#[test]
fn a_group_change_cancels_an_unanswered_mirror() {
    let mut r = Rig::new(working_group());
    r.submit(Command::PlaceOrder(OrderSpec {
        account: id("l"),
        contract: nq(),
        side: Side::Buy,
        qty: Qty(1),
        kind: OrderKind::Limit {
            price: px(20_990.0),
        },
    }));
    r.feed();
    let actions = r.engine.take_actions();
    assert_eq!(actions.len(), 1, "the mirror's place");
    for a in &actions {
        let cid = r
            .core
            .submit(r.now(), a.source(), Instant::now(), a.command());
        r.engine.sent(a.origin, cid);
    }
    let mut g = working_group();
    g.copy = Some(CopyMode::Fills);
    r.engine.set_groups(&[g]);
    r.pump();
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 0);
}

/// A leader's order grown while the follower's entries are paused: the mirror can't follow,
/// so it is canceled and the refusal recorded. The pause here comes from a saved ceiling of
/// 0 % (a hand-edited file), which can't be judged.
#[test]
fn a_mirror_isnt_grown_while_paused() {
    let mut r = Rig::new(working_group());
    let lo = r.leader(
        Side::Buy,
        1,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 1);
    let mut g = working_group();
    g.throttle
        .insert(id("f"), ceiling(0, OnReach::PauseAndFlatten));
    r.core.restore_groups(vec![g]);
    let groups = r.core.groups().to_vec();
    r.engine.set_groups(&groups);
    assert!(r.status("f").paused.unwrap().contains("1 to 100"));
    assert!(
        !r.log.iter().any(|a| a.kind == ActionKind::Flatten),
        "an unjudged ceiling never flattens"
    );
    r.modify(lo, Some(3), None);
    r.pump();
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 0, "canceled");
    assert!(
        !r.log
            .iter()
            .any(|a| matches!(a.kind, ActionKind::Modify { .. }))
    );
    assert!(r.records.iter().any(|x| {
        x.result == CopyResult::Refused
            && x.reason.as_deref().is_some_and(|m| m.contains("1 to 100"))
    }));
}

/// A move the follower's core refuses cancels the mirror and unlinks it, so a later leader
/// fill sends only what it owes (no phantom copy of the leader's still-working order).
#[test]
fn a_refused_mirror_move_cancels_the_mirror() {
    let mut r = Rig::new(working_group());
    r.submit(Command::SetMaxOrderQty {
        account: id("f"),
        max: Some(2),
    });
    r.pump();
    let lo = r.leader(
        Side::Buy,
        1,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 1);
    r.modify(lo, Some(5), None);
    r.pump();
    r.wait();
    assert!(
        r.log.iter().any(|a| matches!(
            a.kind,
            ActionKind::Modify {
                qty: Some(Qty(5)),
                ..
            }
        )),
        "the move was sent"
    );
    assert!(
        r.records.iter().any(|x| x.result == CopyResult::Refused),
        "and refused"
    );
    assert_eq!(
        r.core.open_orders(&id("f")).count(),
        0,
        "the mirror is canceled"
    );
    // The leader's 5-lot still works; its 1-lot market fill copies 1.
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("l", nq()), r.pos("f", nq())), (1, 1));
}

/// Two moves while the mirror's place is unanswered both reach it (price, then size).
#[test]
fn moves_before_the_mirror_is_known_add_up() {
    let mut r = Rig::new(working_group());
    let cid = r.core.submit(
        r.now(),
        Source::Dom,
        Instant::now(),
        Command::PlaceOrder(OrderSpec {
            account: id("l"),
            contract: nq(),
            side: Side::Buy,
            qty: Qty(1),
            kind: OrderKind::Limit {
                price: px(20_990.0),
            },
        }),
    );
    r.feed();
    let lo = r
        .events
        .iter()
        .find_map(|e| match e {
            Event::Command {
                id, result: Ok(o), ..
            } if *id == cid => Some(o[0]),
            _ => None,
        })
        .unwrap();
    r.modify(lo, None, Some(20_995.0));
    r.t += LAT + 1;
    r.core.tick(r.now());
    r.feed();
    r.modify(lo, Some(2), None);
    r.t += LAT + 1;
    r.core.tick(r.now());
    r.feed();
    assert!(
        !r.log.iter().any(|a| a.follower == id("f")),
        "the mirror's place is still unsent"
    );
    r.pump();
    r.wait();
    let moves: Vec<_> = r
        .log
        .iter()
        .filter_map(|a| match a.kind {
            ActionKind::Modify { qty, price, .. } => Some((qty, price)),
            _ => None,
        })
        .collect();
    assert_eq!(moves, vec![(Some(Qty(2)), Some(px(20_995.0)))]);
    let o = r.core.open_orders(&id("f")).next().unwrap().clone();
    assert_eq!(
        (o.qty, o.kind),
        (
            Qty(2),
            OrderKind::Limit {
                price: px(20_995.0)
            }
        )
    );
}

/// An overnight winning runner carries open P&L into the new trade date, so entries wait until
/// a new-day account event judges today's P&L (while closing copies still go through).
#[test]
fn an_overnight_runner_waits_for_todays_account_event() {
    let mut r = Rig::new(with_policy("f", ceiling(10, OnReach::Pause)));
    r.leader_market(Side::Buy, 1);
    r.both(21_016.0);
    assert!(
        r.status("f")
            .paused
            .as_deref()
            .unwrap()
            .contains("consistency ceiling")
    );
    // Roll into day 2 before any day-2 account event for f.
    r.next_day();
    r.engine.tick(r.now(), r.date);
    assert_eq!(
        r.status("f").paused.as_deref(),
        Some("Paused: today's P&L isn't known yet")
    );
    // A leader add before f's day-2 account event is held back on f, while g copies.
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (1, 2));
    // Once a day-2 mark publishes f's account event, the open +$320 runner pauses day 2 at once.
    r.both(21_016.0);
    assert_eq!(
        r.status("f").paused.as_deref(),
        Some("Paused: consistency ceiling (10 % of target today)")
    );
    // Exits still copy even while paused.
    r.leader_market(Side::Sell, 2);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 0));
}

/// Editing a group's policy on a new trade date before any new-day account event still fails
/// closed on malformed or unjudgable ceilings and zero base ratios.
#[test]
fn a_day_two_policy_edit_before_any_account_event_fails_closed() {
    let mut r = Rig::new(copy_group(&[]));
    r.next_day();
    r.engine.tick(r.now(), r.date);
    // 0 % ceiling edited on day 2 with only day 1's cached account view.
    let mut g = copy_group(&[]);
    g.throttle
        .insert(id("f"), ceiling(0, OnReach::PauseAndFlatten));
    r.core.restore_groups(vec![g]);
    let groups = r.core.groups().to_vec();
    r.engine.set_groups(&groups);
    assert!(
        r.status("f")
            .paused
            .as_deref()
            .unwrap()
            .contains("1 to 100")
    );
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 1));

    // A zero base ratio without buffer tiers also reports paused and no usable size.
    let mut g = copy_group(&[("f", MemberSize { num: 0, den: 1 })]);
    g.members = vec![id("l"), id("f")];
    r.engine.set_groups(&[g]);
    let s = r.status("f");
    assert_eq!(s.size, None);
    assert!(s.paused.as_deref().unwrap().contains("can't be used"));
}

/// Two opposite-side working mirrors of equal quantity net to zero signed working qty, yet
/// both are still live copies so settle() must keep the contract's size lock.
#[test]
fn opposite_working_mirrors_keep_their_size_lock() {
    let mut g = working_group();
    g.throttle.insert(
        id("f"),
        FollowerPolicy {
            buffer_tiers: Tier::defaults(),
            ..Default::default()
        },
    );
    let mut r = Rig::new(g);
    let buy = r.leader(
        Side::Buy,
        4,
        OrderKind::Limit {
            price: px(20_990.0),
        },
    );
    let sell = r.leader(
        Side::Sell,
        4,
        OrderKind::Limit {
            price: px(21_010.0),
        },
    );
    r.wait();
    assert_eq!(r.core.open_orders(&id("f")).count(), 2);
    assert_eq!(
        r.engine.locked_size("Copy", &id("f"), nq()),
        Some(MemberSize::ONE),
        "net-zero opposite working mirrors keep the size lock"
    );
    for order in [buy, sell] {
        r.submit(Command::CancelOrder {
            account: id("l"),
            order,
        });
    }
    r.pump();
    r.wait();
    assert_eq!(r.engine.locked_size("Copy", &id("f"), nq()), None);
}

// ---- copy settings from Settings › Groups (brief B8) ---------------------------------------

/// `SetCopy` replaces a group's copy settings whole, checked against its members and the
/// follower's own prop rules; it answers with `Event::Groups`, so the engine follows at once.
/// A strategy or the copier can't send it.
#[test]
fn set_copy_is_checked_and_reaches_the_engine() {
    use lines_trading::group::CopySettings;
    let mut r = Rig::new(AccountGroup {
        name: "Copy".into(),
        members: vec![id("l"), id("f"), id("g")],
        ..Default::default()
    });
    assert!(
        r.engine.group_id("Copy").is_err(),
        "no leader: not a copy group"
    );
    let send = |r: &mut Rig, source: Source, s: CopySettings| {
        let cid = r.core.submit(
            r.now(),
            source,
            Instant::now(),
            Command::SetCopy {
                group: "copy".into(),
                settings: s,
            },
        );
        r.pump();
        r.events
            .iter()
            .find_map(|e| match e {
                Event::Command { id, result, .. } if *id == cid => Some(result.clone()),
                _ => None,
            })
            .unwrap()
    };
    let mut s = CopySettings {
        leader: Some(id("l")),
        copy: Some(CopyMode::Fills),
        ..Default::default()
    };
    s.sizing.insert(id("f"), MemberSize { num: 1, den: 2 });
    s.maps.insert(
        id("g"),
        ContractMap([("NQ".to_owned(), "MNQ".to_owned())].into()),
    );
    s.throttle.insert(
        id("f"),
        FollowerPolicy {
            buffer_tiers: Tier::defaults(),
            ..Default::default()
        },
    );
    assert!(send(&mut r, Source::Palette, s.clone()).is_ok());
    let g = r.core.groups()[0].clone();
    assert_eq!(g.leader, Some(id("l")));
    assert_eq!(g.size_of(&id("f")), MemberSize { num: 1, den: 2 });
    assert!(
        r.engine.group_id("Copy").is_ok(),
        "the engine follows Event::Groups"
    );

    // Refused whole: a leader that isn't a member, a zero ratio, a map no product allows, a
    // ceiling outside 1 to 100 %, a ceiling for an account with no profit target (the leader
    // here has no prop rules).
    let mut bad = s.clone();
    bad.leader = Some(id("nobody"));
    assert!(send(&mut r, Source::Palette, bad).is_err());
    let mut bad = s.clone();
    bad.sizing.insert(id("g"), MemberSize { num: 0, den: 1 });
    assert!(send(&mut r, Source::Palette, bad).is_err());
    let mut bad = s.clone();
    bad.maps.insert(
        id("f"),
        ContractMap([("NQ".to_owned(), "ZB".to_owned())].into()),
    );
    let e = send(&mut r, Source::Palette, bad).unwrap_err();
    assert!(
        e.message.contains("no mapping from NQ to ZB"),
        "{}",
        e.message
    );
    let ceiling = |pct| FollowerPolicy {
        consistency_ceiling: Some(Ceiling {
            pct,
            of: CeilingBase::ProfitTarget,
            on_reach: OnReach::Pause,
        }),
        ..Default::default()
    };
    let mut bad = s.clone();
    bad.throttle.insert(id("g"), ceiling(0));
    assert!(send(&mut r, Source::Palette, bad).is_err());
    let mut bad = s.clone();
    bad.throttle.insert(id("l"), ceiling(28));
    let e = send(&mut r, Source::Palette, bad).unwrap_err();
    assert!(e.message.contains("profit target"), "{}", e.message);
    assert_eq!(r.core.groups()[0], g, "nothing refused was kept");

    // Never from a strategy or the copier.
    let e = send(
        &mut r,
        Source::Strategy(lines_trading::StrategyId(1)),
        s.clone(),
    )
    .unwrap_err();
    assert_eq!(e.code, RejectCode::Strategy);
    let e = send(&mut r, Source::Copier(CopyGroupId(1)), s.clone()).unwrap_err();
    assert_eq!(e.code, RejectCode::Copier);

    // No leader: back to a plain group, nothing copied.
    let off = CopySettings {
        leader: None,
        ..s.clone()
    };
    assert!(send(&mut r, Source::Palette, off).is_ok());
    assert!(r.engine.group_id("Copy").is_err());
    r.leader_market(Side::Buy, 1);
    assert_eq!(r.pos("g", nq()), 0);
}

/// "Pause copying" (a person's, saved with the group): no follower gets new entries, exits
/// still follow so nothing is stranded; one follower can be paused alone; "Resume copying"
/// lifts it, and Match leader can then close the gap the pause left.
#[test]
fn a_persons_pause_holds_entries_and_lets_exits_through() {
    use lines_trading::group::CopySettings;
    let mut r = Rig::new(copy_group(&[]));
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (1, 1));
    let set = |r: &mut Rig, f: &dyn Fn(&mut CopySettings)| {
        let mut s = CopySettings::of(&r.core.groups()[0]);
        f(&mut s);
        r.core.submit(
            r.now(),
            Source::Palette,
            Instant::now(),
            Command::SetCopy {
                group: "Copy".into(),
                settings: s,
            },
        );
        r.pump();
    };
    // The whole group paused: the leader adds, nobody follows.
    set(&mut r, &|s| s.paused = true);
    assert_eq!(
        r.status("f").paused.as_deref(),
        Some(lines_trading::copier::PAUSED_GROUP)
    );
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (1, 1));
    // Exits still follow: the leader closes, both followers close.
    r.leader_market(Side::Sell, 2);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 0));
    // One follower paused alone: g copies, f doesn't.
    set(&mut r, &|s| {
        s.paused = false;
        s.paused_followers.insert(id("f"));
    });
    assert_eq!(
        r.status("f").paused.as_deref(),
        Some(lines_trading::copier::PAUSED_FOLLOWER)
    );
    assert_eq!(r.status("g").paused, None);
    r.leader_market(Side::Buy, 1);
    assert_eq!((r.pos("f", nq()), r.pos("g", nq())), (0, 1));
    // Match leader won't open while paused.
    assert!(r.engine.match_leader("Copy", &id("f"), nq()).is_err());
    // Resumed: Match leader closes the gap.
    set(&mut r, &|s| s.paused_followers.clear());
    assert_eq!(r.status("f").paused, None);
    r.engine.match_leader("Copy", &id("f"), nq()).unwrap();
    r.pump();
    r.wait();
    assert_eq!(r.pos("f", nq()), 1);
    // A pause names only members: removing f from the group drops its pause.
    set(&mut r, &|s| {
        s.paused_followers.insert(id("f"));
    });
    r.core.submit(
        r.now(),
        Source::Palette,
        Instant::now(),
        Command::SetGroupMembers {
            group: "Copy".into(),
            members: vec![id("l"), id("g")],
        },
    );
    r.pump();
    assert!(r.core.groups()[0].paused_followers.is_empty());
}

/// A policy saved earlier whose follower has no prop rules now (removed since): a person's
/// pause, or another field's edit, is still taken; only a changed policy is judged against
/// the rules.
#[test]
fn a_pause_is_never_refused_over_a_policy_saved_earlier() {
    use lines_trading::group::CopySettings;
    let mut g = AccountGroup {
        name: "Copy".into(),
        members: vec![id("f"), id("l"), id("g")],
        leader: Some(id("f")),
        ..Default::default()
    };
    // `l` has no prop rules: its saved ceiling can no longer be judged.
    g.throttle.insert(
        id("l"),
        FollowerPolicy {
            consistency_ceiling: Some(Ceiling {
                pct: 28,
                of: CeilingBase::ProfitTarget,
                on_reach: OnReach::Pause,
            }),
            ..Default::default()
        },
    );
    let mut r = Rig::new(g);
    let send = |r: &mut Rig, s: CopySettings| {
        let cid = r.core.submit(
            r.now(),
            Source::Palette,
            Instant::now(),
            Command::SetCopy {
                group: "Copy".into(),
                settings: s,
            },
        );
        r.pump();
        r.events
            .iter()
            .find_map(|e| match e {
                Event::Command { id, result, .. } if *id == cid => Some(result.clone()),
                _ => None,
            })
            .unwrap()
    };
    let mut s = CopySettings::of(&r.core.groups()[0]);
    s.paused = true;
    assert!(send(&mut r, s.clone()).is_ok());
    assert!(r.core.groups()[0].paused);
    s.paused_followers.insert(id("g"));
    assert!(send(&mut r, s.clone()).is_ok());
    // Changing that policy needs the rules again.
    s.throttle
        .get_mut(&id("l"))
        .unwrap()
        .consistency_ceiling
        .as_mut()
        .unwrap()
        .pct = 30;
    let e = send(&mut r, s).unwrap_err();
    assert!(e.message.contains("profit target"), "{}", e.message);
    // A follower paused on its own and then removed leaves the group's pauses too, so the
    // group's next whole settings (a resume here) are still taken.
    let cid = r.core.submit(
        r.now(),
        Source::Palette,
        Instant::now(),
        Command::RemovePaperAccount { account: id("g") },
    );
    r.pump();
    assert!(
        r.events
            .iter()
            .any(|e| matches!(e, Event::Command { id, result: Ok(_), .. } if *id == cid))
    );
    let g = &r.core.groups()[0];
    assert!(!g.paused_followers.contains(&id("g")));
    let mut s = CopySettings::of(g);
    s.paused = false;
    assert!(send(&mut r, s).is_ok());
    assert!(!r.core.groups()[0].paused);
}

/// Working-orders mode mirrors to paper followers only for now: a member this core doesn't
/// hold (a venue's) refuses it, as setting the mode or as a new member; Fills mode is taken.
#[test]
fn working_orders_copy_to_paper_followers_only() {
    use lines_trading::group::CopySettings;
    let mut r = Rig::new(AccountGroup {
        name: "Copy".into(),
        members: vec![id("l"), id("f"), id("venue-1")],
        leader: Some(id("l")),
        ..Default::default()
    });
    // A venue's account, as the app lists it to the paper core.
    r.core.set_foreign_accounts([id("venue-1")]);
    let submit = |r: &mut Rig, c: Command| {
        let cid = r.core.submit(r.now(), Source::Palette, Instant::now(), c);
        r.pump();
        r.events
            .iter()
            .find_map(|e| match e {
                Event::Command { id, result, .. } if *id == cid => Some(result.clone()),
                _ => None,
            })
            .unwrap()
    };
    let mut s = CopySettings::of(&r.core.groups()[0]);
    s.copy = Some(CopyMode::WorkingOrders);
    let e = submit(
        &mut r,
        Command::SetCopy {
            group: "Copy".into(),
            settings: s.clone(),
        },
    )
    .unwrap_err();
    assert!(e.message.contains("paper followers only"), "{}", e.message);
    // Without the venue member it is taken; adding one back is then refused.
    assert!(
        submit(
            &mut r,
            Command::SetGroupMembers {
                group: "Copy".into(),
                members: vec![id("l"), id("f")],
            },
        )
        .is_ok()
    );
    assert!(
        submit(
            &mut r,
            Command::SetCopy {
                group: "Copy".into(),
                settings: s,
            },
        )
        .is_ok()
    );
    let e = submit(
        &mut r,
        Command::SetGroupMembers {
            group: "Copy".into(),
            members: vec![id("l"), id("f"), id("venue-1")],
        },
    )
    .unwrap_err();
    assert!(e.message.contains("paper followers only"), "{}", e.message);
}
