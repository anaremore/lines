//! Settings › Groups: account groups (decision 0006) and new paper accounts.
//!
//! The page lists the groups (name and member count) with "New group", and edits the one
//! chosen: its name, its members (a box per account, paper and broker venues', with its kind),
//! Rename and Delete
//! group. "New paper account…" opens a short form under the members: a name, a starting
//! balance and prop rules (a preset; it sets the balance to its account size). Every change is
//! a trading command (`Command::CreateGroup`, `SetGroupMembers`, `AddPaperAccount`, …) sent as
//! a person's; the core answers, and the line under the editor says how it went. Nothing here
//! is saved by Settings: groups and accounts live in the trading file.
//!
//! A group may hold paper and venue accounts (the paper core keeps the groups; a group order
//! is split by venue, `Trading::submit_group`). A member whose venue doesn't list it now (not
//! connected this run) stays, dimmed and said: "<name> · not connected". Every control is
//! reachable from the keyboard: ↑/↓ move between
//! them, Enter or Space press, typing goes to a field being typed (Enter applies, Esc goes
//! back).

use std::cell::{Cell, RefCell};

use gpui::{
    AnyElement, App, Context, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, SharedString, Styled, div, prelude::FluentBuilder,
};
use lines_trading::group::{AccountGroup, CopySettings};
use lines_trading::{AccountId, Command as TradeCommand, CommandId, RulePreset, Source};

use crate::drop_list::{DropList, Entry, Outcome};
use crate::settings_view::SettingsWindow;
use crate::theme::Theme;

/// The longest name typed here (the core's limit).
const MAX_NAME: usize = lines_trading::group::MAX_NAME_CHARS;
/// A new paper account's starting balance until one is typed (whole dollars).
pub const DEFAULT_BALANCE: i64 = 50_000;

/// A field being typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Field {
    /// A new group's name.
    NewGroup,
    /// The chosen group's new name.
    Rename,
    /// The new paper account's name.
    AccountName,
    /// The new paper account's starting balance.
    Balance,
}

/// The new paper account's form, while open.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NewAccount {
    pub name: String,
    /// Whole dollars, as typed (digits; separators are ignored).
    pub balance: String,
    /// Prop rules: an index into `rules::presets()` (`None`: none).
    pub preset: Option<usize>,
}

impl Default for NewAccount {
    fn default() -> NewAccount {
        NewAccount {
            name: String::new(),
            balance: crate::settings_schema::grouped(DEFAULT_BALANCE),
            preset: None,
        }
    }
}

impl NewAccount {
    /// The command it makes, or why it can't be sent yet.
    pub fn command(&self) -> Result<TradeCommand, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Name the account".into());
        }
        let rules = self.preset.and_then(|k| presets().into_iter().nth(k));
        let starting_balance = match &rules {
            Some(r) => r.account_size,
            None => parse_balance(&self.balance)
                .ok_or_else(|| "A starting balance is a whole number of dollars".to_owned())?,
        };
        Ok(TradeCommand::AddPaperAccount {
            name: name.to_owned(),
            starting_balance,
            rules,
        })
    }
}

/// Whole dollars as typed: digits, with `,`, `_`, spaces and a leading `$` ignored.
pub fn parse_balance(s: &str) -> Option<i64> {
    let digits: String = s
        .trim()
        .trim_start_matches('$')
        .chars()
        .filter(|c| !matches!(c, ',' | '_' | ' '))
        .collect();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn presets() -> Vec<RulePreset> {
    lines_trading::rules::presets()
}

/// What a command sent from here was, to say how it went.
#[derive(Clone, Debug, PartialEq)]
enum Sent {
    /// A new group, and whether its answer selects it (not once another was picked).
    Created(String, bool),
    Renamed(String),
    Members(String),
    Deleted(String),
    Account(String),
    /// The group's copy settings (`Command::SetCopy`).
    Copy(String),
}

/// A copy list open (`crate::copy_view`): which, its rows, its scroll and the rows on now.
pub(crate) struct OpenCopy {
    pub(crate) which: crate::copy_view::CopyList,
    pub(crate) list: DropList,
    pub(crate) scroll: gpui::ScrollHandle,
    pub(crate) checked: Vec<usize>,
}

/// One account's row under a group's members.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MemberRow {
    pub(crate) id: AccountId,
    /// Its name (its id when no venue lists it).
    pub(crate) name: String,
    /// Its kind (PAPER, SIM, LIVE); `None`: a member no venue lists this run (kind unknown).
    pub(crate) badge: Option<&'static str>,
    /// Listed and connected (else dimmed, with the words).
    pub(crate) connected: bool,
}

/// Beside a member its venue doesn't list now (words, never only the dimming).
pub(crate) const NOT_CONNECTED: &str = "· not connected";

#[cfg(test)]
impl MemberRow {
    /// The row's words, as drawn: "<name> · not connected" while not connected.
    pub(crate) fn label(&self) -> String {
        if self.connected {
            self.name.clone()
        } else {
            format!("{} {NOT_CONNECTED}", self.name)
        }
    }
}

/// The rows: every account listed (paper first, then each venue's), then the group's members
/// no venue lists this run (saved, kept until their venue connects), by id.
pub(crate) fn member_rows(
    accounts: &[crate::trading::AccountInfo],
    members: &[AccountId],
) -> Vec<MemberRow> {
    let mut rows: Vec<MemberRow> = accounts
        .iter()
        .map(|a| MemberRow {
            id: a.id.clone(),
            name: a.name.clone(),
            badge: Some(a.badge),
            connected: a.read_only.as_deref() != Some(crate::trading::NOT_LISTED),
        })
        .collect();
    for m in members {
        if !accounts.iter().any(|a| &a.id == m) {
            rows.push(MemberRow {
                id: m.clone(),
                name: m.0.clone(),
                badge: None,
                connected: false,
            });
        }
    }
    rows
}

/// How long a first Delete group press waits for its second.
pub(crate) const DELETE_CONFIRM: std::time::Duration = std::time::Duration::from_secs(4);
/// The least time between its two presses: a double-click never deletes.
const DELETE_AFTER: std::time::Duration = std::time::Duration::from_millis(400);

