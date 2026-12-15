//! The window footer (status line), in three zones (docs/design.md §3, §7):
//!
//! - **Safety** (left): what a trader must never miss, in a fixed order, never hidden or
//!   folded: PAPER, SIM or LIVE as a word (from every pane that trades on an account); trading
//!   on with how many DOMs, strategies and option triggers are armed (Stop all beside it while a
//!   strategy is); feeds that aren't live; recording, with its time and Stop; a pending restart
//!   to update; an update problem (its action, roll back, on its own); a notice that needs
//!   action. At narrow widths each item shortens its words ("ON 2", "! 1 stale"), never drops;
//!   the full words are in its tooltip.
//! - **Activity** (center): one line for background work (a data download, a data-folder
//!   copy), a static glyph and a percent, never a spinner (§2); else a passing confirmation
//!   ("Recording saved…"), quiet, until it expires.
//!
//! The footer is always one row: at an extreme width the safety items keep their order and
//! shorten to an ellipsis (full words in each tooltip), never wrap, so a notice coming or going
//! never moves a pane or a DOM row.
//! - **Links** (right): what the tab isn't showing and where to go ("1 open", "DOM hidden:
//!   show", "Layout: trading"). They fold into a ⋯ menu from the right as the window narrows,
//!   and a right click hides one (safety items can't be hidden).
//!
//! The words and the fit are pure ([`Safety::items`], [`fit`]) and tested at every width; the
//! window draws what [`fit`] decides.

/// One safety item, in its fixed place.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SafetyKind {
    Account,
    Trading,
    Feeds,
    Recording,
    Restart,
    /// An update problem (roll back): clickable on its own, never folded into a report.
    Update,
    Notice,
}

/// What the safety zone reports, gathered across every window and tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Safety {
    /// The most real account any DOM or chart trades on: "LIVE", "SIM" or "PAPER".
    pub account: Option<&'static str>,
    /// DOMs with trading enabled, hidden ones and other tabs' included.
    pub armed: usize,
    /// Strategy instances the core reports Armed (they may enter whatever a DOM's switch says).
    pub strategies: usize,
    /// Option triggers alive in the core (armed or working an exit).
    pub triggers: usize,
    /// The accounts of armed strategies and live triggers, as account words: they count as
    /// armed for the account word.
    pub armed_elsewhere: Vec<&'static str>,
    /// The (account, underlying) of each live trigger: a background tab's chain on one reads ON.
    pub trigger_keys: Vec<(lines_trading::AccountId, lines_core::ProductId)>,
    /// Feeds that aren't live: (symbol, state word: "reconnecting", "failed", …), each once.
    pub feeds: Vec<(String, &'static str)>,
    /// Recording: its elapsed time ("12:04").
    pub recording: Option<String>,
    /// An update is staged: "Restart to update" (the update's own words, for the tooltip).
    pub restart: Option<String>,
    /// An update problem that needs action (roll back): its words.
    pub update: Option<String>,
    /// A notice that needs action (a report, an update problem, an option trigger without its
    /// feed): its full text.
    pub notice: Option<String>,
}

/// An item's words: in full, shortened for a narrow window, and its tooltip.
#[derive(Clone, Debug, PartialEq)]
pub struct Item<K> {
    pub kind: K,
    pub full: String,
    pub short: String,
    pub tip: String,
    /// What it draws besides its words (a dot, a button's edges), in px at 100 %.
    pub extra: f32,
}

