//! Commands: the single path into the trading core (decision 0018).
//!
//! DOM clicks, chart gestures, hotkeys, the palette, and later alerts and plugins all produce
//! a [`Command`]; the core assigns it a [`CommandId`], timestamps it, and answers with exactly
//! one [`crate::Event::Command`] result. Every command names its account; order commands name
//! their contract (decision 0013) with exact prices and quantities (decision 0002).

use std::time::Instant;

use lines_core::{ContractKey, Price, Qty};
use serde::{Deserialize, Serialize};

use crate::agent::{AgentId, AgentLimits};
use crate::strategy::{StrategyConfig, StrategyId};
use crate::types::{
    AccountId, CommandId, OrderId, OrderKind, Side, contract_serde, opt_price_serde, qty_serde,
};

/// A new order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderSpec {
    pub account: AccountId,
    #[serde(with = "contract_serde")]
    pub contract: ContractKey,
    pub side: Side,
    #[serde(with = "qty_serde")]
    pub qty: Qty,
    pub kind: OrderKind,
}

/// An entry with exits that the broker holds (server-side): the exits activate when the entry
/// fills and cancel each other (OCO).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BracketSpec {
    pub entry: OrderSpec,
    /// Limit exit.
    #[serde(default, with = "opt_price_serde")]
    pub take_profit: Option<Price>,
    /// Stop exit.
    #[serde(default, with = "opt_price_serde")]
    pub stop_loss: Option<Price>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    PlaceOrder(OrderSpec),
    /// An exit for the open position (a stop or target added on the chart): reduce-only at the
    /// broker, so it shrinks with the position and is cancelled when it is flat; refused unless
    /// it is on the closing side and no larger than the position.
    PlaceExit(OrderSpec),
    PlaceBracket(BracketSpec),
    /// Change a working order's quantity and/or price (limit price, or stop trigger).
    ModifyOrder {
        account: AccountId,
        order: OrderId,
        #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_qty")]
        qty: Option<Qty>,
        #[serde(default, with = "opt_price_serde")]
        price: Option<Price>,
        /// An entry's new price moves its bracket's held exits by the same ticks, as one
        /// change (owner, 2026-11-12): only while the entry has no fill and its exits are held,
        /// and only on a broker that moves them together ([`crate::broker::Broker::moves_brackets`]);
        /// otherwise only the entry moves (the result then names only it). Optional.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        move_bracket: bool,
    },
    CancelOrder {
        account: AccountId,
        order: OrderId,
    },
    /// Cancel every open order (of one contract, or all). Always allowed (0006).
    CancelAll {
        account: AccountId,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_contract"
        )]
        contract: Option<ContractKey>,
    },
    /// Cancel open orders and close positions at market (of one contract, or all). Always
    /// allowed, even when risk or prop rules block new orders (0006).
    Flatten {
        account: AccountId,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_contract"
        )]
        contract: Option<ContractKey>,
    },
    /// Reverse the open position as one step (`core/reverse.rs`): cancel every order on the
    /// contract, close the position with a Flatten's reduce-only market order, and open the same
    /// size on the other side with a separate market order (never one order of twice the size a
    /// stale exit could overfill). The opening is an entry: guardrails, lockouts, prop rules and
    /// risk limits check it, and a refusal sends nothing. Its bracket (per-entry mode) is placed
    /// from where it is expected to fill; in position mode the position's pair follows the flip.
    /// A second Reverse, or one while a Flatten is closing the position, is refused. A person's
    /// only.
    Reverse {
        account: AccountId,
        #[serde(with = "contract_serde")]
        contract: ContractKey,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_price_serde"
        )]
        take_profit: Option<Price>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_price_serde"
        )]
        stop_loss: Option<Price>,
    },
    /// Reset a paper account (`core/reset.rs`): flatten and cancel everything on it now, then,
    /// once it is flat with nothing open, back to its starting balance with today's P&L and
    /// prop progress cleared. Refused on a broker account. Always allowed, as a Flatten.
    /// `clear_journal`: the account's journal trades go too, in order with the events (the
    /// journal acts on `Event::AccountReset`).
    ResetPaper {
        account: AccountId,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clear_journal: bool,
    },
    /// The trader's guardrails for the account (roadmap 8b): tighter rules apply at once,
    /// looser ones with the next trade date (`guardrails::GuardrailTracker::request`). Never
    /// clears a lockout.
    SetGuardrails {
        account: AccountId,
        guardrails: crate::guardrails::Guardrails,
    },
    /// The account's prop rules (`None`: none). As for guardrails: what is tighter applies
    /// at once (the next order is checked against it), what is looser with the next trade
    /// date, during a breach too; open orders keep the rules they were checked against. The
    /// account size can't change. Never from a strategy.
    SetRules {
        account: AccountId,
        rules: Option<crate::rules::RulePreset>,
    },
    /// The account's largest order (`RiskLimits::max_order_qty`; `None`: no limit), the
    /// trader's setting (Settings › Accounts › Largest order). Applies to the next order and
    /// the next resize; working orders keep the size they were accepted at. Never from a
    /// strategy.
    SetMaxOrderQty {
        account: AccountId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
    },
    /// Arm a trigger on an option, at a price of its underlying (decision 0029). A person's, not
    /// a strategy's yet.
    ArmTrigger(crate::trigger::TriggerSpec),
    /// Move an armed trigger to another price of the underlying, as one step: refused, it stays
    /// where it was; a trigger that has fired or ended is refused, so a move can never arm a new
    /// one. An entry keeps its id and the way it fires. A Stop or Target is armed again, which
    /// replaces it.
    MoveTrigger {
        account: AccountId,
        /// The trigger's option: it has to match, and a refusal's note names it.
        #[serde(with = "crate::types::contract_serde")]
        contract: ContractKey,
        id: crate::trigger::TriggerId,
        #[serde(with = "crate::types::price_serde")]
        level: Price,
    },
    /// Disarm one, or stop a fired Target's chase and cancel its order.
    CancelTrigger {
        account: AccountId,
        /// The trigger's option: it has to match, and a refusal's note names it.
        #[serde(with = "contract_serde")]
        contract: ContractKey,
        id: crate::trigger::TriggerId,
    },
    /// Create or replace a strategy instance (decision 0025). It starts Disarmed; an armed
    /// instance must be stopped or paused first. Not from a strategy.
    AddStrategy(StrategyConfig),
    /// Stop an instance (its entries cancelled) and forget it. Not from a strategy.
    RemoveStrategy {
        id: StrategyId,
    },
    /// Let an instance trade. A person's command only (never a strategy, a rule or the API);
    /// nothing else ever arms.
    ArmStrategy {
        id: StrategyId,
    },
    /// Pause an armed instance until it is armed again by hand: its entry orders are
    /// cancelled, protective exits stay. A strategy may pause only itself.
    PauseStrategy {
        id: StrategyId,
        reason: String,
    },
    /// Stop one instance (`id`) or all of them, at once: never gated by anything. Entry orders
    /// are cancelled; with `flatten` each account and contract they trade is flattened too,
    /// otherwise protective exits stay while a position is open. A strategy may stop only
    /// itself.
    StopStrategies {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<StrategyId>,
        flatten: bool,
    },
    /// Stop agent trading immediately (kill switch, decision 0040): `always_allowed`.
    /// Cancels open agent-placed orders, and flattens agent-held positions when `flatten` is true.
    StopAgent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<AgentId>,
        flatten: bool,
    },
    /// Update fail-closed `AgentLimits` on `TradingCore` (human-only, never callable by an agent).
    SetAgentLimits {
        limits: AgentLimits,
    },
    /// Resume agent trading after `StopAgent` (human-only, never callable by an agent).
    ResumeAgent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<AgentId>,
    },
    /// How manual trades on one account and contract get their exits: per entry (each entry
    /// its own bracket, the default) or one bracket for the whole position (see
    /// [`BracketMode::Position`]). Switching to `Position` with exits already working is refused
    /// unless `replace` (the person confirmed cancelling them), except when they already are
    /// one stop and one target (adopted, as after a restart).
    SetBracketMode {
        account: AccountId,
        #[serde(with = "contract_serde")]
        contract: ContractKey,
        mode: BracketMode,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace: bool,
    },
    /// A new paper account (`core/accounts.rs`): its name (unique among the accounts, ignoring
    /// case; trimmed, at most `group::MAX_NAME_CHARS`), its starting balance (whole units; with
    /// prop rules, their account size) and prop rules (a preset, or none). Its id is made from
    /// the name; the result names no order, and the new account comes as
    /// `Event::AccountAdded`. Only on a simulated broker. Never from a strategy.
    AddPaperAccount {
        name: String,
        starting_balance: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rules: Option<crate::rules::RulePreset>,
    },
    /// Forget a paper account (`core/accounts.rs`): refused unless it holds nothing and has
    /// nothing open, unresolved, armed or waiting (orders, triggers, strategies, a reset), and
    /// unless another paper account is left. It leaves every group it was in. Its journal
    /// trades stay. Never from a strategy.
    RemovePaperAccount {
        account: AccountId,
    },
    /// A new account group (`crate::group`): a name unique ignoring case, and its members (known
    /// accounts, each once; may be empty). Groups carry no rules: prop rules, risk limits and
    /// guardrails stay per account. Never from a strategy.
    CreateGroup {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        members: Vec<AccountId>,
    },
    /// Rename a group (to a name no other group has, ignoring case). Never from a strategy.
    RenameGroup {
        group: String,
        name: String,
    },
    /// Forget a group. Its accounts, orders and positions are untouched. Never from a strategy.
    DeleteGroup {
        group: String,
    },
    /// Replace a group's members (known accounts, each once; may be empty). Never from a
    /// strategy.
    SetGroupMembers {
        group: String,
        /// Required: a payload missing it by mistake must not empty the group (an empty list,
        /// sent, does).
        members: Vec<AccountId>,
    },
    /// A group's copy settings, whole (`crate::group::CopySettings`, Settings › Groups): its
    /// leader (a member, or none: group orders only), what followers copy, and per follower
    /// the copy ratio, product map and throttles, and whether a person paused copying for the
    /// group or a follower. Checked against the members (and an account's own prop rules
    /// where the core holds it); refused whole otherwise. Never from a strategy or the copier.
    SetCopy {
        group: String,
        settings: crate::group::CopySettings,
    },
    /// [`Command::CancelAll`] on every member of a group, as one member command each (its own
    /// id from the internal range, its own result): never gated by risk, prop rules or
    /// guardrails, as on one account. A person's (or the API's), never a strategy's.
    GroupCancelAll {
        group: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_contract"
        )]
        contract: Option<ContractKey>,
    },
    /// One order per member of a group (`core/groups.rs`): each member's own `PlaceOrder` or
    /// `PlaceBracket` (its id from the internal range, its own result), checked by that
    /// account's risk limits, prop rules, guardrails and bracket mode exactly as if sent alone;
    /// a refused member doesn't stop the rest. Each member order's id maps to this command's
    /// ([`crate::TradingCore::group_command_of`]). A person's (or the API's), never a
    /// strategy's.
    GroupPlace {
        group: String,
        order: GroupOrder,
        /// The members the sender saw (a pane: those it was armed with). When given, the
        /// order is refused unless they are the group's members now (in any order): an
        /// account added since never gets an order nobody armed for it. Optional: empty, not
        /// checked (the API, scripts).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        members: Vec<AccountId>,
    },
    /// [`Command::Flatten`] on every member of a group, as [`Command::GroupCancelAll`].
    GroupFlatten {
        group: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_contract"
        )]
        contract: Option<ContractKey>,
    },
    /// A group order's part for this core's own members, sent by the app's per-venue split
    /// (`Trading::submit`, a group with members on more than one core), never by a pane. Each
    /// member's order is fully resolved by the sender: its own contract and quantity (the core
    /// never re-sizes). Per member, as [`Command::GroupPlace`]: its own `PlaceOrder` or
    /// `PlaceBracket` checked exactly as if sent alone, each placed order mapped to `origin`
    /// (the app's id for the whole group command) in
    /// [`crate::TradingCore::group_command_of`]. A member this core doesn't hold is refused
    /// alone. `group` names it in messages only: the core needn't hold the group. Never a
    /// strategy's.
    GroupPlaceMembers {
        origin: CommandId,
        group: String,
        order: GroupOrder,
        members: Vec<MemberOrder>,
    },
    /// [`Command::GroupCancelAll`]'s part for this core's own members (as
    /// [`Command::GroupPlaceMembers`]): never gated.
    GroupCancelMembers {
        origin: CommandId,
        group: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_contract"
        )]
        contract: Option<ContractKey>,
        members: Vec<AccountId>,
    },
    /// [`Command::GroupFlatten`]'s part for this core's own members (as
    /// [`Command::GroupPlaceMembers`]): never gated.
    GroupFlattenMembers {
        origin: CommandId,
        group: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "opt_contract"
        )]
        contract: Option<ContractKey>,
        members: Vec<AccountId>,
    },
}

