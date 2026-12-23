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
    es_setup_with_fee(Money::ZERO)
}

fn es_setup_with_fee(fee: Money) -> (TradingCore, AccountId, ContractKey, UtcMillis) {
    let mut broker = PaperBroker::new(PaperConfig {
        latency_ms: 0,
        check_sessions: false,
        default_fee: fee,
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

/// Growing a resting order is checked like placing what it adds: five 1-lot buys reach
/// max_position 5, and growing one to 5 lots (within max_order_qty) is refused; a quantity-only
/// change is checked against max_notional at the order's own price.
#[test]
fn an_agent_modify_never_grows_past_max_position_or_notional() {
    let (mut core, acct, contract, t0) = es_setup();
    let limits = |notional: i64| AgentLimits {
        allowed_products: vec![catalog::ES],
        max_order_qty: 5,
        max_position: 5,
        max_notional: Money::whole(notional),
        max_submits_per_min: 100,
        max_modifies_per_min: 100,
        ..AgentLimits::default()
    };
    send(
        &mut core,
        t0,
        Source::Dom,
        Command::SetAgentLimits {
            limits: limits(10_000_000),
        },
    );
    let _ = core.drain();
    let mut ids = Vec::new();
    for i in 0..5 {
        send(
            &mut core,
            UtcMillis(t0.0 + i),
            Source::Agent(AgentId(1)),
            buy_limit(&acct, contract, 1, 599_000 - i * 25),
        );
        ids.extend(core.drain().into_iter().find_map(|e| match e {
            lines_trading::Event::Command { result: Ok(o), .. } => Some(o[0]),
            _ => None,
        }));
    }
    assert_eq!(ids.len(), 5, "five 1-lot buys reach max_position");
    let grow = |order, qty| Command::ModifyOrder {
        account: acct.clone(),
        order,
        qty: Some(Qty(qty)),
        price: None,
        move_bracket: false,
    };
    send(
        &mut core,
        UtcMillis(t0.0 + 10),
        Source::Agent(AgentId(1)),
        grow(ids[0], 5),
    );
    let err = last_err(&mut core);
    assert_eq!(err.code, RejectCode::Agent);
    assert!(err.message.contains("max_position"), "{err:?}");
    // With the others cancelled, growing the one left to 5 fits max_position...
    for id in &ids[1..] {
        send(
            &mut core,
            UtcMillis(t0.0 + 20),
            Source::Agent(AgentId(1)),
            Command::CancelOrder {
                account: acct.clone(),
                order: *id,
            },
        );
    }
    let _ = core.drain();
    // ...but not a notional cap of $1,000,000 (5 × 5990 × $50 = $1,497,500), judged at the
    // order's own price though only its size changes.
    send(
        &mut core,
        UtcMillis(t0.0 + 30),
        Source::Dom,
        Command::SetAgentLimits {
            limits: limits(1_000_000),
        },
    );
    let _ = core.drain();
    send(
        &mut core,
        UtcMillis(t0.0 + 40),
        Source::Agent(AgentId(1)),
        grow(ids[0], 5),
    );
    let err = last_err(&mut core);
    assert!(err.message.contains("max_notional"), "{err:?}");
    send(
        &mut core,
        UtcMillis(t0.0 + 50),
        Source::Agent(AgentId(1)),
        grow(ids[0], 3),
    );
    assert!(
        core.drain()
            .into_iter()
            .any(|e| matches!(e, lines_trading::Event::Command { result: Ok(_), .. })),
        "3 lots fit both"
    );
    // A tighter cap after the fact never refuses a shrink (3 lots are over $500,000).
    send(
        &mut core,
        UtcMillis(t0.0 + 60),
        Source::Dom,
        Command::SetAgentLimits {
            limits: limits(500_000),
        },
    );
    let _ = core.drain();
    send(
        &mut core,
        UtcMillis(t0.0 + 70),
        Source::Agent(AgentId(1)),
        grow(ids[0], 2),
    );
    assert!(
        core.drain()
            .into_iter()
            .any(|e| matches!(e, lines_trading::Event::Command { result: Ok(_), .. })),
        "a shrink still over the cap goes"
    );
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

fn market_order(acct: &AccountId, contract: ContractKey, side: Side, qty: i64) -> Command {
    Command::PlaceOrder(OrderSpec {
        account: acct.clone(),
        contract,
        side,
        qty: Qty(qty),
        kind: OrderKind::Market,
    })
}

fn trade_at(core: &mut TradingCore, t: UtcMillis, contract: ContractKey, price: i64) {
    core.market(
        t,
        contract,
        &[MarketInput::Trade {
            time: t,
            price: Price(price),
            qty: Qty(10),
        }],
    );
}

fn flatten(acct: &AccountId, contract: ContractKey) -> Command {
    Command::Flatten {
        account: acct.clone(),
        contract: Some(contract),
    }
}

fn stopped(core: &TradingCore) -> bool {
    matches!(core.agent_state(), AgentState::Stopped { .. })
}

const AGENT: Source = Source::Agent(AgentId(1));

/// Closing with Flatten counts like closing with an order, whoever flattens: a loss of $300
/// twice passes the $500 limit, though neither does alone.
#[test]
fn a_loss_closed_by_flatten_counts_toward_the_daily_limit() {
    for closer in [AGENT, Source::Dom, Source::Rule] {
        let (mut core, acct, contract, t0) = es_setup();
        allow_es(&mut core, t0);
        for round in 0..2 {
            let t = UtcMillis(t0.0 + round * 10_000);
            trade_at(&mut core, t, contract, 600_000);
            assert!(!stopped(&core), "{closer:?}: before round {round}");
            let buy = market_order(&acct, contract, Side::Buy, 1);
            send(&mut core, t, AGENT, buy);
            assert!(last_ok(&mut core), "{closer:?}: round {round}");
            let t = UtcMillis(t.0 + 1_000);
            trade_at(&mut core, t, contract, 599_400);
            send(&mut core, t, closer, flatten(&acct, contract));
            let _ = core.drain();
            // Back at the entry: a position still on the books would read as no loss.
            let t = UtcMillis(t.0 + 1_000);
            trade_at(&mut core, t, contract, 600_000);
        }
        assert!(stopped(&core), "{closer:?}: -$600 closed by Flatten");
    }
}

/// A closed position leaves nothing behind: a later StopAgent with flatten doesn't touch what
/// a person opened on the contract since.
#[test]
fn stop_agent_never_flattens_a_position_the_agent_already_closed() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    let buy = || market_order(&acct, contract, Side::Buy, 1);
    send(&mut core, t0, AGENT, buy());
    assert!(last_ok(&mut core));
    send(&mut core, t0, AGENT, flatten(&acct, contract));
    let _ = core.drain();
    send(&mut core, t0, Source::Dom, buy());
    assert!(last_ok(&mut core));
    assert_eq!(core.position(&acct, contract), 1);
    let stop = Command::StopAgent {
        id: None,
        flatten: true,
    };
    send(&mut core, t0, Source::Dom, stop);
    assert_eq!(core.position(&acct, contract), 1, "the person's");
}

/// A person's position on the same contract: the agent answers for its own lot only, and a
/// person reducing first takes their own.
#[test]
fn a_persons_lots_are_not_the_agents() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    let send_market = |core: &mut TradingCore, t, source, side| {
        send(core, t, source, market_order(&acct, contract, side, 1));
        assert!(last_ok(core), "{source:?} {side:?}");
    };
    // The person is long from 6000, the agent from 5991.
    send_market(&mut core, t0, Source::Dom, Side::Buy);
    let t1 = UtcMillis(t0.0 + 1_000);
    trade_at(&mut core, t1, contract, 599_100);
    send_market(&mut core, t1, AGENT, Side::Buy);
    // The person sells one, $600 down on it: the agent still holds its own.
    let t2 = UtcMillis(t0.0 + 2_000);
    trade_at(&mut core, t2, contract, 598_800);
    send_market(&mut core, t2, Source::Dom, Side::Sell);
    assert!(!stopped(&core), "the person's loss isn't the agent's");
    // The agent's own lot: 10.25 points down is past $500.
    let t3 = UtcMillis(t0.0 + 3_000);
    trade_at(&mut core, t3, contract, 598_075);
    send(&mut core, t3, Source::Dom, flatten(&acct, contract));
    assert!(stopped(&core), "the agent's lot lost over $500");
}

/// A bracket's stop closes the agent's entry: its loss counts too.
#[test]
fn a_loss_closed_by_a_bracket_stop_counts() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    let cmd = market_bracket(&acct, contract, Side::Buy, Some(598_900), None);
    send(&mut core, t0, AGENT, cmd);
    assert!(last_ok(&mut core));
    let t1 = UtcMillis(t0.0 + 1_000);
    trade_at(&mut core, t1, contract, 598_900);
    let t2 = UtcMillis(t0.0 + 2_000);
    trade_at(&mut core, t2, contract, 598_900);
    assert_eq!(core.position(&acct, contract), 0, "stopped out");
    assert!(stopped(&core), "-$550");
}

/// The same contract on two accounts: each position is valued from its own entry.
#[test]
fn open_pnl_uses_each_accounts_own_entry() {
    let mut broker = PaperBroker::new(PaperConfig {
        latency_ms: 0,
        check_sessions: false,
        ..PaperConfig::default()
    });
    let accts = ["paper-1", "paper-2"].map(AccountId::new);
    for a in &accts {
        broker.open_account(a.clone(), Money::whole(50_000));
    }
    let mut core = TradingCore::new(Box::new(broker));
    for a in &accts {
        core.add_account(AccountConfig::paper(&a.0, 50_000), None);
    }
    let contract = es_contract();
    let t0 = UtcMillis(1_760_000_000_000);
    allow_es(&mut core, t0);
    // Long from 6000 on one, from 5980 on the other.
    for (i, (a, price)) in accts.iter().zip([600_000, 598_000]).enumerate() {
        let t = UtcMillis(t0.0 + i as i64 * 1_000);
        trade_at(&mut core, t, contract, price);
        // The first is $1,000 down when the second buys: a wide limit until both are open.
        let limits = AgentLimits {
            allowed_products: vec![catalog::ES],
            max_daily_loss: Money::whole(5_000),
            ..AgentLimits::default()
        };
        send(
            &mut core,
            t,
            Source::Dom,
            Command::SetAgentLimits { limits },
        );
        send(&mut core, t, AGENT, market_order(a, contract, Side::Buy, 1));
        assert!(last_ok(&mut core));
    }
    allow_es(&mut core, t0);
    // At 5990: -$500 and +$500.
    let t = UtcMillis(t0.0 + 5_000);
    trade_at(&mut core, t, contract, 599_000);
    send(
        &mut core,
        t,
        AGENT,
        buy_limit(&accts[0], contract, 1, 598_000),
    );
    assert!(last_ok(&mut core), "flat overall");
    // At 5984: -$800 and +$200.
    let t = UtcMillis(t0.0 + 6_000);
    trade_at(&mut core, t, contract, 598_400);
    send(
        &mut core,
        t,
        AGENT,
        buy_limit(&accts[1], contract, 1, 598_000),
    );
    assert!(last_err(&mut core).message.contains("daily loss"));
}

/// Against a person's larger short: the agent's round trip counts as its own, so $300 lost on
/// one and $300 down on the next is past the limit.
#[test]
fn an_agents_trades_against_a_persons_position_count() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    let sell_two = market_order(&acct, contract, Side::Sell, 2);
    send(&mut core, t0, Source::Dom, sell_two);
    assert!(last_ok(&mut core));
    for (i, (price, side)) in [
        (600_000, Side::Buy),
        (599_400, Side::Sell),
        (600_000, Side::Buy),
    ]
    .into_iter()
    .enumerate()
    {
        let t = UtcMillis(t0.0 + i as i64 * 1_000);
        trade_at(&mut core, t, contract, price);
        send(&mut core, t, AGENT, market_order(&acct, contract, side, 1));
        assert!(last_ok(&mut core), "{side:?} at {price}");
        assert!(!stopped(&core));
    }
    let t = UtcMillis(t0.0 + 5_000);
    trade_at(&mut core, t, contract, 599_400);
    send(&mut core, t, AGENT, buy_limit(&acct, contract, 1, 598_000));
    assert!(last_err(&mut core).message.contains("daily loss"));
    assert_eq!(core.position(&acct, contract), -1);
}