/// What the page holds between frames.
#[derive(Default)]
pub(crate) struct GroupPage {
    /// The group being edited (by name; the first when none or gone).
    pub(crate) selected: Option<String>,
    pub(crate) typing: Option<(Field, String)>,
    pub(crate) form: Option<NewAccount>,
    /// The prop rules' list, open.
    pub(crate) preset_open: Option<(DropList, gpui::ScrollHandle)>,
    /// Commands sent from here, waiting for their answers.
    waiting: Vec<(CommandId, Sent)>,
    /// The last answer: its words, and whether it was a refusal.
    pub(crate) msg: Option<(String, bool)>,
    /// Delete group pressed once (the group, when): a second press within
    /// [`DELETE_CONFIRM`] deletes it.
    delete_armed: Option<(String, std::time::Instant)>,
    /// The keyboard's control, an index into `controls`.
    focus: Cell<usize>,
    /// The page's controls in drawing order, as last drawn (what ↑/↓ and Enter act on).
    controls: RefCell<Vec<Action>>,
    /// A copy list open.
    pub(crate) copy_open: Option<OpenCopy>,
    /// "Resume…" pressed once on a follower (group, follower, when): a second press within
    /// [`DELETE_CONFIRM`] resumes it.
    resume_armed: Option<(String, AccountId, std::time::Instant)>,
    /// Requests to the copier's thread (Resume, Match leader) waiting for their answers.
    host_waiting: Vec<u64>,
}

/// What a press on the page asks for (`SettingsWindow::groups_action` does it).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Select(String),
    /// Start typing a new group's name.
    NewGroup,
    /// Start typing the chosen group's new name.
    Rename,
    /// Add the account to the chosen group, or take it out.
    Toggle(AccountId),
    Delete,
    /// Open the new paper account's form.
    NewAccount,
    /// Type one of the form's fields.
    Type(Field),
    /// Open the prop rules' list.
    Presets,
    Create,
    /// Close the form (or a field being typed).
    Cancel,
    /// The copy part's controls (`crate::copy_view`).
    Copy(crate::copy_view::CopyAction),
    /// A control that can't act now: keeps its place in the keyboard's order.
    Nothing,
}

/// Where a palette command opens the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    NewGroup,
    NewAccount,
}

impl GroupPage {
    /// Leaving the page: what was being typed and an open list are dropped (no key lands in
    /// them unseen); a form keeps what was typed.
    pub(crate) fn leave(&mut self) {
        self.typing = None;
        self.preset_open = None;
        self.copy_open = None;
        self.resume_armed = None;
        self.focus.set(0);
    }

    /// Opened from the palette.
    pub(crate) fn start(&mut self, s: Start) {
        self.preset_open = None;
        self.msg = None;
        match s {
            Start::NewGroup => self.typing = Some((Field::NewGroup, String::new())),
            Start::NewAccount => {
                // A form already open keeps what was typed in it.
                let f = self.form.get_or_insert_with(NewAccount::default);
                self.typing = Some((Field::AccountName, f.name.clone()));
            }
        }
    }

    /// Whether a field is being typed or a list is open (they take every key).
    pub(crate) fn busy(&self) -> bool {
        self.typing.is_some() || self.preset_open.is_some() || self.copy_open.is_some()
    }

