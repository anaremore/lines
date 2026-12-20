//! The trade copier's thread (roadmap 14, `docs/briefs/copier.md` B4–B8; decision 0012).
//!
//! [`lines_trading::copier::CopierEngine`] is pure; this runs it on its own thread
//! (`lines-copier`), never the UI's, and never holding a lock the UI paints under:
//!
//! - **In:** every core's events (paper and each venue's), in the shared cache's ids, as each
//!   pump translates them ([`wants`] picks the ones the engine reads), the groups the paper
//!   core started with, each account's connection (`set_connected`, looked at every
//!   [`TICK`]), and the person's requests ([`CopierHost::resume`], [`CopierHost::match_leader`]).
//! - **Time:** the core's clock: the wall clock live; in a replay or a script the newest time
//!   its events carry (and a script's advance), so a trade date rolls on the clock the core
//!   uses. `tick` runs every [`TICK`], so a new trade date ends yesterday's pauses while quiet.
//! - **Out:** each `CopierAction` sent through the [`Router`] as `Source::Copier(group)`, the
//!   way `Trading::submit` sends a person's (read-only and not-listed accounts and misaligned
//!   venue contracts refused before sending, venue ids translated back); its id goes back to
//!   the engine (`sent`), and a refusal here is answered to the engine at once. Each origin
//!   record is appended to `copier/origins.jsonl` beside the trading file (a persisted run
//!   only; replays, screenshots and tests keep none), pruned to the newest
//!   `KEEP_TRADE_DATES` trade dates at start and at each new trade date; the next origin id
//!   continues after the file's.
//! - **Published:** an `Arc<CopierSnapshot>` (each follower's state, drift per contract, the
//!   size its open copies are locked at, today's figure for a ceiling's confirm, and the
//!   answers to requests), swapped whole when it changes; the cache's global revision is
//!   bumped then, so panes and Settings repaint.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use lines_core::{CivilDate, ContractKey, UtcMillis};
use lines_trading::copier::drift::{Drift, DriftView};
use lines_trading::copier::origins::{self, OriginRecord, OriginStore};
use lines_trading::copier::{CopierEngine, FollowerStatus};
use lines_trading::group::{AccountGroup, MemberSize};
use lines_trading::service::Clock;
use lines_trading::{AccountId, AccountView, Event, Money, Reject, RejectCode};

use crate::trading::Router;

/// How often the thread looks at the clock and the accounts' connections while quiet.
pub const TICK: Duration = Duration::from_millis(250);
/// Answers kept for requests (the newest).
const KEEP_REPLIES: usize = 32;

/// A message to the copier's thread.
pub enum Msg {
    /// A core's event, in the shared ids, and whether the paper core sent it (on a replay's
    /// or a manual clock only its times move the copier's clock: venue cores run on the wall
    /// clock).
    Event(Box<Event>, bool),
    /// "Resume copying" past a consistency ceiling, for the rest of the trade date.
    Resume {
        request: u64,
        group: String,
        follower: AccountId,
    },
    /// "Match leader" on the leader's `contract`.
    Match {
        request: u64,
        group: String,
        follower: AccountId,
        contract: ContractKey,
    },
    /// The owner's Sim copier switch (Settings; never a command): to every venue's core.
    SimPermission(bool),
    /// Answered once everything sent before it is handled (tests, screenshots).
    #[cfg_attr(not(any(test, feature = "screenshot")), allow(dead_code))]
    Sync(Sender<()>),
    /// Handle what is queued, save its records, close the origin journal and end the thread
    /// (`CopierHost`'s drop: the pumps' senders outlive it, so the channel never closes first).
    Shutdown,
}

/// Whether the engine reads `e` (the pumps send only these).
pub fn wants(e: &Event) -> bool {
    matches!(
        e,
        Event::Groups { .. }
            | Event::Command { .. }
            | Event::Order(_)
            | Event::Fill(_)
            | Event::Position(_)
            | Event::Account(_)
    )
}

/// One contract's drift for a follower.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractDrift {
    /// The leader's contract (the one Match leader names).
    pub leader: ContractKey,
    /// The follower's (after its product map).
    pub follower: ContractKey,
    pub view: DriftView,
    /// What Match leader would send there: the drift at the size in force now (`view`'s is
    /// at the open copies' locked size).
    pub matched: Drift,
    /// The size the follower's open copies there were made at (a tier's lock).
    pub locked: Option<MemberSize>,
    /// Copies working or unanswered there: Match leader waits.
    pub busy: bool,
}

