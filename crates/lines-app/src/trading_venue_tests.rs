//! A broker extension in observe mode through the app's trading layer (decision 0020):
//! accounts discovered after start, the venue's positions, orders and fills in the cache and
//! journal, and every command on a read-only account refused here, never reaching the broker.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lines_core::{ContractKey, Month, Price, Qty, UtcMillis};
use lines_feed::FeedConfig;
use lines_feed::Source as FeedSource;
use lines_feed::catalog;
use lines_feed::registry::FeedRegistry;
use lines_trading::broker::{BrokerAccount, BrokerPosition};
use lines_trading::extension::{
    AccountKind, AccountSource, BrokerExtension, ExtensionAccount, VenueContract, VenueStatus,
};
use lines_trading::order::Role;
use lines_trading::position::{Lot, Position};
use lines_trading::{
    AccountId, Broker, BrokerCaps, BrokerEvent, BrokerRequest, BrokerSnapshot,
    Command as TradeCommand, MarketInput, Money, Order, OrderId, OrderKind, OrderSpec, OrderState,
    Side, Source,
};

use super::{FlashKind, Trading, TradingSetup};

pub(crate) fn es() -> ContractKey {
    ContractKey::monthly(catalog::ES, 2026, Month::new(12).unwrap())
}

#[derive(Default)]
struct Venue {
    accounts: Vec<ExtensionAccount>,
    snapshot: BrokerSnapshot,
    pending: VecDeque<BrokerEvent>,
    rev: u64,
    /// The venue's own contract definitions (`AccountSource::contracts`).
    contracts: Vec<VenueContract>,
}

struct Shared {
    v: Mutex<Venue>,
    requests: AtomicUsize,
}

struct Accounts(Arc<Shared>);

impl AccountSource for Accounts {
    fn accounts(&self) -> Vec<ExtensionAccount> {
        self.0.v.lock().unwrap().accounts.clone()
    }
    fn revision(&self) -> u64 {
        self.0.v.lock().unwrap().rev
    }
    fn contracts(&self) -> Vec<VenueContract> {
        self.0.v.lock().unwrap().contracts.clone()
    }
    fn status(&self) -> Option<VenueStatus> {
        Some(VenueStatus {
            connected: true,
            detail: "connected".into(),
            last_message: Some(lines_feed::now_utc()),
            warning: None,
        })
    }
}

struct Observing(Arc<Shared>);

impl Broker for Observing {
    fn name(&self) -> &str {
        "observing"
    }
    fn capabilities(&self) -> BrokerCaps {
        BrokerCaps {
            market_orders: false,
            stop_orders: false,
            modify: false,
            server_brackets: false,
            oco: false,
            fractional_qty: false,
            external_fills: true,
        }
    }
    fn request(&mut self, _now: UtcMillis, _req: BrokerRequest) {
        self.0.requests.fetch_add(1, Ordering::SeqCst);
    }
    fn market(&mut self, _now: UtcMillis, _c: ContractKey, _i: &MarketInput) {}
    fn poll(&mut self, _now: UtcMillis, out: &mut Vec<BrokerEvent>) {
        out.extend(self.0.v.lock().unwrap().pending.drain(..));
    }
    fn next_wake(&self) -> Option<UtcMillis> {
        None
    }
    fn snapshot(&self) -> BrokerSnapshot {
        self.0.v.lock().unwrap().snapshot.clone()
    }
}

struct Ext(Arc<Shared>);

impl BrokerExtension for Ext {
    fn name(&self) -> &str {
        "observing"
    }
    fn label(&self) -> &str {
        "Observed venue"
    }
    fn capabilities(&self) -> BrokerCaps {
        Observing(self.0.clone()).capabilities()
    }
    fn accounts(&self) -> Arc<dyn AccountSource> {
        Arc::new(Accounts(self.0.clone()))
    }
    fn open(&self) -> anyhow::Result<Box<dyn Broker>> {
        Ok(Box::new(Observing(self.0.clone())))
    }
}

fn sim_account() -> ExtensionAccount {
    ExtensionAccount {
        id: AccountId::new("venue-sim"),
        label: "Venue sim m1".into(),
        kind: AccountKind::Simulated,
        tradable: Err("Sim: order entry not enabled yet".into()),
    }
}

fn venue_order() -> Order {
    let t = lines_feed::now_utc();
    Order {
        id: OrderId(700_001),
        account: AccountId::new("venue-sim"),
        contract: es(),
        side: Side::Sell,
        qty: Qty(1),
        kind: OrderKind::Limit {
            price: Price(601000),
        },
        state: OrderState::Working,
        filled: Qty(0),
        fill_value: 0,
        role: Role::Single,
        parent: None,
        oco: None,
        triggered: false,
        reduce_only: false,
        overfill: Qty(0),
        created: t,
        updated: t,
    }
}

fn start(shared: &Arc<Shared>) -> Trading {
    start_with(shared, true)
}

/// `marks`: the panes' (replay) feeds reach the venue's core (`venue_marks_always`).
fn start_with(shared: &Arc<Shared>, marks: bool) -> Trading {
    let mut setup = TradingSetup::manual();
    setup.brokers = vec![Arc::new(Ext(shared.clone()))];
    setup.venue_marks_always = marks;
    let base = FeedConfig::new(FeedSource::Replay {
        path: "unused.lfr".into(),
        speed: 0.0,
        stop_at: None,
    });
    Trading::start(setup, FeedRegistry::new(), base)
}

