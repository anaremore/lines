//! The trade copier (roadmap 14, `docs/briefs/copier.md` B3–B7): a copy group's followers do
//! what its leader does.
//!
//! [`CopierEngine`] is pure (decision 0025's pattern): the trading events go in
//! ([`CopierEngine::on_event`], with the time and trade date passed in), follower actions come
//! out ([`CopierEngine::take_actions`]), each as one command from [`Source::Copier`] that the
//! caller submits and names back ([`CopierEngine::sent`]). No I/O, no clock, no randomness, and
//! ordered maps only, so a replay copies the same way every time. The caller runs it on its
//! own thread, never the UI's (decision 0012).
//!
//! - **Sizing** ([`crate::group::copy_qty`]): a follower's ratio and contract map, exact, never
//!   rounded. A follower's own risk limits, prop rules and guardrails check each copy as its
//!   own command, and the copier gate (`core/copier_gate.rs`) holds every one.
//! - **Fills mode:** after each leader fill (on the leader's next position event), the
//!   follower is sent what it owes: `target = map_position(leader position)`,
//!   `owed = target − (follower position + its copy orders still working)`, when that is a
//!   whole number. So a leader's NQ 2 at 1:2 filling 1 + 1 copies 0, then 1.
//! - **Working-orders mode** (paper → paper first): a leader's single working orders (limit
//!   and stop) are mirrored, moved and canceled; a mirrored order counts on both sides of the
//!   `owed` sum while it works, so fills only send what no mirror covers (brackets, Flatten,
//!   a refused mirror).
//! - **Throttles** ([`crate::group::FollowerPolicy`]): a consistency ceiling pauses entries
//!   for the rest of the trade date (and can flatten), drawdown-buffer tiers shrink copies as
//!   the cushion narrows (down on any mark, up only on a new trade date). A paused follower
//!   still gets every closing copy, so no position is stranded. Open copies are never trimmed.
//! - **Drift** ([`drift`]) and **Match leader** ([`CopierEngine::match_leader`]).
//! - **Origins** ([`origins`]): one record per follower action, for the journal.

pub mod drift;
pub mod origins;
pub mod policy;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use lines_core::{CivilDate, ContractKey, Price, Product, Qty, UtcMillis};

use crate::command::{Command, OrderSpec, Reject, RejectCode, Source};
use crate::event::{AccountView, Event};
use crate::group::{AccountGroup, CopyMode, Mapped, MemberSize, OnReach, map_position};
use crate::order::{Order, OrderState, Role};
pub use crate::types::CopyGroupId;
use crate::types::{AccountId, CommandId, OrderId, OrderKind, Side};
use drift::{Drift, DriftView, split};
use origins::{CopyResult, LeaderCause, OriginRecord};
use policy::CeilingLevel;

/// Why entries wait while a person paused the whole group ("Pause copying").
pub const PAUSED_GROUP: &str = "Paused: copying paused for the group";
/// Why entries wait while a person paused this follower ("Pause copying").
pub const PAUSED_FOLLOWER: &str = "Paused: copying paused for this account";

/// A follower action's copy-origin id (one per action; [`origins::next_origin`] continues
/// them after a restart).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OriginId(pub u64);

/// What a follower action does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Place(OrderSpec),
    Modify {
        order: OrderId,
        qty: Option<Qty>,
        price: Option<Price>,
    },
    Cancel {
        order: OrderId,
    },
    /// The follower's whole account (a consistency ceiling's `PauseAndFlatten`).
    Flatten,
}

/// One follower action: a command from [`Source::Copier`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopierAction {
    pub origin: OriginId,
    pub group: CopyGroupId,
    pub group_name: String,
    pub follower: AccountId,
    pub cause: LeaderCause,
    pub kind: ActionKind,
}

impl CopierAction {
    pub fn source(&self) -> Source {
        Source::Copier(self.group)
    }

    /// The command to submit (with [`CopierAction::source`]).
    pub fn command(&self) -> Command {
        let account = self.follower.clone();
        match &self.kind {
            ActionKind::Place(spec) => Command::PlaceOrder(spec.clone()),
            ActionKind::Modify { order, qty, price } => Command::ModifyOrder {
                account,
                order: *order,
                qty: *qty,
                price: *price,
                move_bracket: false,
            },
            ActionKind::Cancel { order } => Command::CancelOrder {
                account,
                order: *order,
            },
            ActionKind::Flatten => Command::Flatten {
                account,
                contract: None,
            },
        }
    }
}

/// A follower's state, for its row in the groups view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FollowerStatus {
    /// Why new entries aren't copied now (`None`: copying).
    pub paused: Option<String>,
    /// Near the consistency ceiling (shown with a glyph and this text, never color alone).
    pub warning: Option<String>,
    /// The size copies are made at now: ratio × drawdown tier (`None` while paused by tier).
    pub size: Option<MemberSize>,
    /// The newest failed copy's reason, since the start.
    pub last_failure: Option<String>,
    /// The consistency ceiling paused entries today, whether or not a person's pause also
    /// holds them (`paused` names the person's pause first). "Resume…" lifts it.
    pub ceiling_paused: bool,
}

/// A follower copy order the core holds (working or not answered yet).
#[derive(Clone, Debug)]
struct CopyOrder {
    contract: ContractKey,
    side: Side,
    qty: Qty,
    filled: Qty,
    origin: OriginId,
    /// The leader order it mirrors (working-orders mode), kept after that order fills.
    mirrors: Option<OrderId>,
}

impl CopyOrder {
    fn signed_remaining(&self) -> i64 {
        self.side.sign() * (self.qty.0 - self.filled.0).max(0)
    }
}

/// A leader order mirrored to a follower (working-orders mode).
#[derive(Clone, Debug)]
struct Link {
    follower_order: Option<OrderId>,
    /// The follower's mirror filled: the leader's order still counts on both sides (the
    /// follower's position holds it) until it ends, and nothing more is sent for it.
    done: bool,
    size: MemberSize,
    /// The leader's order ended before the follower's id was known: cancel it when it is.
    cancel_wanted: bool,
    /// The leader's order moved before the follower's id was known.
    modify_wanted: Option<(Option<Qty>, Option<Price>)>,
}

#[derive(Clone, Debug, Default)]
struct Follower {
    ceiling: CeilingLevel,
    ceiling_text: Option<String>,
    /// What the row says while the ceiling pauses it.
    pause_text: Option<String>,
    /// The trade date the ceiling paused it on.
    paused_on: Option<CivilDate>,
    /// The trade date "Resume copying" lifted the pause on (the ceiling stays off that date).
    resumed_on: Option<CivilDate>,
    /// A throttle that can't be judged now (fail closed: entries wait), and why.
    policy_error: Option<String>,
    /// The consistency ceiling was judged from an account event (until then entries wait:
    /// today's P&L isn't known).
    ceiling_seen: bool,
    /// The drawdown tier rank in force and the trade date it was set on.
    tier: Option<(CivilDate, usize)>,
    /// The size each contract's open copies were made at (until the follower is flat there).
    locks: BTreeMap<ContractKey, MemberSize>,
    copies: BTreeMap<OrderId, CopyOrder>,
    /// Leader order → its mirror.
    links: BTreeMap<OrderId, Link>,
    last_failure: Option<String>,
}

/// A follower action sent and not answered yet.
#[derive(Clone, Debug)]
struct InFlight {
    group: CopyGroupId,
    group_name: String,
    follower: AccountId,
    cause: LeaderCause,
    command: Option<CommandId>,
    /// For a place: the follower's contract, side and quantity.
    place: Option<(ContractKey, Side, Qty)>,
    /// The leader order a mirror's place or modify follows (working-orders mode).
    leader_order: Option<OrderId>,
}

