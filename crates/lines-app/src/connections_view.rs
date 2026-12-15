//! Settings › Connections' page (decisions 0030 §3–4 and 0035): one card per source with its state, its
//! plan, its on/off switch, the settings it describes (text, choice, option list, switch,
//! secret), Test, and the logos its connector requires (`crate::attribution`).
//!
//! A saved secret is never shown again in full (only "Configured", where it comes from and
//! its last 4 characters): the keychain is read on a worker thread (a keychain may block) and
//! only the masked form reaches the window. Replace types a new one; Remove takes two presses.
//! Every control is reachable from the keyboard: ↑/↓ move between them, Enter or Space press.
//!
//! A connector's own buttons (`SourceExtension::actions`: Connect, Disconnect, fetching a list)
//! sit beside Test: the app does the generic part (forget a refused login and try once, stop the
//! source's feeds) and runs the connector's part on a worker thread, one press at a time, only
//! when pressed.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Context, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, SharedString, Styled, div, prelude::FluentBuilder,
};
use lines_feed::extension::{ActionKind, Field, FieldKind, SourceAction};
use lines_feed::registry::Subscription;
use lines_feed::store::FeedStatus;

use crate::connections::{self as conn, Tone};
use crate::drop_list::{DropList, Entry, Outcome};
use crate::settings_view::SettingsWindow;
use crate::theme::Theme;

/// How long Test waits for the source to go live.
const TEST_FOR: Duration = Duration::from_secs(15);
/// How long a first press on Remove waits for the second.
const REMOVE_CONFIRM: Duration = Duration::from_secs(4);

