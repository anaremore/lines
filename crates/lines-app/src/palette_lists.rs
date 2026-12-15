//! Lists the palette opens in its place (roadmap 8b): every account's guardrails and lockout
//! state, and the replays the data folder holds (Open recording…). Pure but for reading the
//! data folder's listing: the workspace gathers the accounts and the core's views, and draws
//! the rows. (The economic calendar is a pane: `crate::econ_view`.)

use std::path::{Path, PathBuf};

use lines_core::UtcMillis;
use lines_core::display_tz::DisplayTz;
use lines_trading::{GuardState, Guardrails};

/// One row of a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// An account: name, badge, state word, then lines (text, whether it warns).
    Account {
        id: String,
        name: String,
        badge: &'static str,
        state: &'static str,
        lines: Vec<(String, bool)>,
    },
    /// Nothing to list (a line of text).
    Empty(String),
}

/// What Enter on a row opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Open {
    /// Settings › Accounts on this account.
    Account(String),
}

impl Item {
    pub fn open(&self) -> Option<Open> {
        match self {
            Item::Account { id, .. } => Some(Open::Account(id.clone())),
            _ => None,
        }
    }
}

/// The guardrails in a line: "Max 5 trades · 3 losses → 15 min · Daily loss 500 · …".
pub fn summary(g: &Guardrails) -> String {
    let mut parts = Vec::new();
    if let Some(n) = g.max_trades_per_day {
        parts.push(format!("Max {n} trade{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(l) = g.losing_streak {
        parts.push(format!(
            "{} loss{} → {} min",
            l.losses,
            if l.losses == 1 { "" } else { "es" },
            l.cooldown_min
        ));
    }
    if let Some(n) = g.max_daily_loss {
        parts.push(format!("Daily loss {n}"));
    }
    if let Some(n) = g.max_position {
        parts.push(format!("Position {n}"));
    }
    if let Some(n) = g.no_entries_before_close_min {
        parts.push(format!("Close {n} min"));
    }
    if let Some(n) = g.loss_cooldown_secs {
        parts.push(format!("Pause {n} s after a loss"));
    }
    if let Some(n) = g.post_loss_max_qty {
        parts.push(format!("Size {n} after a loss"));
    }
    if g.ratchet_stops {
        parts.push("Ratchet stops".to_owned());
    }
    if let Some(r) = g.news {
        let w = if r.before_min == r.after_min {
            format!("±{} min", r.before_min)
        } else {
            format!("−{}/+{} min", r.before_min, r.after_min)
        };
        let medium = if r.include_medium { ", medium too" } else { "" };
        parts.push(format!("News {} {w}{medium}", r.action.as_str()));
    }
    if parts.is_empty() {
        "No guardrails".to_owned()
    } else {
        parts.join(" · ")
    }
}

/// What the list needs of one account.
pub struct AccountIn<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub badge: &'static str,
    /// In force now, and looser ones waiting (`AccountView.limits`); `None`: no view yet.
    pub in_force: Option<&'a Guardrails>,
    pub pending: Option<&'a Guardrails>,
    /// The lockout in force (`Event::Guardrail`): state, and its message now.
    pub lock: Option<(GuardState, String)>,
}

pub fn guardrail_items(accounts: &[AccountIn<'_>]) -> Vec<Item> {
    if accounts.is_empty() {
        return vec![Item::Empty(
            "No account Lines can send orders for".to_owned(),
        )];
    }
    accounts
        .iter()
        .map(|a| {
            let mut lines = Vec::new();
            let state = match &a.lock {
                Some((s, msg)) => {
                    lines.push((msg.clone(), true));
                    match s {
                        GuardState::Cooldown => "Cooldown",
                        _ => "Locked",
                    }
                }
                None => "Active",
            };
            lines.push((
                a.in_force
                    .map_or_else(|| "Waiting for the account".to_owned(), summary),
                false,
            ));
            if let Some(p) = a.pending {
                lines.push((format!("At the next trade date: {}", summary(p)), false));
            }
            Item::Account {
                id: a.id.to_owned(),
                name: a.name.to_owned(),
                badge: a.badge,
                state,
                lines,
            }
        })
        .collect()
}

const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// "Tue Nov 24 08:30" in the display zone.
pub fn when(z: &DisplayTz, t: UtcMillis) -> String {
    let (y, m, d, h, min, _) = z.civil(t);
    let days = lines_core::CivilDate::new(y as u16, m as u8, d as u8).map_or(0, |c| c.days());
    format!(
        "{} {} {d} {h:02}:{min:02}",
        DAYS[(days + 4).rem_euclid(7) as usize],
        MONTHS[(m as usize).clamp(1, 12) - 1]
    )
}

/// What a replay row is.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ReplayKind {
    /// A `.lfr` recording in `<data dir>/recordings/`.
    Recording,
    /// One trade date of a contract in the local store (`store-v1/<source>/<contract>/`).
    StoredDay,
}

/// One replay the data folder holds (Open recording…).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayRow {
    pub kind: ReplayKind,
    /// The contract (`ESZ26`), else the product (`BTC/USD`).
    pub title: String,
    /// "Recording · Coinbase · Tue Nov 24, 2026 · 08:30 · 12.3 MB".
    pub detail: String,
    /// What the filter reads (lowercase): the title, kind, source and date.
    pub search: String,
    /// What `--replay` opens.
    pub path: PathBuf,
    /// Newest first: a recording's start, a stored day's date (ms).
    pub sort: i64,
}