/// One member's order in a [`Command::GroupPlaceMembers`]: the account, its contract (the
/// order's, or a follower's mapped one) and its quantity (already whole and above zero).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberOrder {
    pub account: AccountId,
    #[serde(with = "contract_serde")]
    pub contract: ContractKey,
    #[serde(with = "qty_serde")]
    pub qty: Qty,
}

/// The order a [`Command::GroupPlace`] places for each member: its spec's account is
/// replaced by each member's, its quantity by the member's size (`group::MemberSize`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "order", rename_all = "snake_case")]
pub enum GroupOrder {
    Order(OrderSpec),
    Bracket(BracketSpec),
}

impl GroupOrder {
    /// The member's own command: this order on `account` at `qty`.
    pub fn for_member(&self, account: AccountId, qty: Qty) -> Command {
        self.for_member_on(account, self.contract(), qty)
    }

    /// The member's own command on its own `contract` (prices carry over unchanged).
    pub fn for_member_on(&self, account: AccountId, contract: ContractKey, qty: Qty) -> Command {
        match self {
            GroupOrder::Order(o) => Command::PlaceOrder(OrderSpec {
                account,
                contract,
                qty,
                ..o.clone()
            }),
            GroupOrder::Bracket(b) => Command::PlaceBracket(BracketSpec {
                entry: OrderSpec {
                    account,
                    contract,
                    qty,
                    ..b.entry.clone()
                },
                ..b.clone()
            }),
        }
    }

