//! Orders typed in plain words (the Commands menu's order ticket, a local model's answer and
//! the agent's `stage_order` legs). Pure: no GPUI, no I/O, no floats.
//!
//! Two steps, kept apart so every path ends in the same exact resolver:
//! - [`parse`]: a fixed grammar over the typed words ("buy 10 MES at 7700 10pt bracket") into a
//!   [`ParsedOrderIntent`] of raw strings. Anything it doesn't know is refused, never guessed:
//!   a negation, a condition, a second order, a question, an unknown word. A local model's JSON
//!   answer has the same shape and skips this step.
//! - [`resolve`]: the raw strings onto the product's exact grid. Prices parse with the
//!   product's `PriceScale` and must sit on a tick (off-grid input names the two ticks either
//!   side, never rounds); offsets parse with `brackets::parse_amount` (points or ticks);
//!   protective legs must sit on their side of the entry.

use std::fmt::Write as _;

use lines_core::{ContractKey, Price, Product, Qty};
use lines_trading::{Money, OrderKind, Side};
use serde::{Deserialize, Serialize};

use crate::brackets::{BracketUnits, parse_amount};
use crate::chart_refs::{ChartRefs, Found, Vocab};

/// An order as words name it: every field a raw string, resolved only by [`resolve`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParsedOrderIntent {
    /// A catalog product symbol (`MES`), any case.
    pub symbol: String,
    /// `buy` or `sell`.
    pub side: String,
    /// `market`, `limit` or `stop`.
    pub kind: String,
    /// Contracts, in the product's quantity units (`10`).
    pub qty: String,
    /// The limit price or stop trigger (`7700`); none for a market order.
    pub entry_price: Option<String>,
    /// The stop loss: a price (`7690`) or an offset from the entry (`10pt`, `40t`).
    pub stop_leg: Option<String>,
    /// The take profit: a price or an offset, as `stop_leg`.
    pub target_leg: Option<String>,
}

/// What the grammar made of the typed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reflex {
    /// No order here (no side, no size or no product): the text is a command search.
    NotOrder,
    /// Looks like an order but is refused outright (a negation, a condition, two orders, a
    /// question): never sent anywhere, a local model included.
    Refused(String),
    /// Looks like an order with a word the grammar doesn't know: a local model may try it.
    Unclear(String),
    Parsed(ParsedOrderIntent),
}

/// Words that make the text something other than one plain new order.
const REFUSE: &[(&str, &str)] = &[
    ("then", "one order at a time"),
    ("don't", "a negation can't be an order"),
    ("dont", "a negation can't be an order"),
    ("won't", "a negation can't be an order"),
    ("wont", "a negation can't be an order"),
    ("can't", "a negation can't be an order"),
    ("cant", "a negation can't be an order"),
    ("cannot", "a negation can't be an order"),
    ("without", "a negation can't be an order"),
    (
        "once",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "after",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "before",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "until",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "whenever",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "hits",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "breaks",
        "a condition can't be an order: place it when it applies",
    ),
    ("tomorrow", "only an order to place now"),
    ("later", "only an order to place now"),
    ("not", "a negation can't be an order"),
    ("never", "a negation can't be an order"),
    ("no", "a negation can't be an order"),
    (
        "if",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "unless",
        "a condition can't be an order: place it when it applies",
    ),
    (
        "when",
        "a condition can't be an order: place it when it applies",
    ),
    ("or", "say one order exactly"),
    ("maybe", "say one order exactly"),
    (
        "cancel",
        "only new orders here: cancel from the DOM or chart",
    ),
    ("flatten", "only new orders here: use Flatten"),
    ("close", "only new orders here: use Flatten"),
    ("modify", "only new orders here"),
    ("move", "only new orders here"),
    ("reverse", "only new orders here: use Reverse"),
];

/// Contractions of "not" typed without the apostrophe.
const NOT_WORDS: &[&str] = &[
    "doesnt", "didnt", "shouldnt", "wouldnt", "couldnt", "isnt", "arent", "wasnt", "werent",
    "mustnt", "havent", "hasnt", "hadnt", "neednt", "aint", "nor", "hold", "avoid",
];

/// Words that carry nothing in an order sentence.
const FILLER: &[&str] = &[
    "set",
    "a",
    "an",
    "the",
    "place",
    "put",
    "enter",
    "send",
    "submit",
    "make",
    "order",
    "to",
    "with",
    "and",
    "please",
    "for",
    "of",
    "contracts",
    "contract",
    "cts",
    "lots",
    "lot",
    "x",
    "me",
    "i",
    "want",
    "would",
    "like",
    "in",
    "on",
    "my",
    "new",
    "entry",
    "price",
    "plus",
    "using",
    "go",
    "get",
];

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word(String),
    /// A plain number, `$` and thousands commas removed (`7700`, `68.50`).
    Num(String),
    /// A distance with its unit: `10pt`, `40t`.
    Amount(String),
    At,
    /// A price on the chart by name, with an offset: `vwap`, `overnight low - 4t`
    /// ([`resolve_ref`]).
    Ref(String),
}

/// The longest name read as one chart reference (`opening range high` is 3 words).
const MAX_NAME_WORDS: usize = 7;

fn is_number(s: &str) -> bool {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    !(int.is_empty() && frac.is_empty())
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

/// The unit a word names, if it is one.
fn unit_of(w: &str) -> Option<BracketUnits> {
    match w {
        "pt" | "pts" | "point" | "points" | "p" => Some(BracketUnits::Points),
        "t" | "tk" | "tick" | "ticks" | "tks" => Some(BracketUnits::Ticks),
        _ => None,
    }
}

fn amount_text(n: &str, u: BracketUnits) -> String {
    format!("{n}{}", u.suffix())
}

/// Lowercase words, numbers and `@`; a thousands comma inside a number goes, any other comma
/// separates words. A catalog symbol with `/`, `-` or `.` in it (`BTC/USD`, `BTC-PERP.KR`)
/// stays one word, and a minus sign before a number stays on it (`-10`: refused, never read as
/// `10`).
fn tokens(text: &str, is_symbol: &dyn Fn(&str) -> bool, vocab: &Vocab) -> Vec<Tok> {
    let lower = text
        .to_lowercase()
        .replace(['\u{2019}', '\u{2018}', '`'], "'")
        .replace('\u{2212}', "-");
    let mut clean = String::with_capacity(lower.len() + 8);
    for raw in lower.split_whitespace() {
        // A sign on its own is a word (`VWAP - 2pt`), never dropped as punctuation.
        if raw == "-" || raw == "+" {
            clean.push_str(if raw == "-" { " minus " } else { " plus " });
            continue;
        }
        let start = raw.len() - raw.trim_start_matches('(').len();
        let core = raw[start..].trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
        if core.contains(['/', '-', '.']) && !is_number(core) && is_symbol(core) {
            clean_word(&raw[..start], &mut clean);
            clean.push(' ');
            clean.push_str(core);
            clean.push(' ');
            clean_word(&raw[start + core.len()..], &mut clean);
        } else {
            clean_word(raw, &mut clean);
        }
        clean.push(' ');
    }
    let words: Vec<&str> = clean.split_whitespace().collect();
    let mut out = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let w = words[i];
        if let Some(k) = name_at(&words, i, is_symbol, vocab) {
            let name = crate::chart_refs::normalize(&words[i..i + k].join(" "), vocab.terms());
            let mut j = i + k;
            let mut offset = offset_after(&words, j);
            if let Some((_, _, used)) = &offset {
                j += used;
            } else if let [.., Tok::Amount(a), Tok::Word(dir)] = out.as_slice()
                && let Some(sign) = direction(dir)
            {
                offset = Some((sign, a.clone(), 0));
                out.truncate(out.len() - 2);
            }
            out.push(Tok::Ref(match offset {
                Some((sign, a, _)) => format!("{name} {sign} {a}"),
                None => name,
            }));
            i = j;
            continue;
        }
        if w == "@" {
            out.push(Tok::At);
        } else if is_number(w) {
            match words.get(i + 1).and_then(|n| unit_of(n)) {
                Some(u) => {
                    out.push(Tok::Amount(amount_text(w, u)));
                    i += 1;
                }
                None => out.push(Tok::Num(w.to_owned())),
            }
        } else {
            // `10pt`, `40t`, `20ticks`: a number with its unit attached.
            let split = w.find(|c: char| !c.is_ascii_digit() && c != '.');
            match split.map(|at| w.split_at(at)) {
                Some((n, u)) if !n.is_empty() && is_number(n) && unit_of(u).is_some() => {
                    out.push(Tok::Amount(amount_text(n, unit_of(u).unwrap_or_default())));
                }
                _ => out.push(Tok::Word(w.to_owned())),
            }
        }
        i += 1;
    }
    out
}

/// How many words from `i` name a price on the chart (the longest), if any. A name never
/// starts with a grammar word or a product symbol, and never swallows the number of a
/// distance (`vwap minus 2 points`: the name is `vwap`).
fn name_at(
    words: &[&str],
    i: usize,
    is_symbol: &dyn Fn(&str) -> bool,
    vocab: &Vocab,
) -> Option<usize> {
    let w = words[i];
    if w == "@" || is_symbol(w) {
        return None;
    }
    // A grammar or filler word starts a name only as part of a longer one (`point of
    // control`, `plus half risk interval`), never alone.
    let min = if crate::chart_refs::is_grammar(w) || FILLER.contains(&w) {
        2
    } else {
        1
    };
    let max = MAX_NAME_WORDS.min(words.len() - i);
    (min..=max).rev().find(|&k| {
        let last = words[i + k - 1];
        let unit_next = words.get(i + k).is_some_and(|n| unit_of(n).is_some());
        let numeric = is_number(last.trim_start_matches(['+', '-']))
            || matches!(last, "one" | "two" | "three" | "four" | "five" | "half");
        !(unit_next && numeric) && vocab.is_name(&words[i..i + k])
    })
}

