//! Account groups (decision 0006: the OMS supports them from day one; the copier, roadmap 14,
//! builds on them). A group is a name and its member accounts, in the order they were given.
//! An account may be in several groups. Groups carry no rules of their own: prop rules, risk
//! limits and guardrails stay per account, and a group command is its member accounts' own
//! commands, one per member, each checked (or not) exactly as it would be alone.
//!
//! A group order ([`crate::Command::GroupPlace`]) is one order per member at its size: the
//! order's own quantity (1:1) unless the group gives the member a [`MemberSize`]. Sizes are
//! kept for the trade copier (roadmap 14: a follower's ratio); nothing in the app sets one
//! yet.
//!
//! A group with a `leader` is a **copy group** (roadmap 14, `docs/briefs/copier.md` B3–B7):
//! its other members follow the leader (`crate::copier`). Its saved fields (`leader`, `copy`,
//! `maps`, `throttle`) are all optional, so groups saved before them read unchanged.
//! [`copy_qty`] and [`map_position`] size a follower exactly from the leader's quantity,
//! across a contract map (NQ → MNQ), never rounding (decision 0002).

use std::collections::{BTreeMap, BTreeSet};

use lines_core::{ContractKey, Product, ProductKind, Qty};
use serde::{Deserialize, Serialize};

use crate::command::{Reject, RejectCode};
use crate::types::{AccountId, CommandId, OrderId};

/// The longest group name, in characters.
pub const MAX_NAME_CHARS: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountGroup {
    pub name: String,
    /// In the order given; never twice the same account.
    #[serde(default)]
    pub members: Vec<AccountId>,
    /// A member's size in a group order, when not 1:1 (members only; optional, none: every
    /// member 1:1). Set with the copy settings (`Command::SetCopy`, Settings › Groups).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sizing: BTreeMap<AccountId, MemberSize>,
    /// The copy group's leader (a member): the others copy it (roadmap 14). `None`: not a
    /// copy group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<AccountId>,
    /// What followers copy (`None`: [`CopyMode::Fills`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyMode>,
    /// A follower's contract map (leader product → follower product). A product it doesn't
    /// map is copied as the same product.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub maps: BTreeMap<AccountId, ContractMap>,
    /// A follower's throttles: consistency ceiling and drawdown-buffer tiers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub throttle: BTreeMap<AccountId, FollowerPolicy>,
    /// "Pause copying" on the whole group (a person's, kept until "Resume copying"): no
    /// follower gets new entries; exits still follow the leader, so nothing is stranded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// Followers a person paused one by one (the same as `paused`, for them alone).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub paused_followers: BTreeSet<AccountId>,
}

/// A copy group's settings as `Command::SetCopy` gives them whole (Settings › Groups): every
/// field replaces the group's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopySettings {
    /// `None`: not a copy group (group orders only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader: Option<AccountId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyMode>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sizing: BTreeMap<AccountId, MemberSize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub maps: BTreeMap<AccountId, ContractMap>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub throttle: BTreeMap<AccountId, FollowerPolicy>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub paused_followers: BTreeSet<AccountId>,
}

impl CopySettings {
    /// A group's settings as they are now (the start of an edit).
    pub fn of(g: &AccountGroup) -> CopySettings {
        CopySettings {
            leader: g.leader.clone(),
            copy: g.copy,
            sizing: g.sizing.clone(),
            maps: g.maps.clone(),
            throttle: g.throttle.clone(),
            paused: g.paused,
            paused_followers: g.paused_followers.clone(),
        }
    }

    /// Checked against the group's `members`: the leader and every account named are members,
    /// no size has a zero part, every map is one `copy_qty` allows, every throttle has a usable
    /// shape. `preset` gives an account's prop rules where they are known (a ceiling needs a
    /// profit target, tiers a trailing drawdown); `None` for an account whose rules this core
    /// can't see (a venue's), whose shape alone is checked.
    pub fn check(
        &self,
        members: &[AccountId],
        preset: impl Fn(&AccountId) -> Option<Option<crate::rules::RulePreset>>,
    ) -> Result<(), Reject> {
        let member = |a: &AccountId| -> Result<(), Reject> {
            if members.contains(a) {
                Ok(())
            } else {
                Err(Reject::new(
                    RejectCode::Invalid,
                    format!("{a} isn't a member of the group"),
                ))
            }
        };
        if let Some(l) = &self.leader {
            member(l)?;
        }
        for (a, s) in &self.sizing {
            member(a)?;
            if s.num == 0 || s.den == 0 {
                return Err(Reject::new(
                    RejectCode::Invalid,
                    format!("a copy ratio can't have a zero part ({s})"),
                ));
            }
        }
        for (a, m) in &self.maps {
            member(a)?;
            m.check()?;
        }
        for (a, p) in &self.throttle {
            member(a)?;
            match preset(a) {
                Some(rules) => p.check(rules.as_ref())?,
                None => p.check_shape()?,
            }
        }
        for a in &self.paused_followers {
            member(a)?;
        }
        Ok(())
    }