/// A leader's position on one contract against its fills made outside Lines: a fill and the
/// broker's snapshot that carries it come apart, in either order, and one snapshot can carry
/// several fills. Each list is in order; a run of moves and a run of fills with the same sum
/// explain each other. Nothing else is taken for a pair.
#[derive(Clone, Debug, Default)]
struct Outside {
    /// Fills whose position move hasn't come yet (signed).
    fills: Vec<(i64, UtcMillis)>,
    /// Moves no fill explains yet (signed).
    moves: Vec<(i64, UtcMillis)>,
    /// A pair completed at a fill while another fill still waited: followers sync at its move,
    /// or once the waiting fills cancel out (the position already had them all).
    unsynced: Option<UtcMillis>,
}

impl Outside {
    fn expire(&mut self, now: UtcMillis) {
        let age = |at: UtcMillis| now.0.saturating_sub(at.0);
        self.moves.retain(|m| age(m.1) < EXTERNAL_FILL_WAIT_MS);
        self.fills.retain(|f| age(f.1) < LATE_SNAPSHOT_MS);
    }

    /// An outside fill (signed). True: the moves already seen have it, so the position is
    /// theirs and followers sync, unless other fills still wait for their move.
    fn fill(&mut self, now: UtcMillis, delta: i64) -> bool {
        self.expire(now);
        self.fills.push((delta, now));
        if pair(&mut self.fills, &mut self.moves).is_some() {
            self.unsynced = Some(now);
        }
        let left: i64 = self
            .fills
            .iter()
            .filter(|f| recent(now, f.1))
            .map(|f| f.0)
            .sum();
        if left != 0 || !self.unsynced.is_some_and(|at| recent(now, at)) {
            return false;
        }
        self.fills.retain(|f| !recent(now, f.1));
        self.unsynced = None;
        true
    }

    /// A position move no Lines fill made (signed, not 0). True: it completes recent outside
    /// fills', so followers sync. A late snapshot's move is explained but not copied.
    fn moved(&mut self, now: UtcMillis, delta: i64) -> bool {
        self.expire(now);
        self.moves.push((delta, now));
        let copy = pair(&mut self.moves, &mut self.fills)
            .is_some_and(|fills| fills.iter().any(|f| recent(now, f.1)));
        if copy {
            self.unsynced = None;
        }
        copy
    }

    /// The first position seen: where the account stood, unless it is exactly what waiting
    /// fills made from flat.
    fn first(&mut self, now: UtcMillis, qty: i64) -> bool {
        self.moves.clear();
        let copy = qty != 0 && self.moved(now, qty);
        self.moves.clear();
        copy
    }
}

fn recent(now: UtcMillis, at: UtcMillis) -> bool {
    now.0.saturating_sub(at.0) < EXTERNAL_FILL_WAIT_MS
}

/// Take the shortest run ending at `new`'s newest entry that sums to a run of `other` (its
/// oldest, shortest first) out of both lists: `other`'s part.
fn pair(
    new: &mut Vec<(i64, UtcMillis)>,
    other: &mut Vec<(i64, UtcMillis)>,
) -> Option<Vec<(i64, UtcMillis)>> {
    let mut sum = 0;
    for from in (0..new.len()).rev() {
        sum += new[from].0;
        if sum == 0 {
            continue;
        }
        for start in 0..other.len() {
            let mut run = 0;
            for end in start..other.len() {
                run += other[end].0;
                if run == sum {
                    new.truncate(from);
                    return Some(other.drain(start..=end).collect());
                }
            }
        }
    }
    None
}

/// How long an outside fill waits to be copied when the leader's position reaches it, and how
/// long a move with no fill counts as the snapshot of one still to come (the app rebuilds a
/// venue's positions every 500 ms).
pub const EXTERNAL_FILL_WAIT_MS: i64 = 10_000;

/// How long an outside fill's move is still known as its own when it comes late: not copied,
/// and never taken for a later fill's.
const LATE_SNAPSHOT_MS: i64 = 60_000;

/// The copier (module docs).
pub struct CopierEngine {
    ids: BTreeMap<String, CopyGroupId>,
    next_id: u32,
    /// Copy groups (with a leader that is a member), by id.
    groups: BTreeMap<CopyGroupId, AccountGroup>,
    followers: BTreeMap<(CopyGroupId, AccountId), Follower>,
    positions: BTreeMap<(AccountId, ContractKey), i64>,
    /// Accounts the core has reported (positions known).
    loaded: BTreeSet<AccountId>,
    /// Accounts whose venue isn't connected now (`set_connected`).
    disconnected: BTreeSet<AccountId>,
    /// Leaders' open orders, as last seen.
    leader_orders: BTreeMap<OrderId, Order>,
    /// Open orders of followers not known as copies yet (their command's answer comes later).
    follower_orders: BTreeMap<OrderId, Order>,
    /// Each account's latest account event and the trade date it came on (throttles are
    /// judged again from it on a new date and when a group's policy changes).
    views: BTreeMap<AccountId, (CivilDate, AccountView)>,
    /// Leader (account, contract)s a Lines order filled on since their last position event,
    /// with the newest fill's order.
    filled: BTreeMap<(AccountId, ContractKey), OrderId>,
    /// Leader (account, contract)s with outside fills or unexplained moves.
    outside: BTreeMap<(AccountId, ContractKey), Outside>,
    next_origin: u64,
    in_flight: BTreeMap<OriginId, InFlight>,
    /// Mirror places in flight whose group changed so they can't be followed: canceled when
    /// their answer names the order.
    orphans: BTreeSet<OriginId>,
    commands: BTreeMap<CommandId, OriginId>,
    actions: Vec<CopierAction>,
    records: Vec<OriginRecord>,
    now: UtcMillis,
    date: Option<CivilDate>,
}

fn product(contract: ContractKey) -> Option<Product> {
    lines_feed::catalog::get(contract.product)
}

impl CopierEngine {
    /// An engine whose first copy origin is `first_origin` ([`origins::next_origin`]).
    pub fn new(first_origin: u64) -> CopierEngine {
        CopierEngine {
            ids: BTreeMap::new(),
            next_id: 1,
            groups: BTreeMap::new(),
            followers: BTreeMap::new(),
            positions: BTreeMap::new(),
            loaded: BTreeSet::new(),
            disconnected: BTreeSet::new(),
            leader_orders: BTreeMap::new(),
            follower_orders: BTreeMap::new(),
            views: BTreeMap::new(),
            filled: BTreeMap::new(),
            outside: BTreeMap::new(),
            next_origin: first_origin,
            in_flight: BTreeMap::new(),
            orphans: BTreeSet::new(),
            commands: BTreeMap::new(),
            actions: Vec::new(),
            records: Vec::new(),
            now: UtcMillis(0),
            date: None,
        }
    }

    // ---- inputs -------------------------------------------------------------------------

    /// The groups as the core publishes them (`Event::Groups` does this too). A group keeps
    /// its [`CopyGroupId`] for the run, by name ignoring case.
    pub fn set_groups(&mut self, groups: &[AccountGroup]) {
        let old = std::mem::take(&mut self.groups);
        for g in groups {
            if g.copy_leader().is_none() {
                continue;
            }
            let key = g.name.trim().to_lowercase();
            let id = *self.ids.entry(key).or_insert_with(|| {
                let id = CopyGroupId(self.next_id);
                self.next_id += 1;
                id
            });
            self.groups.insert(id, g.clone());
        }
        self.end_stale_mirrors(&old);
        let groups = &self.groups;
        self.followers.retain(|(id, f), _| {
            groups
                .get(id)
                .is_some_and(|g| g.followers().any(|x| x == f))
        });
        for (id, g) in &self.groups {
            for f in g.followers() {
                let st = self.followers.entry((*id, f.clone())).or_default();
                // A policy switched off lifts what it held; one still on is judged again below.
                let p = g.throttle.get(f);
                if p.is_none_or(|p| p.consistency_ceiling.is_none()) {
                    st.paused_on = None;
                    st.pause_text = None;
                    st.resumed_on = None;
                    st.ceiling = CeilingLevel::Clear;
                    st.ceiling_text = None;
                    st.ceiling_seen = false;
                }
                if p.is_none_or(|p| p.buffer_tiers.is_empty()) {
                    st.tier = None;
                }
                st.policy_error = None;
            }
        }
        // Throttles from each follower's latest account event, even one that came before its
        // group (or before this edit of its policy).
        if let Some(date) = self.date {
            let views: Vec<(CivilDate, AccountView)> = self
                .views
                .iter()
                .filter(|(a, _)| self.followers.keys().any(|(_, f)| f == *a))
                .map(|(_, v)| v.clone())
                .collect();
            for (on, v) in views {
                self.throttles(&v, date, on == date);
            }
        }
    }