/// `above` / `over` (+) or `below` / `under` (−).
fn direction(w: &str) -> Option<char> {
    match w {
        "above" | "over" => Some('+'),
        "below" | "under" => Some('-'),
        _ => None,
    }
}

/// An offset after a name: `plus 2 points`, `- 4t`, `+2pt`, `below 2 ticks`. (sign, amount,
/// words used).
fn offset_after(words: &[&str], j: usize) -> Option<(char, String, usize)> {
    let amount = |at: usize| -> Option<(String, usize)> {
        let w = *words.get(at)?;
        if is_number(w) {
            let u = unit_of(words.get(at + 1)?)?;
            return Some((amount_text(w, u), 2));
        }
        let split = w.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let (n, u) = w.split_at(split);
        (is_number(n) && unit_of(u).is_some())
            .then(|| (amount_text(n, unit_of(u).unwrap_or_default()), 1))
    };
    let w = *words.get(j)?;
    let sign = match w {
        "plus" | "+" => Some('+'),
        "minus" | "-" => Some('-'),
        w => direction(w),
    };
    if let Some(s) = sign {
        let (a, k) = amount(j + 1)?;
        return Some((s, a, k + 1));
    }
    // `+2pt`, `-4t`, `-2 points`.
    let s = w.chars().next().filter(|c| matches!(c, '+' | '-'))?;
    let rest = &w[1..];
    if is_number(rest) {
        let u = unit_of(words.get(j + 1)?)?;
        return Some((s, amount_text(rest, u), 2));
    }
    let split = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (n, u) = rest.split_at(split);
    (is_number(n) && unit_of(u).is_some())
        .then(|| (s, amount_text(n, unit_of(u).unwrap_or_default()), 1))
}

/// One whitespace-free piece of the lowercased text into `clean`, punctuation as spaces.
fn clean_word(word: &str, clean: &mut String) {
    let chars: Vec<char> = word.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        match c {
            // A minus sign: kept on the number it starts (`-10`), so a negative size or price
            // is refused rather than read without its sign. Between words or numbers
            // (`stop-loss`, `7700-7710`) it separates them.
            '-' if chars
                .get(i + 1)
                .is_some_and(|c| c.is_ascii_digit() || *c == '.')
                && (i == 0 || !chars[i - 1].is_alphanumeric()) =>
            {
                clean.push('-');
            }
            // A sign between a name and a number (`vwap-2pt`, `vwap+2pt`): a word of its own,
            // never dropped.
            '-' | '+'
                if i > 0
                    && chars[i - 1].is_alphabetic()
                    && chars.get(i + 1).is_some_and(char::is_ascii_digit) =>
            {
                clean.push_str(if c == '-' { " minus " } else { " plus " });
            }
            ',' => {
                let digit = |j: Option<&char>| j.is_some_and(|c| c.is_ascii_digit());
                let thousands = i > 0
                    && digit(chars.get(i - 1))
                    && chars
                        .get(i + 1..i + 4)
                        .is_some_and(|d| d.iter().all(char::is_ascii_digit))
                    && !digit(chars.get(i + 4));
                if !thousands {
                    clean.push(' ');
                }
            }
            '@' => clean.push_str(" @ "),
            '$' => clean.push(' '),
            '-' | ';' | ':' | '!' | '(' | ')' => clean.push(' '),
            // Kept as its own word: refused below.
            '?' => clean.push_str(" ? "),
            // A sentence's full stop, never a decimal point.
            '.' if !chars.get(i + 1).is_some_and(char::is_ascii_digit) => clean.push(' '),
            _ => clean.push(c),
        }
    }
}

fn side_of(w: &str) -> Option<&'static str> {
    match w {
        "buy" | "long" => Some("buy"),
        "sell" | "short" => Some("sell"),
        _ => None,
    }
}

/// A leg a word names: stop loss or take profit.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum LegWord {
    Stop,
    Target,
    Both,
}

/// The leg named at `toks[i]` and how many words it took (`take profit`: 2).
fn leg_at(toks: &[Tok], i: usize) -> Option<(LegWord, usize)> {
    let w = |j: usize| match toks.get(j) {
        Some(Tok::Word(w)) => Some(w.as_str()),
        _ => None,
    };
    match w(i)? {
        "sl" | "stoploss" => Some((LegWord::Stop, 1)),
        "stop" if w(i + 1) == Some("loss") => Some((LegWord::Stop, 2)),
        "stop" => Some((LegWord::Stop, 1)),
        "tp" | "target" | "takeprofit" => Some((LegWord::Target, 1)),
        "take" if w(i + 1) == Some("profit") => Some((LegWord::Target, 2)),
        "profit" if w(i + 1) == Some("target") => Some((LegWord::Target, 2)),
        "profit" => Some((LegWord::Target, 1)),
        "bracket" | "brackets" | "oco" => Some((LegWord::Both, 1)),
        _ => None,
    }
}

/// Why the grammar stopped: [`Reflex`]'s two refusals, without a parsed order's weight.
enum Halt {
    Refused(String),
    Unclear(String),
}

#[derive(Default)]
struct Draft {
    side: Option<&'static str>,
    kind: Option<&'static str>,
    qty: Option<String>,
    symbol: Option<String>,
    entry: Option<String>,
    stop: Option<String>,
    target: Option<String>,
}

fn set(slot: &mut Option<String>, v: String, what: &str) -> Result<(), Halt> {
    if slot.is_some() {
        return Err(Halt::Refused(format!("two {what}s: one order at a time")));
    }
    *slot = Some(v);
    Ok(())
}

/// The typed text as one order, or why not. Allocation is fine (once per keystroke); no
/// floats, no lookups beyond the product catalog.
#[cfg(test)]
pub fn parse(text: &str) -> Reflex {
    parse_with(text, catalog_symbol, &Vocab::new(None))
}

/// [`parse`] knowing the names on `refs`' chart too (its level labels and spoken terms).
pub fn parse_on(text: &str, refs: &ChartRefs) -> Reflex {
    parse_with(text, catalog_symbol, &Vocab::new(Some(refs)))
}

fn catalog_symbol(s: &str) -> bool {
    lines_feed::catalog::by_symbol(s).is_some()
}

fn parse_with(text: &str, is_symbol: impl Fn(&str) -> bool, vocab: &Vocab) -> Reflex {
    let toks = tokens(text, &is_symbol, vocab);
    // Order-like at all: a side, a size and a product.
    let has_side = toks
        .iter()
        .any(|t| matches!(t, Tok::Word(w) if side_of(w).is_some()));
    let has_symbol = toks
        .iter()
        .any(|t| matches!(t, Tok::Word(w) if side_of(w).is_none() && is_symbol(w)));
    let has_num = toks.iter().any(|t| match t {
        Tok::Num(_) => true,
        // `-10`: refused below as a negative number.
        Tok::Word(w) => w.strip_prefix('-').is_some_and(is_number),
        _ => false,
    });
    if !(has_side && has_symbol && has_num) {
        return Reflex::NotOrder;
    }
    if let Some(why) = refusal_in(&toks) {
        return Reflex::Refused(why);
    }
    match walk(&toks, &is_symbol) {
        Ok(d) => finish(d),
        Err(Halt::Refused(why)) => Reflex::Refused(why),
        Err(Halt::Unclear(why)) => Reflex::Unclear(why),
    }
}

fn refusal_in(toks: &[Tok]) -> Option<String> {
    toks.iter().find_map(|t| match t {
        Tok::Word(w) if w == "?" => Some("a question can't be an order".to_owned()),
        // `-10`: a negative size or price, never read as `10`.
        Tok::Word(w)
            if w.strip_prefix('-')
                .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit() || c == '.')) =>
        {
            Some("a size or price can't be negative".to_owned())
        }
        // Any contraction of "not" (shouldn't, doesn't, isn't…), with or without its apostrophe.
        Tok::Word(w) if w.ends_with("n't") || NOT_WORDS.contains(&w.as_str()) => {
            Some("a negation can't be an order".to_owned())
        }
        Tok::Word(w) => REFUSE
            .iter()
            .find(|(r, _)| *r == w.as_str())
            .map(|(_, why)| (*why).to_owned()),
        _ => None,
    })
}

/// Whether `text` names a side (buy, sell, long, short): only such words are asked of a
/// local model.
pub fn mentions_side(text: &str) -> bool {
    tokens(text, &catalog_symbol, &Vocab::new(None))
        .iter()
        .any(|t| matches!(t, Tok::Word(w) if side_of(w).is_some()))
}

/// Why `text` can never be an order (a negation, a condition, a question, a second order),
/// whether or not it reads as one: checked before a local model is asked, so no model ever
/// turns such words into an order.
#[cfg(test)]
pub fn refusal(text: &str) -> Option<String> {
    refusal_in(&tokens(text, &catalog_symbol, &Vocab::new(None)))
}

