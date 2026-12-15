//! Account group commands (`crate::group`): creating, renaming and deleting groups and setting
//! their members, and the group Cancel All and Flatten.
//!
//! A group Cancel All or Flatten is its members' own commands: for each member, in the group's
//! order, a [`Command::CancelAll`] or [`Command::Flatten`] with an id from the internal range and
//! the group command's source and input time, handled as if it had come alone (the same checks,
//! which never include risk, prop rules or guardrails; a person's pauses the strategies trading
//! the member; the same resends and Flatten bookkeeping). Each gets its own `Event::Command`;
//! then `Event::GroupCommand` lists them, one result per member, and the group command answers
//! with every order id they name. A member refused (an account not known, a Flatten refused
//! while the broker is disconnected) doesn't stop the others; with every member refused the
//! group command is refused too (the first member's code and reason), so a way out never
//! reads as done when nothing was.
//!
//! A group order (`Command::GroupPlace`) is the same: per member a `PlaceOrder` or
//! `PlaceBracket` at the member's size, handled as if alone, so each member's risk limits,
//! prop rules, guardrails, rate limits and bracket mode check its own order; a member whose
//! size isn't a whole number of contracts is refused (never rounded). Each member order's id
//! is mapped to the group command's ([`TradingCore::group_command_of`]). A group order that
//! names the members its sender saw is refused when they are no longer the group's.
//!
//! A group with members on more than one core (paper and broker venues) is split by the app:
//! each core gets only its own members' part (`GroupPlaceMembers`, `GroupCancelMembers`,
//! `GroupFlattenMembers`), each member already resolved (its contract and size), and answers
//! it through the same per-member code, each order mapped to the app's id for the whole
//! command (`origin`). The core needn't hold the group (a venue's core doesn't). A member the
//! core doesn't hold is refused alone.
//!
//! The groups live on the home (paper) core. A member is accepted when the home core holds
//! the account, when the app listed it as another core's (`set_foreign_accounts`), or when it
//! already is that group's member (kept through a venue that hasn't connected this run). A
//! brand-new id nothing lists is refused.

use lines_core::UtcMillis;

use std::collections::BTreeSet;

use super::{INTERNAL_COMMAND_IDS, TradingCore};
use crate::command::{Command, Envelope, GroupOrder, MemberOrder, Reject, RejectCode, Source};
use crate::event::Event;
use crate::group::{self, AccountGroup, MemberResult, MemberSize};
use crate::types::{AccountId, CommandId, OrderId};

impl TradingCore {
    /// Restore saved groups (the trading file's, at startup, after the accounts), replacing any.
    /// Members not known yet are kept: a broker venue lists its accounts after it connects.
    pub fn restore_groups(&mut self, saved: Vec<AccountGroup>) {
        self.groups = group::restored(saved);
        self.publish_groups();
    }

    pub(super) fn publish_groups(&mut self) {
        self.events.push(Event::Groups {
            groups: self.groups.clone(),
        });
    }

    fn group_index(&self, name: &str) -> Result<usize, Reject> {
        self.groups
            .iter()
            .position(|g| group::same_name(&g.name, name))
            .ok_or_else(|| {
                Reject::new(
                    RejectCode::UnknownGroup,
                    format!("no group {}", name.trim()),
                )
            })
    }

    /// The accounts other cores hold (broker venues' accounts, as the app lists them now): a
    /// group on this core may name them. Replaces the earlier list.
    pub fn set_foreign_accounts(&mut self, accounts: impl IntoIterator<Item = AccountId>) {
        self.foreign_accounts = accounts.into_iter().collect::<BTreeSet<_>>();
    }

    /// Members as a command gives them: each once, each an account this core holds, one
    /// another core holds (`set_foreign_accounts`), or one already a member of `group` (a
    /// venue's account kept while its venue isn't connected).
    fn group_members(&self, members: &[AccountId], group: Option<usize>) -> Result<(), Reject> {
        group::check_members(members)?;
        let kept = group
            .map(|i| self.groups[i].members.as_slice())
            .unwrap_or(&[]);
        match members.iter().find(|m| {
            !self.accounts.contains_key(*m)
                && !self.foreign_accounts.contains(*m)
                && !kept.contains(*m)
        }) {
            Some(m) => Err(Reject::new(
                RejectCode::UnknownAccount,
                format!("no account {m}"),
            )),
            None => Ok(()),
        }
    }

