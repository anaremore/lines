//! The tracked benchmark (`docs/positioning.md`, decision 0016): frame time and memory with
//! 6 charts + 2 DOMs open while their feeds run.
//!
//! `lines --bench SECONDS [--workspace NAME] [--source …] [--size WxH]` opens the workspace
//! (default `6c2d`) in a hidden window for the given time, after a 2 s warm-up. Frames are
//! demand-driven, as GPUI draws a shown window: every 8 ms (a 120 Hz vsync) a frame is drawn
//! only if some view notified since the last one (a pane, or the window itself). Each frame
//! is `Window::draw`: layout, every pane that changed since the last frame repaints (cached
//! panes replay), scene built. That is the CPU side of a frame; GPU time and presentation are
//! not included (the window is never shown). The report gives frames drawn per second, paints
//! per pane kind and the process's CPU time (all threads: feeds, indicators, UI).
//!
//! `--bench-expect-idle` asserts nothing redraws without new data or input: with a replay
//! that has finished (`--source replay --speed 0`), no frame may be drawn after the warm-up
//! (exit 3 otherwise).
//!
//! On the mock source the six charts are on two contracts (ES front month and the next), three
//! each, and the DOMs one per contract: two feeds at the mock's rate (default 5,000
//! updates/s each), so almost every frame repaints every pane. A second, identical tab stays
//! in the background: it must paint nothing (hidden tabs do no paint work), and the report
//! checks it.
//!
//! `--bench-hide-doms` runs the same workspace with its two DOMs hidden (roadmap 5b): the
//! chart columns reflow over their space, the DOMs keep their feeds, and they must paint
//! nothing.
//!
//! Memory is the process's resident set (working set on Windows) at start (before the UI
//! and the feeds) and at the end. Use a release build for numbers worth comparing.
//!
//! `--bench-json PATH` also writes the run as JSON ([`Report`]): the configuration, the frame
//! percentiles in whole microseconds (integers only, so no NaN), memory, paints, each check and
//! the exit code, for comparing runs by script. `--bench-max-p99-ms MS` is a frame budget: a
//! p99 above it fails the run (exit 4). Exit codes: 0 ok, 1 the benchmark couldn't run, 2 a
//! hidden pane or tab painted, 3 a frame was drawn while `--bench-expect-idle`, 4 over the p99
//! budget; with several failures the lowest nonzero code of 3, 2, 4 in that order wins.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::{App, AppContext};
use lines_feed::catalog::{self, Target};
use lines_feed::registry::FeedRegistry;
use lines_feed::{Source, front_month, now_utc};
use serde::Serialize;

use crate::feeds::Feeds;
use crate::layout::PaneKind;
use crate::picker_view::AppSettings;
use crate::tabstate::PaneState;
use crate::workspace::{self, Workspace};
use crate::wsdoc::{PaneDoc, TargetDoc, WorkspaceDoc};

const WARMUP: Duration = Duration::from_secs(2);
const FRAME: Duration = Duration::from_millis(8);

/// Exit codes beyond 0 (ok) and 1 (couldn't run).
pub const EXIT_HIDDEN_PAINTED: i32 = 2;
pub const EXIT_NOT_IDLE: i32 = 3;
pub const EXIT_OVER_BUDGET: i32 = 4;

/// What the command line asked of the benchmark.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub seconds: u64,
    pub hide_doms: bool,
    pub expect_idle: bool,
    /// Write the [`Report`] here as JSON.
    pub json: Option<PathBuf>,
    /// Fail (exit 4) when the frame p99 is above this many microseconds.
    pub max_p99_us: Option<u64>,
}