#[test]
fn stopping_an_agent_never_flattens_a_person_on_the_other_side() {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    for (source, side, qty) in [(Source::Dom, Side::Sell, 2), (AGENT, Side::Buy, 1)] {
        send(
            &mut core,
            t0,
            source,
            market_order(&acct, contract, side, qty),
        );
        assert!(last_ok(&mut core));
    }
    let stop = Command::StopAgent {
        id: None,
        flatten: true,
    };
    send(&mut core, t0, Source::Dom, stop);
    assert_eq!(core.position(&acct, contract), -1);
}

/// A person's order that flattens or reverses the account closes the agent's lot with it.
#[test]
fn a_person_closing_the_account_closes_the_agents_lot() {
    // The person's lots before, then what they send once the agent's lot is $600 down.
    let reverse = |a: &AccountId, k| market_order(a, k, Side::Sell, 2);
    for (person_short, close) in [(0, reverse as fn(&AccountId, _) -> _), (2, flatten)] {
        let (mut core, acct, contract, t0) = es_setup();
        allow_es(&mut core, t0);
        if person_short > 0 {
            let sell = market_order(&acct, contract, Side::Sell, person_short);
            send(&mut core, t0, Source::Dom, sell);
            assert!(last_ok(&mut core));
        }
        let buy = market_order(&acct, contract, Side::Buy, 1);
        send(&mut core, t0, AGENT, buy);
        assert!(last_ok(&mut core));
        let t = UtcMillis(t0.0 + 1_000);
        trade_at(&mut core, t, contract, 598_800);
        assert!(!stopped(&core));
        send(&mut core, t, Source::Dom, close(&acct, contract));
        assert!(stopped(&core), "person short {person_short}");
        let left = if person_short == 0 { -1 } else { 0 };
        assert_eq!(core.position(&acct, contract), left);
    }
}