/// Wait (bounded) until `f` holds, settling between looks.
fn until(t: &Trading, f: impl Fn(&Trading) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        t.settle();
        if f(t) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn a_read_only_venue_shows_its_state_and_refuses_every_command() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue::default()),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    // Paper accounts only until the venue reports its accounts.
    assert!(t.accounts().iter().all(|a| a.paper));
    {
        let mut v = shared.v.lock().unwrap();
        v.accounts = vec![
            sim_account(),
            ExtensionAccount {
                id: AccountId::new("venue-live"),
                label: "Venue 01".into(),
                kind: AccountKind::Live,
                tradable: Err("observe mode".into()),
            },
        ];
        let mut long2 = Position::default();
        long2.lots.push_back(Lot {
            price: 600000,
            qty: 2,
        });
        v.snapshot = BrokerSnapshot {
            accounts: vec![BrokerAccount {
                id: AccountId::new("venue-sim"),
                balance: Money::whole(50_000),
                positions: vec![BrokerPosition {
                    contract: es(),
                    position: long2,
                }],
                orders: vec![venue_order()],
            }],
        };
        v.rev = 1;
    }
    let sim = AccountId::new("venue-sim");
    assert!(
        until(&t, |t| t.account(&sim).is_some()
            && t.cache.read().position(&sim, es()).is_some()),
        "the venue's account and position arrive"
    );
    let info = t.account(&sim).unwrap();
    assert_eq!((info.badge, info.paper), ("SIM", false));
    assert_eq!(
        info.read_only.as_deref(),
        Some("Sim: order entry not enabled yet")
    );
    assert_eq!(
        t.account(&AccountId::new("venue-live")).unwrap().badge,
        "LIVE"
    );
    let (label, status) = t.venue_status(info.venue.unwrap()).unwrap();
    assert_eq!(label, "Observed venue");
    assert!(status.unwrap().connected);
    assert_eq!(t.cache.read().position(&sim, es()).unwrap().qty, 2);
    assert_eq!(t.cache.read().open_orders(&sim, es()).count(), 1);

    // Every command on it is DENIED here and never reaches the broker.
    let cmds = vec![
        TradeCommand::PlaceOrder(OrderSpec {
            account: sim.clone(),
            contract: es(),
            side: Side::Buy,
            qty: Qty(1),
            kind: OrderKind::Limit {
                price: Price(600000),
            },
        }),
        TradeCommand::CancelOrder {
            account: sim.clone(),
            order: OrderId(700_001),
        },
        TradeCommand::ModifyOrder {
            account: sim.clone(),
            order: OrderId(700_001),
            qty: None,
            price: Some(Price(601_250)),
            move_bracket: false,
        },
        TradeCommand::Flatten {
            account: sim.clone(),
            contract: Some(es()),
        },
        TradeCommand::CancelAll {
            account: sim.clone(),
            contract: Some(es()),
        },
    ];
    for c in cmds {
        let id = t.submit(Source::Dom, Instant::now(), c);
        let s = t.cache.read();
        assert!(s.result(id).expect("answered at once").is_err());
    }
    t.settle();
    assert_eq!(
        shared.requests.load(Ordering::SeqCst),
        0,
        "nothing was sent"
    );
    let s = t.cache.read();
    let flashes: Vec<_> = s.flashes(&sim, Some(es()), Instant::now()).collect();
    assert!(flashes.len() >= 5, "{flashes:?}");
    assert!(flashes.iter().all(|f| f.kind == FlashKind::Denied));
    assert!(
        flashes
            .iter()
            .all(|f| f.message == "Sim: order entry not enabled yet")
    );
}

/// A venue's account changing kind with the count unchanged moves the account generation, so
/// the journal's labels and header are read again (real money never stays marked simulated).
#[test]
fn a_changed_account_moves_the_account_generation() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    let id = AccountId::new("venue-sim");
    assert!(until(&t, |t| t
        .account(&id)
        .is_some_and(|a| a.badge == "SIM")));
    let count = t.accounts().len();
    let before = super::accounts_epoch();
    {
        let mut v = shared.v.lock().unwrap();
        v.accounts[0].kind = AccountKind::Live;
        v.rev += 1;
    }
    assert!(until(&t, |t| t
        .account(&id)
        .is_some_and(|a| a.badge == "LIVE")));
    assert_eq!(t.accounts().len(), count, "the same count");
    // `>`: the static is shared with tests running alongside.
    assert!(super::accounts_epoch() > before);
}

#[test]
fn venue_fills_reach_the_journal_without_moving_its_positions() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    assert!(until(&t, |t| t.account(&sim).is_some()));
    let now = lines_feed::now_utc();
    {
        let mut v = shared.v.lock().unwrap();
        for (side, px, id, dt) in [
            (Side::Buy, 600000, "X1", 0),
            (Side::Sell, 600100, "X2", 60_000),
        ] {
            v.pending.push_back(BrokerEvent::ExternalFill {
                account: sim.clone(),
                contract: es(),
                side,
                price: Price(px),
                qty: Qty(1),
                fee: Money::ZERO,
                at: UtcMillis(now.0 + dt),
                trade_id: id.into(),
            });
        }
    }
    // The venue's core polls its broker on its clock: move it on.
    assert!(until(&t, |t| {
        t.venues[0].handle.advance_to(UtcMillis(now.0 + 120_000));
        t.venues[0].handle.sync();
        t.journal.sync();
        t.journal
            .snapshot()
            .is_some_and(|s| s.trades.iter().any(|tr| tr.account == sim))
    }));
    assert!(
        t.cache.read().position(&sim, es()).is_none(),
        "positions are the snapshot's (flat here), not the fills'"
    );
}

/// A venue's order ids may be any the broker likes (here 1, as paper's first order): the
/// shared cache sees them translated, so they never replace another core's orders.
#[test]
fn venue_order_ids_never_collide_with_paper_ids() {
    let mut order = venue_order();
    order.id = OrderId(1);
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            snapshot: BrokerSnapshot {
                accounts: vec![BrokerAccount {
                    id: AccountId::new("venue-sim"),
                    balance: Money::whole(50_000),
                    positions: Vec::new(),
                    orders: vec![order],
                }],
            },
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    assert!(until(&t, |t| t
        .cache
        .read()
        .open_orders(&sim, es())
        .count()
        == 1));
    let s = t.cache.read();
    let id = s.open_orders(&sim, es()).next().unwrap().id;
    assert_ne!(id, OrderId(1), "translated");
    assert!(s.order(OrderId(1)).is_none(), "id 1 stays free for paper");
}

/// A reconnect lists the same accounts again: the core already has them, but the venue's
/// new snapshot is shown (the watcher rebuilds on every change).
#[test]
fn a_reconnect_rebuilds_from_the_new_snapshot() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    // `settle` has the watcher look now, so each step below sees exactly the venue's state
    // (no waiting on its poll or rebuild timers).
    t.settle();
    assert!(t.account(&sim).is_some());
    {
        // Disconnected: no accounts listed.
        let mut v = shared.v.lock().unwrap();
        v.accounts.clear();
        v.rev = 2;
    }
    t.settle();
    // Still listed, read-only, with its badge: never shown as another kind or tradable.
    assert_eq!(
        t.account(&sim).unwrap().read_only.as_deref(),
        Some(super::NOT_LISTED)
    );
    assert_eq!(t.account(&sim).unwrap().badge, "SIM");
    assert!(t.is_read_only(&sim));
    {
        // Reconnected, long 3 meanwhile: listed and snapshot under one revision.
        let mut v = shared.v.lock().unwrap();
        v.accounts = vec![sim_account()];
        let mut long3 = Position::default();
        long3.lots.push_back(Lot {
            price: 600000,
            qty: 3,
        });
        v.snapshot = BrokerSnapshot {
            accounts: vec![BrokerAccount {
                id: sim.clone(),
                balance: Money::whole(50_000),
                positions: vec![BrokerPosition {
                    contract: es(),
                    position: long3,
                }],
                orders: Vec::new(),
            }],
        };
        v.rev = 3;
    }
    t.settle();
    assert_eq!(t.cache.read().position(&sim, es()).map(|p| p.qty), Some(3));
    assert_eq!(
        t.account(&sim).unwrap().read_only.as_deref(),
        Some("Sim: order entry not enabled yet")
    );
}

