//! One line of editable text with a caret and a selection: the model every converted text field
//! shares (`crate::text_field` draws it). Pure: keys, clicks and the clipboard's text in, the
//! text and what to copy out.
//!
//! - **Offsets** are byte offsets into the text, always on a `char` boundary: no key, click or
//!   edit ever splits a UTF-8 character.
//! - **Keys**: Left/Right, Home/End, Ctrl+Left/Right by word (Alt on macOS, and Cmd+Left/Right
//!   for Home/End); Shift with any of them selects; Ctrl+A selects all; Backspace/Delete delete
//!   the selection or one character (Ctrl: a word). Typing replaces the selection.
//! - **Clipboard** (`crate::field_clip`'s keys): a paste types the clipboard's first line at
//!   the caret, replacing the selection, through the field's filter and length cap; a copy or
//!   cut takes the selection, or the whole field when nothing is selected (#264's behavior).
//! - **Words** are letters, digits, `_` and `-`: `:` `/` `\` `.` and every other mark or space
//!   separate them, so a double-click on the port of `http://rs-levels:8765` selects `8765`.
//! - **Starting to type** a field puts the caret at the end with nothing selected
//!   ([`TextEdit::new`]), as the fields always felt.

use std::ops::Range;

use gpui::Keystroke;

use crate::field_clip::{self, Clip};

/// A field's text, its caret and the selection's other end (`anchor`; equal to the caret when
/// nothing is selected).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEdit {
    text: String,
    caret: usize,
    anchor: usize,
    /// A single-click press is held: a drag selects from it. A double or triple click's word
    /// or whole selection stays put while the button is held (a pointer never stays still).
    dragging: bool,
}

/// A key as a field reads it (from GPUI's keystroke, [`Key::of`], or plain in tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Key<'a> {
    /// GPUI's name for the key ("left", "backspace", "a").
    pub key: &'a str,
    /// The text it types, if any (never with Ctrl, Alt or Cmd).
    pub text: Option<&'a str>,
    /// Shift held: the move selects.
    pub shift: bool,
    /// Moves and deletes go by word: Ctrl (Alt on macOS).
    pub word: bool,
    /// Left/Right go to the start/end: Cmd on macOS.
    pub line: bool,
    /// Ctrl+A (Cmd+A on macOS) selects all.
    pub all: bool,
}

impl<'a> Key<'a> {
    /// The key `k` is, as a field reads it.
    pub fn of(k: &'a Keystroke) -> Key<'a> {
        Self::on(k, cfg!(target_os = "macos"))
    }

    fn on(k: &'a Keystroke, mac: bool) -> Key<'a> {
        let m = k.modifiers;
        // Text: no Ctrl, Alt or Cmd; but AltGr (Ctrl+Alt on Windows and Linux) typing a
        // character other than the key's own (@ { on many layouts) types it, as
        // `commands::command_for` leaves it to text; on macOS, Option types characters.
        let alt_gr = !mac
            && m.control
            && m.alt
            && !m.platform
            && k.key_char
                .as_deref()
                .is_some_and(|c| !c.is_empty() && !c.eq_ignore_ascii_case(&k.key));
        let plain = if mac {
            !m.control && !m.platform
        } else {
            !m.control && !m.alt && !m.platform
        };
        Key {
            key: k.key.as_str(),
            text: k.key_char.as_deref().filter(|_| plain || alt_gr),
            shift: m.shift,
            word: if mac {
                m.alt && !m.platform && !m.control
            } else {
                m.control && !m.alt
            },
            line: mac && m.platform && !m.alt && !m.control,
            all: if mac {
                m.platform && !m.control
            } else {
                m.control
            } && !m.alt
                && !m.shift,
        }
    }

    /// A key with no modifier (`text`: what it types).
    #[cfg(test)]
    pub fn plain(key: &'a str, text: Option<&'a str>) -> Key<'a> {
        Key {
            key,
            text,
            ..Key::default()
        }
    }
}

/// Whether `k` is one a field being typed takes for its caret or selection (an arrow, Home,
/// End, Backspace or Delete with any of the field's modifiers, Ctrl+A): while a field takes
/// text, these never run a command bound to them (Ctrl+Shift+Right is Split there).
pub fn is_edit_key(k: &Keystroke) -> bool {
    edit_key_on(k, cfg!(target_os = "macos"))
}

fn edit_key_on(k: &Keystroke, mac: bool) -> bool {
    let key = Key::on(k, mac);
    let m = k.modifiers;
    // No modifier the field doesn't read (Alt+Left is Focus on Windows and Linux).
    let extra = if mac {
        m.control || (m.alt && m.platform)
    } else {
        m.alt || m.platform
    };
    if extra {
        return false;
    }
    match key.key {
        "left" | "right" | "home" | "end" | "backspace" | "delete" => true,
        "a" => key.all,
        _ => false,
    }
}

/// What a key did to a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edited {
    /// Not a key the field takes (Enter, Esc, Up, Tab, a command): the caller's.
    Ignored,
    /// Taken; the text is unchanged (a caret move, a selection, a refused character).
    Kept,
    /// Taken; the text changed.
    Changed,
}

