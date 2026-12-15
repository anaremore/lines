//! Settings › Groups' copy part (roadmap 14, `docs/briefs/copier.md` B8; the approved mock).
//!
//! A group becomes a copy group when it has a **Leader** (a member; "None": group orders
//! only). Under it: **Copy** (Fills or Working orders), "Pause copying" / "Resume copying" for
//! the whole group, then one block per follower:
//!
//! - its kind and name; its state (a glyph and words, never color alone: ● Copying · 1:2,
//!   ! near the ceiling, ⏸ Paused: why, ○ Not connected), the drift (exact, signed, in the
//!   follower's contracts; "unknown" while a position isn't known, never 0) and the newest
//!   failure's cause; at narrow widths the cause goes before the state word;
//! - **Match leader** (dimmed with a dashed edge while there is nothing it could do: no drift,
//!   not whole, unknown, copies still working) and **Resume…** for a consistency-ceiling pause:
//!   two presses, the first asking with today's figure (P&L shown only when the P&L display
//!   is on; its percentage otherwise);
//! - its controls: Ratio, Map (several products), Ceiling (%, of what, what reaching it does),
//!   Tiers, and Pause or Resume for that follower alone. A ceiling needs the account's profit
//!   target and tiers its trailing drawdown: otherwise their rows are dimmed and say why.
//!
//! Every change is one `Command::SetCopy` with the group's settings whole, sent as a person's;
//! Resume past a ceiling and Match leader are requests to the copier's thread
//! (`crate::copier_host`). Model functions here are pure and tested; drawing is at the end.

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    Styled, div, prelude::FluentBuilder,
};
use lines_core::ContractKey;
#[cfg(test)]
use lines_trading::Money;
use lines_trading::copier::drift::Drift;
use lines_trading::group::{
    AccountGroup, Ceiling, CeilingBase, ContractMap, CopyMode, CopySettings, FollowerPolicy,
    MemberSize, OnReach, Tier,
};
use lines_trading::{AccountId, RulePreset};

use crate::copier_host::FollowerView;
use crate::drop_list::Entry;
use crate::groups_view::{Action, Ctl, chip, press, small};
use crate::pnl::PnlDisplay;
use crate::settings_view::SettingsWindow;
use crate::theme::Theme;

/// A list the copy part opens (one at a time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyList {
    Leader,
    Ratio(AccountId),
    Map(AccountId),
    Ceiling(AccountId),
    CeilingOf(AccountId),
    CeilingOn(AccountId),
    Tiers(AccountId),
}

/// A press in the copy part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyAction {
    Open(CopyList),
    Mode(CopyMode),
    /// Pause (`true`) or resume the whole group.
    PauseGroup(bool),
    /// Pause (`true`) or resume one follower.
    PauseFollower(AccountId, bool),
    /// "Resume…" past a consistency ceiling (two presses).
    Resume(AccountId),
    /// "Match leader" on the leader's contract.
    Match(AccountId, ContractKey),
}

/// The copy ratios offered (follower : leader); any other is typed ("Custom…", `N:D`).
pub(crate) const RATIOS: [MemberSize; 5] = [
    MemberSize { num: 1, den: 1 },
    MemberSize { num: 1, den: 2 },
    MemberSize { num: 1, den: 5 },
    MemberSize { num: 1, den: 10 },
    MemberSize { num: 2, den: 1 },
];

/// Consistency ceilings offered (whole percent); any other 1–100 is typed.
pub(crate) const CEILINGS: [u8; 8] = [10, 15, 20, 25, 28, 30, 40, 50];

/// Leader products offered for a map, each to its micro (when the catalog has both).
const MAP_FROM: [&str; 9] = ["ES", "NQ", "YM", "RTY", "GC", "CL", "SI", "HG", "6E"];

/// A ratio as the rows write it: `1:2` (half the leader's size).
pub(crate) fn ratio_text(s: MemberSize) -> String {
    format!("{}:{}", s.num, s.den)
}

/// A typed ratio: `N:D` or `N/D`, both whole and above zero.
pub(crate) fn parse_ratio(s: &str) -> Result<MemberSize, String> {
    let bad = || {
        format!(
            "A ratio is N:D, both whole numbers above 0 (not {:?})",
            s.trim()
        )
    };
    let (n, d) = s.trim().split_once([':', '/']).ok_or_else(bad)?;
    let num: u32 = n.trim().parse().map_err(|_| bad())?;
    let den: u32 = d.trim().parse().map_err(|_| bad())?;
    if num == 0 || den == 0 {
        return Err(bad());
    }
    Ok(MemberSize { num, den })
}

/// The maps offered: each leader product to its micro, where the mapping is allowed.
pub(crate) fn map_pairs() -> Vec<(String, String)> {
    MAP_FROM
        .iter()
        .filter_map(|sym| {
            let p = lines_feed::catalog::by_symbol(sym)?;
            let micro = lines_feed::catalog::get(p.micro?.micro)?;
            let pair = (p.symbol.to_owned(), micro.symbol.to_owned());
            ContractMap([pair.clone()].into()).check().ok()?;
            Some(pair)
        })
        .collect()
}

/// A follower's map as its control says it.
pub(crate) fn map_text(m: Option<&ContractMap>) -> String {
    match m.map(|m| &m.0).filter(|m| !m.is_empty()) {
        None => "Same product".into(),
        Some(m) if m.len() == 1 => {
            let (f, t) = m.iter().next().expect("one");
            format!("{f} → {t}")
        }
        Some(m) => format!("{} maps", m.len()),
    }
}

/// A typed percentage: a whole number 1–100 (a `%` is ignored).
pub(crate) fn parse_pct(s: &str) -> Result<u8, String> {
    let t = s.trim().trim_end_matches('%').trim();
    match t.parse::<u8>() {
        Ok(p) if (1..=100).contains(&p) => Ok(p),
        _ => Err(format!(
            "A ceiling is a whole percent, 1 to 100 (not {:?})",
            s.trim()
        )),
    }
}