    /// A group's copy settings, whole (`Command::SetCopy`). A throttle is checked against the
    /// account's own prop rules when this core holds it, by its shape alone otherwise (a
    /// venue's account: its venue's core holds its rules).
    fn set_copy(
        &mut self,
        group: &str,
        settings: group::CopySettings,
    ) -> Result<Vec<OrderId>, Reject> {
        let i = self.group_index(group)?;
        // A policy is judged against the follower's prop rules only when it changes: one
        // saved earlier is checked for its shape alone (the engine fails closed on it if those
        // rules went since), so a pause or another field's edit is never refused over it.
        let old = &self.groups[i].throttle;
        settings.check(&self.groups[i].members, |a| {
            if settings.throttle.get(a) == old.get(a) {
                None
            } else {
                self.accounts.get(a).map(|acc| acc.cfg.rules.clone())
            }
        })?;
        // Like a policy, judged only when the leader or the mode changes (members are
        // judged in `set_group_members`), so a pause is never refused over it.
        let g = &self.groups[i];
        if settings.leader.is_some()
            && settings.copy == Some(group::CopyMode::WorkingOrders)
            && (settings.leader != g.leader || settings.copy != g.copy)
        {
            self.working_orders_followers(&self.groups[i].members, settings.leader.as_ref())?;
        }
        settings.apply(&mut self.groups[i]);
        self.publish_groups();
        Ok(Vec::new())
    }

    /// Working-orders mode mirrors to paper followers only for now (`CopyMode::WorkingOrders`):
    /// a member this core doesn't hold (a venue's) refuses it.
    fn working_orders_followers(
        &self,
        members: &[AccountId],
        leader: Option<&AccountId>,
    ) -> Result<(), Reject> {
        match members
            .iter()
            .find(|m| Some(*m) != leader && !self.accounts.contains_key(*m))
        {
            Some(m) => Err(Reject::new(
                RejectCode::Invalid,
                format!("working orders copy to paper followers only for now ({m} isn't one)"),
            )),
            None => Ok(()),
        }
    }

    /// A group command's result (`None`: not a group command). Its `Event::Command` is the
    /// caller's to push.
    pub(super) fn group_command(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
    ) -> Option<Result<Vec<OrderId>, Reject>> {
        env.command.group()?;
        // Groups are a person's (or the API's) to manage and to act on: a strategy trades
        // its own account only (decision 0025).
        if matches!(env.source, Source::Strategy(_)) {
            return Some(Err(Reject::new(
                RejectCode::Strategy,
                "a strategy can't manage or act on account groups",
            )));
        }
        Some(match env.command.clone() {
            Command::CreateGroup { name, members } => self.create_group(&name, members),
            Command::RenameGroup { group, name } => self.rename_group(&group, &name),
            Command::DeleteGroup { group } => self.group_index(&group).map(|i| {
                self.groups.remove(i);
                self.publish_groups();
                Vec::new()
            }),
            Command::SetGroupMembers { group, members } => self.set_group_members(&group, members),
            Command::SetCopy { group, settings } => self.set_copy(&group, settings),
            Command::GroupCancelAll { group, contract } => {
                self.group_each(now, env, &group, |account, _| {
                    Ok(Command::CancelAll { account, contract })
                })
            }
            Command::GroupFlatten { group, contract } => {
                self.group_each(now, env, &group, |account, _| {
                    Ok(Command::Flatten { account, contract })
                })
            }
            Command::GroupCancelMembers {
                group,
                contract,
                members,
                ..
            } => group::check_members(&members).and_then(|()| {
                self.members_each(now, env, group, unit(members), true, |account, _| {
                    Ok(Command::CancelAll { account, contract })
                })
            }),
            Command::GroupFlattenMembers {
                group,
                contract,
                members,
                ..
            } => group::check_members(&members).and_then(|()| {
                self.members_each(now, env, group, unit(members), true, |account, _| {
                    Ok(Command::Flatten { account, contract })
                })
            }),
            Command::GroupPlaceMembers {
                origin,
                group,
                order,
                members,
            } => self.place_members(now, env, origin, group, &order, members),
            Command::GroupPlace {
                group,
                order,
                members: seen,
            } => {
                if let Ok(i) = self.group_index(&group) {
                    let g = &self.groups[i];
                    // An order to no one never reads as placed.
                    if g.members.is_empty() {
                        return Some(Err(Reject::new(
                            RejectCode::Invalid,
                            format!("{} has no members", g.name),
                        )));
                    }
                    // Sent for the members the sender saw: the group's now, or nothing.
                    let same =
                        seen.len() == g.members.len() && seen.iter().all(|m| g.members.contains(m));
                    if !seen.is_empty() && !same {
                        return Some(Err(Reject::new(
                            RejectCode::Invalid,
                            format!("{}'s members changed: check them and send again", g.name),
                        )));
                    }
                }
                let r = self.group_each(now, env, &group, |account, size| {
                    let qty = group::sized(order.qty(), size)?;
                    Ok(order.for_member(account, qty))
                });
                if let Ok(ids) = &r {
                    self.group_placed(env.id, ids);
                }
                r
            }
            _ => unreachable!("every command naming a group is handled"),
        })
    }