/// The watcher's rebuild decision: the first change rebuilds at once, a change within
/// `VENUE_REBUILD` of the last rebuild waits for it (a quick reconnect is never dropped), and
/// `settle` asking skips the wait; with nothing changed nothing rebuilds.
#[test]
fn the_watcher_rebuilds_at_most_every_venue_rebuild_unless_asked() {
    use super::{VENUE_REBUILD, rebuild_due};
    let t0 = Instant::now();
    assert!(rebuild_due(true, false, None, t0));
    assert!(!rebuild_due(true, false, Some(t0), t0 + VENUE_REBUILD / 2));
    assert!(rebuild_due(true, false, Some(t0), t0 + VENUE_REBUILD));
    assert!(rebuild_due(true, true, Some(t0), t0 + VENUE_REBUILD / 2));
    assert!(!rebuild_due(false, false, None, t0));
    assert!(!rebuild_due(false, true, Some(t0), t0 + VENUE_REBUILD));
}

/// With a broker configured, a pane restored on a broker account not listed yet keeps it
/// (shown waiting, read-only); every command on it is denied and nothing is sent.
#[test]
fn a_saved_broker_account_waits_for_its_broker() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue::default()),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    let later = AccountId::new("venue-sim");
    assert!(t.account(&later).is_none());
    assert!(t.keeps_saved_account(&later));
    assert!(t.is_read_only(&later));
    let id = t.submit(
        Source::Dom,
        Instant::now(),
        TradeCommand::Flatten {
            account: later.clone(),
            contract: Some(es()),
        },
    );
    assert!(t.cache.read().result(id).unwrap().is_err());
    t.settle();
    assert_eq!(shared.requests.load(Ordering::SeqCst), 0);
}

fn long(qty: i64) -> Position {
    let mut p = Position::default();
    p.lots.push_back(Lot { price: 600000, qty });
    p
}

fn set_position(shared: &Shared, qty: i64) {
    let mut v = shared.v.lock().unwrap();
    v.snapshot = BrokerSnapshot {
        accounts: vec![BrokerAccount {
            id: AccountId::new("venue-sim"),
            balance: Money::whole(50_000),
            positions: if qty == 0 {
                Vec::new()
            } else {
                vec![BrokerPosition {
                    contract: es(),
                    position: long(qty),
                }]
            },
            orders: Vec::new(),
        }],
    };
    v.rev += 1;
}

/// A venue's positions are marked from the pane's feed: open P&L, not zero.
#[test]
fn venue_positions_get_open_pnl_from_the_panes_feed() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    set_position(&shared, 2);
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    let product = catalog::get(catalog::ES).unwrap();
    let store = Arc::new(lines_feed::store::ChartStore::new(
        product,
        Some(es()),
        lines_core::Capabilities::default(),
        "test",
        60_000,
        100,
    ));
    store
        .read()
        .apply(&[lines_feed::provider::MarketEvent::Trade {
            time: lines_feed::now_utc(),
            price: Price(601000), // 10 points over the entry
            qty: Qty(1),
            aggressor: None,
        }]);
    t.follow(&store);
    assert!(
        until(&t, |t| t
            .cache
            .read()
            .position(&sim, es())
            .is_some_and(|p| p.qty == 2 && p.unrealised > Money::ZERO)),
        "marked"
    );
}

/// The journal follows a venue account from its fills: a position report that reaches the
/// core before the execution that made it is not counted on top of it.
#[test]
fn the_journal_counts_a_venue_execution_once_whatever_arrives_first() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    assert!(until(&t, |t| t.account(&sim).is_some()));
    let now = lines_feed::now_utc();
    let fill = |side, px, id: &str, dt| BrokerEvent::ExternalFill {
        account: sim.clone(),
        contract: es(),
        side,
        price: Price(px),
        qty: Qty(2),
        fee: Money::ZERO,
        at: UtcMillis(now.0 + dt),
        trade_id: id.into(),
    };
    // The venue buys 2: its position report first, the execution later.
    set_position(&shared, 2);
    assert!(until(&t, |t| t
        .cache
        .read()
        .position(&sim, es())
        .is_some_and(|p| p.qty == 2)));
    shared
        .v
        .lock()
        .unwrap()
        .pending
        .push_back(fill(Side::Buy, 600000, "X1", 0));
    // Then sells 2: execution first this time.
    shared
        .v
        .lock()
        .unwrap()
        .pending
        .push_back(fill(Side::Sell, 600100, "X2", 60_000));
    set_position(&shared, 0);
    assert!(until(&t, |t| {
        t.journal.sync();
        t.journal
            .snapshot()
            .is_some_and(|s| s.trades.iter().any(|tr| tr.account == sim))
    }));
    let snap = t.journal.snapshot().unwrap();
    let trades: Vec<_> = snap.trades.iter().filter(|tr| tr.account == sim).collect();
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].max_qty, 2, "counted once");
    assert_eq!(snap.open, 0, "nothing left open");
}

/// A store with one ES trade at `price`.
pub(crate) fn store_at(price: i64) -> Arc<lines_feed::store::ChartStore> {
    let store = Arc::new(lines_feed::store::ChartStore::new(
        catalog::get(catalog::ES).unwrap(),
        Some(es()),
        lines_core::Capabilities::default(),
        "test",
        60_000,
        100,
    ));
    store
        .read()
        .apply(&[lines_feed::provider::MarketEvent::Trade {
            time: lines_feed::now_utc(),
            price: Price(price),
            qty: Qty(1),
            aggressor: None,
        }]);
    store
}

/// A replay's (or the mock's) prices never mark a real venue's positions.
#[test]
fn replay_prices_never_mark_venue_positions() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    set_position(&shared, 2);
    let t = start_with(&shared, false);
    let sim = AccountId::new("venue-sim");
    assert!(until(&t, |t| t
        .cache
        .read()
        .position(&sim, es())
        .is_some_and(|p| p.qty == 2)));
    t.follow(&store_at(595_000));
    t.settle();
    assert_eq!(
        t.cache.read().position(&sim, es()).unwrap().unrealised,
        Money::ZERO,
        "not marked from the replay"
    );
}

/// A position open when the account joins seeds the journal once; closing it is one trade.
#[test]
fn a_position_open_at_join_seeds_the_journal_once() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    set_position(&shared, 2);
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    assert!(until(&t, |t| t
        .cache
        .read()
        .position(&sim, es())
        .is_some_and(|p| p.qty == 2)));
    shared
        .v
        .lock()
        .unwrap()
        .pending
        .push_back(BrokerEvent::ExternalFill {
            account: sim.clone(),
            contract: es(),
            side: Side::Sell,
            price: Price(600_100),
            qty: Qty(2),
            fee: Money::ZERO,
            at: lines_feed::now_utc(),
            trade_id: "S1".into(),
        });
    set_position(&shared, 0);
    assert!(until(&t, |t| {
        t.journal.sync();
        t.journal
            .snapshot()
            .is_some_and(|s| s.trades.iter().any(|tr| tr.account == sim))
    }));
    let snap = t.journal.snapshot().unwrap();
    let trades: Vec<_> = snap.trades.iter().filter(|tr| tr.account == sim).collect();
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].max_qty, 2);
    assert_eq!(snap.open, 0);
}