/// Tiers as their control says them: "Off", "75 · 50 · 25 %" for the defaults, else each
/// tier's cushion and size ("80 % 1:1 · 40 % 1:3").
pub(crate) fn tiers_text(t: &[Tier]) -> String {
    if t.is_empty() {
        return "Off".into();
    }
    if t == Tier::defaults().as_slice() {
        return "75 · 50 · 25 %".into();
    }
    t.iter()
        .map(|x| format!("{} % {}", x.min_cushion_pct, ratio_text(x.factor)))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Typed tiers: `PCT:N/D` (or `PCT N:D`), separated by commas; cushions 0–100, sizes above 0.
pub(crate) fn parse_tiers(s: &str) -> Result<Vec<Tier>, String> {
    let bad = |p: &str| {
        format!(
            "A tier is CUSHION%:N/D, like 75:1/1, 50:1/2 (not {:?})",
            p.trim()
        )
    };
    let mut out = Vec::new();
    for part in s.split(',').filter(|p| !p.trim().is_empty()) {
        let p = part.trim();
        let (pct, size) = p.split_once([' ', ':']).ok_or_else(|| bad(p))?;
        let pct: u8 = pct
            .trim()
            .trim_end_matches('%')
            .parse()
            .map_err(|_| bad(p))?;
        if pct > 100 {
            return Err(bad(p));
        }
        let factor = parse_ratio(size).map_err(|_| bad(p))?;
        out.push(Tier {
            min_cushion_pct: pct,
            factor,
        });
    }
    if out.is_empty() {
        return Err(bad(s));
    }
    Ok(out)
}

/// A drift as the row writes it: `0`, `+2 ES`, `−1 NQ` (a true minus), `10/3 MES not whole`,
/// `unknown` (never 0 while a position isn't known).
pub(crate) fn drift_text(d: &Drift, symbol: &str) -> String {
    match d {
        Drift::Exact(0) => "0".into(),
        Drift::Exact(x) if *x > 0 => format!("+{x} {symbol}"),
        Drift::Exact(x) => format!("\u{2212}{} {symbol}", x.unsigned_abs()),
        Drift::NonWhole { num, den } => {
            let sign = if (*num < 0) != (*den < 0) {
                "\u{2212}"
            } else {
                ""
            };
            format!(
                "{sign}{}/{} {symbol} not whole",
                num.unsigned_abs(),
                den.unsigned_abs()
            )
        }
        Drift::Unknown => "unknown".into(),
    }
}

/// How a follower's state reads: a glyph, its word(s), the cause (dropped first when narrow),
/// and its tone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StateLine {
    pub glyph: &'static str,
    pub word: String,
    pub cause: Option<String>,
    pub tone: Tone,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Normal,
    Warn,
    Dim,
}

/// A follower's state line from its row in the copier's snapshot (`None`: not seen yet).
pub(crate) fn state_line(v: Option<&FollowerView>) -> StateLine {
    let Some(v) = v else {
        return StateLine {
            glyph: "○",
            word: "Starting".into(),
            cause: None,
            tone: Tone::Dim,
        };
    };
    if !v.connected {
        return StateLine {
            glyph: "○",
            word: "Not connected".into(),
            cause: Some("drift unknown until it connects".into()),
            tone: Tone::Dim,
        };
    }
    if let Some(p) = &v.status.paused {
        let why = p.strip_prefix("Paused: ").unwrap_or(p);
        let cause = if v.ceiling_paused() {
            Some(format!("{why} · exits still follow"))
        } else {
            Some(why.to_owned())
        };
        return StateLine {
            glyph: "⏸",
            word: "Paused".into(),
            cause,
            tone: Tone::Warn,
        };
    }
    let size = v
        .status
        .size
        .map_or_else(String::new, |s| format!(" · {}", ratio_text(s)));
    if let Some(w) = &v.status.warning {
        return StateLine {
            glyph: "!",
            word: format!("Copying{size}"),
            cause: Some(w.clone()),
            tone: Tone::Warn,
        };
    }
    StateLine {
        glyph: "●",
        word: format!("Copying{size}"),
        cause: v.status.last_failure.clone(),
        tone: Tone::Normal,
    }
}

impl FollowerView {
    /// Paused by its consistency ceiling (what "Resume…" lifts).
    pub(crate) fn ceiling_paused(&self) -> bool {
        self.status
            .paused
            .as_deref()
            .is_some_and(|p| p.starts_with("Paused: consistency ceiling"))
    }
}

/// What Match leader would act on now, or why it can't (its dimmed state's tooltip).
pub(crate) fn match_target(v: Option<&FollowerView>) -> Result<ContractKey, &'static str> {
    let v = v.ok_or("the copier hasn't seen this account yet")?;
    if !v.connected {
        return Err("drift unknown: not connected");
    }
    let mut unknown = false;
    let mut non_whole = false;
    let mut busy = false;
    for d in &v.drift {
        match d.view.drift {
            Drift::Exact(0) => {}
            Drift::Exact(_) if d.busy => busy = true,
            Drift::Exact(_) => return Ok(d.leader),
            Drift::NonWhole { .. } => non_whole = true,
            Drift::Unknown => unknown = true,
        }
    }
    Err(if busy {
        "copies are still working"
    } else if unknown {
        "drift unknown"
    } else if non_whole {
        "the leader's position can't be mirrored exactly at this size"
    } else {
        "no drift: it matches the leader"
    })
}

/// A whole number with a true minus when negative (`docs/design.md`: never a hyphen).
fn signed(v: i128) -> String {
    if v < 0 {
        format!("\u{2212}{}", v.unsigned_abs())
    } else {
        v.to_string()
    }
}

/// The Resume confirm's question, with today's figure: money only while the P&L display shows
/// it, the percentage of the ceiling's base otherwise.
pub(crate) fn resume_question(name: &str, v: &FollowerView, pnl: PnlDisplay) -> String {
    let pct = v
        .ceiling_pct
        .map(|p| format!("{} % of its ceiling's base", signed(p)));
    let money = v.today.filter(|_| pnl.money()).map(|m| {
        let mut s = String::new();
        let _ = crate::pnl::write_money(&mut s, m);
        s
    });
    let figure = match (money, pct) {
        (Some(m), Some(p)) => format!("Today {m} ({p})"),
        (Some(m), None) => format!("Today {m}"),
        (None, Some(p)) => format!("Today {p}"),
        (None, None) => "Today's figure isn't known".into(),
    };
    format!("{figure}. Press again to resume copying to {name} for the rest of today")
}

// ---- lists --------------------------------------------------------------------------------

