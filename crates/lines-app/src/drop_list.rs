//! A dropdown's list, GPUI-free (owner-approved controls, 2026-11-11): the rows, an optional
//! group per row (small-capital headers), one pick or several (checkboxes), an optional last
//! row "Custom…" for a typed value, and the keys: ↑/↓/Home/End move, typing jumps to the first
//! row starting with what was typed, Enter picks (or toggles a multi-select's row), Space
//! toggles a multi-select's row, Esc closes. Choosing "Custom…" turns that row into a field:
//! typing fills it, Enter submits it, Esc goes back to the rows. The view (`settings_view`, the studies menu) draws
//! it floating under its trigger (`crate::dropdown`): it never moves or resizes what's around it.

use std::time::{Duration, Instant};

/// Keys typed within this of each other jump together ("10" finds "10m", not "1m" then "0").
pub const TYPE_AHEAD: Duration = Duration::from_millis(700);

/// What was typed over a list, and when.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeAhead {
    typed: String,
    at: Option<Instant>,
}

impl TypeAhead {
    /// The row `ch` typed at `now` goes to, of `n` rows (`label(i)`: `None` is never one): the
    /// first starting with what was typed, in any case, or, from a `lit` row that starts with
    /// that letter already, the next (around the end). `None`: nothing typed (a space, a
    /// control key), or no row starts so.
    pub fn find<'a>(
        &mut self,
        ch: &str,
        now: Instant,
        lit: Option<usize>,
        n: usize,
        label: impl Fn(usize) -> Option<&'a str>,
    ) -> Option<usize> {
        if ch.trim().is_empty() || ch.chars().any(char::is_control) || n == 0 {
            return None;
        }
        if self
            .at
            .is_none_or(|t| now.saturating_duration_since(t) > TYPE_AHEAD)
        {
            self.typed.clear();
        }
        self.typed.push_str(&ch.to_lowercase());
        self.at = Some(now);
        let starts =
            |i: usize, what: &str| label(i).is_some_and(|l| l.to_lowercase().starts_with(what));
        let from =
            |start: usize, what: &str| (0..n).map(|k| (start + k) % n).find(|&i| starts(i, what));
        let lit = lit.filter(|&l| l < n);
        let first: String = self.typed.chars().take(1).collect();
        // A word being typed keeps the row it is on while that still fits.
        if self.typed != first
            && let Some(i) = from(lit.unwrap_or(0), &self.typed)
        {
            return Some(i);
        }
        if !self.typed.chars().all(|c| first.starts_with(c)) {
            return None;
        }
        let after = lit.filter(|&l| starts(l, &first)).map_or(0, |l| l + 1);
        from(after, &first)
    }
}

/// Where a key that walks a list's `n` rows goes from row `at` (↑/↓ wrap, a page is 8 rows and
/// stops at the ends); `None` for any other key, and in an empty list.
pub fn walk(key: &str, at: usize, n: usize) -> Option<usize> {
    let last = n.checked_sub(1)?;
    Some(match key {
        "down" => (at + 1) % n,
        "up" => (at + n - 1) % n,
        "home" => 0,
        "end" => last,
        "pagedown" => (at + 8).min(last),
        "pageup" => at.saturating_sub(8).min(last),
        _ => return None,
    })
}

/// The row the keys are on in an open list whose view draws its own rows (accounts with their
/// badges, the panel's Qty and Bracket), kept by what the row picks: rows that come and go
/// while it is open never put another one under Enter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lit<T> {
    /// `None`: no key yet, the row in force.
    id: Option<T>,
    typed: TypeAhead,
}

impl<T> Default for Lit<T> {
    fn default() -> Self {
        Lit {
            id: None,
            typed: TypeAhead::default(),
        }
    }
}

/// What a key did over a [`Lit`] list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LitKey<T> {
    Pick(T),
    /// Space: for a switch's row only.
    Flip(T),
    Close,
    /// The keys are on another row.
    Moved,
    /// Nothing; the key is the list's all the same.
    Kept,
}