/// Executions made while the venue was disconnected arrive as external fills after the
/// reconnect (the `BrokerCaps::external_fills` contract): the journal stays right although it
/// ignores the reconnect's position report.
#[test]
fn executions_missed_while_disconnected_reach_the_journal_after_reconnect() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    assert!(until(&t, |t| t.account(&sim).is_some()));
    let now = lines_feed::now_utc();
    {
        // Disconnected; the trader buys 2 meanwhile.
        let mut v = shared.v.lock().unwrap();
        v.accounts.clear();
        v.rev += 1;
    }
    assert!(until(&t, |t| t.is_read_only(&sim)
        && t.account(&sim).unwrap().read_only.as_deref()
            == Some(super::NOT_LISTED)));
    {
        // Reconnected: the snapshot is long 2 and the missed execution is reported.
        let mut v = shared.v.lock().unwrap();
        v.accounts = vec![sim_account()];
        v.pending.push_back(BrokerEvent::ExternalFill {
            account: sim.clone(),
            contract: es(),
            side: Side::Buy,
            price: Price(600_000),
            qty: Qty(2),
            fee: Money::ZERO,
            at: now,
            trade_id: "M1".into(),
        });
    }
    set_position(&shared, 2);
    assert!(until(&t, |t| t
        .cache
        .read()
        .position(&sim, es())
        .is_some_and(|p| p.qty == 2)));
    // Then sells 2.
    shared
        .v
        .lock()
        .unwrap()
        .pending
        .push_back(BrokerEvent::ExternalFill {
            account: sim.clone(),
            contract: es(),
            side: Side::Sell,
            price: Price(600_100),
            qty: Qty(2),
            fee: Money::ZERO,
            at: UtcMillis(now.0 + 60_000),
            trade_id: "M2".into(),
        });
    set_position(&shared, 0);
    assert!(until(&t, |t| {
        t.journal.sync();
        t.journal
            .snapshot()
            .is_some_and(|s| s.trades.iter().any(|tr| tr.account == sim))
    }));
    let snap = t.journal.snapshot().unwrap();
    let trades: Vec<_> = snap.trades.iter().filter(|tr| tr.account == sim).collect();
    assert_eq!(trades.len(), 1);
    assert_eq!(
        trades[0].side,
        Side::Buy,
        "a long round trip, no phantom short"
    );
    assert_eq!(snap.open, 0);
    // The broker reports no fees: the fee table's, labelled; no prints of Lines' covered the
    // trade, so its MAE/MFE are unavailable rather than guessed from the fills.
    assert!(trades[0].fees_estimated());
    assert!(trades[0].excursion_unavailable);
}

/// In a replay, a venue account's journal trades take no MAE/MFE from the replay's prices.
#[test]
fn replay_prices_never_reach_venue_trades_in_the_journal() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start_with(&shared, false);
    let sim = AccountId::new("venue-sim");
    assert!(until(&t, |t| t.account(&sim).is_some()));
    let now = lines_feed::now_utc();
    let fill = |side, px, id: &str, dt| BrokerEvent::ExternalFill {
        account: sim.clone(),
        contract: es(),
        side,
        price: Price(px),
        qty: Qty(1),
        fee: Money::ZERO,
        at: UtcMillis(now.0 + dt),
        trade_id: id.into(),
    };
    shared
        .v
        .lock()
        .unwrap()
        .pending
        .push_back(fill(Side::Buy, 600_000, "R1", 0));
    assert!(until(&t, |t| {
        t.journal.sync();
        t.journal.snapshot().is_some_and(|s| s.open == 1)
    }));
    // The replay prints 10 points under the entry (the paper core follows it).
    t.follow(&store_at(599_000));
    t.settle();
    shared
        .v
        .lock()
        .unwrap()
        .pending
        .push_back(fill(Side::Sell, 600_100, "R2", 60_000));
    assert!(until(&t, |t| {
        t.journal.sync();
        t.journal
            .snapshot()
            .is_some_and(|s| s.trades.iter().any(|tr| tr.account == sim))
    }));
    let snap = t.journal.snapshot().unwrap();
    let tr = snap.trades.iter().find(|tr| tr.account == sim).unwrap();
    assert_eq!(tr.mae, lines_trading::Money::ZERO);
    assert!(
        tr.excursion_unavailable,
        "shown as unavailable, never as zero"
    );
    assert_eq!(tr.excursion(), None);
}

/// A suspect for the owner's Sierra flicker (2026-11-20), ruled out and kept as a guard (the
/// cause was the market store's lock: `a_busy_market_store_keeps_the_orders_drawn`). A venue
/// whose revision keeps moving (Sierra's 3 s re-reads) with the same snapshot: the cache keeps
/// the order working and the position open, and the account's revision (what makes panes
/// repaint) never moves.
#[test]
fn unchanged_venue_rereads_change_nothing_shown() {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![sim_account()],
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    set_position(&shared, 1);
    shared.v.lock().unwrap().snapshot.accounts[0]
        .orders
        .push(venue_order());
    let t = start(&shared);
    let sim = AccountId::new("venue-sim");
    let shown = |t: &Trading| {
        let s = t.cache.read();
        s.position(&sim, es()).is_some_and(|p| p.qty == 1) && s.open_orders(&sim, es()).count() == 1
    };
    assert!(until(&t, shown), "joined");
    // The join's own publishing done: a re-read the watcher has acted on.
    shared.v.lock().unwrap().rev += 1;
    t.settle();
    let rev = t.cache.revision(&sim);
    for reread in 0..5 {
        // A re-read: the venue's revision moves, its state doesn't. `settle` makes the
        // watcher look and rebuild now.
        shared.v.lock().unwrap().rev += 1;
        t.settle();
        assert!(
            shown(&t),
            "the order or the position vanished on re-read {reread}"
        );
        assert_eq!(
            t.cache.revision(&sim),
            rev,
            "an unchanged re-read repaints (re-read {reread})"
        );
    }
}

// ---- a group across paper and venues (docs/briefs/copier.md B1, B2) ------------------------

fn tradable(id: &str, kind: AccountKind) -> ExtensionAccount {
    ExtensionAccount {
        id: AccountId::new(id),
        label: format!("Venue {id}"),
        kind,
        tradable: Ok(()),
    }
}

/// Paper (`paper`, the default account), a venue's Sim and live accounts (tradable:
/// `venue-s1`, `venue-live`) and a read-only one (`venue-sim`), all listed; the paper core's clock at a CME open with an ES book.
fn mixed() -> (Arc<Shared>, Trading) {
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![
                tradable("venue-s1", AccountKind::Simulated),
                tradable("venue-live", AccountKind::Live),
                sim_account(),
            ],
            snapshot: BrokerSnapshot {
                accounts: ["venue-s1", "venue-live"]
                    .into_iter()
                    .map(|a| BrokerAccount {
                        id: AccountId::new(a),
                        balance: Money::whole(50_000),
                        positions: Vec::new(),
                        orders: Vec::new(),
                    })
                    .collect(),
            },
            rev: 1,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    t.settle();
    assert!(t.account(&AccountId::new("venue-live")).is_some(), "listed");
    let open = UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap();
    t.handle().advance_to(open);
    t.handle().market(
        es(),
        vec![
            MarketInput::BookClear,
            MarketInput::Book {
                side: lines_core::Side::Bid,
                price: Price(599_975),
                qty: Qty(50),
            },
            MarketInput::Book {
                side: lines_core::Side::Ask,
                price: Price(600_000),
                qty: Qty(50),
            },
        ],
    );
    t.settle();
    (shared, t)
}