    /// Mirrors the changed groups can no longer follow (the group gone or renamed, the follower
    /// removed or mapped to another contract, the leader changed, or working orders switched
    /// off) are canceled, never left working unlinked; one whose place is still unanswered is
    /// canceled when it is. A mirror whose leader order already filled has no link: it goes too
    /// when the follower's state does, or when it is on a contract no longer mapped to.
    fn end_stale_mirrors(&mut self, old: &BTreeMap<CopyGroupId, AccountGroup>) {
        let mut stale: Vec<(CopyGroupId, AccountId, OrderId)> = Vec::new();
        for ((id, f), st) in &self.followers {
            let Some(was) = old.get(id) else {
                continue;
            };
            let follows = self.groups.get(id).is_some_and(|g| {
                g.copy.unwrap_or_default() == CopyMode::WorkingOrders
                    && g.copy_leader() == was.copy_leader()
                    && g.followers().any(|x| x == f)
            });
            let to = |g: &AccountGroup, c| Self::contracts(g, f, c).ok().map(|x| x.0);
            stale.extend(
                st.links
                    .keys()
                    .filter(|lo| {
                        !follows
                            || self.leader_orders.get(lo).is_some_and(|o| {
                                to(&self.groups[id], o.contract) != to(was, o.contract)
                            })
                    })
                    .map(|lo| (*id, f.clone(), *lo)),
            );
        }
        self.end_unlinked_mirrors(old);
        for (id, follower, lo) in stale {
            let g = &old[&id];
            let key = (id, follower.clone());
            let Some(link) = self
                .followers
                .get_mut(&key)
                .and_then(|f| f.links.remove(&lo))
            else {
                continue;
            };
            if link.done {
                continue;
            }
            let cause = LeaderCause {
                account: g.copy_leader().cloned().unwrap_or_else(|| follower.clone()),
                fill: None,
                order: Some(lo),
            };
            match link.follower_order {
                Some(order) => {
                    let name = g.name.clone();
                    self.emit(
                        id,
                        &name,
                        &follower,
                        cause,
                        ActionKind::Cancel { order },
                        None,
                    );
                }
                None => {
                    for (origin, x) in &self.in_flight {
                        if x.group == id
                            && x.follower == follower
                            && x.leader_order == Some(lo)
                            && x.place.is_some()
                        {
                            self.orphans.insert(*origin);
                        }
                    }
                }
            }
        }
    }

    /// The part of [`Self::end_stale_mirrors`] for mirrors whose leader order filled.
    fn end_unlinked_mirrors(&mut self, old: &BTreeMap<CopyGroupId, AccountGroup>) {
        let mut cancel: Vec<(CopyGroupId, AccountId, OrderId, OrderId)> = Vec::new();
        for ((id, f), st) in &self.followers {
            let Some(was) = old.get(id) else {
                continue;
            };
            let now = self
                .groups
                .get(id)
                .filter(|g| g.followers().any(|x| x == f));
            let to = |g: &AccountGroup, c| Self::contracts(g, f, c).ok().map(|x| x.0);
            // The leader holds (or held) what its filled order was on.
            let left = |fc: ContractKey| {
                now.is_none_or(|g| {
                    self.positions
                        .keys()
                        .filter(|(a, _)| was.copy_leader() == Some(a))
                        .any(|(_, c)| to(was, *c) == Some(fc) && to(g, *c) != Some(fc))
                })
            };
            for (order, c) in &st.copies {
                if let Some(lo) = c.mirrors
                    && !st.links.contains_key(&lo)
                    && c.signed_remaining() != 0
                    && left(c.contract)
                {
                    cancel.push((*id, f.clone(), *order, lo));
                }
            }
            for (origin, x) in &self.in_flight {
                if x.group == *id
                    && x.follower == *f
                    && let (Some((fc, ..)), Some(lo)) = (x.place, x.leader_order)
                    && !st.links.contains_key(&lo)
                    && left(fc)
                {
                    self.orphans.insert(*origin);
                }
            }
        }
        for (id, follower, order, lo) in cancel {
            let g = &old[&id];
            let cause = LeaderCause {
                account: g.copy_leader().cloned().unwrap_or_else(|| follower.clone()),
                fill: None,
                order: Some(lo),
            };
            let name = g.name.clone();
            self.emit(
                id,
                &name,
                &follower,
                cause,
                ActionKind::Cancel { order },
                None,
            );
        }
    }

    /// A venue's accounts went down or came back: drift reads unknown while down.
    pub fn set_connected(&mut self, account: &AccountId, connected: bool) {
        if connected {
            self.disconnected.remove(account);
        } else {
            self.disconnected.insert(account.clone());
        }
    }

    /// Tell the engine which command carries an action (the id `submit` returned), so its
    /// `Event::Command` answers it.
    pub fn sent(&mut self, origin: OriginId, command: CommandId) {
        if let Some(f) = self.in_flight.get_mut(&origin) {
            f.command = Some(command);
            self.commands.insert(command, origin);
        }
    }

    /// Time passes with no event (call it on the caller's clock, at least at each new trade
    /// date): a new trade date ends yesterday's pauses, and drawdown tiers are judged again from
    /// each follower's latest account event, so they can step up while it is flat.
    pub fn tick(&mut self, now: UtcMillis, date: CivilDate) {
        self.now = now;
        let rolled = self.date.is_some_and(|d| d != date);
        self.date = Some(date);
        if rolled {
            let views: Vec<AccountView> = self.views.values().map(|(_, v)| v.clone()).collect();
            for v in views {
                self.throttles(&v, date, false);
            }
        }
    }

    /// One trading event, in stream order, at `now` on trade date `date`.
    pub fn on_event(&mut self, now: UtcMillis, date: CivilDate, ev: &Event) {
        self.tick(now, date);
        match ev {
            Event::Groups { groups } => self.set_groups(groups),
            Event::Command { id, result, .. } => self.answered(*id, result),
            Event::Order(o) => self.order(o),
            Event::Fill(f) => {
                if self.is_leader(&f.account) {
                    let key = (f.account.clone(), f.contract);
                    if f.order != crate::core::EXTERNAL_ORDER {
                        self.filled.insert(key, f.order);
                    } else {
                        let delta = f.side.sign() * f.qty.0;
                        if self.outside.entry(key).or_default().fill(now, delta) {
                            self.leader_moved(&f.account, f.contract, None);
                        }
                    }
                }
            }
            Event::Position(p) => {
                let key = (p.account.clone(), p.contract);
                let was = self.positions.insert(key.clone(), p.qty);
                self.loaded.insert(p.account.clone());
                let lines = self.filled.remove(&key);
                let mut outside = false;
                if lines.is_some() {
                    // The Lines fill's move: outside fills still wait for theirs, and an earlier
                    // move with no fill is no outside fill's now.
                    if let Some(o) = self.outside.get_mut(&key) {
                        o.moves.clear();
                    }
                } else if was != Some(p.qty) && self.is_leader(&p.account) {
                    let o = self.outside.entry(key).or_default();
                    outside = match was {
                        Some(q) => o.moved(now, p.qty - q),
                        None => o.first(now, p.qty),
                    };
                }
                if lines.is_some() || outside {
                    self.leader_moved(&p.account, p.contract, lines);
                }
                self.settle(&p.account);
            }
            Event::Account(a) => {
                self.loaded.insert(a.account.clone());
                // Every account's: a group naming it as a follower may come later.
                self.views.insert(a.account.clone(), (date, a.clone()));
                self.throttles(a, date, true);
            }
            _ => {}
        }
    }