    /// A group order's part for this core's own members (`Command::GroupPlaceMembers`).
    fn place_members(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
        origin: CommandId,
        group: String,
        order: &GroupOrder,
        members: Vec<MemberOrder>,
    ) -> Result<Vec<OrderId>, Reject> {
        // An order to no one never reads as placed.
        if members.is_empty() {
            return Err(Reject::new(
                RejectCode::Invalid,
                format!("{} has no members here", group.trim()),
            ));
        }
        let accounts: Vec<AccountId> = members.iter().map(|m| m.account.clone()).collect();
        group::check_members(&accounts)?;
        let members = members
            .into_iter()
            .map(|m| (m.account, (m.contract, m.qty)))
            .collect();
        let r = self.members_each(
            now,
            env,
            group,
            members,
            true,
            |account, (contract, qty)| {
                if qty.0 <= 0 {
                    return Err(Reject::new(
                        RejectCode::Invalid,
                        format!("a member's size must be above zero (was {})", qty.0),
                    ));
                }
                Ok(order.for_member_on(account, contract, qty))
            },
        );
        if let Ok(ids) = &r {
            self.group_placed(origin, ids);
        }
        r
    }

    /// Map a group order's member orders to it (pruned to orders the core still holds).
    fn group_placed(&mut self, id: CommandId, orders: &[OrderId]) {
        const KEEP: usize = 4096;
        if self.group_origin.len() + orders.len() > KEEP {
            let held = &self.orders;
            self.group_origin.retain(|o, _| held.contains_key(o));
        }
        for o in orders {
            self.group_origin.insert(*o, id);
        }
    }

    /// The group command that placed this order (`Command::GroupPlace`), while the core holds
    /// the order. Bracket exits map to it too.
    pub fn group_command_of(&self, order: OrderId) -> Option<CommandId> {
        self.group_origin.get(&order).copied().or_else(|| {
            let parent = self.orders.get(&order)?.parent?;
            self.group_origin.get(&parent).copied()
        })
    }

    fn create_group(
        &mut self,
        name: &str,
        members: Vec<AccountId>,
    ) -> Result<Vec<OrderId>, Reject> {
        let name = group::clean_name(name)?;
        if self.groups.iter().any(|g| group::same_name(&g.name, &name)) {
            return Err(Reject::new(
                RejectCode::Invalid,
                format!("there is already a group {name}"),
            ));
        }
        self.group_members(&members, None)?;
        self.groups.push(AccountGroup {
            name,
            members,
            ..Default::default()
        });
        self.publish_groups();
        Ok(Vec::new())
    }

    fn rename_group(&mut self, group: &str, name: &str) -> Result<Vec<OrderId>, Reject> {
        let i = self.group_index(group)?;
        let name = group::clean_name(name)?;
        // Its own name in other letter case is a rename; another group's is refused.
        if self
            .groups
            .iter()
            .enumerate()
            .any(|(j, g)| j != i && group::same_name(&g.name, &name))
        {
            return Err(Reject::new(
                RejectCode::Invalid,
                format!("there is already a group {name}"),
            ));
        }
        self.groups[i].name = name;
        self.publish_groups();
        Ok(Vec::new())
    }