/// [`mixed`]'s trading alone (its venue kept alive by the trading layer), for other modules'
/// tests: `paper`, tradable `venue-s1` (Sim) and `venue-live`, read-only `venue-sim`.
pub(crate) fn mixed_trading() -> Trading {
    mixed().1
}

pub(crate) fn ids(v: &[&str]) -> Vec<AccountId> {
    v.iter().map(|s| AccountId::new(s)).collect()
}

fn group_order(members: Vec<AccountId>) -> TradeCommand {
    TradeCommand::GroupPlace {
        group: "Copy".into(),
        order: lines_trading::GroupOrder::Order(OrderSpec {
            account: AccountId::new("paper"),
            contract: es(),
            side: Side::Buy,
            qty: Qty(1),
            kind: OrderKind::Limit {
                price: Price(599_000),
            },
        }),
        members,
    }
}

/// One group with paper, Sim and live venue members and a read-only one: each core gets its
/// own members; the live member's prop rule refuses it alone; one merged answer in the group's
/// order, the venue's ids translated into the shared cache's, the parts never seen alone.
#[test]
fn a_group_spanning_paper_and_a_venue_places_on_each_core() {
    let (shared, t) = mixed();
    // The live account's own prop rule: at most 5 micro contracts (an ES is 10).
    // (A venue account joins at size 0: the rules are sized to it.)
    let mut rules = lines_trading::rules::presets().remove(0);
    rules.account_size = 0;
    rules.trailing_drawdown = None;
    rules.daily_loss_limit = None;
    rules.profit_target = None;
    rules.consistency = None;
    rules.max_micro_contracts = Some(5);
    let set = t.submit(
        Source::Test,
        Instant::now(),
        TradeCommand::SetRules {
            account: AccountId::new("venue-live"),
            rules: Some(rules),
        },
    );
    let members = ids(&["paper", "venue-s1", "venue-live", "venue-sim"]);
    // A venue's accounts are members the paper core takes (it was told they exist).
    let made = t.submit(
        Source::Test,
        Instant::now(),
        TradeCommand::CreateGroup {
            name: "Copy".into(),
            members: members.clone(),
        },
    );
    t.settle();
    assert!(
        t.cache.read().result(set).unwrap().is_ok(),
        "rules set: {:?}",
        t.cache.read().result(set)
    );
    assert!(
        t.cache.read().result(made).unwrap().is_ok(),
        "{:?}",
        t.cache.read().result(made)
    );
    let requests = shared.requests.load(Ordering::SeqCst);
    let id = t.submit(Source::Dom, Instant::now(), group_order(members.clone()));
    assert!(id.0 > u64::MAX / 2, "an app id: {id:?}");
    t.settle();
    let s = t.cache.read();
    let (group, results) = s.group_result(id).expect("one merged answer");
    assert_eq!(group, "Copy");
    let order: Vec<&str> = results.iter().map(|m| m.account.0.as_str()).collect();
    assert_eq!(
        order,
        ["paper", "venue-s1", "venue-live", "venue-sim"],
        "the group's order"
    );
    assert!(results.iter().all(|m| !m.pending));
    let paper = results[0].result.as_ref().expect("paper placed");
    let sim = results[1].result.as_ref().expect("Sim placed");
    let e = results[2].result.as_ref().unwrap_err();
    assert_eq!(e.code, lines_trading::RejectCode::PropRule, "{e:?}");
    // Refused here with its own reason, never sent.
    assert_eq!(
        results[3].result.as_ref().unwrap_err().message,
        "Sim: order entry not enabled yet"
    );
    // The venue's ids are the shared cache's: tagged, and its orders found under them.
    assert!(sim[0].0 >= 1 << 48, "translated: {sim:?}");
    assert!(results[1].command.0 >= 1 << 48);
    assert!(paper[0].0 < 1 << 48);
    assert_eq!(s.order(sim[0]).unwrap().account, AccountId::new("venue-s1"));
    assert_eq!(s.order(paper[0]).unwrap().account, AccountId::new("paper"));
    // The group command's own answer carries every member's order ids.
    let all = s.result(id).unwrap().as_ref().unwrap();
    assert_eq!(all, &vec![paper[0], sim[0]]);
    // Only the merged answer is kept: no part's own.
    assert_eq!(s.group_results.len(), 1);
    drop(s);
    assert!(
        shared.requests.load(Ordering::SeqCst) > requests,
        "the venue's broker got one"
    );

    // Cancel all and Flatten split the same way, never gated.
    let id = t.submit(
        Source::Dom,
        Instant::now(),
        TradeCommand::GroupCancelAll {
            group: "Copy".into(),
            contract: Some(es()),
        },
    );
    t.settle();
    let s = t.cache.read();
    let (_, results) = s.group_result(id).expect("merged");
    assert_eq!(results.len(), 4);
    assert!(results[..3].iter().all(|m| m.result.is_ok()), "{results:?}");
    assert!(results[3].result.is_err(), "read-only: refused here");
}

/// A member list changed since the pane armed: the whole command is refused, nothing sent.
#[test]
fn a_split_group_order_for_old_members_is_refused_whole() {
    let (shared, t) = mixed();
    let made = t.submit(
        Source::Test,
        Instant::now(),
        TradeCommand::CreateGroup {
            name: "Copy".into(),
            members: ids(&["paper", "venue-s1"]),
        },
    );
    t.settle();
    assert!(t.cache.read().result(made).unwrap().is_ok());
    let requests = shared.requests.load(Ordering::SeqCst);
    let id = t.submit(Source::Dom, Instant::now(), group_order(ids(&["paper"])));
    t.settle();
    let s = t.cache.read();
    let e = s.result(id).expect("answered here").as_ref().unwrap_err();
    assert!(e.message.contains("members changed"), "{}", e.message);
    assert!(s.group_result(id).is_none());
    assert_eq!(s.open_orders(&AccountId::new("paper"), es()).count(), 0);
    drop(s);
    assert_eq!(shared.requests.load(Ordering::SeqCst), requests);
}