    /// The group being edited, as the core has it now.
    pub(crate) fn chosen<'a>(
        &self,
        groups: &'a [lines_trading::group::AccountGroup],
    ) -> Option<&'a lines_trading::group::AccountGroup> {
        self.selected
            .as_deref()
            .and_then(|n| {
                groups
                    .iter()
                    .find(|g| lines_trading::group::same_name(&g.name, n))
            })
            .or_else(|| groups.first())
    }

    fn send(&mut self, cmd: TradeCommand, sent: Sent, cx: &App) {
        let Some(t) = crate::trading::Trading::try_global(cx) else {
            self.msg = Some(("Trading is not running".into(), true));
            return;
        };
        let id = t.submit(Source::Palette, std::time::Instant::now(), cmd);
        self.waiting.push((id, sent));
    }

    /// The core's answers to what was sent from here. `true`: something changed (redraw).
    pub(crate) fn check(&mut self, cx: &App) -> bool {
        let mut changed = self.check_host(cx);
        if self.waiting.is_empty() {
            return changed;
        }
        let Some(cache) = crate::trading::Trading::try_global(cx).and_then(|t| t.cache.try_read())
        else {
            return changed;
        };
        let mut left = Vec::new();
        for (id, sent) in std::mem::take(&mut self.waiting) {
            let Some(result) = cache.result(id) else {
                left.push((id, sent));
                continue;
            };
            changed = true;
            self.msg = Some(match result {
                Err(r) => (capitalized(&r.message), true),
                Ok(_) => {
                    let text = match &sent {
                        Sent::Created(n, select) => {
                            if *select {
                                self.selected = Some(n.clone());
                            }
                            format!("Created {n}")
                        }
                        Sent::Renamed(n) => {
                            self.selected = Some(n.clone());
                            format!("Renamed to {n}")
                        }
                        Sent::Members(n) => format!("{n}: members saved"),
                        Sent::Deleted(n) => {
                            self.selected = None;
                            format!("Deleted {n}. Its accounts are untouched")
                        }
                        Sent::Account(n) => {
                            self.form = None;
                            format!("Added the paper account {n}")
                        }
                        Sent::Copy(n) => format!("{n}: copy settings saved"),
                    };
                    (text, false)
                }
            });
        }
        // Every copy change answered: an open contract map's checks are the group's again
        // (a refusal or a change from elsewhere never leaves them showing what isn't so).
        if !left.iter().any(|(_, s)| matches!(s, Sent::Copy(_))) {
            let g = self.chosen(cache.groups()).cloned();
            if let (Some(g), Some(o)) = (g, self.copy_open.as_mut())
                && matches!(o.which, crate::copy_view::CopyList::Map(_))
            {
                let now = crate::copy_view::checked(&o.which, &g, None);
                let mut was = o.checked.clone();
                was.sort_unstable();
                if now != was {
                    o.checked = now;
                    changed = true;
                }
            }
        }
        self.waiting = left;
        changed
    }

    /// The copier thread's answers to Resume and Match leader. `true`: one came (redraw).
    fn check_host(&mut self, cx: &App) -> bool {
        if self.host_waiting.is_empty() {
            return false;
        }
        let Some(t) = crate::trading::Trading::try_global(cx) else {
            return false;
        };
        let snap = t.copier().snapshot();
        let mut changed = false;
        self.host_waiting.retain(|r| match snap.reply(*r) {
            None => true,
            Some(a) => {
                changed = true;
                self.msg = Some(match a {
                    Ok(s) => (s.clone(), false),
                    Err(e) => (capitalized(e), true),
                });
                false
            }
        });
        changed
    }

    /// Whether "Resume…" on `follower` of `group` waits for its second press.
    pub(crate) fn resume_asks(&self, group: &str, follower: &AccountId) -> bool {
        self.resume_armed
            .as_ref()
            .is_some_and(|(g, f, at)| g == group && f == follower && at.elapsed() < DELETE_CONFIRM)
    }

    /// When Resume was last armed (its first press), if it is.
    pub(crate) fn resume_armed_at(&self) -> Option<std::time::Instant> {
        self.resume_armed.as_ref().map(|(_, _, at)| *at)
    }

    /// A copy press on the chosen group.
    fn copy_press(&mut self, a: crate::copy_view::CopyAction, g: AccountGroup, cx: &mut App) {
        use crate::copy_view::{self as cv, CopyAction as C};
        if !matches!(a, C::Resume(_)) {
            self.resume_armed = None;
        }
        match a {
            C::Open(which) => {
                if self.copy_open.as_ref().is_some_and(|o| o.which == which) {
                    self.copy_open = None;
                    return;
                }
                let (accounts, live) = crate::trading::Trading::try_global(cx)
                    .map(|t| {
                        let live = cv::live_rules(&t.cache.read(), std::slice::from_ref(&g));
                        (t.accounts(), live)
                    })
                    .unwrap_or_default();
                let name = |id: &AccountId| {
                    accounts
                        .iter()
                        .find(|a| &a.id == id)
                        .map_or_else(|| id.0.clone(), |a| a.name.clone())
                };
                let rules = |id: &AccountId| cv::rules_of(&live, &accounts, id);
                let (entries, multi, custom, current) = cv::entries(&which, &g, &name, &rules);
                let checked = cv::checked(&which, &g, current);
                let list = DropList::new(entries, multi, custom, current);
                let scroll = gpui::ScrollHandle::new();
                crate::drop_view::reveal(&scroll, &list, true);
                self.copy_open = Some(OpenCopy {
                    which,
                    list,
                    scroll,
                    checked,
                });
            }
            C::Mode(m) => {
                let mut s = CopySettings::of(&g);
                if s.copy.unwrap_or_default() == m {
                    return;
                }
                s.copy = Some(m);
                self.send_copy(&g, s, cx);
            }
            C::PauseGroup(on) => self.send_copy(&g, cv::paused(&g, None, on), cx),
            C::PauseFollower(f, on) => self.send_copy(&g, cv::paused(&g, Some(&f), on), cx),
            C::Resume(f) => {
                if !self.resume_asks(&g.name, &f) {
                    self.resume_armed = Some((g.name.clone(), f, std::time::Instant::now()));
                    return;
                }
                if self
                    .resume_armed
                    .as_ref()
                    .is_some_and(|(_, _, at)| at.elapsed() < DELETE_AFTER)
                {
                    return;
                }
                self.resume_armed = None;
                if let Some(t) = crate::trading::Trading::try_global(cx) {
                    self.host_waiting.push(t.copier().resume(&g.name, &f));
                }
            }
            C::Match(f, contract) => {
                if let Some(t) = crate::trading::Trading::try_global(cx) {
                    self.host_waiting
                        .push(t.copier().match_leader(&g.name, &f, contract));
                }
            }
        }
    }

    fn send_copy(&mut self, g: &AccountGroup, settings: CopySettings, cx: &App) {
        self.msg = None;
        self.send(
            TradeCommand::SetCopy {
                group: g.name.clone(),
                settings,
            },
            Sent::Copy(g.name.clone()),
            cx,
        );
    }

    /// A row of the open copy list picked or toggled (`k`), or its "Custom…" text submitted.
    pub(crate) fn copy_row(&mut self, k: Option<usize>, typed: Option<String>, cx: &mut App) {
        use crate::copy_view as cv;
        let groups: Vec<AccountGroup> = crate::trading::Trading::try_global(cx)
            .map(|t| t.cache.read().groups().to_vec())
            .unwrap_or_default();
        let Some(g) = self.chosen(&groups).cloned() else {
            self.copy_open = None;
            return;
        };
        let Some(open) = self.copy_open.as_mut() else {
            return;
        };
        let which = open.which.clone();
        if let Some(text) = typed {
            match cv::typed(&which, &g, &text) {
                Ok(s) => {
                    self.copy_open = None;
                    self.send_copy(&g, s, cx);
                }
                Err(why) => self.msg = Some((why, true)),
            }
            return;
        }
        let Some(k) = k else { return };
        match open.list.choose(k) {
            Outcome::Pick(k) => {
                self.copy_open = None;
                if let Some(s) = cv::picked(&which, &g, k) {
                    self.send_copy(&g, s, cx);
                }
            }
            Outcome::Toggle(k) => {
                // Several picks: the list stays open, its checks follow the toggle at once.
                if let Some(at) = open.checked.iter().position(|c| *c == k) {
                    open.checked.remove(at);
                } else {
                    open.checked.push(k);
                }
                // A map is sent whole from the checks (toggles made before an answer add
                // up); `check` sets the checks from the group again once the answers are in.
                let s = match &which {
                    cv::CopyList::Map(f) => Some(cv::map_with(&g, f, &open.checked)),
                    _ => cv::picked(&which, &g, k),
                };
                if let Some(s) = s {
                    self.send_copy(&g, s, cx);
                }
            }
            _ => {}
        }
    }

    /// When Delete group was last armed (its first press), if it is.
    pub(crate) fn delete_armed_at(&self) -> Option<std::time::Instant> {
        self.delete_armed.as_ref().map(|(_, at)| *at)
    }

    /// Whether Delete group on `group` waits for its second press.
    pub(crate) fn delete_asks(&self, group: &str) -> bool {
        self.delete_armed
            .as_ref()
            .is_some_and(|(g, at)| g == group && at.elapsed() < DELETE_CONFIRM)
    }

    /// A press (`groups_action`).
    pub(crate) fn press(&mut self, a: Action, cx: &mut App) {
        if a != Action::Presets {
            self.preset_open = None;
        }
        if !matches!(a, Action::Copy(crate::copy_view::CopyAction::Open(_))) {
            self.copy_open = None;
        }
        let groups: Vec<lines_trading::group::AccountGroup> =
            crate::trading::Trading::try_global(cx)
                .map(|t| t.cache.read().groups().to_vec())
                .unwrap_or_default();
        let mut chosen = self.chosen(&groups).cloned();
        // A click on the field being typed keeps typing (it never starts it over).
        let typed = |f: Field| matches!(&self.typing, Some((x, _)) if *x == f);
        if (a == Action::NewGroup && typed(Field::NewGroup))
            || (a == Action::Rename && typed(Field::Rename))
            || matches!(a, Action::Type(f) if typed(f))
        {
            return;
        }
        // Another press ends typing: what was typed is applied, never dropped unseen.
        if !matches!(a, Action::Cancel | Action::Nothing)
            && let Some(renamed) = self.commit_typing(cx)
            && let Some(g) = chosen.as_mut()
        {
            // The rename went first: what follows acts on the new name.
            g.name = renamed;
        }
        // Any other press puts an armed Delete group down.
        if a != Action::Delete {
            self.delete_armed = None;
        }
        if !matches!(a, Action::Copy(crate::copy_view::CopyAction::Resume(_))) {
            self.resume_armed = None;
        }
        match a {
            Action::Nothing => {}
            Action::Copy(c) => {
                if let Some(g) = chosen {
                    self.copy_press(c, g, cx);
                }
            }
            Action::Select(name) => {
                self.typing = None;
                // A group being created no longer takes the selection when it answers.
                for (_, s) in &mut self.waiting {
                    if let Sent::Created(_, select) = s {
                        *select = false;
                    }
                }
                self.selected = Some(name);
            }
            Action::NewGroup => {
                self.msg = None;
                self.typing = Some((Field::NewGroup, String::new()));
            }
            Action::Rename => {
                if let Some(g) = chosen {
                    self.msg = None;
                    self.typing = Some((Field::Rename, g.name));
                }
            }
            Action::Toggle(account) => {
                let Some(g) = chosen else { return };
                self.typing = None;
                let members = toggled(&g.members, &account);
                self.send(
                    TradeCommand::SetGroupMembers {
                        group: g.name.clone(),
                        members,
                    },
                    Sent::Members(g.name),
                    cx,
                );
            }
            Action::Delete => {
                let Some(g) = chosen else { return };
                self.typing = None;
                // Two presses: the first only asks (the button says so).
                if !self.delete_asks(&g.name) {
                    self.delete_armed = Some((g.name.clone(), std::time::Instant::now()));
                    return;
                }
                if self
                    .delete_armed
                    .as_ref()
                    .is_some_and(|(_, at)| at.elapsed() < DELETE_AFTER)
                {
                    return;
                }
                self.delete_armed = None;
                self.send(
                    TradeCommand::DeleteGroup {
                        group: g.name.clone(),
                    },
                    Sent::Deleted(g.name),
                    cx,
                );
            }
            Action::NewAccount => {
                self.msg = None;
                let f = self.form.get_or_insert_with(NewAccount::default);
                self.typing = Some((Field::AccountName, f.name.clone()));
            }
            Action::Type(field) => {
                if let Some(f) = &self.form {
                    let buf = match field {
                        Field::AccountName => f.name.clone(),
                        Field::Balance if f.preset.is_some() => return,
                        Field::Balance => f.balance.clone(),
                        _ => return,
                    };
                    self.typing = Some((field, buf));
                }
            }
            Action::Presets => {
                let Some(f) = &self.form else { return };
                let mut entries = vec![Entry::new("None")];
                entries.extend(presets().into_iter().map(|p| Entry::new(p.name)));
                let current = Some(f.preset.map_or(0, |k| k + 1));
                let list = DropList::new(entries, false, false, current);
                let scroll = gpui::ScrollHandle::new();
                crate::drop_view::reveal(&scroll, &list, true);
                self.preset_open = Some((list, scroll));
            }
            Action::Create => {
                // One at a time: a second Create while the first waits would answer "already
                // an account" over the first's success.
                if self
                    .waiting
                    .iter()
                    .any(|(_, s)| matches!(s, Sent::Account(_)))
                {
                    return;
                }
                let Some(f) = &self.form else { return };
                match f.command() {
                    Ok(cmd) => {
                        let name = f.name.trim().to_owned();
                        self.send(cmd, Sent::Account(name), cx);
                    }
                    Err(why) => self.msg = Some((why, true)),
                }
            }
            Action::Cancel => {
                if self.typing.take().is_none() {
                    self.form = None;
                }
            }
        }
    }

    /// A row of the open prop rules' list picked (`0`: none).
    pub(crate) fn pick_preset(&mut self, k: usize) {
        self.preset_open = None;
        if let Some(f) = self.form.as_mut() {
            f.preset = k.checked_sub(1);
            if let Some(p) = f.preset.and_then(|k| presets().into_iter().nth(k)) {
                f.balance = crate::settings_schema::grouped(p.account_size);
            }
        }
    }

    /// What is being typed, applied: a name or rename sent; a form field kept in the form.
    /// Returns the group's new name when a rename was sent.
    fn commit_typing(&mut self, cx: &App) -> Option<String> {
        let (field, buf) = self.typing.take()?;
        match field {
            Field::NewGroup => {
                let name = buf.trim().to_owned();
                if !name.is_empty() {
                    self.send(
                        TradeCommand::CreateGroup {
                            name: name.clone(),
                            members: Vec::new(),
                        },
                        Sent::Created(name, true),
                        cx,
                    );
                }
            }
            Field::Rename => {
                let groups: Vec<lines_trading::group::AccountGroup> =
                    crate::trading::Trading::try_global(cx)
                        .map(|t| t.cache.read().groups().to_vec())
                        .unwrap_or_default();
                let name = buf.trim().to_owned();
                if let Some(g) = self.chosen(&groups)
                    && !name.is_empty()
                    && name != g.name
                {
                    let group = g.name.clone();
                    self.send(
                        TradeCommand::RenameGroup {
                            group,
                            name: name.clone(),
                        },
                        Sent::Renamed(name.clone()),
                        cx,
                    );
                    return Some(name);
                }
            }
            Field::AccountName => {
                if let Some(f) = self.form.as_mut() {
                    f.name = buf;
                }
            }
            Field::Balance => {
                if let Some(f) = self.form.as_mut() {
                    f.balance = buf;
                }
            }
        }
        None
    }

    /// A key on the page. `true`: handled (redraw).
    pub(crate) fn key(&mut self, ev: &KeyDownEvent, cx: &mut App) -> bool {
        let k = &ev.keystroke;
        let m = k.modifiers;
        if let Some((list, _)) = self.preset_open.as_mut() {
            match list.key(&k.key, k.key_char.as_deref(), std::time::Instant::now()) {
                Outcome::Pick(i) => self.pick_preset(i),
                Outcome::Close => self.preset_open = None,
                _ => {}
            }
            return true;
        }
        if let Some(o) = self.copy_open.as_mut() {
            match o
                .list
                .key(&k.key, k.key_char.as_deref(), std::time::Instant::now())
            {
                // A held key changes a copy setting once: each repeat would send another
                // `SetCopy` (a held space would flip a mapping at key-repeat rate).
                Outcome::Pick(_) | Outcome::Toggle(_) | Outcome::Submit(_) if ev.is_held => {}
                Outcome::Pick(i) | Outcome::Toggle(i) => {
                    // `copy_row` chooses it again (an unavailable row stays unpicked there).
                    self.copy_row(Some(i), None, cx);
                }
                Outcome::Submit(text) => self.copy_row(None, Some(text), cx),
                Outcome::Close => self.copy_open = None,
                // ↑/↓, Home/End, a letter: the lit row scrolls into view (a long list at 150 %).
                Outcome::None => crate::drop_view::reveal(&o.scroll, &o.list, false),
            }
            return true;
        }
        if let Some((field, buf)) = self.typing.as_mut() {
            let field = *field;
            let (max, allow) = limits(field);
            if crate::field_clip::key(k, buf, max, allow, cx) {
                return true;
            }
            match k.key.as_str() {
                "enter" => {
                    let _ = self.commit_typing(cx);
                    // Enter on the form's last field creates the account.
                    if field == Field::Balance {
                        self.press(Action::Create, cx);
                    }
                }
                "tab" if matches!(field, Field::AccountName) => {
                    let _ = self.commit_typing(cx);
                    self.press(Action::Type(Field::Balance), cx);
                }
                "escape" => self.typing = None,
                "backspace" => {
                    buf.pop();
                }
                _ => {
                    if let Some(c) = k.key_char.as_deref().filter(|_| !m.control && !m.alt) {
                        push_text(buf, field, c);
                    }
                }
            }
            return true;
        }
        if k.key == "escape" && self.form.is_some() {
            self.form = None;
            return true;
        }
        if m.control || m.alt {
            return false;
        }
        let n = self.controls.borrow().len();
        if n == 0 {
            return false;
        }
        match k.key.as_str() {
            "up" => self
                .focus
                .set(self.focus.get().min(n - 1).saturating_sub(1)),
            "down" => self.focus.set((self.focus.get() + 1).min(n - 1)),
            "enter" | "space" => {
                let a = self
                    .controls
                    .borrow()
                    .get(self.focus.get().min(n - 1))
                    .cloned();
                // A held key never presses Delete group or a copy control twice: their second
                // press deletes, resumes past a ceiling, or undoes a pause.
                if let Some(a) = a.filter(|a| !(ev.is_held && held_once(a))) {
                    self.press(a, cx);
                }
            }
            _ => return false,
        }
        true
    }
}