    fn set_group_members(
        &mut self,
        group: &str,
        members: Vec<AccountId>,
    ) -> Result<Vec<OrderId>, Reject> {
        let i = self.group_index(group)?;
        self.group_members(&members, Some(i))?;
        let g = &self.groups[i];
        if let Some(l) = g.copy_leader()
            && g.copy == Some(group::CopyMode::WorkingOrders)
            && members.contains(l)
        {
            self.working_orders_followers(&members, Some(l))?;
        }
        // Per-member settings stay only for the members kept.
        let g = &mut self.groups[i];
        g.sizing.retain(|a, _| members.contains(a));
        g.maps.retain(|a, _| members.contains(a));
        g.throttle.retain(|a, _| members.contains(a));
        g.paused_followers.retain(|a| members.contains(a));
        if g.leader.as_ref().is_some_and(|l| !members.contains(l)) {
            g.leader = None;
        }
        g.members = members;
        self.publish_groups();
        Ok(Vec::new())
    }

    /// One member command per member of `group`, each handled as if alone (module docs).
    fn group_each(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
        group: &str,
        member: impl Fn(AccountId, MemberSize) -> Result<Command, Reject>,
    ) -> Result<Vec<OrderId>, Reject> {
        let i = self.group_index(group)?;
        let g = &self.groups[i];
        let name = g.name.clone();
        let members = g
            .members
            .iter()
            .map(|m| (m.clone(), g.size_of(m)))
            .collect();
        self.members_each(now, env, name, members, false, member)
    }

    /// One member command per member given, in order, each handled as if alone (module docs);
    /// then the `Event::GroupCommand` naming them. `held_only`: a member this core doesn't
    /// hold is refused alone (a part the app split by venue).
    fn members_each<T>(
        &mut self,
        now: UtcMillis,
        env: &Envelope,
        name: String,
        members: Vec<(AccountId, T)>,
        held_only: bool,
        member: impl Fn(AccountId, T) -> Result<Command, Reject>,
    ) -> Result<Vec<OrderId>, Reject> {
        let mut results = Vec::with_capacity(members.len());
        let mut ids = Vec::new();
        for (n, (account, arg)) in members.into_iter().enumerate() {
            let id = CommandId(self.next_internal);
            self.next_internal += 1;
            debug_assert!(id.0 >= INTERNAL_COMMAND_IDS);
            let command = if held_only && !self.accounts.contains_key(&account) {
                Err(Reject::new(
                    RejectCode::UnknownAccount,
                    format!("{account} is not on this venue"),
                ))
            } else {
                member(account.clone(), arg)
            };
            let command = match command {
                Ok(c) => c,
                Err(r) => {
                    // Refused before it was a command: answered as one, so the member's
                    // refusal reads like any other.
                    self.events.push(Event::Command {
                        id,
                        source: env.source,
                        at: now,
                        result: Err(r.clone()),
                    });
                    results.push(MemberResult::new(account, id, Err(r)));
                    continue;
                }
            };
            let result = self.handle_result(
                now,
                Envelope {
                    id,
                    source: env.source,
                    // The first member is timed from the input; each later one from when its
                    // own handling starts, so the latency samples don't add up the earlier
                    // members' work.
                    issued: if n == 0 {
                        env.issued
                    } else {
                        std::time::Instant::now()
                    },
                    command,
                    pane: env.pane,
                },
            );
            if let Ok(o) = &result {
                ids.extend(o.iter().copied());
            }
            results.push(MemberResult::new(account, id, result));
        }
        // A way out must never read as done when nothing was: with every member refused the
        // group command is refused too (each member's reason is in the results).
        let refused = results
            .iter()
            .filter_map(|m| m.result.as_ref().err().map(|r| (&m.account, r)))
            .collect::<Vec<_>>();
        let all_refused = (!results.is_empty() && refused.len() == results.len()).then(|| {
            let (account, first) = refused[0];
            Reject::new(
                first.code,
                format!("no account in {name} acted ({account}: {})", first.message),
            )
        });
        self.events.push(Event::GroupCommand {
            id: env.id,
            group: name,
            results,
            incomplete: false,
        });
        match all_refused {
            Some(r) => Err(r),
            None => Ok(ids),
        }
    }
}

/// Members with nothing beside them (a Cancel All's or Flatten's part).
fn unit(members: Vec<AccountId>) -> Vec<(AccountId, ())> {
    members.into_iter().map(|m| (m, ())).collect()
}
