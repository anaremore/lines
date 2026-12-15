//! A group command split by venue (`Trading::submit_group`, docs/briefs/copier.md B1): each
//! core gets its own members' part, and their answers come back here, in the shared cache's
//! ids, to be merged into the one answer a pane waits for.
//!
//! One run per group command, under the app's id for it (`origin`). Each member, in the
//! group's order, is either refused by the app already (read-only, not listed, a size that
//! isn't whole) or waits on its core's part. A part answers with its `Event::GroupCommand`
//! and then its own `Event::Command`; both are consumed here (panes never see a part). Once
//! every part answered, one `Event::GroupCommand { id: origin }` in member order, then
//! `Event::Command { id: origin }` carrying every member's order ids, as a group command on
//! one core answers. It is `Err` only when every member was refused.
//!
//! A part with no answer after [`FANOUT_WAIT`] (a venue's thread stalled or disconnected)
//! makes its members **pending** ("no answer from the venue yet"): `incomplete` merged
//! results, and the group command's result is never `Err` then, since the venue may have
//! placed the orders. A late answer still comes through: the run is answered again with what
//! it says (its orders reach the cache on their own events in any case). Time is passed in
//! (`now`), so tests use their own instants and never sleep.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use lines_core::UtcMillis;
use lines_trading::group::MemberResult;
use lines_trading::{AccountId, CommandId, Event, OrderId, Reject, Source};

/// How long a run waits for a core's part before its members read as pending.
pub(crate) const FANOUT_WAIT: Duration = Duration::from_secs(5);

/// A pending member's words (it isn't a refusal).
pub const NO_ANSWER: &str = "no answer from the venue yet";

/// Answered runs kept for a late part (oldest dropped first).
const KEEP_ANSWERED: usize = 64;

/// One member's place in a run.
#[derive(Clone, Debug)]
pub(crate) enum Slot {
    /// Decided by the app before sending (a refusal).
    App(MemberResult),
    /// Waiting on this part (its id in the shared cache).
    Part(CommandId),
}

#[derive(Debug)]
struct Part {
    id: CommandId,
    /// Its `Event::GroupCommand`'s results, once they came.
    results: Option<Vec<MemberResult>>,
    /// Its own `Event::Command` came (the part is answered).
    answered: bool,
    /// The part refused whole, before any member ran (no `GroupCommand` came).
    refused: Option<Reject>,
}

#[derive(Debug)]
struct Run {
    origin: CommandId,
    group: String,
    source: Source,
    members: Vec<(AccountId, Slot)>,
    parts: Vec<Part>,
    deadline: Instant,
    /// The newest time a part answered at (the merged answer's).
    at: UtcMillis,
    /// The merged answer was given (all parts answered, or the wait ran out).
    given: bool,
}

/// The runs in flight, and answered ones a late part may still update.
#[derive(Debug, Default)]
pub(crate) struct GroupFanout {
    runs: VecDeque<Run>,
}

impl GroupFanout {
    /// A run for `origin`, its members in the group's order, waiting on `parts`. With no
    /// part (every member refused here) it answers at once: the events to apply.
    pub(crate) fn start(
        &mut self,
        origin: CommandId,
        group: String,
        source: Source,
        members: Vec<(AccountId, Slot)>,
        parts: Vec<CommandId>,
        now: Instant,
    ) -> Vec<Event> {
        let mut run = Run {
            origin,
            group,
            source,
            members,
            parts: parts
                .into_iter()
                .map(|id| Part {
                    id,
                    results: None,
                    answered: false,
                    refused: None,
                })
                .collect(),
            deadline: now + FANOUT_WAIT,
            at: UtcMillis(0),
            given: false,
        };
        if run.parts.is_empty() {
            run.given = true;
            return run.merged();
        }
        self.runs.push_back(run);
        self.trim();
        Vec::new()
    }

    /// A part's event, consumed (`Some`) with the merged events it completes (maybe none);
    /// `None`: not a part's, apply it as usual.
    pub(crate) fn take(&mut self, e: &Event) -> Option<Vec<Event>> {
        let id = match e {
            Event::GroupCommand { id, .. } | Event::Command { id, .. } => *id,
            _ => return None,
        };
        let run = self
            .runs
            .iter_mut()
            .find(|r| r.parts.iter().any(|p| p.id == id))?;
        let part = run.parts.iter_mut().find(|p| p.id == id).expect("found");
        let changed = match e {
            Event::GroupCommand { results, .. } => {
                part.results = Some(results.clone());
                true
            }
            Event::Command { result, at, .. } => {
                part.answered = true;
                run.at = run.at.max(*at);
                match result {
                    Err(r) if part.results.is_none() => {
                        part.refused = Some(r.clone());
                        true
                    }
                    _ => false,
                }
            }
            _ => unreachable!("matched above"),
        };
        let out = if !run.given && run.parts.iter().all(|p| p.answered) {
            run.given = true;
            run.merged()
        } else if run.given && changed {
            // A late part: answered again with what it says.
            run.merged()
        } else {
            Vec::new()
        };
        self.trim();
        Some(out)
    }