/// `--settings-set groups:…` (screenshots): `select=NAME` (the group edited), `new-group`
/// (typing a new group's name), `new-account=NAME` (the form open, NAME in it), `preset=K`
/// (the form's prop rules: preset K, from 1), `presets=open` (their list open).
#[cfg(feature = "screenshot")]
pub(crate) fn check_shot(s: &str) -> anyhow::Result<()> {
    let ok = s == "new-group"
        || s == "presets=open"
        || s.starts_with("select=")
        || s.starts_with("new-account=")
        || s.strip_prefix("preset=")
            .and_then(|k| k.parse::<usize>().ok())
            .is_some_and(|k| (1..=presets().len()).contains(&k));
    if !ok {
        anyhow::bail!(
            "--settings-set groups:{s:?}: select=NAME, new-group, new-account=NAME, preset=K (1..={}) or presets=open",
            presets().len()
        );
    }
    Ok(())
}

#[cfg(feature = "screenshot")]
impl GroupPage {
    /// One `--settings-set groups:…` (checked by [`check_shot`]).
    pub(crate) fn shot(&mut self, s: &str) {
        if let Some(n) = s.strip_prefix("select=") {
            self.selected = Some(n.replace('_', " "));
        } else if s == "new-group" {
            self.typing = Some((Field::NewGroup, String::new()));
        } else if let Some(n) = s.strip_prefix("new-account=") {
            self.form = Some(NewAccount {
                name: n.replace('_', " "),
                ..NewAccount::default()
            });
        } else if let Some(k) = s.strip_prefix("preset=").and_then(|k| k.parse().ok()) {
            self.form.get_or_insert_with(NewAccount::default);
            self.pick_preset(k);
        } else if s == "presets=open" {
            let f = self.form.get_or_insert_with(NewAccount::default).clone();
            let mut entries = vec![Entry::new("None")];
            entries.extend(presets().into_iter().map(|p| Entry::new(p.name)));
            let list = DropList::new(entries, false, false, Some(f.preset.map_or(0, |k| k + 1)));
            self.preset_open = Some((list, gpui::ScrollHandle::new()));
        }
    }
}