pub fn run(
    registry: FeedRegistry,
    ws: Workspace,
    mut doc: WorkspaceDoc,
    size: (f32, f32),
    opts: Options,
) -> Result<i32> {
    let Options {
        seconds,
        hide_doms,
        expect_idle,
        ..
    } = opts;
    let mock = matches!(ws.env.sources.primary().base.source, Source::CqgMock(_));
    if mock && doc.name == "6c2d" {
        spread_over_two_contracts(&mut doc);
    }
    if hide_doms {
        for t in &mut doc.windows[0].tabs {
            t.layout = t.layout.map(&mut |p: &PaneDoc| PaneDoc {
                state: if p.kind == PaneKind::Dom {
                    PaneState::Hidden
                } else {
                    p.state
                },
                ..p.clone()
            });
        }
        doc.normalise().map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    // The background tab: an identical copy that is never shown.
    let mut window = doc.windows[0].clone();
    let shown = window.tabs[window.active_tab].clone();
    window.tabs = vec![shown.clone(), shown];
    window.active_tab = 0;
    let charts = window.tabs[0]
        .layout
        .leaves()
        .iter()
        .filter(|p| p.kind == PaneKind::Chart)
        .count();
    let doms = window.tabs[0]
        .layout
        .leaves()
        .iter()
        .filter(|p| p.kind == PaneKind::Dom)
        .count();
    let rss_start = resident_bytes();
    let workspace_name = doc.name.clone();

    // Trading headers are part of what a DOM draws: measure them (in memory, no file).
    let trading = crate::trading::Trading::start(
        crate::trading::TradingSetup::manual(),
        registry.clone(),
        ws.env.sources.primary().base.clone(),
    );
    gpui_platform::application()
        .with_assets(crate::icons::Assets)
        .run(move |cx: &mut App| {
        // The fonts the app draws with (decision 0034), so paint and shaping are measured in
        // them.
        crate::fonts::load(cx);
        cx.set_global(Feeds(registry));
        cx.set_global(trading);
        cx.set_global(AppSettings::ephemeral());
        cx.set_global(crate::drawings_store::Drawings::ephemeral(Vec::new()));
        cx.set_global(ws);
        workspace::set_meta(&doc, cx);
        let handle = match workspace::open_doc_window(
            &window,
            Some(workspace::hidden_window("Lines (benchmark)", size)),
            cx,
        ) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("benchmark failed: {e:#}");
                std::process::exit(1);
            }
        };
        // Frame demand: a pane or the window itself notified since the last frame.
        let demand = Rc::new(Cell::new(1u64));
        let mut subscriptions = Vec::new();
        if let Ok(root) = handle.entity(cx) {
            let d = demand.clone();
            subscriptions.push(cx.observe(&root, move |_, _| d.set(d.get() + 1)));
        }
        let panes: Vec<workspace::PaneHandle> = handle
            .read(cx)
            .map(|wv| wv.panes_by_state().into_iter().map(|p| p.2).collect())
            .unwrap_or_default();
        for p in &panes {
            let d = demand.clone();
            subscriptions.push(p.on_notify(cx, move || d.set(d.get() + 1)));
        }
        cx.spawn(async move |cx| {
            let _subscriptions = subscriptions;
            let mut times: Vec<Duration> = Vec::new();
            let mut drawn_at = 0u64;
            let mut vsyncs = 0u64;
            let mut paints_at_start: Option<Vec<u64>> = None;
            let mut cpu_at_start = None;
            let start = Instant::now();
            let measure_from = start + WARMUP;
            let end = measure_from + Duration::from_secs(seconds);
            while Instant::now() < end {
                cx.background_executor().timer(FRAME).await;
                let measuring = Instant::now() >= measure_from;
                if measuring && paints_at_start.is_none() {
                    cpu_at_start = cpu_time();
                    paints_at_start =
                        Some(cx.update(|cx| panes.iter().map(|p| p.paints(cx)).collect()));
                }
                if measuring {
                    vsyncs += 1;
                }
                if demand.get() == drawn_at {
                    continue; // nothing asked for a frame: GPUI draws nothing either
                }
                drawn_at = demand.get();
                let r = cx.update_window(handle.into(), |_, window, cx| {
                    let t = Instant::now();
                    window.draw(cx).clear(cx);
                    t.elapsed()
                });
                match r {
                    Ok(dt) if measuring => times.push(dt),
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("benchmark failed: {e:#}");
                        std::process::exit(1);
                    }
                }
            }
            let cpu = cpu_at_start.zip(cpu_time()).map(|(a, b)| b.saturating_sub(a));
            let measured = measure_from.elapsed().as_secs_f64();
            let start_paints = paints_at_start.unwrap_or_default();
            let mut by_kind: Vec<(PaneKind, u64)> = Vec::new();
            cx.update(|cx| {
                for (i, p) in panes.iter().enumerate() {
                    let n = p.paints(cx) - start_paints.get(i).copied().unwrap_or(0);
                    match by_kind.iter_mut().find(|k| k.0 == p.kind()) {
                        Some(k) => k.1 += n,
                        None => by_kind.push((p.kind(), n)),
                    }
                }
            });
            let frames = times.len();
            println!(
                "frames drawn (demand-driven, 8 ms vsync): {frames} of {vsyncs} = {:.1} frames/s; pane paints/s: {}; process CPU: {}",
                frames as f64 / measured,
                by_kind
                    .iter()
                    .map(|(k, n)| format!("{k:?} {:.1}", *n as f64 / measured))
                    .collect::<Vec<_>>()
                    .join(", "),
                cpu.map_or_else(
                    || "n/a".to_owned(),
                    |c| format!("{:.1}% of one core", c.as_secs_f64() / measured * 100.0)
                ),
            );
            let idle_ok = expect_idle.then_some(frames == 0);
            if let Some(ok) = idle_ok {
                println!(
                    "idle check: {}",
                    if ok {
                        "ok: no frame drawn without new data or input"
                    } else {
                        "FAIL: frames drawn while idle"
                    }
                );
            }
            // (tab, state, paints) for every pane.
            let paints: Vec<(usize, PaneState, u64)> = cx.update(|cx| {
                let panes: Vec<(usize, PaneState, workspace::PaneHandle)> = handle
                    .read(cx)
                    .map(|wv| wv.panes_by_state())
                    .unwrap_or_default();
                panes
                    .into_iter()
                    .map(|(t, s, h)| (t, s, h.paints(cx)))
                    .collect()
            });
            let shown: u64 = paints
                .iter()
                .filter(|(t, s, _)| *t == 0 && s.is_shown())
                .map(|p| p.2)
                .sum();
            let hidden_in_tab: Vec<u64> = paints
                .iter()
                .filter(|(t, s, _)| *t == 0 && !s.is_shown())
                .map(|p| p.2)
                .collect();
            let background: u64 = paints.iter().filter(|(t, _, _)| *t > 0).map(|p| p.2).sum();
            let rss_end = resident_bytes();
            report(
                &times,
                seconds,
                size,
                charts,
                doms,
                rss_start,
                rss_end,
                Paints {
                    shown,
                    hidden_in_tab: &hidden_in_tab,
                    background,
                },
            );
            let frame_us = FrameSummary::of(&times);
            let within_budget = within_budget(frame_us.p99_us, opts.max_p99_us);
            if let (Some(ok), Some(max)) = (within_budget, opts.max_p99_us) {
                println!(
                    "p99 budget {}: {}",
                    fmt_ms(max),
                    if ok {
                        format!("ok (p99 {})", fmt_ms(frame_us.p99_us))
                    } else {
                        format!("FAIL: p99 {} is over it", fmt_ms(frame_us.p99_us))
                    }
                );
            }
            let hidden_panes_paints: u64 = hidden_in_tab.iter().sum();
            let code = exit_code(Checks {
                hidden_tab_ok: background == 0,
                hidden_panes_ok: hidden_panes_paints == 0,
                idle_ok,
                within_budget,
            });
            if let Some(path) = &opts.json {
                let r = Report {
                    schema: REPORT_SCHEMA,
                    lines_version: env!("CARGO_PKG_VERSION"),
                    build: if cfg!(debug_assertions) {
                        "debug"
                    } else {
                        "release"
                    },
                    os: std::env::consts::OS,
                    arch: std::env::consts::ARCH,
                    workspace: &workspace_name,
                    charts,
                    doms,
                    doms_hidden: hide_doms,
                    width_px: size.0.round() as u32,
                    height_px: size.1.round() as u32,
                    warmup_seconds: WARMUP.as_secs(),
                    seconds,
                    vsyncs,
                    frame_us,
                    rss_start_bytes: rss_start,
                    rss_end_bytes: rss_end,
                    paints: PaintCounts {
                        shown,
                        hidden_panes: hidden_panes_paints,
                        hidden_tab: background,
                    },
                    max_p99_us: opts.max_p99_us,
                    checks: Checks {
                        hidden_tab_ok: background == 0,
                        hidden_panes_ok: hidden_panes_paints == 0,
                        idle_ok,
                        within_budget,
                    },
                    exit_code: code,
                };
                if let Err(e) = std::fs::write(path, r.to_json()) {
                    eprintln!("benchmark: can't write {}: {e}", path.display());
                    std::process::exit(1);
                }
                println!("report written to {}", path.display());
            }
            std::process::exit(code);
        })
        .detach();
    });
    Ok(1)
}