    /// The order's own contract.
    pub fn contract(&self) -> ContractKey {
        match self {
            GroupOrder::Order(o) => o.contract,
            GroupOrder::Bracket(b) => b.entry.contract,
        }
    }

    /// The order's own quantity (each member's is this at its size).
    pub fn qty(&self) -> Qty {
        match self {
            GroupOrder::Order(o) => o.qty,
            GroupOrder::Bracket(b) => b.entry.qty,
        }
    }
}

/// Exits for manual trades on an account and contract.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum BracketMode {
    /// Each entry carries its own bracket (if any).
    #[default]
    PerEntry,
    /// One stop and one target (one-cancels-other, reduce-only) for the whole position: placed
    /// when it opens, at these offsets from the average fill price (rounded onto the tick grid
    /// toward the entry); resized to the position as it grows or shrinks, prices kept (a person
    /// may move them); cancelled when it is flat. Entries carry no exits of their own.
    Position { stop_ticks: u32, target_ticks: u32 },
}

impl Command {
    /// The account the command acts on (`None`: strategy controls that name an instance, and
    /// group commands, see [`Command::group`]).
    pub fn account(&self) -> Option<&AccountId> {
        match self {
            Command::PlaceOrder(o) | Command::PlaceExit(o) => Some(&o.account),
            Command::PlaceBracket(b) => Some(&b.entry.account),
            Command::ArmTrigger(t) => Some(&t.account),
            Command::CancelTrigger { account, .. } | Command::MoveTrigger { account, .. } => {
                Some(account)
            }
            Command::ModifyOrder { account, .. }
            | Command::CancelOrder { account, .. }
            | Command::CancelAll { account, .. }
            | Command::Flatten { account, .. }
            | Command::Reverse { account, .. }
            | Command::ResetPaper { account, .. }
            | Command::SetGuardrails { account, .. }
            | Command::SetRules { account, .. }
            | Command::SetMaxOrderQty { account, .. }
            | Command::SetBracketMode { account, .. }
            | Command::RemovePaperAccount { account } => Some(account),
            Command::AddPaperAccount { .. } => None,
            Command::AddStrategy(c) => Some(&c.account),
            Command::RemoveStrategy { .. }
            | Command::ArmStrategy { .. }
            | Command::PauseStrategy { .. }
            | Command::StopStrategies { .. }
            | Command::StopAgent { .. }
            | Command::SetAgentLimits { .. }
            | Command::ResumeAgent { .. } => None,
            Command::CreateGroup { .. }
            | Command::RenameGroup { .. }
            | Command::DeleteGroup { .. }
            | Command::SetGroupMembers { .. }
            | Command::SetCopy { .. }
            | Command::GroupCancelAll { .. }
            | Command::GroupPlace { .. }
            | Command::GroupFlatten { .. }
            | Command::GroupPlaceMembers { .. }
            | Command::GroupCancelMembers { .. }
            | Command::GroupFlattenMembers { .. } => None,
        }
    }

