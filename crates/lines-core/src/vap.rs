//! Volume at price: traded volume per exact price, for the DOM's volume column and (later) the
//! chart's volume profile layer.
//!
//! Exact `Qty` sums keyed by integer price units. Updated on the feed thread; lookups and range
//! sums are allocation-free, so views can read it in paint.
//!
//! [`VapWindows`] holds the same counted trades over shorter spans for the DOM's choice
//! ([`VapWindow`]): the current trading session (the product's session calendar) and rolling
//! windows of the last 5, 15, 30 and 60 minutes. Those end at the newest counted trade's
//! exchange time (the market clock), never the local clock, so a replay shows the same numbers
//! at any speed.

use std::collections::{BTreeMap, VecDeque};

use crate::price::Price;
use crate::qty::Qty;
use crate::sessions::{SessionCalendar, SessionKind};
use crate::time::UtcMillis;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeAtPrice {
    levels: BTreeMap<i64, Qty>,
    total: Qty,
}

impl VolumeAtPrice {
    pub fn add(&mut self, price: Price, qty: Qty) {
        let v = self.levels.entry(price.0).or_insert(Qty::ZERO);
        *v = v.saturating_add(qty);
        self.total = self.total.saturating_add(qty);
    }

    /// Take back volume added before (a trade leaving a rolling window). A level that reaches
    /// zero goes, so a window's map holds only prices traded inside it.
    pub fn sub(&mut self, price: Price, qty: Qty) {
        if let Some(v) = self.levels.get_mut(&price.0) {
            *v = Qty(v.0.saturating_sub(qty.0).max(0));
            if v.0 == 0 {
                self.levels.remove(&price.0);
            }
        }
        self.total = Qty(self.total.0.saturating_sub(qty.0).max(0));
    }

    pub fn clear(&mut self) {
        self.levels.clear();
        self.total = Qty::ZERO;
    }

    pub fn get(&self, price: Price) -> Qty {
        self.levels.get(&price.0).copied().unwrap_or(Qty::ZERO)
    }

    pub fn total(&self) -> Qty {
        self.total
    }

    pub fn is_empty(&self) -> bool {
        self.levels.is_empty()
    }

    /// Levels with prices in `[lo, hi)`, ascending.
    pub fn range(&self, lo: Price, hi: Price) -> impl Iterator<Item = (Price, Qty)> + '_ {
        let r = if lo.0 < hi.0 {
            Some(self.levels.range(lo.0..hi.0))
        } else {
            None
        };
        r.into_iter().flatten().map(|(p, q)| (Price(*p), *q))
    }

    /// Every level, ascending.
    pub fn iter(&self) -> impl Iterator<Item = (Price, Qty)> + '_ {
        self.levels.iter().map(|(p, q)| (Price(*p), *q))
    }
}

/// Which trades the DOM's volume column counts.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum VapWindow {
    /// Every counted trade since data start.
    #[default]
    All,
    /// The current ETH session (the product's session calendar; all trades without one).
    Session,
    /// The last N minutes on the market clock (one of [`ROLLING_MINUTES`]).
    Minutes(u16),
}

/// Rolling windows offered, in minutes.
pub const ROLLING_MINUTES: [u16; 4] = [5, 15, 30, 60];

impl VapWindow {
    /// Every choice, in menu order.
    pub const ALL: [VapWindow; 6] = [
        VapWindow::Session,
        VapWindow::Minutes(5),
        VapWindow::Minutes(15),
        VapWindow::Minutes(30),
        VapWindow::Minutes(60),
        VapWindow::All,
    ];

