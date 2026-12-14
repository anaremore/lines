//! Anti-tilt guardrails through the real core and the paper broker, on a manual clock:
//! ratchet-only stops (long and short, cancel refusals against Flatten, Reverse, breakeven,
//! OCO fills, Cancel All and position brackets), the pause after a loss, the size cap after a
//! loss, and loosening held back to the next trade date. The rules themselves are unit-tested
//! in `src/guardrails/tests.rs`.

use std::time::Instant;

use lines_core::{ContractKey, Month, Price, Qty, Side as BookSide, UtcMillis};
use lines_feed::catalog;
use lines_trading::guardrails::{GuardState, Guardrails, LosingStreak};
use lines_trading::{
    AccountConfig, AccountId, BracketMode, BracketSpec, Command, Event, FillModel, MarketInput,
    Money, OrderId, OrderKind, OrderSpec, PaperBroker, PaperConfig, Reject, RejectCode, Side,
    Source, TradingCore,
};

const LAT: i64 = 20;
const SEC: i64 = 1_000;
const MIN: i64 = 60_000;

const WIDER: &str = "Ratchet-only stops: stop can only move toward profit";
const CANCEL: &str = "Ratchet-only stops: flatten the position to remove its stop";
const SHRINK: &str = "Ratchet-only stops: the stop must still cover the position";

fn es() -> ContractKey {
    ContractKey::monthly(catalog::ES, 2026, Month::new(12).unwrap())
}

fn px(p: f64) -> Price {
    Price((p * 100.0).round() as i64)
}

fn acct() -> AccountId {
    AccountId::new("paper-1")
}

fn ratchet() -> Guardrails {
    Guardrails {
        ratchet_stops: true,
        ..Default::default()
    }
}

struct Rig {
    core: TradingCore,
    t: i64,
    events: Vec<Event>,
}

impl Rig {
    fn new(g: Guardrails) -> Rig {
        let cfg = AccountConfig::paper("paper-1", 50_000);
        let mut paper = PaperConfig {
            latency_ms: LAT,
            fill_model: FillModel::TradeThrough,
            ..Default::default()
        };
        paper.fees.insert(catalog::ES.0, Money::cents(200));
        let mut b = PaperBroker::new(paper);
        b.open_account(cfg.id.clone(), Money::whole(cfg.starting_balance));
        let mut core = TradingCore::new(Box::new(b));
        core.add_account(cfg, None);
        let mut r = Rig {
            core,
            // Tuesday 2026-11-10 15:00 UTC: CME open, trade date 2026-11-10.
            t: UtcMillis::parse_iso("2026-11-10T15:00:00Z").unwrap().0,
            events: Vec::new(),
        };
        r.guard(g).unwrap();
        r.book_at(5999.75, 6000.25);
        r
    }

    fn now(&self) -> UtcMillis {
        UtcMillis(self.t)
    }

    fn cmd_from(&mut self, source: Source, c: Command) -> Result<Vec<OrderId>, Reject> {
        let id = self.core.submit(self.now(), source, Instant::now(), c);
        self.events.extend(self.core.drain());
        self.events
            .iter()
            .find_map(|e| match e {
                Event::Command { id: i, result, .. } if *i == id => Some(result.clone()),
                _ => None,
            })
            .expect("every command has a result")
    }

    fn cmd(&mut self, c: Command) -> Result<Vec<OrderId>, Reject> {
        self.cmd_from(Source::Chart, c)
    }

    fn guard(&mut self, g: Guardrails) -> Result<Vec<OrderId>, Reject> {
        self.cmd(Command::SetGuardrails {
            account: acct(),
            guardrails: g,
        })
    }

    fn spec(side: Side, qty: i64, kind: OrderKind) -> OrderSpec {
        OrderSpec {
            account: acct(),
            contract: es(),
            side,
            qty: Qty(qty),
            kind,
        }
    }

    fn order(&mut self, side: Side, qty: i64, kind: OrderKind) -> Result<Vec<OrderId>, Reject> {
        self.cmd(Command::PlaceOrder(Rig::spec(side, qty, kind)))
    }

    /// A resting order, working after the latency.
    fn rest(&mut self, side: Side, qty: i64, kind: OrderKind) -> OrderId {
        let id = self.order(side, qty, kind).expect("accepted")[0];
        self.wait(LAT);
        id
    }

