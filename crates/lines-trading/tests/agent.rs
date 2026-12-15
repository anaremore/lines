//! Deterministic M2 agent-gate tests against `PaperBroker` (decision 0040).
//!
//! Verifies fail-closed `AgentLimits`, paper/sim-only enforcement (`AccountKind::Unknown` treated
//! as live), forbidden commands, rate limits, daily-loss auto-stop, and `Command::StopAgent`.

use std::time::Instant;

use lines_core::{ContractKey, Month, Price, Qty, UtcMillis};
use lines_feed::catalog;
use lines_trading::extension::AccountKind;
use lines_trading::{
    AccountConfig, AccountId, AgentId, AgentLimits, AgentState, BracketSpec, Command, Guardrails,
    MarketInput, Money, OrderKind, OrderSpec, PaperBroker, PaperConfig, RejectCode, Side, Source,
    StrategyId, TradingCore,
};

fn es_contract() -> ContractKey {
    ContractKey::monthly(catalog::ES, 2026, Month::new(12).unwrap())
}

fn es_setup() -> (TradingCore, AccountId, ContractKey, UtcMillis) {
    let mut broker = PaperBroker::new(PaperConfig {
        latency_ms: 0,
        check_sessions: false,
        ..PaperConfig::default()
    });
    let acct = AccountId::new("paper-1");
    broker.open_account(acct.clone(), Money::whole(50_000));
    let mut core = TradingCore::new(Box::new(broker));
    core.add_account(AccountConfig::paper("paper-1", 50_000), None);
    let contract = es_contract();
    let t0 = UtcMillis(1_760_000_000_000);
    // Feed a live trade at 6000.00 (ES scale = 100 -> Price(600_000)).
    core.market(
        t0,
        contract,
        &[MarketInput::Trade {
            time: t0,
            price: Price(600_000),
            qty: Qty(10),
        }],
    );
    (core, acct, contract, t0)
}

fn buy_limit(acct: &AccountId, contract: ContractKey, qty: i64, price: i64) -> Command {
    Command::PlaceOrder(OrderSpec {
        account: acct.clone(),
        contract,
        side: Side::Buy,
        qty: Qty(qty),
        kind: OrderKind::Limit {
            price: Price(price),
        },
    })
}

fn send(core: &mut TradingCore, now: UtcMillis, source: Source, cmd: Command) {
    core.submit(now, source, Instant::now(), cmd);
}

fn last_err(core: &mut TradingCore) -> lines_trading::Reject {
    core.drain()
        .into_iter()
        .rev()
        .find_map(|e| match e {
            lines_trading::Event::Command { result, .. } => result.err(),
            _ => None,
        })
        .expect("expected command rejection")
}

fn allow_es(core: &mut TradingCore, now: UtcMillis) {
    let limits = AgentLimits {
        allowed_products: vec![catalog::ES],
        ..AgentLimits::default()
    };
    send(core, now, Source::Dom, Command::SetAgentLimits { limits });
    assert_eq!(core.agent_limits().allowed_products, vec![catalog::ES]);
    let _ = core.drain();
}

#[test]
fn default_agent_limits_are_fail_closed() {
    let (mut core, acct, contract, t0) = es_setup();
    send(
        &mut core,
        t0,
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_500),
    );
    let err = last_err(&mut core);
    assert_eq!(err.code, RejectCode::Agent);
    assert!(err.message.contains("allowed_products"), "{err:?}");
}

#[test]
fn live_and_unknown_accounts_are_always_rejected() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);

    // Explicitly mark as Live -> rejected.
    core.set_account_kind(acct.clone(), AccountKind::Live);
    send(
        &mut core,
        t0,
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_500),
    );
    assert_eq!(last_err(&mut core).code, RejectCode::Agent);

    // Explicitly mark as Unknown -> treated as live and rejected (decision 0040 §4).
    core.set_account_kind(acct.clone(), AccountKind::Unknown);
    send(
        &mut core,
        t0,
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_500),
    );
    assert_eq!(last_err(&mut core).code, RejectCode::Agent);

    // Simulated -> accepted.
    core.set_account_kind(acct.clone(), AccountKind::Simulated);
    send(
        &mut core,
        t0,
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_500),
    );
    let ok = core
        .drain()
        .into_iter()
        .find_map(|e| match e {
            lines_trading::Event::Command { result, .. } => Some(result.is_ok()),
            _ => None,
        })
        .unwrap();
    assert!(ok, "simulated account must be allowed");
}