impl<T: Clone + PartialEq> Lit<T> {
    /// The lit row of `rows` (what each picks, and its label), `current` the one in force.
    /// `None`: its row has gone.
    pub fn row(&self, rows: &[(T, String)], current: Option<usize>) -> Option<usize> {
        match &self.id {
            Some(id) => rows.iter().position(|(r, _)| r == id),
            None => current.or(Some(0)).filter(|&i| i < rows.len()),
        }
    }

    /// A key (`key` as GPUI names it, `ch` the text it types).
    pub fn key(
        &mut self,
        rows: &[(T, String)],
        current: Option<usize>,
        key: &str,
        ch: Option<&str>,
        now: Instant,
    ) -> LitKey<T> {
        if key == "escape" {
            return LitKey::Close;
        }
        let n = rows.len();
        if n == 0 {
            return LitKey::Kept;
        }
        let at = self.row(rows, current);
        let lit = |on: fn(T) -> LitKey<T>| at.map_or(LitKey::Kept, |i| on(rows[i].0.clone()));
        match key {
            "enter" => return lit(LitKey::Pick),
            "space" => return lit(LitKey::Flip),
            _ => {}
        }
        // Its row has gone: ↓ starts over at the top, ↑ at the bottom.
        let from = at.unwrap_or(if key == "down" { n - 1 } else { 0 });
        let to = walk(key, from, n).or_else(|| {
            let typed = &mut self.typed;
            ch.and_then(|c| typed.find(c, now, at, n, |i| Some(rows[i].1.as_str())))
        });
        let Some(to) = to else {
            return LitKey::Kept;
        };
        self.id = Some(rows[to].0.clone());
        LitKey::Moved
    }
}

/// The most rows a list shows at once (logical px, at 100 %, with its padding): past that it
/// scrolls inside, the lit row kept in view.
pub const MAX_H: f32 = 240.0;

/// The most characters "Custom…" takes.
const MAX_CUSTOM: usize = 16;

/// One row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub label: String,
    /// Its group's name (a header above the first row of each group).
    pub group: Option<&'static str>,
    /// Listed but not offered: shown dimmed with this reason after its label, never picked.
    pub unavailable: Option<&'static str>,
}

impl Entry {
    pub fn new(label: impl Into<String>) -> Entry {
        Entry {
            label: label.into(),
            group: None,
            unavailable: None,
        }
    }

    pub fn grouped(label: impl Into<String>, group: &'static str) -> Entry {
        Entry {
            label: label.into(),
            group: Some(group),
            unavailable: None,
        }
    }

    /// A row listed with the reason it can't be picked.
    pub fn unavailable(label: impl Into<String>, reason: &'static str) -> Entry {
        Entry {
            label: label.into(),
            group: None,
            unavailable: Some(reason),
        }
    }
}

/// What a key did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing for the caller (the lit row may have moved).
    None,
    /// Pick row `k` and close (one pick).
    Pick(usize),
    /// Toggle row `k`, the list stays open (several picks).
    Toggle(usize),
    /// The "Custom…" field's text, Enter pressed (the caller validates it).
    Submit(String),
    /// Close without a change.
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropList {
    pub entries: Vec<Entry>,
    pub multi: bool,
    /// A last row "Custom…".
    pub custom: bool,
    /// The lit row (`entries.len()` is "Custom…").
    pub lit: usize,
    /// "Custom…" chosen: what's typed in its field.
    pub typing: Option<String>,
    typed: TypeAhead,
}

impl DropList {
    /// A list lit at `current` (the value in force; the first row if none).
    pub fn new(entries: Vec<Entry>, multi: bool, custom: bool, current: Option<usize>) -> DropList {
        let n = entries.len() + usize::from(custom);
        DropList {
            entries,
            multi,
            custom,
            lit: current.filter(|&c| c < n).unwrap_or(0),
            typing: None,
            typed: TypeAhead::default(),
        }
    }