/// A venue member its broker stops listing stays in the group (through a members change) and
/// is refused here, not listed, while the others proceed.
#[test]
fn a_member_not_listed_now_is_kept_and_refused_alone() {
    let (shared, t) = mixed();
    let made = t.submit(
        Source::Test,
        Instant::now(),
        TradeCommand::CreateGroup {
            name: "Copy".into(),
            members: ids(&["paper", "venue-live"]),
        },
    );
    t.settle();
    assert!(t.cache.read().result(made).unwrap().is_ok());
    {
        let mut v = shared.v.lock().unwrap();
        v.accounts.retain(|a| a.id.0 != "venue-live");
        v.rev += 1;
    }
    t.settle();
    assert_eq!(
        t.read_only_reason(&AccountId::new("venue-live")).as_deref(),
        Some(super::NOT_LISTED)
    );
    // Reordered, the member kept.
    let set = t.submit(
        Source::Test,
        Instant::now(),
        TradeCommand::SetGroupMembers {
            group: "Copy".into(),
            members: ids(&["venue-live", "paper"]),
        },
    );
    t.settle();
    assert!(t.cache.read().result(set).unwrap().is_ok());
    assert_eq!(
        t.cache.read().groups()[0].members,
        ids(&["venue-live", "paper"])
    );
    let id = t.submit(
        Source::Dom,
        Instant::now(),
        group_order(ids(&["paper", "venue-live"])),
    );
    t.settle();
    let s = t.cache.read();
    let (_, results) = s.group_result(id).expect("merged");
    assert_eq!(
        results[0].result.as_ref().unwrap_err().message,
        super::NOT_LISTED
    );
    assert!(results[1].result.is_ok(), "paper placed");
    assert!(s.result(id).unwrap().is_ok());
}

/// A tradable live venue account, long 2 ES with a working sell limit at 6010.00, and the venue's
/// contract definitions `contracts`.
fn tradable_venue(contracts: Vec<VenueContract>) -> (Arc<Shared>, Trading, AccountId) {
    let live = AccountId::new("venue-live");
    let mut order = venue_order();
    order.account = live.clone();
    let mut long2 = Position::default();
    long2.lots.push_back(Lot {
        price: 600000,
        qty: 2,
    });
    let shared = Arc::new(Shared {
        v: Mutex::new(Venue {
            accounts: vec![ExtensionAccount {
                id: live.clone(),
                label: "Venue 01".into(),
                kind: AccountKind::Live,
                tradable: Ok(()),
            }],
            snapshot: BrokerSnapshot {
                accounts: vec![BrokerAccount {
                    id: live.clone(),
                    balance: Money::whole(50_000),
                    positions: vec![BrokerPosition {
                        contract: es(),
                        position: long2,
                    }],
                    orders: vec![order],
                }],
            },
            rev: 1,
            contracts,
            ..Default::default()
        }),
        requests: AtomicUsize::new(0),
    });
    let t = start(&shared);
    assert!(
        until(&t, |t| t.account(&live).is_some()
            && t.cache.read().open_orders(&live, es()).count() == 1),
        "the venue's account and order arrive"
    );
    (shared, t, live)
}

fn limit(account: &AccountId, side: Side, price: i64) -> TradeCommand {
    TradeCommand::PlaceOrder(OrderSpec {
        account: account.clone(),
        contract: es(),
        side,
        qty: Qty(1),
        kind: OrderKind::Limit {
            price: Price(price),
        },
    })
}

/// Decision 0042 §3 (0024 generalized): a venue whose own definition of the contract disagrees
/// blocks every new order on it with the reason, here, before anything is sent; Flatten and
/// Cancel all still go. Paper is never checked.
#[test]
fn a_misaligned_venue_contract_blocks_entries_but_never_the_exits() {
    let es_p = catalog::get(catalog::ES).unwrap();
    let h27 = ContractKey::monthly(catalog::ES, 2027, Month::new(3).unwrap());
    let (shared, t, live) = tradable_venue(vec![VenueContract {
        routes: es(),
        symbol: "ES".into(),
        delivery: h27.delivery,
        price_scale: es_p.price.scale,
    }]);
    assert!(until(&t, |t| t.alignment(&live, es()).is_err()));
    assert_eq!(
        t.alignment(&live, es()),
        Err(crate::cross_source::MONTH_DIFFERS)
    );
    // A contract the venue didn't define: nothing to disagree with.
    assert_eq!(t.alignment(&live, h27), Ok(()));
    // Paper: never.
    let paper = t.accounts().into_iter().find(|a| a.paper).unwrap().id;
    assert_eq!(t.alignment(&paper, es()), Ok(()));

    let before = shared.requests.load(Ordering::SeqCst);
    let id = t.submit(Source::Dom, Instant::now(), limit(&live, Side::Buy, 599000));
    assert!(t.cache.read().result(id).expect("refused at once").is_err());
    let reverse = t.submit(
        Source::Dom,
        Instant::now(),
        TradeCommand::Reverse {
            account: live.clone(),
            contract: es(),
            take_profit: None,
            stop_loss: None,
        },
    );
    assert!(
        t.cache
            .read()
            .result(reverse)
            .expect("refused at once")
            .is_err()
    );
    // A size increase is more exposure: refused too; a decrease isn't held here.
    let order = t.cache.read().open_orders(&live, es()).next().unwrap().id;
    let resize = |q| TradeCommand::ModifyOrder {
        account: live.clone(),
        order,
        qty: Some(Qty(q)),
        price: None,
        move_bracket: false,
    };
    let grow = t.submit(Source::Dom, Instant::now(), resize(2));
    assert!(
        t.cache
            .read()
            .result(grow)
            .expect("refused at once")
            .is_err()
    );
    let flatten = t.submit(
        Source::Dom,
        Instant::now(),
        TradeCommand::Flatten {
            account: live.clone(),
            contract: Some(es()),
        },
    );
    let cancel_all = t.submit(
        Source::Dom,
        Instant::now(),
        TradeCommand::CancelAll {
            account: live.clone(),
            contract: Some(es()),
        },
    );
    t.settle();
    {
        let s = t.cache.read();
        let flashes: Vec<_> = s.flashes(&live, Some(es()), Instant::now()).collect();
        let misaligned = flashes
            .iter()
            .filter(|f| f.message == crate::cross_source::MONTH_DIFFERS)
            .count();
        assert_eq!(misaligned, 3, "{flashes:?}");
        for exit in [flatten, cancel_all] {
            if let Some(Err(r)) = s.result(exit) {
                assert!(!r.message.starts_with("misaligned"), "{r:?}");
            }
        }
    }
    assert!(
        shared.requests.load(Ordering::SeqCst) > before,
        "Flatten and Cancel all reached the broker"
    );

    // The venue's definition corrected: entries go again.
    {
        let mut v = shared.v.lock().unwrap();
        v.contracts[0].delivery = es().delivery;
        v.rev += 1;
    }
    assert!(until(&t, |t| t.alignment(&live, es()).is_ok()));
}

