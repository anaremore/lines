//! Auto session levels (roadmap 10a): the prior day's high, low and close, the overnight high
//! and low, the session and RTH opens, and the opening range's high and low, each an exact
//! traded price (`Price`), from the product's sessions calendar and the store's base bars (the
//! stitched 1-minute series), never hard-coded times.
//!
//! - **Current trade date:** the ETH session holding the newest bar (else the next one).
//! - **Prior day (PDH, PDL, PDC):** the prior trade date's RTH session where the product has
//!   RTH, else its ETH session; the close is its last bar's close.
//! - **Overnight (ONH, ONL):** the current trade date's ETH open to its RTH open, only where
//!   the product has a distinct RTH; running until RTH opens.
//! - **Opens:** the first bar's open in the current ETH session (`ETH Open`, or `Open` without
//!   RTH) and in its RTH session (`RTH Open`).
//! - **Opening range (ORH, ORL):** the first 5, 15 or 30 minutes from the RTH open (the
//!   session open without RTH); drawn only once complete (a bar at or after its end exists).
//!
//! **Partial, never presented as complete** (`docs/design.md` §7): a level whose window opens
//! before the first bar the store holds is flagged [`Level::partial`] (the window's history
//! isn't all there); the chart says so on its tag and in the legend. A window with no bars at
//! all gives no level.
//!
//! Pure and allocation-free ([`compute`]; calendar queries don't allocate,
//! `lines-core/tests/no_alloc.rs`).

use serde::{Deserialize, Serialize};

use lines_core::sessions::{Session, SessionCalendar, SessionKind};
use lines_core::{Bar, Price, UtcMillis};

/// Which levels a chart shows; every group on and a 15-minute opening range by default.
/// Every field is optional in files.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionLevelsSpec {
    /// Prior day high, low, close.
    #[serde(skip_serializing_if = "yes")]
    pub prior: bool,
    /// Overnight high, low.
    #[serde(skip_serializing_if = "yes")]
    pub overnight: bool,
    /// ETH and RTH opens.
    #[serde(skip_serializing_if = "yes")]
    pub open: bool,
    /// Opening range high, low.
    #[serde(skip_serializing_if = "yes")]
    pub range: bool,
    /// The opening range's minutes: 5, 15 or 30 (others read as the nearest).
    #[serde(skip_serializing_if = "SessionLevelsSpec::default_range")]
    pub range_min: u8,
}

fn yes(b: &bool) -> bool {
    *b
}

impl Default for SessionLevelsSpec {
    fn default() -> Self {
        SessionLevelsSpec {
            prior: true,
            overnight: true,
            open: true,
            range: true,
            range_min: 15,
        }
    }
}

impl SessionLevelsSpec {
    /// The opening range lengths offered (minutes).
    pub const RANGES: [u8; 3] = [5, 15, 30];

    fn default_range(m: &u8) -> bool {
        *m == 15
    }

    /// The opening range's length in minutes, one of [`Self::RANGES`].
    pub fn range_minutes(&self) -> u8 {
        match self.range_min {
            0..=9 => 5,
            10..=22 => 15,
            _ => 30,
        }
    }

    /// Whether `group` is shown.
    pub fn shows(&self, group: LevelGroup) -> bool {
        match group {
            LevelGroup::Prior => self.prior,
            LevelGroup::Overnight => self.overnight,
            LevelGroup::Open => self.open,
            LevelGroup::Range => self.range,
        }
    }

    pub fn set(&mut self, group: LevelGroup, on: bool) {
        match group {
            LevelGroup::Prior => self.prior = on,
            LevelGroup::Overnight => self.overnight = on,
            LevelGroup::Open => self.open = on,
            LevelGroup::Range => self.range = on,
        }
    }
}

/// A group of levels (one switch and one style part each).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum LevelGroup {
    Prior,
    Overnight,
    Open,
    Range,
}

impl LevelGroup {
    pub const ALL: [LevelGroup; 4] = [
        LevelGroup::Prior,
        LevelGroup::Overnight,
        LevelGroup::Open,
        LevelGroup::Range,
    ];