/// Charts 0-2 and DOM 0 on the front month, the rest on the next contract (the mock serves
/// every ES contract).
fn spread_over_two_contracts(doc: &mut WorkspaceDoc) {
    let Some(es) = catalog::get(catalog::ES) else {
        return;
    };
    let Some(front) = front_month(&es, None) else {
        return;
    };
    let today = lines_core::CivilDate::from_utc(now_utc());
    let Some(next) = es.contracts_from(today).find(|k| *k > front) else {
        return;
    };
    let (a, b) = (
        TargetDoc::from_target(&Target::Contract(front)),
        TargetDoc::from_target(&Target::Contract(next)),
    );
    let (mut charts, mut doms) = (0, 0);
    let tab = &mut doc.windows[0].tabs[0];
    tab.layout = tab.layout.map(&mut |p| {
        let mut p = p.clone();
        let n = match p.kind {
            PaneKind::Chart => {
                charts += 1;
                charts
            }
            PaneKind::Dom => {
                doms += 1;
                doms * 3
            }
            PaneKind::Tape
            | PaneKind::Journal
            | PaneKind::Strategies
            | PaneKind::Chain
            | PaneKind::Positions
            | PaneKind::Calendar => 1,
        };
        p.target = Some(if n <= 3 { a.clone() } else { b.clone() });
        p
    });
}

