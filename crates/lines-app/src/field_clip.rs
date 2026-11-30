//! Clipboard keys for the app's single-line text fields: Ctrl+V or Shift+Insert pastes, Ctrl+C
//! copies, Ctrl+X cuts (Cmd on macOS; Ctrl is taken there too). A field with a caret
//! (`crate::text_edit`, [`edit_key`]) pastes at the caret over the selection and copies or cuts
//! the selection, else the whole field. The fields without one yet (searches, numbers, hex,
//! order sizes) type a paste at the end, as a key would; a copy takes the whole field and a cut
//! empties it ([`apply`]).
//!
//! A paste types the clipboard's first line, trimmed (a copied key or URL often ends in a
//! newline), without control characters, each character through the field's own filter and
//! up to its length cap, exactly as typing it would. The edit is GPUI-free ([`apply`]);
//! [`key`] and [`with`] read and write the clipboard for a view.

use gpui::{App, ClipboardItem, Keystroke};

use crate::text_edit::{Edited, Key, TextEdit};

/// A clipboard key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clip {
    Paste,
    Copy,
    Cut,
}

impl Clip {
    /// The clipboard key `k` is, if any. Never with Alt (AltGr types text) or Shift on a letter
    /// (Ctrl+Shift+C and Ctrl+Shift+X are commands).
    pub fn of(k: &Keystroke) -> Option<Clip> {
        let m = k.modifiers;
        if m.alt {
            return None;
        }
        let cmd = m.control || m.platform;
        match k.key.as_str() {
            "v" if cmd && !m.shift => Some(Clip::Paste),
            "c" if cmd && !m.shift => Some(Clip::Copy),
            "x" if cmd && !m.shift => Some(Clip::Cut),
            "insert" if m.shift && !cmd => Some(Clip::Paste),
            _ => None,
        }
    }
}

/// What a paste of `clip` types: its first non-blank line, trimmed (CRLF too).
pub fn first_line(clip: &str) -> &str {
    clip.trim().lines().next().unwrap_or("").trim()
}

/// Type `text` at the end of `buf` as it stands (a typed key, or a paste's line): the
/// characters `allow` takes, no control characters, until `buf` holds `max` characters.
/// Returns whether `buf` changed.
pub fn type_with(buf: &mut String, text: &str, max: usize, allow: impl Fn(char) -> bool) -> bool {
    let room = max.saturating_sub(buf.chars().count());
    let before = buf.len();
    buf.extend(
        text.chars()
            .filter(|c| !c.is_control() && allow(*c))
            .take(room),
    );
    buf.len() != before
}

/// Type `clip`'s first line ([`first_line`]) at the end of `buf` ([`type_with`]).
pub fn paste_with(buf: &mut String, clip: &str, max: usize, allow: impl Fn(char) -> bool) -> bool {
    type_with(buf, first_line(clip), max, allow)
}

/// `op` on a field holding `buf`: a paste types `pasted` ([`paste_with`]); a copy or a cut
/// returns the field's text for the clipboard (`None` when empty: the clipboard keeps what it
/// has), and a cut empties the field.
pub fn apply(
    buf: &mut String,
    op: Clip,
    pasted: Option<&str>,
    max: usize,
    allow: impl Fn(char) -> bool,
) -> Option<String> {
    match op {
        Clip::Paste => {
            if let Some(p) = pasted {
                paste_with(buf, p, max, allow);
            }
            None
        }
        Clip::Copy => (!buf.is_empty()).then(|| buf.clone()),
        Clip::Cut => (!buf.is_empty()).then(|| std::mem::take(buf)),
    }
}

/// The clipboard's text.
pub fn read(cx: &App) -> Option<String> {
    cx.read_from_clipboard().and_then(|c| c.text())
}

/// Put `text` on the clipboard.
pub fn write(cx: &App, text: String) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
}

/// A clipboard key on a field kept by a model: `edit` gets the key and, for a paste, the
/// clipboard's text, and returns the text to copy, if any. Returns whether `k` was a clipboard
/// key (used even when it changed nothing, so it never reaches a binding).
pub fn with(
    k: &Keystroke,
    cx: &App,
    edit: impl FnOnce(Clip, Option<&str>) -> Option<String>,
) -> bool {
    let Some(op) = Clip::of(k) else {
        return false;
    };
    let pasted = if op == Clip::Paste { read(cx) } else { None };
    if let Some(text) = edit(op, pasted.as_deref()) {
        write(cx, text);
    }
    true
}

/// A clipboard key on the field `buf` ([`apply`]). Returns whether `k` was one.
pub fn key(
    k: &Keystroke,
    buf: &mut String,
    max: usize,
    allow: impl Fn(char) -> bool,
    cx: &App,
) -> bool {
    with(k, cx, |op, pasted| apply(buf, op, pasted, max, allow))
}