    /// A reduce-only stop exit for the open position, working after the latency.
    fn stop_exit(&mut self, side: Side, qty: i64, trigger: f64) -> OrderId {
        let id = self
            .cmd(Command::PlaceExit(Rig::spec(
                side,
                qty,
                OrderKind::Stop {
                    trigger: px(trigger),
                },
            )))
            .expect("exit accepted")[0];
        self.wait(LAT);
        id
    }

    fn market_fill(&mut self, side: Side, qty: i64) {
        self.order(side, qty, OrderKind::Market).expect("accepted");
        self.wait(LAT);
    }

    fn wait(&mut self, ms: i64) {
        self.t += ms;
        self.core.tick(self.now());
        self.events.extend(self.core.drain());
    }

    fn book_at(&mut self, bid: f64, ask: f64) {
        self.t += 1;
        let v = [
            MarketInput::BookClear,
            MarketInput::Book {
                side: BookSide::Bid,
                price: px(bid),
                qty: Qty(100),
            },
            MarketInput::Book {
                side: BookSide::Ask,
                price: px(ask),
                qty: Qty(100),
            },
            MarketInput::Last(px(bid)),
        ];
        self.core.market(self.now(), es(), &v);
        self.events.extend(self.core.drain());
    }

    /// A market trade at `price` (resting orders it trades through fill).
    fn print(&mut self, price: f64) {
        self.t += 1;
        let v = [MarketInput::Trade {
            time: self.now(),
            price: px(price),
            qty: Qty(10),
        }];
        self.core.market(self.now(), es(), &v);
        self.events.extend(self.core.drain());
    }

    fn modify(
        &mut self,
        order: OrderId,
        qty: Option<i64>,
        price: Option<f64>,
    ) -> Result<(), Reject> {
        self.cmd(Command::ModifyOrder {
            account: acct(),
            order,
            qty: qty.map(Qty),
            price: price.map(px),
            move_bracket: false,
        })
        .map(|_| ())
    }

    fn cancel(&mut self, order: OrderId) -> Result<(), Reject> {
        self.cmd(Command::CancelOrder {
            account: acct(),
            order,
        })
        .map(|_| ())
    }

    fn position(&self) -> i64 {
        self.core.position(&acct(), es())
    }

    fn is_open(&self, id: OrderId) -> bool {
        self.core.open_orders(&acct()).any(|o| o.id == id)
    }

    fn trigger_of(&self, id: OrderId) -> Option<Price> {
        self.core
            .open_orders(&acct())
            .find(|o| o.id == id)
            .and_then(|o| match o.kind {
                OrderKind::Stop { trigger } => Some(trigger),
                _ => None,
            })
    }

    fn denied(&mut self, side: Side, qty: i64) -> String {
        let r = self
            .order(side, qty, OrderKind::Limit { price: px(5990.00) })
            .expect_err("denied");
        assert_eq!(r.code, RejectCode::Guardrail, "{r:?}");
        r.message
    }

    /// A losing round trip of `qty` (buy the ask, sell the bid, fees).
    fn losing_trade(&mut self, qty: i64) {
        self.market_fill(Side::Buy, qty);
        self.market_fill(Side::Sell, qty);
    }

    /// A winning round trip of one lot: buy, the market rises 5 points, sell.
    fn winning_trade(&mut self) {
        self.market_fill(Side::Buy, 1);
        self.book_at(6005.00, 6005.25);
        self.market_fill(Side::Sell, 1);
        self.book_at(5999.75, 6000.25);
    }
}

fn refused(r: Result<(), Reject>, msg: &str) {
    let e = r.expect_err("refused");
    assert_eq!(e.code, RejectCode::Guardrail, "{e:?}");
    assert_eq!(e.message, msg);
}

// ---- ratchet-only stops ------------------------------------------------------------------