/// A list's rows, whether it is a multi-select and has "Custom…", and the row in force.
pub(crate) fn entries(
    which: &CopyList,
    g: &AccountGroup,
    name: &dyn Fn(&AccountId) -> String,
    rules: &dyn Fn(&AccountId) -> Option<RulePreset>,
) -> (Vec<Entry>, bool, bool, Option<usize>) {
    match which {
        CopyList::Leader => {
            let mut e = vec![Entry::new("None — group orders only")];
            e.extend(g.members.iter().map(|m| Entry::new(name(m))));
            let cur = g
                .copy_leader()
                .and_then(|l| g.members.iter().position(|m| m == l))
                .map_or(0, |k| k + 1);
            (e, false, false, Some(cur))
        }
        CopyList::Ratio(f) => {
            let e = RATIOS.iter().map(|r| Entry::new(ratio_text(*r))).collect();
            let s = g.size_of(f);
            let cur = RATIOS.iter().position(|r| *r == s).unwrap_or(RATIOS.len());
            (e, false, true, Some(cur))
        }
        CopyList::Map(_) => {
            let e = map_pairs()
                .into_iter()
                .map(|(a, b)| Entry::new(format!("{a} → {b}")))
                .collect();
            (e, true, false, None)
        }
        CopyList::Ceiling(f) => {
            let no_target = !rules(f)
                .and_then(|r| r.profit_target)
                .is_some_and(|t| t > 0);
            let mut e = vec![Entry::new("Off")];
            e.extend(CEILINGS.iter().map(|p| {
                let mut x = Entry::new(format!("{p} %"));
                if no_target {
                    x.unavailable = Some("no profit target");
                }
                x
            }));
            let cur = match ceiling_of(g, f) {
                None => 0,
                Some(c) => CEILINGS
                    .iter()
                    .position(|p| *p == c.pct)
                    .map_or(CEILINGS.len() + 1, |k| k + 1),
            };
            (e, false, !no_target, Some(cur))
        }
        CopyList::CeilingOf(f) => {
            let e = vec![
                Entry::new("of the profit target"),
                Entry::new("of total profit"),
            ];
            let cur = ceiling_of(g, f).map(|c| usize::from(c.of == CeilingBase::TotalProfit));
            (e, false, false, cur)
        }
        CopyList::CeilingOn(f) => {
            let e = vec![Entry::new("Pause"), Entry::new("Pause & flatten")];
            let cur = ceiling_of(g, f).map(|c| usize::from(c.on_reach == OnReach::PauseAndFlatten));
            (e, false, false, cur)
        }
        CopyList::Tiers(f) => {
            let no_dd = !rules(f)
                .and_then(|r| r.trailing_drawdown)
                .is_some_and(|d| d.amount > 0);
            let mut on = Entry::new(tiers_text(&Tier::defaults()));
            if no_dd {
                on.unavailable = Some("no trailing drawdown");
            }
            let e = vec![Entry::new("Off"), on];
            let t = tiers_of(g, f);
            let cur = if t.is_empty() {
                0
            } else if t == Tier::defaults() {
                1
            } else {
                2
            };
            (e, false, !no_dd, Some(cur))
        }
    }
}

/// The rows shown checked in `which`'s list: the maps on (several), else the one in force.
pub(crate) fn checked(which: &CopyList, g: &AccountGroup, current: Option<usize>) -> Vec<usize> {
    match which {
        CopyList::Map(f) => {
            let m = g.maps.get(f);
            map_pairs()
                .iter()
                .enumerate()
                .filter(|(_, (a, b))| m.is_some_and(|m| m.0.get(a) == Some(b)))
                .map(|(k, _)| k)
                .collect()
        }
        _ => current.into_iter().collect(),
    }
}

fn ceiling_of(g: &AccountGroup, f: &AccountId) -> Option<Ceiling> {
    g.throttle.get(f).and_then(|p| p.consistency_ceiling)
}

fn tiers_of(g: &AccountGroup, f: &AccountId) -> Vec<Tier> {
    g.throttle
        .get(f)
        .map(|p| p.buffer_tiers.clone())
        .unwrap_or_default()
}

/// The policy with `edit` applied; an empty policy is dropped.
fn with_policy(s: &mut CopySettings, f: &AccountId, edit: impl FnOnce(&mut FollowerPolicy)) {
    let p = s.throttle.entry(f.clone()).or_default();
    edit(p);
    if p.consistency_ceiling.is_none() && p.buffer_tiers.is_empty() {
        s.throttle.remove(f);
    }
}

/// A row picked (or toggled) in `which`: the group's new settings.
pub(crate) fn picked(which: &CopyList, g: &AccountGroup, k: usize) -> Option<CopySettings> {
    let mut s = CopySettings::of(g);
    match which {
        CopyList::Leader => {
            s.leader = k.checked_sub(1).and_then(|i| g.members.get(i)).cloned();
        }
        CopyList::Ratio(f) => {
            let r = *RATIOS.get(k)?;
            if r == MemberSize::ONE {
                s.sizing.remove(f);
            } else {
                s.sizing.insert(f.clone(), r);
            }
        }
        CopyList::Map(f) => {
            let (from, to) = map_pairs().into_iter().nth(k)?;
            let m = s.maps.entry(f.clone()).or_default();
            if m.0.get(&from) == Some(&to) {
                m.0.remove(&from);
            } else {
                m.0.insert(from, to);
            }
            if m.0.is_empty() {
                s.maps.remove(f);
            }
        }
        CopyList::Ceiling(f) => {
            let pct = match k {
                0 => None,
                k => Some(*CEILINGS.get(k - 1)?),
            };
            set_ceiling(&mut s, f, pct);
        }
        CopyList::CeilingOf(f) => {
            let of = [CeilingBase::ProfitTarget, CeilingBase::TotalProfit]
                .get(k)
                .copied()?;
            with_policy(&mut s, f, |p| {
                if let Some(c) = p.consistency_ceiling.as_mut() {
                    c.of = of;
                }
            });
        }
        CopyList::CeilingOn(f) => {
            let on = [OnReach::Pause, OnReach::PauseAndFlatten].get(k).copied()?;
            with_policy(&mut s, f, |p| {
                if let Some(c) = p.consistency_ceiling.as_mut() {
                    c.on_reach = on;
                }
            });
        }
        CopyList::Tiers(f) => {
            let t = match k {
                0 => Vec::new(),
                1 => Tier::defaults(),
                _ => return None,
            };
            with_policy(&mut s, f, |p| p.buffer_tiers = t);
        }
    }
    Some(s)
}

fn set_ceiling(s: &mut CopySettings, f: &AccountId, pct: Option<u8>) {
    with_policy(s, f, |p| {
        p.consistency_ceiling = pct.map(|pct| match p.consistency_ceiling {
            Some(c) => Ceiling { pct, ..c },
            None => Ceiling {
                pct,
                of: CeilingBase::ProfitTarget,
                on_reach: OnReach::Pause,
            },
        });
    });
}

/// "Custom…" typed in `which`: the group's new settings, or why not.
pub(crate) fn typed(
    which: &CopyList,
    g: &AccountGroup,
    text: &str,
) -> Result<CopySettings, String> {
    let mut s = CopySettings::of(g);
    match which {
        CopyList::Ratio(f) => {
            let r = parse_ratio(text)?;
            if r.num == r.den {
                s.sizing.remove(f);
            } else {
                s.sizing.insert(f.clone(), r);
            }
        }
        CopyList::Ceiling(f) => set_ceiling(&mut s, f, Some(parse_pct(text)?)),
        CopyList::Tiers(f) => {
            let t = parse_tiers(text)?;
            with_policy(&mut s, f, |p| p.buffer_tiers = t);
        }
        _ => return Err("Nothing to type here".into()),
    }
    Ok(s)
}

/// `CopySettings` with a person's pause set or lifted, for the group or one follower.
pub(crate) fn paused(g: &AccountGroup, follower: Option<&AccountId>, on: bool) -> CopySettings {
    let mut s = CopySettings::of(g);
    match follower {
        None => s.paused = on,
        Some(f) if on => {
            s.paused_followers.insert(f.clone());
        }
        Some(f) => {
            s.paused_followers.remove(f);
        }
    }
    s
}