/// A follower's row, as the thread last saw it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FollowerView {
    pub status: FollowerStatus,
    /// Its venue lists it and is connected (paper: always).
    pub connected: bool,
    /// Per contract where the leader or the follower holds a position, by leader contract.
    pub drift: Vec<ContractDrift>,
    /// Today's P&L (fees included), for a ceiling's "Resume copying" confirm.
    pub today: Option<Money>,
    /// Today's P&L as a whole percent of its ceiling's base (with a ceiling on).
    pub ceiling_pct: Option<i128>,
    /// The drawdown cushion as a whole percent of the trailing amount (with tiers on).
    pub cushion_pct: Option<i128>,
}

/// What the copier's thread publishes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CopierSnapshot {
    /// By (group name, lowercase; follower).
    pub followers: BTreeMap<(String, AccountId), FollowerView>,
    /// Answers to requests, newest last: `Ok` with what was done, `Err` with why not.
    pub replies: VecDeque<(u64, Result<String, String>)>,
}

impl CopierSnapshot {
    pub fn follower(&self, group: &str, follower: &AccountId) -> Option<&FollowerView> {
        self.followers
            .get(&(group.trim().to_lowercase(), follower.clone()))
    }

    pub fn reply(&self, request: u64) -> Option<&Result<String, String>> {
        self.replies
            .iter()
            .rev()
            .find(|(r, _)| *r == request)
            .map(|(_, a)| a)
    }
}

/// What the thread starts from.
pub(crate) struct HostSetup {
    pub router: Router,
    /// The groups the paper core restored (its `Event::Groups` came before the pumps).
    pub groups: Vec<AccountGroup>,
    /// `copier/origins.jsonl` (`None`: nothing is saved).
    pub origins: Option<PathBuf>,
    pub clock: Clock,
    /// A script's newest advance (manual clock), ms; `i64::MIN`: none.
    pub advanced: Arc<AtomicI64>,
}

