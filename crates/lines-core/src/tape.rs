//! Time & sales: a bounded ring buffer of prints (roadmap 5).
//!
//! Fixed capacity, allocated once; pushing overwrites the oldest print and iterating newest
//! first never allocates, so the T&S pane can read it in paint.

use std::fmt;

use crate::price::Price;
use crate::qty::Qty;
use crate::time::UtcMillis;

/// Which side initiated (lifted the offer / hit the bid).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Aggressor {
    /// A buyer took the offer.
    Buy,
    /// A seller hit the bid.
    Sell,
}

/// One trade as shown on the tape.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Print {
    pub time: UtcMillis,
    pub price: Price,
    pub qty: Qty,
    /// `None` when the source doesn't say.
    pub aggressor: Option<Aggressor>,
}

#[derive(Clone, Debug)]
pub struct Tape {
    buf: Vec<Print>,
    /// Index the next print goes to.
    head: usize,
    len: usize,
    /// Prints ever pushed (for "new since last frame" checks).
    pushed: u64,
}

impl Tape {
    pub fn new(capacity: usize) -> Tape {
        let capacity = capacity.max(1);
        Tape {
            buf: Vec::with_capacity(capacity),
            head: 0,
            len: 0,
            pushed: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn pushed(&self) -> u64 {
        self.pushed
    }

    pub fn push(&mut self, p: Print) {
        let cap = self.buf.capacity();
        if self.buf.len() < cap {
            self.buf.push(p); // within capacity: no reallocation
        } else {
            self.buf[self.head] = p;
        }
        self.head = (self.head + 1) % cap;
        self.len = (self.len + 1).min(cap);
        self.pushed += 1;
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.head = 0;
        self.len = 0;
    }

    /// The `i`-th newest print (0 = newest).
    pub fn newest(&self, i: usize) -> Option<&Print> {
        if i >= self.len {
            return None;
        }
        let cap = self.buf.capacity();
        Some(&self.buf[(self.head + cap - 1 - i) % cap])
    }

    /// Newest first.
    pub fn iter_newest(&self) -> impl Iterator<Item = &Print> + '_ {
        (0..self.len).filter_map(move |i| self.newest(i))
    }
}

/// One row of the tape as shown: a print, or a sweep's prints taken as one.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TapeRow {
    /// The print, or for a sweep: its time and aggressor, its last price (where it ended), and
    /// its prints' total size.
    pub print: Print,
    /// Prints in the row (1: a single print).
    pub prints: u32,
}

/// How prints become rows.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RowRule {
    /// Prints of one millisecond with the same known aggressor are one row: a sweep through
    /// several resting orders reads as the one trade it was (a 50 lot, not twenty-five 2s).
    pub sweeps: bool,
    /// Rows smaller than this are left out (`Qty(0)`: none are).
    pub min_qty: Qty,
}

impl Default for RowRule {
    fn default() -> Self {
        RowRule {
            sweeps: true,
            min_qty: Qty(0),
        }
    }
}

/// Whether `b` belongs to the same sweep as `a` (one millisecond, one known aggressor).
fn same_sweep(a: &Print, b: &Print) -> bool {
    a.time == b.time && a.aggressor.is_some() && a.aggressor == b.aggressor
}

impl Tape {
    /// The row that starts `at` prints back from the newest (its prints going older), and how
    /// many prints it takes. `None` past the oldest.
    fn row_from(&self, at: usize, rule: RowRule) -> Option<(TapeRow, usize)> {
        let first = *self.newest(at)?;
        let mut row = TapeRow {
            print: first,
            prints: 1,
        };
        let mut n = 1;
        if rule.sweeps {
            while let Some(p) = self.newest(at + n).filter(|p| same_sweep(&first, p)) {
                row.print.qty = Qty(row.print.qty.0.saturating_add(p.qty.0));
                row.prints += 1;
                n += 1;
            }
        }
        Some((row, n))
    }

    /// Rows newest first, starting `skip` prints back from the newest, into `out` (cleared;
    /// at most its capacity and `max`: filling it never allocates). Rows under the rule's
    /// least size are left out.
    pub fn rows_into(&self, skip: usize, rule: RowRule, max: usize, out: &mut Vec<TapeRow>) {
        out.clear();
        let max = max.min(out.capacity());
        let mut at = skip;
        while out.len() < max {
            let Some((row, n)) = self.row_from(at, rule) else {
                break;
            };
            at += n;
            if row.print.qty >= rule.min_qty {
                out.push(row);
            }
        }
    }

    /// How many prints `rows` shown rows older than `skip` take (the wheel's step toward the
    /// oldest); stops at the oldest.
    pub fn prints_older(&self, skip: usize, rule: RowRule, rows: usize) -> usize {
        let (mut at, mut shown) = (skip, 0);
        while shown < rows {
            let Some((row, n)) = self.row_from(at, rule) else {
                break;
            };
            // Past the row: always at least one print.
            at += n;
            if row.print.qty >= rule.min_qty {
                shown += 1;
            }
        }
        at - skip
    }

    /// How many prints `rows` shown rows newer than `skip` take (the wheel's step back toward
    /// the newest); at most `skip`.
    pub fn prints_newer(&self, skip: usize, rule: RowRule, rows: usize) -> usize {
        let (mut at, mut shown) = (skip, 0);
        while shown < rows && at > 0 {
            // The row ending just newer than `at`: back over one sweep.
            let last = match self.newest(at - 1) {
                Some(p) => *p,
                None => break,
            };
            let mut start = at - 1;
            let mut qty = last.qty.0;
            if rule.sweeps {
                while start > 0
                    && let Some(p) = self.newest(start - 1).filter(|p| same_sweep(&last, p))
                {
                    qty = qty.saturating_add(p.qty.0);
                    start -= 1;
                }
            }
            at = start;
            if Qty(qty) >= rule.min_qty {
                shown += 1;
            }
        }
        skip - at
    }
}