/// A control a held key presses only once (its key repeat is ignored).
fn held_once(a: &Action) -> bool {
    matches!(a, Action::Delete | Action::Copy(_))
}

/// What a field takes: at most so many characters, each one `allow` takes (a name at most
/// [`MAX_NAME`] characters, a balance 12 of its digits and separators).
fn limits(field: Field) -> (usize, fn(char) -> bool) {
    match field {
        Field::Balance => (12, |c| c.is_ascii_digit() || c == ','),
        _ => (MAX_NAME, |_| true),
    }
}

/// Typed text into a field: no control characters, within its [`limits`].
fn push_text(buf: &mut String, field: Field, text: &str) {
    let (max, allow) = limits(field);
    crate::field_clip::type_with(buf, text, max, allow);
}

/// The members with `account` added at the end, or taken out.
pub fn toggled(members: &[AccountId], account: &AccountId) -> Vec<AccountId> {
    if members.contains(account) {
        members.iter().filter(|m| *m != account).cloned().collect()
    } else {
        let mut v = members.to_vec();
        v.push(account.clone());
        v
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Registers the page's controls in drawing order (for the keyboard) and says which one has
/// the keyboard.
pub(crate) struct Ctl<'a> {
    page: &'a GroupPage,
    next: usize,
}

impl Ctl<'_> {
    pub(crate) fn take(&mut self, a: &Action) -> bool {
        self.page.controls.borrow_mut().push(a.clone());
        let focused = self.next == self.page.focus.get();
        self.next += 1;
        focused
    }
}