/// A press or drag on a field, at a text offset (`crate::text_field` hit-tests the pointer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mouse {
    /// A press: one click places the caret (Shift: extends the selection), two select the
    /// word, three select all.
    Down {
        at: usize,
        shift: bool,
        clicks: usize,
    },
    /// The pointer moved with the button held: the selection runs from the press to here.
    Drag { at: usize },
}

/// A character's kind, for words: a run of one kind is a word (or a run of marks, or spaces).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Word,
    Space,
    Mark,
}

fn class(c: char) -> Class {
    if c.is_alphanumeric() || c == '_' || c == '-' {
        Class::Word
    } else if c.is_whitespace() {
        Class::Space
    } else {
        Class::Mark
    }
}

impl TextEdit {
    /// `text` being typed: the caret at its end, nothing selected.
    pub fn new(text: impl Into<String>) -> TextEdit {
        let text = text.into();
        let end = text.len();
        TextEdit {
            text,
            caret: end,
            anchor: end,
            dragging: false,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn into_text(self) -> String {
        self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The caret's offset.
    pub fn caret(&self) -> usize {
        self.caret
    }

    /// The selection, start to end (empty: none).
    pub fn selection(&self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    /// The selected text.
    #[cfg(test)]
    pub fn selected(&self) -> &str {
        &self.text[self.selection()]
    }

    /// Select `r` (snapped to char boundaries; the caret at its end).
    pub fn select(&mut self, r: Range<usize>) {
        self.anchor = self.snap(r.start);
        self.caret = self.snap(r.end);
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.caret = self.text.len();
    }

    /// `at` moved onto a char boundary (back), within the text.
    fn snap(&self, at: usize) -> usize {
        let mut at = at.min(self.text.len());
        while !self.text.is_char_boundary(at) {
            at -= 1;
        }
        at
    }

    fn move_to(&mut self, at: usize, select: bool) {
        self.caret = self.snap(at);
        if !select {
            self.anchor = self.caret;
        }
    }

    fn prev_char(&self, at: usize) -> usize {
        self.text[..at]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_char(&self, at: usize) -> usize {
        self.text[at..]
            .chars()
            .next()
            .map_or(at, |c| at + c.len_utf8())
    }

    /// The start of the word before `at` (over any marks and spaces first).
    fn prev_word(&self, at: usize) -> usize {
        let mut i = at;
        let mut seen_word = false;
        for (j, c) in self.text[..at].char_indices().rev() {
            let w = class(c) == Class::Word;
            if seen_word && !w {
                break;
            }
            seen_word |= w;
            i = j;
        }
        i
    }

    /// The end of the word after `at` (over any marks and spaces first).
    fn next_word(&self, at: usize) -> usize {
        let mut i = at;
        let mut seen_word = false;
        for (j, c) in self.text[at..].char_indices() {
            let w = class(c) == Class::Word;
            if seen_word && !w {
                break;
            }
            seen_word |= w;
            i = at + j + c.len_utf8();
        }
        i
    }

    /// The run of one kind (a word, marks or spaces) under offset `at` (the character after
    /// it; at the end, the one before).
    fn run_at(&self, at: usize) -> Range<usize> {
        let at = self.snap(at);
        let Some((start, c)) = self.text[at..].chars().next().map(|c| (at, c)).or_else(|| {
            self.text[..at]
                .chars()
                .next_back()
                .map(|c| (at - c.len_utf8(), c))
        }) else {
            return 0..0;
        };
        let k = class(c);
        let from = self.text[..start]
            .char_indices()
            .rev()
            .take_while(|(_, c)| class(*c) == k)
            .last()
            .map_or(start, |(i, _)| i);
        let to = self.text[start..]
            .char_indices()
            .take_while(|(_, c)| class(*c) == k)
            .last()
            .map_or(start, |(i, c)| start + i + c.len_utf8());
        from..to
    }

    /// Select the word (or run of marks or spaces) under `at`.
    pub fn select_word_at(&mut self, at: usize) {
        let r = self.run_at(at);
        self.anchor = r.start;
        self.caret = r.end;
    }

    /// A press or drag ([`Mouse`]). Only a single click's press drags a selection.
    pub fn mouse(&mut self, m: Mouse) {
        match m {
            Mouse::Down { at, shift, clicks } => {
                self.dragging = clicks <= 1;
                match clicks {
                    0 | 1 => self.move_to(at, shift),
                    2 => self.select_word_at(at),
                    _ => self.select_all(),
                }
            }
            Mouse::Drag { at } if self.dragging => self.move_to(at, true),
            Mouse::Drag { .. } => {}
        }
    }

    /// Remove `r` (the caret where it was).
    fn remove(&mut self, r: Range<usize>) -> bool {
        if r.is_empty() {
            return false;
        }
        self.text.replace_range(r.clone(), "");
        self.caret = r.start;
        self.anchor = r.start;
        true
    }

    /// Type `s` at the caret, replacing the selection: the characters `allow` takes, no control
    /// characters, while the field holds fewer than `max` characters. Returns whether the text
    /// changed (a refused character leaves the selection in place).
    pub fn insert(&mut self, s: &str, max: usize, allow: impl Fn(char) -> bool) -> bool {
        let sel = self.selection();
        let kept = self.text.chars().count() - self.text[sel.clone()].chars().count();
        let room = max.saturating_sub(kept);
        let typed: String = s
            .chars()
            .filter(|c| !c.is_control() && allow(*c))
            .take(room)
            .collect();
        if typed.is_empty() {
            return false;
        }
        self.text.replace_range(sel.clone(), &typed);
        self.caret = sel.start + typed.len();
        self.anchor = self.caret;
        true
    }

    /// A key ([`Key`]) on the field: a caret move, a selection, a delete or typed text, within
    /// `max` characters and the characters `allow` takes.
    pub fn key(&mut self, k: &Key, max: usize, allow: impl Fn(char) -> bool) -> Edited {
        let sel = self.selection();
        let changed = |b: bool| if b { Edited::Changed } else { Edited::Kept };
        match k.key {
            "left" | "right" | "home" | "end" => {
                let back = matches!(k.key, "left" | "home");
                let to = if k.key == "home" || (k.line && back) {
                    0
                } else if k.key == "end" || k.line {
                    self.text.len()
                } else if k.word {
                    if back {
                        self.prev_word(self.caret)
                    } else {
                        self.next_word(self.caret)
                    }
                } else if !k.shift && !sel.is_empty() {
                    // An arrow ends a selection at its own side.
                    if back { sel.start } else { sel.end }
                } else if back {
                    self.prev_char(self.caret)
                } else {
                    self.next_char(self.caret)
                };
                self.move_to(to, k.shift);
                Edited::Kept
            }
            "backspace" | "delete" => {
                if !sel.is_empty() {
                    return changed(self.remove(sel));
                }
                let c = self.caret;
                let r = match (k.key, k.word) {
                    ("backspace", false) => self.prev_char(c)..c,
                    ("backspace", true) => self.prev_word(c)..c,
                    (_, false) => c..self.next_char(c),
                    (_, true) => c..self.next_word(c),
                };
                changed(self.remove(r))
            }
            "a" if k.all => {
                self.select_all();
                Edited::Kept
            }
            _ => match k.text.filter(|t| !t.chars().any(char::is_control)) {
                Some(t) => changed(self.insert(t, max, allow)),
                None => Edited::Ignored,
            },
        }
    }

    /// A clipboard key (`crate::field_clip`) on the field: a paste types `pasted`'s first line
    /// at the caret ([`TextEdit::insert`]); a copy or cut takes the selection, or the whole
    /// field when nothing is selected (`None` when that is empty: the clipboard keeps what it
    /// has), and a cut removes it.
    pub fn clip(
        &mut self,
        op: Clip,
        pasted: Option<&str>,
        max: usize,
        allow: impl Fn(char) -> bool,
    ) -> Option<String> {
        let sel = self.selection();
        let take = if sel.is_empty() {
            0..self.text.len()
        } else {
            sel
        };
        match op {
            Clip::Paste => {
                if let Some(p) = pasted {
                    self.insert(field_clip::first_line(p), max, allow);
                }
                None
            }
            Clip::Copy => (!take.is_empty()).then(|| self.text[take].to_owned()),
            Clip::Cut => {
                let out = (!take.is_empty()).then(|| self.text[take.clone()].to_owned());
                self.remove(take);
                out
            }
        }
    }
}

/// The char boundary of `text` nearest to `x`, given each boundary's x (`x_of`, the shaped
/// line's measure): a click's caret.
pub fn offset_at(text: &str, x: f32, x_of: impl Fn(usize) -> f32) -> usize {
    let mut best = (0, f32::INFINITY);
    for i in text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
    {
        let d = (x_of(i) - x).abs();
        if d < best.1 {
            best = (i, d);
        }
    }
    best.0
}

/// The horizontal scroll that keeps the caret (at `caret_x` in the text, `caret_w` wide) in a
/// field `width` wide showing text `text_w` wide, moving the last frame's `scroll` as little as
/// it can: none while the text fits, never past the text's end.
pub fn scroll_for(scroll: f32, caret_x: f32, caret_w: f32, width: f32, text_w: f32) -> f32 {
    let max = (text_w + caret_w - width).max(0.0);
    if max == 0.0 {
        return 0.0;
    }
    let mut s = scroll;
    if caret_x + caret_w - s > width {
        s = caret_x + caret_w - width;
    }
    if caret_x < s {
        s = caret_x;
    }
    s.clamp(0.0, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://rs-levels:8765";

    fn ks(s: &'static str) -> Keystroke {
        Keystroke::parse(s).expect("keystroke")
    }

    /// The key `s` as Windows and Linux read it.
    fn k(s: &'static str) -> Key<'static> {
        Key::on(Box::leak(Box::new(ks(s))), false)
    }

    /// The key `s` as macOS reads it.
    fn mac(s: &'static str) -> Key<'static> {
        Key::on(Box::leak(Box::new(ks(s))), true)
    }

    fn press(e: &mut TextEdit, s: &'static str) -> Edited {
        e.key(&k(s), 200, |_| true)
    }

    fn typed(e: &mut TextEdit, s: &str) -> Edited {
        e.key(&Key::plain("x", Some(s)), 200, |_| true)
    }

    /// The text with the caret as `|` and the selection in brackets.
    fn show(e: &TextEdit) -> String {
        let s = e.selection();
        let mut out = e.text().to_owned();
        if s.is_empty() {
            out.insert(e.caret(), '|');
        } else {
            out.insert(s.end, ']');
            out.insert(s.start, '[');
        }
        out
    }

    #[test]
    fn typing_starts_at_the_end_with_nothing_selected() {
        let mut e = TextEdit::new(URL);
        assert_eq!(e.caret(), URL.len());
        assert!(e.selection().is_empty());
        typed(&mut e, "/x");
        assert_eq!(e.text(), "http://rs-levels:8765/x");
    }

    #[test]
    fn arrows_home_and_end_move_the_caret() {
        let mut e = TextEdit::new("abc");
        press(&mut e, "left");
        assert_eq!(show(&e), "ab|c");
        press(&mut e, "home");
        assert_eq!(show(&e), "|abc");
        press(&mut e, "left");
        assert_eq!(show(&e), "|abc", "stops at the start");
        press(&mut e, "right");
        assert_eq!(show(&e), "a|bc");
        press(&mut e, "end");
        assert_eq!(show(&e), "abc|");
        press(&mut e, "right");
        assert_eq!(show(&e), "abc|", "stops at the end");
        typed(&mut e, "d");
        press(&mut e, "home");
        typed(&mut e, "_");
        assert_eq!(show(&e), "_|abcd");
    }

    #[test]
    fn shift_selects_and_an_arrow_ends_the_selection_at_its_side() {
        let mut e = TextEdit::new("abcdef");
        press(&mut e, "shift-left");
        press(&mut e, "shift-left");
        assert_eq!(show(&e), "abcd[ef]");
        assert_eq!(e.selected(), "ef");
        press(&mut e, "left");
        assert_eq!(show(&e), "abcd|ef");
        press(&mut e, "shift-home");
        assert_eq!(show(&e), "[abcd]ef");
        press(&mut e, "right");
        assert_eq!(show(&e), "abcd|ef");
        press(&mut e, "shift-end");
        assert_eq!(show(&e), "abcd[ef]");
        // Shift+arrow back over the anchor flips the selection.
        press(&mut e, "shift-left");
        press(&mut e, "shift-left");
        press(&mut e, "shift-left");
        assert_eq!(show(&e), "abc[d]ef");
    }

    #[test]
    fn ctrl_arrows_go_by_word_and_separators_split_urls() {
        let mut e = TextEdit::new(URL);
        press(&mut e, "home");
        press(&mut e, "ctrl-right");
        assert_eq!(show(&e), "http|://rs-levels:8765");
        press(&mut e, "ctrl-right");
        assert_eq!(show(&e), "http://rs-levels|:8765");
        press(&mut e, "ctrl-right");
        assert_eq!(show(&e), "http://rs-levels:8765|");
        press(&mut e, "ctrl-left");
        assert_eq!(show(&e), "http://rs-levels:|8765");
        press(&mut e, "ctrl-shift-left");
        assert_eq!(show(&e), "http://[rs-levels:]8765");
        press(&mut e, "ctrl-shift-right");
        assert_eq!(show(&e), "http://rs-levels[:]8765");
        // Paths: `\` and `.` separate too.
        let mut p = TextEdit::new(r"C:\lines\data\store-v1.tmp");
        press(&mut p, "ctrl-left");
        assert_eq!(show(&p), r"C:\lines\data\store-v1.|tmp");
        press(&mut p, "ctrl-left");
        assert_eq!(show(&p), r"C:\lines\data\|store-v1.tmp");
        press(&mut p, "ctrl-left");
        assert_eq!(show(&p), r"C:\lines\|data\store-v1.tmp");
        // Spaces too.
        let mut s = TextEdit::new("NQ  pair one");
        press(&mut s, "ctrl-left");
        press(&mut s, "ctrl-left");
        assert_eq!(show(&s), "NQ  |pair one");
        press(&mut s, "ctrl-left");
        assert_eq!(show(&s), "|NQ  pair one");
        press(&mut s, "ctrl-left");
        assert_eq!(show(&s), "|NQ  pair one");
    }

    #[test]
    fn double_click_selects_the_word_under_it() {
        let mut e = TextEdit::new(URL);
        // On "8765": just the port.
        e.mouse(Mouse::Down {
            at: 18,
            shift: false,
            clicks: 2,
        });
        assert_eq!(e.selected(), "8765");
        // On "rs-levels": the host, hyphen and all.
        e.select_word_at(9);
        assert_eq!(e.selected(), "rs-levels");
        e.select_word_at(0);
        assert_eq!(e.selected(), "http");
        // On the separators: their run.
        e.select_word_at(4);
        assert_eq!(e.selected(), "://");
        // At the end: the word before it.
        e.select_word_at(URL.len());
        assert_eq!(e.selected(), "8765");
        // A path's parts.
        let mut p = TextEdit::new(r"D:\lines\data.v1");
        p.select_word_at(5);
        assert_eq!(p.selected(), "lines");
        p.select_word_at(14);
        assert_eq!(p.selected(), "v1");
        // Empty text: nothing.
        let mut z = TextEdit::new("");
        z.select_word_at(0);
        assert_eq!(z.selection(), 0..0);
        // Typing replaces it.
        e.select_word_at(18);
        typed(&mut e, "9000");
        assert_eq!(e.text(), "http://rs-levels:9000");
    }

    #[test]
    fn clicks_place_extend_and_select() {
        let mut e = TextEdit::new("http://rs-leves:8765");
        // Click between "leve" and "s", type the missing "l".
        e.mouse(Mouse::Down {
            at: 14,
            shift: false,
            clicks: 1,
        });
        typed(&mut e, "l");
        assert_eq!(e.text(), URL);
        // Shift+click extends from the caret.
        e.mouse(Mouse::Down {
            at: 7,
            shift: true,
            clicks: 1,
        });
        assert_eq!(e.selected(), "rs-level");
        // Press and drag.
        e.mouse(Mouse::Down {
            at: 17,
            shift: false,
            clicks: 1,
        });
        e.mouse(Mouse::Drag { at: 19 });
        assert_eq!(e.selected(), "87");
        e.mouse(Mouse::Drag { at: 99 });
        assert_eq!(e.selected(), "8765", "past the end: to the end");
        e.mouse(Mouse::Drag { at: 16 });
        assert_eq!(e.selected(), ":");
        // A triple click: all.
        e.mouse(Mouse::Down {
            at: 3,
            shift: false,
            clicks: 3,
        });
        assert_eq!(e.selected(), URL);
        // The pointer moving a little while a double or triple click is held keeps its
        // selection.
        e.mouse(Mouse::Drag { at: 5 });
        assert_eq!(e.selected(), URL);
        e.mouse(Mouse::Down {
            at: 18,
            shift: false,
            clicks: 2,
        });
        e.mouse(Mouse::Drag { at: 19 });
        assert_eq!(e.selected(), "8765");
    }

    #[test]
    fn ctrl_a_selects_all_and_typing_replaces_the_selection() {
        let mut e = TextEdit::new("NQ pair");
        assert_eq!(press(&mut e, "ctrl-a"), Edited::Kept);
        assert_eq!(show(&e), "[NQ pair]");
        assert_eq!(typed(&mut e, "E"), Edited::Changed);
        assert_eq!(show(&e), "E|");
        // Cmd+A on macOS; not Ctrl+Shift+A (Cancel all) nor a plain "a".
        let mut m = TextEdit::new("xy");
        m.key(&mac("cmd-a"), 200, |_| true);
        assert_eq!(m.selected(), "xy");
        assert!(!k("ctrl-shift-a").all);
        assert!(!mac("ctrl-a").all);
        let mut p = TextEdit::new("xy");
        p.key(&Key::plain("a", Some("a")), 200, |_| true);
        assert_eq!(p.text(), "xya");
    }

    #[test]
    fn backspace_and_delete_take_the_selection_or_one_character() {
        let mut e = TextEdit::new("abcdef");
        press(&mut e, "left");
        assert_eq!(press(&mut e, "backspace"), Edited::Changed);
        assert_eq!(show(&e), "abcd|f");
        assert_eq!(press(&mut e, "delete"), Edited::Changed);
        assert_eq!(show(&e), "abcd|");
        assert_eq!(press(&mut e, "delete"), Edited::Kept, "nothing after");
        press(&mut e, "shift-left");
        press(&mut e, "shift-left");
        press(&mut e, "delete");
        assert_eq!(show(&e), "ab|");
        press(&mut e, "shift-home");
        press(&mut e, "backspace");
        assert_eq!(show(&e), "|");
        assert_eq!(press(&mut e, "backspace"), Edited::Kept, "nothing before");
    }

    #[test]
    fn ctrl_backspace_and_ctrl_delete_take_a_word() {
        let mut e = TextEdit::new(URL);
        press(&mut e, "ctrl-backspace");
        assert_eq!(show(&e), "http://rs-levels:|");
        press(&mut e, "ctrl-backspace");
        assert_eq!(show(&e), "http://|");
        press(&mut e, "home");
        press(&mut e, "ctrl-delete");
        assert_eq!(show(&e), "|://");
        // A selection goes first.
        let mut s = TextEdit::new("one two");
        press(&mut s, "shift-left");
        press(&mut s, "ctrl-backspace");
        assert_eq!(show(&s), "one tw|");
    }

    #[test]
    fn multibyte_text_is_never_split() {
        let mut e = TextEdit::new("aé€😀b");
        press(&mut e, "left");
        press(&mut e, "left");
        assert_eq!(show(&e), "aé€|😀b");
        press(&mut e, "backspace");
        assert_eq!(show(&e), "aé|😀b");
        press(&mut e, "shift-right");
        assert_eq!(e.selected(), "😀");
        typed(&mut e, "ü");
        assert_eq!(show(&e), "aéü|b");
        press(&mut e, "home");
        press(&mut e, "right");
        press(&mut e, "delete");
        assert_eq!(show(&e), "a|üb");
        // A click inside a character lands on its start.
        e.mouse(Mouse::Down {
            at: 2,
            shift: false,
            clicks: 1,
        });
        assert_eq!(show(&e), "a|üb");
        e.mouse(Mouse::Drag { at: 3 });
        assert_eq!(e.selected(), "ü");
        // Words are letters in any script.
        let mut w = TextEdit::new("día:größe");
        w.select_word_at(6);
        assert_eq!(w.selected(), "größe");
        press(&mut w, "ctrl-left");
        press(&mut w, "ctrl-left");
        assert_eq!(show(&w), "|día:größe");
    }

    #[test]
    fn typing_keeps_the_cap_and_the_filter() {
        let digits = |c: char| c.is_ascii_digit() || c == ',';
        let mut n = TextEdit::new("1,250");
        n.key(&Key::plain("x", Some("x")), 12, digits);
        assert_eq!(n.text(), "1,250", "refused");
        // A refused character leaves the selection.
        n.select_all();
        assert_eq!(n.key(&Key::plain("x", Some("x")), 12, digits), Edited::Kept);
        assert_eq!(n.selected(), "1,250");
        n.key(&Key::plain("9", Some("9")), 12, digits);
        assert_eq!(n.text(), "9");
        // The cap counts the selection as room.
        let mut c = TextEdit::new("abcde");
        assert_eq!(
            c.key(&Key::plain("f", Some("f")), 5, |_| true),
            Edited::Kept
        );
        press(&mut c, "shift-left");
        press(&mut c, "shift-left");
        assert!(c.insert("xyz", 5, |_| true));
        assert_eq!(c.text(), "abcxy");
        // Characters, not bytes.
        let mut u = TextEdit::new("");
        u.insert("ééééé", 3, |_| true);
        assert_eq!(u.text(), "ééé");
        // Control characters never type.
        assert_eq!(
            u.key(&Key::plain("enter", Some("\r")), 99, |_| true),
            Edited::Ignored
        );
    }

    #[test]
    fn alt_gr_and_option_type_their_characters() {
        let mut e = TextEdit::new("me");
        e.key(&k("ctrl-alt-q->@"), 200, |_| true);
        assert_eq!(e.text(), "me@");
        e.key(&mac("alt-e->\u{e9}"), 200, |_| true);
        assert_eq!(e.text(), "me@\u{e9}");
        // A command's Ctrl+Alt key, or Ctrl with a character, types nothing.
        assert_eq!(e.key(&k("ctrl-alt-b->b"), 200, |_| true), Edited::Ignored);
        assert_eq!(e.key(&k("ctrl-z->z"), 200, |_| true), Edited::Ignored);
        assert_eq!(e.text(), "me@\u{e9}");
    }

    #[test]
    fn other_keys_are_the_callers() {
        let mut e = TextEdit::new("abc");
        for s in ["enter", "escape", "up", "down", "tab", "f5", "ctrl-z"] {
            assert_eq!(press(&mut e, s), Edited::Ignored, "{s}");
        }
        assert_eq!(e, TextEdit::new("abc"));
    }

    #[test]
    fn macos_reads_alt_as_word_and_cmd_arrows_as_home_and_end() {
        let mut e = TextEdit::new(URL);
        e.key(&mac("alt-left"), 200, |_| true);
        assert_eq!(show(&e), "http://rs-levels:|8765");
        e.key(&mac("cmd-shift-left"), 200, |_| true);
        assert_eq!(show(&e), "[http://rs-levels:]8765");
        e.key(&mac("cmd-right"), 200, |_| true);
        assert_eq!(show(&e), "http://rs-levels:8765|");
        e.key(&mac("alt-backspace"), 200, |_| true);
        assert_eq!(show(&e), "http://rs-levels:|");
        // Ctrl+Left isn't a word move on macOS, nor Alt+Left elsewhere.
        assert!(!mac("ctrl-left").word);
        assert!(!k("alt-left").word);
    }

    #[test]
    fn copy_and_cut_take_the_selection_else_the_whole_field() {
        let mut e = TextEdit::new(URL);
        e.select_word_at(18);
        assert_eq!(e.clip(Clip::Copy, None, 200, |_| true), Some("8765".into()));
        assert_eq!(e.text(), URL);
        assert_eq!(e.clip(Clip::Cut, None, 200, |_| true), Some("8765".into()));
        assert_eq!(show(&e), "http://rs-levels:|");
        // Nothing selected: the whole field (#264).
        assert_eq!(
            e.clip(Clip::Copy, None, 200, |_| true),
            Some("http://rs-levels:".into())
        );
        assert_eq!(
            e.clip(Clip::Cut, None, 200, |_| true),
            Some("http://rs-levels:".into())
        );
        assert_eq!(show(&e), "|");
        // Empty: the clipboard keeps what it has.
        assert_eq!(e.clip(Clip::Copy, None, 200, |_| true), None);
        assert_eq!(e.clip(Clip::Cut, None, 200, |_| true), None);
    }

    #[test]
    fn a_paste_types_its_first_line_at_the_caret() {
        let mut e = TextEdit::new("http://:8765");
        press(&mut e, "ctrl-left");
        press(&mut e, "left");
        assert_eq!(
            e.clip(Clip::Paste, Some("rs-levels\nsecond line\n"), 200, |_| true),
            None
        );
        assert_eq!(show(&e), "http://rs-levels|:8765");
        // Over the selection.
        e.select_word_at(18);
        e.clip(Clip::Paste, Some("  9000\r\n"), 200, |_| true);
        assert_eq!(show(&e), "http://rs-levels:9000|");
        // Through the filter and the cap; an empty clipboard changes nothing.
        let mut n = TextEdit::new("12");
        press(&mut n, "home");
        n.clip(Clip::Paste, Some("$3,4x5"), 5, |c| c.is_ascii_digit());
        assert_eq!(show(&n), "345|12");
        n.clip(Clip::Paste, Some(" \r\n"), 5, |_| true);
        n.clip(Clip::Paste, None, 5, |_| true);
        assert_eq!(show(&n), "345|12");
    }

    #[test]
    fn the_edit_keys_are_the_fields_while_typing() {
        for s in [
            "left",
            "shift-right",
            "ctrl-left",
            "ctrl-shift-right",
            "home",
            "shift-end",
            "backspace",
            "ctrl-backspace",
            "delete",
            "ctrl-delete",
            "ctrl-a",
        ] {
            assert!(edit_key_on(&ks(s), false), "{s}");
        }
        for s in [
            "alt-left",
            "ctrl-shift-a",
            "ctrl-alt-left",
            "a",
            "up",
            "enter",
        ] {
            assert!(!edit_key_on(&ks(s), false), "{s}");
        }
        for s in ["alt-left", "cmd-shift-right", "cmd-a", "alt-backspace"] {
            assert!(edit_key_on(&ks(s), true), "mac {s}");
        }
        for s in ["ctrl-left", "cmd-alt-left"] {
            assert!(!edit_key_on(&ks(s), true), "mac {s}");
        }
    }

    #[test]
    fn a_click_lands_on_the_nearest_boundary() {
        // Monospace 10 px a character.
        let x_of = |i: usize| i as f32 * 10.0;
        assert_eq!(offset_at("abcd", -5.0, x_of), 0);
        assert_eq!(offset_at("abcd", 14.0, x_of), 1);
        assert_eq!(offset_at("abcd", 16.0, x_of), 2);
        assert_eq!(offset_at("abcd", 400.0, x_of), 4);
        assert_eq!(offset_at("", 30.0, x_of), 0);
        // Multibyte: only char boundaries are candidates.
        let t = "é😀";
        let x_of = |i: usize| t[..i].chars().count() as f32 * 10.0;
        assert_eq!(offset_at(t, 12.0, x_of), 2);
        assert_eq!(offset_at(t, 19.0, x_of), 6);
    }

    #[test]
    fn long_text_scrolls_to_keep_the_caret_in_view() {
        // Fits: never scrolled.
        assert_eq!(scroll_for(30.0, 50.0, 1.0, 100.0, 80.0), 0.0);
        // The caret at the end of a long line: the end shows, the start hidden at the left.
        assert_eq!(scroll_for(0.0, 300.0, 1.0, 100.0, 300.0), 201.0);
        // Moving left inside the view keeps the scroll.
        assert_eq!(scroll_for(201.0, 250.0, 1.0, 100.0, 300.0), 201.0);
        // Past its left edge: the caret at the left edge.
        assert_eq!(scroll_for(201.0, 120.0, 1.0, 100.0, 300.0), 120.0);
        assert_eq!(scroll_for(201.0, 0.0, 1.0, 100.0, 300.0), 0.0);
        // Text deleted from the end: never scrolled past it.
        assert_eq!(scroll_for(201.0, 150.0, 1.0, 100.0, 150.0), 51.0);
    }
}