    /// Its saved name: `all`, `session`, `5m` .. `60m`.
    pub fn key(self) -> &'static str {
        match self {
            VapWindow::All => "all",
            VapWindow::Session => "session",
            VapWindow::Minutes(5) => "5m",
            VapWindow::Minutes(15) => "15m",
            VapWindow::Minutes(30) => "30m",
            VapWindow::Minutes(_) => "60m",
        }
    }

    /// From its saved name; anything else (a newer build's choice) is `None`.
    pub fn parse(s: &str) -> Option<VapWindow> {
        VapWindow::ALL.into_iter().find(|w| w.key() == s)
    }

    /// The column title's short tag: `Vol` for all, `Vol sess` for the session, `Vol 15m`.
    pub fn title(self) -> &'static str {
        match self {
            VapWindow::All => "Vol",
            VapWindow::Session => "Vol sess",
            VapWindow::Minutes(5) => "Vol 5m",
            VapWindow::Minutes(15) => "Vol 15m",
            VapWindow::Minutes(30) => "Vol 30m",
            VapWindow::Minutes(_) => "Vol 60m",
        }
    }

    /// In words, for menus and notices: "since data start", "this session", "last 15 min".
    pub fn words(self) -> &'static str {
        match self {
            VapWindow::All => "since data start",
            VapWindow::Session => "this session",
            VapWindow::Minutes(5) => "last 5 min",
            VapWindow::Minutes(15) => "last 15 min",
            VapWindow::Minutes(30) => "last 30 min",
            VapWindow::Minutes(_) => "last 60 min",
        }
    }
}

/// Trades held at most for the rolling windows (about 32 MB): past this the oldest leave every
/// window early, counted in [`VapWindows::dropped`].
const MAX_HELD: usize = 1_000_000;

/// One held trade, in time order: its exchange time, price, quantity,
/// and which rolling windows counted it (bit `k` for `ROLLING_MINUTES[k]`).
#[derive(Copy, Clone, Debug)]
struct Held {
    t: i64,
    price: i64,
    qty: Qty,
    counted: u8,
}

#[derive(Clone, Debug, Default)]
struct Rolling {
    ms: i64,
    /// The first held trade still in this window.
    start: usize,
    vap: VolumeAtPrice,
}

/// The counted trades of the current session and of the last 5, 15, 30 and 60 minutes, per
/// price (see the module docs). Updated on the feed thread with the same trades as the store's
/// all-time `VolumeAtPrice`; reads are allocation-free.
#[derive(Clone, Debug)]
pub struct VapWindows {
    calendar: Option<&'static SessionCalendar>,
    /// The session `session` counts, `[open, close)` (ms).
    span: Option<(i64, i64)>,
    session: VolumeAtPrice,
    held: VecDeque<Held>,
    rolling: [Rolling; 4],
    /// The newest counted trade's time: where every rolling window ends.
    newest: Option<i64>,
    dropped: u64,
}

impl VapWindows {
    /// `calendar`: the product's session calendar (`None`: the session is every trade).
    pub fn new(calendar: Option<&'static SessionCalendar>) -> VapWindows {
        VapWindows {
            calendar,
            span: None,
            session: VolumeAtPrice::default(),
            held: VecDeque::new(),
            rolling: ROLLING_MINUTES.map(|m| Rolling {
                ms: i64::from(m) * UtcMillis::MINUTE,
                ..Rolling::default()
            }),
            newest: None,
            dropped: 0,
        }
    }

    /// Count one trade (the trades `VolumeAtPrice` takes, in arrival order).
    pub fn add(&mut self, time: UtcMillis, price: Price, qty: Qty) {
        self.add_session(time, price, qty);
        let newest = self.newest.map_or(time.0, |n| n.max(time.0));
        self.newest = Some(newest);
        let mut counted = 0u8;
        for (k, w) in self.rolling.iter_mut().enumerate() {
            // Inside `(newest - ms, newest]`: an old trade arriving late counts only where it
            // still belongs.
            if time.0 > newest.saturating_sub(w.ms) {
                w.vap.add(price, qty);
                counted |= 1 << k;
            }
        }
        if counted != 0 {
            // Held in time order, so each window drops from its front at the trade's own time.
            // A late trade goes in its place (near the back: it is late by moments). Every
            // window counting it starts at or before that place (what a window has dropped is
            // older than the window, and so older than this trade); a window it is too old for
            // has dropped it already, so its start moves past it.
            let at = self.held.partition_point(|h| h.t <= time.0);
            self.held.insert(
                at,
                Held {
                    t: time.0,
                    price: price.0,
                    qty,
                    counted,
                },
            );
            for (k, w) in self.rolling.iter_mut().enumerate() {
                if counted & (1 << k) == 0 && w.start >= at {
                    w.start += 1;
                }
            }
        }
        self.advance(UtcMillis(newest));
        while self.held.len() > MAX_HELD {
            self.drop_front();
            self.dropped += 1;
        }
    }