pub(crate) fn press(
    a: Action,
    cx: &mut Context<SettingsWindow>,
) -> impl Fn(&gpui::MouseDownEvent, &mut gpui::Window, &mut App) + 'static {
    cx.listener(
        move |v: &mut SettingsWindow, _: &gpui::MouseDownEvent, _, cx| {
            cx.stop_propagation();
            v.groups_action(a.clone(), cx)
        },
    )
}

/// A small bordered control.
fn button(
    id: String,
    label: &str,
    action: Option<Action>,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let focused = ctl.take(action.as_ref().unwrap_or(&Action::Nothing));
    let can = action.is_some();
    div()
        .id(SharedString::from(id))
        .flex_none()
        .whitespace_nowrap()
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(if focused {
            t.accent
        } else if can {
            t.control_edge
        } else {
            t.axis_line
        })
        .text_color(if can { t.text_main } else { t.text_dim })
        .when_some(action, |d, a| {
            d.cursor_pointer()
                .on_mouse_down(MouseButton::Left, press(a, cx))
        })
        .child(label.to_owned())
        .into_any_element()
}

/// A destructive action's button: `destructive` words and edge (design.md §6, Menus 6); an
/// armed one ("Press again to …") is bold too, so armed shows by weight, not color alone.
fn destructive_button(
    id: String,
    label: &str,
    action: Action,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let focused = ctl.take(&action);
    let armed = label.starts_with("Press again");
    div()
        .id(SharedString::from(id))
        .flex_none()
        .whitespace_nowrap()
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(if focused { t.accent } else { t.destructive })
        .text_color(t.destructive)
        .when(armed, |d| d.font_weight(gpui::FontWeight::BOLD))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, press(action, cx))
        .child(label.to_owned())
        .into_any_element()
}

/// A field's box: its text (a caret while typed), the placeholder dimmed while empty.
#[allow(clippy::too_many_arguments)]
fn field_box(
    id: String,
    text: &str,
    placeholder: &str,
    typing: bool,
    locked: bool,
    action: Action,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let focused = ctl.take(&action);
    let empty = text.is_empty() && !typing;
    let shown = if typing {
        format!("{text}\u{258f}")
    } else if empty {
        placeholder.to_owned()
    } else {
        text.to_owned()
    };
    div()
        .id(SharedString::from(id))
        .flex_none()
        .min_w(crate::zoom::ui(200.0))
        .px_2()
        .rounded_sm()
        .border_1()
        .when(locked, |d| d.border_dashed())
        .border_color(if typing || focused {
            t.accent
        } else {
            t.axis_line
        })
        .whitespace_nowrap()
        .text_color(if empty || locked {
            t.text_dim
        } else {
            t.text_main
        })
        .when(!locked, |d| {
            d.cursor_text()
                .on_mouse_down(MouseButton::Left, press(action, cx))
        })
        .child(shown)
        .into_any_element()
}

/// A kind chip (PAPER, SIM, LIVE): the badge's words in a box, never color alone.
pub(crate) fn chip(text: &'static str, t: &Theme) -> AnyElement {
    div()
        .flex_none()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(t.axis_line)
        .text_size(crate::zoom::ui(10.5))
        .text_color(t.text_dim)
        .child(text)
        .into_any_element()
}

pub(crate) fn small(text: impl Into<SharedString>, t: &Theme) -> gpui::Div {
    div()
        .text_size(crate::zoom::ui(11.0))
        .text_color(t.text_dim)
        .child(text.into())
}