impl Safety {
    /// The items to show, in their fixed order.
    pub fn items(&self) -> Vec<Item<SafetyKind>> {
        let mut v = Vec::new();
        if let Some(a) = self.account {
            let tip = match a {
                "LIVE" => "A live account: orders are real",
                "SIM" => "A broker's simulated account",
                _ => "Paper trading: Lines simulates the fills",
            };
            v.push(Item {
                kind: SafetyKind::Account,
                full: a.to_owned(),
                short: a.to_owned(),
                tip: tip.to_owned(),
                // The badge's padding, and LIVE's border.
                extra: if a == "LIVE" { 10.0 } else { 8.0 },
            });
        }
        let total = self.armed + self.strategies + self.triggers;
        if total > 0 {
            let plural = |n: usize, one: &str, many: &str| {
                format!("{n} {}", if n == 1 { one } else { many })
            };
            let parts: Vec<String> = [
                (self.armed, "DOM", "DOMs"),
                (self.strategies, "strategy", "strategies"),
                (self.triggers, "trigger", "triggers"),
            ]
            .into_iter()
            .filter(|(n, ..)| *n > 0)
            .map(|(n, one, many)| plural(n, one, many))
            .collect();
            let what = parts.join(" · ");
            // Stop all, beside it while a strategy is armed: its words measured with it.
            let stop = self.strategies > 0;
            let (full, short) = if stop {
                (
                    format!("Trading on · {what} {}", STOP_ALL.0),
                    format!("ON {total} {}", STOP_ALL.1),
                )
            } else {
                (format!("Trading on · {what}"), format!("ON {total}"))
            };
            v.push(Item {
                kind: SafetyKind::Trading,
                full,
                short,
                tip: format!("Trading is on: {what} (every window and tab)"),
                // The Stop all button's edges and padding.
                extra: if stop { 22.0 } else { 0.0 },
            });
        }
        if let Some((sym, word)) = self.feeds.first() {
            let n = self.feeds.len();
            let full = if n == 1 {
                format!("! {sym} {word}")
            } else {
                format!("! {sym} {word} +{}", n - 1)
            };
            let tip = self
                .feeds
                .iter()
                .map(|(s, w)| format!("{s}: {w}"))
                .collect::<Vec<_>>()
                .join(" · ");
            v.push(Item {
                kind: SafetyKind::Feeds,
                full,
                short: format!("! {n} stale"),
                tip: format!("Not live: {tip}"),
                extra: 0.0,
            });
        }
        if let Some(t) = &self.recording {
            v.push(Item {
                kind: SafetyKind::Recording,
                // Its Stop button's words are measured with it ([`REC_STOP`]).
                full: format!("● REC {t} {}", REC_STOP.0).replace("  ", " "),
                short: format!("● REC {}", REC_STOP.1),
                tip: format!("Recording the live feeds ({t})"),
                // The Stop button's edges and padding.
                extra: 22.0,
            });
        }
        if let Some(version) = &self.restart {
            v.push(Item {
                kind: SafetyKind::Restart,
                full: "Restart to update".to_owned(),
                short: "Restart".to_owned(),
                tip: version.clone(),
                extra: 0.0,
            });
        }
        if let Some(u) = &self.update {
            v.push(Item {
                kind: SafetyKind::Update,
                full: format!("! {u}"),
                short: "! Update".to_owned(),
                tip: u.clone(),
                extra: 0.0,
            });
        }
        if let Some(n) = &self.notice {
            v.push(Item {
                kind: SafetyKind::Notice,
                full: format!("! {n}"),
                short: "! Notice".to_owned(),
                tip: n.clone(),
                extra: 0.0,
            });
        }
        v
    }
}

/// The recording item's Stop button: in full, and short.
pub const REC_STOP: (&str, &str) = ("Stop recording", "Stop");

/// The trading item's Stop all (strategies) button: in full, and short.
pub const STOP_ALL: (&str, &str) = ("Stop all", "Stop");

/// A link item. The order is the fold order's reverse: the last folds first.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LinkKind {
    /// "1 open": opens the Positions pane.
    Positions,
    /// "DOM hidden: show": shows the tab's hidden panes.
    Hidden,
    /// "1 popped out: re-attach".
    PoppedOut,
    /// "Crosshair sync": turns it off.
    CrosshairSync,
    /// An option trigger's quiet status (the loud one is a safety notice).
    Triggers,
    /// "Layout: trading": opens another layout (never reads as "trading is on").
    Layout,
    /// "Removed VWAP from ES charts · Undo", for a few seconds after a study's removal. Never
    /// hidden (not in [`LinkKind::ALL`]: the footer's menu doesn't list it).
    Undo,
}

impl LinkKind {
    pub const ALL: [LinkKind; 6] = [
        LinkKind::Positions,
        LinkKind::Hidden,
        LinkKind::PoppedOut,
        LinkKind::CrosshairSync,
        LinkKind::Triggers,
        LinkKind::Layout,
    ];

    /// Its name in the footer's menu (show or hide it).
    pub fn name(self) -> &'static str {
        match self {
            LinkKind::Positions => "Open positions",
            LinkKind::Hidden => "Hidden panes",
            LinkKind::PoppedOut => "Popped-out panes",
            LinkKind::CrosshairSync => "Crosshair sync",
            LinkKind::Triggers => "Option triggers",
            LinkKind::Layout => "Layout name",
            LinkKind::Undo => "Undo",
        }
    }

    /// Saved name (workspace `hidden_footer_links`).
    pub fn key(self) -> &'static str {
        match self {
            LinkKind::Positions => "positions",
            LinkKind::Hidden => "hidden",
            LinkKind::PoppedOut => "popped_out",
            LinkKind::CrosshairSync => "crosshair_sync",
            LinkKind::Triggers => "triggers",
            LinkKind::Layout => "layout",
            LinkKind::Undo => "undo",
        }
    }

    pub fn from_key(k: &str) -> Option<LinkKind> {
        LinkKind::ALL.into_iter().find(|l| l.key() == k)
    }
}

/// The layout's name as the footer says it: "Layout: trading", never the bare name.
pub fn layout_text(name: &str) -> String {
    format!("Layout: {name}")
}

/// Background work: in full ("↓ Download days 62%") and short ("↓ 62%").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activity {
    pub full: String,
    pub short: String,
    pub tip: String,
}