    /// The account group a group command acts on (a new group's name for `CreateGroup`).
    pub fn group(&self) -> Option<&str> {
        match self {
            Command::CreateGroup { name, .. } => Some(name),
            Command::RenameGroup { group, .. }
            | Command::DeleteGroup { group }
            | Command::SetGroupMembers { group, .. }
            | Command::SetCopy { group, .. }
            | Command::GroupCancelAll { group, .. }
            | Command::GroupPlace { group, .. }
            | Command::GroupFlatten { group, .. }
            | Command::GroupPlaceMembers { group, .. }
            | Command::GroupCancelMembers { group, .. }
            | Command::GroupFlattenMembers { group, .. } => Some(group),
            _ => None,
        }
    }

    /// Commands that only reduce risk: never blocked by risk limits or prop rules.
    pub fn always_allowed(&self) -> bool {
        matches!(
            self,
            Command::CancelAll { .. }
                | Command::Flatten { .. }
                | Command::GroupCancelAll { .. }
                | Command::GroupFlatten { .. }
                | Command::GroupCancelMembers { .. }
                | Command::GroupFlattenMembers { .. }
                | Command::ResetPaper { .. }
                | Command::CancelOrder { .. }
                | Command::CancelTrigger { .. }
                | Command::StopStrategies { .. }
                | Command::StopAgent { .. }
        )
    }