/// [`refusal`] with the chart's names read first (`parse_on`'s order): a chart label or a
/// drawing's name holding a refusal word ("not filled gap", "if broken") is a name there,
/// so it doesn't keep the words from the model.
pub fn refusal_on(text: &str, refs: &ChartRefs) -> Option<String> {
    refusal_in(&tokens(text, &catalog_symbol, &Vocab::new(Some(refs))))
}

fn walk(toks: &[Tok], is_symbol: &impl Fn(&str) -> bool) -> Result<Draft, Halt> {
    let mut d = Draft::default();
    let mut i = 0;
    let num = |j: usize| match toks.get(j) {
        Some(Tok::Num(n)) => Some(n.clone()),
        _ => None,
    };
    // A price after `at` / `@` / a kind word: `at 7700`, `@ 7700`, `limit at 7700`.
    let price_after = |j: usize| -> Option<(String, usize)> {
        let value = |k: usize| match toks.get(k) {
            Some(Tok::Ref(r)) => Some(r.clone()),
            _ => num(k),
        };
        match toks.get(j) {
            Some(Tok::Num(n)) | Some(Tok::Ref(n)) => Some((n.clone(), 1)),
            Some(Tok::At) => value(j + 1).map(|n| (n, 2)),
            Some(Tok::Word(w)) if w == "at" => value(j + 1).map(|n| (n, 2)),
            _ => None,
        }
    };
    while i < toks.len() {
        match &toks[i] {
            Tok::Word(w) if side_of(w).is_some() => {
                let s = side_of(w);
                if d.side.is_some_and(|x| Some(x) != s) {
                    return Err(Halt::Refused(
                        "both buy and sell: one order at a time".into(),
                    ));
                }
                d.side = s;
                i += 1;
            }
            Tok::Num(n) => {
                // `10 MES`, `10 contracts of MES`, `10 x MES`.
                let mut j = i + 1;
                while matches!(toks.get(j), Some(Tok::Word(w)) if matches!(w.as_str(), "contracts" | "contract" | "cts" | "lots" | "lot" | "x" | "of"))
                {
                    j += 1;
                }
                match toks.get(j) {
                    Some(Tok::Word(w)) if is_symbol(w) && side_of(w).is_none() => {
                        set(&mut d.qty, n.clone(), "size")?;
                        set(&mut d.symbol, w.clone(), "product")?;
                        i = j + 1;
                    }
                    _ => {
                        // A bare number after a size and product with no price yet: the price
                        // (`buy 10 MES 7700`), otherwise unplaced.
                        if d.symbol.is_some() && d.entry.is_none() {
                            d.entry = Some(n.clone());
                            i += 1;
                        } else {
                            return Err(Halt::Unclear(format!("what is {n}?")));
                        }
                    }
                }
            }
            Tok::At | Tok::Word(_) if price_after(i).is_some_and(|(_, k)| k == 2) => {
                let (p, k) = price_after(i).unwrap_or_default();
                set(&mut d.entry, p, "price")?;
                i += k;
            }
            Tok::Word(w) if matches!(w.as_str(), "limit" | "lmt" | "lim") => {
                set_kind(&mut d, "limit")?;
                i += 1;
                if let Some((p, k)) = price_after(i) {
                    set(&mut d.entry, p, "price")?;
                    i += k;
                }
            }
            Tok::Word(w) if matches!(w.as_str(), "market" | "mkt") => {
                set_kind(&mut d, "market")?;
                i += 1;
            }
            // `stop order`, `stp`: the entry is a stop.
            Tok::Word(w)
                if (w == "stop"
                    && matches!(toks.get(i + 1), Some(Tok::Word(o)) if o == "order"))
                    || w == "stp" =>
            {
                set_kind(&mut d, "stop")?;
                i += if w == "stp" { 1 } else { 2 };
                if let Some((p, k)) = price_after(i) {
                    set(&mut d.entry, p, "price")?;
                    i += k;
                }
            }
            // `stop 21450` with no entry price yet and no kind: a stop entry.
            Tok::Word(w)
                if w == "stop"
                    && d.entry.is_none()
                    && d.kind.is_none()
                    && price_after(i + 1).is_some() =>
            {
                set_kind(&mut d, "stop")?;
                let (p, k) = price_after(i + 1).unwrap_or_default();
                d.entry = Some(p);
                i += 1 + k;
            }
            // A leg word followed by its value: `sl 20t`, `stop 21515`, `take profit 7710`.
            Tok::Word(_) if leg_at(toks, i).is_some() => {
                let (leg, k) = leg_at(toks, i).unwrap_or((LegWord::Stop, 1));
                i += k;
                // `at` between the word and its value: `stop at 7690`.
                if matches!(toks.get(i), Some(Tok::Word(w)) if w == "at")
                    || toks.get(i) == Some(&Tok::At)
                {
                    i += 1;
                }
                let value = match toks.get(i) {
                    Some(Tok::Num(n)) | Some(Tok::Amount(n)) | Some(Tok::Ref(n)) => n.clone(),
                    _ => {
                        return Err(Halt::Unclear(
                            "a stop or target needs a price or a distance".into(),
                        ));
                    }
                };
                put_leg(&mut d, leg, value)?;
                i += 1;
            }
            // A distance then the legs it is for: `10 point stop and take profit`, `10pt
            // bracket`, `4 pt stop loss and 8 pt target`.
            Tok::Amount(a) => {
                let mut j = i + 1;
                let mut legs = Vec::new();
                while j < toks.len() {
                    if let Some((leg, k)) = leg_at(toks, j) {
                        legs.push(leg);
                        j += k;
                    } else if matches!(&toks[j], Tok::Word(w) if w == "and") {
                        // `and` joins legs only when another leg word follows.
                        if leg_at(toks, j + 1).is_some() {
                            j += 1;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                if legs.is_empty() {
                    return Err(Halt::Unclear(format!(
                        "say what {a} is for: stop, target or bracket"
                    )));
                }
                for leg in legs {
                    put_leg(&mut d, leg, a.clone())?;
                }
                i = j;
            }
            Tok::Word(w) if FILLER.contains(&w.as_str()) || w == "at" => i += 1,
            Tok::Word(w) if is_symbol(w) => {
                set(&mut d.symbol, w.clone(), "product")?;
                i += 1;
            }
            Tok::Word(w) => {
                return Err(Halt::Unclear(format!("unknown word \u{201c}{w}\u{201d}")));
            }
            Tok::At => return Err(Halt::Unclear("@ needs a price".into())),
            // A name after the product with no price yet: the price (`buy 2 MES 2 points
            // below VWAP`).
            Tok::Ref(r) => {
                if d.symbol.is_some() && d.entry.is_none() {
                    d.entry = Some(r.clone());
                    i += 1;
                } else {
                    return Err(Halt::Unclear(format!("what is {r}?")));
                }
            }
        }
    }
    Ok(d)
}

fn set_kind(d: &mut Draft, k: &'static str) -> Result<(), Halt> {
    if d.kind.is_some_and(|x| x != k) {
        return Err(Halt::Refused("two order types: say one".into()));
    }
    d.kind = Some(k);
    Ok(())
}

fn put_leg(d: &mut Draft, leg: LegWord, v: String) -> Result<(), Halt> {
    if matches!(leg, LegWord::Stop | LegWord::Both) {
        set(&mut d.stop, v.clone(), "stop")?;
    }
    if matches!(leg, LegWord::Target | LegWord::Both) {
        set(&mut d.target, v, "target")?;
    }
    Ok(())
}

fn finish(d: Draft) -> Reflex {
    let (Some(side), Some(qty), Some(symbol)) = (d.side, d.qty, d.symbol) else {
        return Reflex::NotOrder;
    };
    let kind = match (d.kind, &d.entry) {
        (Some("market"), Some(_)) => {
            return Reflex::Refused("a market order has no price: say limit or stop".into());
        }
        (Some(k), _) => k,
        (None, Some(_)) => "limit",
        (None, None) => {
            return Reflex::Unclear("say \u{201c}market\u{201d} or give a price".into());
        }
    };
    if kind != "market" && d.entry.is_none() {
        return Reflex::Unclear(format!("a {kind} order needs a price"));
    }
    Reflex::Parsed(ParsedOrderIntent {
        symbol: symbol.to_uppercase(),
        side: side.to_owned(),
        kind: kind.to_owned(),
        qty,
        entry_price: d.entry,
        stop_leg: d.stop,
        target_leg: d.target,
    })
}

// ---- exact resolution -----------------------------------------------------------------------

/// The market an order is checked against (any side may be missing).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Market {
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub last: Option<Price>,
}

/// A protective leg as typed: a distance from the entry or a price.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Leg {
    Ticks(u32),
    At(Price),
}

/// An order resolved onto its product's grid, ready to show and send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub product: Product,
    pub contract: ContractKey,
    pub side: Side,
    pub qty: Qty,
    pub kind: OrderKind,
    /// The price the legs are measured from: the entry's price, or for a market order the
    /// touch it would take (the ask for a buy, the bid for a sell, else the last trade).
    pub anchor: Option<Price>,
    pub stop: Option<Price>,
    pub target: Option<Price>,
    /// Leg distances from the anchor, in ticks (always positive).
    pub stop_ticks: Option<i64>,
    pub target_ticks: Option<i64>,
    /// Shown, never blocking: a limit that fills at once, a stop already through the market,
    /// no live quote.
    pub warnings: Vec<String>,
    /// Where a price named on the chart came from, by its short label (`VWAP`, `HP`,
    /// `VWAP − 2pt`, `upper DD`): the entry's, the stop's and the target's.
    pub entry_ref: Option<String>,
    pub stop_ref: Option<String>,
    pub target_ref: Option<String>,
    /// The quote came from another product's chart on the same grid (`ESZ26`: a micro order
    /// from its mini's chart).
    pub quote_from: Option<String>,
    /// The prices named came from that sibling's chart (`ESZ26`), whether or not the quote did.
    pub refs_from: Option<String>,
}