    /// "Resume copying": lifts a follower's consistency pause for the rest of `date` (the
    /// ceiling stays off until the next trade date).
    pub fn resume(
        &mut self,
        group: &str,
        follower: &AccountId,
        date: CivilDate,
    ) -> Result<(), Reject> {
        let id = self.group_id(group)?;
        let f = self
            .followers
            .get_mut(&(id, follower.clone()))
            .ok_or_else(|| {
                Reject::new(
                    RejectCode::UnknownAccount,
                    format!("{follower} doesn't follow {group}"),
                )
            })?;
        f.paused_on = None;
        f.resumed_on = Some(date);
        Ok(())
    }

    // ---- outputs ------------------------------------------------------------------------

    /// The follower actions to submit, oldest first.
    pub fn take_actions(&mut self) -> Vec<CopierAction> {
        std::mem::take(&mut self.actions)
    }

    /// The origin records to append to the journal, oldest first.
    pub fn take_records(&mut self) -> Vec<OriginRecord> {
        std::mem::take(&mut self.records)
    }

    pub fn group_id(&self, name: &str) -> Result<CopyGroupId, Reject> {
        self.ids
            .get(&name.trim().to_lowercase())
            .copied()
            .filter(|id| self.groups.contains_key(id))
            .ok_or_else(|| Reject::new(RejectCode::UnknownGroup, format!("no copy group {name}")))
    }

    /// A follower's state now.
    pub fn status(&self, group: &str, follower: &AccountId) -> Option<FollowerStatus> {
        let id = self.group_id(group).ok()?;
        let f = self.followers.get(&(id, follower.clone()))?;
        let g = self.groups.get(&id)?;
        let date = self.date?;
        Some(FollowerStatus {
            paused: self.entries_paused(g, follower, f, date),
            warning: (f.ceiling == CeilingLevel::Warn)
                .then(|| f.ceiling_text.clone())
                .flatten(),
            size: self.size_now(g, follower, f).ok(),
            last_failure: f.last_failure.clone(),
            ceiling_paused: g
                .throttle
                .get(follower)
                .is_some_and(|p| p.consistency_ceiling.is_some())
                && f.paused_on == Some(date),
        })
    }

    /// The size a follower's copies on the leader's `contract` were made at, while it holds
    /// a position or has copies working there (`None`: flat with nothing working).
    pub fn locked_size(
        &self,
        group: &str,
        follower: &AccountId,
        contract: ContractKey,
    ) -> Option<MemberSize> {
        let id = self.group_id(group).ok()?;
        let g = self.groups.get(&id)?;
        let (fc, ..) = Self::contracts(g, follower, contract).ok()?;
        self.followers
            .get(&(id, follower.clone()))?
            .locks
            .get(&fc)
            .copied()
    }

    /// Whether the follower's copies on the leader's `contract` work or wait for an answer
    /// (Match leader waits until they end: its answer would count twice).
    pub fn copies_working(&self, group: &str, follower: &AccountId, contract: ContractKey) -> bool {
        let Ok(id) = self.group_id(group) else {
            return false;
        };
        let Some(g) = self.groups.get(&id) else {
            return false;
        };
        Self::contracts(g, follower, contract).is_ok_and(|(fc, ..)| self.busy(id, follower, fc))
    }

    /// A follower's drift on the leader's `contract` (unknown while either account isn't
    /// loaded or its venue is down), with the newest failure that may explain it.
    pub fn drift(
        &self,
        group: &str,
        follower: &AccountId,
        contract: ContractKey,
    ) -> Result<DriftView, Reject> {
        let id = self.group_id(group)?;
        let g = &self.groups[&id];
        let f = self.followers.get(&(id, follower.clone())).ok_or_else(|| {
            Reject::new(
                RejectCode::UnknownAccount,
                format!("{follower} doesn't follow {group}"),
            )
        })?;
        let leader = g.copy_leader().expect("copy groups have a leader");
        let (fc, fp, lp) = Self::contracts(g, follower, contract)?;
        let size = f
            .locks
            .get(&fc)
            .copied()
            .or_else(|| self.size_now(g, follower, f).ok())
            .unwrap_or_else(|| g.size_of(follower));
        let d = drift::drift(
            self.known_position(leader, contract),
            self.known_position(follower, fc),
            size,
            &lp,
            &fp,
        )?;
        Ok(DriftView {
            drift: d,
            cause: (d != Drift::Exact(0))
                .then(|| f.last_failure.clone())
                .flatten(),
        })
    }

    /// The drift "Match leader" would close on the leader's `contract`: at the size in force
    /// now, not the open copies' locked size [`CopierEngine::drift`] shows (a label naming
    /// the order reads this one).
    pub fn match_drift(
        &self,
        group: &str,
        follower: &AccountId,
        contract: ContractKey,
    ) -> Result<Drift, Reject> {
        let id = self.group_id(group)?;
        let g = &self.groups[&id];
        let f = self.followers.get(&(id, follower.clone())).ok_or_else(|| {
            Reject::new(
                RejectCode::UnknownAccount,
                format!("{follower} doesn't follow {group}"),
            )
        })?;
        let leader = g.copy_leader().expect("copy groups have a leader");
        let (fc, fp, lp) = Self::contracts(g, follower, contract)?;
        let size = self
            .size_now(g, follower, f)
            .unwrap_or_else(|_| g.size_of(follower));
        drift::drift(
            self.known_position(leader, contract),
            self.known_position(follower, fc),
            size,
            &lp,
            &fp,
        )
    }

    /// "Match leader": the follower's market orders closing its drift on the leader's
    /// `contract` at the size in force now (the reducing one first when the sign flips). An
    /// opening part is refused while the follower's entries are paused; nothing smaller is
    /// offered. Returns the actions' origins (also in [`CopierEngine::take_actions`]).
    pub fn match_leader(
        &mut self,
        group: &str,
        follower: &AccountId,
        contract: ContractKey,
    ) -> Result<Vec<OriginId>, Reject> {
        let id = self.group_id(group)?;
        let g = self.groups[&id].clone();
        let leader = g.copy_leader().expect("copy groups have a leader").clone();
        let f = self.followers.get(&(id, follower.clone())).ok_or_else(|| {
            Reject::new(
                RejectCode::UnknownAccount,
                format!("{follower} doesn't follow {group}"),
            )
        })?;
        let (fc, _, _) = Self::contracts(&g, follower, contract)?;
        if self.busy(id, follower, fc) {
            // Its answer would count twice: wait until they end.
            return Err(Reject::new(
                RejectCode::Copier,
                "copy orders are still working on this contract",
            ));
        }
        let date = self.date.unwrap_or(CivilDate::from_utc(self.now));
        let paused = self.entries_paused(&g, follower, f, date);
        let size = self
            .size_now(&g, follower, f)
            .unwrap_or_else(|_| g.size_of(follower));
        let held = self.known_position(follower, fc);
        let d = self.match_drift(group, follower, contract)?;
        let cur = held.unwrap_or(0);
        let orders = drift::match_leader_orders(d, cur, follower, fc)?;
        let (reduce, open) = match d {
            Drift::Exact(x) => split(cur, x),
            _ => (0, 0),
        };
        if let Some(why) = paused
            && open != 0
        {
            return Err(Reject::new(
                RejectCode::Copier,
                format!("{why}: Match leader would open a position"),
            ));
        }
        // The follower ends at the leader's position at this size (a trim to a lower tier
        // included): its copies are at this size now, or it is flat.
        let locks = &mut self
            .followers
            .get_mut(&(id, follower.clone()))
            .expect("checked")
            .locks;
        if cur + reduce + open != 0 {
            locks.insert(fc, size);
        } else {
            locks.remove(&fc);
        }
        let cause = LeaderCause {
            account: leader,
            fill: None,
            order: None,
        };
        let mut out = Vec::new();
        for spec in orders {
            out.push(self.emit(
                id,
                &g.name,
                follower,
                cause.clone(),
                ActionKind::Place(spec),
                None,
            ));
        }
        Ok(out)
    }