/// Whether a group's row in the side list needs a "!": a follower drifting, paused or not
/// connected.
pub(crate) fn needs_attention(g: &AccountGroup, snap: &crate::copier_host::CopierSnapshot) -> bool {
    g.followers().any(|f| {
        snap.follower(&g.name, f).is_some_and(|v| {
            !v.connected
                || v.status.paused.is_some()
                || v.status.warning.is_some()
                || v.drift.iter().any(|d| d.view.drift != Drift::Exact(0))
        })
    })
}

// ---- commands -----------------------------------------------------------------------------

/// What a copier command acts on: a follower of one group, a leader's group, or every copy group.
pub(crate) fn scope<'a>(
    groups: &'a [AccountGroup],
    account: Option<&AccountId>,
) -> Vec<(&'a AccountGroup, Option<AccountId>)> {
    let copying = || groups.iter().filter(|g| g.copy_leader().is_some());
    if let Some(a) = account {
        if let Some(g) = copying().find(|g| g.followers().any(|f| f == a)) {
            return vec![(g, Some(a.clone()))];
        }
        if let Some(g) = copying().find(|g| g.copy_leader() == Some(a)) {
            return vec![(g, None)];
        }
    }
    copying().map(|g| (g, None)).collect()
}

/// What a copier command sent: words for its notice now, and what to watch for an answer
/// (a refusal replaces the notice: the person never reads "paused" when nothing was).
pub(crate) struct Sent {
    pub text: String,
    pub commands: Vec<lines_trading::CommandId>,
    pub request: Option<u64>,
}

/// "Copier: pause / resume copying / match leader" on the focused pane's `account`. `Ok`: what
/// was sent ([`watch`] reports how it went); `Err`: why nothing was. Resume lifts only a
/// person's pause in its scope (the group's, at group scope; the follower's own, from its
/// pane), never a ceiling's: that asks first in Settings › Groups.
pub(crate) fn run(
    cmd: crate::commands::CopyCmd,
    account: Option<&AccountId>,
    cx: &mut gpui::App,
) -> Result<Sent, String> {
    use crate::commands::CopyCmd;
    let t = crate::trading::Trading::try_global(cx).ok_or("trading is not running")?;
    let groups = t.cache.read().groups().to_vec();
    let scope = scope(&groups, account);
    if scope.is_empty() {
        return Err("no copy group: pick a leader in Settings › Groups".into());
    }
    let snap = t.copier().snapshot();
    let mut commands = Vec::new();
    let mut send = |g: &AccountGroup, s: CopySettings| {
        commands.push(t.submit(
            lines_trading::Source::Palette,
            std::time::Instant::now(),
            lines_trading::Command::SetCopy {
                group: g.name.clone(),
                settings: s,
            },
        ));
    };
    let names = scope
        .iter()
        .map(|(g, f)| match f {
            Some(f) => name_of(&t.accounts(), f),
            None => g.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    match cmd {
        CopyCmd::Pause => {
            for (g, f) in &scope {
                send(g, paused(g, f.as_ref(), true));
            }
            Ok(Sent {
                text: format!("Copying paused: {names} (exits still follow)"),
                commands,
                request: None,
            })
        }
        CopyCmd::Resume => {
            let mut ceiling: Option<String> = None;
            let mut still: Vec<String> = Vec::new();
            for (g, f) in &scope {
                let mut s = CopySettings::of(g);
                match f {
                    Some(f) => {
                        s.paused_followers.remove(f);
                    }
                    // The group's own pause only: a follower paused on its own stays paused.
                    None => {
                        s.paused = false;
                        still.extend(g.paused_followers.iter().map(|x| name_of(&t.accounts(), x)));
                    }
                }
                if s != CopySettings::of(g) {
                    send(g, s);
                }
                let past = g
                    .followers()
                    .filter(|x| f.as_ref().is_none_or(|f| f == *x))
                    .any(|x| {
                        snap.follower(&g.name, x)
                            .is_some_and(FollowerView::ceiling_paused)
                    });
                if past && ceiling.is_none() {
                    ceiling = Some(g.name.clone());
                }
            }
            let mut text = if commands.is_empty() {
                format!("Nothing paused by hand: {names}")
            } else {
                format!("Copying resumed: {names}")
            };
            if !still.is_empty() {
                text.push_str(&format!(
                    "; still paused on their own: {}",
                    still.join(", ")
                ));
            }
            // Past a ceiling: never from a command; the page states today's figure first.
            if let Some(g) = ceiling {
                crate::settings_view::open_group(g, cx);
                text.push_str("; past a ceiling, confirm in Settings › Groups");
            }
            Ok(Sent {
                text,
                commands,
                request: None,
            })
        }
        CopyCmd::MatchLeader => {
            if let [(g, Some(f))] = scope.as_slice()
                && let Ok(c) = match_target(snap.follower(&g.name, f))
            {
                let request = t.copier().match_leader(&g.name, f, c);
                return Ok(Sent {
                    text: "Match leader sent".into(),
                    commands,
                    request: Some(request),
                });
            }
            // Otherwise the page shows each follower's drift and its own Match leader.
            let g = scope
                .iter()
                .find(|(g, _)| needs_attention(g, &snap))
                .unwrap_or(&scope[0])
                .0
                .name
                .clone();
            crate::settings_view::open_group(g, cx);
            Ok(Sent {
                text: "Match leader: each follower's drift is in Settings › Groups".into(),
                commands,
                request: None,
            })
        }
    }
}

/// How a palette copier command went, as a notice once answered: a refusal from the core or
/// the copier says why (a few seconds at most; nothing is said when all went through).
pub(crate) fn watch(sent: Sent, cx: &mut gpui::App) {
    if sent.commands.is_empty() && sent.request.is_none() {
        return;
    }
    cx.spawn(async move |cx| {
        for _ in 0..50 {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(100))
                .await;
            let answer = cx.update(|cx| {
                let t = crate::trading::Trading::try_global(cx)?;
                let cache = t.cache.try_read()?;
                let mut done = true;
                for id in &sent.commands {
                    match cache.result(*id) {
                        None => done = false,
                        Some(Err(r)) => {
                            return Some(Some(format!("Copier: not done: {}", r.message)));
                        }
                        Some(Ok(_)) => {}
                    }
                }
                drop(cache);
                if let Some(r) = sent.request {
                    match t.copier().snapshot().reply(r) {
                        None => done = false,
                        Some(Err(e)) => return Some(Some(format!("Match leader: not sent: {e}"))),
                        Some(Ok(_)) => {}
                    }
                }
                done.then_some(None)
            });
            match answer {
                Some(Some(text)) => {
                    cx.update(|cx| crate::workspace::notice(text, cx));
                    return;
                }
                Some(None) => return,
                None => {}
            }
        }
    })
    .detach();
}

// ---- drawing ------------------------------------------------------------------------------

/// What the copy part draws from, read once a frame.
pub(crate) struct Data<'a> {
    pub g: &'a AccountGroup,
    pub accounts: &'a [crate::trading::AccountInfo],
    pub snap: &'a crate::copier_host::CopierSnapshot,
    pub rules: &'a dyn Fn(&AccountId) -> Option<RulePreset>,
    pub pnl: PnlDisplay,
    /// Narrow: the cause text goes before the state word.
    pub narrow: bool,
}

