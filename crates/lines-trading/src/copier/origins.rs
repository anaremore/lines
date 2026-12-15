//! The copier's origin journal: `copier/origins.jsonl` beside the trading file (brief B5).
//!
//! JSON Lines, append-only, in the trade journal's pattern: a header line
//! `{"copier_origins":1}`, then one [`OriginRecord`] per follower action (a copy placed,
//! refused, rejected, partly filled or of unknown outcome), so the drift view can say which
//! copy failed after a restart, when the core no longer holds the orders.
//!
//! - **Torn tail:** a last line without its newline is dropped on read ([`parse`]) and cut off
//!   before appending ([`OriginStore::open`]). A bad line elsewhere is skipped and counted.
//! - **Newer versions** are refused: the file is left as it is and nothing is written.
//! - **Pruning** keeps the newest [`KEEP_TRADE_DATES`] trade dates: the kept records are
//!   written whole to a temporary file beside it, synced, then renamed over it (a crash leaves
//!   one file or the other, never half of one).
//! - Written from the copier's own thread, never the UI's or the trading core's. Account ids
//!   stay in the user's data directory and are never logged.
//!
//! Version 1 is the first: a migration test comes with the first version bump.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use lines_core::{CivilDate, UtcMillis};
use serde::{Deserialize, Serialize};

use crate::types::{AccountId, CommandId, OrderId, time_serde};

pub const VERSION: u32 = 1;

/// Trade dates of records kept by [`OriginStore::prune`].
pub const KEEP_TRADE_DATES: usize = 30;

/// The file's path beside the trading file at `trading_file`.
pub fn path_beside(trading_file: &Path) -> PathBuf {
    trading_file
        .parent()
        .unwrap_or(Path::new("."))
        .join("copier")
        .join("origins.jsonl")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub copier_origins: u32,
}

/// The leader action a follower action copies (`fill` or `order`: the leader's order; neither
/// for the copier's own actions, a ceiling's flatten or Match leader).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaderCause {
    pub account: AccountId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill: Option<OrderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<OrderId>,
}

/// What became of a follower action.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyResult {
    Placed,
    /// Refused before anything was sent: by the copier (no mapping, not whole, paused) or by
    /// the follower's own checks (the gate, risk, prop rules, guardrails).
    Refused,
    /// Sent, and the venue refused it.
    Rejected,
    /// Ended partly filled.
    Partial,
    /// No answer: the venue may have placed it.
    Unknown,
}

/// One follower action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginRecord {
    /// The copy-origin id (one per follower action).
    pub origin: u64,
    #[serde(with = "time_serde")]
    pub at: UtcMillis,
    /// The trade date (for pruning), `YYYY-MM-DD`.
    #[serde(with = "date_serde")]
    pub date: CivilDate,
    pub group: String,
    pub leader_event: LeaderCause,
    pub follower: AccountId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orders: Vec<OrderId>,
    pub result: CopyResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