/// The JSON report's layout version: bump it when a field changes meaning or goes away.
pub const REPORT_SCHEMA: u32 = 1;

/// Frame CPU times in whole microseconds: integers, so a report never holds NaN or depends on
/// float formatting. Percentiles pick the sample at `round((n - 1) × p)` of the sorted times,
/// as the printed report does; all zero when no frame was drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FrameSummary {
    pub frames: u64,
    pub mean_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub over_8ms: u64,
    pub over_16ms: u64,
}

impl FrameSummary {
    pub fn of(times: &[Duration]) -> FrameSummary {
        let mut us: Vec<u64> = times
            .iter()
            .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
            .collect();
        us.sort_unstable();
        let n = us.len() as u64;
        if n == 0 {
            return FrameSummary::default();
        }
        let sum: u128 = us.iter().map(|&u| u128::from(u)).sum();
        FrameSummary {
            frames: n,
            mean_us: (sum / u128::from(n)) as u64,
            p50_us: percentile_us(&us, 500),
            p95_us: percentile_us(&us, 950),
            p99_us: percentile_us(&us, 990),
            max_us: us[us.len() - 1],
            over_8ms: us.iter().filter(|&&u| u > 8_000).count() as u64,
            over_16ms: us.iter().filter(|&&u| u > 16_000).count() as u64,
        }
    }
}

/// The sample at `round((n - 1) × permille / 1000)` of `sorted` (ascending); 0 when empty.
fn percentile_us(sorted: &[u64], permille: u64) -> u64 {
    let Some(last) = sorted.len().checked_sub(1) else {
        return 0;
    };
    let i = (last as u64 * permille + 500) / 1000;
    sorted[(i as usize).min(last)]
}

/// Whether `p99_us` keeps to the budget (at or under it); `None` without a budget.
pub fn within_budget(p99_us: u64, max_p99_us: Option<u64>) -> Option<bool> {
    max_p99_us.map(|max| p99_us <= max)
}