    /// Its name in the Studies menu.
    pub fn label(self) -> &'static str {
        match self {
            LevelGroup::Prior => "Prior day",
            LevelGroup::Overnight => "Overnight",
            LevelGroup::Open => "Opens",
            LevelGroup::Range => "Opening range",
        }
    }

    /// Its bit in [`Levels::no_history`].
    pub fn bit(self) -> u8 {
        match self {
            LevelGroup::Prior => 1,
            LevelGroup::Overnight => 2,
            LevelGroup::Open => 4,
            LevelGroup::Range => 8,
        }
    }

    /// Its name in the legend's lists ("partial: prior day, overnight").
    pub fn short(self) -> &'static str {
        match self {
            LevelGroup::Prior => "prior day",
            LevelGroup::Overnight => "overnight",
            LevelGroup::Open => "opens",
            LevelGroup::Range => "opening range",
        }
    }
}

/// One level.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum LevelKind {
    Pdh,
    Pdl,
    Pdc,
    Onh,
    Onl,
    EthOpen,
    RthOpen,
    Orh,
    Orl,
}

impl LevelKind {
    pub const ALL: [LevelKind; 9] = [
        LevelKind::Pdh,
        LevelKind::Pdl,
        LevelKind::Pdc,
        LevelKind::Onh,
        LevelKind::Onl,
        LevelKind::EthOpen,
        LevelKind::RthOpen,
        LevelKind::Orh,
        LevelKind::Orl,
    ];

    pub fn group(self) -> LevelGroup {
        match self {
            LevelKind::Pdh | LevelKind::Pdl | LevelKind::Pdc => LevelGroup::Prior,
            LevelKind::Onh | LevelKind::Onl => LevelGroup::Overnight,
            LevelKind::EthOpen | LevelKind::RthOpen => LevelGroup::Open,
            LevelKind::Orh | LevelKind::Orl => LevelGroup::Range,
        }
    }

    /// Its tag's name; `rth`: the product has RTH (else the session's open is just "Open").
    pub fn label(self, rth: bool) -> &'static str {
        match self {
            LevelKind::Pdh => "PDH",
            LevelKind::Pdl => "PDL",
            LevelKind::Pdc => "PDC",
            LevelKind::Onh => "ONH",
            LevelKind::Onl => "ONL",
            LevelKind::EthOpen if rth => "ETH Open",
            LevelKind::EthOpen => "Open",
            LevelKind::RthOpen => "RTH Open",
            LevelKind::Orh => "ORH",
            LevelKind::Orl => "ORL",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// One computed level.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Level {
    pub kind: LevelKind,
    /// The traded price (a bar's high, low, open or close: on the tick grid).
    pub price: Price,
    /// Drawn from here to the newest bar: the start of the window it summarizes, or the
    /// current session's open for the prior day's.
    pub since: UtcMillis,
    /// Its window opens before the first bar held: not the whole window.
    pub partial: bool,
}

/// Every level of the current trade date, by [`LevelKind`] (`None`: not shown, or no data).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Levels {
    pub list: [Option<Level>; 9],
    /// Groups whose window has begun but whose levels the bars held can't give (no bars in
    /// it, or an open before the first bar held), by [`LevelGroup::bit`]: missing history,
    /// never "not yet".
    pub no_history: u8,
}