    /// Applied to `g` (after [`CopySettings::check`]).
    pub fn apply(self, g: &mut AccountGroup) {
        g.leader = self.leader;
        g.copy = self.copy;
        g.sizing = self.sizing;
        g.maps = self.maps;
        g.throttle = self.throttle;
        g.paused = self.paused;
        g.paused_followers = self.paused_followers;
    }
}

/// What a copy group's followers copy.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyMode {
    /// A market order after each leader fill, sized from the leader's whole position.
    #[default]
    Fills,
    /// The leader's single working orders are mirrored (placed, moved, canceled); whatever
    /// else moves the leader's position (brackets, Flatten, a refused mirror) follows by fills.
    /// Paper followers only for now.
    WorkingOrders,
}

/// A follower's contract map: leader product symbol → follower product symbol (`"NQ"` →
/// `"MNQ"`). Allowed only between the same product or two products sharing one explicit micro
/// product and the same price grid ([`ContractMap::check`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ContractMap(pub BTreeMap<String, String>);

impl ContractMap {
    /// The follower product for the leader's `from` (the same product when unmapped). `Err`
    /// when the map names a product the catalog doesn't know, or one that can't be mapped.
    pub fn product_for(&self, from: &Product) -> Result<Product, Reject> {
        let Some(sym) = self.0.get(from.symbol) else {
            return Ok(from.clone());
        };
        let to = lines_feed::catalog::by_symbol(sym).ok_or_else(|| {
            Reject::new(
                RejectCode::UnknownContract,
                format!("no product {sym} to map {} to", from.symbol),
            )
        })?;
        mapping(from, &to)?;
        Ok(to)
    }

    /// The follower's contract for the leader's `contract`: the mapped product, same delivery
    /// (NQ Dec → MNQ Dec; the two share a listing cycle).
    pub fn contract_for(&self, contract: ContractKey) -> Result<(ContractKey, Product), Reject> {
        let from = lines_feed::catalog::get(contract.product)
            .ok_or_else(|| Reject::new(RejectCode::UnknownContract, "unknown leader product"))?;
        let to = self.product_for(&from)?;
        let out = ContractKey {
            product: to.id,
            delivery: contract.delivery,
        };
        if !to.lists(&out) {
            return Err(Reject::new(
                RejectCode::UnknownContract,
                format!("{} doesn't list the leader's delivery", to.symbol),
            ));
        }
        Ok((out, to))
    }

    /// Every pair is a mapping [`copy_qty`] allows (checked when the map is saved).
    pub fn check(&self) -> Result<(), Reject> {
        for (from, to) in &self.0 {
            let f = lines_feed::catalog::by_symbol(from).ok_or_else(|| {
                Reject::new(RejectCode::UnknownContract, format!("no product {from}"))
            })?;
            let t = lines_feed::catalog::by_symbol(to).ok_or_else(|| {
                Reject::new(RejectCode::UnknownContract, format!("no product {to}"))
            })?;
            mapping(&f, &t)?;
        }
        Ok(())
    }
}

/// The micro units of one contract of `p` for mapping: its explicit micro relation's
/// `per_contract` (1 for the micro itself), with the micro product. `None` without one:
/// [`Product::micro_units`]' 10 for any full-size future is a prop-cap estimate, never an
/// equivalence, and is not used here.
fn micro_of(p: &Product) -> Option<(lines_core::ProductId, i128)> {
    let m = p.micro?;
    (p.qty.decimals == 0 && matches!(p.kind, ProductKind::Future { .. }))
        .then_some((m.micro, i128::from(m.per_contract)))
}

