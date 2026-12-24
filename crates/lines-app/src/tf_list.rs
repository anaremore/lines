//! The timeframe list's rows and keys, GPUI-free: two columns, time bars left, trade-built bars
//! (trades, volume, range, seconds) right, then "Custom…", which types one. ↑/↓ go down a column
//! and on to "Custom…", ←/→ to the other column, Home and End to the first row and "Custom…". A
//! letter goes to the next row it names ("h": 1h; "t": trade bars). Digits aren't the list's: the
//! chart types a timeframe with them.

use lines_core::Timeframe;

/// A row of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Tf(Timeframe),
    Custom,
}

/// The two columns.
pub fn columns() -> [Vec<Timeframe>; 2] {
    let (trades, time) = Timeframe::ALL
        .into_iter()
        .partition(|t| t.bar_kind().is_some());
    [time, trades]
}

/// The row of the timeframe in force: "Custom…" for one the list doesn't have.
pub fn slot_of(tf: Timeframe) -> Slot {
    if Timeframe::ALL.contains(&tf) {
        Slot::Tf(tf)
    } else {
        Slot::Custom
    }
}

/// Where `key` (typing `ch`) goes from `at`; `None`: nowhere (a key the list doesn't use).
pub fn moved(at: Slot, key: &str, ch: Option<&str>) -> Option<Slot> {
    let cols = columns();
    let place = |s: Slot| match s {
        Slot::Tf(t) => cols
            .iter()
            .enumerate()
            .find_map(|(c, col)| col.iter().position(|x| *x == t).map(|r| (c, r))),
        Slot::Custom => None,
    };
    let here = place(at);
    let go = |c: usize, r: usize| cols[c].get(r).map_or(Slot::Custom, |t| Slot::Tf(*t));
    Some(match key {
        "down" => here.map_or(go(0, 0), |(c, r)| go(c, r + 1)),
        "up" => match here {
            None => go(0, cols[0].len() - 1),
            Some((_, 0)) => Slot::Custom,
            Some((c, r)) => go(c, r - 1),
        },
        "left" | "right" => {
            let (c, r) = here?;
            let to = usize::from(key == "right");
            if to == c {
                return None;
            }
            go(to, r.min(cols[to].len() - 1))
        }
        "home" => go(0, 0),
        "end" => Slot::Custom,
        "pageup" => here.map_or(go(0, 0), |(c, _)| go(c, 0)),
        "pagedown" => here.map_or(Slot::Custom, |(c, _)| go(c, cols[c].len() - 1)),
        _ => {
            let c = ch?.chars().next().filter(|c| c.is_alphabetic())?;
            let all: Vec<Slot> = cols
                .iter()
                .flatten()
                .map(|t| Slot::Tf(*t))
                .chain([Slot::Custom])
                .collect();
            let from = all.iter().position(|s| *s == at).unwrap_or(0);
            (1..=all.len())
                .map(|k| all[(from + k) % all.len()])
                .find(|s| names(*s, c))?
        }
    })
}

/// Whether a word of the row's name starts with `c` ("100-trade bars": t).
fn names(s: Slot, c: char) -> bool {
    let name = match s {
        Slot::Tf(t) => crate::pane::timeframe_name(t),
        Slot::Custom => "Custom".to_owned(),
    };
    name.split(|x: char| !x.is_alphabetic())
        .filter(|w| *w != "bars")
        .any(|w| w.to_lowercase().starts_with(c.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const M1: Slot = Slot::Tf(Timeframe::Minutes(1));

    #[test]
    fn arrows_walk_a_column_and_cross_to_the_other() {
        let [time, trades] = columns();
        assert_eq!(time.len() + trades.len(), Timeframe::ALL.len());
        let mut at = M1;
        for t in &time[1..] {
            at = moved(at, "down", None).unwrap();
            assert_eq!(at, Slot::Tf(*t));
        }
        assert_eq!(moved(at, "down", None), Some(Slot::Custom));
        assert_eq!(moved(Slot::Custom, "down", None), Some(M1), "around");
        assert_eq!(moved(M1, "up", None), Some(Slot::Custom));
        assert_eq!(moved(Slot::Custom, "up", None), Some(at));
        assert_eq!(moved(M1, "right", None), Some(Slot::Tf(trades[0])));
        assert_eq!(moved(Slot::Tf(trades[0]), "left", None), Some(M1));
        assert_eq!(moved(M1, "left", None), None, "no column there");
        assert_eq!(
            moved(at, "right", None),
            Some(Slot::Tf(*trades.last().unwrap())),
            "the shorter column's last row"
        );
        assert_eq!(moved(at, "home", None), Some(M1));
        assert_eq!(moved(M1, "end", None), Some(Slot::Custom));
    }

    #[test]
    fn a_letter_goes_to_the_next_row_it_names() {
        let h = |n| Slot::Tf(Timeframe::Hours(n));
        assert_eq!(moved(M1, "h", Some("h")), Some(h(1)));
        assert_eq!(moved(h(1), "h", Some("h")), Some(h(2)), "again: the next");
        for (c, want) in [
            ("t", "trade"),
            ("v", "volume"),
            ("r", "range"),
            ("s", "second"),
        ] {
            let Some(Slot::Tf(t)) = moved(M1, c, Some(c)) else {
                panic!("{c}: no row");
            };
            assert!(crate::pane::timeframe_name(t).contains(want), "{c}: {t}");
        }
        assert_eq!(moved(M1, "c", Some("c")), Some(Slot::Custom));
        assert_eq!(moved(M1, "z", Some("z")), None);
        assert_eq!(moved(M1, "5", Some("5")), None, "digits type a timeframe");
    }

    #[test]
    fn the_list_opens_on_the_timeframe_in_force() {
        assert_eq!(slot_of(Timeframe::Hours(1)), Slot::Tf(Timeframe::Hours(1)));
        assert_eq!(slot_of(Timeframe::Ticks(321)), Slot::Custom);
    }
}