impl Activity {
    /// `what` at `done` of `total` (a static glyph and a whole percent, never over 100).
    pub fn progress(glyph: &str, what: &str, done: u64, total: u64) -> Activity {
        let pct = if total == 0 {
            0
        } else {
            (done.min(total) as u128 * 100 / total as u128) as u64
        };
        Activity {
            full: format!("{glyph} {what} {pct}%"),
            short: format!("{glyph} {pct}%"),
            tip: format!("{what}: {pct}% done"),
        }
    }
}

/// Space between items, and the zones' padding, at 100 % (`zoom::f` scales it).
pub const GAP: f32 = 12.0;
/// The ⋯ that holds folded links.
pub const MORE: &str = "⋯";

/// What a footer of a given width shows.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Fit {
    /// Safety items in their short words.
    pub short_safety: bool,
    /// The activity line: `None` hidden (no work, or no room), `Some(true)` in short words.
    pub activity: Option<bool>,
    /// How many links show, from the first; the rest are in the ⋯ menu.
    pub links: usize,
    /// The ⋯ menu shows (some links folded).
    pub more: bool,
    /// Even the short safety words don't fit beside the other zones (an extreme width): the
    /// safety items take the whole footer's one row, in order, with ⋯ last, each shortened to
    /// an ellipsis as needed (full words in its tooltip). The footer never takes a second row.
    pub squeezed: bool,
}

/// Fit the footer into `width` (logical px, at the zoom `measure` uses). Links fold first
/// (from the last), then the activity line shortens, then safety words shorten, then the
/// activity line goes; safety items never drop. `gap` is the space between items.
pub fn fit(
    width: f32,
    safety: &[Item<SafetyKind>],
    activity: Option<&Activity>,
    links: &[String],
    gap: f32,
    zoom: f32,
    measure: &dyn Fn(&str) -> f32,
) -> Fit {
    let zone = |ws: &mut dyn Iterator<Item = f32>| -> (f32, usize) {
        ws.fold((0.0, 0), |(w, n), x| (w + x, n + 1))
    };
    let span = |(w, n): (f32, usize)| {
        if n == 0 {
            0.0
        } else {
            w + gap * (n - 1) as f32
        }
    };
    let safety_w = |short: bool| {
        span(zone(&mut safety.iter().map(|i| {
            measure(if short { &i.short } else { &i.full }) + i.extra * zoom
        })))
    };
    let act_w = |short: Option<bool>| match (activity, short) {
        (Some(a), Some(s)) => measure(if s { &a.short } else { &a.full }),
        _ => 0.0,
    };
    let links_w = |k: usize| {
        let more = k < links.len();
        let shown = links[..k].iter().map(|l| measure(l));
        let (w, n) = zone(&mut shown.chain(more.then(|| measure(MORE))));
        span((w, n))
    };
    // The three zones are always laid out, so two gaps separate them, empty or not.
    let total = |short: bool, act: Option<bool>, k: usize| {
        safety_w(short) + act_w(act) + links_w(k) + 2.0 * gap
    };
    let act = activity.map(|_| false);
    let n = links.len();
    // Full words with as many links as fit.
    for k in (0..=n).rev() {
        if total(false, act, k) <= width {
            return Fit {
                short_safety: false,
                activity: act,
                links: k,
                more: k < n,
                squeezed: false,
            };
        }
    }
    // Then the activity line short, then the safety words short, then no activity line.
    let steps = [
        (false, activity.map(|_| true)),
        (true, activity.map(|_| true)),
        (true, None),
    ];
    // Every link is folded by now: they stay in ⋯, so a narrower window never shows more.
    for (short, act) in steps {
        if total(short, act, 0) <= width {
            return Fit {
                short_safety: short,
                activity: act,
                links: 0,
                more: n > 0,
                squeezed: false,
            };
        }
    }
    // Too narrow even for that: the safety items in short words take the one row, in order,
    // with ⋯ last to reach the links; each shortens to an ellipsis (its tooltip holds the
    // words). Nothing drops and the footer keeps its height.
    Fit {
        short_safety: true,
        activity: None,
        links: 0,
        more: n > 0,
        squeezed: true,
    }
}

/// Squeezed ([`Fit::squeezed`]): the most room each safety item but the account badge (drawn
/// whole) may keep, so every item stays on the row with its button: the row's room, less the
/// badge, the gaps and ⋯, shared out evenly. Never below 0.
pub fn squeezed_share(
    width: f32,
    safety: &[Item<SafetyKind>],
    more: bool,
    gap: f32,
    zoom: f32,
    measure: &dyn Fn(&str) -> f32,
) -> f32 {
    let account = |i: &&Item<SafetyKind>| i.kind == SafetyKind::Account;
    let k = safety.iter().filter(|i| !account(i)).count();
    if k == 0 {
        return 0.0;
    }
    let badge: f32 = safety
        .iter()
        .filter(account)
        .map(|i| measure(&i.short) + i.extra * zoom)
        .sum();
    let more_w = if more { measure(MORE) + gap } else { 0.0 };
    let gaps = gap * (safety.len() - 1) as f32;
    ((width - more_w - badge - gaps) / k as f32).max(0.0)
}