/// A person short 1 and the agent long 1 from 6000: the account is flat.
fn offset() -> (TradingCore, AccountId, ContractKey, UtcMillis) {
    let (mut core, acct, contract, t0) = es_setup();
    allow_es(&mut core, t0);
    for (source, side) in [(Source::Dom, Side::Sell), (AGENT, Side::Buy)] {
        send(
            &mut core,
            t0,
            source,
            market_order(&acct, contract, side, 1),
        );
        assert!(last_ok(&mut core));
    }
    assert_eq!(core.position(&acct, contract), 0);
    (core, acct, contract, t0)
}

/// A person adding to their own opposite position closes nothing of the agent's.
#[test]
fn a_person_adding_on_the_other_side_keeps_the_agents_loss() {
    let (mut core, acct, contract, t0) = offset();
    let sell = market_order(&acct, contract, Side::Sell, 1);
    send(&mut core, t0, Source::Dom, sell);
    assert!(last_ok(&mut core));
    let t = UtcMillis(t0.0 + 1_000);
    trade_at(&mut core, t, contract, 598_800);
    send(&mut core, t, AGENT, buy_limit(&acct, contract, 1, 598_000));
    assert!(last_err(&mut core).message.contains("daily loss"), "-$600");
    let stop = Command::StopAgent {
        id: None,
        flatten: true,
    };
    send(&mut core, t, Source::Dom, stop);
    assert_eq!(core.position(&acct, contract), -1, "the person's short");
}