/// "820 KB", "12.3 MB", "1.4 GB" (decimal units, as file managers show).
pub fn size_label(bytes: u64) -> String {
    const K: f64 = 1000.0;
    let b = bytes as f64;
    let kb = (b / K).ceil() as u64;
    if kb < 1000 {
        format!("{kb} KB")
    } else if b < K * K * K {
        format!("{:.1} MB", b / (K * K))
    } else {
        format!("{:.1} GB", b / (K * K * K))
    }
}

/// A source as people write it: "CQG", "Databento", "Coinbase" (an extension's name with its
/// first letter capitalized).
pub fn source_label(name: &str) -> String {
    match name {
        "cqg" => "CQG".to_owned(),
        _ => {
            let mut s = name.to_owned();
            if let Some(f) = s.get_mut(..1) {
                f.make_ascii_uppercase();
            }
            s
        }
    }
}

/// The contract a recording or segment header names, as panes name it (`ESZ26`), else its
/// product symbol.
fn contract_title(h: &lines_feed::recording::Header) -> String {
    match (h.contract, lines_feed::catalog::by_symbol(&h.product)) {
        (Some(k), Some(p)) => k.label(&p).as_str().to_owned(),
        _ => h.product.clone(),
    }
}

/// Every replay under `data_root`: its recordings (`recordings/*.lfr`) and its stored days
/// (`store-v1/<source>/<contract>/<trade date>.lseg`), newest first. A file that can't be read
/// is left out. Reads only names, sizes and headers (one per recording and per stored
/// contract).
pub fn scan_replays(data_root: &Path, zone: &DisplayTz) -> Vec<ReplayRow> {
    let mut rows = Vec::new();
    let files = |dir: &Path, ext: &str| -> Vec<(PathBuf, u64)> {
        let mut v: Vec<(PathBuf, u64)> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == ext))
            .filter_map(|e| Some((e.path(), e.metadata().ok().filter(|m| m.is_file())?.len())))
            .collect();
        v.sort();
        v
    };
    for (path, size) in files(&crate::recording::dir(data_root), "lfr") {
        let Ok(h) = lines_feed::transport::read_header(&path) else {
            continue;
        };
        let title = contract_title(&h);
        let date = when_with_year(zone, UtcMillis(h.start_wall_ms));
        let source = source_label(&h.provider);
        rows.push(ReplayRow {
            kind: ReplayKind::Recording,
            search: format!("{title} recording {source} {date}").to_lowercase(),
            detail: format!("Recording · {source} · {date} · {}", size_label(size)),
            title,
            path,
            sort: h.start_wall_ms,
        });
    }
    let store = data_root.join(crate::data_dir::STORE);
    let dirs = |dir: &Path| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        v.sort();
        v
    };
    for source in dirs(&store) {
        let source_name = source_label(
            &source
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        for contract in dirs(&source) {
            let days = files(&contract, "lseg");
            let Some(h) = days
                .iter()
                .find_map(|(p, _)| lines_feed::transport::read_header(p).ok())
            else {
                continue;
            };
            let title = contract_title(&h);
            for (path, size) in days {
                let Some(date) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(parse_trade_date)
                else {
                    continue;
                };
                let label = day_label(date);
                rows.push(ReplayRow {
                    kind: ReplayKind::StoredDay,
                    search: format!("{title} stored day {source_name} {label}").to_lowercase(),
                    detail: format!(
                        "Stored day · {source_name} · {label} · {}",
                        size_label(size)
                    ),
                    title: title.clone(),
                    path,
                    sort: date.days() * 86_400_000,
                });
            }
        }
    }
    rows.sort_by(|a, b| b.sort.cmp(&a.sort).then_with(|| a.title.cmp(&b.title)));
    rows
}