fn name_of(accounts: &[crate::trading::AccountInfo], id: &AccountId) -> String {
    accounts
        .iter()
        .find(|a| &a.id == id)
        .map_or_else(|| id.0.clone(), |a| a.name.clone())
}

fn badge_of(accounts: &[crate::trading::AccountInfo], id: &AccountId) -> Option<&'static str> {
    accounts.iter().find(|a| &a.id == id).map(|a| a.badge)
}

fn mono(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .font_family(crate::fonts::MONO)
        .whitespace_nowrap()
        .child(text.into())
}

/// A dropdown field: its name dimmed, its value (in mono when a number) and ▾; its list
/// floats under it.
#[allow(clippy::too_many_arguments)]
fn field(
    page: &crate::groups_view::GroupPage,
    id: (&'static str, usize),
    key: &'static str,
    value: String,
    which: CopyList,
    locked: Option<&'static str>,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let a = Action::Copy(CopyAction::Open(which.clone()));
    let focused = ctl.take(if locked.is_some() {
        &Action::Nothing
    } else {
        &a
    });
    let open = page.copy_open.as_ref().filter(|o| o.which == which);
    let trigger = crate::drop_view::trigger(
        id,
        value.clone(),
        focused,
        open.is_some(),
        locked.is_some(),
        0,
        t,
    )
    .when(locked.is_some(), |d| {
        d.border_color(t.border_disabled).text_color(t.text_dim)
    });
    let trigger = match locked {
        None => trigger.on_mouse_down(MouseButton::Left, press(a, cx)),
        Some(why) => crate::tooltip::tip_div(trigger, why, None, t),
    };
    let list = open.map(|o| {
        let checked = o.checked.clone();
        let el = crate::drop_view::list(
            "copy-list",
            &o.list,
            &move |k| checked.contains(&k),
            crate::layout_rec::POPUP,
            t,
            cx,
            |v: &mut SettingsWindow, k, _, cx| v.groups_copy_row(k, cx),
        );
        (el, o.scroll.clone(), crate::drop_view::cap(), t.panel)
    });
    let dd = crate::dropdown::dropdown_list(trigger, list)
        .lint_trigger(&value)
        .on_dismiss(Box::new(cx.listener(
            |v: &mut SettingsWindow, _: &gpui::MouseDownEvent, _, cx| {
                v.groups.copy_open = None;
                cx.notify();
            },
        )));
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .flex_none()
        .child(div().text_color(t.text_dim).child(key))
        .child(dd)
        .into_any_element()
}

/// A small button: live (outlined), or dimmed with a dashed `border_disabled` edge and its
/// reason as a tooltip (never faded).
#[allow(clippy::too_many_arguments)]
fn act(
    id: String,
    label: String,
    action: Result<Action, &'static str>,
    primary: bool,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let focused = ctl.take(action.as_ref().unwrap_or(&Action::Nothing));
    let b = div()
        .id(SharedString::from(id))
        .flex_none()
        .whitespace_nowrap()
        .px_2()
        .rounded_sm()
        .relative()
        .children(crate::layout_rec::text_marker(&label));
    match action {
        Ok(a) => b
            .border_1()
            // The keyboard's control: a main-text edge (a primary one's accent edge is its look).
            .border_color(if focused {
                t.text_main
            } else if primary {
                t.accent
            } else {
                t.control_edge
            })
            .when(primary, |d| {
                d.bg(t.element_selected)
                    .font_weight(gpui::FontWeight::SEMIBOLD)
            })
            .text_color(t.text_main)
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, press(a, cx))
            .child(label)
            .into_any_element(),
        Err(why) => crate::tooltip::tip_div(
            b.border_1()
                .border_dashed()
                .border_color(if focused {
                    t.text_main
                } else {
                    t.border_disabled
                })
                .text_color(t.text_dim)
                .child(label),
            why,
            None,
            t,
        )
        .into_any_element(),
    }
}

/// Fills | Working orders, the one in force bold on the accent.
fn mode_choice(
    g: &AccountGroup,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let cur = g.copy.unwrap_or_default();
    let mut seg = div()
        .flex()
        .flex_row()
        .flex_none()
        .border_1()
        .border_color(t.axis_line)
        .rounded_sm();
    for (n, (label, m)) in [
        ("Fills", CopyMode::Fills),
        ("Working orders", CopyMode::WorkingOrders),
    ]
    .into_iter()
    .enumerate()
    {
        let a = Action::Copy(CopyAction::Mode(m));
        let focused = ctl.take(&a);
        let on = m == cur;
        seg = seg.child(
            div()
                .id(("copy-mode", n))
                .px_2()
                .whitespace_nowrap()
                .cursor_pointer()
                // An edge always there (clear unless it has the keyboard): nothing shifts.
                .border_1()
                .border_color(if focused {
                    t.text_main
                } else {
                    gpui::transparent_black()
                })
                .when(on, |d| {
                    d.bg(t.accent)
                        .text_color(t.bg)
                        .font_weight(gpui::FontWeight::BOLD)
                })
                .when(!on, |d| d.text_color(t.text_main))
                .relative()
                .children(crate::layout_rec::text_marker(label))
                .child(label)
                .on_mouse_down(MouseButton::Left, press(a, cx)),
        );
    }
    seg.into_any_element()
}

