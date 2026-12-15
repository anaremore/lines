//! Broker extension point (decisions 0004, 0018, 0020).
//!
//! Brokers that are not built in (live connectors kept outside this repository) register a
//! [`BrokerExtension`]: a name and label for the Connections screen, the capabilities the UI
//! enables controls from, an [`AccountSource`] listing the accounts it offers, and a factory
//! for the [`Broker`] the trading core drives. The core can't tell an extension's broker from
//! the paper broker (0004).
//!
//! Nothing here names a vendor; the public `lines` binary registers none.

use std::sync::Arc;

use anyhow::{Result, bail};

pub use lines_feed::extension::{Attribution, Choice, Field, FieldKind, Logo};

use crate::broker::{Broker, BrokerCaps};
use crate::types::AccountId;

/// Names the built-in brokers use; an extension can't take them.
pub const RESERVED_BROKER_NAMES: &[&str] = &["paper", "replay"];

/// Whether an account trades real money (decision 0006: paper vs live is unmistakable).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum AccountKind {
    /// A simulation account at the venue (no real money).
    Simulated,
    /// Real money.
    Live,
    /// The venue doesn't say: treat as live, never as simulated.
    Unknown,
}

/// One account a broker extension offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionAccount {
    pub id: AccountId,
    /// What the UI shows (the extension decides how much of the id to reveal).
    pub label: String,
    pub kind: AccountKind,
    /// `Err(reason)` while the account can't be traded through Lines (shown as a disabled
    /// control with the reason, decision 0018).
    pub tradable: Result<(), String>,
}

/// How the venue's connection is doing, for the account chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VenueStatus {
    pub connected: bool,
    /// Short words for the UI ("connected", "logging on", "disconnected: …").
    pub detail: String,
    /// When the venue last sent anything (staleness).
    pub last_message: Option<lines_core::UtcMillis>,
    /// Something at the venue that changes what Lines' orders do there (a setting to turn
    /// off), in a few words: shown in the panel's notice line, not only on the narrow chip.
    pub warning: Option<String>,
}

/// A contract as the venue itself defines it (decisions 0024 and 0042 §3): what an order for
/// the Lines contract `routes` is sent as. Lines compares it with the pane's contract before
/// any new order, so the venue's own product, delivery and price scale must agree exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VenueContract {
    /// The Lines contract an order is routed as through this definition.
    pub routes: lines_core::ContractKey,
    /// The venue's product, as a Lines product symbol ("ES").
    pub symbol: String,
    /// The venue's delivery (year and month for a future).
    pub delivery: lines_core::Delivery,
    /// The venue's price scale for the contract.
    pub price_scale: lines_core::PriceScale,
}

/// The accounts an extension offers right now (they can change while connected).
pub trait AccountSource: Send + Sync {
    fn accounts(&self) -> Vec<ExtensionAccount>;
    /// Bumped whenever [`AccountSource::accounts`], the venue's state (positions, orders,
    /// fills) or [`AccountSource::status`] may have changed, so callers can poll cheaply.
    fn revision(&self) -> u64;
    /// The connection's state, if the venue has one to report.
    fn status(&self) -> Option<VenueStatus> {
        None
    }
    /// The venue's own definitions of the contracts it routes now ([`VenueContract`]), from
    /// what it already sent: cheap, no I/O (the app reads it every 250 ms, never while
    /// drawing). Empty (the default): not reported yet, and orders aren't held for alignment;
    /// a reported definition that disagrees with the pane's contract blocks new orders on it.
    fn contracts(&self) -> Vec<VenueContract> {
        Vec::new()
    }
}

/// A broker registered from outside the public crates.
pub trait BrokerExtension: Send + Sync {
    /// Stable name (lowercase letters, digits, `-`), used in saved account choices.
    fn name(&self) -> &str;
    /// Shown on the Connections screen.
    fn label(&self) -> &str;
    /// A short name for where space is tight: the account list's section headers ("Sierra ·
    /// Sim"). Account labels starting with it followed by a space show without it there.
    fn short_label(&self) -> &str {
        self.label()
    }
    fn capabilities(&self) -> BrokerCaps;
    fn accounts(&self) -> Arc<dyn AccountSource>;
    /// A broker for the trading core. Called once per trading session.
    fn open(&self) -> Result<Box<dyn Broker>>;
    /// The settings Settings › Connections shows for this broker (decision 0030 §3), kept as a
    /// source's are (plain values in `settings.json`, secrets in the OS keychain) under the
    /// broker's name; read them in [`BrokerExtension::open`] with
    /// [`lines_feed::extension::field_setting`].
    fn fields(&self) -> Vec<Field> {
        Vec::new()
    }
    /// What Lines can do through this broker, in a few words ("Observe only: order entry
    /// disabled"). Cheap: no I/O (called while drawing Settings).
    fn plan(&self) -> Option<String> {
        None
    }
    /// Off until switched on in Settings › Connections (it applies at the next start): the
    /// broker isn't opened, and connects to nothing, until then. `false`: on unless switched
    /// off.
    ///
    /// The app may call [`BrokerExtension::accounts`] (and the source's methods) on a broker
    /// that is switched off (startup logs, the Connections card): they must do no I/O and
    /// connect to nothing before [`BrokerExtension::open`].
    fn opt_in(&self) -> bool {
        false
    }
    /// Whether this broker's fills carry the venue's real commissions and fees. `false` (the
    /// default): a zero fee means "not reported", and the journal puts the product fee table's
    /// fee on such a fill, labelled as an estimate; a fee it does report is kept as given.
    fn reports_fees(&self) -> bool {
        false
    }
    /// Logos and notices Lines must show for this broker ([`Attribution`]): read once at
    /// startup; shown while its venue reports it connected.
    fn attribution(&self) -> Option<Attribution> {
        None
    }
    /// The data source this broker's own market data comes through: the name a pane's source
    /// has in Lines ("mock", an extension source's name). `None` (the default): the broker
    /// has no market data of its own, so every pane trading its accounts shows prices from
    /// another source (decision 0018's persistent badge, with 0042 §3's price check).
    fn data_source(&self) -> Option<&str> {
        None
    }
}

/// Check a set of broker extensions: well-formed, unique names, none reserved.
pub fn validate(brokers: &[Arc<dyn BrokerExtension>]) -> Result<()> {
    for (i, b) in brokers.iter().enumerate() {
        let name = b.name();
        let well_formed = !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
        if !well_formed {
            bail!("broker extension name {name:?}: use lowercase letters, digits and '-'");
        }
        if RESERVED_BROKER_NAMES.contains(&name) {
            bail!("broker extension name {name:?} is taken by a built-in broker");
        }
        if brokers[..i].iter().any(|o| o.name() == name) {
            bail!("two broker extensions are named {name:?}");
        }
    }
    Ok(())
}

/// Account counts by kind, for logs and status text (never account ids).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountSummary {
    pub simulated: usize,
    pub live: usize,
    pub unknown: usize,
    pub tradable: usize,
}

pub fn summarize(accounts: &[ExtensionAccount]) -> AccountSummary {
    let mut s = AccountSummary::default();
    for a in accounts {
        match a.kind {
            AccountKind::Simulated => s.simulated += 1,
            AccountKind::Live => s.live += 1,
            AccountKind::Unknown => s.unknown += 1,
        }
        if a.tradable.is_ok() {
            s.tradable += 1;
        }
    }
    s
}