/// `micro(from)` and `micro(to)` for a mapping from `from` to `to`: (1, 1) for the same
/// product; else both must share one explicit micro product and the same price grid.
fn mapping(from: &Product, to: &Product) -> Result<(i128, i128), Reject> {
    if from.id == to.id {
        return Ok((1, 1));
    }
    let refuse = || {
        Reject::new(
            RejectCode::Invalid,
            format!("no mapping from {} to {}", from.symbol, to.symbol),
        )
    };
    let (Some((mf, uf)), Some((mt, ut))) = (micro_of(from), micro_of(to)) else {
        return Err(refuse());
    };
    if mf != mt {
        return Err(refuse());
    }
    // Prices carry over unchanged, so the two must share a price scale and tick.
    if from.price.scale != to.price.scale || from.price.tick != to.price.tick {
        return Err(Reject::new(
            RejectCode::Invalid,
            format!(
                "no mapping from {} to {}: their prices aren't on the same grid",
                from.symbol, to.symbol
            ),
        ));
    }
    Ok((uf, ut))
}

fn gcd(a: i128, b: i128) -> i128 {
    let (mut a, mut b) = (a.abs(), b.abs());
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// A follower's quantity or position, from the leader's, exactly.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Mapped {
    /// A whole number of contracts (signed for positions).
    Whole(i64),
    /// Not a whole number: `num / den`, reduced (`den > 1`). Never rounded.
    NotWhole { num: i128, den: i128 },
}

/// `q × num × micro(from) / (den × micro(to))`, reduced: `Err` when there is no mapping from
/// `from` to `to` or the size is unusable (a zero denominator).
fn scaled(q: i64, size: MemberSize, from: &Product, to: &Product) -> Result<Mapped, Reject> {
    let (uf, ut) = mapping(from, to)?;
    // A hand-edited file can hold either: 0/n would flatten every copy, n/0 divides by zero.
    if size.den == 0 || size.num == 0 {
        return Err(Reject::new(
            RejectCode::Invalid,
            format!("a size can't be {size}"),
        ));
    }
    let n = i128::from(q) * i128::from(size.num) * uf;
    let d = i128::from(size.den) * ut;
    let g = gcd(n, d).max(1);
    let (n, d) = (n / g, d / g);
    if d == 1 {
        i64::try_from(n)
            .map(Mapped::Whole)
            .map_err(|_| Reject::new(RejectCode::Invalid, "the copied size is too large"))
    } else {
        Ok(Mapped::NotWhole { num: n, den: d })
    }
}

/// A follower's order quantity for the leader's `q` of `from`, at `size`, in `to` (roadmap 14,
/// brief B3): `q × num × micro(from) / (den × micro(to))`, computed in `i128`. It must be a
/// whole number above zero; otherwise the follower is refused with the exact fraction
/// ("1 × 1/3 NQ → 10/3 MNQ is not whole"), never rounded (decision 0002).
pub fn copy_qty(q: Qty, size: MemberSize, from: &Product, to: &Product) -> Result<Qty, Reject> {
    if q.0 <= 0 {
        return Err(Reject::new(
            RejectCode::Invalid,
            "a copied quantity must be above zero",
        ));
    }
    match scaled(q.0, size, from, to)? {
        Mapped::Whole(n) if n > 0 => Ok(Qty(n)),
        Mapped::Whole(n) => Err(Reject::new(
            RejectCode::Invalid,
            format!(
                "{} × {}/{} {} → {n} {} is not above zero",
                q.0, size.num, size.den, from.symbol, to.symbol
            ),
        )),
        Mapped::NotWhole { num, den } => Err(Reject::new(
            RejectCode::Invalid,
            format!(
                "{} × {}/{} {} → {num}/{den} {} is not whole",
                q.0, size.num, size.den, from.symbol, to.symbol
            ),
        )),
    }
}

/// The follower position matching the leader's signed `position` (brief B5): [`copy_qty`]'s
/// formula, signed, and 0 for a flat leader. `Err` only when there is no mapping.
pub fn map_position(
    position: i64,
    size: MemberSize,
    from: &Product,
    to: &Product,
) -> Result<Mapped, Reject> {
    scaled(position, size, from, to)
}

/// A follower's throttles (roadmap 14, brief B6 and B7). Both optional; saved with the group.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowerPolicy {
    /// Pause entries once today's P&L reaches a share of the profit base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consistency_ceiling: Option<Ceiling>,
    /// Smaller copies as the trailing-drawdown cushion narrows (empty: off). Below the lowest
    /// tier, entries pause.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buffer_tiers: Vec<Tier>,
}

/// The consistency ceiling: pause when today's P&L × 100 ≥ `pct` × the base.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ceiling {
    /// Whole percent, below the firm's rule (28 for a 30 % rule).
    pub pct: u8,
    pub of: CeilingBase,
    pub on_reach: OnReach,
}