/// Secrets and setup, as the worker read them.
#[derive(Default)]
pub(crate) struct Loaded {
    /// `(source, field)` → the saved secret masked to its last 4 characters (`None`: none
    /// saved). The full value never leaves the worker.
    secrets: HashMap<(String, &'static str), Option<String>>,
    /// Source → the first required setting with no value.
    needs: HashMap<String, Option<&'static str>>,
    /// The keychain's complaint, if any (never a secret).
    error: Option<String>,
    /// Source → why its saved secret can't be used (a Databento key of the wrong shape),
    /// never the secret.
    invalid: HashMap<String, String>,
}

/// A text or secret field being typed.
pub(crate) struct Edit {
    pub source: String,
    pub field: Field,
    pub buf: String,
    /// Why Enter or Save refused what is typed (kept in the field, nothing saved).
    pub refused: Option<String>,
}

struct Test {
    source: String,
    /// The feed it watches: its own subscription's, or a pane's (after Connect).
    store: std::sync::Arc<lines_feed::store::ChartStore>,
    /// Its own subscription, held for the feed (`None`: watching a pane's feed, which the pane
    /// keeps).
    _sub: Option<Subscription>,
    started: Instant,
    last_reason: Option<String>,
    /// A pane's running connection was joined (its answer is that connection's, not a new
    /// one's).
    reused: bool,
}

/// One keychain job: an optional write, then a fresh read of everything.
type Job = Box<dyn FnOnce() -> Loaded + Send>;

/// The keychain worker: one thread, jobs in order (a Remove then a Replace never land
/// out of order).
struct Worker {
    jobs: mpsc::Sender<Job>,
    done: mpsc::Receiver<Loaded>,
}

/// An option list's open list (`FieldKind::Options`): floats under its field.
pub(crate) struct OpenList {
    pub source: String,
    pub key: &'static str,
    /// Each row's value (an unavailable one is listed, never picked).
    pub values: Vec<&'static str>,
    pub list: DropList,
    pub scroll: gpui::ScrollHandle,
}

/// A connector's action running on its worker (`SourceExtension::run_action`).
struct Running {
    source: String,
    action: SourceAction,
    done: mpsc::Receiver<Result<String, String>>,
}

/// What the page holds between frames.
#[derive(Default)]
pub(crate) struct ConnPage {
    /// An option list open (one at a time).
    pub(crate) open: Option<OpenList>,
    loaded: Option<Loaded>,
    worker: Option<Worker>,
    /// A secret's Remove pressed once: a second press within `REMOVE_CONFIRM` removes it.
    remove_armed: Option<(String, &'static str, Instant)>,
    pub(crate) edit: Option<Edit>,
    test: Option<Test>,
    /// A connector's action being run (one at a time).
    running: Option<Running>,
    /// Connect's attempt, waiting for panes on the source to start their feeds again (it
    /// watches one of theirs rather than opening another connection): the source and when.
    connect_wait: Option<(String, Instant)>,
    /// Source → the last Test's or action's words and whether it failed.
    results: HashMap<String, (String, bool)>,
    /// The keyboard's control, an index into `controls` (kept inside it as controls come
    /// and go).
    focus: Cell<usize>,
    /// Each running store's last status seen (by its address): a store busy with a batch
    /// keeps it, since drawing never waits on a feed.
    statuses: RefCell<HashMap<usize, FeedStatus>>,
    /// The page's controls in drawing order, as last drawn (what ↑/↓ and Enter act on).
    controls: RefCell<Vec<Action>>,
}

/// What a press on the page asks for (`SettingsWindow::conn_action` does it).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    /// A source on or off (applies at the next start).
    Switch(String, bool),
    /// Start typing a text or secret field.
    Edit(String, Field),
    Remove(String, &'static str),
    /// A plain field's value (a choice, an option, or a switch's `on`/`off`).
    Set(String, &'static str, String),
    /// Open (or close) an option list's list.
    Open(String, &'static str),
    Test(String),
    /// One of a connector's buttons (`SourceExtension::actions`).
    Press(String, SourceAction),
    Save,
    Cancel,
}

/// What a finished edit writes.
#[derive(Debug, PartialEq)]
pub(crate) enum Commit {
    Secret(String, &'static str, String),
    Plain(String, &'static str, String),
    /// An emptied plain field: no value (a choice's first, else unset).
    Clear(String, &'static str),
}

impl ConnPage {
    /// Read every source's secrets (masked) and setup off the UI thread, after `first` (a
    /// save or a remove) if given.
    pub(crate) fn reload(&mut self, first: Option<Box<dyn FnOnce() -> Result<(), String> + Send>>) {
        let rows = conn::rows();
        let read = move || {
            let mut l = Loaded::default();
            if let Some(f) = first
                && let Err(e) = f()
            {
                l.error = Some(e);
            }
            for r in &rows {
                for f in r.fields.iter().filter(|f| f.kind == FieldKind::Secret) {
                    let v = conn::secret(&r.name, f.key).unwrap_or_else(|e| {
                        l.error.get_or_insert(e);
                        None
                    });
                    // The value in force (an environment variable overrides the saved one).
                    let used = lines_feed::extension::field_setting(&r.name, f).or(v.clone());
                    if let Some(why) = used.and_then(|u| conn::check_secret(f, &u).err()) {
                        l.invalid.insert(r.name.clone(), why);
                    }
                    l.secrets
                        .insert((r.name.clone(), f.key), v.as_deref().map(conn::masked));
                }
                l.needs
                    .insert(r.name.clone(), conn::needs(&r.name, &r.fields));
            }
            l
        };
        // Secrets in memory (screenshots, tests) never block: read them now.
        if conn::memory_keychain() {
            self.loaded = Some(read());
            return;
        }
        if self.worker.is_none() {
            let (jobs, rx) = mpsc::channel::<Job>();
            let (tx, done) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("lines-keychain".into())
                .spawn(move || {
                    for job in rx {
                        if tx.send(job()).is_err() {
                            break;
                        }
                    }
                });
            if let Err(e) = spawned {
                // Say so once; the page doesn't try again every frame.
                self.loaded = Some(Loaded {
                    error: Some(format!("couldn't start the keychain reader: {e}")),
                    ..Loaded::default()
                });
                return;
            }
            self.worker = Some(Worker { jobs, done });
        }
        if let Some(w) = &self.worker {
            let _ = w.jobs.send(Box::new(read));
        }
    }

    /// Whether the page has read the keychain yet (or is reading it).
    pub(crate) fn started(&self) -> bool {
        self.loaded.is_some() || self.worker.is_some()
    }

    /// Leaving the page (another section, a search): a field being typed is dropped, so its
    /// keys can't land in it unseen.
    pub(crate) fn leave(&mut self) {
        self.edit = None;
        self.open = None;
        self.remove_armed = None;
        self.focus.set(0);
    }

    /// Remove pressed: `true` on the second press within `REMOVE_CONFIRM` (remove now); the
    /// first only arms it (the button then asks to press again).
    pub(crate) fn press_remove(&mut self, source: &str, key: &'static str) -> bool {
        let now = Instant::now();
        let again = self.remove_armed.as_ref().is_some_and(|(s, k, at)| {
            s == source && *k == key && now.duration_since(*at) < REMOVE_CONFIRM
        });
        self.remove_armed = if again {
            None
        } else {
            Some((source.to_owned(), key, now))
        };
        again
    }

    fn remove_asks(&self, source: &str, key: &'static str) -> bool {
        self.remove_armed
            .as_ref()
            .is_some_and(|(s, k, at)| s == source && *k == key && at.elapsed() < REMOVE_CONFIRM)
    }

    /// Open `source`'s option list `key`, lit at the value in force; closes it if it is open.
    pub(crate) fn toggle_open(&mut self, source: &str, key: &'static str) {
        if self
            .open
            .as_ref()
            .is_some_and(|o| o.source == source && o.key == key)
        {
            self.open = None;
            return;
        }
        self.edit = None;
        let Some(field) = conn::rows()
            .into_iter()
            .filter(|r| r.name == source)
            .flat_map(|r| r.fields)
            .find(|f| f.key == key)
        else {
            return;
        };
        let FieldKind::Options(options) = field.kind else {
            return;
        };
        let now = conn::plain_value(&conn::saved_plain(), source, &field);
        let current = options.iter().position(|c| Some(c.value) == now.as_deref());
        let entries = options
            .iter()
            .map(|c| match c.unavailable {
                Some(why) => Entry::unavailable(c.value, why),
                None => Entry::new(c.value),
            })
            .collect();
        let list = DropList::new(entries, false, false, current);
        let scroll = gpui::ScrollHandle::new();
        crate::drop_view::reveal(&scroll, &list, true);
        self.open = Some(OpenList {
            source: source.to_owned(),
            key,
            values: options.iter().map(|c| c.value).collect(),
            list,
            scroll,
        });
    }

    /// A key while an option list is open: it takes every key. `Some`: set the picked value.
    pub(crate) fn list_key(&mut self, ev: &KeyDownEvent) -> Option<Action> {
        let o = self.open.as_mut()?;
        let k = &ev.keystroke;
        let outcome = o
            .list
            .key(&k.key, k.key_char.as_deref(), std::time::Instant::now());
        self.outcome(outcome)
    }

    /// A click on row `k` of the open list.
    pub(crate) fn list_pick(&mut self, k: usize) -> Option<Action> {
        let outcome = self.open.as_mut()?.list.choose(k);
        self.outcome(outcome)
    }

    fn outcome(&mut self, outcome: Outcome) -> Option<Action> {
        match outcome {
            Outcome::Pick(i) => {
                let o = self.open.take()?;
                o.values
                    .get(i)
                    .map(|v| Action::Set(o.source, o.key, (*v).to_owned()))
            }
            Outcome::Close => {
                self.open = None;
                None
            }
            _ => None,
        }
    }

    /// ↑/↓ move the keyboard between the page's controls; Enter or Space press the one it is
    /// on (`Some`). Other keys: `None`, not handled.
    pub(crate) fn nav_key(&mut self, key: &str) -> Option<Option<Action>> {
        let n = self.controls.borrow().len();
        if n == 0 {
            return None;
        }
        match key {
            "up" => {
                self.focus
                    .set(self.focus.get().min(n - 1).saturating_sub(1));
                Some(None)
            }
            "down" => {
                self.focus.set((self.focus.get() + 1).min(n - 1));
                Some(None)
            }
            "enter" | "space" => Some(
                self.controls
                    .borrow()
                    .get(self.focus.get().min(n - 1))
                    .cloned(),
            ),
            _ => None,
        }
    }

    /// The window's poll: the worker's answer, a connector's action, the running Test.
    /// `true`: redraw.
    pub(crate) fn tick(&mut self, cx: &App) -> bool {
        let mut changed = false;
        if let Some((source, action, answer)) = self.poll_running() {
            self.action_done(&source, action, answer, true, cx);
            changed = true;
        }
        if let Some(w) = &self.worker {
            loop {
                match w.done.try_recv() {
                    Ok(l) => {
                        self.loaded = Some(l);
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        // The worker died (a panic): say so; the next press starts another.
                        self.loaded = Some(Loaded {
                            error: Some("the keychain reader stopped".to_owned()),
                            ..Loaded::default()
                        });
                        self.worker = None;
                        changed = true;
                        break;
                    }
                }
            }
        }
        if self
            .remove_armed
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= REMOVE_CONFIRM)
        {
            self.remove_armed = None;
            changed = true;
        }
        if let Some((source, since)) = self.connect_wait.clone() {
            let stores = crate::workspace::try_env(cx)
                .and_then(|env| {
                    let entry = env.sources.get(&source)?;
                    Some(
                        crate::feeds::Feeds::registry(cx)
                            .stores_of(&lines_feed::registry::source_key(&entry.base.source)),
                    )
                })
                .unwrap_or_default();
            match connect_watch(&stores, since.elapsed()) {
                Watch::Wait => {}
                Watch::Pane(store) => {
                    self.connect_wait = None;
                    self.test = Some(Test {
                        source,
                        store,
                        _sub: None,
                        started: since,
                        last_reason: None,
                        reused: false,
                    });
                    changed = true;
                }
                Watch::Subscribe => {
                    self.connect_wait = None;
                    self.start_test(&source, cx);
                    changed = true;
                }
            }
        }
        if let Some(t) = &mut self.test {
            let status = t.store.try_read().map(|d| d.status.clone());
            if let Some(FeedStatus::Reconnecting { reason, .. }) = &status {
                t.last_reason = Some(reason.clone());
            }
            let done = match status {
                Some(FeedStatus::Live) if t.reused => Some((
                    "Connected (the connection a pane already uses)".to_owned(),
                    false,
                )),
                Some(FeedStatus::Live) => Some((
                    format!("Connected in {:.1} s", t.started.elapsed().as_secs_f32()),
                    false,
                )),
                Some(FeedStatus::Failed(why)) => Some((conn::refused_text(&why), true)),
                _ if t.started.elapsed() >= TEST_FOR => Some((
                    match &t.last_reason {
                        Some(r) => format!("No answer in {} s: {r}", TEST_FOR.as_secs()),
                        None => format!("No answer in {} s", TEST_FOR.as_secs()),
                    },
                    true,
                )),
                _ => None,
            };
            if let Some(r) = done {
                self.results.insert(t.source.clone(), r);
                // Dropping the subscription stops the feed unless a pane shows it.
                self.test = None;
                changed = true;
            }
        }
        changed
    }

    /// A connector's button pressed: the app's part of its kind (a disconnect stops the
    /// source's feeds at once), then the connector's part on a worker thread (`connector`:
    /// screenshots never run a connector's part, which may do I/O). One at a time.
    pub(crate) fn press(&mut self, source: &str, action: SourceAction, connector: bool, cx: &App) {
        if action.kind == ActionKind::Disconnect {
            // A Connect still running for this source is cancelled: its answer must not undo
            // the disconnect (forget it, start the feeds again).
            self.cancel_connect(source);
            // The app's part needs no wait: it applies even while another action runs.
            self.disconnect(source, cx);
            if self.running.is_some() {
                self.results
                    .insert(source.to_owned(), ("Disconnected".to_owned(), false));
                return;
            }
        }
        if self.running.is_some() {
            return;
        }
        if let Some(answer) = self.launch(source, action, connector) {
            self.action_done(source, action, answer, connector, cx);
        }
    }

    /// Start the connector's part of `action` on a worker thread; `Some`: its answer now
    /// (nothing to run: a screenshot, or no such connector), `None`: running (or another is).
    fn launch(
        &mut self,
        source: &str,
        action: SourceAction,
        connector: bool,
    ) -> Option<Result<String, String>> {
        if self.running.is_some() {
            return None;
        }
        self.results.remove(source);
        if !connector {
            return Some(Ok(String::new()));
        }
        let Some(ext) = lines_feed::extension::by_name(source) else {
            return Some(Err(format!(
                "{} is not in this build",
                crate::sources::source_label(source)
            )));
        };
        let (tx, done) = mpsc::channel();
        let key = action.key;
        let spawned = std::thread::Builder::new()
            .name("lines-conn-action".into())
            .spawn(move || {
                let _ = tx.send(ext.run_action(key).map_err(|e| format!("{e:#}")));
            });
        match spawned {
            Ok(_) => {
                self.running = Some(Running {
                    source: source.to_owned(),
                    action,
                    done,
                });
                None
            }
            Err(e) => Some(Err(format!("couldn't start it: {e}"))),
        }
    }

    /// Drop a Connect still running for `source` (a Disconnect pressed meanwhile): its worker
    /// finishes on its own, and nothing of the app's part follows. `true` if there was one.
    fn cancel_connect(&mut self, source: &str) -> bool {
        let cancel = self
            .running
            .as_ref()
            .is_some_and(|r| r.source == source && r.action.kind == ActionKind::Connect);
        if cancel {
            self.running = None;
        }
        if self.connect_wait.as_ref().is_some_and(|(s, _)| s == source) {
            self.connect_wait = None;
        }
        cancel
    }

    /// The running action's answer, once it has one (its worker gone is a failure).
    fn poll_running(&mut self) -> Option<(String, SourceAction, Result<String, String>)> {
        let r = self.running.as_ref()?;
        let answer = match r.done.try_recv() {
            Ok(a) => a,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(format!("{} stopped unexpectedly", r.action.label))
            }
        };
        let r = self.running.take()?;
        Some((r.source, r.action, answer))
    }

    /// Disconnect: the run stops choosing the source (panes on it move to another that has
    /// their symbol) and its feeds stop now, Test's too.
    fn disconnect(&mut self, source: &str, cx: &App) {
        if self.test.as_ref().is_some_and(|t| t.source == source) {
            self.test = None;
        }
        let Some(env) = crate::workspace::try_env(cx) else {
            return;
        };
        env.sources.disconnect(source);
        if let Some(entry) = env.sources.get(source) {
            let key = lines_feed::registry::source_key(&entry.base.source);
            let stopped = crate::feeds::Feeds::registry(cx).stop_source(&key);
            tracing::info!("{source}: disconnected ({stopped} feeds stopped)");
        }
    }

    /// A connector's part answered: its words on the card (a failure as one). `true`: a
    /// Connect that succeeded, so the app's part follows.
    fn show(&mut self, source: &str, action: SourceAction, answer: Result<String, String>) -> bool {
        match (action.kind, answer) {
            (_, Err(why)) => {
                self.results.insert(source.to_owned(), (why, true));
                false
            }
            (ActionKind::Connect, Ok(_)) => true,
            (_, Ok(words)) => {
                if !words.trim().is_empty() {
                    self.results.insert(source.to_owned(), (words, false));
                }
                false
            }
        }
    }

    /// A connector's part answered ([`Self::show`]); after Connect's, the run forgets the
    /// source's refusal or disconnect and its ended feeds (a refused login's), so panes on it
    /// start again, and makes one attempt (as Test). `attempt`: false in screenshots, which
    /// never connect.
    fn action_done(
        &mut self,
        source: &str,
        action: SourceAction,
        answer: Result<String, String>,
        attempt: bool,
        cx: &App,
    ) {
        if !self.show(source, action, answer) {
            return;
        }
        if let Some(env) = crate::workspace::try_env(cx) {
            if let Some(entry) = env.sources.get(source) {
                let key = lines_feed::registry::source_key(&entry.base.source);
                crate::feeds::Feeds::registry(cx).forget_ended(&key);
            }
            env.sources.forget(source);
        }
        if attempt {
            // Panes on the source start their feeds again (they re-check now); watch one of
            // theirs, so one press makes one connection (`tick`, `connect_watch`).
            self.results.remove(source);
            self.connect_wait = Some((source.to_owned(), Instant::now()));
        }
    }

    /// The connector's action running for `source`, if one is.
    fn running_for(&self, source: &str) -> Option<&SourceAction> {
        self.running
            .as_ref()
            .filter(|r| r.source == source)
            .map(|r| &r.action)
    }

    /// Test a source: join (or start) its feed on its own symbol and wait for it to go live.
    pub(crate) fn start_test(&mut self, source: &str, cx: &App) {
        let Some(env) = crate::workspace::try_env(cx) else {
            return;
        };
        let Some(entry) = env.sources.get(source) else {
            self.results.insert(
                source.to_owned(),
                (
                    "Not in this run: it starts when Lines restarts".to_owned(),
                    true,
                ),
            );
            return;
        };
        let registry = crate::feeds::Feeds::registry(cx);
        let reused = !registry
            .stores_of(&lines_feed::registry::source_key(&entry.base.source))
            .is_empty();
        match registry.subscribe(entry.base.clone()) {
            Ok(sub) => {
                self.results.remove(source);
                self.test = Some(Test {
                    source: source.to_owned(),
                    store: sub.store().clone(),
                    _sub: Some(sub),
                    started: Instant::now(),
                    last_reason: None,
                    reused,
                });
            }
            Err(e) => {
                self.results.insert(
                    source.to_owned(),
                    (conn::refused_text(&format!("{e:#}")), true),
                );
            }
        }
    }

    /// A key while a field is typed: `Some` when Enter finishes it. Ctrl+V pastes; Ctrl+C and
    /// Ctrl+X copy and cut a plain field (a secret never goes to the clipboard).
    pub(crate) fn key(&mut self, ev: &KeyDownEvent, cx: &App) -> Option<Commit> {
        let k = &ev.keystroke;
        let m = k.modifiers;
        if crate::field_clip::with(k, cx, |op, pasted| self.clip(op, pasted)) {
            return None;
        }
        let edit = self.edit.as_mut()?;
        match k.key.as_str() {
            "enter" => return self.finish(),
            "escape" => self.edit = None,
            "backspace" => {
                edit.buf.pop();
                edit.refused = None;
            }
            _ => {
                if let Some(c) = k.key_char.as_deref().filter(|_| !m.control && !m.alt) {
                    edit.buf.extend(c.chars().filter(|c| !c.is_control()));
                    edit.refused = None;
                }
            }
        }
        None
    }

    /// A clipboard key (`crate::field_clip`) on the field being typed: a paste types into any
    /// field; a copy or a cut only takes a plain one (a secret never goes to the clipboard and
    /// stays as typed). Returns the text to copy, if any.
    pub(crate) fn clip(
        &mut self,
        op: crate::field_clip::Clip,
        pasted: Option<&str>,
    ) -> Option<String> {
        let edit = self.edit.as_mut()?;
        if edit.field.kind == FieldKind::Secret && op != crate::field_clip::Clip::Paste {
            return None;
        }
        // What is typed changes: an earlier refusal no longer applies.
        edit.refused = None;
        crate::field_clip::apply(&mut edit.buf, op, pasted, usize::MAX, |_| true)
    }

    /// Enter or Save: what the edit writes. An empty secret writes nothing (Remove clears
    /// one); an emptied plain field clears its value.
    pub(crate) fn finish(&mut self) -> Option<Commit> {
        let mut e = self.edit.take()?;
        let value = e.buf.trim().to_owned();
        if e.field.kind == FieldKind::Secret
            && !value.is_empty()
            && let Err(why) = conn::check_secret(&e.field, &value)
        {
            // A secret of the wrong shape stays typed with the reason under it: never saved.
            e.refused = Some(why);
            self.edit = Some(e);
            return None;
        }
        match e.field.kind {
            FieldKind::Secret if value.is_empty() => None,
            FieldKind::Secret => Some(Commit::Secret(e.source, e.field.key, value)),
            _ if value.is_empty() => Some(Commit::Clear(e.source, e.field.key)),
            _ => Some(Commit::Plain(e.source, e.field.key, value)),
        }
    }
}

/// How long Connect waits for panes on its source to start their feeds again before opening
/// its own (no pane shows the source).
const CONNECT_WAIT: Duration = Duration::from_millis(500);

/// What Connect's attempt watches.
#[derive(Debug)]
enum Watch {
    /// A pane's feed on the source: its connection is the attempt.
    Pane(std::sync::Arc<lines_feed::store::ChartStore>),
    /// Panes may still be starting theirs.
    Wait,
    /// None did: open one, as Test does.
    Subscribe,
}

/// Connect's attempt: the source's running feed if a pane started one (so a press makes one
/// connection, never a second beside the panes'), else after [`CONNECT_WAIT`] its own.
fn connect_watch(
    stores: &[std::sync::Arc<lines_feed::store::ChartStore>],
    waited: Duration,
) -> Watch {
    match stores.first() {
        Some(s) => Watch::Pane(s.clone()),
        None if waited < CONNECT_WAIT => Watch::Wait,
        None => Watch::Subscribe,
    }
}

/// Registers the page's controls in drawing order (for the keyboard) and says which one has
/// the keyboard.
struct Ctl<'a> {
    page: &'a ConnPage,
    next: usize,
}

impl Ctl<'_> {
    fn take(&mut self, a: &Action) -> bool {
        self.page.controls.borrow_mut().push(a.clone());
        let focused = self.next == self.page.focus.get();
        self.next += 1;
        focused
    }
}

/// Off | On (or a choice's values), the current one filled: a state, never a lone button.
fn segments(
    id: &str,
    options: &[(&str, bool, Action)],
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let mut seg = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .flex_none()
        .border_1()
        .border_color(t.axis_line)
        .rounded_sm();
    for (j, (name, on, action)) in options.iter().enumerate() {
        let focused = ctl.take(action);
        let a = action.clone();
        seg = seg.child(
            div()
                .id(SharedString::from(format!("{id}-{j}")))
                .px_2()
                .whitespace_nowrap()
                .cursor_pointer()
                .border_1()
                .border_color(if focused {
                    t.accent
                } else {
                    gpui::transparent_black()
                })
                .when(*on, |d| d.bg(t.accent).text_color(t.bg))
                .child((*name).to_owned())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |v, _, _, cx| v.conn_action(a.clone(), cx)),
                ),
        );
    }
    seg.into_any_element()
}

fn button(
    id: String,
    label: &str,
    action: Action,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let focused = ctl.take(&action);
    div()
        .id(SharedString::from(id))
        .flex_none()
        .whitespace_nowrap()
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(if focused { t.accent } else { t.axis_line })
        .cursor_pointer()
        .child(label.to_owned())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |v, _, _, cx| v.conn_action(action.clone(), cx)),
        )
        .into_any_element()
}

