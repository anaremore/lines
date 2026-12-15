//! The trading core, headless (roadmap 6, decisions 0004, 0005, 0006, 0012, 0018).
//!
//! **Commands in, events out.** Every user action that trades is a typed [`Command`] with an
//! account and a contract; [`TradingCore`] (pure, deterministic) runs it through validation,
//! prop rules ([`rules`]) and pre-trade risk ([`risk`]) to a [`Broker`], and reports everything
//! as an ordered stream of [`Event`]s: command results, order updates, fills, positions,
//! account and rule status. [`TradingService`] runs the core on its own thread; the UI holds a
//! [`TradingHandle`] (submit commands, subscribe to events) and never a lock.
//!
//! - [`order`]: the one order lifecycle.
//! - [`broker`]: the `Broker` trait with capabilities; [`paper`]: `PaperBroker` (fill models,
//!   book walking, stops, partial fills, fees, sessions, server-side brackets/OCO).
//! - [`position`]: exact FIFO P&L; [`types::Money`]: exact money.
//! - [`persist`]: the versioned paper trading file.
//! - [`journal`]: the automatic trade journal (roadmap 8c): round trips from fills, exact P&L,
//!   MAE/MFE, tags and notes, statistics, an append-only file.
//! - [`strategy`]: strategies as the core sees them (decision 0025):
//!   `Source::Strategy`, the strategy gate, per-instance limits and states.
//! - [`copier`]: the trade copier (roadmap 14): a pure engine (events in, follower orders
//!   out), `Source::Copier` and its gate, the origin journal, drift and "Match leader".
//! - [`news`]: the news blackout (roadmap 8b) on the economic calendar.
//! - [`extension`]: the broker extension point (decision 0020): brokers registered from outside
//!   the public crates, with capabilities and an account source.
//!
//! No GPUI. Live brokers come later through decision 0014's private connector.

pub mod agent;
pub mod broker;
pub mod command;
pub mod copier;
pub mod core;
pub mod event;
pub mod extension;
pub mod group;
pub mod guardrails;
pub mod journal;
pub mod market;
pub mod news;
pub mod order;
pub mod paper;
pub mod persist;
pub mod position;
pub mod risk;
pub mod rules;
pub mod service;
pub mod strategy;
pub mod trigger;
pub mod types;

pub use agent::{AgentId, AgentLimits, AgentState};
pub use broker::{
    Admit, Broker, BrokerCaps, BrokerEvent, BrokerRequest, BrokerSnapshot, ContractSelection,
    Origin, PaneContext, RequestContext,
};
pub use command::{
    BracketMode, BracketSpec, Command, GroupOrder, MemberOrder, OrderSpec, Reject, RejectCode,
    Source,
};
pub use core::{
    AccountConfig, CopierPermissions, FollowerKind, INTERNAL_COMMAND_IDS, OrderLatency, TradingCore,
};
pub use event::{AccountView, Event, FillEvent, PositionView};
pub use guardrails::{GuardState, GuardrailTracker, Guardrails, LosingStreak, RoundTrip};
pub use journal::{Journal, JournalObserver, JournalShared, Trade};
pub use market::MarketInput;
pub use order::{Order, OrderState, Role};
pub use paper::{FillModel, PaperBroker, PaperConfig};
pub use risk::RiskLimits;
pub use rules::{RulePreset, RuleStatus, RuleTracker};
pub use service::{Clock, FeedBridge, Observer, TradingHandle, TradingService};
pub use strategy::{
    DAILY_LOSS, HoursWindow, LOSS_CLOSED_TODAY, StrategyConfig, StrategyId, StrategyLimits,
    StrategyState, TradingHours,
};
pub use types::{AccountId, CommandId, CopyGroupId, Money, OrderId, OrderKind, Side};