#[test]
fn a_longs_stop_only_moves_up() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    assert_eq!(r.position(), 2);
    let stop = r.stop_exit(Side::Sell, 2, 5995.00);
    refused(r.modify(stop, None, Some(5994.75)), WIDER);
    assert_eq!(r.trigger_of(stop), Some(px(5995.00)), "unchanged");
    r.modify(stop, None, Some(5997.00)).expect("toward profit");
    r.wait(LAT);
    assert_eq!(r.trigger_of(stop), Some(px(5997.00)));
    refused(r.modify(stop, None, Some(5996.00)), WIDER);
    r.modify(stop, None, Some(5997.00)).expect("the same price");
    // Breakeven once the market is past it: a tightening.
    r.book_at(6010.00, 6010.25);
    r.modify(stop, None, Some(6000.25)).expect("breakeven");
    r.wait(LAT);
    assert_eq!(r.trigger_of(stop), Some(px(6000.25)));
    refused(r.modify(stop, None, Some(5999.00)), WIDER);
}

#[test]
fn a_second_modify_before_the_first_is_answered_cant_widen() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    let stop = r.stop_exit(Side::Sell, 2, 5995.00);
    r.modify(stop, None, Some(5998.00)).expect("toward profit");
    // Still 5995 on the order until the broker answers: 5996 would undo most of the move.
    assert_eq!(r.trigger_of(stop), Some(px(5995.00)));
    refused(r.modify(stop, None, Some(5996.00)), WIDER);
    r.modify(stop, None, Some(5999.00))
        .expect("further toward profit");
    r.wait(LAT);
    assert_eq!(r.trigger_of(stop), Some(px(5999.00)));
    refused(r.modify(stop, None, Some(5998.00)), WIDER);
}

#[test]
fn a_refused_move_never_freezes_the_stop() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    let stop = r.stop_exit(Side::Sell, 2, 5995.00);
    // At the market (bid 5999.75): refused as crossing it, not by the ratchet.
    let e = r
        .modify(stop, None, Some(6000.25))
        .expect_err("across the market");
    assert_eq!(e.code, RejectCode::Invalid, "{e:?}");
    // Off the tick grid: refused too.
    let e = r
        .modify(stop, None, Some(5998.10))
        .expect_err("off the grid");
    assert_eq!(e.code, RejectCode::Invalid, "{e:?}");
    // A smaller tightening still goes.
    r.modify(stop, None, Some(5998.00)).expect("toward profit");
    r.wait(LAT);
    assert_eq!(r.trigger_of(stop), Some(px(5998.00)));
    // Answered: judged against the order's own trigger again.
    r.modify(stop, None, Some(5998.50)).expect("toward profit");
}

#[test]
fn an_unacknowledged_stop_is_no_cover() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    let old = r.stop_exit(Side::Sell, 2, 5995.00);
    // The tighter replacement is sent, not yet acknowledged.
    r.order(
        Side::Sell,
        2,
        OrderKind::Stop {
            trigger: px(5997.00),
        },
    )
    .unwrap();
    refused(r.cancel(old), CANCEL);
    r.wait(LAT);
    r.cancel(old).expect("acknowledged now");
}

#[test]
fn a_shorts_stop_only_moves_down() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Sell, 2);
    assert_eq!(r.position(), -2);
    let stop = r.stop_exit(Side::Buy, 2, 6005.00);
    refused(r.modify(stop, None, Some(6005.25)), WIDER);
    r.modify(stop, None, Some(6003.00)).expect("toward profit");
    r.wait(LAT);
    assert_eq!(r.trigger_of(stop), Some(px(6003.00)));
    refused(r.modify(stop, None, Some(6004.00)), WIDER);
}

#[test]
fn off_by_default_and_flat_stops_move_freely() {
    let mut r = Rig::new(Guardrails::default());
    r.market_fill(Side::Buy, 1);
    let stop = r.stop_exit(Side::Sell, 1, 5995.00);
    r.modify(stop, None, Some(5990.00)).expect("no ratchet");
    r.cancel(stop).expect("no ratchet");
    // On, but flat: a buy-stop entry is no protection, it moves either way.
    let mut r = Rig::new(ratchet());
    let entry = r.rest(
        Side::Buy,
        1,
        OrderKind::Stop {
            trigger: px(6005.00),
        },
    );
    r.modify(entry, None, Some(6008.00))
        .expect("flat: an entry");
    r.modify(entry, None, Some(6003.00))
        .expect("flat: an entry");
    r.cancel(entry).expect("flat: an entry");
}