/// A key on the field `edit` (`crate::text_edit`): a clipboard key on its selection
/// ([`TextEdit::clip`]), else a caret, selection, delete or typed key ([`TextEdit::key`]), within
/// `max` characters that `allow` takes. Enter, Esc and the rest come back
/// [`Edited::Ignored`] for the field's own meaning.
pub fn edit_key(
    k: &Keystroke,
    edit: &mut TextEdit,
    max: usize,
    allow: impl Fn(char) -> bool,
    cx: &App,
) -> Edited {
    let mut changed = false;
    if with(k, cx, |op, pasted| {
        let before = edit.text().to_owned();
        let out = edit.clip(op, pasted, max, &allow);
        changed = edit.text() != before;
        out
    }) {
        return if changed {
            Edited::Changed
        } else {
            Edited::Kept
        };
    }
    edit.key(&Key::of(k), max, allow)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ks(s: &'static str) -> Keystroke {
        Keystroke::parse(s).expect("keystroke")
    }

    fn paste_into(buf: &mut String, clip: &str, max: usize) -> bool {
        paste_with(buf, clip, max, |_| true)
    }

    #[test]
    fn the_clipboard_keys() {
        assert_eq!(Clip::of(&ks("ctrl-v")), Some(Clip::Paste));
        assert_eq!(Clip::of(&ks("cmd-v")), Some(Clip::Paste));
        assert_eq!(Clip::of(&ks("shift-insert")), Some(Clip::Paste));
        assert_eq!(Clip::of(&ks("ctrl-c")), Some(Clip::Copy));
        assert_eq!(Clip::of(&ks("ctrl-x")), Some(Clip::Cut));
        // Commands and typed text are not.
        for k in [
            "ctrl-shift-c",
            "ctrl-shift-x",
            "ctrl-alt-v",
            "v",
            "insert",
            "ctrl-insert",
        ] {
            assert_eq!(Clip::of(&ks(k)), None, "{k}");
        }
    }

    #[test]
    fn the_clipboard_keys_are_no_bindings() {
        // A field being typed gets them: the workspace runs no command for them.
        for k in ["ctrl-v", "ctrl-c", "ctrl-x", "shift-insert"] {
            assert_eq!(crate::commands::command_for(&ks(k)), None, "{k}");
        }
    }

    #[test]
    fn a_paste_types_the_first_line() {
        let mut b = "http://".to_owned();
        assert!(paste_into(&mut b, "example.com/x\nsecond line\n", 200));
        assert_eq!(b, "http://example.com/x");
        let mut b = String::new();
        paste_into(&mut b, "\r\n  key-123\r\nmore", 200);
        assert_eq!(b, "key-123");
        let mut b = String::new();
        paste_into(&mut b, "a\tb", 200);
        assert_eq!(b, "ab", "no control characters");
    }

    #[test]
    fn an_empty_clipboard_pastes_nothing() {
        let mut b = "abc".to_owned();
        assert!(!paste_into(&mut b, "", 200));
        assert!(!paste_into(&mut b, " \r\n \n", 200));
        assert_eq!(b, "abc");
        assert_eq!(apply(&mut b, Clip::Paste, None, 200, |_| true), None);
        assert_eq!(b, "abc");
    }

    #[test]
    fn a_paste_stops_at_the_cap_and_keeps_the_filter() {
        let mut b = "ab".to_owned();
        paste_into(&mut b, "cdefgh", 5);
        assert_eq!(b, "abcde");
        assert!(!paste_into(&mut b, "x", 5), "full");
        let mut n = String::new();
        paste_with(&mut n, "$1,250.00", 12, |c| c.is_ascii_digit() || c == ',');
        assert_eq!(n, "1,25000");
        // Characters, not bytes.
        let mut b = String::new();
        paste_into(&mut b, "ééééé", 3);
        assert_eq!(b, "ééé");
    }

    #[test]
    fn copy_and_cut_take_the_whole_field() {
        let mut b = "value".to_owned();
        assert_eq!(
            apply(&mut b, Clip::Copy, None, 200, |_| true),
            Some("value".into())
        );
        assert_eq!(b, "value");
        assert_eq!(
            apply(&mut b, Clip::Cut, None, 200, |_| true),
            Some("value".into())
        );
        assert_eq!(b, "");
        // An empty field leaves the clipboard alone.
        assert_eq!(apply(&mut b, Clip::Copy, None, 200, |_| true), None);
        assert_eq!(apply(&mut b, Clip::Cut, None, 200, |_| true), None);
    }
}