/// A paper reset neither erases the agent's loss nor leaves it a position.
#[test]
fn a_reset_settles_what_the_agent_still_has() {
    let (mut core, acct, contract, t0) = offset();
    let t = UtcMillis(t0.0 + 1_000);
    trade_at(&mut core, t, contract, 598_800);
    let reset = Command::ResetPaper {
        account: acct.clone(),
        clear_journal: false,
    };
    send(&mut core, t, Source::Dom, reset);
    let events = core.drain();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, lines_trading::Event::AccountReset { .. })),
        "{events:?}"
    );
    // Back at the agent's entry: only a realised loss still shows.
    let t = UtcMillis(t0.0 + 2_000);
    trade_at(&mut core, t, contract, 600_000);
    let buy = market_order(&acct, contract, Side::Buy, 1);
    send(&mut core, t, Source::Dom, buy);
    assert!(last_ok(&mut core));
    send(&mut core, t, AGENT, buy_limit(&acct, contract, 1, 598_000));
    assert!(last_err(&mut core).message.contains("daily loss"));
    let stop = Command::StopAgent {
        id: None,
        flatten: true,
    };
    send(&mut core, t, Source::Dom, stop);
    assert_eq!(core.position(&acct, contract), 1, "the person's");
}

/// The agent pays its entry's fee and its share of a person's reversal: $500 + $2 + half of $4.
#[test]
fn the_agent_pays_its_share_of_a_closing_fee() {
    for (limit, trips) in [(504, true), (505, false)] {
        let (mut core, acct, contract, t0) = es_setup_with_fee(Money::whole(2));
        let limits = AgentLimits {
            allowed_products: vec![catalog::ES],
            max_daily_loss: Money::whole(limit),
            ..AgentLimits::default()
        };
        send(
            &mut core,
            t0,
            Source::Dom,
            Command::SetAgentLimits { limits },
        );
        let buy = market_order(&acct, contract, Side::Buy, 1);
        send(&mut core, t0, AGENT, buy);
        assert!(last_ok(&mut core));
        let t = UtcMillis(t0.0 + 1_000);
        trade_at(&mut core, t, contract, 599_000);
        let sell = market_order(&acct, contract, Side::Sell, 2);
        send(&mut core, t, Source::Dom, sell);
        assert_eq!(stopped(&core), trips, "limit ${limit}");
    }
}