    // ---- internals ----------------------------------------------------------------------

    fn is_leader(&self, account: &AccountId) -> bool {
        self.groups
            .values()
            .any(|g| g.copy_leader() == Some(account))
    }

    fn known_position(&self, account: &AccountId, contract: ContractKey) -> Option<i64> {
        (self.loaded.contains(account) && !self.disconnected.contains(account)).then(|| {
            self.positions
                .get(&(account.clone(), contract))
                .copied()
                .unwrap_or(0)
        })
    }

    /// The follower's contract and product for the leader's `contract`, and the leader's
    /// product.
    fn contracts(
        g: &AccountGroup,
        follower: &AccountId,
        contract: ContractKey,
    ) -> Result<(ContractKey, Product, Product), Reject> {
        let lp = product(contract)
            .ok_or_else(|| Reject::new(RejectCode::UnknownContract, "unknown leader product"))?;
        let (fc, fp) = g
            .maps
            .get(follower)
            .cloned()
            .unwrap_or_default()
            .contract_for(contract)?;
        Ok((fc, fp, lp))
    }

    /// Ratio × drawdown tier, or why entries wait on the tiers.
    fn size_now(
        &self,
        g: &AccountGroup,
        follower: &AccountId,
        f: &Follower,
    ) -> Result<MemberSize, String> {
        let base = g.size_of(follower);
        if base.num == 0 || base.den == 0 {
            return Err(format!("Paused: the copy size {base} can't be used"));
        }
        let tiers = g
            .throttle
            .get(follower)
            .map(|p| policy::sorted(&p.buffer_tiers))
            .unwrap_or_default();
        if tiers.is_empty() {
            return Ok(base);
        }
        let Some((_, rank)) = f.tier else {
            return Err(f
                .policy_error
                .clone()
                .unwrap_or_else(|| "Paused: the drawdown cushion isn't known yet".into()));
        };
        let Some(t) = tiers.get(rank) else {
            let lowest = tiers.last().map_or(0, |t| t.min_cushion_pct);
            return Err(format!("Paused: drawdown cushion below {lowest} %"));
        };
        base.times(t.factor)
            .ok_or_else(|| format!("Paused: the copy size {base} × {} can't be used", t.factor))
    }

    /// Why new entries aren't copied to `follower` now, if they aren't. Only a policy in force
    /// pauses, and a ceiling not judged yet does (fail closed).
    fn entries_paused(
        &self,
        g: &AccountGroup,
        follower: &AccountId,
        f: &Follower,
        date: CivilDate,
    ) -> Option<String> {
        // A person's pause first: it holds whatever the throttles say.
        if g.paused {
            return Some(PAUSED_GROUP.into());
        }
        if g.paused_followers.contains(follower) {
            return Some(PAUSED_FOLLOWER.into());
        }
        let p = g.throttle.get(follower);
        let ceiling = p.is_some_and(|p| p.consistency_ceiling.is_some());
        let any = ceiling || p.is_some_and(|p| !p.buffer_tiers.is_empty());
        if ceiling && f.paused_on == Some(date) {
            return Some(
                f.pause_text
                    .clone()
                    .unwrap_or_else(|| "Paused: consistency ceiling".into()),
            );
        }
        if any && let Some(e) = &f.policy_error {
            return Some(format!("Paused: {e}"));
        }
        if ceiling && !f.ceiling_seen {
            return Some("Paused: today's P&L isn't known yet".into());
        }
        self.size_now(g, follower, f).err()
    }

    /// Why a mirror made at `size` can't grow now: entries paused, or the size in force differs.
    fn adds_wait(
        &self,
        id: CopyGroupId,
        g: &AccountGroup,
        follower: &AccountId,
        size: MemberSize,
        date: CivilDate,
    ) -> Option<String> {
        let f = self.followers.get(&(id, follower.clone()))?;
        if let Some(why) = self.entries_paused(g, follower, f, date) {
            return Some(why);
        }
        match self.size_now(g, follower, f) {
            Ok(now) if now != size => Some(format!(
                "Adds wait: the drawdown tier's size is {now} now, the mirror's {size}"
            )),
            Ok(_) => None,
            Err(why) => Some(why),
        }
    }

    /// The follower has copy orders working, or copy places not answered yet, on `fc`.
    fn busy(&self, id: CopyGroupId, follower: &AccountId, fc: ContractKey) -> bool {
        let held = self
            .followers
            .get(&(id, follower.clone()))
            .is_some_and(|f| f.copies.values().any(|c| c.contract == fc));
        held || self.in_flight.values().any(|x| {
            x.group == id && &x.follower == follower && x.place.is_some_and(|(c, ..)| c == fc)
        })
    }

    fn emit(
        &mut self,
        group: CopyGroupId,
        group_name: &str,
        follower: &AccountId,
        cause: LeaderCause,
        kind: ActionKind,
        leader_order: Option<OrderId>,
    ) -> OriginId {
        let origin = OriginId(self.next_origin);
        self.next_origin += 1;
        let place = match &kind {
            ActionKind::Place(s) => Some((s.contract, s.side, s.qty)),
            _ => None,
        };
        self.in_flight.insert(
            origin,
            InFlight {
                group,
                group_name: group_name.to_owned(),
                follower: follower.clone(),
                cause: cause.clone(),
                command: None,
                place,
                leader_order,
            },
        );
        self.actions.push(CopierAction {
            origin,
            group,
            group_name: group_name.to_owned(),
            follower: follower.clone(),
            cause,
            kind,
        });
        origin
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        origin: Option<OriginId>,
        group_name: &str,
        cause: LeaderCause,
        follower: &AccountId,
        command: Option<CommandId>,
        orders: Vec<OrderId>,
        result: CopyResult,
        reason: Option<String>,
    ) {
        let origin = origin.unwrap_or_else(|| {
            let o = OriginId(self.next_origin);
            self.next_origin += 1;
            o
        });
        self.records.push(OriginRecord {
            origin: origin.0,
            at: self.now,
            date: self.date.unwrap_or(CivilDate::from_utc(self.now)),
            group: group_name.to_owned(),
            leader_event: cause,
            follower: follower.clone(),
            command,
            orders,
            result,
            reason,
        });
    }

    fn fail(&mut self, id: CopyGroupId, follower: &AccountId, reason: &str) {
        if let Some(f) = self.followers.get_mut(&(id, follower.clone())) {
            f.last_failure = Some(reason.to_owned());
        }
    }

    /// The follower's copy orders still working (and copies sent but not answered) on `fc`,
    /// signed.
    fn working(&self, id: CopyGroupId, follower: &AccountId, fc: ContractKey) -> i64 {
        let f = &self.followers[&(id, follower.clone())];
        let held: i64 = f
            .copies
            .values()
            .filter(|c| c.contract == fc)
            .map(CopyOrder::signed_remaining)
            .sum();
        let sent: i64 = self
            .in_flight
            .values()
            .filter(|x| x.group == id && &x.follower == follower)
            .filter_map(|x| x.place)
            .filter(|(c, ..)| *c == fc)
            .map(|(_, side, qty)| side.sign() * qty.0)
            .sum();
        held + sent
    }

    /// The leader's position on `lc` plus its open orders mirrored to `follower`, signed.
    fn leader_effective(
        &self,
        id: CopyGroupId,
        leader: &AccountId,
        follower: &AccountId,
        lc: ContractKey,
    ) -> i64 {
        let f = &self.followers[&(id, follower.clone())];
        let pos = self
            .positions
            .get(&(leader.clone(), lc))
            .copied()
            .unwrap_or(0);
        let mirrored: i64 = f
            .links
            .keys()
            .filter_map(|o| self.leader_orders.get(o))
            .filter(|o| o.contract == lc && o.is_open())
            .map(|o| o.side.sign() * o.remaining().0)
            .sum();
        pos + mirrored
    }