/// Decision 0042 §3's price sanity: from a pane on another source, a limit far from the
/// broker's last price (its newest fill, else its newest working order) waits for a second
/// press of the same order (CONFIRM, never sent before it); a near one, the same source, the
/// setting off, a market order and Flatten never wait.
#[test]
fn a_far_cross_source_price_waits_for_its_second_press() {
    let (shared, t, live) = tradable_venue(Vec::new());
    let cross = Some(super::PaneCheck {
        cross_source: true,
        max_ticks: 40,
    });
    let confirms = |t: &Trading| {
        t.cache
            .read()
            .flashes(&live, Some(es()), Instant::now())
            .filter(|f| f.kind == FlashKind::Confirm)
            .count()
    };
    // The broker's last price is its working sell at 6010.00; 40 ticks (10.00) is fine.
    let (near, _) = t.submit_checked(
        Source::Dom,
        Instant::now(),
        limit(&live, Side::Buy, 600000),
        cross,
    );
    t.settle();
    assert_eq!(confirms(&t), 0);
    assert!(
        !matches!(t.cache.read().result(near), Some(Err(r)) if r.message.contains("ticks")),
        "a near price is sent"
    );
    // 120 ticks away: held, nothing sent.
    let sent = shared.requests.load(Ordering::SeqCst);
    let far = limit(&live, Side::Buy, 598000);
    let (first, _) = t.submit_checked(Source::Dom, Instant::now(), far.clone(), cross);
    assert!(t.cache.read().result(first).expect("held at once").is_err());
    assert_eq!(confirms(&t), 1);
    {
        let s = t.cache.read();
        let f = s
            .flashes(&live, Some(es()), Instant::now())
            .find(|f| f.kind == FlashKind::Confirm)
            .unwrap();
        assert_eq!(
            f.message,
            "price is 120 ticks from the broker's last price: press again to send"
        );
        assert_eq!(FlashKind::Confirm.label(), "CONFIRM");
    }
    t.settle();
    assert_eq!(
        shared.requests.load(Ordering::SeqCst),
        sent,
        "nothing was sent"
    );
    // The second press of the same order sends it.
    let (second, _) = t.submit_checked(Source::Dom, Instant::now(), far.clone(), cross);
    t.settle();
    assert_eq!(confirms(&t), 1, "no second question");
    assert!(!matches!(
        t.cache.read().result(second),
        Some(Err(r)) if r.message.contains("press again")
    ));
    // Another order at the same price (the other side) is asked about again, never sent on
    // the first one's second press.
    let sell = limit(&live, Side::Sell, 598000);
    let (other, _) = t.submit_checked(Source::Dom, Instant::now(), sell, cross);
    assert!(t.cache.read().result(other).expect("held at once").is_err());
    assert_eq!(confirms(&t), 2);
    // Same source, the setting off, or no pane check: never held.
    for check in [
        Some(super::PaneCheck {
            cross_source: false,
            max_ticks: 40,
        }),
        Some(super::PaneCheck {
            cross_source: true,
            max_ticks: 0,
        }),
        None,
    ] {
        let (id, _) = t.submit_checked(
            Source::Dom,
            Instant::now(),
            limit(&live, Side::Buy, 590000),
            check,
        );
        t.settle();
        assert!(!matches!(
            t.cache.read().result(id),
            Some(Err(r)) if r.message.contains("press again")
        ));
    }
    assert_eq!(confirms(&t), 2);
    // A drag far away asks to be dragged again.
    let order = t.cache.read().open_orders(&live, es()).next().unwrap().id;
    let modify = TradeCommand::ModifyOrder {
        account: live.clone(),
        order,
        qty: None,
        price: Some(Price(640000)),
        move_bracket: false,
    };
    let (held, _) = t.submit_checked(Source::Dom, Instant::now(), modify, cross);
    let r = t.cache.read().result(held).cloned();
    assert!(
        matches!(&r, Some(Err(e)) if e.message.contains("drag again")),
        "{r:?}"
    );
    // Flatten is never held.
    let (flatten, _) = t.submit_checked(
        Source::Dom,
        Instant::now(),
        TradeCommand::Flatten {
            account: live.clone(),
            contract: Some(es()),
        },
        cross,
    );
    t.settle();
    assert!(!matches!(
        t.cache.read().result(flatten),
        Some(Err(r)) if r.message.contains("again")
    ));
}

fn cross() -> Option<super::PaneCheck> {
    Some(super::PaneCheck {
        cross_source: true,
        max_ticks: 40,
    })
}

fn spec(account: &AccountId, side: Side, kind: OrderKind) -> OrderSpec {
    OrderSpec {
        account: account.clone(),
        contract: es(),
        side,
        qty: Qty(1),
        kind,
    }
}

/// The chart's orders held by price sanity (CONFIRM) come back to the chart as such, and send
/// on their second press: a strip limit's pick, a right-click (menu) order, a staged bracket
/// (Place) and an exit dragged off the position, each its own command. The chart's model
/// arms a strip pick again and puts a staged order back, so the second press can happen.
#[test]
fn chart_orders_held_for_price_sanity_send_on_the_second_press() {
    use super::SubmitOutcome;
    use crate::chart_trade::{ChartTradeState, StripOrder};
    let (shared, t, live) = tradable_venue(Vec::new());
    // The broker's last price: its working sell at 6010.00; these are 440 ticks away.
    let far = Price(590000);
    let orders = [
        // A strip limit pick or a right-click order.
        (
            "limit",
            TradeCommand::PlaceOrder(spec(&live, Side::Buy, OrderKind::Limit { price: far })),
            Some(StripOrder::BuyLimit),
            false,
        ),
        // A staged order with its bracket (Place).
        (
            "staged",
            TradeCommand::PlaceBracket(lines_trading::BracketSpec {
                entry: spec(&live, Side::Buy, OrderKind::Limit { price: far }),
                take_profit: Some(Price(591000)),
                stop_loss: Some(Price(589000)),
            }),
            None,
            true,
        ),
        // An exit dragged off the long position: a sell stop far below.
        (
            "exit",
            TradeCommand::PlaceExit(spec(&live, Side::Sell, OrderKind::Stop { trigger: far })),
            None,
            false,
        ),
    ];
    for (what, cmd, pick, staged) in orders {
        let before = shared.requests.load(Ordering::SeqCst);
        let (_, first) = t.submit_checked(Source::Chart, Instant::now(), cmd.clone(), cross());
        let SubmitOutcome::Confirm(why) = &first else {
            panic!("{what}: {first:?}");
        };
        assert!(why.contains("440 ticks"), "{what}: {why}");
        assert_eq!(
            first.flash_text().as_deref(),
            Some(format!("CONFIRM: {why}").as_str()),
            "{what}: the chart's flash leads with the word"
        );
        // The chart's model: the pick armed again (a staged order back on the chart:
        // `chart_trade`'s `a_held_place_puts_the_staged_order_back`).
        let mut ct = ChartTradeState::default();
        ct.order_held(true, staged, pick);
        assert_eq!(ct.strip_pick, pick, "{what}");
        t.settle();
        assert_eq!(
            shared.requests.load(Ordering::SeqCst),
            before,
            "{what}: nothing sent"
        );
        let (_, second) = t.submit_checked(Source::Chart, Instant::now(), cmd, cross());
        assert_eq!(
            second,
            SubmitOutcome::Sent,
            "{what}: the second press sends"
        );
        t.settle();
    }
    // A DENIED never arms a pick again (a refusal isn't a question).
    let mut ct = ChartTradeState::default();
    ct.order_held(false, false, Some(StripOrder::SellLimit));
    assert_eq!(ct.strip_pick, None);
}