/// The copier's thread, as the app holds it.
pub struct CopierHost {
    tx: Sender<Msg>,
    snapshot: Arc<RwLock<Arc<CopierSnapshot>>>,
    revision: Arc<AtomicU64>,
    requests: AtomicU64,
    problem: Option<String>,
    /// The thread, joined on drop (`None`: it didn't start).
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CopierHost {
    /// Stops the thread and waits for it, so the origin journal is closed (and its last
    /// records written) before anything else opens, prunes or renames it.
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        if self.tx.send(Msg::Shutdown).is_ok()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

impl CopierHost {
    /// Open the origin journal and start the thread (`tx` is the pumps' sender to `rx`).
    pub(crate) fn start(setup: HostSetup, tx: Sender<Msg>, rx: Receiver<Msg>) -> CopierHost {
        let snapshot = Arc::new(RwLock::new(Arc::new(CopierSnapshot::default())));
        let revision = Arc::new(AtomicU64::new(0));
        let mut problem = None;
        let (store, loaded) = match &setup.origins {
            Some(path) => match OriginStore::open(path.clone()) {
                Ok((mut store, loaded)) => {
                    if let Err(e) = store.prune(origins::KEEP_TRADE_DATES) {
                        tracing::warn!("copier origins: not pruned: {e:#}");
                    }
                    (Some(store), loaded.records)
                }
                Err(e) => {
                    // A newer version or an unreadable file is left as it is; this run keeps
                    // its records in memory only.
                    let msg = format!("Copier origins not saved this run ({e:#})");
                    tracing::warn!("{msg}");
                    problem = Some(msg);
                    (None, Vec::new())
                }
            },
            None => (None, Vec::new()),
        };
        let host = Host::new(setup, store, &loaded, snapshot.clone(), revision.clone());
        let spawned = std::thread::Builder::new()
            .name("lines-copier".into())
            .spawn(move || host.run(rx));
        let thread = match spawned {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::error!("can't start the copier's thread: {e}");
                problem = Some(format!("The trade copier didn't start ({e})"));
                None
            }
        };
        CopierHost {
            tx,
            snapshot,
            revision,
            requests: AtomicU64::new(1),
            problem,
            thread,
        }
    }

    /// A problem at start (the origin journal), for the workspace's report.
    pub fn problem(&self) -> Option<String> {
        self.problem.clone()
    }

    /// The newest snapshot (a pointer swap: never waits on the thread's work).
    pub fn snapshot(&self) -> Arc<CopierSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Moves whenever the snapshot changes.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn request(&self) -> u64 {
        self.requests.fetch_add(1, Ordering::Relaxed)
    }

    /// "Resume copying" past a follower's consistency ceiling (after its confirm). Returns the
    /// request, answered in the snapshot's `replies`.
    pub fn resume(&self, group: &str, follower: &AccountId) -> u64 {
        let request = self.request();
        let _ = self.tx.send(Msg::Resume {
            request,
            group: group.to_owned(),
            follower: follower.clone(),
        });
        request
    }

    /// "Match leader" on the leader's `contract`. Returns the request.
    pub fn match_leader(&self, group: &str, follower: &AccountId, contract: ContractKey) -> u64 {
        let request = self.request();
        let _ = self.tx.send(Msg::Match {
            request,
            group: group.to_owned(),
            follower: follower.clone(),
            contract,
        });
        request
    }

    /// The owner's Sim copier switch (Settings › Order entry): off by default.
    pub fn set_sim_permission(&self, on: bool) {
        let _ = self.tx.send(Msg::SimPermission(on));
    }

    /// Wait until everything sent so far is handled and published (tests, screenshots).
    #[cfg(any(test, feature = "screenshot"))]
    pub fn sync(&self) {
        let (tx, rx) = std::sync::mpsc::channel();
        if self.tx.send(Msg::Sync(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(10));
        }
    }
}

struct Host {
    engine: CopierEngine,
    router: Router,
    store: Option<OriginStore>,
    /// Each follower's newest copy failure (the journal's, then this run's), by (group,
    /// follower): the cause a drift is shown with.
    failures: BTreeMap<(String, AccountId), String>,
    clock: Clock,
    advanced: Arc<AtomicI64>,
    /// The newest time an event carried (market and manual clocks).
    seen: Option<UtcMillis>,
    date: Option<CivilDate>,
    groups: Vec<AccountGroup>,
    positions: BTreeMap<(AccountId, ContractKey), i64>,
    views: BTreeMap<AccountId, AccountView>,
    connected: BTreeMap<AccountId, bool>,
    replies: VecDeque<(u64, Result<String, String>)>,
    snapshot: Arc<RwLock<Arc<CopierSnapshot>>>,
    revision: Arc<AtomicU64>,
}

/// The trade date the copier counts by: the CME day (the paper accounts' default day product).
fn trade_date(t: UtcMillis) -> CivilDate {
    match lines_feed::catalog::get(lines_feed::catalog::ES) {
        Some(p) => lines_feed::disk::partition::trade_date(&p, t),
        None => CivilDate::from_utc(t),
    }
}

impl Host {
    fn new(
        setup: HostSetup,
        store: Option<OriginStore>,
        loaded: &[OriginRecord],
        snapshot: Arc<RwLock<Arc<CopierSnapshot>>>,
        revision: Arc<AtomicU64>,
    ) -> Host {
        let mut engine = CopierEngine::new(origins::next_origin(loaded, 1));
        engine.set_groups(&setup.groups);
        // The newest failure of each follower from the journal: the row says why it drifted
        // after a restart, when the engine has seen no copy of it yet.
        let mut failures = BTreeMap::new();
        for r in loaded {
            let key = (r.group.trim().to_lowercase(), r.follower.clone());
            match origins::last_failure(std::slice::from_ref(r), &r.group, &r.follower) {
                Some(f) => failures.insert(key, f),
                None => failures.remove(&key),
            };
        }
        Host {
            engine,
            router: setup.router,
            store,
            failures,
            clock: setup.clock,
            advanced: setup.advanced,
            seen: None,
            date: None,
            groups: setup.groups,
            positions: BTreeMap::new(),
            views: BTreeMap::new(),
            connected: BTreeMap::new(),
            replies: VecDeque::new(),
            snapshot,
            revision,
        }
    }

    fn now(&self) -> UtcMillis {
        match self.clock {
            Clock::Wall => lines_feed::now_utc(),
            _ => {
                let a = self.advanced.load(Ordering::Acquire);
                let s = self.seen.map_or(i64::MIN, |t| t.0);
                UtcMillis(a.max(s).max(0))
            }
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            let first = match rx.recv_timeout(TICK) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut syncs = Vec::new();
            let mut stop = false;
            let mut next = first;
            while let Some(m) = next {
                if matches!(m, Msg::Shutdown) {
                    // What is queued behind it is still handled (and its records saved).
                    stop = true;
                } else {
                    self.handle(m, &mut syncs);
                }
                // Actions go out as each message produces them, so a command's answer is
                // always registered (`sent`) before it can arrive.
                self.send_actions();
                next = rx.try_recv().ok();
            }
            self.look();
            self.send_actions();
            self.publish();
            for s in syncs {
                let _ = s.send(());
            }
            if stop {
                break;
            }
        }
        // `self` drops here: the origin journal's file is closed before the join returns.
    }