/// The copy part's head: Leader, Copy and the group's Pause, then the followers' blocks.
pub(crate) fn editor(
    page: &crate::groups_view::GroupPage,
    d: &Data<'_>,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let g = d.g;
    let leader = g.copy_leader();
    let leader_text = leader.map_or_else(
        || "None — group orders only".to_owned(),
        |l| name_of(d.accounts, l),
    );
    let mut head = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(field(
            page,
            ("copy-leader", 0),
            "Leader",
            leader_text,
            CopyList::Leader,
            (g.members.is_empty()).then_some("add members first"),
            ctl,
            t,
            cx,
        ));
    if leader.is_some() {
        head = head
            .child(div().text_color(t.text_dim).child("Copy"))
            .child(mode_choice(g, ctl, t, cx))
            .child(div().flex_1())
            .child(act(
                "copy-pause-group".into(),
                if g.paused {
                    "Resume copying"
                } else {
                    "Pause copying"
                }
                .into(),
                Ok(Action::Copy(CopyAction::PauseGroup(!g.paused))),
                false,
                ctl,
                t,
                cx,
            ));
    }
    let mut out = div().flex().flex_col().gap_1().pt_1().child(head);
    let Some(leader) = leader else {
        return out
            .child(small(
                "Pick a leader to make this a copy group: the others copy what it does.",
                t,
            ))
            .into_any_element();
    };
    out = out.child(small(
        match g.copy.unwrap_or_default() {
            CopyMode::Fills => {
                "Fills: a market order after each leader fill, sized from its whole position"
            }
            CopyMode::WorkingOrders => {
                "Working orders: the leader's limits and stops rest at each follower"
            }
        },
        t,
    ));
    if g.paused {
        out = out.child(
            div()
                .flex()
                .flex_row()
                .gap_1()
                .child(glyph("⏸", Tone::Warn, t))
                .child(
                    div()
                        .text_color(t.text_main)
                        .child("Copying is paused for this group: exits still follow"),
                ),
        );
    }
    out = out.child(
        div()
            .pt_1()
            .text_size(crate::zoom::ui(11.0))
            .text_color(t.text_dim)
            .child(format!(
                "FOLLOWERS OF {}",
                name_of(d.accounts, leader).to_uppercase()
            )),
    );
    for (n, f) in g.followers().enumerate() {
        out = out.child(follower(page, d, n, f, ctl, t, cx));
    }
    out.into_any_element()
}

fn glyph(g: &'static str, tone: Tone, t: &Theme) -> gpui::Div {
    if g == "⏸" {
        // Drawn, not a font glyph (fonts without it fall back to a colored emoji): two bars
        // in a warn outline, beside the word "Paused".
        let bar = || {
            div()
                .w(crate::zoom::ui(2.0))
                .h(crate::zoom::ui(8.0))
                .bg(t.text_main)
        };
        return div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(crate::zoom::ui(2.0))
            .w(crate::zoom::ui(14.0))
            .h(crate::zoom::ui(14.0))
            .rounded_sm()
            .border_1()
            .border_color(t.warn)
            .child(bar())
            .child(bar());
    }
    let d = div()
        .flex_none()
        .px_1()
        .rounded_sm()
        .font_weight(gpui::FontWeight::BOLD)
        .child(g);
    match (g, tone) {
        ("!", _) => d.bg(t.warn).text_color(t.on_warn),
        (_, Tone::Warn) => d.border_1().border_color(t.warn).text_color(t.text_main),
        (_, Tone::Dim) => d.text_color(t.text_dim),
        _ => d.text_color(t.text_main),
    }
}