#[test]
fn max_order_qty_max_position_max_notional_and_rate_limits_enforce() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);

    // 1. max_order_qty = 1 -> qty 2 rejected.
    send(
        &mut core,
        t0,
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 2, 599_500),
    );
    let err = last_err(&mut core);
    assert_eq!(err.code, RejectCode::Agent);
    assert!(err.message.contains("max_order_qty"), "{err:?}");

    // 2. max_position = 2 -> 2 open buy orders ok, 3rd buy order rejected.
    send(
        &mut core,
        t0,
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_500),
    );
    send(
        &mut core,
        UtcMillis(t0.0 + 100),
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_400),
    );
    let _ = core.drain();
    send(
        &mut core,
        UtcMillis(t0.0 + 200),
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_300),
    );
    let err = last_err(&mut core);
    assert_eq!(err.code, RejectCode::Agent);
    assert!(err.message.contains("max_position"), "{err:?}");

    // 3. max_notional -> tighten to $100,000; 1 ES @ 6000 * $50 = $300,000 -> rejected.
    send(
        &mut core,
        UtcMillis(t0.0 + 300),
        Source::Dom,
        Command::CancelAll {
            account: acct.clone(),
            contract: None,
        },
    );
    send(
        &mut core,
        UtcMillis(t0.0 + 300),
        Source::Dom,
        Command::SetAgentLimits {
            limits: AgentLimits {
                allowed_products: vec![catalog::ES],
                max_notional: Money::whole(100_000),
                ..AgentLimits::default()
            },
        },
    );
    let _ = core.drain();
    send(
        &mut core,
        UtcMillis(t0.0 + 400),
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_500),
    );
    let err = last_err(&mut core);
    assert_eq!(err.code, RejectCode::Agent);
    assert!(err.message.contains("max_notional"), "{err:?}");

    // 4. max_submits_per_min -> set to 2; 2 submits already recorded in last 60s -> next rejected.
    send(
        &mut core,
        UtcMillis(t0.0 + 500),
        Source::Dom,
        Command::SetAgentLimits {
            limits: AgentLimits {
                allowed_products: vec![catalog::ES],
                max_submits_per_min: 2,
                ..AgentLimits::default()
            },
        },
    );
    let _ = core.drain();
    send(
        &mut core,
        UtcMillis(t0.0 + 600),
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 599_500),
    );
    let err = last_err(&mut core);
    assert_eq!(err.code, RejectCode::Agent);
    assert!(err.message.contains("max_submits_per_min"), "{err:?}");
}