/// The kill switch with flatten closes what the agent holds, alone or beside a person's
/// smaller opposite position.
#[test]
fn stop_agent_flattens_the_agents_own_position() {
    for (person_short, agent_long) in [(0, 1), (1, 3)] {
        let (mut core, acct, contract, t0) = es_setup();
        let limits = AgentLimits {
            allowed_products: vec![catalog::ES],
            max_order_qty: 3,
            max_position: 3,
            max_notional: Money::whole(5_000_000),
            ..AgentLimits::default()
        };
        send(
            &mut core,
            t0,
            Source::Dom,
            Command::SetAgentLimits { limits },
        );
        if person_short > 0 {
            let sell = market_order(&acct, contract, Side::Sell, person_short);
            send(&mut core, t0, Source::Dom, sell);
            assert!(last_ok(&mut core));
        }
        let buy = market_order(&acct, contract, Side::Buy, agent_long);
        send(&mut core, t0, AGENT, buy);
        assert!(last_ok(&mut core));
        assert_eq!(core.position(&acct, contract), agent_long - person_short);
        let stop = Command::StopAgent {
            id: None,
            flatten: true,
        };
        send(&mut core, t0, Source::Dom, stop);
        assert!(stopped(&core));
        assert_eq!(core.position(&acct, contract), 0, "agent long {agent_long}");
    }
}