    /// An order action (new, modify, cancel, flatten): a person doing one on a strategy's
    /// account and contract pauses that strategy (decisions 0023, 0025).
    pub fn is_order_action(&self) -> bool {
        matches!(
            self,
            Command::PlaceOrder(_)
                | Command::PlaceExit(_)
                | Command::PlaceBracket(_)
                | Command::ModifyOrder { .. }
                | Command::CancelOrder { .. }
                | Command::CancelAll { .. }
                | Command::Flatten { .. }
                | Command::Reverse { .. }
        )
    }
}

mod opt_qty {
    use lines_core::Qty;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(q: &Option<Qty>, s: S) -> Result<S::Ok, S::Error> {
        match q {
            Some(q) => s.serialize_some(&q.0),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Qty>, D::Error> {
        Option::<i64>::deserialize(d).map(|o| o.map(Qty))
    }
}

mod opt_contract {
    use lines_core::ContractKey;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::types::ContractDoc;
    pub fn serialize<S: Serializer>(k: &Option<ContractKey>, s: S) -> Result<S::Ok, S::Error> {
        k.map(ContractDoc::from_key).serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ContractKey>, D::Error> {
        match Option::<ContractDoc>::deserialize(d)? {
            Some(c) => c
                .to_key()
                .map(Some)
                .ok_or_else(|| serde::de::Error::custom("bad contract")),
            None => Ok(None),
        }
    }
}

/// Where a command came from (for the journal, guardrails and the latency metric).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Dom,
    Chart,
    Hotkey,
    Palette,
    /// Issued by the core itself (e.g. a prop rule's auto-liquidation).
    Rule,
    Api,
    Test,
    /// A strategy instance (decision 0025): automated, held to the strategy gate.
    Strategy(StrategyId),
    /// A local MCP / in-app agent (decision 0040): automated, held to `AgentLimits` in `TradingCore`.
    Agent(AgentId),
    /// The trade copier (roadmap 14, `crate::copier`): a follower's copy of its leader, held
    /// to the copier gate (`core/copier_gate.rs`).
    Copier(crate::types::CopyGroupId),
}

/// A command on its way in. `issued` is the input event's time (the click), so the
/// click → order-sent latency covers the whole pipeline.
#[derive(Clone, Debug)]
pub struct Envelope {
    pub id: CommandId,
    pub source: Source,
    pub issued: Instant,
    pub command: Command,
    /// The pane the command came from (handed to the broker with each request).
    pub pane: Option<crate::broker::PaneContext>,
}

/// Why a command was **denied**: refused by the core (validation, broker capabilities, risk,
/// prop rules) before anything was sent. Never confused with a broker's refusal, which is an
/// order that was sent and came back [`crate::OrderState::Rejected`] with the broker's
/// reason. Shown inline where it happened (docs/design.md §3), labelled "denied".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reject {
    pub code: RejectCode,
    pub message: String,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectCode {
    UnknownAccount,
    UnknownOrder,
    UnknownContract,
    /// No account group by that name.
    UnknownGroup,
    /// Not on the tick grid, non-positive quantity, nonsensical bracket, …
    Invalid,
    /// A pre-trade risk limit (decision 0006).
    Risk,
    /// A prop-firm rule (decision 0006).
    PropRule,
    /// The trader's own guardrails (roadmap 8b): a lockout, or a limit they set.
    Guardrail,
    /// The market is closed (sessions calendar).
    MarketClosed,
    /// The broker can't do it (capabilities) or refused it.
    Broker,
    /// The strategy gate (decision 0025): the instance's state, scope or limits, or a
    /// strategy control the source may not issue.
    Strategy,
    /// The agent gate (decision 0040): `AgentLimits`, live-account block, stopped state, or a
    /// forbidden command from `Source::Agent`.
    Agent,
    /// The copier gate (roadmap 14): a follower account the copier may not trade (a venue
    /// follower without the owner's permission), or a command the copier never sends.
    Copier,
}

impl Reject {
    pub fn new(code: RejectCode, message: impl Into<String>) -> Reject {
        Reject {
            code,
            message: message.into(),
        }
    }
}