#[test]
fn a_protective_stop_cancel_is_refused_unless_covered_by_one_as_tight() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    let old = r.stop_exit(Side::Sell, 2, 5995.00);
    refused(r.cancel(old), CANCEL);
    assert!(r.is_open(old));
    // A wider replacement doesn't cover it.
    let wide = r.rest(
        Side::Sell,
        2,
        OrderKind::Stop {
            trigger: px(5990.00),
        },
    );
    refused(r.cancel(old), CANCEL);
    // The wider one may go: the tighter old one still covers the position.
    r.cancel(wide).expect("the old stop covers");
    r.wait(LAT);
    // A tighter replacement first, then the old one goes.
    let tight = r.rest(
        Side::Sell,
        2,
        OrderKind::Stop {
            trigger: px(5997.00),
        },
    );
    r.cancel(old).expect("the tighter stop covers");
    r.wait(LAT);
    assert!(!r.is_open(old));
    // The replacement is now the last stop: it stays.
    refused(r.cancel(tight), CANCEL);
    // A non-stop order on the exit side cancels freely.
    let target = r.rest(Side::Sell, 1, OrderKind::Limit { price: px(6010.00) });
    r.cancel(target).expect("a target is no stop");
}

#[test]
fn a_stop_never_shrinks_below_the_position() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    // A plain (not reduce-only) stop no larger than the position protects it too.
    let stop = r.rest(
        Side::Sell,
        2,
        OrderKind::Stop {
            trigger: px(5995.00),
        },
    );
    refused(r.modify(stop, Some(1), None), SHRINK);
    refused(r.modify(stop, Some(1), Some(5996.00)), SHRINK);
    // Growing past the position doesn't take it out of the ratchet.
    r.modify(stop, Some(3), None).expect("more cover");
    r.wait(LAT);
    refused(r.modify(stop, None, Some(5990.00)), WIDER);
    refused(r.cancel(stop), CANCEL);
    r.modify(stop, Some(2), None)
        .expect("still covers the position");
    r.wait(LAT);
    // A scale-out: the position shrinks, and the stop may follow it down; still ratcheted.
    r.market_fill(Side::Sell, 1);
    assert_eq!(r.position(), 1);
    refused(r.modify(stop, None, Some(5990.00)), WIDER);
    r.modify(stop, Some(1), None).expect("matches the position");
}

#[test]
fn a_stop_may_shrink_and_tighten_while_another_covers() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    // Plain stops: two reduce-only exits of the whole position wouldn't both be taken.
    let stop = |t: f64| OrderKind::Stop { trigger: px(t) };
    let a = r.rest(Side::Sell, 2, stop(5995.00));
    let b = r.rest(Side::Sell, 2, stop(5996.00));
    assert!(r.is_open(a) && r.is_open(b));
    // B alone covers the position, tighter than A was.
    r.modify(a, Some(1), Some(5997.00))
        .expect("the other stop covers");
}

#[test]
fn flatten_reverse_and_cancel_all_always_work() {
    // Cancel All: everything else goes, the stop stays.
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 1);
    let stop = r.stop_exit(Side::Sell, 1, 5995.00);
    let add = r.rest(Side::Buy, 1, OrderKind::Limit { price: px(5990.00) });
    let ids = r
        .cmd(Command::CancelAll {
            account: acct(),
            contract: Some(es()),
        })
        .expect("cancel all");
    assert_eq!(ids, vec![add]);
    r.wait(LAT);
    assert!(r.is_open(stop) && !r.is_open(add));
    // Flatten: closes and takes the stop with it.
    r.cmd(Command::Flatten {
        account: acct(),
        contract: Some(es()),
    })
    .expect("flatten");
    r.wait(LAT);
    r.wait(LAT);
    assert_eq!(r.position(), 0);
    assert!(!r.is_open(stop), "flat: the stop is gone");
    // Flat: Cancel All takes stops too.
    let s2 = r.rest(
        Side::Sell,
        1,
        OrderKind::Stop {
            trigger: px(5990.00),
        },
    );
    r.cmd(Command::CancelAll {
        account: acct(),
        contract: None,
    })
    .expect("cancel all");
    r.wait(LAT);
    assert!(!r.is_open(s2));

    // Reverse: long 1 with its stop → short 1.
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 1);
    let stop = r.stop_exit(Side::Sell, 1, 5995.00);
    r.cmd(Command::Reverse {
        account: acct(),
        contract: es(),
        take_profit: None,
        stop_loss: None,
    })
    .expect("reverse");
    for _ in 0..5 {
        r.wait(LAT);
    }
    assert_eq!(r.position(), -1);
    assert!(!r.is_open(stop));
}