/// `--bench-max-p99-ms`: milliseconds with up to three decimals ("8", "4.5", "0.250"), in
/// microseconds. Parsed as text, never through a float; must be above zero.
pub fn parse_ms_budget(s: &str) -> Result<u64, String> {
    let bad =
        || format!("expected milliseconds above 0 with up to 3 decimals, like 8 or 4.5: {s:?}");
    let (whole, frac) = s.trim().split_once('.').unwrap_or((s.trim(), ""));
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && frac.is_empty()) || !digits(whole) || !digits(frac) || frac.len() > 3 {
        return Err(bad());
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| bad())?
    };
    let frac: u64 = format!("{frac:0<3}").parse().map_err(|_| bad())?;
    let us = whole
        .checked_mul(1000)
        .and_then(|w| w.checked_add(frac))
        .ok_or_else(bad)?;
    if us == 0 {
        return Err(bad());
    }
    Ok(us)
}

/// Microseconds as milliseconds with three decimals, without floats.
fn fmt_ms(us: u64) -> String {
    format!("{}.{:03} ms", us / 1000, us % 1000)
}

/// The run's checks: `None` for one that wasn't asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Checks {
    /// The background tab painted nothing.
    pub hidden_tab_ok: bool,
    /// The shown tab's hidden panes painted nothing.
    pub hidden_panes_ok: bool,
    /// `--bench-expect-idle`: no frame was drawn.
    pub idle_ok: Option<bool>,
    /// `--bench-max-p99-ms`: the p99 kept to the budget.
    pub within_budget: Option<bool>,
}

/// The exit code for the checks: an idle failure first, then paint work where none may be,
/// then the budget.
pub fn exit_code(c: Checks) -> i32 {
    if c.idle_ok == Some(false) {
        EXIT_NOT_IDLE
    } else if !c.hidden_tab_ok || !c.hidden_panes_ok {
        EXIT_HIDDEN_PAINTED
    } else if c.within_budget == Some(false) {
        EXIT_OVER_BUDGET
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PaintCounts {
    /// Paints by the shown tab's shown panes.
    pub shown: u64,
    /// Paints by the shown tab's hidden panes (must be 0).
    pub hidden_panes: u64,
    /// Paints by the background tab (must be 0).
    pub hidden_tab: u64,
}

/// `--bench-json`: one run, fields in a fixed order, integers and plain strings only.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Report<'a> {
    pub schema: u32,
    pub lines_version: &'a str,
    /// "release" or "debug".
    pub build: &'a str,
    pub os: &'a str,
    pub arch: &'a str,
    pub workspace: &'a str,
    pub charts: usize,
    pub doms: usize,
    pub doms_hidden: bool,
    /// Window size in logical pixels.
    pub width_px: u32,
    pub height_px: u32,
    pub warmup_seconds: u64,
    pub seconds: u64,
    /// 8 ms ticks measured; `frame_us.frames` of them drew a frame.
    pub vsyncs: u64,
    pub frame_us: FrameSummary,
    /// Resident set (working set on Windows); null when the platform doesn't say.
    pub rss_start_bytes: Option<u64>,
    pub rss_end_bytes: Option<u64>,
    pub paints: PaintCounts,
    pub max_p99_us: Option<u64>,
    pub checks: Checks,
    pub exit_code: i32,
}

impl Report<'_> {
    /// Pretty-printed JSON with a trailing newline; the same report gives the same bytes.
    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("plain fields serialize");
        s.push('\n');
        s
    }
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i].as_secs_f64() * 1e3
}

/// Frames painted by the shown panes, by each hidden pane of the shown tab, and by the
/// background tab.
struct Paints<'a> {
    shown: u64,
    hidden_in_tab: &'a [u64],
    background: u64,
}