/// Where the update's word goes: (restart: "Restart to update", its tooltip the label; an
/// update problem that needs action, its own safety item; background news for the activity
/// line). `label` is
/// `update::status_label`'s (text, loud, link).
pub fn route_update(
    label: Option<(String, bool, Option<crate::commands::Command>)>,
) -> (Option<String>, Option<String>, Option<String>) {
    use crate::commands::Command;
    match label {
        None => (None, None, None),
        Some((text, _, Some(Command::RestartToUpdate))) => (Some(text), None, None),
        Some((text, true, _)) => (None, Some(text), None),
        // Held until positions close, or available: news, not an action.
        Some((text, false, _)) => (None, None, Some(text)),
    }
}

/// The most real of two account words: LIVE over SIM over PAPER.
pub fn more_real(a: &'static str, b: &'static str) -> &'static str {
    let rank = |w: &str| match w {
        "LIVE" => 2,
        "SIM" => 1,
        _ => 0,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// A feed's word when it isn't live: silent while its market is open ("stale"), or its
/// connection's state. An ended replay is not a problem (it says so in its panes).
pub fn feed_word(stale: bool, status: &lines_feed::store::FeedStatus) -> Option<&'static str> {
    if stale {
        return Some("stale");
    }
    crate::pane::status_word(status).filter(|w| *w != "ended")
}