/// What the ceiling's percentage is of.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CeilingBase {
    /// The preset's profit target.
    ProfitTarget,
    /// The larger of the profit target and the total profit so far (open P&L included).
    TotalProfit,
}

/// What reaching the ceiling does.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnReach {
    /// No new entries for the rest of the trade date; exits still follow the leader.
    Pause,
    /// The pause, and the follower is flattened (as `Source::Copier`, through the copier
    /// gate).
    PauseAndFlatten,
}

/// A drawdown-buffer tier: at a cushion of at least `min_cushion_pct` % of the trailing
/// drawdown, copies are the follower's size × `factor`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier {
    pub min_cushion_pct: u8,
    pub factor: MemberSize,
}

impl Tier {
    /// The tiers switched on by default: ≥ 75 % 1/1, ≥ 50 % 1/2, ≥ 25 % 1/4 (below: paused).
    pub fn defaults() -> Vec<Tier> {
        [(75, 1), (50, 2), (25, 4)]
            .into_iter()
            .map(|(min_cushion_pct, den)| Tier {
                min_cushion_pct,
                factor: MemberSize { num: 1, den },
            })
            .collect()
    }
}

impl FollowerPolicy {
    /// Whether this policy can be switched on for a follower under `preset` (Settings says why
    /// not): a ceiling needs a profit target above zero and a percentage of 1 to 100; tiers
    /// need a trailing drawdown, percentages up to 100 and usable factors.
    pub fn check(&self, preset: Option<&crate::rules::RulePreset>) -> Result<(), Reject> {
        let invalid = |m: &str| Err(Reject::new(RejectCode::Invalid, m.to_owned()));
        self.check_shape()?;
        if self.consistency_ceiling.is_some()
            && !preset.and_then(|p| p.profit_target).is_some_and(|t| t > 0)
        {
            return invalid("the consistency ceiling needs the account's profit target");
        }
        if !self.buffer_tiers.is_empty()
            && !preset
                .and_then(|p| p.trailing_drawdown.as_ref())
                .is_some_and(|d| d.amount > 0)
        {
            return invalid("drawdown tiers need the account's trailing drawdown");
        }
        Ok(())
    }

    /// The policy's own shape, whatever the account's rules: a ceiling of 1 to 100 %, tiers
    /// with cushions up to 100 %, sizes with no zero part, no two tiers at one cushion.
    pub fn check_shape(&self) -> Result<(), Reject> {
        let invalid = |m: &str| Err(Reject::new(RejectCode::Invalid, m.to_owned()));
        if let Some(c) = self.consistency_ceiling
            && !(1..=100).contains(&c.pct)
        {
            return invalid("the consistency ceiling is 1 to 100 %");
        }
        if !self.buffer_tiers.is_empty() {
            for (i, t) in self.buffer_tiers.iter().enumerate() {
                if t.min_cushion_pct > 100 {
                    return invalid("a tier's cushion is at most 100 %");
                }
                if t.factor.num == 0 || t.factor.den == 0 {
                    return invalid("a tier's size can't be zero");
                }
                if self.buffer_tiers[..i]
                    .iter()
                    .any(|o| o.min_cushion_pct == t.min_cushion_pct)
                {
                    return invalid("two tiers start at the same cushion");
                }
            }
        }
        Ok(())
    }
}

/// A member's size in a group order: the order's quantity × `num` / `den`, exact. A size that
/// isn't a whole number of contracts, or is zero, refuses that member's order (never rounded,
/// decision 0002).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberSize {
    pub num: u32,
    pub den: u32,
}

impl MemberSize {
    pub const ONE: MemberSize = MemberSize { num: 1, den: 1 };

    /// `qty` at this size, if it is a whole number of contracts above zero.
    pub fn of(self, qty: Qty) -> Option<Qty> {
        if self.den == 0 {
            return None;
        }
        let n = i128::from(qty.0) * i128::from(self.num);
        let d = i128::from(self.den);
        (n % d == 0 && n / d > 0)
            .then(|| i64::try_from(n / d).ok().map(Qty))
            .flatten()
    }