#[test]
fn a_brackets_stop_ratchets_and_its_target_fill_ends_it() {
    let mut r = Rig::new(ratchet());
    r.cmd(Command::PlaceBracket(BracketSpec {
        entry: Rig::spec(Side::Buy, 1, OrderKind::Market),
        take_profit: Some(px(6004.00)),
        stop_loss: Some(px(5996.00)),
    }))
    .expect("bracket");
    r.wait(LAT);
    r.wait(LAT);
    assert_eq!(r.position(), 1);
    let stop = r
        .core
        .open_orders(&acct())
        .find(|o| matches!(o.kind, OrderKind::Stop { .. }))
        .map(|o| o.id)
        .expect("the bracket's stop");
    refused(r.modify(stop, None, Some(5995.00)), WIDER);
    refused(r.cancel(stop), CANCEL);
    r.modify(stop, None, Some(5998.00)).expect("tighter");
    r.wait(LAT);
    // The target fills: the one-cancels-other pair takes the stop.
    r.book_at(6004.50, 6004.75);
    r.print(6004.50);
    r.wait(LAT);
    r.wait(LAT);
    assert_eq!(r.position(), 0);
    assert!(!r.is_open(stop));
}

#[test]
fn a_position_bracket_never_replaces_a_tighter_stop() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    // Two stops: not adopted as the pair, so the switch replaces them.
    r.stop_exit(Side::Sell, 1, 5998.00);
    r.stop_exit(Side::Sell, 1, 5997.00);
    let wide = Command::SetBracketMode {
        account: acct(),
        contract: es(),
        mode: BracketMode::Position {
            stop_ticks: 40,
            target_ticks: 40,
        },
        replace: true,
    };
    let e = r.cmd(wide).expect_err("10 points away: wider");
    assert_eq!(e.code, RejectCode::Guardrail, "{e:?}");
    // On, replacing wider stops: the pair's stop is tighter, it goes through.
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 2);
    r.stop_exit(Side::Sell, 1, 5985.00);
    r.stop_exit(Side::Sell, 1, 5984.00);
    r.cmd(Command::SetBracketMode {
        account: acct(),
        contract: es(),
        mode: BracketMode::Position {
            stop_ticks: 40,
            target_ticks: 40,
        },
        replace: true,
    })
    .expect("tighter than both");
    // Off: the wider switch goes through.
    let mut r = Rig::new(Guardrails::default());
    r.market_fill(Side::Buy, 2);
    r.stop_exit(Side::Sell, 1, 5998.00);
    r.stop_exit(Side::Sell, 1, 5997.00);
    r.cmd(Command::SetBracketMode {
        account: acct(),
        contract: es(),
        mode: BracketMode::Position {
            stop_ticks: 40,
            target_ticks: 40,
        },
        replace: true,
    })
    .expect("no ratchet");
}

#[test]
fn ratchet_on_is_at_once_off_waits_for_the_next_trade_date() {
    let mut r = Rig::new(Guardrails::default());
    r.market_fill(Side::Buy, 1);
    let stop = r.stop_exit(Side::Sell, 1, 5995.00);
    // Tighter: at once, on the stop already working.
    r.guard(ratchet()).unwrap();
    refused(r.modify(stop, None, Some(5994.00)), WIDER);
    // Looser: held back, mid-trade.
    r.guard(Guardrails::default()).unwrap();
    refused(r.modify(stop, None, Some(5994.00)), WIDER);
    refused(r.cancel(stop), CANCEL);
    let g = r.core.guardrails(&acct()).unwrap();
    assert!(g.active.ratchet_stops);
    assert_eq!(g.pending, Some(Guardrails::default()));
    // The next trade date: off.
    r.t = UtcMillis::parse_iso("2026-11-11T15:00:00Z").unwrap().0;
    r.book_at(5999.75, 6000.25);
    r.modify(stop, None, Some(5994.00)).expect("off now");
}