#[allow(clippy::too_many_arguments)]
fn follower(
    page: &crate::groups_view::GroupPage,
    d: &Data<'_>,
    n: usize,
    f: &AccountId,
    ctl: &mut Ctl<'_>,
    t: &Theme,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let g = d.g;
    let v = d.snap.follower(&g.name, f);
    let name = name_of(d.accounts, f);
    let state = state_line(v);
    let offline = v.is_some_and(|v| !v.connected);
    // Line 1: kind, name, state (the cause clips first, and goes when narrow), drift, action.
    let drift = v
        .and_then(|v| {
            v.drift
                .iter()
                .find(|x| x.view.drift != Drift::Exact(0))
                .or(v.drift.first())
        })
        .map(|x| {
            let sym = lines_feed::catalog::get(x.follower.product).map_or("", |p| p.symbol);
            (x.view.drift, drift_text(&x.view.drift, sym))
        });
    let (drift_d, drift_s) = match (offline, drift) {
        (true, _) => (Drift::Unknown, "unknown".to_owned()),
        (false, Some(x)) => x,
        (false, None) => (Drift::Exact(0), "0".to_owned()),
    };
    // Wraps when narrow: the drift and the action go to a line of their own, never cut.
    let mut line1 = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x_2()
        .min_w_0()
        .children(badge_of(d.accounts, f).map(|b| chip(b, t)))
        .child(
            // Gives way first (with "…"): the state, the drift and the action stay whole.
            div()
                .flex_shrink(1.0)
                .min_w_0()
                .max_w(crate::zoom::ui(160.0))
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if offline { t.text_dim } else { t.text_main })
                .child(name.clone()),
        )
        .child(glyph(state.glyph, state.tone, t))
        .child(
            div()
                .flex_none()
                .whitespace_nowrap()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if state.tone == Tone::Dim {
                    t.text_dim
                } else {
                    t.text_main
                })
                .child(state.word.clone()),
        );
    let drift_el = div()
        .flex_none()
        .flex()
        .flex_row()
        .gap_1()
        .child(div().text_color(t.text_dim).child("Drift"))
        .child(
            mono(drift_s)
                .when(matches!(drift_d, Drift::Exact(x) if x != 0), |e| {
                    e.text_color(t.text_main)
                        .font_weight(gpui::FontWeight::BOLD)
                })
                .when(!matches!(drift_d, Drift::Exact(x) if x != 0), |e| {
                    e.text_color(t.text_dim)
                }),
        );
    let ceiling_paused = v.is_some_and(FollowerView::ceiling_paused);
    let action = if ceiling_paused {
        let armed = page.resume_asks(&g.name, f);
        act(
            format!("copy-resume-{n}"),
            if armed {
                "Press again to resume".into()
            } else {
                "Resume…".into()
            },
            Ok(Action::Copy(CopyAction::Resume(f.clone()))),
            armed,
            ctl,
            t,
            cx,
        )
    } else {
        let target = match_target(v);
        // The figure and symbol of the contract it would act on (not merely the first drift).
        let acting = target.as_ref().ok().and_then(|c| {
            v?.drift
                .iter()
                .find(|x| x.leader == *c)
                .and_then(|x| match x.view.drift {
                    Drift::Exact(n) => Some((
                        n,
                        lines_feed::catalog::get(x.follower.product).map_or("", |p| p.symbol),
                    )),
                    _ => None,
                })
        });
        let label = match acting {
            Some((x, sym)) if !d.narrow => format!(
                "Match leader ({}{} {sym} MKT)",
                if x > 0 { "+" } else { "\u{2212}" },
                x.unsigned_abs()
            ),
            _ => "Match leader".to_owned(),
        };
        act(
            format!("copy-match-{n}"),
            label,
            target.map(|c| Action::Copy(CopyAction::Match(f.clone(), c))),
            true,
            ctl,
            t,
            cx,
        )
    };
    // The drift and its action wrap together, kept at the right edge.
    line1 = line1.child(
        div()
            .flex_none()
            .ml_auto()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(drift_el)
            .child(action),
    );

    // Line 2: the follower's controls.
    let rules = (d.rules)(f);
    let ceiling = ceiling_of(g, f);
    let no_target = !rules
        .as_ref()
        .and_then(|r| r.profit_target)
        .is_some_and(|t| t > 0);
    let no_dd = !rules
        .as_ref()
        .and_then(|r| r.trailing_drawdown.as_ref())
        .is_some_and(|x| x.amount > 0);
    let mut line2 = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_2()
        .pl(crate::zoom::ui(8.0))
        .child(field(
            page,
            ("copy-ratio", n),
            "Ratio",
            ratio_text(g.size_of(f)),
            CopyList::Ratio(f.clone()),
            None,
            ctl,
            t,
            cx,
        ))
        .child(field(
            page,
            ("copy-map", n),
            "Map",
            map_text(g.maps.get(f)),
            CopyList::Map(f.clone()),
            None,
            ctl,
            t,
            cx,
        ))
        .child(field(
            page,
            ("copy-ceiling", n),
            "Ceiling",
            ceiling.map_or_else(|| "Off".to_owned(), |c| format!("{} %", c.pct)),
            CopyList::Ceiling(f.clone()),
            (no_target && ceiling.is_none())
                .then_some("needs the account's profit target (Settings › Accounts › Prop rules)"),
            ctl,
            t,
            cx,
        ));
    if let Some(c) = ceiling {
        line2 = line2
            .child(field(
                page,
                ("copy-ceiling-of", n),
                "",
                match c.of {
                    CeilingBase::ProfitTarget => "of target",
                    CeilingBase::TotalProfit => "of total profit",
                }
                .into(),
                CopyList::CeilingOf(f.clone()),
                None,
                ctl,
                t,
                cx,
            ))
            .child(field(
                page,
                ("copy-ceiling-on", n),
                "",
                match c.on_reach {
                    OnReach::Pause => "Pause",
                    OnReach::PauseAndFlatten => "Pause & flatten",
                }
                .into(),
                CopyList::CeilingOn(f.clone()),
                None,
                ctl,
                t,
                cx,
            ));
    }
    let tiers = tiers_of(g, f);
    line2 = line2.child(field(
        page,
        ("copy-tiers", n),
        "Tiers",
        tiers_text(&tiers),
        CopyList::Tiers(f.clone()),
        (no_dd && tiers.is_empty())
            .then_some("needs the account's trailing drawdown (Settings › Accounts › Prop rules)"),
        ctl,
        t,
        cx,
    ));
    let paused = g.paused_followers.contains(f);
    line2 = line2.child(act(
        format!("copy-pause-{n}"),
        if paused {
            "Resume copying"
        } else {
            "Pause copying"
        }
        .into(),
        Ok(Action::Copy(CopyAction::PauseFollower(f.clone(), !paused))),
        false,
        ctl,
        t,
        cx,
    ));
    // Line 3 (only when it says something): why a policy can't be on, the ceiling's warning
    // or the resume question.
    let mut notes: Vec<(bool, String)> = Vec::new();
    // The state's cause (its own line, wrapping; narrow widths drop it, never the state word).
    if let Some(c) = state.cause.clone().filter(|_| !d.narrow) {
        notes.push((false, c));
    }
    if page.resume_asks(&g.name, f)
        && let Some(v) = v
    {
        notes.push((true, resume_question(&name, v, d.pnl)));
    }
    if no_target && ceiling.is_none() && no_dd && tiers.is_empty() {
        notes.push((
            false,
            "Ceiling and tiers need prop rules on this account".into(),
        ));
    } else if no_target && ceiling.is_none() {
        notes.push((false, "Ceiling needs the account's profit target".into()));
    } else if no_dd && tiers.is_empty() {
        notes.push((false, "Tiers need the account's trailing drawdown".into()));
    }
    if let Some(c) = v.and_then(|v| v.cushion_pct).filter(|_| !tiers.is_empty()) {
        notes.push((false, format!("Drawdown cushion {} %", signed(c))));
    }
    let mut block = div()
        .id(SharedString::from(format!("copy-follower-{n}")))
        .flex()
        .flex_col()
        .gap_1()
        .p_1()
        .rounded_sm()
        .border_1()
        .border_color(t.axis_line)
        .when(!matches!(drift_d, Drift::Exact(0)) && !offline, |e| {
            e.bg(t.ghost_selected)
        })
        .child(line1)
        .child(line2);
    for (ask, text) in notes {
        block = block.child(
            div()
                .flex()
                .flex_row()
                .gap_1()
                .pl(crate::zoom::ui(8.0))
                .text_size(crate::zoom::ui(11.0))
                .when(ask, |e| e.child(glyph("!", Tone::Warn, t)))
                .child(
                    div()
                        .min_w_0()
                        .text_color(if ask { t.text_main } else { t.text_dim })
                        .child(text),
                ),
        );
    }
    block.into_any_element()
}