/// An exit dragged off the position on a contract its venue defines otherwise is refused
/// before sending (DENIED, with the reason), and the chart is told so.
#[test]
fn a_misaligned_chart_exit_is_denied_with_its_reason() {
    use super::SubmitOutcome;
    let es_p = catalog::get(catalog::ES).unwrap();
    let h27 = ContractKey::monthly(catalog::ES, 2027, Month::new(3).unwrap());
    let (_shared, t, live) = tradable_venue(vec![VenueContract {
        routes: es(),
        symbol: "ES".into(),
        delivery: h27.delivery,
        price_scale: es_p.price.scale,
    }]);
    assert!(until(&t, |t| t.alignment(&live, es()).is_err()));
    let exit = TradeCommand::PlaceExit(spec(
        &live,
        Side::Sell,
        OrderKind::Stop {
            trigger: Price(599000),
        },
    ));
    let (_, out) = t.submit_checked(Source::Chart, Instant::now(), exit, cross());
    assert_eq!(
        out,
        SubmitOutcome::Denied(crate::cross_source::MONTH_DIFFERS.to_owned())
    );
    assert_eq!(
        out.flash_text().as_deref(),
        Some("DENIED: misaligned: broker's contract month differs")
    );
    // The DOM's narrow order cell: its short reason.
    assert_eq!(
        crate::dom_trade::short_reason(crate::cross_source::MONTH_DIFFERS),
        "misalign"
    );
}

/// A stop-limit is measured by its farthest price: a near trigger with a fat-fingered limit is
/// held too.
#[test]
fn a_stop_limits_far_limit_is_held() {
    use super::SubmitOutcome;
    let (_shared, t, live) = tradable_venue(Vec::new());
    let stop_limit = |limit| {
        TradeCommand::PlaceOrder(spec(
            &live,
            Side::Buy,
            OrderKind::StopLimit {
                trigger: Price(601500),
                limit: Price(limit),
            },
        ))
    };
    let (_, out) = t.submit_checked(Source::Dom, Instant::now(), stop_limit(620000), cross());
    assert!(
        matches!(&out, SubmitOutcome::Confirm(why) if why.contains("760 ticks")),
        "{out:?}"
    );
    // Both near: sent (and the far one's question dropped with it).
    let (_, out) = t.submit_checked(Source::Dom, Instant::now(), stop_limit(601750), cross());
    assert_eq!(out, SubmitOutcome::Sent);
}

/// A price-sanity question ends when anything else is sent, or on Esc (`clear_sanity`): the
/// far order's next press asks again, never sends.
#[test]
fn another_command_or_esc_drops_the_waiting_question() {
    use super::SubmitOutcome;
    let (_shared, t, live) = tradable_venue(Vec::new());
    let waiting = |t: &Trading| t.sanity_arm.lock().unwrap().waiting();
    let far = limit(&live, Side::Buy, 590000);
    let ask = |t: &Trading| {
        t.submit_checked(Source::Dom, Instant::now(), far.clone(), cross())
            .1
    };
    assert!(matches!(ask(&t), SubmitOutcome::Confirm(_)));
    assert!(waiting(&t));
    // A near order sent: the question is gone.
    let (_, near) = t.submit_checked(
        Source::Dom,
        Instant::now(),
        limit(&live, Side::Buy, 600000),
        cross(),
    );
    assert_eq!(near, SubmitOutcome::Sent);
    assert!(!waiting(&t));
    assert!(
        matches!(ask(&t), SubmitOutcome::Confirm(_)),
        "asked again, not sent"
    );
    // Esc.
    t.clear_sanity();
    assert!(!waiting(&t));
    assert!(matches!(ask(&t), SubmitOutcome::Confirm(_)));
    assert_eq!(ask(&t), SubmitOutcome::Sent, "its second press");
}

/// A drag held for its second drag (CONFIRM) leaves no ghost: a ghost on the held command
/// would resolve as refused and say NOT SENT over the CONFIRM. Sent, the order and its legs
/// get their ghosts.
#[test]
fn a_held_drag_leaves_no_ghost_over_its_confirm() {
    use super::SubmitOutcome;
    use crate::dom_trade::{GhostOutcome, drag_ghosts, ghost_outcome};
    let (_shared, t, live) = tradable_venue(Vec::new());
    let o = t
        .cache
        .read()
        .open_orders(&live, es())
        .next()
        .unwrap()
        .clone();
    let from = Price(601000);
    let to = Price(640000);
    let (id, out) = t.submit_checked(
        Source::Dom,
        Instant::now(),
        TradeCommand::ModifyOrder {
            account: live.clone(),
            order: o.id,
            qty: None,
            price: Some(to),
            move_bracket: false,
        },
        cross(),
    );
    assert!(
        matches!(&out, SubmitOutcome::Confirm(w) if w.contains("drag again")),
        "{out:?}"
    );
    let legs = [Some((OrderId(9), Price(602000))), None];
    assert!(drag_ghosts(&out, legs, o.id, from, to, id).is_empty());
    // What a ghost would have said (the bug): refused, over the CONFIRM.
    let sent = drag_ghosts(&SubmitOutcome::Sent, legs, o.id, from, to, id);
    assert_eq!(sent.len(), 2, "the order and its leg");
    let s = t.cache.read();
    assert!(matches!(
        ghost_outcome(&sent[0], s.order(o.id), s.result(id)),
        GhostOutcome::Rejected(_)
    ));
    let refused = drag_ghosts(&SubmitOutcome::Denied("x".into()), legs, o.id, from, to, id);
    assert!(refused.is_empty());
}

/// Contract alignment's "today" is the pane's: the wall clock live (a contract whose last
/// print came before its roll still rolls on the roll date), the market time on a replay.
#[test]
fn alignment_today_is_the_wall_clock_live_and_market_time_on_replay() {
    let (_shared, t, live) = tradable_venue(Vec::new());
    let product = catalog::get(catalog::ES).unwrap();
    let h20 = ContractKey::monthly(catalog::ES, 2020, Month::new(3).unwrap());
    let store = lines_feed::store::ChartStore::new(
        product.clone(),
        Some(h20),
        lines_core::Capabilities::default(),
        "test",
        60_000,
        10,
    );
    // Its last print: early January 2020, when March 2020 was the front month.
    store.read().market_time = UtcMillis::parse_iso("2020-01-02T15:00:00Z");
    let on = |frozen| crate::trade_bar::misaligned_on(&t, &live, true, &product, frozen, &store);
    assert_eq!(on(true), None, "replay: its own day");
    assert_eq!(
        on(false),
        Some(crate::cross_source::NOT_FRONT),
        "live: today, long past that roll"
    );
    // Pinned: never.
    assert_eq!(
        crate::trade_bar::misaligned_on(&t, &live, false, &product, false, &store),
        None
    );
}

/// A working order's size increase is refused as a new order would be (stale, misaligned);
/// a decrease never is, and never asks.
#[test]
fn a_size_increase_needs_alignment_a_decrease_never() {
    use crate::trade_bar::{FEED_STALE, grow_refusal};
    let why = crate::cross_source::NOT_FRONT;
    assert_eq!(grow_refusal(true, false, || Some(why)), Some(why));
    assert_eq!(grow_refusal(true, true, || Some(why)), Some(FEED_STALE));
    assert_eq!(grow_refusal(true, false, || None), None);
    assert_eq!(
        grow_refusal(false, true, || panic!("a decrease never asks")),
        None
    );
}