/// Price text (`7700`, `7,700.25`, `$68.50`) onto the product's tick grid, exactly. Off the
/// grid: names the tick below and above, never rounds.
pub fn parse_price(text: &str, product: &Product) -> Result<Price, String> {
    let t: String = text
        .trim()
        .chars()
        .filter(|c| !matches!(c, '$' | ',' | ' '))
        .collect();
    let (neg, body) = match t.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, t.as_str()),
    };
    if !is_number(body) || body.len() > 24 {
        return Err(format!("\u{201c}{}\u{201d} is not a price", text.trim()));
    }
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    let digits = format!("{int}{frac}");
    let mut m: i128 = digits
        .parse()
        .map_err(|_| "price out of range".to_owned())?;
    if neg {
        m = -m;
    }
    // units = m / 10^k / (num/den) = m·den / (10^k·num); on the grid when a whole tick.
    let scale = product.price.scale;
    let tick = i128::from(product.price.tick);
    let numer = m * i128::from(scale.den());
    let denom = 10i128.pow(frac.len() as u32) * i128::from(scale.num());
    let per_tick = denom * tick;
    if numer % per_tick == 0 {
        let units = numer / denom;
        return i64::try_from(units)
            .map(Price)
            .map_err(|_| "price out of range".to_owned());
    }
    let below = numer.div_euclid(per_tick) * tick;
    let (lo, hi) = (
        Price(i64::try_from(below).map_err(|_| "price out of range".to_owned())?),
        Price(i64::try_from(below + tick).map_err(|_| "price out of range".to_owned())?),
    );
    Err(format!(
        "{} is off the {} tick grid: {} or {}",
        text.trim(),
        product.symbol,
        fmt_price(lo, product),
        fmt_price(hi, product)
    ))
}

/// A leg as typed: `10pt` / `10 points` / `40t` / `40 ticks` (a distance) or a price.
pub fn parse_leg(text: &str, product: &Product) -> Result<Leg, String> {
    let t = text.trim().to_lowercase();
    let split = t.find(|c: char| !c.is_ascii_digit() && c != '.');
    if let Some((n, u)) = split.map(|at| t.split_at(at))
        && let Some(units) = unit_of(u.trim())
        && !n.is_empty()
    {
        return parse_amount(n, product, units)
            .map(Leg::Ticks)
            .map_err(|e| format!("{}: {}", text.trim(), e.message(units)));
    }
    parse_price(&t, product).map(Leg::At)
}

/// `p` as exact decimal text (`7690`, `112.5`, `0.0078125`), whatever the display style (a
/// 32nds product's `112'16` isn't decimal): [`parse_price`] reads it back to the same price.
pub fn exact_decimal(p: Price, product: &Product) -> String {
    let (num, den) = (
        i128::from(product.price.scale.num()),
        i128::from(product.price.scale.den()),
    );
    let v = i128::from(p.0) * num;
    let mut s = String::new();
    if v < 0 {
        s.push('-');
    }
    let v = v.abs();
    let _ = write!(s, "{}", v / den);
    let mut rem = v % den;
    if rem != 0 {
        s.push('.');
        // A scale's denominator is 2^a·10^b: the digits end.
        for _ in 0..40 {
            if rem == 0 {
                break;
            }
            rem *= 10;
            let _ = write!(s, "{}", rem / den);
            rem %= den;
        }
    }
    s
}

pub fn fmt_price(p: Price, product: &Product) -> String {
    product.price.format::<32>(p).as_str().to_owned()
}