    /// The market clock moved to `now` (a trade or a bar): trades older than each window leave
    /// it. Never moves back.
    pub fn advance(&mut self, now: UtcMillis) {
        let now = self.newest.map_or(now.0, |n| n.max(now.0));
        self.newest = Some(now);
        for (k, w) in self.rolling.iter_mut().enumerate() {
            let cut = now.saturating_sub(w.ms);
            while let Some(h) = self.held.get(w.start)
                && h.t <= cut
            {
                if h.counted & (1 << k) != 0 {
                    w.vap.sub(Price(h.price), h.qty);
                }
                w.start += 1;
            }
        }
        let gone = self.rolling.iter().map(|w| w.start).min().unwrap_or(0);
        if gone > 0 {
            self.held.drain(..gone);
            for w in &mut self.rolling {
                w.start -= gone;
            }
        }
    }

    /// The oldest held trade leaves every window still counting it (the cap).
    fn drop_front(&mut self) {
        let Some(h) = self.held.pop_front() else {
            return;
        };
        for (k, w) in self.rolling.iter_mut().enumerate() {
            if w.start == 0 {
                if h.counted & (1 << k) != 0 {
                    w.vap.sub(Price(h.price), h.qty);
                }
            } else {
                w.start -= 1;
            }
        }
    }

    fn add_session(&mut self, time: UtcMillis, price: Price, qty: Qty) {
        let Some(cal) = self.calendar else {
            self.session.add(price, qty);
            return;
        };
        if let Some((open, close)) = self.span {
            if time.0 >= open && time.0 < close {
                self.session.add(price, qty);
                return;
            }
            if time.0 < open {
                // An earlier session's trade, arriving late: not this session's.
                return;
            }
        }
        // Trade times come from untrusted input: the calendar is asked only about times well
        // inside its supported years (as `SessionProfiles`).
        if !session_range().contains(&time.0) {
            return;
        }
        // In the daily break no session contains it: the last session stays shown.
        if let Some(s) = cal.session_at(time, SessionKind::Eth) {
            self.span = Some((s.open.0, s.close.0));
            self.session.clear();
            self.session.add(price, qty);
        }
    }

    /// Volume per price for `window`, or `None` for [`VapWindow::All`] (the store's own
    /// all-time `VolumeAtPrice`).
    pub fn get(&self, window: VapWindow) -> Option<&VolumeAtPrice> {
        match window {
            VapWindow::All => None,
            VapWindow::Session => Some(&self.session),
            VapWindow::Minutes(m) => {
                let k = ROLLING_MINUTES
                    .iter()
                    .position(|x| *x == m)
                    .unwrap_or(ROLLING_MINUTES.len() - 1);
                Some(&self.rolling[k].vap)
            }
        }
    }

    /// Whether the session is the product's (a calendar), not every trade.
    pub fn has_sessions(&self) -> bool {
        self.calendar.is_some()
    }

    /// The session counted now, `[open, close)`, if any trade has been in one.
    pub fn session_span(&self) -> Option<(UtcMillis, UtcMillis)> {
        self.span.map(|(o, c)| (UtcMillis(o), UtcMillis(c)))
    }

    /// Trades that left the rolling windows early ([`MAX_HELD`]).
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    pub fn clear(&mut self) {
        *self = VapWindows::new(self.calendar);
    }
}