/// The page.
/// `narrow`: the copy part's state lines drop their cause (the state word stays).
pub(crate) fn list(
    page: &GroupPage,
    t: &Theme,
    narrow: bool,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    page.controls.borrow_mut().clear();
    let mut ctl = Ctl { page, next: 0 };
    let Some(trading) = crate::trading::Trading::try_global(cx) else {
        return small("Trading is not running", t).into_any_element();
    };
    let accounts: Vec<crate::trading::AccountInfo> = trading.accounts();
    let (groups, live): (Vec<lines_trading::group::AccountGroup>, _) = trading
        .cache
        .try_read()
        .map(|c| {
            let groups = c.groups().to_vec();
            let live = crate::copy_view::live_rules(&c, &groups);
            (groups, live)
        })
        .unwrap_or_default();
    let chosen = page.chosen(&groups).cloned();
    let snap = trading.copier().snapshot();
    let pnl = cx
        .global::<crate::picker_view::AppSettings>()
        .settings
        .pnl_display;
    let typing = |f: Field| {
        page.typing
            .as_ref()
            .filter(|(x, _)| *x == f)
            .map(|(_, b)| b)
    };

    // The groups: name and member count; the one edited outlined.
    let mut side = div()
        .flex()
        .flex_col()
        .flex_none()
        .w(crate::zoom::ui(180.0))
        .gap_1();
    for (n, g) in groups.iter().enumerate() {
        let a = Action::Select(g.name.clone());
        let focused = ctl.take(&a);
        let on = chosen.as_ref().is_some_and(|c| c.name == g.name);
        side = side.child(
            div()
                .id(SharedString::from(format!("group-{n}")))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(if focused {
                    t.accent
                } else if on {
                    t.control_edge
                } else {
                    gpui::transparent_black()
                })
                .when(on, |d| d.bg(t.ghost_selected))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, press(a, cx))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(t.text_main)
                        .child(g.name.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_row()
                        .gap_1()
                        // A follower drifting, paused or not connected: a "!" (its words are
                        // on the follower's row).
                        .when(crate::copy_view::needs_attention(g, &snap), |d| {
                            d.child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(t.warn)
                                    .text_color(t.on_warn)
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .child("!"),
                            )
                        })
                        .child(
                            div()
                                .text_color(t.text_dim)
                                .child(g.members.len().to_string()),
                        ),
                ),
        );
    }
    side = side.child(match typing(Field::NewGroup) {
        Some(buf) => field_box(
            "group-new-name".into(),
            buf,
            "Group name",
            true,
            false,
            Action::NewGroup,
            &mut ctl,
            t,
            cx,
        ),
        None => button(
            "group-new".into(),
            "+ New group",
            Some(Action::NewGroup),
            &mut ctl,
            t,
            cx,
        ),
    });

    // The chosen group's editor.
    let mut editor = div().flex().flex_col().flex_1().min_w_0().gap_1();
    if let Some(g) = &chosen {
        let name = match typing(Field::Rename) {
            Some(buf) => field_box(
                "group-rename".into(),
                buf,
                "Group name",
                true,
                false,
                Action::Rename,
                &mut ctl,
                t,
                cx,
            ),
            None => div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(t.text_main)
                .child(g.name.clone())
                .into_any_element(),
        };
        editor = editor.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(crate::zoom::ui(80.0))
                        .flex_none()
                        .text_color(t.text_dim)
                        .child("Name"),
                )
                .child(name),
        );
        editor = editor.child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .pt_1()
                .text_size(crate::zoom::ui(11.0))
                .text_color(t.text_dim)
                .child(div().flex_1().child("ACCOUNT"))
                .child(div().flex_none().child("KIND")),
        );
        for (n, a) in member_rows(&accounts, &g.members).iter().enumerate() {
            let on = g.members.contains(&a.id);
            let act = Action::Toggle(a.id.clone());
            let focused = ctl.take(&act);
            editor = editor.child(
                div()
                    .id(SharedString::from(format!("member-{n}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(if focused {
                        t.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, press(act, cx))
                    .child(
                        div()
                            .flex_none()
                            .size(crate::zoom::ui(13.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_1()
                            .border_color(t.control_edge)
                            .rounded_sm()
                            .text_size(crate::zoom::ui(11.0))
                            .text_color(t.text_main)
                            .child(if on { "✓" } else { "" }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_color(if a.connected { t.text_main } else { t.text_dim })
                                    .child(a.name.clone()),
                            )
                            // Its words stay whole however narrow: the name clips first.
                            .when(!a.connected, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .whitespace_nowrap()
                                        .text_color(t.text_dim)
                                        .child(NOT_CONNECTED),
                                )
                            }),
                    )
                    .when_some(a.badge, |d, b| d.child(chip(b, t))),
            );
        }
        // Copying: a leader, how, and each follower's state and policy.
        let rules = |id: &AccountId| crate::copy_view::rules_of(&live, &accounts, id);
        let data = crate::copy_view::Data {
            g,
            accounts: &accounts,
            snap: &snap,
            rules: &rules,
            pnl,
            narrow,
        };
        editor = editor.child(
            div()
                .pt_2()
                .text_size(crate::zoom::ui(11.0))
                .text_color(t.text_dim)
                .child("COPYING"),
        );
        editor = editor.child(crate::copy_view::editor(page, &data, &mut ctl, t, cx));
    }
    // The new paper account: a button, or its form.
    match &page.form {
        None => {
            editor = editor.child(div().pt_1().flex().flex_row().child(button(
                "account-new".into(),
                "+ New paper account…",
                Some(Action::NewAccount),
                &mut ctl,
                t,
                cx,
            )))
        }
        Some(f) => {
            let row = |label: &'static str, el: AnyElement| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(crate::zoom::ui(110.0))
                            .flex_none()
                            .text_color(t.text_main)
                            .child(label),
                    )
                    .child(el)
            };
            let name_el = field_box(
                "account-name".into(),
                typing(Field::AccountName).unwrap_or(&f.name),
                "Account name",
                typing(Field::AccountName).is_some(),
                false,
                Action::Type(Field::AccountName),
                &mut ctl,
                t,
                cx,
            );
            let balance_el = field_box(
                "account-balance".into(),
                &format!("${}", typing(Field::Balance).unwrap_or(&f.balance)),
                "",
                typing(Field::Balance).is_some(),
                f.preset.is_some(),
                Action::Type(Field::Balance),
                &mut ctl,
                t,
                cx,
            );
            let all = presets();
            let label = f
                .preset
                .and_then(|k| all.get(k))
                .map_or_else(|| "None".to_owned(), |p| p.name.clone());
            let a = Action::Presets;
            let focused = ctl.take(&a);
            let trigger = crate::drop_view::trigger(
                ("account-preset", 0),
                label.clone(),
                focused,
                page.preset_open.is_some(),
                false,
                0,
                t,
            )
            .on_mouse_down(MouseButton::Left, press(a, cx));
            let current = f.preset.map_or(0, |k| k + 1);
            let open = page.preset_open.as_ref().map(|(l, scroll)| {
                let el = crate::drop_view::list(
                    "account-preset-list",
                    l,
                    &|k| k == current,
                    crate::layout_rec::POPUP,
                    t,
                    cx,
                    |v: &mut SettingsWindow, k, _, cx| v.groups_pick_preset(k, cx),
                );
                (el, scroll.clone(), crate::drop_view::cap(), t.panel)
            });
            let preset_el = crate::dropdown::dropdown_list(trigger, open)
                .lint_trigger(&label)
                .on_dismiss(Box::new(cx.listener(
                    |v: &mut SettingsWindow, _: &gpui::MouseDownEvent, _, cx| {
                        v.groups.preset_open = None;
                        cx.notify();
                    },
                )))
                .into_any_element();
            let mut form = div()
                .mt_2()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(t.axis_line)
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(t.text_main)
                        .child("New paper account"),
                )
                .child(row("Name", name_el))
                .child(row("Starting balance", balance_el))
                .child(row("Prop rules", preset_el));
            if f.preset.is_some() {
                form = form.child(
                    small(lines_trading::rules::APPROXIMATION, t).pl(crate::zoom::ui(118.0)),
                );
            }
            form = form.child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .pt_1()
                    .child(button(
                        "account-create".into(),
                        "Create",
                        Some(Action::Create),
                        &mut ctl,
                        t,
                        cx,
                    ))
                    .child(button(
                        "account-cancel".into(),
                        "Cancel",
                        Some(Action::Cancel),
                        &mut ctl,
                        t,
                        cx,
                    )),
            );
            editor = editor.child(form);
        }
    }
    if chosen.is_some() {
        editor = editor.child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .pt_2()
                .child(button(
                    "group-rename-btn".into(),
                    "Rename",
                    Some(Action::Rename),
                    &mut ctl,
                    t,
                    cx,
                ))
                .child(destructive_button(
                    "group-delete".into(),
                    if chosen.as_ref().is_some_and(|g| page.delete_asks(&g.name)) {
                        "Press again to delete"
                    } else {
                        "Delete group"
                    },
                    Action::Delete,
                    &mut ctl,
                    t,
                    cx,
                )),
        );
    }
    if let Some((text, refused)) = &page.msg {
        editor = editor.child(
            div()
                .pt_1()
                .flex()
                .flex_row()
                .gap_1()
                .text_size(crate::zoom::ui(11.0))
                .when(*refused, |d| {
                    d.child(div().flex_none().text_color(t.destructive).child("!"))
                })
                .child(
                    div()
                        .min_w_0()
                        .text_color(if *refused { t.text_main } else { t.text_dim })
                        .child(text.clone()),
                ),
        );
    }
    div()
        .flex()
        .flex_row()
        .gap_4()
        .mt_1()
        .child(side)
        .child(editor)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balances_parse_as_whole_dollars() {
        assert_eq!(parse_balance("50,000"), Some(50_000));
        assert_eq!(parse_balance(" $100 000 "), Some(100_000));
        assert_eq!(parse_balance(""), None);
        assert_eq!(parse_balance("1.5"), None);
        assert_eq!(parse_balance("-5"), None);
    }

    #[test]
    fn the_form_makes_one_command() {
        let mut f = NewAccount::default();
        assert!(f.command().is_err(), "a name is needed");
        f.name = "  Eval 2 ".into();
        assert_eq!(
            f.command(),
            Ok(TradeCommand::AddPaperAccount {
                name: "Eval 2".into(),
                starting_balance: DEFAULT_BALANCE,
                rules: None,
            })
        );
        // A preset decides the balance (its account size), whatever was typed.
        f.balance = "7".into();
        f.preset = Some(2);
        let p = presets()[2].clone();
        assert_eq!(
            f.command(),
            Ok(TradeCommand::AddPaperAccount {
                name: "Eval 2".into(),
                starting_balance: p.account_size,
                rules: Some(p),
            })
        );
        f.preset = None;
        f.balance = "x".into();
        assert!(f.command().is_err());
    }

    /// Every listed account is a row (paper and venues'); a member its venue doesn't list now
    /// is still one, dimmed with words, and so is one no venue lists this run (by id).
    #[test]
    fn members_not_connected_are_rows_with_words() {
        use crate::trading::{AccountInfo, NOT_LISTED};
        let mut venue = AccountInfo::paper(AccountId::new("v1"), "Venue 1".into(), None);
        venue.paper = false;
        venue.venue = Some(0);
        venue.badge = "SIM";
        let mut gone = venue.clone();
        gone.id = AccountId::new("v2");
        gone.name = "Venue 2".into();
        gone.read_only = Some(NOT_LISTED.into());
        let paper = AccountInfo::paper(AccountId::new("p"), "Paper".into(), None);
        let rows = member_rows(
            &[paper, venue, gone],
            &[
                AccountId::new("p"),
                AccountId::new("v2"),
                AccountId::new("saved"),
            ],
        );
        let labels: Vec<String> = rows.iter().map(MemberRow::label).collect();
        assert_eq!(
            labels,
            [
                "Paper",
                "Venue 1",
                "Venue 2 · not connected",
                "saved · not connected"
            ]
        );
        assert_eq!(rows[1].badge, Some("SIM"));
        assert_eq!(rows[3].badge, None, "kind unknown");
        assert!(rows[1].connected && !rows[2].connected && !rows[3].connected);
    }

    #[test]
    fn a_toggle_adds_at_the_end_or_takes_out() {
        let (a, b) = (AccountId::new("a"), AccountId::new("b"));
        assert_eq!(
            toggled(std::slice::from_ref(&a), &b),
            vec![a.clone(), b.clone()]
        );
        assert_eq!(toggled(&[a.clone(), b.clone()], &a), vec![b]);
    }

    /// Delete group asks again for the group it was armed on, and only for a while.
    #[test]
    fn delete_group_waits_for_a_second_press() {
        let mut p = GroupPage::default();
        assert!(!p.delete_asks("Evals"));
        p.delete_armed = Some(("Evals".into(), std::time::Instant::now()));
        assert!(p.delete_asks("Evals"));
        assert!(!p.delete_asks("Other"), "another group isn't armed");
        p.delete_armed = Some((
            "Evals".into(),
            std::time::Instant::now() - DELETE_CONFIRM - std::time::Duration::from_millis(1),
        ));
        assert!(!p.delete_asks("Evals"), "the window ran out");
    }

    /// Held Enter or Space never presses Delete group or a copy control again: the second
    /// press of Resume past a ceiling (or a pause's undo) is always a new press.
    #[test]
    fn held_keys_press_confirming_controls_once() {
        use crate::copy_view::CopyAction;
        assert!(held_once(&Action::Delete));
        assert!(held_once(&Action::Copy(CopyAction::Resume(
            AccountId::new("f")
        ))));
        assert!(held_once(&Action::Copy(CopyAction::PauseGroup(true))));
        assert!(!held_once(&Action::NewGroup));
    }

    #[test]
    fn typed_text_is_bounded() {
        let mut s = String::new();
        push_text(&mut s, Field::Balance, "1a2,3\n");
        assert_eq!(s, "12,3");
        let mut s = String::new();
        push_text(&mut s, Field::NewGroup, &"x".repeat(MAX_NAME + 5));
        assert_eq!(s.chars().count(), MAX_NAME);
    }
}