/// Whether `text` is a plain number (a price as typed), not a name.
fn is_literal(text: &str) -> bool {
    let t: String = text
        .trim()
        .chars()
        .filter(|c| !matches!(c, '$' | ',' | ' '))
        .collect();
    let body = t.strip_prefix(['-', '+']).unwrap_or(&t);
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// Whether `text` is a distance (`10pt`, `40 ticks`).
fn is_amount(text: &str) -> bool {
    let t = text.trim().to_lowercase();
    let split = t.find(|c: char| !c.is_ascii_digit() && c != '.');
    split
        .map(|at| t.split_at(at))
        .is_some_and(|(n, u)| !n.is_empty() && is_number(n) && unit_of(u.trim()).is_some())
}

/// A price named on the chart, with an optional offset (`vwap`, `overnight low - 4t`,
/// `VWAP minus 2 points`, `2 points below VWAP`): its exact price and the short label that says
/// where it came from (`VWAP − 2pt`). The name not on the chart: refused, never guessed.
pub fn resolve_ref(
    text: &str,
    product: &Product,
    refs: &ChartRefs,
) -> Result<(Price, String), String> {
    let lower = text.trim().to_lowercase().replace('\u{2212}', "-");
    let words: Vec<&str> = lower.split_whitespace().collect();
    // The offset: at the end (`… - 4t`, `… minus 2 points`) or the start (`2 points below …`).
    let mut base: &[&str] = &words;
    let mut offset: Option<(char, String)> = None;
    for k in (1..words.len()).rev() {
        if let Some((s, a, used)) = offset_after(&words, k)
            && k + used == words.len()
        {
            base = &words[..k];
            offset = Some((s, a));
            break;
        }
    }
    if offset.is_none() {
        let lead = match words.as_slice() {
            [n, u, d, rest @ ..] if is_number(n) && unit_of(u).is_some() => {
                direction(d).map(|s| (s, amount_text(n, unit_of(u).unwrap_or_default()), rest))
            }
            [a, d, rest @ ..] if is_amount(a) => direction(d).map(|s| (s, (*a).to_owned(), rest)),
            _ => None,
        };
        if let Some((s, a, rest)) = lead {
            base = rest;
            offset = Some((s, a));
        }
    }
    let phrase = base.join(" ");
    if phrase.is_empty() {
        return Err(format!("\u{201c}{}\u{201d} names no price", text.trim()));
    }
    let named = match refs.find(&phrase) {
        Found::Price(n) => n,
        Found::Refused(why) => return Err(why),
        Found::None => {
            let vocab = Vocab::new(Some(refs));
            let n = crate::chart_refs::normalize(&phrase, vocab.terms());
            return Err(match vocab.label_of(&n) {
                Some(label) => format!("{label} isn't on the chart"),
                None => format!(
                    "\u{201c}{}\u{201d} is neither a price nor a level on the chart",
                    phrase
                ),
            });
        }
    };
    let Some((sign, amount)) = offset else {
        return Ok((named.price, named.label));
    };
    let Leg::Ticks(n) = parse_leg(&amount, product)? else {
        return Err(format!("{amount}: give the offset in points or ticks"));
    };
    let away = if sign == '+' { 1i128 } else { -1 };
    let p = i128::from(named.price.0) + away * i128::from(n) * i128::from(product.price.tick);
    let price = i64::try_from(p)
        .ok()
        .filter(|p| *p > 0)
        .map(Price)
        .ok_or_else(|| "the price must be above zero".to_owned())?;
    Ok((
        price,
        format!(
            "{} {} {amount}",
            named.label,
            if sign == '+' { '+' } else { '\u{2212}' }
        ),
    ))
}

/// Resolve `intent` on `product`'s `contract` against `market` (no chart: a name is refused).
pub fn resolve(
    intent: &ParsedOrderIntent,
    product: &Product,
    contract: ContractKey,
    market: Market,
) -> Result<Ticket, String> {
    resolve_with(
        intent,
        product,
        contract,
        market,
        &ChartRefs::new(product.clone()),
    )
}

/// [`resolve`], prices named on the chart (`VWAP`, `upper DD - 2pt`) read from `refs`.
pub fn resolve_with(
    intent: &ParsedOrderIntent,
    product: &Product,
    contract: ContractKey,
    market: Market,
    refs: &ChartRefs,
) -> Result<Ticket, String> {
    let side = match intent.side.trim().to_lowercase().as_str() {
        "buy" | "long" => Side::Buy,
        "sell" | "short" => Side::Sell,
        other => return Err(format!("side \u{201c}{other}\u{201d}: buy or sell")),
    };
    let qty = product.qty.parse_decimal(intent.qty.trim()).map_err(|_| {
        format!(
            "size \u{201c}{}\u{201d} is not a whole size",
            intent.qty.trim()
        )
    })?;
    if qty.0 <= 0 {
        return Err("size must be at least 1".into());
    }
    let mut entry_ref = None;
    let entry = intent
        .entry_price
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| {
            if is_literal(s) {
                parse_price(s, product)
            } else {
                resolve_ref(s, product, refs).map(|(p, l)| {
                    entry_ref = Some(l);
                    p
                })
            }
        })
        .transpose()?;
    // Refused as soon as it is read: no arithmetic below ever sees a price at or under zero.
    if entry.is_some_and(|p| p.0 <= 0) {
        return Err("the price must be above zero".into());
    }
    let kind = match (intent.kind.trim().to_lowercase().as_str(), entry) {
        ("market" | "mkt", None) => OrderKind::Market,
        ("market" | "mkt", Some(_)) => return Err("a market order has no price".into()),
        ("limit" | "lmt", Some(price)) => OrderKind::Limit { price },
        ("stop" | "stp", Some(trigger)) => OrderKind::Stop { trigger },
        ("limit" | "lmt" | "stop" | "stp", None) => {
            return Err(format!("a {} order needs a price", intent.kind.trim()));
        }
        (other, _) => {
            return Err(format!(
                "order type \u{201c}{other}\u{201d}: market, limit or stop"
            ));
        }
    };
    let leg = |s: &Option<String>, named: &mut Option<String>| {
        s.as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                if is_literal(s) || is_amount(s) {
                    parse_leg(s, product)
                } else {
                    resolve_ref(s, product, refs).map(|(p, l)| {
                        *named = Some(l);
                        Leg::At(p)
                    })
                }
            })
            .transpose()
            .and_then(|l| match l {
                Some(Leg::At(p)) if p.0 <= 0 => Err("a leg's price must be above zero".to_owned()),
                l => Ok(l),
            })
    };
    let (mut stop_ref, mut target_ref) = (None, None);
    let (stop_leg, target_leg) = (
        leg(&intent.stop_leg, &mut stop_ref)?,
        leg(&intent.target_leg, &mut target_ref)?,
    );
    let touch = match side {
        Side::Buy => market.ask.or(market.last),
        Side::Sell => market.bid.or(market.last),
    };
    let anchor = entry.or(touch);
    let mut warnings = Vec::new();
    let tick = product.price.tick;
    let s = side.sign();
    // In i128: an anchor near `i64::MAX` plus a huge distance is refused, never overflows.
    let place = |l: Leg, away: i64| -> Result<Price, String> {
        match l {
            Leg::At(p) => Ok(p),
            Leg::Ticks(n) => {
                let a = anchor.ok_or_else(|| {
                    "no live quote to measure the legs from: give them as prices".to_owned()
                })?;
                let p = i128::from(a.0) + i128::from(away) * i128::from(n) * i128::from(tick);
                i64::try_from(p)
                    .ok()
                    .filter(|p| *p > 0)
                    .map(Price)
                    .ok_or_else(|| "a leg's price must be above zero".to_owned())
            }
        }
    };
    let stop = stop_leg.map(|l| place(l, -s)).transpose()?;
    let target = target_leg.map(|l| place(l, s)).transpose()?;
    if anchor.is_none() && (stop.is_some() || target.is_some()) {
        return Err(
            "no live quote to check the stop and target against: open the product's chart or DOM"
                .into(),
        );
    }
    // A price leg more than half the entry away is most likely a distance typed without its
    // unit (`stop 10` meaning 10 points): refused, never placed at 10.00. Half, not less: a
    // natural gas or crypto swing stop (NG 2.50 stop 2.80, BTC 90000 stop 80000) is a price.
    for (leg, p) in [(stop_leg, stop), (target_leg, target)] {
        if let (Some(Leg::At(_)), Some(p), Some(a)) = (leg, p, anchor)
            && (i128::from(p.0) - i128::from(a.0)).abs() * 2 > i128::from(a.0).abs()
        {
            return Err(format!(
                "{} is far from {}: for a distance give its unit (10pt, 40t)",
                fmt_price(p, product),
                fmt_price(a, product)
            ));
        }
    }
    let ticks_from = |p: Price| {
        anchor.and_then(|a| {
            i64::try_from((i128::from(p.0) - i128::from(a.0)).abs() / i128::from(tick)).ok()
        })
    };
    if let Some(a) = anchor {
        let what = if entry.is_some() { "entry" } else { "market" };
        if let Some(p) = stop {
            let ok = if side == Side::Buy { p < a } else { p > a };
            if !ok {
                return Err(format!(
                    "the stop {} must be {} the {what} {} for a {}",
                    fmt_price(p, product),
                    if side == Side::Buy { "below" } else { "above" },
                    fmt_price(a, product),
                    if side == Side::Buy { "buy" } else { "sell" },
                ));
            }
        }
        if let Some(p) = target {
            let ok = if side == Side::Buy { p > a } else { p < a };
            if !ok {
                return Err(format!(
                    "the target {} must be {} the {what} {} for a {}",
                    fmt_price(p, product),
                    if side == Side::Buy { "above" } else { "below" },
                    fmt_price(a, product),
                    if side == Side::Buy { "buy" } else { "sell" },
                ));
            }
        }
    }
    if stop.is_some_and(|p| p.0 <= 0) || target.is_some_and(|p| p.0 <= 0) {
        return Err("a leg's price must be above zero".into());
    }
    if market.bid.is_none() && market.ask.is_none() && market.last.is_none() {
        warnings.push("No live quote".to_owned());
    }
    match kind {
        OrderKind::Limit { price } => {
            let o = crate::chart_trade::MenuOrder {
                side,
                stop: false,
                price,
            };
            if crate::chart_trade::crosses(&o, market.bid, market.ask, market.last) {
                warnings.push(
                    if side == Side::Buy {
                        "Marketable limit (crosses ask \u{2014} fills immediately)"
                    } else {
                        "Marketable limit (crosses bid \u{2014} fills immediately)"
                    }
                    .to_owned(),
                );
            }
        }
        OrderKind::Stop { trigger } => {
            let o = crate::chart_trade::MenuOrder {
                side,
                stop: true,
                price: trigger,
            };
            if crate::chart_trade::crosses(&o, market.bid, market.ask, market.last) {
                warnings.push("Stop is through the market (triggers immediately)".to_owned());
            }
        }
        _ => {}
    }
    Ok(Ticket {
        product: product.clone(),
        contract,
        side,
        qty,
        kind,
        anchor,
        stop,
        target,
        stop_ticks: stop.and_then(ticks_from),
        target_ticks: target.and_then(ticks_from),
        warnings,
        entry_ref,
        stop_ref,
        target_ref,
        quote_from: None,
        refs_from: None,
    })
}

impl Ticket {
    pub fn has_legs(&self) -> bool {
        self.stop.is_some() || self.target.is_some()
    }

    /// The command that sends it on `account`: `PlaceBracket` with legs, else `PlaceOrder`.
    pub fn command(&self, account: lines_trading::AccountId) -> lines_trading::Command {
        let entry = lines_trading::OrderSpec {
            account,
            contract: self.contract,
            side: self.side,
            qty: self.qty,
            kind: self.kind,
        };
        if self.has_legs() {
            lines_trading::Command::PlaceBracket(lines_trading::BracketSpec {
                entry,
                take_profit: self.target,
                stop_loss: self.stop,
            })
        } else {
            lines_trading::Command::PlaceOrder(entry)
        }
    }

    /// Money a leg makes (positive) or loses at `at` for the whole size; `None` without an
    /// anchor or an exact money per unit.
    pub fn leg_money(&self, at: Price) -> Option<Money> {
        let a = self.anchor?;
        let mpu = crate::chart_trade::money_per_unit(&self.product)?;
        let units = at.0.checked_sub(a.0)?.checked_mul(self.side.sign())?;
        i128::from(units)
            .checked_mul(i128::from(self.qty.0))?
            .checked_mul(mpu)
            .map(Money)
    }

    /// `▲ BUY 10 MES limit 7700.00` (the glyph and the word both carry the side).
    pub fn headline(&self) -> String {
        let mut s = String::new();
        let _ = write!(
            s,
            "{} {} ",
            if self.side == Side::Buy {
                "\u{25b2}"
            } else {
                "\u{25bc}"
            },
            if self.side == Side::Buy {
                "BUY"
            } else {
                "SELL"
            },
        );
        let _ = self.product.qty.write(self.qty, &mut s);
        let _ = write!(s, " {} ", self.product.symbol);
        match self.kind {
            OrderKind::Market => s.push_str("market"),
            OrderKind::Limit { price } => {
                let _ = write!(s, "limit {}", fmt_price(price, &self.product));
            }
            OrderKind::Stop { trigger } => {
                let _ = write!(s, "stop {}", fmt_price(trigger, &self.product));
            }
            OrderKind::StopLimit { trigger, limit } => {
                let _ = write!(
                    s,
                    "stop {} limit {}",
                    fmt_price(trigger, &self.product),
                    fmt_price(limit, &self.product)
                );
            }
        }
        s
    }
}