#[allow(clippy::too_many_arguments)]
fn report(
    times: &[Duration],
    seconds: u64,
    size: (f32, f32),
    charts: usize,
    doms: usize,
    rss_start: Option<u64>,
    rss_end: Option<u64>,
    paints: Paints,
) {
    let mut sorted = times.to_vec();
    sorted.sort();
    let mean = if sorted.is_empty() {
        0.0
    } else {
        sorted.iter().map(|d| d.as_secs_f64()).sum::<f64>() / sorted.len() as f64 * 1e3
    };
    let over_8 = sorted.iter().filter(|d| d.as_secs_f64() > 0.008).count();
    let over_16 = sorted.iter().filter(|d| d.as_secs_f64() > 0.016).count();
    let mb = |b: Option<u64>| {
        b.map_or_else(
            || "n/a".to_owned(),
            |b| format!("{:.1} MB", b as f64 / 1048576.0),
        )
    };
    println!(
        "benchmark: {charts} charts + {doms} DOMs{}, {}x{} logical px, {seconds} s after a {} s warm-up ({})",
        if paints.hidden_in_tab.is_empty() {
            ""
        } else {
            " (DOMs hidden)"
        },
        size.0,
        size.1,
        WARMUP.as_secs(),
        if cfg!(debug_assertions) {
            "DEBUG build: use --release for real numbers"
        } else {
            "release build"
        },
    );
    println!(
        "frame CPU time (Window::draw): n={}  mean {mean:.2} ms  p50 {:.2}  p95 {:.2}  p99 {:.2}  max {:.2} ms  >8 ms: {over_8}  >16 ms: {over_16}",
        sorted.len(),
        percentile(&sorted, 0.50),
        percentile(&sorted, 0.95),
        percentile(&sorted, 0.99),
        percentile(&sorted, 1.0),
    );
    println!(
        "resident memory: {} at start (no UI, no feeds), {} at the end (workspace open, feeds running)",
        mb(rss_start),
        mb(rss_end)
    );
    if !paints.hidden_in_tab.is_empty() {
        let n = paints.hidden_in_tab.len();
        let sum: u64 = paints.hidden_in_tab.iter().sum();
        println!(
            "hidden panes in the shown tab: {n}, {sum} paints ({})",
            if sum == 0 {
                "ok: hidden panes do no paint work"
            } else {
                "FAIL: hidden panes painted"
            }
        );
    }
    println!(
        "pane paints: {} by shown panes, {} in the background tab ({})",
        paints.shown,
        paints.background,
        if paints.background == 0 {
            "ok: hidden tabs do no paint work"
        } else {
            "FAIL: hidden tab painted"
        }
    );
}

