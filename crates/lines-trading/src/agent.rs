//! Agent trading types and fail-closed hard limits enforced inside `TradingCore` (decision 0040, M2).
//!
//! Every agent command enters `TradingCore` tagged with [`Source::Agent`] (`Origin::Automated`)
//! and must pass [`AgentLimits`] before any broker dispatch, regardless of UI approval.

use std::fmt;

use lines_core::ProductId;
use serde::{Deserialize, Serialize};

use crate::types::Money;

/// Identifier for one agent client / session inside `TradingCore`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AgentId(pub u32);

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "agent#{}", self.0)
    }
}

/// Fail-closed hard limits enforced inside `TradingCore::handle` for every `Source::Agent`
/// command (decision 0040 §4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentLimits {
    /// Products an agent may trade. Empty by default (deny all until explicitly allowlisted).
    #[serde(default, with = "product_ids_serde")]
    pub allowed_products: Vec<ProductId>,
    /// Maximum quantity per single order (in product qty units). Default: 1.
    #[serde(default = "default_max_order_qty")]
    pub max_order_qty: i64,
    /// Maximum worst-case position per contract (position + open working orders on same side).
    /// Default: 2.
    #[serde(default = "default_max_position")]
    pub max_position: i64,
    /// Maximum notional per order in currency units. Default: $500,000.
    #[serde(default = "default_max_notional")]
    pub max_notional: Money,
    /// Maximum new order submits per trailing 60s window. Default: 6.
    #[serde(default = "default_max_submits_per_min")]
    pub max_submits_per_min: u32,
    /// Maximum order modifies per trailing 60s window. Default: 12.
    #[serde(default = "default_max_modifies_per_min")]
    pub max_modifies_per_min: u32,
    /// Maximum daily loss (realised + unrealised on `Source::Agent` fills) before `StopAgent`
    /// trips automatically. Default: $500.
    #[serde(default = "default_max_daily_loss")]
    pub max_daily_loss: Money,
    /// Hard-off in M2 (`AccountKind::Unknown` is treated as live and rejected).
    #[serde(default)]
    pub allow_live: bool,
}

mod product_ids_serde {
    use lines_core::ProductId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(v: &[ProductId], s: S) -> Result<S::Ok, S::Error> {
        let raw: Vec<u32> = v.iter().map(|p| p.0).collect();
        raw.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<ProductId>, D::Error> {
        let raw = Vec::<u32>::deserialize(d)?;
        Ok(raw.into_iter().map(ProductId).collect())
    }
}

fn default_max_order_qty() -> i64 {
    1
}
fn default_max_position() -> i64 {
    2
}
fn default_max_notional() -> Money {
    Money::whole(500_000)
}
fn default_max_submits_per_min() -> u32 {
    6
}
fn default_max_modifies_per_min() -> u32 {
    12
}
fn default_max_daily_loss() -> Money {
    Money::whole(500)
}

impl Default for AgentLimits {
    fn default() -> Self {
        AgentLimits {
            allowed_products: Vec::new(),
            max_order_qty: default_max_order_qty(),
            max_position: default_max_position(),
            max_notional: default_max_notional(),
            max_submits_per_min: default_max_submits_per_min(),
            max_modifies_per_min: default_max_modifies_per_min(),
            max_daily_loss: default_max_daily_loss(),
            allow_live: false,
        }
    }
}

impl AgentLimits {
    /// Validate limits before installing them on `TradingCore`.
    pub fn validate(&self) -> Result<(), String> {
        if self.allow_live {
            return Err("live agent trading is disabled in M2 (allow_live must be false)".into());
        }
        if self.max_order_qty <= 0 {
            return Err("max_order_qty must be positive".into());
        }
        if self.max_position < self.max_order_qty {
            return Err("max_position must be at least max_order_qty".into());
        }
        if self.max_notional.0 <= 0 {
            return Err("max_notional must be positive".into());
        }
        if self.max_submits_per_min == 0 {
            return Err("max_submits_per_min must be positive".into());
        }
        if self.max_modifies_per_min == 0 {
            return Err("max_modifies_per_min must be positive".into());
        }
        if self.max_daily_loss.0 <= 0 {
            return Err("max_daily_loss must be positive".into());
        }
        Ok(())
    }
}

/// Current kill-switch state of agent trading in `TradingCore`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Active,
    Stopped { reason: String },
}