/// One line of a leg: `TP 7710.00   40 t  +$500.00` as `mode` shows P&L (ticks only, money
/// only or both). With P&L off only the leg's price shows: no money or tick count anywhere.
pub fn leg_line(t: &Ticket, at: Price, ticks: Option<i64>, mode: crate::pnl::PnlDisplay) -> String {
    let mut s = fmt_price(at, &t.product);
    match (ticks, t.leg_money(at)) {
        (ticks, Some(money)) if mode.shown() => {
            s.push_str("   ");
            let _ = crate::pnl::write_pnl(
                &mut s,
                mode,
                ticks.map(|n| n as f64 * money.0.signum() as f64),
                money,
            );
        }
        // No exact money per unit: the distance shows only where ticks do (never with P&L
        // off, never as a stand-in for currency).
        (Some(n), _) if mode.ticks() => {
            let _ = write!(s, "   {n} t");
        }
        _ => {}
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_core::Month;
    use lines_feed::catalog;

    fn mes() -> Product {
        catalog::by_symbol("MES").unwrap()
    }

    fn c(p: &Product) -> ContractKey {
        ContractKey::monthly(p.id, 2026, Month::new(12).unwrap())
    }

    fn parsed(text: &str) -> ParsedOrderIntent {
        match parse(text) {
            Reflex::Parsed(p) => p,
            other => panic!("{text:?}: {other:?}"),
        }
    }

    fn px(p: &Product, s: &str) -> Price {
        parse_price(s, p).unwrap()
    }

    fn q(bid: &str, ask: &str) -> Market {
        let p = mes();
        Market {
            bid: Some(px(&p, bid)),
            ask: Some(px(&p, ask)),
            last: Some(px(&p, bid)),
        }
    }

    #[test]
    fn natural_sentences_parse() {
        let p =
            parsed("Set a limit order to buy 10 MES at $7700 with a 10 point stop and take profit");
        assert_eq!(
            p,
            ParsedOrderIntent {
                symbol: "MES".into(),
                side: "buy".into(),
                kind: "limit".into(),
                qty: "10".into(),
                entry_price: Some("7700".into()),
                stop_leg: Some("10pt".into()),
                target_leg: Some("10pt".into()),
            }
        );
        let p = parsed(
            "Place a stop order to sell 2 ES at 6010.25 with a 4 pt stop loss and 8 pt target",
        );
        assert_eq!((p.kind.as_str(), p.side.as_str()), ("stop", "sell"));
        assert_eq!(p.entry_price.as_deref(), Some("6010.25"));
        assert_eq!(p.stop_leg.as_deref(), Some("4pt"));
        assert_eq!(p.target_leg.as_deref(), Some("8pt"));

        let p = parsed("Buy 5 MNQ market with a 20 tick stop and 40 tick take profit");
        assert_eq!(p.kind, "market");
        assert_eq!(p.entry_price, None);
        assert_eq!(
            (p.stop_leg.as_deref(), p.target_leg.as_deref()),
            (Some("20t"), Some("40t"))
        );

        let p = parsed("Sell 1 NQ at 21500 stop 21515 target 21470");
        assert_eq!(p.kind, "limit");
        assert_eq!(p.entry_price.as_deref(), Some("21500"));
        assert_eq!(
            (p.stop_leg.as_deref(), p.target_leg.as_deref()),
            (Some("21515"), Some("21470"))
        );

        let p = parsed("Buy 10 MES @ 7,700 10pt bracket");
        assert_eq!(p.entry_price.as_deref(), Some("7700"));
        assert_eq!(
            (p.stop_leg.as_deref(), p.target_leg.as_deref()),
            (Some("10pt"), Some("10pt"))
        );

        let p = parsed("Short 3 CL limit 68.50 sl 20t tp 40t");
        assert_eq!(
            (p.side.as_str(), p.symbol.as_str(), p.qty.as_str()),
            ("sell", "CL", "3")
        );
        assert_eq!(p.entry_price.as_deref(), Some("68.50"));
        assert_eq!(
            (p.stop_leg.as_deref(), p.target_leg.as_deref()),
            (Some("20t"), Some("40t"))
        );
    }

    #[test]
    fn single_leg_orders_parse() {
        let p = parsed("Buy 2 MES limit at 7700");
        assert_eq!(
            (p.kind.as_str(), p.entry_price.as_deref()),
            ("limit", Some("7700"))
        );
        assert_eq!((p.stop_leg.clone(), p.target_leg.clone()), (None, None));
        let p = parsed("Sell 1 ES market");
        assert_eq!((p.kind.as_str(), p.entry_price.clone()), ("market", None));
        let p = parsed("Buy 3 MNQ stop 21450");
        assert_eq!(
            (p.kind.as_str(), p.entry_price.as_deref()),
            ("stop", Some("21450"))
        );
        assert_eq!(p.stop_leg, None);
    }

    #[test]
    fn negated_conditional_and_multiple_orders_are_refused() {
        for text in [
            "buy 10 MES at 7700 and then sell 10 MES at 7710",
            "don't buy 10 MES at 7700",
            "do not buy 10 MES at 7700",
            "if ES breaks 6000 buy 10 MES at 7700",
            "buy 10 MES at 7700 unless it drops",
            "buy 10 MES at 7700?",
            "buy or sell 10 MES at 7700",
            "cancel buy 10 MES at 7700",
            "buy 10 MES at 7700 sell 2 ES at 6000",
        ] {
            assert!(
                matches!(parse(text), Reflex::Refused(_)),
                "{text:?}: {:?}",
                parse(text)
            );
        }
    }

    #[test]
    fn command_searches_and_unknown_words_never_become_orders() {
        for text in ["buy market", "sell", "flatten", "open chart", "buy 2", "es"] {
            assert_eq!(parse(text), Reflex::NotOrder, "{text:?}");
        }
        assert!(matches!(
            parse("buy 10 MES at 7700 quickly"),
            Reflex::Unclear(_)
        ));
        assert!(
            matches!(parse("buy 10 MES"), Reflex::Unclear(_)),
            "no kind, no price"
        );
        assert!(matches!(
            parse("buy 10 MES at 7700 10pt"),
            Reflex::Unclear(_)
        ));
    }

    #[test]
    fn a_points_bracket_resolves_exactly_both_ways() {
        let p = mes();
        let buy =
            parsed("Set a limit order to buy 10 MES at $7700 with a 10 point stop and take profit");
        let t = resolve(&buy, &p, c(&p), q("7701.00", "7701.25")).unwrap();
        assert_eq!(
            t.kind,
            OrderKind::Limit {
                price: px(&p, "7700")
            }
        );
        assert_eq!(t.stop, Some(px(&p, "7690.00")));
        assert_eq!(t.target, Some(px(&p, "7710.00")));
        assert_eq!((t.stop_ticks, t.target_ticks), (Some(40), Some(40)));
        // 10 points × $5 × 10 contracts = $500 either way.
        assert_eq!(t.leg_money(px(&p, "7690")), Some(Money::whole(-500)));
        assert_eq!(t.leg_money(px(&p, "7710")), Some(Money::whole(500)));
        assert!(t.warnings.is_empty(), "{:?}", t.warnings);

        let sell = ParsedOrderIntent {
            side: "sell".into(),
            ..buy
        };
        let t = resolve(&sell, &p, c(&p), q("7699.00", "7699.25")).unwrap();
        assert_eq!(t.stop, Some(px(&p, "7710.00")));
        assert_eq!(t.target, Some(px(&p, "7690.00")));
    }

    #[test]
    fn off_grid_prices_name_both_ticks_and_never_round() {
        let p = mes();
        let e = parse_price("7700.10", &p).unwrap_err();
        assert!(e.contains("7700.00 or 7700.25"), "{e}");
        let e = parse_leg("2.1pt", &p).unwrap_err();
        assert!(e.contains("nearest"), "{e}");
        let i = ParsedOrderIntent {
            entry_price: Some("7700.10".into()),
            ..parsed("buy 1 MES at 7700")
        };
        assert!(resolve(&i, &p, c(&p), Market::default()).is_err());
    }

    #[test]
    fn quote_less_market_legs_and_unitless_far_legs_are_refused() {
        let p = mes();
        let e = resolve(
            &parsed("buy 1 MES market stop 7710 target 7690"),
            &p,
            c(&p),
            Market::default(),
        )
        .unwrap_err();
        assert!(e.contains("no live quote"), "{e}");
        let e = resolve(
            &parsed("buy 10 MES at 7700 stop 10"),
            &p,
            c(&p),
            Market::default(),
        )
        .unwrap_err();
        assert!(e.contains("give its unit"), "{e}");
        for text in [
            "buy 10 MES at 7700 once NQ hits 21000",
            "don\u{2019}t buy 10 MES at 7700",
            "buy 10 MES at 7700 until 3pm",
            "I shouldn't buy 2 MES at 7700 stop 10pt",
            "doesnt matter buy 2 MES at 7700",
        ] {
            assert!(matches!(parse(text), Reflex::Refused(_)), "{text}");
            assert!(refusal(text).is_some(), "{text}");
        }
        assert!(mentions_side("long 3 cl at the open"));
        assert!(!mentions_side("open chart"));
    }

    #[test]
    fn inverted_legs_are_refused() {
        let p = mes();
        let i = parsed("buy 1 MES at 7700 stop 7710 target 7720");
        let e = resolve(&i, &p, c(&p), Market::default()).unwrap_err();
        assert!(e.contains("below"), "{e}");
        let i = parsed("sell 1 MES at 7700 stop 7710 target 7720");
        let e = resolve(&i, &p, c(&p), Market::default()).unwrap_err();
        assert!(e.contains("target"), "{e}");
    }

    #[test]
    fn marketable_limits_and_stops_through_the_market_warn() {
        let p = mes();
        let t = resolve(
            &parsed("buy 1 MES at 7705"),
            &p,
            c(&p),
            q("7700", "7700.25"),
        )
        .unwrap();
        assert!(
            t.warnings.iter().any(|w| w.contains("crosses ask")),
            "{:?}",
            t.warnings
        );
        let t = resolve(
            &parsed("sell 1 MES at 7690"),
            &p,
            c(&p),
            q("7700", "7700.25"),
        )
        .unwrap();
        assert!(
            t.warnings.iter().any(|w| w.contains("crosses bid")),
            "{:?}",
            t.warnings
        );
        let t = resolve(
            &parsed("buy 1 MES stop 7690"),
            &p,
            c(&p),
            q("7700", "7700.25"),
        )
        .unwrap();
        assert!(
            t.warnings.iter().any(|w| w.contains("triggers")),
            "{:?}",
            t.warnings
        );
    }

    #[test]
    fn market_brackets_measure_from_the_touch() {
        let p = catalog::by_symbol("MNQ").unwrap();
        let m = Market {
            bid: Some(px(&p, "21500")),
            ask: Some(px(&p, "21500.25")),
            last: None,
        };
        let t = resolve(
            &parsed("Buy 5 MNQ market with a 20 tick stop and 40 tick take profit"),
            &p,
            c(&p),
            m,
        )
        .unwrap();
        assert_eq!(t.anchor, Some(px(&p, "21500.25")));
        assert_eq!(t.stop, Some(px(&p, "21495.25")));
        assert_eq!(t.target, Some(px(&p, "21510.25")));
        // No quote: offsets can't be placed.
        assert!(
            resolve(
                &parsed("Buy 5 MNQ market with a 20 tick stop and 40 tick take profit"),
                &p,
                c(&p),
                Market::default()
            )
            .is_err()
        );
    }

    #[test]
    fn a_bracket_becomes_one_place_bracket() {
        let p = mes();
        let t = resolve(
            &parsed("buy 10 MES at 7700 10pt bracket"),
            &p,
            c(&p),
            Market::default(),
        )
        .unwrap();
        match t.command(lines_trading::AccountId::new("paper")) {
            lines_trading::Command::PlaceBracket(b) => {
                assert_eq!(b.entry.qty, Qty(10));
                assert_eq!(b.stop_loss, Some(px(&p, "7690")));
                assert_eq!(b.take_profit, Some(px(&p, "7710")));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn exact_decimals_read_back_to_the_same_price() {
        for sym in ["MES", "ZN", "CL", "6E"] {
            let Some(p) = catalog::by_symbol(sym) else {
                continue;
            };
            for k in [1_i64, 7, 123, 4567] {
                let price = Price(p.price.tick * k);
                let text = exact_decimal(price, &p);
                assert_eq!(parse_price(&text, &p), Ok(price), "{sym} {text}");
            }
        }
    }

    #[test]
    fn leg_lines_follow_the_pnl_display() {
        use crate::pnl::PnlDisplay;
        let p = mes();
        let t = resolve(
            &parsed("buy 10 MES at 7700 10pt bracket"),
            &p,
            c(&p),
            Market::default(),
        )
        .unwrap();
        let (tp, sl) = (t.target.unwrap(), t.stop.unwrap());
        // Off: the leg's price alone, no money and no tick count.
        assert_eq!(leg_line(&t, tp, t.target_ticks, PnlDisplay::Off), "7710.00");
        assert_eq!(leg_line(&t, sl, t.stop_ticks, PnlDisplay::Off), "7690.00");
        let ticks = leg_line(&t, tp, t.target_ticks, PnlDisplay::Ticks);
        assert!(ticks.contains("40") && !ticks.contains('$'), "{ticks}");
        let money = leg_line(&t, tp, t.target_ticks, PnlDisplay::Currency);
        assert!(
            money.contains("$500.00") && !money.contains(" t"),
            "{money}"
        );
        let both = leg_line(&t, sl, t.stop_ticks, PnlDisplay::Both);
        assert!(both.contains("40") && both.contains("$500.00"), "{both}");

        // No exact money per unit: ticks only where ticks show, never as currency's stand-in.
        let no_money = Ticket {
            // A point value no exact money unit divides.
            product: Product {
                point_value: lines_core::Ratio { num: 1, den: 7 },
                ..p.clone()
            },
            ..t.clone()
        };
        assert_eq!(no_money.leg_money(tp), None);
        {
            assert_eq!(
                leg_line(&no_money, tp, t.target_ticks, PnlDisplay::Currency),
                "7710.00"
            );
            assert_eq!(
                leg_line(&no_money, tp, t.target_ticks, PnlDisplay::Off),
                "7710.00"
            );
            assert_eq!(
                leg_line(&no_money, tp, t.target_ticks, PnlDisplay::Ticks),
                "7710.00   40 t"
            );
        }
    }

    #[test]
    fn extreme_and_negative_prices_are_refused_without_overflow() {
        let p = mes();
        let with = |entry: &str, stop: Option<&str>, target: Option<&str>| ParsedOrderIntent {
            symbol: "MES".into(),
            side: "buy".into(),
            kind: "limit".into(),
            qty: "1".into(),
            entry_price: Some(entry.into()),
            stop_leg: stop.map(Into::into),
            target_leg: target.map(Into::into),
        };
        let quoted = q("7700", "7700.25");
        for entry in [
            "-90000000000000000",
            "-7700",
            "0",
            &i64::MIN.to_string(),
            "90000000000000000",
            &i64::MAX.to_string(),
            "99999999999999999999999",
        ] {
            for (stop, target) in [
                (Some("10pt"), Some("10pt")),
                (Some("4294967295t"), Some("4294967295t")),
                (Some("-90000000000000000"), None),
                (None, Some("90000000000000000")),
                (None, None),
            ] {
                // Refused or resolved, never a panic.
                let _ = resolve(&with(entry, stop, target), &p, c(&p), quoted);
            }
            if entry.starts_with('-') || entry == "0" {
                assert!(
                    resolve(&with(entry, None, None), &p, c(&p), quoted).is_err(),
                    "{entry}"
                );
            }
        }
        // A huge distance: refused as read, never placed.
        assert!(resolve(&with("7700", Some("4294967295t"), None), &p, c(&p), quoted).is_err());
        // The largest distance from a sane entry: the stop would go below zero.
        let e = resolve(&with("7700", Some("100000t"), None), &p, c(&p), quoted).unwrap_err();
        assert!(e.contains("above zero"), "{e}");
        // The top tick of the grid plus the largest distance: past `i64::MAX`, refused.
        let top = exact_decimal(Price(i64::MAX - i64::MAX % p.price.tick), &p);
        let e = resolve(&with(&top, None, Some("100000t")), &p, c(&p), quoted).unwrap_err();
        assert!(e.contains("above zero") || e.contains("range"), "{e}");
        // A negative leg price is refused as read.
        let e = resolve(&with("7700", Some("-7690"), None), &p, c(&p), quoted).unwrap_err();
        assert!(e.contains("above zero"), "{e}");
        // Money at the edges: `None`, never an overflow.
        let t = Ticket {
            anchor: Some(Price(i64::MIN)),
            qty: Qty(i64::MAX),
            ..resolve(&with("7700", None, None), &p, c(&p), quoted).unwrap()
        };
        assert_eq!(t.leg_money(Price(i64::MAX)), None);
        assert_eq!(t.leg_money(Price(1)), None);
    }

    #[test]
    fn swing_stops_are_prices_and_unitless_distances_are_refused() {
        // Within half the entry: a price, whatever the product.
        if let Some(ng) = catalog::by_symbol("NG") {
            let t = resolve(
                &parsed("buy 1 NG at 2.50 stop 2.20 target 2.80"),
                &ng,
                c(&ng),
                Market::default(),
            );
            assert!(t.is_ok(), "{t:?}");
        }
        let btc = catalog::by_symbol("BTC/USD").unwrap();
        let t = resolve(
            &parsed("buy 1 BTC/USD at 90000 stop 80000"),
            &btc,
            c(&btc),
            Market::default(),
        );
        assert!(t.is_ok(), "{t:?}");
        let p = mes();
        let e = resolve(
            &parsed("buy 10 MES at 7700 stop 10"),
            &p,
            c(&p),
            Market::default(),
        )
        .unwrap_err();
        assert!(e.contains("give its unit"), "{e}");
    }

    /// Review round 1, PR 300: the check before the local model read the words without the
    /// chart's names, so a drawing named with a refusal word kept an unclear sentence from
    /// the model. With the chart's names, a name is a name; the words alone still refuse.
    #[test]
    fn the_refusal_before_the_model_reads_the_charts_names() {
        use crate::chart_refs::{PriceRef, RefValue};
        let mut refs = crate::chart_refs::tests::desk();
        let mut d = PriceRef::new(
            "Not filled gap",
            "Drawings",
            RefValue::Line(lines_core::Price(697_500)),
            std::iter::empty(),
        );
        d.external = true;
        refs.push(d);
        let text = "buy MES at not filled gap";
        assert!(refusal(text).is_some(), "without the chart: a negation");
        assert_eq!(refusal_on(text, &refs), None, "with it: a name");
        assert!(refusal_on("don't buy MES at VWAP", &refs).is_some());
    }

    #[test]
    fn negative_numbers_are_refused_and_symbols_keep_their_punctuation() {
        for text in [
            "buy -10 MES at 7700",
            "buy 10 MES at -7700",
            "buy -10 MES",
            "sell 2 MES at 7710 stop -5pt",
        ] {
            assert!(
                matches!(parse(text), Reflex::Refused(_)),
                "{text}: {:?}",
                parse(text)
            );
            assert!(refusal(text).is_some(), "{text}");
        }
        // A dash between words still separates them.
        let p = parsed("buy 1 MES at 7700 stop-loss 7690");
        assert_eq!(p.stop_leg.as_deref(), Some("7690"));
        for (text, sym) in [
            ("buy 1 BTC/USD at 90000", "BTC/USD"),
            ("buy 1 BTC-PERP.KR at 90000.", "BTC-PERP.KR"),
            ("sell 2 btc/usd.kr limit 91000", "BTC/USD.KR"),
        ] {
            if catalog::by_symbol(sym).is_none() {
                continue;
            }
            let p = parsed(text);
            assert_eq!(p.symbol, sym, "{text}");
            assert_eq!(p.qty, if text.starts_with("sell") { "2" } else { "1" });
        }
    }

    /// An order on the desk chart (`chart_refs::tests::desk`): parsed with its names and
    /// resolved on it, the market at 6950.00 / 6950.25.
    fn on_desk(text: &str) -> Result<Ticket, String> {
        let refs = crate::chart_refs::tests::desk();
        let p = mes();
        match parse_on(text, &refs) {
            Reflex::Parsed(i) => resolve_with(&i, &p, c(&p), q("6950.00", "6950.25"), &refs),
            other => Err(format!("{other:?}")),
        }
    }

    fn legs(t: &Ticket) -> (Option<Price>, Option<Price>, Option<Price>) {
        let entry = match t.kind {
            OrderKind::Limit { price } | OrderKind::Stop { trigger: price } => Some(price),
            _ => None,
        };
        (entry, t.stop, t.target)
    }

    #[test]
    fn chart_names_price_the_entry_and_the_legs() {
        let p = mes();
        let x = |s: &str| Some(px(&p, s));
        for text in [
            "Buy 2 MES at VWAP with a 10 point stop and take profit",
            "Buy 2 MES at volume weighted average price with a 10 point bracket",
            "buy 2 mes @ the vwap 10pt bracket",
        ] {
            let t = on_desk(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(
                legs(&t),
                (x("6948.50"), x("6938.50"), x("6958.50")),
                "{text}"
            );
            assert_eq!(t.entry_ref.as_deref(), Some("ETH VWAP"), "{text}");
            assert_eq!(t.stop_ref, None);
        }
        let t = on_desk("Buy 2 MES at weekly hedge pressure stop 5pt target vwap").unwrap();
        assert_eq!(legs(&t), (x("6935"), x("6930"), x("6948.50")));
        assert_eq!(
            (t.entry_ref.as_deref(), t.target_ref.as_deref()),
            (Some("HP"), Some("ETH VWAP"))
        );
        let t = on_desk("Sell 2 MES at upper DD band stop 5pt target VWAP").unwrap();
        assert_eq!(legs(&t), (x("7007.25"), x("7012.25"), x("6948.50")));
        assert_eq!(t.entry_ref.as_deref(), Some("upper DD"));
        for text in [
            "Buy 2 MES at minus half risk interval stop at minus 1 risk interval target at plus 0.5 risk interval",
            "Buy 2 MES at -0.5 RI stop at -1 RI target at +0.5 RI",
            "buy 2 MES at \u{2212}0.5 RI stop \u{2212}1 RI target +0.5 RI",
        ] {
            let t = on_desk(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(legs(&t), (x("6930"), x("6915"), x("6960")), "{text}");
            assert_eq!(t.target_ref.as_deref(), Some("+0.5 RI"), "{text}");
        }
        let t = on_desk(
            "Buy 2 MES at prior day low stop 4 ticks below overnight low target point of control",
        )
        .unwrap();
        assert_eq!(legs(&t), (x("6920"), x("6917"), x("6950")));
        assert_eq!(t.stop_ref.as_deref(), Some("ONL \u{2212} 4t"));
        assert_eq!(t.target_ref.as_deref(), Some("POC"));
        let t =
            on_desk("Buy 5 MES at 20 exponential moving average stop 8pt target value area high")
                .unwrap();
        assert_eq!(legs(&t), (x("6940"), x("6932"), x("6975")));
        assert_eq!(t.entry_ref.as_deref(), Some("EMA 20"));
        // The same words on ES parse alike (resolved on ES's own chart).
        assert!(matches!(
            parse_on("Buy 5 ES at 20 exponential moving average stop 8pt target value area high", &crate::chart_refs::tests::desk()),
            Reflex::Parsed(ParsedOrderIntent { ref symbol, ref entry_price, .. }) if symbol == "ES" && entry_price.as_deref() == Some("20 exponential moving average")
        ));
    }

    #[test]
    fn offsets_from_a_name_in_points_or_ticks() {
        let p = mes();
        for (text, want, label) in [
            (
                "Buy 2 MES 2 points below VWAP with a 10 point bracket",
                "6946.50",
                "ETH VWAP \u{2212} 2pt",
            ),
            (
                "buy 2 MES at VWAP - 2pt 10pt bracket",
                "6946.50",
                "ETH VWAP \u{2212} 2pt",
            ),
            (
                "buy 2 MES at VWAP minus 2 points 10pt bracket",
                "6946.50",
                "ETH VWAP \u{2212} 2pt",
            ),
            (
                "buy 2 MES at vwap \u{2212} 2pt",
                "6946.50",
                "ETH VWAP \u{2212} 2pt",
            ),
            ("sell 2 MES at VWAP + 2pt", "6950.50", "ETH VWAP + 2pt"),
            (
                "sell 2 MES at VWAP plus 8 ticks",
                "6950.50",
                "ETH VWAP + 8t",
            ),
            ("sell 2 MES 8 ticks above vwap", "6950.50", "ETH VWAP + 8t"),
        ] {
            let t = on_desk(text).unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(legs(&t).0, Some(px(&p, want)), "{text}");
            assert_eq!(t.entry_ref.as_deref(), Some(label), "{text}");
        }
        // A band is a name, not an offset: none enabled on this chart.
        assert_eq!(
            on_desk("buy 2 MES at vwap +1 sigma").unwrap_err(),
            "+1\u{3c3} isn't on the chart"
        );
    }

    #[test]
    fn names_off_the_chart_stale_or_ambiguous_are_refused() {
        for (text, why) in [
            (
                "buy 2 MES at DD",
                "multiple DD levels on chart (upper 7007.25, lower 6895.00): say upper DD or lower DD",
            ),
            (
                "buy 2 MES at monthly hedge pressure",
                "MHP is stale on the chart",
            ),
            (
                "buy 2 MES at 200 ema",
                "EMA 200 doesn't have enough bars yet",
            ),
            (
                "buy 2 MES at bull zone",
                "Bull Zone is a zone: say top of Bull Zone or bottom of Bull Zone",
            ),
            ("buy 2 MES at RTH VWAP", "RTH VWAP isn't on the chart"),
            ("buy 2 MES at 50 sma", "SMA 50 isn't on the chart"),
        ] {
            assert_eq!(on_desk(text).unwrap_err(), why, "{text}");
        }
        assert!(
            on_desk("buy 2 MES at opening range high")
                .unwrap_err()
                .starts_with("ORH is partial")
        );
        // Off the chart entirely: the built-in names are still known.
        let bare = crate::chart_refs::ChartRefs::new(mes());
        let p = mes();
        let Reflex::Parsed(i) = parse_on("buy 2 MES at point of control", &bare) else {
            panic!("parses");
        };
        assert_eq!(
            resolve_with(&i, &p, c(&p), q("6950", "6950.25"), &bare).unwrap_err(),
            "POC isn't on the chart"
        );
        // A close word inside a name is not a refusal; on its own it still is.
        assert!(matches!(
            parse("buy 2 MES at prior day close"),
            Reflex::Parsed(_)
        ));
        assert!(matches!(
            parse("close and buy 2 MES at 7700"),
            Reflex::Refused(_)
        ));
    }

    #[test]
    fn literal_prices_stay_exact_beside_names() {
        // A hand-typed off-grid price is refused (never snapped); a negative size or price
        // too, even with names known.
        for text in [
            "buy 2 MES at 7007.24",
            "buy 2 MES at -7700",
            "buy -10 MES at vwap",
        ] {
            assert!(on_desk(text).is_err(), "{text}");
        }
        assert!(
            on_desk("buy 2 MES at 7007.24")
                .unwrap_err()
                .contains("off the MES tick grid")
        );
        assert!(matches!(parse("buy 2 MES at -7700"), Reflex::Refused(_)));
        assert!(matches!(parse("buy -10 MES"), Reflex::Refused(_)));
        // A local model's answer names the level the same way.
        let refs = crate::chart_refs::tests::desk();
        let p = mes();
        let ai = ParsedOrderIntent {
            symbol: "MES".into(),
            side: "buy".into(),
            kind: "limit".into(),
            qty: "1".into(),
            entry_price: Some("VWAP - 2pt".into()),
            stop_leg: Some("4t below overnight low".into()),
            target_leg: Some("Point of Control".into()),
        };
        let t = resolve_with(&ai, &p, c(&p), q("6950", "6950.25"), &refs).unwrap();
        assert_eq!(
            legs(&t),
            (
                Some(px(&p, "6946.50")),
                Some(px(&p, "6917")),
                Some(px(&p, "6950"))
            )
        );
    }

    /// The reflex path is cheap: well under 0.1 ms a parse in an optimised build. Timing is
    /// load-sensitive, so this runs only on request.
    #[test]
    #[ignore]
    fn reflex_parse_is_fast() {
        let t0 = std::time::Instant::now();
        for _ in 0..1000 {
            let _ = parse(
                "Set a limit order to buy 10 MES at $7700 with a 10 point stop and take profit",
            );
        }
        let per = t0.elapsed() / 1000;
        assert!(per < std::time::Duration::from_micros(100), "{per:?}");
    }
}
