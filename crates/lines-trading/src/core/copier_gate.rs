//! The copier gate inside `TradingCore` (roadmap 14, brief B4), modeled on the strategy and
//! agent gates: every command from [`Source::Copier`] passes it before prop rules, risk and
//! guardrails (which then check the follower's copy exactly as they would check it alone).
//!
//! - The copier may send only order actions on one account (place, modify, cancel, Cancel
//!   all, Flatten): never brackets, exits, reverses, group commands, account settings or
//!   strategy and agent controls.
//! - A **paper** follower (an account of the paper broker's core) is always allowed.
//! - A **simulated** venue follower needs the owner's Sim copier switch
//!   ([`CopierPermissions::sim`]).
//! - A **live** venue follower (or one whose venue doesn't say, treated as live) needs the
//!   live copier gate ([`CopierPermissions::live`], owner only, decision 0023) **and** that
//!   follower's own "copy to live" confirmation ([`CopierPermissions::live_followers`]).
//!
//! Every permission is off by default and none can be set by a command: only the owner's
//! settings call [`TradingCore::set_copier_permissions`]. A person's Flatten and Cancel all on a
//! copy group (`Source::Dom`, `Chart`, `Hotkey`, `Palette`) never reach this gate. The copier's
//! own flatten (a consistency ceiling's `PauseAndFlatten`) does.

use std::collections::BTreeSet;

use super::TradingCore;
use crate::command::{Command, Envelope, Reject, RejectCode, Source};
use crate::extension::AccountKind;
use crate::types::{AccountId, OrderId};

fn deny(message: impl Into<String>) -> Reject {
    Reject::new(RejectCode::Copier, message)
}

/// What the owner lets the copier trade beyond paper accounts. All off by default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopierPermissions {
    /// Copy to simulated venue accounts (Sim, Practice, demo).
    pub sim: bool,
    /// The live copier gate (decision 0023): copy to live accounts at all.
    pub live: bool,
    /// Live followers the owner confirmed one by one (needs `live` too).
    pub live_followers: BTreeSet<AccountId>,
}

/// Whether a follower is paper, a simulated venue account or a live one, for the gate.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FollowerKind {
    Paper,
    Simulated,
    Live,
}

impl TradingCore {
    /// The owner's copier permissions (settings, never a command).
    pub fn set_copier_permissions(&mut self, p: CopierPermissions) {
        self.copier = p;
    }

    pub fn copier_permissions(&self) -> &CopierPermissions {
        &self.copier
    }

    /// How the gate sees `account`: every account of a paper broker's core (simulated and named
    /// "paper") is paper; a venue
    /// account is simulated only when its venue says so (`set_account_kind`), else live.
    pub fn copier_follower_kind(&self, account: &AccountId) -> FollowerKind {
        // Both: a venue broker that names itself "paper" is still a venue.
        if self.broker.simulated() && self.broker.name().eq_ignore_ascii_case("paper") {
            return FollowerKind::Paper;
        }
        match self.agent.account_kinds.get(account) {
            Some(AccountKind::Simulated) => FollowerKind::Simulated,
            _ => FollowerKind::Live,
        }
    }

    /// Commands the copier never sends, refused before any other handler (group commands,
    /// account management, strategy and agent controls).
    pub(super) fn copier_control(&self, env: &Envelope) -> Option<Result<Vec<OrderId>, Reject>> {
        if !matches!(env.source, Source::Copier(_)) {
            return None;
        }
        let allowed = matches!(
            env.command,
            Command::PlaceOrder(_)
                | Command::ModifyOrder { .. }
                | Command::CancelOrder { .. }
                | Command::CancelAll { .. }
                | Command::Flatten { .. }
        );
        (!allowed).then(|| Err(deny("the copier never sends this command")))
    }

    /// The gate for a copier command on `account` (after [`TradingCore::copier_control`]).
    pub(super) fn copier_gate(&self, account: &AccountId) -> Result<(), Reject> {
        match self.copier_follower_kind(account) {
            FollowerKind::Paper => Ok(()),
            FollowerKind::Simulated if self.copier.sim => Ok(()),
            FollowerKind::Simulated => Err(deny(format!(
                "copying to the simulated account {account} isn't switched on"
            ))),
            FollowerKind::Live if !self.copier.live => Err(deny(format!(
                "copying to live accounts is off ({account} is live or doesn't say)"
            ))),
            FollowerKind::Live if !self.copier.live_followers.contains(account) => Err(deny(
                format!("copying to the live account {account} isn't confirmed"),
            )),
            FollowerKind::Live => Ok(()),
        }
    }
}