    /// `self × other`, reduced by their gcd (a ratio times a tier factor). `None` if a part
    /// doesn't fit a `u32` or either size has a zero part (unusable, from a hand-edited file).
    pub fn times(self, other: MemberSize) -> Option<MemberSize> {
        if self.num == 0 || self.den == 0 || other.num == 0 || other.den == 0 {
            return None;
        }
        let n = u64::from(self.num) * u64::from(other.num);
        let d = u64::from(self.den) * u64::from(other.den);
        let g = gcd(i128::from(n), i128::from(d)).max(1) as u64;
        Some(MemberSize {
            num: u32::try_from(n / g).ok()?,
            den: u32::try_from(d / g).ok()?,
        })
    }
}

impl std::fmt::Display for MemberSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

impl AccountGroup {
    /// A member's size (1:1 unless the group says otherwise).
    pub fn size_of(&self, account: &AccountId) -> MemberSize {
        self.sizing.get(account).copied().unwrap_or(MemberSize::ONE)
    }

    /// A copy group's leader, if it is still a member.
    pub fn copy_leader(&self) -> Option<&AccountId> {
        self.leader.as_ref().filter(|l| self.members.contains(l))
    }

    /// A copy group's followers: every member but the leader, in order (none without a
    /// leader).
    pub fn followers(&self) -> impl Iterator<Item = &AccountId> {
        let leader = self.copy_leader();
        self.members
            .iter()
            .filter(move |m| leader.is_some_and(|l| l != *m))
    }
}

/// One member's part of a group command ([`crate::Event::GroupCommand`]): the member's own
/// command (`command`, an id from the internal range) and its result, as that command alone
/// would have answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberResult {
    pub account: AccountId,
    pub command: CommandId,
    pub result: Result<Vec<OrderId>, Reject>,
    /// The outcome isn't known yet: the member's venue hasn't answered (the app's per-venue
    /// split gives up waiting after a while). `result` is then `Ok` with no orders; readers
    /// check this first, and it never counts as refused (the venue may have placed it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

impl MemberResult {
    /// A member's answered result.
    pub fn new(
        account: AccountId,
        command: CommandId,
        result: Result<Vec<OrderId>, Reject>,
    ) -> Self {
        MemberResult {
            account,
            command,
            result,
            pending: false,
        }
    }
}

/// A member's quantity in a group order: `qty` at `size`, refused (never rounded) when it isn't
/// a whole number of contracts above zero.
pub fn sized(qty: Qty, size: MemberSize) -> Result<Qty, Reject> {
    size.of(qty).ok_or_else(|| {
        Reject::new(
            RejectCode::Invalid,
            format!(
                "{} x {}/{} is not a whole number of contracts",
                qty.0, size.num, size.den
            ),
        )
    })
}

/// A group name as it is kept: trimmed; refused when empty, longer than [`MAX_NAME_CHARS`] or
/// holding a control character.
pub fn clean_name(name: &str) -> Result<String, Reject> {
    clean_name_of(name, "group")
}

/// A name of a `what` (a group, a paper account) as it is kept, as [`clean_name`].
pub fn clean_name_of(name: &str, what: &str) -> Result<String, Reject> {
    let n = name.trim();
    let article = if what.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    if n.is_empty() {
        return Err(Reject::new(
            RejectCode::Invalid,
            format!("{article} {what} needs a name"),
        ));
    }
    if n.chars().count() > MAX_NAME_CHARS {
        return Err(Reject::new(
            RejectCode::Invalid,
            format!("{article} {what} name is at most {MAX_NAME_CHARS} characters"),
        ));
    }
    if n.chars().any(char::is_control) {
        return Err(Reject::new(
            RejectCode::Invalid,
            format!("{article} {what} name can't hold control characters"),
        ));
    }
    Ok(n.to_owned())
}

/// Whether two names are the same group's: names are unique ignoring case, so "Evals" and
/// "evals" can't be two groups a person would mistake for each other.
pub fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

/// Members as kept: duplicates refused (a list naming an account twice is a mistake, not a
/// request to flatten it twice).
pub fn check_members(members: &[AccountId]) -> Result<(), Reject> {
    for (i, m) in members.iter().enumerate() {
        if members[..i].contains(m) {
            return Err(Reject::new(
                RejectCode::Invalid,
                format!("{m} is listed twice"),
            ));
        }
    }
    Ok(())
}