/// A label column and its content, as Settings' rows lay out.
fn line(label: &str, content: AnyElement, t: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .mt_1()
        .child(
            div()
                .w(crate::zoom::ui(110.0))
                .flex_none()
                .text_color(t.text_dim)
                .child(label.to_owned()),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1()
                // The rest of the row: long content (an answer, a reason) wraps at the card's
                // edge instead of running past it.
                .flex_1()
                .min_w_0()
                .child(content),
        )
        .into_any_element()
}

/// Text that takes a line's whole width and wraps at the card's edge (a plan, an answer).
fn wrapped(text: String, color: gpui::Hsla) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .text_color(color)
        .child(text)
        .into_any_element()
}

fn field_box(text: String, editing: bool, t: &Theme) -> AnyElement {
    div()
        .flex_none()
        .min_w(crate::zoom::ui(160.0))
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(if editing { t.accent } else { t.axis_line })
        .text_color(t.text_main)
        .child(text)
        .into_any_element()
}

/// A refusal under a field: "!" in `destructive` and the reason in words, in the field's
/// column.
fn refusal_line(why: String, t: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .gap_1()
        .pl(crate::zoom::ui(110.0 + 8.0))
        .child(div().flex_none().text_color(t.destructive).child("!"))
        .child(
            div()
                .min_w_0()
                .whitespace_normal()
                .text_color(t.text_main)
                .child(why),
        )
        .into_any_element()
}