    fn handle(&mut self, m: Msg, syncs: &mut Vec<Sender<()>>) {
        match m {
            Msg::Event(e, paper) => {
                let t = match &*e {
                    Event::Fill(f) => Some(f.at),
                    Event::Order(o) => Some(o.updated),
                    Event::Command { at, .. } => Some(*at),
                    _ => None,
                };
                if let Some(t) = t.filter(|t| t.0 > 0 && (paper || self.clock == Clock::Wall)) {
                    self.seen = Some(self.seen.map_or(t, |s| s.max(t)));
                }
                match &*e {
                    Event::Groups { groups } => self.groups = groups.clone(),
                    Event::Position(p) => {
                        self.positions
                            .insert((p.account.clone(), p.contract), p.qty);
                    }
                    Event::Account(a) => {
                        self.views.insert(a.account.clone(), a.clone());
                    }
                    _ => {}
                }
                let (now, date) = self.time();
                self.engine.on_event(now, date, &e);
            }
            Msg::Resume {
                request,
                group,
                follower,
            } => {
                let (_, date) = self.time();
                let answer = self
                    .engine
                    .resume(&group, &follower, date)
                    .map(|()| "Copying resumed for the rest of today".to_owned())
                    .map_err(|r| r.message);
                self.reply(request, answer);
            }
            Msg::Match {
                request,
                group,
                follower,
                contract,
            } => {
                let answer = self
                    .engine
                    .match_leader(&group, &follower, contract)
                    .map(|o| match o.len() {
                        1 => "Match leader sent".to_owned(),
                        n => format!("Match leader sent ({n} orders: the close first)"),
                    })
                    .map_err(|r| r.message);
                self.reply(request, answer);
            }
            Msg::SimPermission(sim) => {
                self.router
                    .set_copier_permissions(&lines_trading::CopierPermissions {
                        sim,
                        ..Default::default()
                    })
            }
            Msg::Sync(tx) => syncs.push(tx),
            Msg::Shutdown => {}
        }
    }

    fn reply(&mut self, request: u64, answer: Result<String, String>) {
        self.replies.push_back((request, answer));
        while self.replies.len() > KEEP_REPLIES {
            self.replies.pop_front();
        }
    }

    /// Now and its trade date; a new trade date prunes the journal.
    fn time(&mut self) -> (UtcMillis, CivilDate) {
        let now = self.now();
        let date = trade_date(now);
        if self.date.is_some_and(|d| d != date)
            && let Some(s) = self.store.as_mut()
            && let Err(e) = s.prune(origins::KEEP_TRADE_DATES)
        {
            tracing::warn!("copier origins: not pruned: {e:#}");
        }
        self.date = Some(date);
        (now, date)
    }

    /// The clock and every copy group member's connection.
    fn look(&mut self) {
        let (now, date) = self.time();
        self.engine.tick(now, date);
        let members: BTreeSet<AccountId> = self
            .groups
            .iter()
            .filter(|g| g.copy_leader().is_some())
            .flat_map(|g| g.members.iter().cloned())
            .collect();
        for a in members {
            let up = self.router.connected(&a);
            if self.connected.get(&a) != Some(&up) {
                self.engine.set_connected(&a, up);
                self.connected.insert(a, up);
            }
        }
    }

    /// The engine's actions out, each answered to it; records to the journal.
    fn send_actions(&mut self) {
        // A refusal here answers at once, and that may free another action: a few rounds.
        for _ in 0..8 {
            let actions = self.engine.take_actions();
            if actions.is_empty() {
                break;
            }
            for a in actions {
                let source = a.source();
                let (id, sent) = self.router.submit(source, a.command());
                self.engine.sent(a.origin, id);
                if let Err(why) = sent {
                    let (now, date) = self.time();
                    self.engine.on_event(
                        now,
                        date,
                        &Event::Command {
                            id,
                            source,
                            at: now,
                            result: Err(Reject::new(RejectCode::Broker, why)),
                        },
                    );
                }
            }
        }
        let records = self.engine.take_records();
        if records.is_empty() {
            return;
        }
        for r in &records {
            let key = (r.group.trim().to_lowercase(), r.follower.clone());
            match origins::last_failure(std::slice::from_ref(r), &r.group, &r.follower) {
                Some(f) => self.failures.insert(key, f),
                None => self.failures.remove(&key),
            };
        }
        if let Some(s) = self.store.as_mut()
            && let Err(e) = s.append(&records)
        {
            tracing::warn!("copier origins: {} records not saved: {e:#}", records.len());
        }
    }