    /// Rows, "Custom…" included.
    pub fn len(&self) -> usize {
        self.entries.len() + usize::from(self.custom)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The outcome of choosing row `k` (a click, or Enter on it). "Custom…" opens its field.
    pub fn choose(&mut self, k: usize) -> Outcome {
        if self.custom && k == self.entries.len() {
            self.lit = k;
            self.typing = Some(String::new());
            Outcome::None
        } else if k >= self.entries.len() || self.entries[k].unavailable.is_some() {
            // An unavailable row is never picked (a click or Enter on it does nothing).
            Outcome::None
        } else if self.multi {
            Outcome::Toggle(k)
        } else {
            Outcome::Pick(k)
        }
    }

    /// A clipboard key (`crate::field_clip`) on "Custom…" being typed; the rows take none.
    /// Returns the text to copy, if any.
    pub fn clip(&mut self, op: crate::field_clip::Clip, pasted: Option<&str>) -> Option<String> {
        let text = self.typing.as_mut()?;
        crate::field_clip::apply(text, op, pasted, MAX_CUSTOM, |_| true)
    }

    /// A key (`key` as GPUI names it, `ch` the text it types) at `now`.
    pub fn key(&mut self, key: &str, ch: Option<&str>, now: Instant) -> Outcome {
        if let Some(text) = self.typing.as_mut() {
            match key {
                "escape" => self.typing = None,
                "enter" => return Outcome::Submit(text.trim().to_owned()),
                "backspace" => {
                    text.pop();
                }
                _ => {
                    if let Some(c) = ch.filter(|c| !c.chars().any(char::is_control))
                        && text.chars().count() < MAX_CUSTOM
                    {
                        text.push_str(c);
                    }
                }
            }
            return Outcome::None;
        }
        let n = self.len();
        if self.is_empty() {
            return if key == "escape" {
                Outcome::Close
            } else {
                Outcome::None
            };
        }
        if let Some(k) = walk(key, self.lit, n) {
            self.lit = k;
            return Outcome::None;
        }
        match key {
            "escape" => return Outcome::Close,
            "enter" => return self.choose(self.lit),
            "space" if self.multi => return self.choose(self.lit),
            _ => {
                let entries = &self.entries;
                if let Some(k) = ch.and_then(|c| {
                    self.typed.find(c, now, Some(self.lit), entries.len(), |i| {
                        Some(entries[i].label.as_str())
                    })
                }) {
                    self.lit = k;
                }
            }
        }
        Outcome::None
    }

    /// The child index of row `k` in a list drawn with a header before each group's first row
    /// and a separator between groups (and before "Custom…"): for keeping it in view.
    pub fn child_index(&self, k: usize) -> usize {
        let mut child = 0;
        let mut prev: Option<&'static str> = None;
        for (i, e) in self.entries.iter().enumerate() {
            if e.group.is_some() && e.group != prev {
                if prev.is_some() {
                    child += 1; // separator
                }
                child += 1; // header
                prev = e.group;
            }
            if i == k {
                return child;
            }
            child += 1;
        }
        // "Custom…" after its separator.
        child + 1
    }
}

/// A − / + step of a number `cur` by `step`, held to `min..=max`: to the next multiple of the
/// step that way. `None` at its end, and away from the range when `cur` is outside it (a
/// saved value out of range: + never lowers it, − never raises it).
pub fn step(cur: i64, step: i64, min: i64, max: i64, up: bool) -> Option<i64> {
    if (up && cur >= max) || (!up && cur <= min) {
        return None;
    }
    let step = step.max(1);
    let next = if up {
        (cur.div_euclid(step) + 1).saturating_mul(step)
    } else {
        (cur - 1).div_euclid(step) * step
    }
    .clamp(min, max);
    (next != cur).then_some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(multi: bool, custom: bool) -> DropList {
        let e = ["1m", "2m", "10m", "1h"]
            .iter()
            .map(|s| Entry::new(*s))
            .collect();
        DropList::new(e, multi, custom, Some(1))
    }

    /// The lit row is kept by what it picks: rows that come, go or move never put another one
    /// under Enter.
    #[test]
    fn a_lit_row_follows_what_it_picks() {
        let t = Instant::now();
        let rows = |s: &[&'static str]| -> Vec<(&'static str, String)> {
            s.iter().map(|x| (*x, (*x).to_owned())).collect()
        };
        let abc = rows(&["Alpha", "Bravo", "Charlie"]);
        let mut l = Lit::default();
        assert_eq!(l.row(&abc, Some(1)), Some(1), "opens on the one in force");
        assert_eq!(l.row(&abc, None), Some(0));
        assert_eq!(
            l.key(&abc, Some(1), "enter", None, t),
            LitKey::Pick("Bravo")
        );
        assert_eq!(
            l.key(&abc, Some(1), "space", None, t),
            LitKey::Flip("Bravo")
        );
        assert_eq!(l.key(&abc, Some(1), "down", None, t), LitKey::Moved);
        let more = rows(&["New", "Alpha", "Bravo", "Charlie"]);
        assert_eq!(l.row(&more, Some(2)), Some(3), "still Charlie");
        assert_eq!(
            l.key(&more, Some(2), "enter", None, t),
            LitKey::Pick("Charlie")
        );
        // Its row gone: Enter picks nothing, and the arrows start over.
        let gone = rows(&["Alpha", "Bravo"]);
        assert_eq!(l.key(&gone, Some(1), "enter", None, t), LitKey::Kept);
        assert_eq!(l.clone().key(&gone, Some(1), "up", None, t), LitKey::Moved);
        assert_eq!(l.key(&gone, Some(1), "down", None, t), LitKey::Moved);
        assert_eq!(l.row(&gone, Some(1)), Some(0));
        assert_eq!(l.key(&abc, Some(0), "c", Some("c"), t), LitKey::Moved);
        assert_eq!(l.row(&abc, Some(0)), Some(2), "a letter goes to its row");
        assert_eq!(l.key(&abc, Some(0), "f5", None, t), LitKey::Kept);
        assert_eq!(l.key(&abc, Some(0), "escape", None, t), LitKey::Close);
        assert_eq!(l.key(&[], None, "down", None, t), LitKey::Kept);
    }

    #[test]
    fn page_keys_stop_at_the_ends() {
        assert_eq!(walk("pagedown", 0, 20), Some(8));
        assert_eq!(walk("pagedown", 15, 20), Some(19));
        assert_eq!(walk("pageup", 3, 20), Some(0));
        assert_eq!(walk("end", 0, 20), Some(19));
        assert_eq!(walk("down", 19, 20), Some(0));
        assert_eq!(walk("down", 0, 0), None);
        assert_eq!(walk("x", 0, 20), None);
    }

    #[test]
    fn arrows_wrap_and_enter_picks() {
        let t = Instant::now();
        let mut l = list(false, false);
        assert_eq!(l.lit, 1, "lit at the value in force");
        assert_eq!(l.key("down", None, t), Outcome::None);
        assert_eq!(l.lit, 2);
        l.key("end", None, t);
        l.key("down", None, t);
        assert_eq!(l.lit, 0, "wraps");
        l.key("up", None, t);
        assert_eq!(l.lit, 3);
        assert_eq!(l.key("enter", None, t), Outcome::Pick(3));
        assert_eq!(l.key("escape", None, t), Outcome::Close);
    }

    /// A row listed with a reason (not offered yet) is never picked: not by a click, not by
    /// Enter; the rows around it are.
    #[test]
    fn an_unavailable_row_is_never_picked() {
        let t = Instant::now();
        let e = vec![
            Entry::new("Test"),
            Entry::unavailable("Production", "after setup"),
            Entry::new("Paper"),
        ];
        let mut l = DropList::new(e, false, false, Some(0));
        assert_eq!(l.choose(1), Outcome::None, "a click on it");
        l.key("down", None, t);
        assert_eq!(l.lit, 1, "the keyboard can reach it, to read it");
        assert_eq!(l.key("enter", None, t), Outcome::None, "Enter on it");
        l.key("down", None, t);
        assert_eq!(l.key("enter", None, t), Outcome::Pick(2));
        assert_eq!(l.choose(0), Outcome::Pick(0));
    }

    #[test]
    fn typing_jumps_to_the_first_match_and_keys_typed_together_jump_together() {
        let t = Instant::now();
        let mut l = list(false, false);
        l.key("1", Some("1"), t);
        assert_eq!(l.lit, 0, "1 → 1m");
        l.key("0", Some("0"), t + Duration::from_millis(100));
        assert_eq!(l.lit, 2, "10 → 10m");
        // A pause starts over.
        l.key("1", Some("1"), t + Duration::from_secs(2));
        l.key("h", Some("h"), t + Duration::from_millis(2100));
        assert_eq!(l.lit, 3, "1h");
        // No match: the lit row stays.
        l.key("z", Some("z"), t + Duration::from_secs(5));
        assert_eq!(l.lit, 3);
    }

    #[test]
    fn a_multi_select_toggles_and_stays_open() {
        let t = Instant::now();
        let mut l = list(true, false);
        assert_eq!(l.key("space", Some(" "), t), Outcome::Toggle(1));
        assert_eq!(l.key("enter", None, t), Outcome::Toggle(1));
        // Space in a one-pick list types nothing.
        let mut one = list(false, false);
        assert_eq!(one.key("space", Some(" "), t), Outcome::None);
    }

    #[test]
    fn custom_takes_the_clipboard_keys() {
        use crate::field_clip::Clip;
        let t = Instant::now();
        let mut l = list(false, true);
        // The rows take none.
        assert_eq!(l.clip(Clip::Copy, None), None);
        assert_eq!(l.clip(Clip::Paste, Some("7m")), None);
        assert_eq!(l.typing, None);
        l.key("end", None, t);
        l.key("enter", None, t);
        l.clip(Clip::Paste, Some(" 45m\n"));
        assert_eq!(l.clip(Clip::Copy, None), Some("45m".into()));
        l.clip(Clip::Paste, Some(&"9".repeat(40)));
        assert_eq!(
            l.typing.as_ref().map(|s| s.chars().count()),
            Some(MAX_CUSTOM)
        );
        assert!(l.clip(Clip::Cut, None).is_some());
        assert_eq!(l.typing.as_deref(), Some(""));
    }

    #[test]
    fn custom_is_the_last_row() {
        let t = Instant::now();
        let mut l = list(false, true);
        assert_eq!(l.len(), 5);
        l.key("end", None, t);
        assert_eq!(l.key("enter", None, t), Outcome::None);
        assert_eq!(l.typing.as_deref(), Some(""), "its field opens");
        for c in ["7", "m"] {
            l.key(c, Some(c), t);
        }
        l.key("x", Some("x"), t);
        l.key("backspace", None, t);
        assert_eq!(l.key("enter", None, t), Outcome::Submit("7m".into()));
        // Esc leaves the field for the rows; a second Esc closes.
        assert_eq!(l.key("escape", None, t), Outcome::None);
        assert_eq!(l.typing, None);
        assert_eq!(l.key("escape", None, t), Outcome::Close);
        assert_eq!(l.choose(0), Outcome::Pick(0));
    }

    #[test]
    fn steps_go_to_the_next_multiple_within_the_range() {
        assert_eq!(step(20, 10, 1, 500, true), Some(30));
        assert_eq!(step(25, 10, 1, 500, true), Some(30));
        assert_eq!(step(25, 10, 1, 500, false), Some(20));
        assert_eq!(step(10, 10, 1, 500, false), Some(1));
        assert_eq!(step(1, 10, 1, 500, false), None, "at the least");
        assert_eq!(step(500, 10, 1, 500, true), None, "at the most");
        assert_eq!(step(300, 25, 100, 1000, true), Some(325));
        // Out of range (an old file): toward the range only.
        assert_eq!(step(2000, 25, 100, 1000, true), None);
        assert_eq!(step(2000, 25, 100, 1000, false), Some(1000));
        assert_eq!(step(50, 25, 100, 1000, false), None);
        assert_eq!(step(50, 25, 100, 1000, true), Some(100));
    }

    #[test]
    fn child_indexes_count_headers_and_separators() {
        let e = vec![
            Entry::grouped("1m", "Minutes"),
            Entry::grouped("5m", "Minutes"),
            Entry::grouped("1h", "Hours"),
        ];
        let l = DropList::new(e, false, true, None);
        // Header, 1m, 5m, separator, header, 1h, separator, Custom….
        assert_eq!(l.child_index(0), 1);
        assert_eq!(l.child_index(1), 2);
        assert_eq!(l.child_index(2), 5);
        assert_eq!(l.child_index(3), 7, "Custom…");
        let flat = list(false, false);
        assert_eq!(flat.child_index(2), 2);
    }
}