/// Saved groups as restored: names cleaned, a later group with a name already taken dropped,
/// members deduplicated (first kept). Members are kept even if no such account is known yet:
/// a broker venue lists its accounts after it connects.
pub fn restored(saved: Vec<AccountGroup>) -> Vec<AccountGroup> {
    let mut out: Vec<AccountGroup> = Vec::with_capacity(saved.len());
    for g in saved {
        let Ok(name) = clean_name(&g.name) else {
            continue;
        };
        if out.iter().any(|o| same_name(&o.name, &name)) {
            continue;
        }
        let mut members: Vec<AccountId> = Vec::with_capacity(g.members.len());
        for m in g.members {
            if !members.contains(&m) {
                members.push(m);
            }
        }
        let sizing = g
            .sizing
            .into_iter()
            .filter(|(a, _)| members.contains(a))
            .collect();
        let leader = g.leader.filter(|l| members.contains(l));
        let maps = g
            .maps
            .into_iter()
            .filter(|(a, _)| members.contains(a))
            .collect();
        let throttle = g
            .throttle
            .into_iter()
            .filter(|(a, _)| members.contains(a))
            .collect();
        let paused_followers = g
            .paused_followers
            .into_iter()
            .filter(|a| members.contains(a))
            .collect();
        out.push(AccountGroup {
            name,
            members,
            sizing,
            leader,
            copy: g.copy,
            maps,
            throttle,
            paused: g.paused,
            paused_followers,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_feed::catalog;

    fn p(sym: &str) -> Product {
        catalog::by_symbol(sym).unwrap()
    }

    fn size(num: u32, den: u32) -> MemberSize {
        MemberSize { num, den }
    }

    /// Brief B3's examples, exactly.
    #[test]
    fn copy_qty_maps_minis_and_micros_exactly() {
        let one = MemberSize::ONE;
        assert_eq!(copy_qty(Qty(1), one, &p("NQ"), &p("MNQ")), Ok(Qty(10)));
        assert_eq!(
            copy_qty(Qty(2), size(1, 2), &p("ES"), &p("MES")),
            Ok(Qty(10))
        );
        let r = copy_qty(Qty(5), one, &p("MNQ"), &p("NQ")).unwrap_err();
        assert_eq!(
            r.message, "5 × 1/1 MNQ → 1/2 NQ is not whole",
            "5/10 reduced"
        );
        assert_eq!(copy_qty(Qty(10), one, &p("MNQ"), &p("NQ")), Ok(Qty(1)));
        let r = copy_qty(Qty(1), size(1, 3), &p("NQ"), &p("MNQ")).unwrap_err();
        assert_eq!(r.message, "1 × 1/3 NQ → 10/3 MNQ is not whole");
        // The same product: the ratio alone.
        assert_eq!(copy_qty(Qty(3), size(3, 1), &p("ES"), &p("ES")), Ok(Qty(9)));
        assert_eq!(copy_qty(Qty(4), size(1, 2), &p("ZB"), &p("ZB")), Ok(Qty(2)));
    }

    #[test]
    fn copy_qty_refuses_unmapped_zero_and_negative() {
        let one = MemberSize::ONE;
        // No shared micro: never the 10× prop-cap estimate.
        let r = copy_qty(Qty(1), one, &p("ZB"), &p("ZN")).unwrap_err();
        assert_eq!(r.message, "no mapping from ZB to ZN");
        assert!(
            copy_qty(Qty(1), one, &p("ES"), &p("MNQ")).is_err(),
            "other micro"
        );
        assert!(copy_qty(Qty(1), one, &p("NQ"), &p("ES")).is_err());
        assert!(copy_qty(Qty(0), one, &p("ES"), &p("ES")).is_err());
        assert!(copy_qty(Qty(-1), one, &p("ES"), &p("ES")).is_err());
        assert!(copy_qty(Qty(1), size(0, 1), &p("ES"), &p("ES")).is_err());
        assert!(copy_qty(Qty(1), size(1, 0), &p("ES"), &p("ES")).is_err());
        // Overflow is refused, never wrapped.
        assert!(copy_qty(Qty(i64::MAX), size(u32::MAX, 1), &p("NQ"), &p("MNQ")).is_err());
    }

    /// Integer results only, and there and back at 1:1 is the identity when whole: every
    /// quantity 1..=200 and ratio up to 6/6, across every allowed pair.
    #[test]
    fn copy_qty_is_exact_and_round_trips() {
        let pairs = [("NQ", "MNQ"), ("ES", "MES"), ("MNQ", "NQ"), ("ES", "ES")];
        for (a, b) in pairs {
            let (pa, pb) = (p(a), p(b));
            for q in 1..=200i64 {
                for num in 1..=6u32 {
                    for den in 1..=6u32 {
                        let exact = |n: i128, d: i128| (n % d == 0).then_some(n / d);
                        let (ua, ub) = mapping(&pa, &pb).unwrap();
                        let want =
                            exact(i128::from(q) * i128::from(num) * ua, i128::from(den) * ub);
                        let got = copy_qty(Qty(q), size(num, den), &pa, &pb).ok();
                        assert_eq!(
                            got.map(|x| i128::from(x.0)),
                            want,
                            "{q} {a}->{b} {num}/{den}"
                        );
                    }
                }
                if let Ok(there) = copy_qty(Qty(q), MemberSize::ONE, &pa, &pb) {
                    assert_eq!(copy_qty(there, MemberSize::ONE, &pb, &pa), Ok(Qty(q)));
                }
            }
        }
    }

    #[test]
    fn map_position_is_signed_and_zero_when_flat() {
        let one = MemberSize::ONE;
        assert_eq!(
            map_position(0, one, &p("NQ"), &p("MNQ")),
            Ok(Mapped::Whole(0))
        );
        assert_eq!(
            map_position(-2, one, &p("NQ"), &p("MNQ")),
            Ok(Mapped::Whole(-20))
        );
        assert_eq!(
            map_position(-1, size(1, 2), &p("NQ"), &p("NQ")),
            Ok(Mapped::NotWhole { num: -1, den: 2 })
        );
        assert!(map_position(1, one, &p("ZB"), &p("ZN")).is_err());
    }

    #[test]
    fn contract_maps_check_and_resolve() {
        let m = ContractMap([("NQ".to_owned(), "MNQ".to_owned())].into());
        assert!(m.check().is_ok());
        let nq = p("NQ");
        let k = nq
            .contracts_from(lines_core::CivilDate::new(2026, 11, 6).unwrap())
            .next()
            .unwrap();
        let (fk, fp) = m.contract_for(k).unwrap();
        assert_eq!((fp.symbol, fk.delivery), ("MNQ", k.delivery));
        // Unmapped: the same product.
        let es = p("ES");
        assert_eq!(m.product_for(&es).unwrap().id, es.id);
        assert!(
            ContractMap([("ZB".into(), "ZN".into())].into())
                .check()
                .is_err()
        );
        assert!(
            ContractMap([("NQ".into(), "NOPE".into())].into())
                .check()
                .is_err()
        );
    }

    #[test]
    fn sizes_multiply_reduced() {
        assert_eq!(size(1, 2).times(size(1, 2)), Some(size(1, 4)));
        assert_eq!(size(2, 3).times(size(3, 4)), Some(size(1, 2)));
        assert_eq!(size(3, 1).times(size(1, 3)), Some(MemberSize::ONE));
        assert_eq!(size(u32::MAX, 1).times(size(2, 1)), None);
    }

    /// The copy fields are optional: a group saved before them reads unchanged, and a full
    /// copy group round-trips.
    #[test]
    fn copy_fields_are_optional_and_round_trip() {
        let old: AccountGroup = serde_json::from_str(r#"{"name":"G","members":["a"]}"#).unwrap();
        assert_eq!(old.leader, None);
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            r#"{"name":"G","members":["a"]}"#
        );
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        let g = AccountGroup {
            name: "Copy".into(),
            members: vec![a.clone(), b.clone()],
            leader: Some(a.clone()),
            copy: Some(CopyMode::WorkingOrders),
            maps: [(b.clone(), ContractMap([("NQ".into(), "MNQ".into())].into()))].into(),
            throttle: [(
                b.clone(),
                FollowerPolicy {
                    consistency_ceiling: Some(Ceiling {
                        pct: 28,
                        of: CeilingBase::TotalProfit,
                        on_reach: OnReach::PauseAndFlatten,
                    }),
                    buffer_tiers: Tier::defaults(),
                },
            )]
            .into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&g).unwrap();
        assert_eq!(serde_json::from_str::<AccountGroup>(&json).unwrap(), g);
        assert_eq!(g.followers().collect::<Vec<_>>(), vec![&b]);
        // Restoring drops a leader, map or throttle for an account no longer a member.
        let mut gone = g.clone();
        gone.members = vec![b.clone()];
        let r = restored(vec![gone]);
        assert_eq!(r[0].leader, None);
        assert!(r[0].maps.contains_key(&b));
    }

    #[test]
    fn follower_policies_need_their_rules() {
        let preset = crate::rules::presets().remove(0);
        let ceiling = FollowerPolicy {
            consistency_ceiling: Some(Ceiling {
                pct: 28,
                of: CeilingBase::ProfitTarget,
                on_reach: OnReach::Pause,
            }),
            ..Default::default()
        };
        assert!(ceiling.check(Some(&preset)).is_ok());
        assert!(ceiling.check(None).is_err());
        let no_target = crate::rules::RulePreset {
            profit_target: None,
            ..preset.clone()
        };
        assert!(ceiling.check(Some(&no_target)).is_err());
        let tiers = FollowerPolicy {
            buffer_tiers: Tier::defaults(),
            ..Default::default()
        };
        assert!(tiers.check(Some(&preset)).is_ok());
        let no_dd = crate::rules::RulePreset {
            trailing_drawdown: None,
            ..preset
        };
        assert!(tiers.check(Some(&no_dd)).is_err());
    }

    #[test]
    fn member_sizes_are_exact_or_refused() {
        assert_eq!(MemberSize::ONE.of(Qty(3)), Some(Qty(3)));
        let half = MemberSize { num: 1, den: 2 };
        assert_eq!(half.of(Qty(4)), Some(Qty(2)));
        assert_eq!(half.of(Qty(3)), None, "never rounded");
        assert_eq!(MemberSize { num: 10, den: 1 }.of(Qty(2)), Some(Qty(20)));
        assert_eq!(MemberSize { num: 0, den: 1 }.of(Qty(2)), None);
        assert_eq!(MemberSize { num: 1, den: 0 }.of(Qty(2)), None);
    }

    #[test]
    fn names_are_trimmed_bounded_and_unique_ignoring_case() {
        assert_eq!(clean_name("  Evals ").unwrap(), "Evals");
        assert!(clean_name("   ").is_err());
        assert!(clean_name(&"x".repeat(MAX_NAME_CHARS)).is_ok());
        assert!(clean_name(&"x".repeat(MAX_NAME_CHARS + 1)).is_err());
        assert!(clean_name("a\nb").is_err());
        assert!(same_name("Evals", " evals"));
        assert!(!same_name("Evals", "Evals 2"));
    }

    #[test]
    fn a_member_listed_twice_is_refused() {
        let a = AccountId::new("a");
        assert!(check_members(&[a.clone(), AccountId::new("b")]).is_ok());
        assert_eq!(
            check_members(&[a.clone(), a]).unwrap_err().code,
            RejectCode::Invalid
        );
    }

    #[test]
    fn restoring_drops_bad_names_and_repeats() {
        let g = |n: &str, m: &[&str]| AccountGroup {
            name: n.into(),
            members: m.iter().map(|s| AccountId::new(s)).collect(),
            ..Default::default()
        };
        let out = restored(vec![
            g(" Evals ", &["a", "b", "a"]),
            g("evals", &["c"]),
            g("", &["d"]),
            g("Funded", &["unknown-yet"]),
        ]);
        assert_eq!(
            out,
            vec![g("Evals", &["a", "b"]), g("Funded", &["unknown-yet"])]
        );
    }

    /// Sizes from a hand-edited file are checked where they are used: 0/n would flatten every
    /// copy and n/0 divides by zero, so both are refused, never applied.
    #[test]
    fn deserialized_zero_sizes_are_refused() {
        for bad in [r#"{"num":0,"den":1}"#, r#"{"num":1,"den":0}"#] {
            let s: MemberSize = serde_json::from_str(bad).unwrap();
            assert!(copy_qty(Qty(1), s, &p("NQ"), &p("NQ")).is_err(), "{bad}");
            assert!(map_position(3, s, &p("NQ"), &p("NQ")).is_err(), "{bad}");
            assert!(map_position(0, s, &p("NQ"), &p("NQ")).is_err(), "{bad}");
            assert_eq!(s.times(MemberSize::ONE), None, "{bad}");
            assert_eq!(MemberSize::ONE.times(s), None, "{bad}");
        }
    }

    /// A mapped contract must be one the follower's product lists.
    #[test]
    fn a_mapped_contract_must_be_listed() {
        let map = ContractMap([("NQ".to_owned(), "MNQ".to_owned())].into());
        let dec = ContractKey::monthly(catalog::NQ, 2026, lines_core::Month::new(12).unwrap());
        assert_eq!(map.contract_for(dec).unwrap().0.product, catalog::MNQ);
        // January isn't in the quarterly cycle.
        let jan = ContractKey::monthly(catalog::NQ, 2027, lines_core::Month::new(1).unwrap());
        assert_eq!(
            map.contract_for(jan).unwrap_err().code,
            RejectCode::UnknownContract
        );
    }
}