    /// The leader contracts a follower's drift is shown for: where the leader holds a
    /// position, and where the follower holds one (mapped back to the leader's product).
    fn contracts(&self, g: &AccountGroup, leader: &AccountId, f: &AccountId) -> Vec<ContractKey> {
        let mut out = BTreeSet::new();
        let map = g.maps.get(f).cloned().unwrap_or_default();
        for ((a, c), q) in &self.positions {
            if *q == 0 {
                continue;
            }
            if a == leader {
                out.insert(*c);
            } else if a == f {
                let Some(p) = lines_feed::catalog::get(c.product) else {
                    continue;
                };
                // The leader product mapped to this one, else this one (when not mapped away).
                let from = map
                    .0
                    .iter()
                    .find(|(_, to)| to.eq_ignore_ascii_case(p.symbol))
                    .and_then(|(from, _)| lines_feed::catalog::by_symbol(from));
                match from {
                    Some(lp) => {
                        out.insert(ContractKey {
                            product: lp.id,
                            delivery: c.delivery,
                        });
                    }
                    None if !map.0.contains_key(p.symbol) => {
                        out.insert(*c);
                    }
                    None => {}
                }
            }
        }
        out.into_iter().collect()
    }

    fn view(&self, g: &AccountGroup, f: &AccountId) -> FollowerView {
        let Some(leader) = g.copy_leader() else {
            return FollowerView::default();
        };
        let mut status = self.engine.status(&g.name, f).unwrap_or_default();
        let key = (g.name.trim().to_lowercase(), f.clone());
        if status.last_failure.is_none() {
            status.last_failure = self.failures.get(&key).cloned();
        }
        let drift = self
            .contracts(g, leader, f)
            .into_iter()
            .filter_map(|c| {
                let mut view = self.engine.drift(&g.name, f, c).ok()?;
                if view.drift != Drift::Exact(0) && view.cause.is_none() {
                    view.cause = status.last_failure.clone();
                }
                let follower = g
                    .maps
                    .get(f)
                    .cloned()
                    .unwrap_or_default()
                    .contract_for(c)
                    .map_or(c, |(fc, _)| fc);
                Some(ContractDrift {
                    leader: c,
                    follower,
                    view,
                    matched: self
                        .engine
                        .match_drift(&g.name, f, c)
                        .unwrap_or(Drift::Unknown),
                    locked: self.engine.locked_size(&g.name, f, c),
                    busy: self.engine.copies_working(&g.name, f, c),
                })
            })
            .collect();
        let v = self.views.get(f);
        let policy = g.throttle.get(f);
        FollowerView {
            status,
            connected: self.connected.get(f).copied().unwrap_or(true),
            drift,
            today: v.map(|v| v.rules.as_ref().and_then(|r| r.today).unwrap_or(v.day_pnl)),
            ceiling_pct: policy
                .and_then(|p| p.consistency_ceiling.as_ref())
                .zip(v)
                .and_then(|(c, v)| lines_trading::copier::policy::ceiling(c, v).ok())
                .map(|x| x.pct_now()),
            cushion_pct: policy
                .filter(|p| !p.buffer_tiers.is_empty())
                .zip(v)
                .and_then(|(_, v)| cushion_pct(v)),
        }
    }

    fn publish(&mut self) {
        let mut followers = BTreeMap::new();
        for g in &self.groups {
            for f in g.followers() {
                followers.insert((g.name.trim().to_lowercase(), f.clone()), self.view(g, f));
            }
        }
        let next = CopierSnapshot {
            followers,
            replies: self.replies.clone(),
        };
        let changed = {
            let cur = self.snapshot.read().unwrap_or_else(|e| e.into_inner());
            **cur != next
        };
        if changed {
            *self.snapshot.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(next);
            self.revision.fetch_add(1, Ordering::AcqRel);
            self.router.repaint();
        }
    }
}

/// The drawdown cushion as a whole percent of the trailing amount (toward zero; display).
fn cushion_pct(v: &AccountView) -> Option<i128> {
    let c = v.rules.as_ref()?.to_drawdown?;
    let a = v
        .limits
        .rules_in_force
        .as_ref()?
        .trailing_drawdown
        .as_ref()?
        .amount;
    let a = Money::whole(a);
    (a.0 > 0).then(|| c.0.saturating_mul(100) / a.0)
}