#[test]
fn the_cores_own_commands_pass_the_ratchet() {
    let mut r = Rig::new(ratchet());
    r.market_fill(Side::Buy, 1);
    let stop = r.stop_exit(Side::Sell, 1, 5995.00);
    r.cmd_from(
        Source::Rule,
        Command::CancelOrder {
            account: acct(),
            order: stop,
        },
    )
    .expect("a rule's cancel");
    // Automated sources manage their own exits.
    let s2 = r.stop_exit(Side::Sell, 1, 5995.00);
    r.cmd_from(
        Source::Api,
        Command::ModifyOrder {
            account: acct(),
            order: s2,
            qty: None,
            price: Some(px(5994.00)),
            move_bracket: false,
        },
    )
    .expect("automated: its own exits");
    r.wait(LAT);
    // A person's source, any of them, is held to it.
    for src in [Source::Dom, Source::Hotkey, Source::Palette, Source::Test] {
        let e = r
            .cmd_from(
                src,
                Command::ModifyOrder {
                    account: acct(),
                    order: s2,
                    qty: None,
                    price: Some(px(5990.00)),
                    move_bracket: false,
                },
            )
            .expect_err("held");
        assert_eq!(e.message, WIDER, "{src:?}");
    }
}

// ---- the pause after a loss --------------------------------------------------------------

#[test]
fn a_loss_pauses_entries_then_they_resume_on_time() {
    let mut r = Rig::new(Guardrails {
        loss_cooldown_secs: Some(30),
        ..Default::default()
    });
    r.losing_trade(1);
    assert_eq!(r.core.guard_state(&acct()), GuardState::Cooldown);
    assert_eq!(
        r.denied(Side::Buy, 1),
        "Cooldown: after a losing trade, 1 min left"
    );
    // Exits pass: a position opened before... none here; Flatten and Cancel All do.
    r.cmd(Command::Flatten {
        account: acct(),
        contract: None,
    })
    .expect("flatten");
    r.cmd(Command::CancelAll {
        account: acct(),
        contract: None,
    })
    .expect("cancel all");
    let until = r.core.next_wake().expect("wakes for its end");
    r.wait(until.0 - r.t - 1);
    r.denied(Side::Buy, 1);
    r.wait(1);
    assert_eq!(r.core.guard_state(&acct()), GuardState::Active);
    r.order(Side::Buy, 1, OrderKind::Limit { price: px(5990.00) })
        .expect("resumed");
}

#[test]
fn a_win_never_pauses() {
    let mut r = Rig::new(Guardrails {
        loss_cooldown_secs: Some(30),
        ..Default::default()
    });
    r.winning_trade();
    assert_eq!(r.core.guard_state(&acct()), GuardState::Active);
    r.order(Side::Buy, 1, OrderKind::Limit { price: px(5990.00) })
        .expect("no pause");
}

#[test]
fn the_pause_and_the_streak_cooldown_the_longer_holds() {
    let mut r = Rig::new(Guardrails {
        loss_cooldown_secs: Some(30),
        losing_streak: Some(LosingStreak {
            losses: 2,
            cooldown_min: 5,
        }),
        ..Default::default()
    });
    r.losing_trade(1);
    let first = r.core.next_wake().unwrap();
    assert!(first.0 - r.t <= 30 * SEC);
    r.wait(30 * SEC);
    r.losing_trade(1);
    // Both: the streak's 5 minutes, not the 30 seconds.
    let until = r.core.next_wake().unwrap();
    assert!(until.0 - r.t > 4 * MIN, "{}", until.0 - r.t);
    assert_eq!(
        r.denied(Side::Buy, 1),
        "Cooldown: 2 losses in a row, 5 min left"
    );
    r.wait(31 * SEC);
    assert_eq!(r.core.guard_state(&acct()), GuardState::Cooldown, "still");
}

#[test]
fn a_shorter_pause_waits_for_the_next_trade_date() {
    let mut r = Rig::new(Guardrails {
        loss_cooldown_secs: Some(120),
        ..Default::default()
    });
    r.guard(Guardrails {
        loss_cooldown_secs: Some(30),
        ..Default::default()
    })
    .unwrap();
    r.losing_trade(1);
    let until = r.core.next_wake().unwrap();
    assert!(until.0 - r.t > 100 * SEC, "still 2 minutes today");
    // A longer one applies at once.
    r.wait(until.0 - r.t);
    r.guard(Guardrails {
        loss_cooldown_secs: Some(300),
        ..Default::default()
    })
    .unwrap();
    r.losing_trade(1);
    let until = r.core.next_wake().unwrap();
    assert!(until.0 - r.t > 4 * MIN);
}