/// CPU time used by the whole process so far (user + kernel, all threads).
pub fn cpu_time() -> Option<Duration> {
    #[cfg(windows)]
    {
        win::cpu_time()
    }
    #[cfg(target_os = "linux")]
    {
        // utime and stime: fields 14 and 15 of /proc/self/stat, in clock ticks (100 Hz).
        let s = std::fs::read_to_string("/proc/self/stat").ok()?;
        let rest = &s[s.rfind(')')? + 2..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
        Some(Duration::from_millis(ticks * 10))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

/// The process's resident memory in bytes, if the platform tells us.
pub fn resident_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        win::working_set()
    }
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        let kb: u64 = s
            .lines()
            .find(|l| l.starts_with("VmRSS:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()?;
        Some(kb * 1024)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        // macOS and others: ask `ps` (resident set in KiB).
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .ok()?;
        let kb: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(kb * 1024)
    }
}

#[cfg(windows)]
mod win {
    /// `PROCESS_MEMORY_COUNTERS` (psapi.h).
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
        fn GetProcessTimes(
            process: isize,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
    }

    /// Kernel + user time of every thread so far.
    pub fn cpu_time() -> Option<std::time::Duration> {
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: four writable FILETIMEs (u64, 100 ns units, same layout); the pseudo-handle
        // from GetCurrentProcess needs no closing.
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        (ok != 0).then(|| std::time::Duration::from_nanos((k + u) * 100))
    }

    pub fn working_set() -> Option<u64> {
        let mut c = Counters {
            cb: std::mem::size_of::<Counters>() as u32,
            ..Default::default()
        };
        // SAFETY: `c` is a correctly sized, writable PROCESS_MEMORY_COUNTERS and `cb` says so;
        // the pseudo-handle from GetCurrentProcess needs no closing.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        (ok != 0).then_some(c.working_set_size as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cpu_time() {
        if cfg!(any(windows, target_os = "linux")) {
            assert!(cpu_time().is_some());
        }
    }

    #[test]
    fn reads_resident_memory() {
        let b = resident_bytes().expect("platform reports resident memory");
        assert!(b > 1024 * 1024, "{b}");
    }

    fn us(v: &[u64]) -> Vec<Duration> {
        v.iter().map(|&u| Duration::from_micros(u)).collect()
    }

    #[test]
    fn frame_summary_of_synthetic_times() {
        // 1..=100 ms in a shuffled order: the percentiles pick from the sorted samples.
        let mut v: Vec<u64> = (1..=100).map(|i| i * 1000).collect();
        v.reverse();
        v.swap(3, 70);
        let s = FrameSummary::of(&us(&v));
        assert_eq!(
            s,
            FrameSummary {
                frames: 100,
                mean_us: 50_500,
                p50_us: 51_000, // round(99 × 0.5) = 50 (index), the 51st sample
                p95_us: 95_000, // round(94.05) = 94
                p99_us: 99_000, // round(98.01) = 98
                max_us: 100_000,
                over_8ms: 92,
                over_16ms: 84,
            }
        );
        // Agrees with the printed report's float percentiles.
        let mut sorted = us(&v);
        sorted.sort();
        for (p, got) in [(0.50, s.p50_us), (0.95, s.p95_us), (0.99, s.p99_us)] {
            assert_eq!((percentile(&sorted, p) * 1000.0).round() as u64, got);
        }
    }

    #[test]
    fn frame_summary_edges() {
        assert_eq!(FrameSummary::of(&[]), FrameSummary::default());
        let one = FrameSummary::of(&us(&[1234]));
        assert_eq!(
            (one.frames, one.p50_us, one.p99_us, one.max_us, one.mean_us),
            (1, 1234, 1234, 1234, 1234)
        );
        // Exactly 8 ms is not over 8 ms; sub-microsecond parts are dropped.
        let s = FrameSummary::of(&[
            Duration::from_nanos(8_000_999),
            Duration::from_micros(8_001),
        ]);
        assert_eq!((s.over_8ms, s.max_us), (1, 8_001));
        // One slow frame in 100 samples is the max, not the p99 (index 98); in 50 samples it
        // is the p99 too (index round(49 × 0.99) = 49, the last).
        let mut v = vec![2_000u64; 99];
        v.push(40_000);
        assert_eq!(FrameSummary::of(&us(&v)).p99_us, 2_000);
        assert_eq!(FrameSummary::of(&us(&v[50..])).p99_us, 40_000);
    }

    #[test]
    fn the_budget_is_inclusive() {
        assert_eq!(within_budget(8_000, None), None);
        assert_eq!(within_budget(8_000, Some(8_000)), Some(true));
        assert_eq!(within_budget(8_001, Some(8_000)), Some(false));
        assert_eq!(within_budget(0, Some(1)), Some(true));
    }

    #[test]
    fn budget_milliseconds_parse_without_floats() {
        assert_eq!(parse_ms_budget("8"), Ok(8_000));
        assert_eq!(parse_ms_budget("4.5"), Ok(4_500));
        assert_eq!(parse_ms_budget("0.250"), Ok(250));
        assert_eq!(parse_ms_budget(".5"), Ok(500));
        assert_eq!(parse_ms_budget("16."), Ok(16_000));
        for bad in [
            "",
            ".",
            "0",
            "0.000",
            "-1",
            "1.2345",
            "NaN",
            "inf",
            "1e3",
            "8 ms",
            "1.2.3",
            "99999999999999999999",
        ] {
            assert!(parse_ms_budget(bad).is_err(), "{bad:?}");
        }
        assert_eq!(fmt_ms(4_500), "4.500 ms");
        assert_eq!(fmt_ms(16_007), "16.007 ms");
    }

    #[test]
    fn exit_codes_rank_the_failures() {
        let ok = Checks {
            hidden_tab_ok: true,
            hidden_panes_ok: true,
            idle_ok: None,
            within_budget: None,
        };
        assert_eq!(exit_code(ok), 0);
        let with_budget = Checks {
            idle_ok: Some(true),
            within_budget: Some(true),
            ..ok
        };
        assert_eq!(exit_code(with_budget), 0);
        let over = Checks {
            within_budget: Some(false),
            ..ok
        };
        assert_eq!(exit_code(over), EXIT_OVER_BUDGET);
        let painted = Checks {
            hidden_panes_ok: false,
            ..over
        };
        assert_eq!(exit_code(painted), EXIT_HIDDEN_PAINTED);
        let tab_painted = Checks {
            hidden_tab_ok: false,
            ..over
        };
        assert_eq!(exit_code(tab_painted), EXIT_HIDDEN_PAINTED);
        let busy = Checks {
            idle_ok: Some(false),
            ..painted
        };
        assert_eq!(exit_code(busy), EXIT_NOT_IDLE);
    }

    fn sample_report(frames: &[u64]) -> (FrameSummary, Checks) {
        let frame_us = FrameSummary::of(&us(frames));
        let within = within_budget(frame_us.p99_us, Some(8_000));
        let checks = Checks {
            hidden_tab_ok: true,
            hidden_panes_ok: true,
            idle_ok: None,
            within_budget: within,
        };
        (frame_us, checks)
    }

    #[test]
    fn the_json_report_is_deterministic_integers() {
        let (frame_us, checks) = sample_report(&[3_000, 1_000, 9_000, 2_000]);
        let r = Report {
            schema: REPORT_SCHEMA,
            lines_version: "0.0.0-test",
            build: "release",
            os: "windows",
            arch: "x86_64",
            workspace: "6c2d",
            charts: 6,
            doms: 2,
            doms_hidden: false,
            width_px: 1280,
            height_px: 800,
            warmup_seconds: 2,
            seconds: 20,
            vsyncs: 2_500,
            frame_us,
            rss_start_bytes: Some(50_000_000),
            rss_end_bytes: None,
            paints: PaintCounts {
                shown: 400,
                hidden_panes: 0,
                hidden_tab: 0,
            },
            max_p99_us: Some(8_000),
            checks,
            exit_code: exit_code(checks),
        };
        let json = r.to_json();
        assert_eq!(json, r.clone().to_json(), "same report, same bytes");
        assert!(json.ends_with("}\n"));
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["schema"], 1);
        assert_eq!(v["frame_us"]["frames"], 4);
        assert_eq!(v["frame_us"]["p50_us"], 3_000); // round(1.5) = 2: [1, 2, 3, 9] ms
        assert_eq!(v["frame_us"]["p99_us"], 9_000);
        assert_eq!(v["frame_us"]["mean_us"], 3_750);
        assert_eq!(v["paints"]["hidden_tab"], 0);
        assert_eq!(v["rss_end_bytes"], serde_json::Value::Null);
        assert_eq!(v["checks"]["within_budget"], false);
        assert_eq!(v["checks"]["idle_ok"], serde_json::Value::Null);
        assert_eq!(v["exit_code"], EXIT_OVER_BUDGET);
        // Fields in declaration order, so diffs of two reports line up.
        let at = |k: &str| json.find(&format!("\"{k}\"")).unwrap();
        assert!(at("schema") < at("lines_version") && at("checks") < at("exit_code"));
        assert!(json.starts_with("{\n  \"schema\": 1,"), "{json}");
        // No float anywhere: every number is an integer.
        fn no_floats(v: &serde_json::Value) -> bool {
            match v {
                serde_json::Value::Number(n) => n.is_i64() || n.is_u64(),
                serde_json::Value::Array(a) => a.iter().all(no_floats),
                serde_json::Value::Object(o) => o.values().all(no_floats),
                _ => true,
            }
        }
        assert!(no_floats(&v), "{json}");
    }

    #[test]
    fn bench_spreads_over_two_contracts() {
        let mut doc = WorkspaceDoc::bench();
        spread_over_two_contracts(&mut doc);
        let leaves = doc.windows[0].tabs[0].layout.leaves();
        let targets: Vec<_> = leaves.iter().map(|p| p.target.clone().unwrap()).collect();
        let distinct: std::collections::HashSet<_> =
            targets.iter().map(|t| format!("{t:?}")).collect();
        assert_eq!(distinct.len(), 2);
    }
}