/// An empty field: "Not set", dimmed so it never reads as a saved value.
fn empty_box(t: &Theme) -> AnyElement {
    div()
        .flex_none()
        .min_w(crate::zoom::ui(160.0))
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(t.axis_line)
        .text_color(t.text_dim)
        .child("Not set")
        .into_any_element()
}

/// The environment variable that overrides this field, when it is set.
fn env_override(f: &Field) -> Option<&'static str> {
    f.env
        .filter(|v| std::env::var(v).is_ok_and(|x| !x.is_empty()))
}

/// The page: one card per source (`connections::rows`).
/// `scale`: the window's device scale (logos are drawn 1:1).
pub(crate) fn list(
    page: &ConnPage,
    t: &Theme,
    scale: f32,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    page.controls.borrow_mut().clear();
    let mut ctl = Ctl { page, next: 0 };
    let settings = crate::picker_view::settings(cx);
    let prefs = settings.sources.clone();
    let plain = settings.connections.clone();
    let env = crate::workspace::try_env(cx);
    let registry = crate::feeds::Feeds::registry(cx);
    let mut out = div().flex().flex_col().gap_2().mt_1();
    if let Some(err) = page.loaded.as_ref().and_then(|l| l.error.as_ref()) {
        out = out.child(
            div()
                .text_color(t.text_main)
                .child(format!("Keychain: {err}")),
        );
    }
    let mut brokers_heading = false;
    for row in conn::rows() {
        let name = row.name.clone();
        if row.calendar {
            out = out.child(
                div()
                    .mt_2()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(t.text_main)
                    .child("Economic calendar"),
            );
        }
        if row.broker.is_some() && !brokers_heading {
            // Brokers after the sources, under their own heading: not a data source.
            brokers_heading = true;
            out = out.child(
                div()
                    .mt_2()
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(t.text_main)
                    .child("Brokers"),
            );
        }
        let on = match &row.broker {
            Some(b) => conn::broker_on(&prefs, &name, b.opt_in),
            None => prefs.get(&name).is_none_or(crate::sources::SourcePrefs::on),
        };
        let entry = env.as_ref().and_then(|e| e.sources.get(&name));
        let feeds: Vec<FeedStatus> = entry
            .map(|e| {
                registry
                    .stores_of(&lines_feed::registry::source_key(&e.base.source))
                    .iter()
                    // Never wait on a feed while drawing: a store busy with a batch keeps the
                    // status last seen (none yet: connecting).
                    .map(|s| {
                        let id = std::sync::Arc::as_ptr(s) as usize;
                        match s.try_read() {
                            Some(d) => {
                                page.statuses.borrow_mut().insert(id, d.status.clone());
                                d.status.clone()
                            }
                            None => page
                                .statuses
                                .borrow()
                                .get(&id)
                                .cloned()
                                .unwrap_or(FeedStatus::Connecting),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let needs = page
            .loaded
            .as_ref()
            .and_then(|l| l.needs.get(&name).copied())
            .flatten();
        // A login refused this run stays shown after its panes moved to another source (their
        // stores, and so its status, are gone).
        let refusal = env.as_ref().and_then(|e| e.sources.refusal(&name));
        let disconnected = env.as_ref().is_some_and(|e| e.sources.disconnected(&name));
        // A refused source was in the run (a screenshot's refusal marks one that isn't).
        let in_run = entry.is_some() || refusal.is_some();
        let feeds = conn::with_refusal(feeds, refusal);
        let state = match &row.broker {
            // A broker's state is its venue's (it has no feeds).
            Some(_) => conn::broker_state(&name, on),
            None if on && disconnected => conn::State::Disconnected,
            // A saved key of the wrong shape is never used: say so, not "On when Lines
            // restarts" (its own feeds, if any, say what they are doing).
            None if on
                && feeds.is_empty()
                && page
                    .loaded
                    .as_ref()
                    .is_some_and(|l| l.invalid.contains_key(&name)) =>
            {
                conn::State::KeyInvalid
            }
            None => conn::state(on, in_run, needs, &feeds),
        };
        // The calendar's state is its refresh's, in words.
        let calendar_state = row.calendar.then(|| {
            let zone = lines_core::display_tz::current();
            crate::econ_ui::refresh_text(
                &crate::econ_ui::refresh(),
                &crate::econ_ui::schedule(),
                lines_feed::now_utc(),
                &|t| crate::palette_lists::when(&zone, t),
            )
        });
        let checking = !row.fields.is_empty() && page.loaded.is_none();
        let tone = match &calendar_state {
            Some((_, true)) => Tone::Bad,
            Some(_) => Tone::Good,
            None => state.tone(),
        };
        let dot = match tone {
            Tone::Good => div().size(crate::zoom::ui(8.0)).rounded_full().bg(t.accent),
            Tone::Bad => div()
                .size(crate::zoom::ui(8.0))
                .rounded_full()
                .bg(t.destructive),
            Tone::Busy => div().size(crate::zoom::ui(8.0)).rounded_full().bg(t.warn),
            Tone::Quiet => div()
                .size(crate::zoom::ui(8.0))
                .rounded_full()
                .border_2()
                .border_color(t.text_dim),
        };
        let state_text = if let Some((text, _)) = &calendar_state {
            text.clone()
        } else if checking {
            "Checking…".to_owned()
        } else {
            state.text()
        };
        let switch = if row.calendar {
            // No switch: removing the key stops the refresh.
            div().into_any_element()
        } else {
            segments(
                &format!("conn-{name}-switch"),
                &[
                    ("Off", !on, Action::Switch(name.clone(), false)),
                    ("On", on, Action::Switch(name.clone(), true)),
                ],
                &mut ctl,
                t,
                cx,
            )
        };
        let mut card = div()
            .flex()
            .flex_col()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(t.axis_line)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(t.text_main)
                            .child(match &row.broker {
                                Some(b) => b.label.clone(),
                                None if row.calendar => "FRED".to_owned(),
                                None => crate::sources::source_label(&name),
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_1()
                            .min_w_0()
                            .child(dot.flex_none())
                            .child(div().min_w_0().text_color(t.text_main).child(state_text)),
                    )
                    .child(switch),
            )
            .child(line("Plan", wrapped(row.plan.clone(), t.text_main), t));
        for f in &row.fields {
            let editing = page
                .edit
                .as_ref()
                .filter(|e| e.source == name && e.field.key == f.key);
            let id = format!("conn-{name}-{}", f.key);
            let content = match (&f.kind, editing) {
                (FieldKind::Secret | FieldKind::Text, Some(e)) => {
                    let shown = if f.kind == FieldKind::Secret {
                        "•".repeat(e.buf.chars().count())
                    } else {
                        e.buf.clone()
                    };
                    div()
                        .flex()
                        .flex_row()
                        .gap_1()
                        .child(field_box(format!("{shown}▏"), true, t))
                        .child(button(
                            format!("{id}-save"),
                            "Save",
                            Action::Save,
                            &mut ctl,
                            t,
                            cx,
                        ))
                        .child(button(
                            format!("{id}-cancel"),
                            "Cancel",
                            Action::Cancel,
                            &mut ctl,
                            t,
                            cx,
                        ))
                        .into_any_element()
                }
                (FieldKind::Secret, None) => {
                    let saved = page
                        .loaded
                        .as_ref()
                        .map(|l| l.secrets.get(&(name.clone(), f.key)).cloned().flatten());
                    // Wraps at narrow widths: Replace and Remove never clip.
                    let mut d = div().flex().flex_row().flex_wrap().items_center().gap_1();
                    if let Some(var) = env_override(f) {
                        // Where the value comes from, never the value.
                        d = d.child(div().text_color(t.text_main).child(format!(
                            "Configured · environment variable {var} (overrides)"
                        )));
                    }
                    match saved {
                        None => d = d.child(field_box("…".to_owned(), false, t)),
                        Some(None) => {
                            if env_override(f).is_none() {
                                d = d.child(empty_box(t));
                            }
                            d = d.child(button(
                                format!("{id}-enter"),
                                "Enter",
                                Action::Edit(name.clone(), f.clone()),
                                &mut ctl,
                                t,
                                cx,
                            ));
                        }
                        Some(Some(masked)) => {
                            d = d
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(t.text_main)
                                        .child("Configured · keychain"),
                                )
                                .child(field_box(masked, false, t))
                                .child(button(
                                    format!("{id}-replace"),
                                    "Replace",
                                    Action::Edit(name.clone(), f.clone()),
                                    &mut ctl,
                                    t,
                                    cx,
                                ))
                                .child(div().ml_3().text_color(t.destructive).child(button(
                                    format!("{id}-remove"),
                                    if page.remove_asks(&name, f.key) {
                                        "Press again to remove"
                                    } else {
                                        "Remove"
                                    },
                                    Action::Remove(name.clone(), f.key),
                                    &mut ctl,
                                    t,
                                    cx,
                                )));
                        }
                    }
                    d.into_any_element()
                }
                (FieldKind::Text, None) => {
                    let mut d = div().flex().flex_row().gap_1().child(
                        match conn::plain_value(&plain, &name, f).filter(|v| !v.is_empty()) {
                            Some(v) => field_box(v, false, t),
                            None => empty_box(t),
                        },
                    );
                    d = d.child(button(
                        format!("{id}-edit"),
                        "Edit",
                        Action::Edit(name.clone(), f.clone()),
                        &mut ctl,
                        t,
                        cx,
                    ));
                    if let Some(var) = env_override(f) {
                        d = d.child(
                            div()
                                .text_color(t.text_dim)
                                .child(format!("{var} is set and overrides this")),
                        );
                    }
                    d.into_any_element()
                }
                (FieldKind::Choice(values), _) => {
                    let now = conn::plain_value(&plain, &name, f);
                    let opts: Vec<(&str, bool, Action)> = values
                        .iter()
                        .map(|v| {
                            (
                                *v,
                                now.as_deref() == Some(*v),
                                Action::Set(name.clone(), f.key, (*v).to_owned()),
                            )
                        })
                        .collect();
                    segments(&id, &opts, &mut ctl, t, cx)
                }
                (FieldKind::Options(options), _) => {
                    let a = Action::Open(name.clone(), f.key);
                    let at = ctl.next;
                    let focused = ctl.take(&a);
                    let open = page
                        .open
                        .as_ref()
                        .filter(|o| o.source == name && o.key == f.key);
                    let now = conn::plain_value(&plain, &name, f).unwrap_or_default();
                    let trigger = crate::drop_view::trigger(
                        ("conn-drop", at),
                        now.clone(),
                        focused,
                        open.is_some(),
                        false,
                        0,
                        t,
                    )
                    .min_w(crate::zoom::ui(160.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |v, _, _, cx| v.conn_action(a.clone(), cx)),
                    );
                    let list = open.map(|o| {
                        let current = options.iter().position(|c| c.value == now);
                        let el = crate::drop_view::list(
                            "conn-drop-list",
                            &o.list,
                            &|k| Some(k) == current,
                            crate::layout_rec::POPUP,
                            t,
                            cx,
                            |v: &mut SettingsWindow, k, _, cx| {
                                if let Some(a) = v.conn.list_pick(k) {
                                    v.conn_action(a, cx);
                                }
                            },
                        );
                        (el, o.scroll.clone(), crate::drop_view::cap(), t.panel)
                    });
                    let mut d = div().flex().flex_row().items_center().gap_1().child(
                        crate::dropdown::dropdown_list(trigger, list)
                            .lint_trigger(&now)
                            .on_dismiss(Box::new(cx.listener(
                                |v: &mut SettingsWindow, _: &gpui::MouseDownEvent, _, cx| {
                                    v.conn.open = None;
                                    cx.notify();
                                },
                            ))),
                    );
                    if let Some(var) = env_override(f) {
                        d = d.child(
                            div()
                                .text_color(t.text_dim)
                                .child(format!("{var} is set and overrides this")),
                        );
                    }
                    d.into_any_element()
                }
                (FieldKind::Switch, _) => {
                    let now = conn::plain_value(&plain, &name, f).as_deref() == Some("on");
                    segments(
                        &id,
                        &[
                            ("Off", !now, Action::Set(name.clone(), f.key, "off".into())),
                            ("On", now, Action::Set(name.clone(), f.key, "on".into())),
                        ],
                        &mut ctl,
                        t,
                        cx,
                    )
                }
            };
            card = card.child(line(f.label, content, t));
            // Under the field: why what is typed was refused, else why the saved one can't
            // be used ("!" and words, never color alone).
            let why = match editing {
                Some(e) => e.refused.clone(),
                None if f.kind == FieldKind::Secret => page
                    .loaded
                    .as_ref()
                    .and_then(|l| l.invalid.get(&name).cloned()),
                None => None,
            };
            if let Some(why) = why {
                card = card.child(refusal_line(why, t));
            }
        }
        // The logos its connector requires on its connection screen (`crate::attribution`).
        if let Some(logos) = crate::attribution::card_logos(&name, t, scale) {
            card = card.child(logos);
        }
        if row.broker.is_some() {
            // A broker's state line is its connection, live: no Test.
            out = out.child(card);
            continue;
        }
        let testing = page.test.as_ref().is_some_and(|x| x.source == name);
        let mut test_row = div().flex().flex_row().flex_wrap().items_center().gap_2();
        test_row = if testing {
            test_row.child(field_box("Testing…".to_owned(), false, t))
        } else {
            test_row.child(button(
                format!("conn-{name}-test"),
                if row.calendar { "Refresh now" } else { "Test" },
                Action::Test(name.clone()),
                &mut ctl,
                t,
                cx,
            ))
        };
        // The connector's own buttons; the one running says so until it answers.
        let running = page.running_for(&name);
        for a in &row.actions {
            test_row = if running.is_some_and(|r| r.key == a.key) {
                test_row.child(field_box(format!("{}…", a.label), false, t))
            } else {
                test_row.child(button(
                    format!("conn-{name}-action-{}", a.key),
                    a.label,
                    Action::Press(name.clone(), *a),
                    &mut ctl,
                    t,
                    cx,
                ))
            };
        }
        let busy = testing || running.is_some();
        card = card.child(line("", test_row.into_any_element(), t));
        // The answer on its own full-width line, so a long one wraps inside the card instead
        // of running past its edge beside the buttons.
        if let Some((words, bad)) = page.results.get(&name).filter(|_| !busy) {
            card = card.child(line(
                "",
                wrapped(
                    words.clone(),
                    if *bad { t.destructive } else { t.text_main },
                ),
                t,
            ));
        }
        out = out.child(card);
    }
    // Controls come and go (a Remove drops two): keep the keyboard on one that exists.
    let n = page.controls.borrow().len();
    if n > 0 && page.focus.get() >= n {
        page.focus.set(n - 1);
    }
    out.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(kind: FieldKind, buf: &str) -> ConnPage {
        ConnPage {
            edit: Some(Edit {
                source: "acme".into(),
                field: Field {
                    key: "k",
                    label: "K",
                    kind,
                    required: true,
                    env: None,
                    keychain: None,
                },
                buf: buf.into(),
                refused: None,
            }),
            ..ConnPage::default()
        }
    }

    /// A Databento key of the wrong shape is refused where it is typed: kept in the field with
    /// the reason (its length, never the key), nothing saved; typing clears the reason, and a
    /// 32-character key saves.
    #[test]
    fn a_mistyped_databento_key_is_refused_never_saved() {
        let short = format!("{}-{}", "db", "ABCDEFGHIJKLMNOPQRSTUVWXYZ01");
        let full = format!("{short}2");
        let mut p = edit(FieldKind::Secret, &short);
        p.edit.as_mut().unwrap().field.keychain = Some(lines_databento::key::CREDENTIAL);
        assert_eq!(p.finish(), None, "31 characters: nothing written");
        let e = p.edit.as_ref().expect("the field stays open");
        assert_eq!(e.buf, short, "what was typed is kept");
        let why = e.refused.as_deref().unwrap();
        assert!(
            why.contains("32 characters") && why.contains("has 31"),
            "{why}"
        );
        assert!(!why.contains("ABCDEF"), "never the key");
        p.edit.as_mut().unwrap().buf.push('2');
        assert_eq!(p.finish(), Some(Commit::Secret("acme".into(), "k", full)));
        // Another source's secret has no fixed shape.
        assert!(edit(FieldKind::Secret, "short").finish().is_some());
    }

    /// Decisions 0030 §4 and 0035: a typed secret goes to the keychain (trimmed); an empty one writes
    /// nothing (Remove clears a secret); a plain field writes what was typed, or clears its
    /// value when emptied.
    #[test]
    fn a_finished_field_writes_where_its_kind_belongs() {
        let mut p = edit(FieldKind::Secret, "  db-key-1234  ");
        assert_eq!(
            p.finish(),
            Some(Commit::Secret("acme".into(), "k", "db-key-1234".into()))
        );
        assert!(p.edit.is_none());
        assert_eq!(edit(FieldKind::Secret, "   ").finish(), None);
        assert_eq!(
            edit(FieldKind::Text, "GLBX").finish(),
            Some(Commit::Plain("acme".into(), "k", "GLBX".into()))
        );
        assert_eq!(
            edit(FieldKind::Text, "  ").finish(),
            Some(Commit::Clear("acme".into(), "k"))
        );
        assert_eq!(ConnPage::default().finish(), None);
    }

    /// A secret takes a paste but never goes to the clipboard: Copy and Cut return nothing and
    /// leave what was typed; a plain field copies and cuts.
    #[test]
    fn a_secret_is_pasted_into_but_never_copied() {
        use crate::field_clip::Clip;
        let mut p = edit(FieldKind::Secret, "db-");
        assert_eq!(p.clip(Clip::Paste, Some("key-1234\n")), None);
        let buf = |p: &ConnPage| p.edit.as_ref().map(|e| e.buf.clone());
        assert_eq!(buf(&p).as_deref(), Some("db-key-1234"));
        assert_eq!(p.clip(Clip::Copy, None), None);
        assert_eq!(p.clip(Clip::Cut, None), None);
        assert_eq!(buf(&p).as_deref(), Some("db-key-1234"));
        let mut p = edit(FieldKind::Text, "GLBX");
        assert_eq!(p.clip(Clip::Copy, None), Some("GLBX".into()));
        assert_eq!(p.clip(Clip::Cut, None), Some("GLBX".into()));
        assert_eq!(buf(&p).as_deref(), Some(""));
    }

    /// Decisions 0030 §4 and 0035: Remove deletes a saved secret only on a second press; leaving the
    /// page drops a field being typed (its keys can't land in it unseen).
    #[test]
    fn remove_takes_two_presses_and_leaving_drops_an_edit() {
        let mut p = edit(FieldKind::Secret, "half-typed");
        assert!(!p.press_remove("acme", "k"));
        assert!(p.remove_asks("acme", "k"));
        assert!(!p.remove_asks("acme", "other"));
        assert!(p.press_remove("acme", "k"));
        assert!(!p.remove_asks("acme", "k"));
        p.leave();
        assert!(p.edit.is_none());
    }

    /// A connector's button: its part runs on a worker, its words land on the card when it
    /// answers (a failure as one), one press at a time; a screenshot's press runs nothing of
    /// the connector's; a Connect that succeeds hands on to the app's part.
    #[test]
    fn a_connectors_button_runs_off_the_ui_thread_and_shows_its_words() {
        use crate::connections::EXAMPLE_ACTIONS;
        lines_feed::extension::register(std::sync::Arc::new(crate::connections::Example)).unwrap();
        let [connect, _, refresh] = [EXAMPLE_ACTIONS[0], EXAMPLE_ACTIONS[1], EXAMPLE_ACTIONS[2]];
        let mut p = ConnPage::default();
        let end = Instant::now() + Duration::from_secs(10);
        let wait = |p: &mut ConnPage| loop {
            if let Some(a) = p.poll_running() {
                return a;
            }
            assert!(Instant::now() < end, "timed out");
            std::thread::yield_now();
        };
        assert_eq!(p.launch("example", refresh, true), None, "running");
        assert_eq!(p.running_for("example"), Some(&refresh));
        assert_eq!(p.launch("example", connect, true), None, "one at a time");
        assert_eq!(p.running_for("example"), Some(&refresh));
        let (src, a, answer) = wait(&mut p);
        assert_eq!((src.as_str(), a), ("example", refresh));
        assert!(!p.show(&src, a, answer));
        assert_eq!(
            p.results.get("example"),
            Some(&("3 servers listed".to_owned(), false))
        );
        let nope = SourceAction {
            key: "nope",
            label: "Nope",
            kind: ActionKind::Run,
        };
        assert_eq!(p.launch("example", nope, true), None);
        let (src, a, answer) = wait(&mut p);
        assert!(!p.show(&src, a, answer));
        let (words, bad) = p.results.get("example").cloned().unwrap();
        assert!(bad && words.contains("no action"), "{words}");
        // Connect's own part answered: the app's part follows (it clears the last words).
        assert_eq!(p.launch("example", connect, true), None);
        let (src, a, answer) = wait(&mut p);
        assert!(p.show(&src, a, answer));
        assert!(!p.results.contains_key("example"));
        // A screenshot's press: nothing of the connector's runs, nothing waits.
        assert_eq!(p.launch("example", refresh, false), Some(Ok(String::new())));
        assert!(p.running.is_none());
        // A source no connector registered says so.
        let answer = p.launch("nobody", refresh, true).unwrap();
        assert!(answer.is_err());
        assert!(!p.show("nobody", refresh, answer));
        assert_eq!(p.results.get("nobody").map(|r| r.1), Some(true));
    }

    /// A Disconnect pressed while the same source's Connect still runs cancels it: its answer
    /// never arrives, so nothing forgets the disconnect or starts the feeds again. Another
    /// source's action runs on.
    #[test]
    fn a_disconnect_cancels_a_connect_still_running() {
        use crate::connections::EXAMPLE_ACTIONS;
        lines_feed::extension::register(std::sync::Arc::new(crate::connections::Example)).unwrap();
        let connect = EXAMPLE_ACTIONS[0];
        let mut p = ConnPage::default();
        assert_eq!(p.launch("example", connect, true), None);
        assert!(!p.cancel_connect("other"), "another source's: runs on");
        assert!(p.running.is_some());
        assert!(p.cancel_connect("example"));
        assert!(p.running.is_none());
        std::thread::sleep(Duration::from_millis(50));
        assert!(p.poll_running().is_none(), "its answer never lands");
        // Connect's wait for the panes is dropped too.
        p.connect_wait = Some(("example".into(), Instant::now()));
        assert!(!p.cancel_connect("example"));
        assert!(p.connect_wait.is_none());
        // A Refresh (not a Connect) isn't cancelled by a Disconnect.
        assert_eq!(p.launch("example", EXAMPLE_ACTIONS[2], true), None);
        assert!(!p.cancel_connect("example"));
        assert!(p.running.is_some());
    }

    /// One Connect press, one connection: the attempt watches a pane's feed on the source
    /// when one starts, waits briefly for panes, and opens its own only when none shows it.
    #[test]
    fn connect_watches_a_panes_feed_rather_than_opening_another() {
        let es = lines_feed::catalog::get(lines_feed::catalog::ES).unwrap();
        let store = std::sync::Arc::new(lines_feed::store::ChartStore::new(
            es,
            None,
            lines_core::Capabilities::default(),
            "test",
            60_000,
            10,
        ));
        match connect_watch(std::slice::from_ref(&store), Duration::ZERO) {
            Watch::Pane(s) => assert!(std::sync::Arc::ptr_eq(&s, &store)),
            w => panic!("{w:?}"),
        }
        assert!(matches!(connect_watch(&[], Duration::ZERO), Watch::Wait));
        assert!(matches!(connect_watch(&[], CONNECT_WAIT), Watch::Subscribe));
    }

    /// design.md §6: every control on the page is reachable from the keyboard: ↑/↓ move
    /// through them in drawing order, Enter or Space press the one with the keyboard.
    #[test]
    fn the_keyboard_reaches_every_control() {
        let mut p = ConnPage::default();
        assert_eq!(p.nav_key("down"), None, "no controls drawn: not handled");
        *p.controls.borrow_mut() = vec![
            Action::Switch("acme".into(), false),
            Action::Switch("acme".into(), true),
            Action::Test("acme".into()),
        ];
        assert_eq!(
            p.nav_key("enter"),
            Some(Some(Action::Switch("acme".into(), false)))
        );
        assert_eq!(p.nav_key("down"), Some(None));
        assert_eq!(p.nav_key("down"), Some(None));
        assert_eq!(p.nav_key("down"), Some(None), "stays on the last");
        assert_eq!(p.nav_key("space"), Some(Some(Action::Test("acme".into()))));
        assert_eq!(p.nav_key("up"), Some(None));
        assert_eq!(
            p.nav_key("enter"),
            Some(Some(Action::Switch("acme".into(), true)))
        );
        assert_eq!(p.nav_key("x"), None);
    }
}