    /// The leader's position on `lc` moved (a fill): every follower of every group it leads
    /// is sent what it owes.
    fn leader_moved(&mut self, leader: &AccountId, lc: ContractKey, fill: Option<OrderId>) {
        let groups: Vec<CopyGroupId> = self
            .groups
            .iter()
            .filter(|(_, g)| g.copy_leader() == Some(leader))
            .map(|(id, _)| *id)
            .collect();
        for id in groups {
            let g = self.groups[&id].clone();
            for follower in g.followers().cloned().collect::<Vec<_>>() {
                self.sync(id, &g, leader, &follower, lc, fill);
            }
        }
    }

    /// Fills mode's step (both modes run it on a leader fill): send `follower` what it owes.
    fn sync(
        &mut self,
        id: CopyGroupId,
        g: &AccountGroup,
        leader: &AccountId,
        follower: &AccountId,
        lc: ContractKey,
        fill: Option<OrderId>,
    ) {
        let cause = LeaderCause {
            account: leader.clone(),
            fill,
            order: None,
        };
        let (fc, fp, lp) = match Self::contracts(g, follower, lc) {
            Ok(x) => x,
            Err(r) => {
                self.fail(id, follower, &r.message);
                self.record(
                    None,
                    &g.name,
                    cause,
                    follower,
                    None,
                    Vec::new(),
                    CopyResult::Refused,
                    Some(r.message),
                );
                return;
            }
        };
        let date = self.date.unwrap_or(CivilDate::from_utc(self.now));
        let f = &self.followers[&(id, follower.clone())];
        let size_now = self.size_now(g, follower, f);
        let lock = f.locks.get(&fc).copied();
        let size = lock
            .or_else(|| size_now.clone().ok())
            .unwrap_or_else(|| g.size_of(follower));
        let mut paused = self.entries_paused(g, follower, f, date);
        if paused.is_none()
            && let (Some(l), Ok(now)) = (lock, &size_now)
            && l != *now
        {
            paused = Some(format!(
                "Adds wait: the drawdown tier's size is {now} now, the open copies' {l}"
            ));
        }
        let leader_pos = self.leader_effective(id, leader, follower, lc);
        let cur = self
            .positions
            .get(&(follower.clone(), fc))
            .copied()
            .unwrap_or(0)
            + self.working(id, follower, fc);
        let target = match map_position(leader_pos, size, &lp, &fp) {
            Ok(Mapped::Whole(t)) => t,
            // Not whole yet: wait for the next fill.
            Ok(Mapped::NotWhole { .. }) => return,
            Err(r) => {
                self.fail(id, follower, &r.message);
                self.record(
                    None,
                    &g.name,
                    cause,
                    follower,
                    None,
                    Vec::new(),
                    CopyResult::Refused,
                    Some(r.message),
                );
                return;
            }
        };
        let owed = target - cur;
        if owed == 0 {
            return;
        }
        let (reduce, open) = split(cur, owed);
        if reduce != 0 {
            let spec = market(follower, fc, reduce);
            self.emit(
                id,
                &g.name,
                follower,
                cause.clone(),
                ActionKind::Place(spec),
                None,
            );
        }
        if open != 0 {
            if let Some(why) = paused {
                self.fail(id, follower, &why);
                self.record(
                    None,
                    &g.name,
                    cause,
                    follower,
                    None,
                    Vec::new(),
                    CopyResult::Refused,
                    Some(why),
                );
                return;
            }
            if cur + reduce == 0 {
                self.followers
                    .get_mut(&(id, follower.clone()))
                    .expect("a follower")
                    .locks
                    .insert(fc, size);
            }
            let spec = market(follower, fc, open);
            self.emit(id, &g.name, follower, cause, ActionKind::Place(spec), None);
        }
    }

    /// An `Event::Command`: the answer to a follower action, if it is one.
    fn answered(&mut self, command: CommandId, result: &Result<Vec<OrderId>, Reject>) {
        let Some(origin) = self.commands.remove(&command) else {
            return;
        };
        let Some(x) = self.in_flight.remove(&origin) else {
            return;
        };
        let key = (x.group, x.follower.clone());
        let orphan = self.orphans.remove(&origin);
        match result {
            Ok(ids) if orphan => {
                // Counted while it works (if the follower still follows), canceled now.
                if let (Some((contract, side, qty)), Some(f)) =
                    (x.place, self.followers.get_mut(&key))
                {
                    for oid in ids {
                        let filled = self
                            .follower_orders
                            .remove(oid)
                            .map_or(Qty(0), |o| o.filled);
                        f.copies.insert(
                            *oid,
                            CopyOrder {
                                contract,
                                side,
                                qty,
                                filled,
                                origin,
                                mirrors: x.leader_order,
                            },
                        );
                    }
                }
                self.record(
                    Some(origin),
                    &x.group_name,
                    x.cause.clone(),
                    &x.follower,
                    Some(command),
                    ids.clone(),
                    CopyResult::Placed,
                    None,
                );
                for oid in ids {
                    self.emit(
                        x.group,
                        &x.group_name,
                        &x.follower,
                        x.cause.clone(),
                        ActionKind::Cancel { order: *oid },
                        None,
                    );
                }
            }
            Ok(ids) => {
                if let Some((contract, side, qty)) = x.place {
                    for oid in ids {
                        let filled = self
                            .follower_orders
                            .remove(oid)
                            .map_or(Qty(0), |o| o.filled);
                        if let Some(f) = self.followers.get_mut(&key) {
                            f.copies.insert(
                                *oid,
                                CopyOrder {
                                    contract,
                                    side,
                                    qty,
                                    filled,
                                    origin,
                                    mirrors: x.leader_order,
                                },
                            );
                        }
                    }
                    if let Some(lo) = x.leader_order {
                        self.linked(x.group, &x.follower, lo, ids.first().copied());
                    }
                }
                self.record(
                    Some(origin),
                    &x.group_name,
                    x.cause,
                    &x.follower,
                    Some(command),
                    ids.clone(),
                    CopyResult::Placed,
                    None,
                );
            }
            Err(r) => {
                match (x.place, x.leader_order) {
                    (Some(_), Some(lo)) => {
                        if let Some(f) = self.followers.get_mut(&key) {
                            f.links.remove(&lo);
                        }
                    }
                    (None, Some(lo)) => {
                        // A refused move: the mirror no longer matches the leader's order, so
                        // it is canceled, never left working wrong.
                        if let Some(g) = self.groups.get(&x.group).cloned() {
                            self.end_mirror(x.group, &g, &x.follower, lo, x.cause.clone());
                        }
                    }
                    _ => {}
                }
                self.fail(x.group, &x.follower, &r.message);
                self.record(
                    Some(origin),
                    &x.group_name,
                    x.cause,
                    &x.follower,
                    Some(command),
                    Vec::new(),
                    CopyResult::Refused,
                    Some(r.message.clone()),
                );
            }
        }
        self.settle(&x.follower);
    }

    /// A mirror's follower order is known: send what waited for it.
    fn linked(
        &mut self,
        id: CopyGroupId,
        follower: &AccountId,
        leader_order: OrderId,
        order: Option<OrderId>,
    ) {
        let Some(g) = self.groups.get(&id).cloned() else {
            return;
        };
        let Some(link) = self
            .followers
            .get_mut(&(id, follower.clone()))
            .and_then(|f| f.links.get_mut(&leader_order))
        else {
            return;
        };
        link.follower_order = order;
        let Some(order) = order else {
            return;
        };
        let cancel = std::mem::take(&mut link.cancel_wanted);
        let modify = link.modify_wanted.take();
        let cause = LeaderCause {
            account: g.copy_leader().cloned().unwrap_or_else(|| follower.clone()),
            fill: None,
            order: Some(leader_order),
        };
        if cancel {
            if let Some(f) = self.followers.get_mut(&(id, follower.clone())) {
                f.links.remove(&leader_order);
            }
            self.emit(
                id,
                &g.name,
                follower,
                cause,
                ActionKind::Cancel { order },
                None,
            );
        } else if let Some((qty, price)) = modify {
            self.emit(
                id,
                &g.name,
                follower,
                cause,
                ActionKind::Modify { order, qty, price },
                Some(leader_order),
            );
        }
    }