    /// Runs whose wait ran out by `now`: answered, their unanswered members pending.
    pub(crate) fn expire(&mut self, now: Instant) -> Vec<Event> {
        let mut out = Vec::new();
        for run in self
            .runs
            .iter_mut()
            .filter(|r| !r.given && now >= r.deadline)
        {
            run.given = true;
            out.extend(run.merged());
        }
        if !out.is_empty() {
            self.trim();
        }
        out
    }

    /// Whether a run waits for an answer (tests, screenshots).
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.runs.iter().filter(|r| !r.given).count()
    }

    /// Drop runs nothing more can come for, and the oldest answered ones past the bound.
    fn trim(&mut self) {
        self.runs
            .retain(|r| !(r.given && r.parts.iter().all(|p| p.answered)));
        let mut answered = self.runs.iter().filter(|r| r.given).count();
        while answered > KEEP_ANSWERED {
            let Some(i) = self.runs.iter().position(|r| r.given) else {
                break;
            };
            self.runs.remove(i);
            answered -= 1;
        }
    }
}

impl Run {
    /// Each member's result as known now, in the group's order.
    fn results(&self) -> Vec<MemberResult> {
        self.members
            .iter()
            .map(|(account, slot)| match slot {
                Slot::App(r) => r.clone(),
                Slot::Part(pid) => {
                    let part = self.parts.iter().find(|p| p.id == *pid);
                    let answered = part
                        .and_then(|p| p.results.as_ref())
                        .and_then(|rs| rs.iter().find(|m| &m.account == account));
                    match (answered, part.and_then(|p| p.refused.as_ref())) {
                        (Some(m), _) => m.clone(),
                        (None, Some(r)) => MemberResult::new(account.clone(), *pid, Err(r.clone())),
                        (None, None) => MemberResult {
                            account: account.clone(),
                            command: *pid,
                            result: Ok(Vec::new()),
                            pending: true,
                        },
                    }
                }
            })
            .collect()
    }