mod date_serde {
    use lines_core::CivilDate;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(d: &CivilDate, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&d.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<CivilDate, D::Error> {
        let s = String::deserialize(d)?;
        let mut it = s.split('-').map(|x| x.parse::<u32>().ok());
        let date = (|| {
            let (y, m, d) = (it.next()??, it.next()??, it.next()??);
            if it.next().is_some() {
                return None;
            }
            CivilDate::new(
                u16::try_from(y).ok()?,
                u8::try_from(m).ok()?,
                u8::try_from(d).ok()?,
            )
        })();
        date.ok_or_else(|| serde::de::Error::custom("bad date"))
    }
}

/// What an origin journal held.
#[derive(Debug, Default, PartialEq)]
pub struct Loaded {
    pub records: Vec<OriginRecord>,
    /// Bad lines skipped (not counting a torn tail).
    pub skipped: usize,
    /// The last line was incomplete and was dropped.
    pub torn: bool,
    /// Bytes up to the end of the last complete line (where appending resumes).
    pub valid_len: u64,
    /// The header's version (0: no header yet).
    pub version: u32,
}

/// Parse the file's bytes. `Err` for a garbled header or a newer version.
pub fn parse(bytes: &[u8]) -> Result<Loaded> {
    let mut out = Loaded::default();
    let mut pos = 0usize;
    let mut first = true;
    while pos < bytes.len() {
        let Some(nl) = bytes[pos..].iter().position(|&b| b == b'\n') else {
            out.torn = true;
            break;
        };
        let line = &bytes[pos..pos + nl];
        let end = pos + nl + 1;
        if first {
            let h: Header = serde_json::from_slice(line).context("copier origins header")?;
            if h.copier_origins == 0 {
                bail!("copier origins version 0 isn't a version");
            }
            if h.copier_origins > VERSION {
                bail!(
                    "copier origins version {} is newer than this build reads ({VERSION})",
                    h.copier_origins
                );
            }
            out.version = h.copier_origins;
            first = false;
        } else if !line.iter().all(u8::is_ascii_whitespace) {
            match serde_json::from_slice::<OriginRecord>(line) {
                Ok(r) => out.records.push(r),
                Err(e) => {
                    tracing::warn!("copier origins: skipped a bad line: {e}");
                    out.skipped += 1;
                }
            }
        }
        out.valid_len = end as u64;
        pos = end;
    }
    Ok(out)
}

/// Read the file; `Ok(None)` if there is none yet.
pub fn read(path: &Path) -> Result<Option<Loaded>> {
    match fs::read(path) {
        Ok(b) => parse(&b).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// The first origin id after `records` (so ids never repeat across restarts).
pub fn next_origin(records: &[OriginRecord], floor: u64) -> u64 {
    records
        .iter()
        .map(|r| r.origin.saturating_add(1))
        .max()
        .unwrap_or(floor)
        .max(floor)
}

/// The copy origin that placed `order` (after a restart, for orders the core no longer holds).
pub fn origin_of(records: &[OriginRecord], order: OrderId) -> Option<u64> {
    records
        .iter()
        .rev()
        .find(|r| r.orders.contains(&order))
        .map(|r| r.origin)
}

/// The reason the newest action for `follower` in `group` failed, if the newest one did.
pub fn last_failure(records: &[OriginRecord], group: &str, follower: &AccountId) -> Option<String> {
    let r = records
        .iter()
        .rev()
        .find(|r| crate::group::same_name(&r.group, group) && &r.follower == follower)?;
    (r.result != CopyResult::Placed).then(|| {
        let what = match r.result {
            CopyResult::Refused => "copy refused",
            CopyResult::Rejected => "copy rejected",
            CopyResult::Partial => "copy partly filled",
            CopyResult::Unknown => "copy outcome unknown",
            CopyResult::Placed => unreachable!(),
        };
        match &r.reason {
            Some(why) => format!("{what}: {why}"),
            None => what.to_owned(),
        }
    })
}

/// The open journal, appending.
pub struct OriginStore {
    path: PathBuf,
    /// `None` only while pruning swaps the file.
    file: Option<File>,
}

impl OriginStore {
    /// Open (or create) `path`: a new file gets its header; a torn tail is cut off first. A
    /// newer version is refused, and the file is left as it is.
    pub fn open(path: PathBuf) -> Result<(OriginStore, Loaded)> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        let loaded = parse(&bytes)?;
        if loaded.valid_len < bytes.len() as u64 {
            // An append-only handle can't truncate (Windows): cut with a plain write handle.
            OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_len(loaded.valid_len))
                .with_context(|| format!("cut the torn tail of {}", path.display()))?;
        }
        let file = Self::append_handle(&path)?;
        Ok((
            OriginStore {
                path,
                file: Some(file),
            },
            loaded,
        ))
    }

    fn append_handle(path: &Path) -> Result<File> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        if file.metadata()?.len() == 0 {
            let mut line = serde_json::to_vec(&Header {
                copier_origins: VERSION,
            })?;
            line.push(b'\n');
            file.write_all(&line)?;
            file.sync_data()?;
        }
        Ok(file)
    }

    /// Append records, each on its own line, then sync.
    pub fn append(&mut self, records: &[OriginRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        let file = self
            .file
            .as_mut()
            .context("the origin journal isn't open")?;
        let mut buf = Vec::new();
        for r in records {
            serde_json::to_writer(&mut buf, r)?;
            buf.push(b'\n');
        }
        file.write_all(&buf)?;
        file.sync_data()?;
        Ok(())
    }

    /// Keep only the records of the newest `keep` trade dates. Returns how many were dropped
    /// (0: the file is untouched).
    pub fn prune(&mut self, keep: usize) -> Result<usize> {
        let loaded = read(&self.path)?.unwrap_or_default();
        let dates: BTreeSet<CivilDate> = loaded.records.iter().map(|r| r.date).collect();
        let Some(&oldest_kept) = dates
            .iter()
            .rev()
            .nth(keep.max(1) - 1)
            .or_else(|| dates.first())
        else {
            return Ok(0);
        };
        let (kept, dropped): (Vec<_>, Vec<_>) = loaded
            .records
            .into_iter()
            .partition(|r| r.date >= oldest_kept);
        if dropped.is_empty() {
            return Ok(0);
        }
        let tmp = self.path.with_extension("jsonl.tmp");
        {
            let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
            let mut buf = serde_json::to_vec(&Header {
                copier_origins: VERSION,
            })?;
            buf.push(b'\n');
            for r in &kept {
                serde_json::to_writer(&mut buf, r)?;
                buf.push(b'\n');
            }
            f.write_all(&buf)?;
            f.sync_all()?;
        }
        // Windows can't rename over a file that is open: close ours first.
        self.file = None;
        let renamed = fs::rename(&tmp, &self.path);
        // Appending resumes on whichever file is there, renamed or not.
        self.file = Some(Self::append_handle(&self.path)?);
        renamed.with_context(|| format!("replace {}", self.path.display()))?;
        Ok(dropped.len())
    }
}