    /// An order event: a leader's order (mirrors) or a follower's copy (what still works).
    fn order(&mut self, o: &Order) {
        let leads: Vec<CopyGroupId> = self
            .groups
            .iter()
            .filter(|(_, g)| g.copy_leader() == Some(&o.account))
            .map(|(id, _)| *id)
            .collect();
        if !leads.is_empty() {
            let before = self.leader_orders.get(&o.id).cloned();
            if o.is_open() {
                self.leader_orders.insert(o.id, o.clone());
            } else {
                self.leader_orders.remove(&o.id);
            }
            for id in leads {
                if self.groups[&id].copy.unwrap_or_default() == CopyMode::WorkingOrders {
                    self.mirror(id, o, before.as_ref());
                }
            }
        }
        // A follower's copy.
        let mut is_copy = false;
        let mut ended = false;
        let keys: Vec<(CopyGroupId, AccountId)> = self
            .followers
            .keys()
            .filter(|(_, f)| f == &o.account)
            .cloned()
            .collect();
        for key in keys {
            let Some(c) = self.followers[&key].copies.get(&o.id).cloned() else {
                continue;
            };
            is_copy = true;
            if o.state.is_terminal() || o.state == OrderState::Unresolved {
                // A fill settles on its position event; anything else ends here.
                ended |= o.state != OrderState::Filled;
                let f = self.followers.get_mut(&key).expect("a follower");
                f.copies.remove(&o.id);
                if o.state == OrderState::Filled {
                    for l in f.links.values_mut() {
                        if l.follower_order == Some(o.id) {
                            l.done = true;
                        }
                    }
                } else {
                    f.links.retain(|_, l| l.follower_order != Some(o.id));
                }
                let name = self
                    .groups
                    .get(&key.0)
                    .map(|g| g.name.clone())
                    .unwrap_or_default();
                let leader = self
                    .groups
                    .get(&key.0)
                    .and_then(|g| g.copy_leader().cloned())
                    .unwrap_or_else(|| key.1.clone());
                let cause = LeaderCause {
                    account: leader,
                    fill: None,
                    order: None,
                };
                match &o.state {
                    OrderState::Rejected { reason } => {
                        let why = reason.clone();
                        self.fail(key.0, &key.1, &why);
                        self.record(
                            Some(c.origin),
                            &name,
                            cause,
                            &key.1,
                            None,
                            vec![o.id],
                            CopyResult::Rejected,
                            Some(why),
                        );
                    }
                    OrderState::Cancelled if o.filled.0 > 0 && o.filled < o.qty => {
                        self.record(
                            Some(c.origin),
                            &name,
                            cause,
                            &key.1,
                            None,
                            vec![o.id],
                            CopyResult::Partial,
                            None,
                        );
                    }
                    OrderState::Unresolved => {
                        self.record(
                            Some(c.origin),
                            &name,
                            cause,
                            &key.1,
                            None,
                            vec![o.id],
                            CopyResult::Unknown,
                            Some("the venue didn't say what became of it".into()),
                        );
                    }
                    _ => {}
                }
            } else if let Some(c) = self
                .followers
                .get_mut(&key)
                .and_then(|f| f.copies.get_mut(&o.id))
            {
                c.qty = o.qty;
                c.filled = o.filled;
            }
        }
        if ended {
            self.settle(&o.account);
        }
        if !is_copy && self.followers.keys().any(|(_, f)| f == &o.account) {
            if o.is_open() {
                self.follower_orders.insert(o.id, o.clone());
            } else {
                self.follower_orders.remove(&o.id);
            }
        }
    }

    /// Working-orders mode: mirror a leader's single working order's place, move or end.
    fn mirror(&mut self, id: CopyGroupId, o: &Order, before: Option<&Order>) {
        let g = self.groups[&id].clone();
        let mirrorable = o.role == Role::Single
            && !o.reduce_only
            && matches!(o.kind, OrderKind::Limit { .. } | OrderKind::Stop { .. });
        let cause = LeaderCause {
            account: o.account.clone(),
            fill: None,
            order: Some(o.id),
        };
        let date = self.date.unwrap_or(CivilDate::from_utc(self.now));
        for follower in g.followers().cloned().collect::<Vec<_>>() {
            let key = (id, follower.clone());
            let link = self.followers[&key].links.get(&o.id).cloned();
            match (link, o.is_open()) {
                (None, true) if before.is_none() && mirrorable => {
                    self.mirror_new(id, &g, &follower, o, cause.clone(), date);
                }
                (Some(l), true) => {
                    let Some(b) = before.filter(|_| !l.done) else {
                        continue;
                    };
                    if b.qty == o.qty && b.kind == o.kind {
                        continue;
                    }
                    let (Ok((_, fp, lp)), price) = (
                        Self::contracts(&g, &follower, o.contract),
                        order_price(o.kind),
                    ) else {
                        continue;
                    };
                    let qty = if b.qty == o.qty {
                        None
                    } else {
                        match crate::group::copy_qty(o.qty, l.size, &lp, &fp) {
                            Ok(q) => Some(q),
                            Err(r) => {
                                // A mirror that can't follow exactly is canceled, never left wrong.
                                self.fail(id, &follower, &r.message);
                                self.record(
                                    None,
                                    &g.name,
                                    cause.clone(),
                                    &follower,
                                    None,
                                    Vec::new(),
                                    CopyResult::Refused,
                                    Some(r.message),
                                );
                                self.end_mirror(id, &g, &follower, o.id, cause.clone());
                                continue;
                            }
                        }
                    };
                    if o.qty > b.qty
                        && let Some(why) = self.adds_wait(id, &g, &follower, l.size, date)
                    {
                        // More of an entry while paused or at another tier's size: the mirror
                        // can't follow, so it is canceled, never left smaller than the leader's.
                        self.fail(id, &follower, &why);
                        self.record(
                            None,
                            &g.name,
                            cause.clone(),
                            &follower,
                            None,
                            Vec::new(),
                            CopyResult::Refused,
                            Some(why),
                        );
                        self.end_mirror(id, &g, &follower, o.id, cause.clone());
                        continue;
                    }
                    let price = if b.kind == o.kind { None } else { price };
                    match l.follower_order {
                        Some(order) => {
                            self.emit(
                                id,
                                &g.name,
                                &follower,
                                cause.clone(),
                                ActionKind::Modify { order, qty, price },
                                Some(o.id),
                            );
                        }
                        None => {
                            if let Some(link) = self
                                .followers
                                .get_mut(&key)
                                .and_then(|f| f.links.get_mut(&o.id))
                            {
                                // Moves while the place is in flight add up (the newest of each).
                                let (pq, pp) = link.modify_wanted.unwrap_or((None, None));
                                link.modify_wanted = Some((qty.or(pq), price.or(pp)));
                            }
                        }
                    }
                }
                (Some(_), false) => {
                    if matches!(o.state, OrderState::Cancelled | OrderState::Rejected { .. }) {
                        self.end_mirror(id, &g, &follower, o.id, cause.clone());
                    } else if let Some(f) = self.followers.get_mut(&key) {
                        // Filled: the follower's own order works on at its price.
                        f.links.remove(&o.id);
                    }
                }
                _ => {}
            }
        }
    }