impl Levels {
    pub fn get(&self, k: LevelKind) -> Option<&Level> {
        self.list[k.index()].as_ref()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Level> {
        self.list.iter().flatten()
    }

    /// Whether `group`'s window has begun with no history to give its levels.
    pub fn no_history(&self, group: LevelGroup) -> bool {
        self.no_history & group.bit() != 0
    }

    /// Whether any shown level of `group` is partial.
    pub fn partial(&self, group: LevelGroup) -> bool {
        self.iter().any(|l| l.group_is(group) && l.partial)
    }

    fn put(&mut self, l: Level) {
        self.list[l.kind.index()] = Some(l);
    }
}

impl Level {
    fn group_is(&self, g: LevelGroup) -> bool {
        self.kind.group() == g
    }
}

/// The bars in `[from, to)` (sorted by time).
fn window(bars: &[Bar], from: UtcMillis, to: UtcMillis) -> &[Bar] {
    let a = bars.partition_point(|b| b.time < from);
    let z = bars.partition_point(|b| b.time < to);
    &bars[a..z.max(a)]
}

/// High and low of `bars` (`None`: empty).
fn high_low(bars: &[Bar]) -> Option<(Price, Price)> {
    let first = bars.first()?;
    Some(bars.iter().fold((first.high, first.low), |(h, l), b| {
        (h.max(b.high), l.min(b.low))
    }))
}

/// The trade date before `s`'s with a `kind` session (holidays and weekends skipped).
fn prior_session(cal: &SessionCalendar, s: &Session, kind: SessionKind) -> Option<Session> {
    let mut d = s.trade_date;
    for _ in 0..14 {
        d = d.add_days(-1);
        if let Some(p) = cal.session(d, kind) {
            return Some(p);
        }
    }
    None
}

/// The levels `spec` shows for the current trade date of `bars` (the base series, sorted by
/// time), from `cal`. Allocation-free.
pub fn compute(cal: &SessionCalendar, bars: &[Bar], spec: &SessionLevelsSpec) -> Levels {
    let mut out = Levels::default();
    let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
        return out;
    };
    let (held_from, now) = (first.time, last.time);
    let Some(cur) = cal.next_session(now, SessionKind::Eth) else {
        return out;
    };
    let rth = if cal.has_rth() {
        cal.session(cur.trade_date, SessionKind::Rth)
    } else {
        None
    };
    let partial = |open: UtcMillis| held_from > open;
    if spec.prior {
        let kind = if cal.has_rth() {
            SessionKind::Rth
        } else {
            SessionKind::Eth
        };
        if let Some(p) = prior_session(cal, &cur, kind) {
            let w = window(bars, p.open, p.close);
            if w.is_empty() {
                out.no_history |= LevelGroup::Prior.bit();
            }
            if let (Some((h, l)), Some(c)) = (high_low(w), w.last()) {
                let partial = partial(p.open);
                for (kind, price) in [
                    (LevelKind::Pdh, h),
                    (LevelKind::Pdl, l),
                    (LevelKind::Pdc, c.close),
                ] {
                    out.put(Level {
                        kind,
                        price,
                        since: cur.open,
                        partial,
                    });
                }
            }
        }
    }
    if spec.overnight
        && let Some(r) = rth.filter(|r| cur.open < r.open)
        && cur.open <= now
    {
        match high_low(window(bars, cur.open, r.open)) {
            Some((h, l)) => {
                for (kind, price) in [(LevelKind::Onh, h), (LevelKind::Onl, l)] {
                    out.put(Level {
                        kind,
                        price,
                        since: cur.open,
                        partial: partial(cur.open),
                    });
                }
            }
            None => out.no_history |= LevelGroup::Overnight.bit(),
        }
    }
    if spec.open {
        for (kind, s) in [(LevelKind::EthOpen, Some(cur)), (LevelKind::RthOpen, rth)] {
            let Some(s) = s.filter(|s| s.open <= now) else {
                continue;
            };
            // An open is one price: from a bar at the window's start or not at all (the first
            // bar held after it opened is not its open).
            match window(bars, s.open, s.close).first() {
                Some(b) if !partial(s.open) => out.put(Level {
                    kind,
                    price: b.open,
                    since: s.open,
                    partial: false,
                }),
                _ => out.no_history |= LevelGroup::Open.bit(),
            }
        }
    }
    // The opening range: from the RTH open, or the session's for a product without RTH (a
    // trade date with no RTH session has none).
    let range_open = match rth {
        Some(r) => Some(r.open),
        None if !cal.has_rth() => Some(cur.open),
        None => None,
    };
    if spec.range
        && let Some(o) = range_open
    {
        let end = UtcMillis(o.0 + i64::from(spec.range_minutes()) * UtcMillis::MINUTE);
        // Only once complete: a bar at or after its end exists.
        if now >= end {
            match high_low(window(bars, o, end)) {
                Some((h, l)) => {
                    for (kind, price) in [(LevelKind::Orh, h), (LevelKind::Orl, l)] {
                        out.put(Level {
                            kind,
                            price,
                            since: o,
                            partial: partial(o),
                        });
                    }
                }
                None => out.no_history |= LevelGroup::Range.bit(),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_core::sessions::{ExchangeHours, HolidayTable, Hours, LocalTime, SessionSpec};
    use lines_core::{CivilDate, Qty};

    /// CME equity hours (ETH 17:00–16:00, RTH 08:30–15:00 CT) with Thanksgiving 2026 closed.
    fn cme() -> &'static SessionCalendar {
        let table = HolidayTable::parse(
            "format 1\nversion 2026-11-10\ncalendar cme-equity-index\n\
             coverage 2026 2026 unverified\nsource test\n\
             2026-11-26 closed unverified Thanksgiving\n",
        )
        .unwrap();
        let spec = SessionSpec {
            time_zone: "America/Chicago",
            hours: Hours::Exchange(ExchangeHours {
                eth_open: LocalTime::hm(17, 0),
                eth_close: LocalTime::hm(16, 0),
                rth: Some((LocalTime::hm(8, 30), LocalTime::hm(15, 0))),
            }),
            holidays: Some("cme-equity-index"),
        };
        Box::leak(Box::new(SessionCalendar::new(spec, Some(&table)).unwrap()))
    }

    fn crypto() -> &'static SessionCalendar {
        Box::leak(Box::new(
            SessionCalendar::new(SessionSpec::continuous_utc(LocalTime::MIDNIGHT), None).unwrap(),
        ))
    }

    fn at(iso: &str) -> UtcMillis {
        UtcMillis::parse_iso(iso).unwrap()
    }

    /// One-minute bars from `from` to `to` (exclusive); bar `i` trades around `f(i)` (open
    /// `f`, high `f + 2`, low `f − 2`, close `f + 1`).
    fn minutes(from: &str, to: &str, f: impl Fn(i64) -> i64) -> Vec<Bar> {
        let (a, z) = (at(from).0, at(to).0);
        (0..)
            .map(|i| a + i * 60_000)
            .take_while(|&t| t < z)
            .enumerate()
            .map(|(i, t)| {
                let p = f(i as i64);
                Bar {
                    time: UtcMillis(t),
                    open: Price(p),
                    high: Price(p + 2),
                    low: Price(p - 2),
                    close: Price(p + 1),
                    volume: Qty(1),
                }
            })
            .collect()
    }

    /// Wednesday 2026-11-11 and Thursday 2026-11-12 (CST, UTC−6): Thursday's session opened
    /// Wednesday 17:00 CT (23:00Z), its RTH 08:30 CT (14:30Z).
    fn two_days(until: &str) -> Vec<Bar> {
        // From Tuesday 17:00 CT (Wednesday's open) on: every minute's price is its index × 4.
        minutes("2026-11-10T23:00:00Z", until, |i| 1_000 + (i % 500) * 4)
    }

    #[test]
    fn prior_day_is_the_prior_rth_session() {
        let bars = two_days("2026-11-12T16:00:00Z");
        let l = compute(cme(), &bars, &SessionLevelsSpec::default());
        // Wednesday's RTH: 14:30Z..21:00Z.
        let w = window(
            &bars,
            at("2026-11-11T14:30:00Z"),
            at("2026-11-11T21:00:00Z"),
        );
        let (h, lo) = high_low(w).unwrap();
        assert_eq!(l.get(LevelKind::Pdh).unwrap().price, h);
        assert_eq!(l.get(LevelKind::Pdl).unwrap().price, lo);
        assert_eq!(
            l.get(LevelKind::Pdc).unwrap().price,
            w.last().unwrap().close
        );
        assert!(!l.get(LevelKind::Pdh).unwrap().partial);
        // Drawn from today's session open.
        assert_eq!(
            l.get(LevelKind::Pdh).unwrap().since,
            at("2026-11-11T23:00:00Z")
        );
    }

    #[test]
    fn overnight_runs_from_the_eth_open_to_the_rth_open() {
        let bars = two_days("2026-11-12T16:00:00Z");
        let l = compute(cme(), &bars, &SessionLevelsSpec::default());
        let w = window(
            &bars,
            at("2026-11-11T23:00:00Z"),
            at("2026-11-12T14:30:00Z"),
        );
        let (h, lo) = high_low(w).unwrap();
        assert_eq!(l.get(LevelKind::Onh).unwrap().price, h);
        assert_eq!(l.get(LevelKind::Onl).unwrap().price, lo);
        // The opens are the first bars' opens.
        assert_eq!(l.get(LevelKind::EthOpen).unwrap().price, w[0].open);
        let rth = window(
            &bars,
            at("2026-11-12T14:30:00Z"),
            at("2026-11-12T21:00:00Z"),
        );
        assert_eq!(l.get(LevelKind::RthOpen).unwrap().price, rth[0].open);
        // A 15-minute range is complete at 14:45Z.
        let or = &rth[..15];
        let (oh, ol) = high_low(or).unwrap();
        assert_eq!(l.get(LevelKind::Orh).unwrap().price, oh);
        assert_eq!(l.get(LevelKind::Orl).unwrap().price, ol);
        // 5 and 30 minutes.
        for (m, n) in [(5u8, 5usize), (30, 30)] {
            let s = SessionLevelsSpec {
                range_min: m,
                ..Default::default()
            };
            let l = compute(cme(), &bars, &s);
            let (oh, ol) = high_low(&rth[..n]).unwrap();
            assert_eq!(l.get(LevelKind::Orh).unwrap().price, oh, "{m}m");
            assert_eq!(l.get(LevelKind::Orl).unwrap().price, ol, "{m}m");
        }
    }

    /// Before RTH: the overnight levels run, no RTH open and no opening range yet; a range
    /// still forming isn't drawn.
    #[test]
    fn levels_not_there_yet_are_absent() {
        let bars = two_days("2026-11-12T12:00:00Z");
        let l = compute(cme(), &bars, &SessionLevelsSpec::default());
        assert!(l.get(LevelKind::Onh).is_some());
        assert!(l.get(LevelKind::RthOpen).is_none());
        assert!(l.get(LevelKind::Orh).is_none());
        let forming = two_days("2026-11-12T14:40:00Z");
        let l = compute(cme(), &forming, &SessionLevelsSpec::default());
        assert!(l.get(LevelKind::RthOpen).is_some());
        assert!(l.get(LevelKind::Orh).is_none(), "10 of 15 minutes: forming");
    }

    /// History that starts inside a window flags that window's levels partial, and only
    /// those.
    #[test]
    fn history_starting_late_is_partial() {
        // From Wednesday 10:00 CT: Wednesday's RTH (the prior day) is missing its open.
        let bars = minutes("2026-11-11T16:00:00Z", "2026-11-12T16:00:00Z", |i| {
            2_000 + i
        });
        let l = compute(cme(), &bars, &SessionLevelsSpec::default());
        assert!(l.get(LevelKind::Pdh).unwrap().partial);
        assert!(l.partial(LevelGroup::Prior));
        assert!(!l.get(LevelKind::Onh).unwrap().partial);
        assert!(!l.partial(LevelGroup::Overnight));
        assert!(!l.get(LevelKind::Orh).unwrap().partial);
        assert!(l.no_history == 0, "every window has bars");
    }

    /// History from inside today's session: the ETH open isn't the first bar held (it is
    /// left out, as missing history, never "not yet"); a window with no bars is missing
    /// history too.
    #[test]
    fn an_open_before_the_history_is_missing_not_partial() {
        // From Thursday 05:00 CT (11:00Z): the ETH open (Wednesday 17:00 CT) and the prior
        // day are before the first bar.
        let bars = minutes("2026-11-12T11:00:00Z", "2026-11-12T16:00:00Z", |i| {
            4_000 + i
        });
        let l = compute(cme(), &bars, &SessionLevelsSpec::default());
        assert!(l.get(LevelKind::EthOpen).is_none());
        assert!(l.get(LevelKind::RthOpen).is_some());
        assert!(l.no_history(LevelGroup::Open));
        assert!(l.no_history(LevelGroup::Prior));
        assert!(!l.no_history(LevelGroup::Overnight));
        assert!(l.get(LevelKind::Onh).unwrap().partial);
    }

    /// The day after a holiday takes the trade date before it as its prior day.
    #[test]
    fn a_holiday_is_skipped() {
        // Friday 2026-11-27's session opened Thursday 17:00 CT (Thanksgiving closed).
        let bars = minutes("2026-11-25T14:00:00Z", "2026-11-27T15:00:00Z", |i| {
            3_000 + i
        });
        let l = compute(cme(), &bars, &SessionLevelsSpec::default());
        let wed = window(
            &bars,
            at("2026-11-25T14:30:00Z"),
            at("2026-11-25T21:00:00Z"),
        );
        assert_eq!(
            l.get(LevelKind::Pdc).unwrap().price,
            wed.last().unwrap().close
        );
        assert_eq!(
            cme()
                .next_session(bars.last().unwrap().time, SessionKind::Eth)
                .unwrap()
                .trade_date,
            CivilDate::new(2026, 11, 27).unwrap()
        );
    }

    /// Without RTH (crypto): the prior UTC day, no overnight, "Open" at 00:00 UTC and the
    /// range from there.
    #[test]
    fn continuous_products_use_their_day() {
        let bars = minutes("2026-11-11T00:00:00Z", "2026-11-12T06:00:00Z", |i| {
            50_000 + i
        });
        let l = compute(crypto(), &bars, &SessionLevelsSpec::default());
        let y = window(
            &bars,
            at("2026-11-11T00:00:00Z"),
            at("2026-11-12T00:00:00Z"),
        );
        assert_eq!(l.get(LevelKind::Pdh).unwrap().price, high_low(y).unwrap().0);
        assert!(l.get(LevelKind::Onh).is_none());
        assert!(l.get(LevelKind::RthOpen).is_none());
        let today = window(
            &bars,
            at("2026-11-12T00:00:00Z"),
            at("2026-11-13T00:00:00Z"),
        );
        assert_eq!(l.get(LevelKind::EthOpen).unwrap().price, today[0].open);
        assert_eq!(LevelKind::EthOpen.label(false), "Open");
        assert_eq!(l.get(LevelKind::Orh).unwrap().since, today[0].time);
    }

    #[test]
    fn groups_switch_off_and_files_stay_small() {
        let bars = two_days("2026-11-12T16:00:00Z");
        let s = SessionLevelsSpec {
            prior: false,
            range: false,
            ..Default::default()
        };
        let l = compute(cme(), &bars, &s);
        assert!(l.get(LevelKind::Pdh).is_none() && l.get(LevelKind::Orh).is_none());
        assert!(l.get(LevelKind::Onh).is_some() && l.get(LevelKind::EthOpen).is_some());
        assert_eq!(
            serde_json::to_string(&SessionLevelsSpec::default()).unwrap(),
            "{}"
        );
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(json, r#"{"prior":false,"range":false}"#);
        assert_eq!(serde_json::from_str::<SessionLevelsSpec>(&json).unwrap(), s);
        let odd = SessionLevelsSpec {
            range_min: 200,
            ..Default::default()
        };
        assert_eq!(odd.range_minutes(), 30);
        assert!(compute(cme(), &[], &SessionLevelsSpec::default()) == Levels::default());
    }
}