/// Times (ms) the session calendar is asked about: well inside its supported 1900..=2999.
fn session_range() -> std::ops::Range<i64> {
    let day = |y, m, d| crate::time::days_from_civil(y, m, d) * 86_400_000;
    day(1900, 1, 8)..day(2999, 11, 30)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_exactly_per_price() {
        let mut v = VolumeAtPrice::default();
        v.add(Price(100), Qty(3));
        v.add(Price(100), Qty(4));
        v.add(Price(125), Qty(1));
        assert_eq!(v.get(Price(100)), Qty(7));
        assert_eq!(v.get(Price(75)), Qty::ZERO);
        assert_eq!(v.total(), Qty(8));
        let r: Vec<_> = v.range(Price(100), Price(125)).collect();
        assert_eq!(r, vec![(Price(100), Qty(7))]);
        assert_eq!(v.range(Price(125), Price(100)).count(), 0);
        v.clear();
        assert!(v.is_empty() && v.total() == Qty::ZERO);
    }

    const MIN: i64 = UtcMillis::MINUTE;

    #[test]
    fn sub_takes_back_and_drops_empty_levels() {
        let mut v = VolumeAtPrice::default();
        v.add(Price(100), Qty(3));
        v.sub(Price(100), Qty(2));
        assert_eq!((v.get(Price(100)), v.total()), (Qty(1), Qty(1)));
        v.sub(Price(100), Qty(1));
        assert!(v.is_empty() && v.total() == Qty::ZERO);
        v.sub(Price(5), Qty(9));
        assert_eq!(v.total(), Qty::ZERO, "never below zero");
    }

    /// A rolling window counts `(newest - N min, newest]` on the trades' own clock.
    #[test]
    fn rolling_windows_end_at_the_newest_trade() {
        let mut w = VapWindows::new(None);
        w.add(UtcMillis(0), Price(100), Qty(1));
        w.add(UtcMillis(4 * MIN), Price(100), Qty(2));
        w.add(UtcMillis(10 * MIN), Price(125), Qty(4));
        let five = w.get(VapWindow::Minutes(5)).unwrap();
        assert_eq!(five.get(Price(100)), Qty::ZERO, "both are 6+ minutes old");
        assert_eq!(five.total(), Qty(4));
        let fifteen = w.get(VapWindow::Minutes(15)).unwrap();
        assert_eq!(fifteen.get(Price(100)), Qty(3));
        assert_eq!(fifteen.total(), Qty(7));
        // Exactly N minutes old has left.
        w.add(UtcMillis(15 * MIN), Price(150), Qty(1));
        let fifteen = w.get(VapWindow::Minutes(15)).unwrap();
        assert_eq!(
            fifteen.get(Price(100)),
            Qty(2),
            "the trade at 0 left at 15:00"
        );
        // The clock moving on without trades empties the short window.
        w.advance(UtcMillis(40 * MIN));
        assert!(w.get(VapWindow::Minutes(5)).unwrap().is_empty());
        assert!(w.get(VapWindow::Minutes(15)).unwrap().is_empty());
        assert_eq!(w.get(VapWindow::Minutes(60)).unwrap().total(), Qty(8));
        assert_eq!(w.get(VapWindow::All), None, "all time is the store's");
        // A clock that steps back changes nothing.
        w.advance(UtcMillis(0));
        assert_eq!(w.get(VapWindow::Minutes(60)).unwrap().total(), Qty(8));
        w.advance(UtcMillis(200 * MIN));
        assert!(w.get(VapWindow::Minutes(60)).unwrap().is_empty());
        assert!(w.held.is_empty(), "nothing held past the longest window");
    }

    /// A late trade counts only in the windows it still belongs to, and leaves them exactly.
    #[test]
    fn a_late_trade_counts_where_it_belongs() {
        let mut w = VapWindows::new(None);
        w.add(UtcMillis(20 * MIN), Price(100), Qty(1));
        w.add(UtcMillis(10 * MIN), Price(200), Qty(5));
        assert_eq!(
            w.get(VapWindow::Minutes(5)).unwrap().get(Price(200)),
            Qty::ZERO
        );
        assert_eq!(
            w.get(VapWindow::Minutes(15)).unwrap().get(Price(200)),
            Qty(5)
        );
        assert_eq!(
            w.get(VapWindow::Minutes(30)).unwrap().get(Price(200)),
            Qty(5)
        );
        // It leaves each window at its own time, not the newer trade's.
        w.advance(UtcMillis(25 * MIN));
        let at = |m, p| w.get(VapWindow::Minutes(m)).unwrap().get(Price(p));
        assert_eq!(at(15, 200), Qty::ZERO);
        assert_eq!(at(30, 200), Qty(5));
        assert_eq!(at(15, 100), Qty(1));
        w.advance(UtcMillis(100 * MIN));
        for m in ROLLING_MINUTES {
            assert!(w.get(VapWindow::Minutes(m)).unwrap().is_empty(), "{m}");
        }
    }

    /// Same trades, same numbers: the windows depend on trade times only (a replay at any
    /// speed).
    #[test]
    fn windows_are_deterministic() {
        let run = || {
            let mut w = VapWindows::new(None);
            for i in 0..5_000i64 {
                w.add(
                    UtcMillis(i * 1_700),
                    Price(100 + (i % 7) * 25),
                    Qty(1 + i % 3),
                );
            }
            ROLLING_MINUTES.map(|m| w.get(VapWindow::Minutes(m)).unwrap().clone())
        };
        assert_eq!(run(), run());
    }

    /// Without a calendar the session is every trade; with one it starts over at each session
    /// open and keeps the last session through the daily break.
    #[test]
    fn the_session_starts_over_at_the_open() {
        let mut w = VapWindows::new(None);
        w.add(UtcMillis(0), Price(100), Qty(2));
        assert_eq!(w.get(VapWindow::Session).unwrap().total(), Qty(2));
        assert!(!w.has_sessions());

        // Synthetic CME-equity-like hours, no holidays (17:00-16:00 Chicago).
        use crate::sessions::{ExchangeHours, Hours, LocalTime, SessionSpec};
        let cal = SessionCalendar::new(
            SessionSpec {
                time_zone: "America/Chicago",
                hours: Hours::Exchange(ExchangeHours {
                    eth_open: LocalTime::hm(17, 0),
                    eth_close: LocalTime::hm(16, 0),
                    rth: None,
                }),
                holidays: None,
            },
            None,
        )
        .unwrap();
        let cal: &'static SessionCalendar = Box::leak(Box::new(cal));
        let mut w = VapWindows::new(Some(cal));
        assert!(w.has_sessions());
        // Wednesday 2026-11-04 15:00 UTC is inside the session that opened Tuesday 17:00 CT.
        let first = cal
            .session_at(
                UtcMillis::parse_iso("2026-11-04T15:00:00Z").unwrap(),
                SessionKind::Eth,
            )
            .unwrap();
        let (o1, c1) = (first.open, first.close);
        w.add(UtcMillis(o1.0 + MIN), Price(100), Qty(3));
        w.add(UtcMillis(c1.0 - MIN), Price(125), Qty(1));
        assert_eq!(w.get(VapWindow::Session).unwrap().total(), Qty(4));
        // A trade in the daily break counts in no session; the last one stays shown.
        let next = cal.next_session(c1, SessionKind::Eth).unwrap();
        assert!(next.open.0 > c1.0, "an hour's break");
        w.add(UtcMillis(c1.0), Price(150), Qty(9));
        assert_eq!(w.get(VapWindow::Session).unwrap().total(), Qty(4));
        w.add(UtcMillis(next.open.0 + MIN), Price(100), Qty(7));
        let s = w.get(VapWindow::Session).unwrap();
        assert_eq!(
            (s.total(), s.get(Price(100))),
            (Qty(7), Qty(7)),
            "a new session"
        );
        assert_eq!(w.session_span(), Some((next.open, next.close)));
        // A late trade of the session before is not this one's.
        w.add(UtcMillis(o1.0 + 2 * MIN), Price(100), Qty(1));
        assert_eq!(w.get(VapWindow::Session).unwrap().total(), Qty(7));
        // Untrusted times never reach the calendar.
        w.add(UtcMillis(i64::MAX), Price(100), Qty(1));
        assert_eq!(w.get(VapWindow::Session).unwrap().total(), Qty(7));
    }

    #[test]
    fn window_names_round_trip() {
        for w in VapWindow::ALL {
            assert_eq!(VapWindow::parse(w.key()), Some(w));
            assert!(w.title().starts_with("Vol"));
        }
        assert_eq!(VapWindow::parse("2h"), None);
        assert_eq!(VapWindow::default(), VapWindow::All);
    }
}