#[test]
fn daily_loss_breach_trips_stop_agent_and_blocks_new_orders() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);

    // Agent buys 1 ES market @ 6000.00.
    send(
        &mut core,
        t0,
        Source::Agent(AgentId(1)),
        Command::PlaceOrder(OrderSpec {
            account: acct.clone(),
            contract,
            side: Side::Buy,
            qty: Qty(1),
            kind: OrderKind::Market,
        }),
    );
    // Market drops 12 points (-$600, breaching $500 default max_daily_loss).
    let t1 = UtcMillis(t0.0 + 1_000);
    core.market(
        t1,
        contract,
        &[MarketInput::Trade {
            time: t1,
            price: Price(598_800),
            qty: Qty(5),
        }],
    );
    // Agent sells 1 ES market @ 5988.00 -> realises -$600 -> auto-trips StopAgent!
    send(
        &mut core,
        t1,
        Source::Agent(AgentId(1)),
        Command::PlaceOrder(OrderSpec {
            account: acct.clone(),
            contract,
            side: Side::Sell,
            qty: Qty(1),
            kind: OrderKind::Market,
        }),
    );
    assert!(
        matches!(core.agent_state(), AgentState::Stopped { .. }),
        "daily loss breach must trip StopAgent: {:?}",
        core.agent_state()
    );

    // Subsequent agent order is blocked.
    let _ = core.drain();
    send(
        &mut core,
        UtcMillis(t1.0 + 1_000),
        Source::Agent(AgentId(1)),
        buy_limit(&acct, contract, 1, 598_000),
    );
    assert_eq!(last_err(&mut core).code, RejectCode::Agent);

    // Agent cannot resume itself.
    send(
        &mut core,
        UtcMillis(t1.0 + 2_000),
        Source::Agent(AgentId(1)),
        Command::ResumeAgent { id: None },
    );
    assert_eq!(last_err(&mut core).code, RejectCode::Agent);
}

#[test]
fn forbidden_commands_are_rejected_from_agent_and_stop_agent_is_always_allowed() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);

    let forbidden = vec![
        Command::ArmStrategy { id: StrategyId(1) },
        Command::SetGuardrails {
            account: acct.clone(),
            guardrails: Guardrails::default(),
        },
        Command::SetRules {
            account: acct.clone(),
            rules: None,
        },
        Command::SetMaxOrderQty {
            account: acct.clone(),
            max: Some(100),
        },
        Command::ResetPaper {
            account: acct.clone(),
            clear_journal: false,
        },
        Command::Reverse {
            account: acct.clone(),
            contract,
            stop_loss: None,
            take_profit: None,
        },
        Command::SetAgentLimits {
            limits: AgentLimits::default(),
        },
        Command::ResumeAgent { id: None },
    ];
    for cmd in forbidden {
        send(&mut core, t0, Source::Agent(AgentId(1)), cmd);
        assert_eq!(last_err(&mut core).code, RejectCode::Agent);
    }

    // StopAgent is always_allowed.
    let stop = Command::StopAgent {
        id: None,
        flatten: false,
    };
    assert!(stop.always_allowed());
    send(&mut core, t0, Source::Agent(AgentId(1)), stop);
    assert!(matches!(core.agent_state(), AgentState::Stopped { .. }));
}

fn bracket(
    acct: &AccountId,
    contract: ContractKey,
    side: Side,
    entry: i64,
    stop: i64,
    target: i64,
) -> Command {
    Command::PlaceBracket(BracketSpec {
        entry: OrderSpec {
            account: acct.clone(),
            contract,
            side,
            qty: Qty(1),
            kind: OrderKind::Limit {
                price: Price(entry),
            },
        },
        stop_loss: Some(Price(stop)),
        take_profit: Some(Price(target)),
    })
}

fn last_ok(core: &mut TradingCore) -> bool {
    core.drain()
        .into_iter()
        .rev()
        .find_map(|e| match e {
            lines_trading::Event::Command { result, .. } => Some(result.is_ok()),
            _ => None,
        })
        .expect("expected a command result")
}