/// `HH:MM:SS.mmm` on `zone`'s clock, the tape's time column.
pub fn write_tape_time<W: fmt::Write>(
    t: UtcMillis,
    zone: &crate::display_tz::DisplayTz,
    out: &mut W,
) -> fmt::Result {
    let (_, _, _, h, m, s) = zone.civil(t);
    write!(out, "{h:02}:{m:02}:{s:02}.{:03}", t.0.rem_euclid(1000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FixedStr;

    fn p(i: i64) -> Print {
        Print {
            time: UtcMillis(i),
            price: Price(i),
            qty: Qty(1),
            aggressor: None,
        }
    }

    #[test]
    fn ring_keeps_the_newest_and_never_grows() {
        let mut t = Tape::new(3);
        assert!(t.newest(0).is_none());
        for i in 0..5 {
            t.push(p(i));
        }
        assert_eq!(t.len(), 3);
        assert_eq!(t.capacity(), 3);
        let got: Vec<_> = t.iter_newest().map(|x| x.time.0).collect();
        assert_eq!(got, vec![4, 3, 2]);
        assert_eq!(t.pushed(), 5);
        t.clear();
        assert!(t.is_empty());
        t.push(p(9));
        assert_eq!(t.newest(0).unwrap().time.0, 9);
    }

    fn sp(t: i64, price: i64, qty: i64, a: Option<Aggressor>) -> Print {
        Print {
            time: UtcMillis(t),
            price: Price(price),
            qty: Qty(qty),
            aggressor: a,
        }
    }

    /// A 50 lot sweeping twenty-five resting 2s is one row of 50 at the price it reached; a
    /// print of another millisecond, side or an unknown side stands alone.
    #[test]
    fn a_sweep_is_one_row_of_its_total() {
        let mut t = Tape::new(64);
        t.push(sp(1, 100, 3, Some(Aggressor::Sell)));
        for k in 0..25 {
            t.push(sp(2, 100 + k, 2, Some(Aggressor::Buy)));
        }
        t.push(sp(2, 125, 1, Some(Aggressor::Sell)));
        t.push(sp(3, 125, 1, None));
        t.push(sp(3, 125, 1, None));
        let mut out = Vec::with_capacity(8);
        t.rows_into(0, RowRule::default(), 8, &mut out);
        let got: Vec<(i64, i64, u32)> = out
            .iter()
            .map(|r| (r.print.qty.0, r.print.price.0, r.prints))
            .collect();
        assert_eq!(
            got,
            vec![
                (1, 125, 1),
                (1, 125, 1),
                (1, 125, 1),
                (50, 124, 25),
                (3, 100, 1)
            ]
        );
        // Off: every print its own row.
        let off = RowRule {
            sweeps: false,
            ..RowRule::default()
        };
        t.rows_into(0, off, 8, &mut out);
        assert_eq!(out.len(), 8);
        assert!(out.iter().all(|r| r.prints == 1));
        // The least size leaves small rows out (after combining: the sweep stays).
        let big = RowRule {
            min_qty: Qty(10),
            ..RowRule::default()
        };
        t.rows_into(0, big, 8, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].print.qty, Qty(50));
        // Filling never grows the buffer.
        let cap = out.capacity();
        t.rows_into(0, RowRule::default(), 1_000, &mut out);
        assert_eq!(out.capacity(), cap);
    }

    /// The wheel's steps in rows, both ways, agree with the rows shown.
    #[test]
    fn scrolling_steps_by_shown_rows() {
        let mut t = Tape::new(64);
        t.push(sp(1, 100, 3, Some(Aggressor::Sell)));
        for k in 0..4 {
            t.push(sp(2, 100 + k, 2, Some(Aggressor::Buy)));
        }
        t.push(sp(3, 104, 1, Some(Aggressor::Sell)));
        let r = RowRule::default();
        // Newest first: [1 print], [4-print sweep], [1 print].
        assert_eq!(t.prints_older(0, r, 1), 1);
        assert_eq!(t.prints_older(1, r, 1), 4);
        assert_eq!(t.prints_older(0, r, 9), 6, "stops at the oldest");
        assert_eq!(t.prints_newer(5, r, 1), 4);
        assert_eq!(t.prints_newer(5, r, 2), 5);
        assert_eq!(t.prints_newer(1, r, 9), 1, "stops at the newest");
        let mut out = Vec::with_capacity(4);
        t.rows_into(1, r, 4, &mut out);
        assert_eq!(out[0].print.qty, Qty(8));
    }

    #[test]
    fn tape_time_has_milliseconds() {
        let mut s = FixedStr::<16>::new();
        write_tape_time(
            UtcMillis::parse_iso("2026-11-06T14:05:31.042Z").unwrap(),
            &crate::display_tz::DisplayTz::utc(),
            &mut s,
        )
        .unwrap();
        assert_eq!(s.as_str(), "14:05:31.042");
        s.clear();
        let et = crate::display_tz::DisplayTz::exchange();
        write_tape_time(
            UtcMillis::parse_iso("2026-11-06T14:05:31.042Z").unwrap(),
            &et,
            &mut s,
        )
        .unwrap();
        assert_eq!(s.as_str(), "09:05:31.042");
    }
}