/// The armed DOM count and the account word, from every pane that trades on an account
/// (`workspace::trading_panes`: each DOM's switch and whether it is armed, each chart's and
/// chain's account, a Positions pane's every account) and the accounts of armed strategies and
/// live triggers (`elsewhere`, armed). The word is the most real account among what is armed,
/// so an idle LIVE DOM beside an armed paper one never reads as live trading; with nothing
/// armed, the most real of all. A chart-only or chain-only workspace still has its word.
pub(crate) fn accounts(
    panes: &[(Option<lines_trading::AccountId>, bool)],
    elsewhere: &[&'static str],
    cx: &gpui::App,
) -> (usize, Option<&'static str>) {
    let trading = crate::trading::Trading::try_global(cx);
    // Read only when a pane trades a group (never waits: the cache busy, see below).
    let groups = panes
        .iter()
        .any(|(id, _)| {
            id.as_ref()
                .is_some_and(|id| id.0.starts_with(crate::trade_bar::GROUP_SWITCH))
        })
        .then(|| trading.and_then(|t| t.cache.try_read().map(|c| c.groups().to_vec())))
        .flatten();
    let mut switches: Vec<(Option<Option<&'static str>>, bool)> = panes
        .iter()
        .map(|(id, on)| {
            let badge = id.as_ref().map(|id| {
                // A group's word is its most real member's: it may hold venue accounts.
                if let Some(name) = id.0.strip_prefix(crate::trade_bar::GROUP_SWITCH) {
                    let members = groups.as_ref().and_then(|gs| {
                        gs.iter()
                            .find(|g| lines_trading::group::same_name(&g.name, name))
                            .map(|g| g.members.clone())
                    });
                    // One read of the list for every member (no copy per member).
                    let list = trading.map(|t| t.account_list());
                    let list = list
                        .as_ref()
                        .map(|l| l.read().unwrap_or_else(|e| e.into_inner()));
                    return group_switch_word(members.as_deref(), list.as_deref().map(|l| &l[..]));
                }
                trading.and_then(|t| t.account(id)).map(|a| a.badge)
            });
            (badge, *on)
        })
        .collect();
    let doms = switches.iter().filter(|d| d.1).count();
    switches.extend(elsewhere.iter().map(|w| (Some(Some(*w)), true)));
    (doms, armed_and_word(&switches).1)
}

/// A group switch's word from its members as the cache holds them (`None`: not known this
/// instant, the cache busy) and the account list: `None` then, read as LIVE
/// (`armed_and_word`), never shown as less real than it may be (a saved group may hold a
/// venue's member no venue runs for this run), so a busy frame never flips LIVE to PAPER.
fn group_switch_word(
    members: Option<&[lines_trading::AccountId]>,
    list: Option<&[crate::trading::AccountInfo]>,
) -> Option<&'static str> {
    let m = members?;
    Some(group_word(m.iter().map(|m| {
        list.and_then(|l| l.iter().find(|a| &a.id == m))
            .map(|a| a.badge)
    })))
}

/// A group's word: its most real member's badge (a member not listed now reads LIVE, never
/// simulated); PAPER for a group with no members.
pub fn group_word(badges: impl Iterator<Item = Option<&'static str>>) -> &'static str {
    badges
        .map(|b| b.unwrap_or("LIVE"))
        .reduce(more_real)
        .unwrap_or("PAPER")
}

/// [`accounts`] without the app: each DOM's account (`None`: none chosen; `Some(None)`: a
/// broker's account not listed yet; `Some(Some(badge))`) and whether it is armed.
pub fn armed_and_word(
    doms: &[(Option<Option<&'static str>>, bool)],
) -> (usize, Option<&'static str>) {
    let armed = doms.iter().filter(|d| d.1).count();
    let mut account = None;
    for (badge, on) in doms {
        if armed > 0 && !on {
            continue;
        }
        // As the DOM's own badge reads: no account is paper; a broker's account not listed
        // yet is LIVE until it says otherwise (never shown as simulated).
        let word = match badge {
            None => "PAPER",
            Some(b) => b.unwrap_or("LIVE"),
        };
        account = Some(account.map_or(word, |w| more_real(w, word)));
    }
    (armed, account)
}

/// A busy trading cache: the armed strategies and live triggers last counted stand (a busy
/// lock draws the last frame, never "nothing armed").
pub fn keep_armed(safety: &mut Safety, last: &Safety) {
    safety.strategies = last.strategies;
    safety.triggers = last.triggers;
    safety.armed_elsewhere = last.armed_elsewhere.clone();
    safety.trigger_keys = last.trigger_keys.clone();
}

/// Each feed's last word (`ChartStore::feed_id`, then its label and word, `None` when live).
pub type FeedWords = Vec<(u64, Option<(String, &'static str)>)>;

/// Gather the safety zone's accounts, armed DOMs and feeds (every window and tab, hidden
/// panes included), and the activity line's background work. Never waits on a feed: a store
/// busy this instant keeps its own last word from `prev` (the UI never blocks on a feed).
/// The rest (recording, restart, notices) comes from the workspace. Armed strategies and live
/// triggers come from a short try of the UI's trading cache: busy this instant, the last
/// gather's (`last`) stand ([`keep_armed`]), never zero.
pub(crate) fn gather(
    cx: &gpui::App,
    prev: &FeedWords,
    last: &Safety,
) -> (Safety, Option<Activity>, FeedWords) {
    let mut safety = Safety::default();
    let trading = crate::trading::Trading::try_global(cx);
    let cache = trading.map(|t| (t, t.cache.try_read()));
    if let Some((_, None)) = &cache {
        keep_armed(&mut safety, last);
    }
    if let Some((t, Some(st))) = cache {
        let accounts = t.accounts();
        let word = |id: &lines_trading::AccountId| {
            accounts
                .iter()
                .find(|a| &a.id == id)
                .map_or("LIVE", |a| a.badge)
        };
        for a in &accounts {
            let n = st.strategies_armed(&a.id);
            if n > 0 {
                safety.strategies += n;
                safety.armed_elsewhere.push(a.badge);
            }
        }
        for tr in st.triggers() {
            if tr.state == lines_trading::trigger::TriggerState::Ended {
                continue;
            }
            safety.triggers += 1;
            safety.armed_elsewhere.push(word(&tr.account));
            safety
                .trigger_keys
                .push((tr.account.clone(), tr.contract.product));
        }
    }
    let panes = crate::workspace::trading_panes(cx, None);
    (safety.armed, safety.account) = accounts(&panes, &safety.armed_elsewhere, cx);
    let mut words: FeedWords = Vec::new();
    for store in crate::feeds::Feeds::registry(cx).stores() {
        let id = store.feed_id();
        let stale = store.stale_for().is_some();
        let word = match store.try_read() {
            Some(d) => {
                let label = d
                    .contract_label()
                    .map(|l| l.as_str().to_owned())
                    .unwrap_or_else(|| d.product.symbol.to_owned());
                feed_word(stale, &d.status).map(|w| (label, w))
            }
            // Busy this instant: its last word stands (none if never seen).
            None => prev
                .iter()
                .find(|(p, _)| *p == id)
                .and_then(|(_, w)| w.clone()),
        };
        if let Some((label, w)) = &word
            && !safety.feeds.iter().any(|(l, _)| l == label)
        {
            safety.feeds.push((label.clone(), *w));
        }
        words.push((id, word));
    }
    safety.feeds.sort();
    // Background work: a day download, then a data-folder copy.
    let days = cx
        .try_global::<crate::download_view::DownloadWindowGlobal>()
        .and_then(|g| g.0)
        .and_then(|w| w.read(cx).ok().and_then(|v| v.days_progress()));
    let activity = match days {
        Some((done, total)) => Some(Activity::progress(
            "↓",
            "Download days",
            done as u64,
            total as u64,
        )),
        None => match crate::data_dir::facts().copy {
            Some((done, total, false)) => {
                Some(Activity::progress("⇢", "Copying data", done, total))
            }
            _ => None,
        },
    };
    (safety, activity, words)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tw(s: &str) -> f32 {
        s.chars().count() as f32 * 7.0
    }

    fn busy() -> Safety {
        Safety {
            account: Some("PAPER"),
            armed: 2,
            feeds: vec![("ESZ26".into(), "reconnecting")],
            recording: Some("12:04".into()),
            restart: Some("v0.4.0".into()),
            update: Some("This version failed to start twice: Roll back to v0.3.13".into()),
            notice: Some("Couldn't save the layout: disk full".into()),
            ..Default::default()
        }
    }

    fn links() -> Vec<String> {
        vec![
            "1 open".into(),
            "DOM hidden: show".into(),
            layout_text("trading"),
        ]
    }

    /// The safety items are present, in their fixed order, at every width: shortened, never
    /// dropped.
    #[test]
    fn safety_items_show_at_every_width_in_a_fixed_order() {
        let items = busy().items();
        let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
        let mut sorted = kinds.clone();
        sorted.sort();
        assert_eq!(kinds, sorted, "fixed order");
        assert_eq!(kinds.len(), 7);
        let a = Activity::progress("↓", "Download days", 62, 100);
        // From the widest single item (no width can show less) up.
        let widest = items
            .iter()
            .map(|i| tw(&i.short) + i.extra)
            .fold(0.0f32, f32::max);
        for zoom in [1.0f32, 1.5] {
            let z = |s: &str| tw(s) * zoom;
            for w in (widest * zoom).ceil() as usize..=2400 {
                let w = w as f32;
                let f = fit(w, &items, Some(&a), &links(), GAP * zoom, zoom, &z);
                if !f.squeezed {
                    // One row: everything shown fits; nothing overlaps.
                    let used = width_scaled(&f, &items, Some(&a), &links(), zoom);
                    assert!(used <= w, "{w} at {zoom}: {f:?} needs {used}");
                } else {
                    // Squeezed: the safety items alone, short, in the one row (each ellipsized
                    // as needed), ⋯ last; nothing else shows.
                    assert!(
                        f.short_safety && f.activity.is_none() && f.links == 0 && f.more,
                        "{f:?}"
                    );
                }
            }
        }
    }

    fn width_scaled(
        f: &Fit,
        s: &[Item<SafetyKind>],
        a: Option<&Activity>,
        l: &[String],
        zoom: f32,
    ) -> f32 {
        let tw = |x: &str| tw(x) * zoom;
        let gap = GAP * zoom;
        let zone = |ws: Vec<f32>| -> f32 {
            ws.iter().sum::<f32>() + gap * ws.len().saturating_sub(1) as f32
        };
        let safety = zone(
            s.iter()
                .map(|i| tw(if f.short_safety { &i.short } else { &i.full }) + i.extra * zoom)
                .collect(),
        );
        let act = match (a, f.activity) {
            (Some(a), Some(short)) => tw(if short { &a.short } else { &a.full }),
            _ => 0.0,
        };
        let mut links: Vec<f32> = l[..f.links].iter().map(|x| tw(x)).collect();
        if f.more {
            links.push(tw(MORE));
        }
        safety + act + zone(links) + 2.0 * gap
    }

    /// Squeezing happens only past every other step, and only when the short words really
    /// don't fit: a width that holds them never squeezes.
    #[test]
    fn squeezed_only_when_short_words_dont_fit() {
        let items = busy().items();
        let short_w: f32 = items.iter().map(|i| tw(&i.short) + i.extra).sum::<f32>()
            + GAP * (items.len() - 1) as f32;
        let roomy = fit(
            short_w + 3.0 * GAP + tw(MORE),
            &items,
            None,
            &links(),
            GAP,
            1.0,
            &tw,
        );
        assert!(!roomy.squeezed && roomy.short_safety, "{roomy:?}");
        let tight = fit(short_w / 2.0, &items, None, &links(), GAP, 1.0, &tw);
        assert!(tight.squeezed && tight.more, "{tight:?}");
    }

    /// Squeezed, the items' shares plus the badge, the gaps and ⋯ never pass the row, so none
    /// is pushed out of sight, even in a popped-out DOM at its narrowest.
    #[test]
    fn squeezed_items_share_the_row() {
        let items = busy().items();
        for width in [60.0, 109.0, 141.0, 184.0, 300.0] {
            let share = squeezed_share(width, &items, true, GAP, 1.0, &tw);
            let badge: f32 = items
                .iter()
                .filter(|i| i.kind == SafetyKind::Account)
                .map(|i| tw(&i.short) + i.extra)
                .sum();
            let others = items.len() - 1;
            let used = badge + share * others as f32 + GAP * others as f32 + tw(MORE) + GAP;
            assert!(
                share >= 0.0 && (share == 0.0 || used <= width + 0.01),
                "{width}: {used}"
            );
        }
        assert_eq!(squeezed_share(10.0, &items, true, GAP, 1.0, &tw), 0.0);
    }

    /// Strategies and triggers count as trading on, with Stop all beside it while a strategy
    /// is armed; DOMs alone read as before.
    #[test]
    fn trading_on_counts_strategies_and_triggers() {
        let s = Safety {
            armed: 1,
            strategies: 2,
            triggers: 1,
            ..Default::default()
        };
        let t = &s.items()[0];
        assert_eq!(t.kind, SafetyKind::Trading);
        assert_eq!(
            t.full,
            "Trading on · 1 DOM · 2 strategies · 1 trigger Stop all"
        );
        assert_eq!(t.short, "ON 4 Stop");
        assert!(t.extra > 0.0, "the button's edges are measured");
        let only = Safety {
            triggers: 2,
            ..Default::default()
        };
        let t = &only.items()[0];
        assert_eq!(
            (t.full.as_str(), t.short.as_str()),
            ("Trading on · 2 triggers", "ON 2")
        );
        assert_eq!(t.extra, 0.0, "no Stop all without a strategy");
    }

    /// A busy trading cache keeps last second's armed strategies and triggers (and the accounts
    /// they put in the word): the safety zone never flickers to "nothing armed".
    #[test]
    fn a_busy_cache_keeps_the_armed_counts() {
        let last = Safety {
            strategies: 1,
            triggers: 2,
            armed_elsewhere: vec!["LIVE", "PAPER", "PAPER"],
            trigger_keys: vec![(
                lines_trading::AccountId("a".into()),
                lines_core::ProductId(1),
            )],
            ..Default::default()
        };
        let mut now = Safety::default();
        keep_armed(&mut now, &last);
        assert_eq!(now.strategies, 1);
        assert_eq!(now.triggers, 2);
        assert_eq!(now.armed_elsewhere, last.armed_elsewhere);
        assert_eq!(now.trigger_keys, last.trigger_keys);
        assert_eq!(now.items()[0].kind, SafetyKind::Trading);
    }

    /// An update problem is its own item, after the restart and before the reports, so a
    /// report's click never hides its roll back.
    #[test]
    fn an_update_problem_is_its_own_item() {
        let kinds: Vec<_> = busy().items().iter().map(|i| i.kind).collect();
        let u = kinds.iter().position(|k| *k == SafetyKind::Update).unwrap();
        let n = kinds.iter().position(|k| *k == SafetyKind::Notice).unwrap();
        assert!(u < n);
    }

    /// The update's word: a staged update is "Restart to update" with its label as the tip; a
    /// problem (loud) is a notice; held or available is background news.
    #[test]
    fn update_words_go_where_they_belong() {
        use crate::commands::Command;
        let ready = "Update ready: v0.4.0 · Restart to update".to_owned();
        let (restart, notice, news) =
            route_update(Some((ready.clone(), false, Some(Command::RestartToUpdate))));
        assert_eq!(
            (restart.as_deref(), notice, news),
            (Some(ready.as_str()), None, None)
        );
        let s = Safety {
            restart,
            ..Default::default()
        };
        let item = &s.items()[0];
        assert_eq!(
            (item.full.as_str(), item.tip.as_str()),
            ("Restart to update", ready.as_str())
        );
        let roll = "This version failed to start twice: Roll back to v0.3.13".to_owned();
        assert_eq!(
            route_update(Some((roll.clone(), true, Some(Command::RollBackUpdate)))),
            (None, Some(roll), None)
        );
        let held = "Update ready: v0.4.0 · Waits: 1 open position".to_owned();
        assert_eq!(
            route_update(Some((held.clone(), false, None))),
            (None, None, Some(held))
        );
        assert_eq!(route_update(None), (None, None, None));
    }

    /// The safety words shorten only after every link folded and the activity shortened.
    #[test]
    fn links_fold_first_then_activity_then_safety_words() {
        let items = busy().items();
        let a = Activity::progress("↓", "Download days", 62, 100);
        let l = links();
        let mut last = fit(2400.0, &items, Some(&a), &l, GAP, 1.0, &tw);
        assert_eq!(
            (last.links, last.more, last.short_safety),
            (3, false, false)
        );
        assert_eq!(last.activity, Some(false));
        for w in (100..2400).rev().step_by(4) {
            let f = fit(w as f32, &items, Some(&a), &l, GAP, 1.0, &tw);
            // Monotone: narrower never shows more.
            assert!(
                f.links <= last.links || f.short_safety != last.short_safety,
                "{w}"
            );
            if f.short_safety {
                assert_eq!(f.links, 0, "{w}: links fold before safety words shorten");
                assert_ne!(f.activity, Some(false), "{w}");
            }
            if f.links < l.len() {
                assert!(f.more, "{w}: folded links are in ⋯");
            }
            last = f;
        }
        // The narrow mock (~480 px): short safety words and ⋯.
        let f = fit(480.0, &items, Some(&a), &l, GAP, 1.0, &tw);
        assert!(f.short_safety && f.more && f.links == 0, "{f:?}");
    }

    #[test]
    fn short_words_and_tooltips() {
        let items = busy().items();
        let t = items
            .iter()
            .find(|i| i.kind == SafetyKind::Trading)
            .unwrap();
        assert_eq!(
            (t.full.as_str(), t.short.as_str()),
            ("Trading on · 2 DOMs", "ON 2")
        );
        assert!(t.tip.contains("every window and tab"));
        let f = items.iter().find(|i| i.kind == SafetyKind::Feeds).unwrap();
        assert_eq!(
            (f.full.as_str(), f.short.as_str()),
            ("! ESZ26 reconnecting", "! 1 stale")
        );
        let one = Safety {
            armed: 1,
            ..Default::default()
        };
        assert_eq!(one.items()[0].full, "Trading on · 1 DOM");
        let rec = items
            .iter()
            .find(|i| i.kind == SafetyKind::Recording)
            .unwrap();
        assert_eq!(rec.full, "● REC 12:04 Stop recording");
        assert_eq!(rec.short, "● REC Stop");
        // Nothing to report: no items (no account, no armed DOM, every feed live).
        assert!(Safety::default().items().is_empty());
        assert_eq!(layout_text("trading"), "Layout: trading");
    }

    #[test]
    fn progress_is_a_whole_percent_never_over_100() {
        let a = Activity::progress("↓", "Download days", 2, 3);
        assert_eq!(
            (a.full.as_str(), a.short.as_str()),
            ("↓ Download days 66%", "↓ 66%")
        );
        assert_eq!(Activity::progress("↓", "x", 5, 3).short, "↓ 100%");
        assert_eq!(Activity::progress("↓", "x", 0, 0).short, "↓ 0%");
    }

    #[test]
    fn the_most_real_account_and_feed_words() {
        assert_eq!(more_real("PAPER", "LIVE"), "LIVE");
        assert_eq!(more_real("LIVE", "SIM"), "LIVE");
        assert_eq!(more_real("PAPER", "SIM"), "SIM");
        assert_eq!(more_real("PAPER", "PAPER"), "PAPER");
        // A group reads as its most real member (it may span paper and venues).
        assert_eq!(group_word([Some("PAPER"), Some("SIM")].into_iter()), "SIM");
        assert_eq!(group_word([Some("PAPER"), None].into_iter()), "LIVE");
        assert_eq!(group_word([Some("PAPER")].into_iter()), "PAPER");
        assert_eq!(group_word(std::iter::empty()), "PAPER");
        use lines_feed::store::FeedStatus as S;
        assert_eq!(feed_word(false, &S::Live), None);
        assert_eq!(feed_word(true, &S::Live), Some("stale"));
        assert_eq!(
            feed_word(false, &S::ReplayFinished),
            None,
            "an ended replay is fine"
        );
        assert_eq!(feed_word(false, &S::Connecting), Some("connecting"));
        assert_eq!(feed_word(false, &S::Stopped), Some("stopped"));
    }

    /// A group switch read while the cache is busy (its members unknown) is never PAPER: it
    /// reads LIVE until its members are read again, so a group holding a venue's member no
    /// venue runs for never flips LIVE, PAPER, LIVE on a busy frame.
    #[test]
    fn a_busy_groups_word_is_never_paper() {
        use lines_trading::AccountId;
        let paper =
            crate::trading::AccountInfo::paper(AccountId::new("paper"), "Paper".into(), None);
        let list = [paper];
        let members = [AccountId::new("paper"), AccountId::new("offline-venue")];
        assert_eq!(group_switch_word(Some(&members), Some(&list)), Some("LIVE"));
        assert_eq!(
            group_switch_word(Some(&members[..1]), Some(&list)),
            Some("PAPER")
        );
        // Busy: unknown, whether or not a venue runs.
        assert_eq!(group_switch_word(None, Some(&list)), None);
        assert_eq!(
            armed_and_word(&[(Some(group_switch_word(None, Some(&list))), true)]),
            (1, Some("LIVE"))
        );
    }

    /// The account word: from the armed DOMs when any is armed (an idle LIVE DOM never makes an
    /// armed paper one read live, and an idle PAPER one never hides an armed LIVE one); a
    /// broker account not listed yet is LIVE; no DOM, no word.
    #[test]
    fn the_account_word_follows_the_armed_doms() {
        let (paper, live, sim) = (Some(Some("PAPER")), Some(Some("LIVE")), Some(Some("SIM")));
        assert_eq!(
            armed_and_word(&[(live, false), (paper, true)]),
            (1, Some("PAPER"))
        );
        assert_eq!(
            armed_and_word(&[(paper, false), (live, true)]),
            (1, Some("LIVE"))
        );
        assert_eq!(
            armed_and_word(&[(paper, false), (live, false)]),
            (0, Some("LIVE"))
        );
        assert_eq!(
            armed_and_word(&[(sim, true), (paper, true)]),
            (2, Some("SIM"))
        );
        assert_eq!(
            armed_and_word(&[(Some(None), true)]),
            (1, Some("LIVE")),
            "unlisted"
        );
        assert_eq!(
            armed_and_word(&[(None, false)]),
            (0, Some("PAPER")),
            "no account"
        );
        assert_eq!(armed_and_word(&[]), (0, None));
    }

    #[test]
    fn link_keys_round_trip() {
        for l in LinkKind::ALL {
            assert_eq!(LinkKind::from_key(l.key()), Some(l));
        }
        assert_eq!(LinkKind::from_key("nope"), None);
    }
}