    /// The merged `Event::GroupCommand` and the group command's own `Event::Command`.
    fn merged(&self) -> Vec<Event> {
        let results = self.results();
        let incomplete = results.iter().any(|m| m.pending);
        let ids: Vec<OrderId> = results
            .iter()
            .filter_map(|m| m.result.as_ref().ok())
            .flatten()
            .copied()
            .collect();
        // Never `Err` while a member's outcome is unknown: the venue may have placed it.
        let first_refused = results
            .iter()
            .find_map(|m| m.result.as_ref().err().map(|r| (&m.account, r)));
        let all_refused =
            !incomplete && !results.is_empty() && results.iter().all(|m| m.result.is_err());
        let result = match first_refused {
            Some((account, r)) if all_refused => Err(Reject::new(
                r.code,
                format!(
                    "no account in {} acted ({account}: {})",
                    self.group, r.message
                ),
            )),
            _ => Ok(ids),
        };
        vec![
            Event::GroupCommand {
                id: self.origin,
                group: self.group.clone(),
                results,
                incomplete,
            },
            Event::Command {
                id: self.origin,
                source: self.source,
                at: self.at,
                result,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_trading::RejectCode;

    fn a(s: &str) -> AccountId {
        AccountId::new(s)
    }

    fn group_command(id: u64, results: Vec<MemberResult>) -> Event {
        Event::GroupCommand {
            id: CommandId(id),
            group: "Copy".into(),
            results,
            incomplete: false,
        }
    }

    fn command(id: u64, result: Result<Vec<OrderId>, Reject>) -> Event {
        Event::Command {
            id: CommandId(id),
            source: Source::Dom,
            at: UtcMillis(5),
            result,
        }
    }

    fn merged_results(events: &[Event]) -> (Vec<MemberResult>, bool) {
        match &events[0] {
            Event::GroupCommand {
                results,
                incomplete,
                ..
            } => (results.clone(), *incomplete),
            e => panic!("{e:?}"),
        }
    }

    fn merged_command(events: &[Event]) -> Result<Vec<OrderId>, Reject> {
        match &events[1] {
            Event::Command { id, result, .. } => {
                assert_eq!(*id, CommandId(100));
                result.clone()
            }
            e => panic!("{e:?}"),
        }
    }

    const ORIGIN: CommandId = CommandId(100);

    /// Two parts answer in either order; one merged answer in the group's member order, with
    /// the app's refusal in its place, after the last part's own command.
    #[test]
    fn parts_merge_in_member_order_once_all_answered() {
        let t0 = Instant::now();
        let mut f = GroupFanout::default();
        let refused = MemberResult::new(
            a("ro"),
            CommandId(99),
            Err(Reject::new(RejectCode::Invalid, "observe mode")),
        );
        let none = f.start(
            ORIGIN,
            "Copy".into(),
            Source::Dom,
            vec![
                (a("p1"), Slot::Part(CommandId(1))),
                (a("v1"), Slot::Part(CommandId(2))),
                (a("ro"), Slot::App(refused.clone())),
                (a("p2"), Slot::Part(CommandId(1))),
            ],
            vec![CommandId(1), CommandId(2)],
            t0,
        );
        assert!(none.is_empty());
        // The venue's part first.
        let v1 = MemberResult::new(a("v1"), CommandId(20), Ok(vec![OrderId(7)]));
        assert_eq!(f.take(&group_command(2, vec![v1.clone()])), Some(vec![]));
        assert_eq!(f.take(&command(2, Ok(vec![OrderId(7)]))), Some(vec![]));
        let p1 = MemberResult::new(a("p1"), CommandId(10), Ok(vec![OrderId(1)]));
        let p2 = MemberResult::new(
            a("p2"),
            CommandId(11),
            Err(Reject::new(RejectCode::Risk, "too large")),
        );
        assert_eq!(
            f.take(&group_command(1, vec![p1.clone(), p2.clone()])),
            Some(vec![])
        );
        let out = f.take(&command(1, Ok(vec![OrderId(1)]))).unwrap();
        let (results, incomplete) = merged_results(&out);
        assert!(!incomplete);
        assert_eq!(results, vec![p1, v1, refused, p2]);
        assert_eq!(merged_command(&out).unwrap(), vec![OrderId(1), OrderId(7)]);
        // Not a part's: passes. The run is done and gone.
        assert_eq!(f.take(&command(3, Ok(vec![]))), None);
        assert_eq!(f.take(&command(1, Ok(vec![]))), None);
        assert_eq!(f.waiting(), 0);
    }

    /// A stalled part: after the wait its members are pending (never refused), the merged
    /// answer incomplete and not `Err` even with every answered member refused; a late
    /// answer updates it.
    #[test]
    fn a_stalled_part_reads_pending_then_a_late_answer_updates_it() {
        let t0 = Instant::now();
        let mut f = GroupFanout::default();
        f.start(
            ORIGIN,
            "Copy".into(),
            Source::Dom,
            vec![
                (a("p1"), Slot::Part(CommandId(1))),
                (a("v1"), Slot::Part(CommandId(2))),
            ],
            vec![CommandId(1), CommandId(2)],
            t0,
        );
        let p1 = MemberResult::new(
            a("p1"),
            CommandId(10),
            Err(Reject::new(RejectCode::Risk, "too large")),
        );
        f.take(&group_command(1, vec![p1.clone()]));
        f.take(&command(1, Err(Reject::new(RejectCode::Risk, "x"))));
        assert!(
            f.expire(t0 + FANOUT_WAIT - Duration::from_millis(1))
                .is_empty()
        );
        let out = f.expire(t0 + FANOUT_WAIT);
        let (results, incomplete) = merged_results(&out);
        assert!(incomplete);
        assert_eq!(results[0], p1);
        assert!(results[1].pending);
        assert_eq!(results[1].result, Ok(vec![]));
        assert_eq!(results[1].command, CommandId(2));
        assert_eq!(merged_command(&out), Ok(vec![]), "never Err while unknown");
        assert!(f.expire(t0 + FANOUT_WAIT * 2).is_empty(), "answered once");
        // The venue answers late.
        let v1 = MemberResult::new(a("v1"), CommandId(20), Ok(vec![OrderId(7)]));
        let out = f.take(&group_command(2, vec![v1.clone()])).unwrap();
        let (results, incomplete) = merged_results(&out);
        assert!(!incomplete);
        assert_eq!(results, vec![p1, v1]);
        assert_eq!(merged_command(&out), Ok(vec![OrderId(7)]));
        assert_eq!(f.take(&command(2, Ok(vec![OrderId(7)]))), Some(vec![]));
        assert_eq!(f.take(&command(2, Ok(vec![]))), None, "gone");
    }

    /// Every member refused (by the app and by a part that refused whole): `Err`, naming the
    /// first; with no part at all it answers at once.
    #[test]
    fn every_member_refused_is_err() {
        let t0 = Instant::now();
        let mut f = GroupFanout::default();
        let ro = |s: &str| {
            Slot::App(MemberResult::new(
                a(s),
                CommandId(90),
                Err(Reject::new(RejectCode::Invalid, "not listed")),
            ))
        };
        let out = f.start(
            ORIGIN,
            "Copy".into(),
            Source::Dom,
            vec![(a("x"), ro("x"))],
            vec![],
            t0,
        );
        let e = merged_command(&out).unwrap_err();
        assert!(
            e.message
                .contains("no account in Copy acted (x: not listed)")
        );
        f.start(
            ORIGIN,
            "Copy".into(),
            Source::Dom,
            vec![(a("x"), ro("x")), (a("v"), Slot::Part(CommandId(2)))],
            vec![CommandId(2)],
            t0,
        );
        let out = f
            .take(&command(2, Err(Reject::new(RejectCode::Strategy, "no"))))
            .unwrap();
        let (results, _) = merged_results(&out);
        assert_eq!(
            results[1].result.as_ref().unwrap_err().code,
            RejectCode::Strategy
        );
        assert_eq!(merged_command(&out).unwrap_err().code, RejectCode::Invalid);
    }
}