#[test]
fn agent_bracket_legs_must_sit_on_the_protective_side_of_the_entry() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    let agent = Source::Agent(AgentId(1));

    // Buy: stop above the entry is inverted.
    send(
        &mut core,
        t0,
        agent,
        bracket(&acct, contract, Side::Buy, 599_500, 600_500, 600_500),
    );
    let err = last_err(&mut core);
    assert_eq!(err.code, RejectCode::Agent);
    assert!(err.message.contains("stop loss must be below"), "{err:?}");

    // Buy: target below the entry is inverted.
    send(
        &mut core,
        t0,
        agent,
        bracket(&acct, contract, Side::Buy, 599_500, 599_000, 599_000),
    );
    let err = last_err(&mut core);
    assert!(err.message.contains("take profit must be above"), "{err:?}");

    // Sell: legs mirrored the buy way are inverted.
    send(
        &mut core,
        t0,
        agent,
        bracket(&acct, contract, Side::Sell, 600_500, 600_000, 601_000),
    );
    let err = last_err(&mut core);
    assert!(err.message.contains("stop loss must be above"), "{err:?}");

    // Equal to the entry is refused too.
    send(
        &mut core,
        t0,
        agent,
        bracket(&acct, contract, Side::Buy, 599_500, 599_500, 600_000),
    );
    assert_eq!(last_err(&mut core).code, RejectCode::Agent);

    // A market entry's legs must still be in order.
    send(
        &mut core,
        t0,
        agent,
        Command::PlaceBracket(BracketSpec {
            entry: OrderSpec {
                account: acct.clone(),
                contract,
                side: Side::Buy,
                qty: Qty(1),
                kind: OrderKind::Market,
            },
            stop_loss: Some(Price(601_000)),
            take_profit: Some(Price(599_000)),
        }),
    );
    let err = last_err(&mut core);
    assert!(err.message.contains("inverted"), "{err:?}");

    // Correct buy and sell brackets pass the gate.
    send(
        &mut core,
        t0,
        agent,
        bracket(&acct, contract, Side::Buy, 599_500, 599_000, 600_000),
    );
    assert!(last_ok(&mut core), "a protective buy bracket is accepted");
    send(
        &mut core,
        UtcMillis(t0.0 + 100),
        Source::Dom,
        Command::CancelAll {
            account: acct.clone(),
            contract: None,
        },
    );
    let _ = core.drain();
    send(
        &mut core,
        UtcMillis(t0.0 + 200),
        agent,
        bracket(&acct, contract, Side::Sell, 600_500, 601_000, 600_000),
    );
    assert!(last_ok(&mut core), "a protective sell bracket is accepted");
}

fn market_bracket(
    acct: &AccountId,
    contract: ContractKey,
    side: Side,
    stop: Option<i64>,
    target: Option<i64>,
) -> Command {
    Command::PlaceBracket(BracketSpec {
        entry: OrderSpec {
            account: acct.clone(),
            contract,
            side,
            qty: Qty(1),
            kind: OrderKind::Market,
        },
        stop_loss: stop.map(Price),
        take_profit: target.map(Price),
    })
}

#[test]
fn agent_market_bracket_legs_must_sit_on_the_protective_side_of_the_live_mark() {
    // The live mark is the last trade, 6000.00.
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    let agent = Source::Agent(AgentId(1));
    let refused = [
        // Buy: the stop at or above the market, in order with its target, still fills at once.
        (
            Side::Buy,
            Some(600_100),
            Some(601_000),
            "stop loss must be below",
        ),
        (Side::Buy, Some(600_000), None, "stop loss must be below"),
        // Buy: the target the market already passed.
        (
            Side::Buy,
            Some(599_000),
            Some(599_900),
            "take profit must be above",
        ),
        (Side::Buy, None, Some(600_000), "take profit must be above"),
        // Sell: mirrored.
        (Side::Sell, Some(599_900), None, "stop loss must be above"),
        (
            Side::Sell,
            Some(601_000),
            Some(600_100),
            "take profit must be below",
        ),
    ];
    for (i, (side, stop, target, why)) in refused.into_iter().enumerate() {
        send(
            &mut core,
            UtcMillis(t0.0 + i as i64 * 10),
            agent,
            market_bracket(&acct, contract, side, stop, target),
        );
        let err = last_err(&mut core);
        assert_eq!(err.code, RejectCode::Agent, "{side:?} {stop:?} {target:?}");
        assert!(err.message.contains(why), "{why}: {err:?}");
        assert!(err.message.contains("live market"), "{err:?}");
    }
    send(
        &mut core,
        UtcMillis(t0.0 + 1_000),
        agent,
        market_bracket(&acct, contract, Side::Buy, Some(599_000), Some(601_000)),
    );
    assert!(
        last_ok(&mut core),
        "a protective market bracket is accepted"
    );
}