    fn mirror_new(
        &mut self,
        id: CopyGroupId,
        g: &AccountGroup,
        follower: &AccountId,
        o: &Order,
        cause: LeaderCause,
        date: CivilDate,
    ) {
        let (fc, fp, lp) = match Self::contracts(g, follower, o.contract) {
            Ok(x) => x,
            Err(r) => {
                self.fail(id, follower, &r.message);
                self.record(
                    None,
                    &g.name,
                    cause,
                    follower,
                    None,
                    Vec::new(),
                    CopyResult::Refused,
                    Some(r.message),
                );
                return;
            }
        };
        let f = &self.followers[&(id, follower.clone())];
        let cur = self
            .positions
            .get(&(follower.clone(), fc))
            .copied()
            .unwrap_or(0)
            + self.working(id, follower, fc);
        let lock = f.locks.get(&fc).copied();
        let size_now = self.size_now(g, follower, f);
        let size = lock
            .or_else(|| size_now.clone().ok())
            .unwrap_or_else(|| g.size_of(follower));
        let qty = match crate::group::copy_qty(o.remaining(), size, &lp, &fp) {
            Ok(q) => q,
            Err(r) => {
                self.fail(id, follower, &r.message);
                self.record(
                    None,
                    &g.name,
                    cause,
                    follower,
                    None,
                    Vec::new(),
                    CopyResult::Refused,
                    Some(r.message),
                );
                return;
            }
        };
        let signed = o.side.sign() * qty.0;
        // A closing order (it can't take the follower past flat) is copied even when paused.
        let closing = cur != 0 && cur.signum() != signed.signum() && signed.abs() <= cur.abs();
        if !closing {
            let mut paused = self.entries_paused(g, follower, f, date);
            if paused.is_none()
                && let (Some(l), Ok(now)) = (lock, &size_now)
                && l != *now
            {
                paused = Some(format!(
                    "Adds wait: the drawdown tier's size is {now} now, the open copies' {l}"
                ));
            }
            if let Some(why) = paused {
                self.fail(id, follower, &why);
                self.record(
                    None,
                    &g.name,
                    cause,
                    follower,
                    None,
                    Vec::new(),
                    CopyResult::Refused,
                    Some(why),
                );
                return;
            }
        }
        let spec = OrderSpec {
            account: follower.clone(),
            contract: fc,
            side: o.side,
            qty,
            kind: o.kind,
        };
        self.emit(
            id,
            &g.name,
            follower,
            cause,
            ActionKind::Place(spec),
            Some(o.id),
        );
        let f = self
            .followers
            .get_mut(&(id, follower.clone()))
            .expect("a follower");
        f.locks.entry(fc).or_insert(size);
        f.links.insert(
            o.id,
            Link {
                follower_order: None,
                done: false,
                size,
                cancel_wanted: false,
                modify_wanted: None,
            },
        );
    }

    fn end_mirror(
        &mut self,
        id: CopyGroupId,
        g: &AccountGroup,
        follower: &AccountId,
        leader_order: OrderId,
        cause: LeaderCause,
    ) {
        let key = (id, follower.clone());
        let Some(link) = self
            .followers
            .get_mut(&key)
            .and_then(|f| f.links.get_mut(&leader_order))
        else {
            return;
        };
        if link.done {
            // The follower already holds it: drift shows the difference, nothing to cancel.
            self.followers
                .get_mut(&key)
                .expect("a follower")
                .links
                .remove(&leader_order);
            return;
        }
        match link.follower_order {
            Some(order) => {
                self.followers
                    .get_mut(&key)
                    .expect("a follower")
                    .links
                    .remove(&leader_order);
                self.emit(
                    id,
                    &g.name,
                    follower,
                    cause,
                    ActionKind::Cancel { order },
                    None,
                );
            }
            None => link.cancel_wanted = true,
        }
    }

    /// Locks for contracts where the follower is flat with nothing working are dropped.
    fn settle(&mut self, account: &AccountId) {
        let keys: Vec<(CopyGroupId, AccountId)> = self
            .followers
            .keys()
            .filter(|(_, f)| f == account)
            .cloned()
            .collect();
        for key in keys {
            let contracts: Vec<ContractKey> = self.followers[&key].locks.keys().copied().collect();
            for c in contracts {
                let pos = self
                    .positions
                    .get(&(account.clone(), c))
                    .copied()
                    .unwrap_or(0);
                if pos == 0 && !self.busy(key.0, &key.1, c) {
                    self.followers
                        .get_mut(&key)
                        .expect("a follower")
                        .locks
                        .remove(&c);
                }
            }
        }
    }

    /// A follower's account event: its consistency ceiling (`fresh`: a new event, not the last
    /// one judged again on a new date, whose "today" would be yesterday's) and drawdown tier.
    fn throttles(&mut self, a: &AccountView, date: CivilDate, fresh: bool) {
        let open_exposure = a.unrealised != crate::types::Money::ZERO
            || self.disconnected.contains(&a.account)
            || self
                .positions
                .iter()
                .any(|((acc, _), qty)| acc == &a.account && *qty != 0);
        let keys: Vec<(CopyGroupId, AccountId)> = self
            .followers
            .keys()
            .filter(|(_, f)| f == &a.account)
            .cloned()
            .collect();
        for key in keys {
            let g = self.groups[&key.0].clone();
            let Some(p) = g.throttle.get(&key.1).cloned() else {
                continue;
            };
            let mut flatten = false;
            {
                let f = self.followers.get_mut(&key).expect("a follower");
                f.policy_error = None;
                // A new trade date ends yesterday's pause and resume.
                if f.paused_on.is_some_and(|d| d != date) {
                    f.paused_on = None;
                }
                if f.resumed_on.is_some_and(|d| d != date) {
                    f.resumed_on = None;
                }
                if !fresh {
                    // Yesterday's warning ends with yesterday.
                    f.ceiling = CeilingLevel::Clear;
                    f.ceiling_text = None;
                }
                if let Some(c) = p.consistency_ceiling {
                    match policy::ceiling(&c, a) {
                        Ok(fig) if fresh => {
                            f.ceiling_seen = true;
                            let of = match c.of {
                                crate::group::CeilingBase::ProfitTarget => "target",
                                crate::group::CeilingBase::TotalProfit => "total profit",
                            };
                            f.ceiling = fig.level;
                            f.ceiling_text = Some(format!(
                                "Near the consistency ceiling: {} % of {of} today (pauses at {} %)",
                                fig.pct_now(),
                                c.pct
                            ));
                            if fig.level == CeilingLevel::Reached
                                && f.paused_on != Some(date)
                                && f.resumed_on != Some(date)
                            {
                                f.paused_on = Some(date);
                                f.pause_text = Some(format!(
                                    "Paused: consistency ceiling ({} % of {of} today)",
                                    c.pct
                                ));
                                flatten = c.on_reach == OnReach::PauseAndFlatten;
                            }
                        }
                        Ok(_) => {
                            // A flat account opened the new date at $0 today; an account carrying
                            // an open position (or offline) waits for today's account event.
                            f.ceiling_seen = !open_exposure;
                        }
                        Err(e) => {
                            f.ceiling_seen = false;
                            f.ceiling = CeilingLevel::Clear;
                            f.ceiling_text = None;
                            f.policy_error = Some(e);
                        }
                    }
                }
                if !p.buffer_tiers.is_empty() {
                    let sorted = policy::sorted(&p.buffer_tiers);
                    match policy::tier_for(&sorted, a) {
                        Ok(raw) => f.tier = Some((date, policy::step(f.tier, date, raw))),
                        Err(e) => {
                            f.policy_error.get_or_insert(e);
                        }
                    }
                }
            }
            if flatten {
                let cause = LeaderCause {
                    account: g.copy_leader().cloned().unwrap_or_else(|| key.1.clone()),
                    fill: None,
                    order: None,
                };
                self.emit(key.0, &g.name, &key.1, cause, ActionKind::Flatten, None);
            }
        }
    }
}

fn market(account: &AccountId, contract: ContractKey, signed: i64) -> OrderSpec {
    OrderSpec {
        account: account.clone(),
        contract,
        side: if signed > 0 { Side::Buy } else { Side::Sell },
        qty: Qty(signed.abs()),
        kind: OrderKind::Market,
    }
}

/// A mirrored order's price for `ModifyOrder` (a limit's price, a stop's trigger).
fn order_price(kind: OrderKind) -> Option<Price> {
    match kind {
        OrderKind::Limit { price } => Some(price),
        OrderKind::Stop { trigger } => Some(trigger),
        _ => None,
    }
}