/// The amount a figure writes when the P&L display shows money (tests).
#[cfg(test)]
fn money(m: Money) -> String {
    let mut s = String::new();
    let _ = crate::pnl::write_money(&mut s, m);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copier_host::ContractDrift;
    use lines_trading::copier::FollowerStatus;
    use lines_trading::copier::drift::DriftView;

    fn id(s: &str) -> AccountId {
        AccountId::new(s)
    }

    fn group() -> AccountGroup {
        AccountGroup {
            name: "Prop Fleet".into(),
            members: vec![id("l"), id("a"), id("b")],
            leader: Some(id("l")),
            ..Default::default()
        }
    }

    fn es() -> ContractKey {
        ContractKey::monthly(
            lines_feed::catalog::ES,
            2026,
            lines_core::Month::new(12).unwrap(),
        )
    }

    fn drifting(d: Drift, busy: bool) -> FollowerView {
        FollowerView {
            connected: true,
            drift: vec![ContractDrift {
                leader: es(),
                follower: es(),
                view: DriftView {
                    drift: d,
                    cause: None,
                },
                locked: None,
                busy,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn ratios_and_tiers_parse_exactly() {
        assert_eq!(parse_ratio("1:3"), Ok(MemberSize { num: 1, den: 3 }));
        assert_eq!(parse_ratio(" 3/2 "), Ok(MemberSize { num: 3, den: 2 }));
        assert!(parse_ratio("0:1").is_err());
        assert!(parse_ratio("1.5:1").is_err());
        assert!(parse_ratio("2").is_err());
        assert_eq!(parse_pct("28 %"), Ok(28));
        assert!(parse_pct("0").is_err() && parse_pct("101").is_err());
        assert_eq!(parse_tiers("75:1/1, 50:1/2, 25:1/4"), Ok(Tier::defaults()));
        assert!(parse_tiers("120:1/1").is_err());
        assert!(parse_tiers("50:0/1").is_err());
        assert_eq!(tiers_text(&Tier::defaults()), "75 · 50 · 25 %");
        assert_eq!(
            tiers_text(&parse_tiers("80:1/1, 40:1/3").unwrap()),
            "80 % 1:1 · 40 % 1:3"
        );
    }

    /// Drift reads exactly, with a true minus, and never as 0 while unknown.
    #[test]
    fn drift_reads_exactly() {
        assert_eq!(drift_text(&Drift::Exact(0), "ES"), "0");
        assert_eq!(drift_text(&Drift::Exact(2), "MNQ"), "+2 MNQ");
        assert_eq!(drift_text(&Drift::Exact(-1), "NQ"), "\u{2212}1 NQ");
        assert_eq!(
            drift_text(&Drift::NonWhole { num: 10, den: 3 }, "MNQ"),
            "10/3 MNQ not whole"
        );
        assert_eq!(drift_text(&Drift::Unknown, "ES"), "unknown");
    }

    /// Match leader acts only on an exact, non-zero drift with nothing working; otherwise it
    /// says why (its dimmed state's tooltip).
    #[test]
    fn match_leader_says_why_it_cant() {
        assert_eq!(
            match_target(Some(&drifting(Drift::Exact(2), false))),
            Ok(es())
        );
        assert_eq!(
            match_target(Some(&drifting(Drift::Exact(0), false))),
            Err("no drift: it matches the leader")
        );
        assert_eq!(
            match_target(Some(&drifting(Drift::Exact(2), true))),
            Err("copies are still working")
        );
        assert_eq!(
            match_target(Some(&drifting(Drift::Unknown, false))),
            Err("drift unknown")
        );
        assert!(match_target(Some(&drifting(Drift::NonWhole { num: 1, den: 2 }, false))).is_err());
        let mut off = drifting(Drift::Exact(2), false);
        off.connected = false;
        assert_eq!(
            match_target(Some(&off)),
            Err("drift unknown: not connected")
        );
        assert!(match_target(None).is_err());
    }

    /// The state line: glyph and words for each state, the cause separate (so narrow drops it
    /// and keeps the word).
    #[test]
    fn state_lines_carry_words_not_only_color() {
        let mut v = drifting(Drift::Exact(0), false);
        v.status = FollowerStatus {
            size: Some(MemberSize { num: 1, den: 2 }),
            ..Default::default()
        };
        let s = state_line(Some(&v));
        assert_eq!((s.glyph, s.word.as_str()), ("●", "Copying · 1:2"));
        v.status.warning = Some("Near the consistency ceiling: 26 % of target today".into());
        let s = state_line(Some(&v));
        assert_eq!(s.glyph, "!");
        assert!(s.cause.unwrap().starts_with("Near the consistency ceiling"));
        v.status.paused = Some("Paused: consistency ceiling (28 % of target today)".into());
        let s = state_line(Some(&v));
        assert_eq!((s.glyph, s.word.as_str()), ("⏸", "Paused"));
        assert_eq!(
            s.cause.as_deref(),
            Some("consistency ceiling (28 % of target today) · exits still follow")
        );
        assert!(v.ceiling_paused());
        v.connected = false;
        let s = state_line(Some(&v));
        assert_eq!((s.glyph, s.word.as_str()), ("○", "Not connected"));
    }

    /// The Resume confirm states today's figure: money with the P&L display on, only the
    /// percentage with it off (no amount anywhere).
    #[test]
    fn resume_states_todays_figure_as_the_pnl_display_allows() {
        let v = FollowerView {
            today: Some(Money::whole(1_680)),
            ceiling_pct: Some(28),
            ..Default::default()
        };
        let on = resume_question("Funded 100K", &v, PnlDisplay::Both);
        assert!(on.contains(&money(Money::whole(1_680))), "{on}");
        assert!(on.contains("28 %"));
        let off = resume_question("Funded 100K", &v, PnlDisplay::Off);
        assert!(!off.contains('$'), "{off}");
        assert!(off.contains("28 %"));
        let ticks = resume_question("Funded 100K", &v, PnlDisplay::Ticks);
        assert!(!ticks.contains('$'), "{ticks}");
    }

    /// Each list's pick makes the group's whole new settings; maps toggle; a ceiling and tiers
    /// are offered only with the rules they need.
    #[test]
    fn picks_make_whole_settings() {
        let g = group();
        let name = |a: &AccountId| a.0.to_uppercase();
        let none = |_: &AccountId| None;
        let (e, _, _, cur) = entries(&CopyList::Leader, &g, &name, &none);
        assert_eq!(e.len(), 4);
        assert_eq!(cur, Some(1), "l is the leader");
        assert_eq!(picked(&CopyList::Leader, &g, 0).unwrap().leader, None);
        let s = picked(&CopyList::Ratio(id("a")), &g, 1).unwrap();
        assert_eq!(s.sizing[&id("a")], MemberSize { num: 1, den: 2 });
        assert_eq!(s.leader, Some(id("l")), "the rest kept");
        let pairs = map_pairs();
        assert!(pairs.contains(&("ES".into(), "MES".into())), "{pairs:?}");
        let k = pairs.iter().position(|p| p.0 == "ES").unwrap();
        let s = picked(&CopyList::Map(id("a")), &g, k).unwrap();
        assert_eq!(map_text(s.maps.get(&id("a"))), "ES → MES");
        let mut g2 = g.clone();
        s.apply(&mut g2);
        let s = picked(&CopyList::Map(id("a")), &g2, k).unwrap();
        assert!(s.maps.is_empty(), "toggled off");
        // No prop rules: the ceiling's rows are listed but not offered.
        let (e, _, custom, _) = entries(&CopyList::Ceiling(id("a")), &g, &name, &none);
        assert!(e[1..].iter().all(|x| x.unavailable.is_some()) && !custom);
        let with = |_: &AccountId| {
            lines_trading::rules::presets()
                .into_iter()
                .find(|p| p.profit_target.is_some() && p.trailing_drawdown.is_some())
        };
        let (e, _, custom, _) = entries(&CopyList::Ceiling(id("a")), &g, &name, &with);
        assert!(e.iter().all(|x| x.unavailable.is_none()) && custom);
        let s = picked(&CopyList::Ceiling(id("a")), &g, 5).unwrap();
        let c = s.throttle[&id("a")].consistency_ceiling.unwrap();
        assert_eq!(
            (c.pct, c.of, c.on_reach),
            (28, CeilingBase::ProfitTarget, OnReach::Pause)
        );
        let s = typed(&CopyList::Ceiling(id("a")), &g, "33").unwrap();
        assert_eq!(s.throttle[&id("a")].consistency_ceiling.unwrap().pct, 33);
        let s = picked(&CopyList::Tiers(id("b")), &g, 1).unwrap();
        assert_eq!(s.throttle[&id("b")].buffer_tiers, Tier::defaults());
        let mut g3 = g.clone();
        s.apply(&mut g3);
        let s = picked(&CopyList::Tiers(id("b")), &g3, 0).unwrap();
        assert!(s.throttle.is_empty(), "an empty policy is dropped");
        // Pauses.
        assert!(paused(&g, None, true).paused);
        assert!(
            paused(&g, Some(&id("a")), true)
                .paused_followers
                .contains(&id("a"))
        );
    }
}