// ---- size after a loss -------------------------------------------------------------------

#[test]
fn after_a_loss_size_is_capped_until_a_win() {
    let mut r = Rig::new(Guardrails {
        post_loss_max_qty: Some(1),
        ..Default::default()
    });
    r.order(Side::Buy, 3, OrderKind::Limit { price: px(5990.00) })
        .expect("no loss yet: any size");
    r.cmd(Command::CancelAll {
        account: acct(),
        contract: None,
    })
    .unwrap();
    r.wait(LAT);
    r.losing_trade(3);
    let msg = "After a loss: size is capped at 1 until a winning trade";
    assert_eq!(r.denied(Side::Buy, 2), msg);
    assert_eq!(r.denied(Side::Sell, 2), msg);
    // One lot passes; adding to it doesn't (worst case with open orders).
    r.market_fill(Side::Buy, 1);
    assert_eq!(r.denied(Side::Buy, 1), msg);
    // A reversal past the cap is an entry; the exit itself isn't.
    assert_eq!(r.denied(Side::Sell, 3), msg);
    r.book_at(6005.00, 6005.25);
    r.market_fill(Side::Sell, 1);
    assert_eq!(r.position(), 0);
    // That was a win: the cap is gone.
    r.book_at(5999.75, 6000.25);
    r.order(Side::Buy, 3, OrderKind::Limit { price: px(5990.00) })
        .expect("after a win: any size");
}

#[test]
fn the_size_cap_ends_with_the_trade_date_and_a_modify_is_held_to_it() {
    let mut r = Rig::new(Guardrails {
        post_loss_max_qty: Some(1),
        ..Default::default()
    });
    let resting = r.rest(Side::Buy, 1, OrderKind::Limit { price: px(5990.00) });
    r.losing_trade(1);
    let e = r
        .modify(resting, Some(2), None)
        .expect_err("more is an entry");
    assert_eq!(e.code, RejectCode::Guardrail);
    r.t = UtcMillis::parse_iso("2026-11-11T15:00:00Z").unwrap().0;
    r.book_at(5999.75, 6000.25);
    r.modify(resting, Some(3), None).expect("a new trade date");
}

#[test]
fn a_tighter_cap_applies_at_once_a_looser_one_tomorrow() {
    let mut r = Rig::new(Guardrails {
        post_loss_max_qty: Some(2),
        ..Default::default()
    });
    r.losing_trade(1);
    r.order(Side::Buy, 2, OrderKind::Limit { price: px(5990.00) })
        .expect("2 of 2");
    r.cmd(Command::CancelAll {
        account: acct(),
        contract: None,
    })
    .unwrap();
    r.wait(LAT);
    r.guard(Guardrails {
        post_loss_max_qty: Some(1),
        ..Default::default()
    })
    .unwrap();
    r.denied(Side::Buy, 2);
    r.guard(Guardrails {
        post_loss_max_qty: Some(5),
        ..Default::default()
    })
    .unwrap();
    r.denied(Side::Buy, 2);
    let g = r.core.guardrails(&acct()).unwrap();
    assert_eq!(g.active.post_loss_max_qty, Some(1));
    assert_eq!(
        g.pending.as_ref().and_then(|p| p.post_loss_max_qty),
        Some(5)
    );
}

#[test]
fn old_guardrails_load_without_the_new_fields_and_new_ones_round_trip() {
    let old: Guardrails = serde_json::from_str(r#"{"max_position":3}"#).unwrap();
    assert!(!old.ratchet_stops);
    assert_eq!(old.loss_cooldown_secs, None);
    assert_eq!(old.post_loss_max_qty, None);
    // Off: not written.
    assert_eq!(
        serde_json::to_string(&old).unwrap(),
        r#"{"max_position":3}"#
    );
    let g = Guardrails {
        ratchet_stops: true,
        loss_cooldown_secs: Some(60),
        post_loss_max_qty: Some(1),
        ..Default::default()
    };
    let s = serde_json::to_string(&g).unwrap();
    assert_eq!(
        s,
        r#"{"ratchet_stops":true,"loss_cooldown_secs":60,"post_loss_max_qty":1}"#
    );
    assert_eq!(serde_json::from_str::<Guardrails>(&s).unwrap(), g);
}