/// "Thu Nov 5, 2026 · 09:28" in the display zone (a recording's start).
fn when_with_year(z: &DisplayTz, t: UtcMillis) -> String {
    let (y, m, d, h, min, _) = z.civil(t);
    match lines_core::CivilDate::new(y as u16, m as u8, d as u8) {
        Some(c) => format!("{} · {h:02}:{min:02}", day_label(c)),
        None => when(z, t),
    }
}

/// A segment's file stem as its trade date (`2026-11-05`).
fn parse_trade_date(stem: &str) -> Option<lines_core::CivilDate> {
    let mut it = stem.splitn(3, '-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    lines_core::CivilDate::new(y, m, d)
}

/// "Thu Nov 5, 2026": a trade date (no zone: it is the exchange's date).
fn day_label(d: lines_core::CivilDate) -> String {
    format!(
        "{} {} {}, {}",
        DAYS[(d.days() + 4).rem_euclid(7) as usize],
        MONTHS[(usize::from(d.month)).clamp(1, 12) - 1],
        d.day,
        d.year
    )
}

/// The rows matching `query` (every typed word in the row's words; words that start one
/// first), as indices into `rows`.
pub fn filter_replays(rows: &[ReplayRow], query: &str) -> Vec<usize> {
    crate::search_list::matching(query, rows.iter().map(|r| r.search.as_str()))
}

/// Synthetic rows for screenshots (`--prompt replay`): never the data folder's (decision 0010).
pub fn sample_replays() -> Vec<ReplayRow> {
    let row = |kind, title: &str, detail: &str, path: &str, sort| ReplayRow {
        kind,
        title: title.to_owned(),
        search: format!("{title} {detail}")
            .to_lowercase()
            .replace(" · ", " "),
        detail: detail.to_owned(),
        path: PathBuf::from(path),
        sort,
    };
    vec![
        row(
            ReplayKind::Recording,
            "ESZ26",
            "Recording · CQG · Thu Nov 5, 2026 · 09:28 · 48.2 MB",
            "recordings/cqg-ESZ26-20261105T142800Z.lfr",
            5,
        ),
        row(
            ReplayKind::StoredDay,
            "ESZ26",
            "Stored day · Databento · Thu Nov 5, 2026 · 31.7 MB",
            "store-v1/databento/ES_2026-12/2026-11-05.lseg",
            4,
        ),
        row(
            ReplayKind::StoredDay,
            "NQZ26",
            "Stored day · Databento · Wed Nov 4, 2026 · 27.9 MB",
            "store-v1/databento/NQ_2026-12/2026-11-04.lseg",
            3,
        ),
        row(
            ReplayKind::Recording,
            "BTC/USD",
            "Recording · Coinbase · Tue Nov 3, 2026 · 20:15 · 6.4 MB",
            "recordings/coinbase-BTC-USD-20261104T011500Z.lfr",
            2,
        ),
        row(
            ReplayKind::StoredDay,
            "ESZ26",
            "Stored day · Databento · Tue Nov 3, 2026 · 30.1 MB",
            "store-v1/databento/ES_2026-12/2026-11-03.lseg",
            1,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_trading::LosingStreak;
    use lines_trading::news::{NewsAction, NewsBlackout};

    /// Open recording…: a data folder's recordings and stored days (synthetic files), newest
    /// first, each named by its contract, with its source, date and size; what can't be read
    /// is left out; typed words filter.
    #[test]
    fn the_replays_list_reads_recordings_and_stored_days() {
        use lines_core::{CivilDate, ContractKey, Month};
        use lines_feed::catalog;
        use lines_feed::disk::segment::{SegmentHeader, SegmentWriter};
        use lines_feed::recording::{Direction, Header, Writer};
        let root = lines_core::scratch::Scratch::new("replays-list");
        let es = ContractKey::monthly(catalog::ES, 2026, Month::new(12).unwrap());
        let recs = crate::recording::dir(&root);
        std::fs::create_dir_all(&recs).unwrap();
        let mut w = Writer::create(
            &recs.join("cqg-ES-20261105T142800Z.lfr"),
            &Header {
                start_wall_ms: UtcMillis::parse_iso("2026-11-05T14:28:00Z").unwrap().0,
                provider: "cqg".into(),
                protocol: "x".into(),
                product: "ES".into(),
                contract: Some(es),
                version: 3,
            },
        )
        .unwrap();
        w.write(
            Direction::FromServer,
            std::time::Duration::ZERO,
            &lines_feed::provider::Frame::binary(vec![0u8; 1500]),
        )
        .unwrap();
        w.finish().unwrap();
        std::fs::write(recs.join("broken.lfr"), b"not a recording").unwrap();
        std::fs::write(recs.join("notes.txt"), b"ignored").unwrap();
        let day = |date: CivilDate| {
            let path = root
                .join(crate::data_dir::STORE)
                .join("databento")
                .join("ES_2026-12")
                .join(format!("{date}.lseg"));
            let header = SegmentHeader {
                created_wall_ms: 0,
                source: "databento".into(),
                encoding: "lines-events-1".into(),
                product: "ES".into(),
                contract: Some(es),
                date,
            };
            let (mut w, _) = SegmentWriter::open(&path, &header, Default::default()).unwrap();
            w.append(0, b"x").unwrap();
            w.close().unwrap();
        };
        day(CivilDate::new(2026, 11, 4).unwrap());
        day(CivilDate::new(2026, 11, 6).unwrap());

        let zone = lines_core::display_tz::DisplayTz::utc();
        let rows = scan_replays(&root, &zone);
        let got: Vec<(ReplayKind, &str, &str)> = rows
            .iter()
            .map(|r| (r.kind, r.title.as_str(), r.detail.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (
                    ReplayKind::StoredDay,
                    "ESZ26",
                    "Stored day · Databento · Fri Nov 6, 2026 · 1 KB"
                ),
                (
                    ReplayKind::Recording,
                    "ESZ26",
                    "Recording · CQG · Thu Nov 5, 2026 · 14:28 · 2 KB"
                ),
                (
                    ReplayKind::StoredDay,
                    "ESZ26",
                    "Stored day · Databento · Wed Nov 4, 2026 · 1 KB"
                ),
            ]
        );
        assert!(rows[1].path.ends_with("cqg-ES-20261105T142800Z.lfr"));
        assert_eq!(filter_replays(&rows, "stored day"), [0, 2]);
        assert_eq!(filter_replays(&rows, "cqg"), [1]);
        assert_eq!(filter_replays(&rows, "wed nov"), [2]);
        assert_eq!(filter_replays(&rows, "nq"), Vec::<usize>::new());
        assert!(scan_replays(&root.join("nothing-here"), &zone).is_empty());
    }

    #[test]
    fn sizes_read_as_file_managers_show_them() {
        assert_eq!(size_label(0), "0 KB");
        assert_eq!(size_label(1), "1 KB");
        assert_eq!(size_label(820_000), "820 KB");
        assert_eq!(size_label(999_999), "1.0 MB");
        assert_eq!(size_label(12_340_000), "12.3 MB");
        assert_eq!(size_label(1_400_000_000), "1.4 GB");
    }

    /// Screenshots list synthetic rows only, and they filter like real ones.
    #[test]
    fn screenshot_rows_are_samples() {
        let rows = sample_replays();
        assert!(rows.iter().all(|r| !r.path.is_absolute()));
        assert_eq!(filter_replays(&rows, "btc"), [3]);
    }

    #[test]
    fn a_summary_names_every_rule() {
        assert_eq!(summary(&Guardrails::default()), "No guardrails");
        let g = Guardrails {
            max_trades_per_day: Some(5),
            losing_streak: Some(LosingStreak {
                losses: 3,
                cooldown_min: 15,
            }),
            max_daily_loss: Some(500),
            max_position: Some(4),
            no_entries_before_close_min: Some(10),
            news: Some(NewsBlackout::new(NewsAction::Block)),
            loss_cooldown_secs: Some(60),
            post_loss_max_qty: Some(1),
            ratchet_stops: true,
        };
        assert_eq!(
            summary(&g),
            "Max 5 trades · 3 losses → 15 min · Daily loss 500 · Position 4 · Close 10 min · Pause 60 s after a loss · Size 1 after a loss · Ratchet stops · News block ±2 min"
        );
        let one = Guardrails {
            max_trades_per_day: Some(1),
            news: Some(NewsBlackout {
                before_min: 5,
                include_medium: true,
                ..NewsBlackout::new(NewsAction::Flatten)
            }),
            ..Default::default()
        };
        assert_eq!(
            summary(&one),
            "Max 1 trade · News flatten −5/+2 min, medium too"
        );
    }

    /// A lockout shows its message first and says so in words; a looser change waiting says
    /// when it applies; an account not yet viewed says so.
    #[test]
    fn account_rows_show_lockouts_and_whats_waiting() {
        let now = Guardrails {
            max_trades_per_day: Some(5),
            ..Default::default()
        };
        let later = Guardrails::default();
        let items = guardrail_items(&[
            AccountIn {
                id: "paper",
                name: "Paper",
                badge: "PAPER",
                in_force: Some(&now),
                pending: Some(&later),
                lock: Some((
                    GuardState::Locked,
                    "Locked: max 5 trades reached, until the next trade date".into(),
                )),
            },
            AccountIn {
                id: "sim",
                name: "Dummy Sim",
                badge: "SIM",
                in_force: None,
                pending: None,
                lock: None,
            },
        ]);
        let Item::Account { state, lines, .. } = &items[0] else {
            panic!()
        };
        assert_eq!(*state, "Locked");
        assert_eq!(
            lines,
            &[
                (
                    "Locked: max 5 trades reached, until the next trade date".to_owned(),
                    true
                ),
                ("Max 5 trades".to_owned(), false),
                ("At the next trade date: No guardrails".to_owned(), false),
            ]
        );
        assert_eq!(items[0].open(), Some(Open::Account("paper".into())));
        let Item::Account { state, lines, .. } = &items[1] else {
            panic!()
        };
        assert_eq!(*state, "Active");
        assert_eq!(lines[0].0, "Waiting for the account");
        assert!(matches!(&guardrail_items(&[])[0], Item::Empty(_)));
    }

    #[test]
    fn refresh_states_read_in_words() {
        let s = lines_feed::econ::bundled();
        let now = UtcMillis::parse_iso("2026-11-09T12:00:00Z").unwrap();
        let f = |t: UtcMillis| when(&DisplayTz::utc(), t);
        let text = |r: crate::econ_ui::Refresh| crate::econ_ui::refresh_text(&r, &s, now, &f).0;
        use crate::econ_ui::Refresh;
        assert_eq!(
            text(Refresh {
                not_this_run: true,
                ..Default::default()
            }),
            "Calendar of 2026-11-07 · not refreshed in this run"
        );
        assert_eq!(
            text(Refresh {
                no_key: true,
                ..Default::default()
            }),
            "Calendar of 2026-11-07 · no refresh: FRED API key not set up"
        );
        assert_eq!(
            text(Refresh {
                running: true,
                ..Default::default()
            }),
            "Calendar of 2026-11-07 · refreshing…"
        );
        assert_eq!(
            text(Refresh {
                updated: Some(now),
                ..Default::default()
            }),
            "Calendar of 2026-11-07 · updated Mon Nov 9 12:00"
        );
    }
}
