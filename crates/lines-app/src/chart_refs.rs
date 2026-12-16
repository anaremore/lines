//! The prices a chart shows, by name: every indicator and level a trader can see on a chart
//! (VWAPs and their bands, moving averages, session levels, the volume profile's POC and value
//! area, external level sources' lines and zones, labelled horizontal drawings), each with its
//! canonical label, its price on the product's tick grid and the names it is spoken or typed
//! by. Pure: no GPUI, no I/O.
//!
//! - **Names.** A phrase is normalized ([`normalize`]) before it is compared: ASCII case and
//!   whitespace ignored, `−` read as `-`, `plus` / `minus` / number words as signs and digits,
//!   `σ` / `sigma` / `standard deviation` as `sd`, a source's spoken terms
//!   (`LevelSource::spoken_terms`: "risk interval" → `RI`) as their label, and a trailing
//!   `band` / `line` / `level` dropped. So "plus half risk interval" names the level labelled
//!   `+0.5 RI`, and "weekly hedge pressure" a type whose `LevelType::spoken` lists it.
//! - **Positions.** Two lines that share a name, or a zone, are told apart by `upper` / `top`
//!   / `high` and `lower` / `bottom` / `bot` / `low` (before or after the name, `top of` /
//!   `bottom of` too), and a zone's middle by `mid` / `middle of`. A bare name that means two
//!   prices is refused, naming them; never guessed.
//! - **Exact.** A study's value is continuous (`f64`): it is snapped to the nearest tick of the
//!   chart's product once, in `i128`, here. A level whose source is stale or missing, a session
//!   level whose window is partial, an average without enough bars are refused, never priced.

use lines_core::{Price, Product};

/// Which edge of a pair of lines or a zone a phrase names.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Pos {
    Upper,
    Lower,
    Mid,
}

/// A named price's value on the chart now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefValue {
    Line(Price),
    Zone {
        lower: Price,
        upper: Price,
    },
    /// Named on the chart but not usable for a price now (stale, partial, too few bars).
    Refused(String),
}

/// One named price on a chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriceRef {
    /// Its short label as the chart shows it (`ETH VWAP`, `EMA 20`, `PDH`, `HP`, `+0.5 RI`).
    pub label: String,
    /// What draws it: the study (`ETH VWAP`, `Session levels`, `Volume profile`) or the level
    /// source's name.
    pub group: String,
    pub value: RefValue,
    /// Every name it answers to, as written (its label first).
    pub spoken: Vec<String>,
    /// `spoken`, normalized.
    names: Vec<String>,
    /// An external level source's, or the trader's own drawing: never exported off this
    /// computer by price (`agent`, the local model's description).
    pub external: bool,
}

/// Every named price on one chart, for its product.
#[derive(Clone, Debug, Default)]
pub struct ChartRefs {
    pub product: Option<Product>,
    /// The chart's contract (`ESZ26`), for notes.
    pub contract: Option<String>,
    /// The chart's contract: an order on another delivery month is never priced from it.
    pub key: Option<lines_core::ContractKey>,
    pub entries: Vec<PriceRef>,
    /// Spoken terms of the sources on the chart: (spoken words, label), normalized.
    terms: Vec<(String, String)>,
}

/// A price a phrase names, and the label that says where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub price: Price,
    pub label: String,
}

/// What a phrase finds on the chart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    /// No such name on this chart.
    None,
    Price(Named),
    /// On the chart but not one price now: why.
    Refused(String),
}

/// `v` (catalog price units) on `product`'s tick grid: the nearest tick, in `i128`. `None` for
/// a value that isn't finite, is out of range or isn't above zero.
pub fn snap(v: f64, product: &Product) -> Option<Price> {
    let tick = i128::from(product.price.tick.max(1));
    if !v.is_finite() || v.abs() > 1e17 {
        return None;
    }
    // In whole ticks first: `round` on a ratio far smaller than `i64::MAX`.
    let ticks = (v / tick as f64).round() as i128;
    let units = ticks.checked_mul(tick)?;
    i64::try_from(units).ok().filter(|u| *u > 0).map(Price)
}

/// A price as `product` writes it.
pub fn fmt(p: Price, product: &Product) -> String {
    product.price.format::<32>(p).as_str().to_owned()
}

impl PriceRef {
    /// A named price: `label` first among its names, then `spoken`.
    pub fn new(
        label: impl Into<String>,
        group: impl Into<String>,
        value: RefValue,
        spoken: impl IntoIterator<Item = String>,
    ) -> PriceRef {
        let label = label.into();
        let mut all = vec![label.clone()];
        for s in spoken {
            if !all.iter().any(|a| a.eq_ignore_ascii_case(&s)) {
                all.push(s);
            }
        }
        PriceRef {
            label,
            group: group.into(),
            value,
            names: Vec::new(),
            spoken: all,
            external: false,
        }
    }

    /// Its value as text on `product` ("6948.50", "6890.00–6895.00", or why not).
    pub fn value_text(&self, product: &Product) -> String {
        match &self.value {
            RefValue::Line(p) => fmt(*p, product),
            RefValue::Zone { lower, upper } => {
                format!("{}\u{2013}{}", fmt(*lower, product), fmt(*upper, product))
            }
            RefValue::Refused(why) => why.clone(),
        }
    }
}

impl ChartRefs {
    pub fn new(product: Product) -> ChartRefs {
        ChartRefs {
            product: Some(product),
            ..ChartRefs::default()
        }
    }

    /// Add spoken terms (`LevelSource::spoken_terms`) of a source on the chart.
    pub fn add_terms(&mut self, terms: &[(&str, &str)]) {
        for (spoken, label) in terms {
            let pair = (
                normalize_words(spoken, &[]).join(" "),
                normalize_words(label, &[]).join(" "),
            );
            if !pair.0.is_empty() && !pair.1.is_empty() && !self.terms.contains(&pair) {
                self.terms.push(pair);
            }
        }
        // Longest spoken phrase first: "weekly hedge pressure" before "hedge pressure".
        self.terms
            .sort_by_key(|a| std::cmp::Reverse(a.0.split(' ').count()));
    }

    /// Add a named price (its names normalized with the chart's terms).
    pub fn push(&mut self, mut r: PriceRef) {
        r.names = r
            .spoken
            .iter()
            .map(|s| normalize(s, &self.terms))
            .filter(|n| !n.is_empty())
            .collect();
        r.names.dedup();
        self.entries.push(r);
    }

    fn matching<'a>(&'a self, n: &'a str) -> impl Iterator<Item = &'a PriceRef> + 'a {
        self.entries
            .iter()
            .filter(move |e| e.names.iter().any(|m| m == n))
    }

    /// The price `phrase` names (any spelling: it is normalized here).
    pub fn find(&self, phrase: &str) -> Found {
        let n = normalize(phrase, &self.terms);
        let exact: Vec<&PriceRef> = self.matching(&n).collect();
        if !exact.is_empty() {
            return self.pick(&exact, None, &n);
        }
        if let Some((pos, base)) = positional(&n) {
            let found: Vec<&PriceRef> = self.matching(&base).collect();
            if !found.is_empty() {
                return self.pick(&found, Some(pos), &base);
            }
        }
        Found::None
    }

    /// The one price `found` (every entry the name matches) means at `pos`.
    fn pick(&self, found: &[&PriceRef], pos: Option<Pos>, said: &str) -> Found {
        let Some(product) = self.product.as_ref() else {
            return Found::Refused("no chart product".into());
        };
        // Never priced past a refusal: a stale source's level, a partial window.
        if let Some(why) = found.iter().find_map(|e| match &e.value {
            RefValue::Refused(w) => Some(w.clone()),
            _ => None,
        }) {
            return Found::Refused(why);
        }
        let first = found[0];
        let one_label = found.iter().all(|e| e.label == first.label);
        let shown = if one_label {
            first.label.clone()
        } else {
            said_label(said)
        };
        match pos {
            None => {
                let mut prices: Vec<(Price, &PriceRef)> = Vec::new();
                for e in found {
                    match e.value {
                        RefValue::Line(p) => prices.push((p, e)),
                        RefValue::Zone { lower, upper } if lower == upper => {
                            prices.push((lower, e))
                        }
                        RefValue::Zone { .. } => {
                            return Found::Refused(format!(
                                "{0} is a zone: say top of {0} or bottom of {0}",
                                e.label
                            ));
                        }
                        RefValue::Refused(_) => {}
                    }
                }
                prices.sort_by_key(|(p, _)| std::cmp::Reverse(*p));
                prices.dedup_by_key(|(p, _)| *p);
                match prices.as_slice() {
                    [(p, e)] => Found::Price(Named {
                        price: *p,
                        label: e.label.clone(),
                    }),
                    [(hi, _), (lo, _)] if one_label => Found::Refused(format!(
                        "multiple {shown} levels on chart (upper {}, lower {}): say upper {shown} or lower {shown}",
                        fmt(*hi, product),
                        fmt(*lo, product)
                    )),
                    many => {
                        let list: Vec<String> = many
                            .iter()
                            .map(|(p, e)| format!("{} {}", e.label, fmt(*p, product)))
                            .collect();
                        Found::Refused(format!(
                            "multiple {shown}s on chart ({}): name which one",
                            list.join(", ")
                        ))
                    }
                }
            }
            Some(pos) => {
                let zones = found
                    .iter()
                    .filter(|e| matches!(e.value, RefValue::Zone { .. }))
                    .count();
                let mut lines: Vec<Price> = found
                    .iter()
                    .filter_map(|e| match e.value {
                        RefValue::Line(p) => Some(p),
                        _ => None,
                    })
                    .collect();
                lines.sort();
                lines.dedup();
                // A position picks an edge of a zone, or one of two or more lines that share
                // one label; never a single line's own price, nor across different studies
                // (ETH and RTH VWAPs).
                let fits = match (zones, lines.len()) {
                    (0, n) => n >= 2 && one_label && pos != Pos::Mid,
                    (_, 0) => one_label,
                    _ => false,
                };
                if !fits {
                    let word = match pos {
                        Pos::Upper => "upper",
                        Pos::Lower => "lower",
                        Pos::Mid => "mid",
                    };
                    return Found::Refused(if one_label && lines.len() < 2 && zones == 0 {
                        format!("{shown} is one line: there is no {word} {shown}")
                    } else {
                        format!("{word} {shown}: more than one study has that name, name which one")
                    });
                }
                let edge = |e: &PriceRef| -> Option<Price> {
                    match (e.value.clone(), pos) {
                        (RefValue::Line(p), Pos::Upper | Pos::Lower) => Some(p),
                        (RefValue::Zone { upper, .. }, Pos::Upper) => Some(upper),
                        (RefValue::Zone { lower, .. }, Pos::Lower) => Some(lower),
                        (RefValue::Zone { lower, upper }, Pos::Mid) => {
                            let mid = (i128::from(lower.0) + i128::from(upper.0)) as f64 / 2.0;
                            snap(mid, product)
                        }
                        _ => None,
                    }
                };
                if pos == Pos::Mid && zones != 1 {
                    return Found::Refused(format!(
                        "mid needs one {shown} zone: say upper {shown} or lower {shown}"
                    ));
                }
                let pick = found.iter().filter_map(|e| edge(e).map(|p| (p, *e)));
                let best = match pos {
                    Pos::Upper => pick.max_by_key(|(p, _)| *p),
                    Pos::Lower => pick.min_by_key(|(p, _)| *p),
                    Pos::Mid => pick.into_iter().next(),
                };
                let Some((p, e)) = best else {
                    return Found::None;
                };
                let zone = matches!(e.value, RefValue::Zone { .. });
                let word = match (pos, zone) {
                    (Pos::Upper, true) => "top",
                    (Pos::Lower, true) => "bottom",
                    (Pos::Upper, false) => "upper",
                    (Pos::Lower, false) => "lower",
                    (Pos::Mid, _) => "mid",
                };
                Found::Price(Named {
                    price: p,
                    label: format!("{word} {}", e.label),
                })
            }
        }
    }

    /// A bounded description for a local model: each name and (built-in studies only) its
    /// value. External levels are listed by name only.
    pub fn describe(&self, max: usize) -> String {
        let Some(product) = self.product.as_ref() else {
            return String::new();
        };
        let mut out = format!("Chart {}:", product.symbol);
        for e in &self.entries {
            let value = if e.external {
                String::new()
            } else {
                format!(" = {}", e.value_text(product))
            };
            let line = format!("\n- {}{} (names: {})", e.label, value, e.spoken.join(", "));
            if out.len() + line.len() > max {
                out.push_str("\n- \u{2026}");
                break;
            }
            out.push_str(&line);
        }
        out
    }
}

/// A phrase as it reads to the user when it names several things ("VWAP").
fn said_label(said: &str) -> String {
    match said {
        "vwap" | "volume weighted average price" | "v wap" | "vee wap" => "VWAP".into(),
        s if s.len() <= 4 => s.to_uppercase(),
        s => s.to_owned(),
    }
}

// ---- normalization --------------------------------------------------------------------------

/// Words that end a name without changing it ("upper DD band", "VWAP line").
const TRAILING: &[&str] = &["band", "bands", "line", "lines", "level", "levels"];

fn number_word(w: &str) -> Option<&'static str> {
    Some(match w {
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "ten" => "10",
        "half" => "0.5",
        "quarter" => "0.25",
        _ => return None,
    })
}

fn is_num(s: &str) -> bool {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    !(int.is_empty() && frac.is_empty())
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

/// A number's canonical text: `0.50` → `0.5`, `.5` → `0.5`, `1.0` → `1`.
fn canon_num(s: &str) -> String {
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    let int = int.trim_start_matches('0');
    let frac = frac.trim_end_matches('0');
    let int = if int.is_empty() { "0" } else { int };
    if frac.is_empty() {
        int.to_owned()
    } else {
        format!("{int}.{frac}")
    }
}

/// `text`'s words, normalized (see the module docs), terms applied.
pub fn normalize_words(text: &str, terms: &[(String, String)]) -> Vec<String> {
    let lower = text
        .to_lowercase()
        .replace('\u{2212}', "-")
        .replace('\u{3c3}', " sd ")
        .replace(['\u{2019}', '\u{2018}', '\''], "");
    let mut raw: Vec<String> = Vec::new();
    for w in lower.split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')' | ':' | ';')) {
        if w.is_empty() {
            continue;
        }
        // A hyphen between letters separates words (`volume-weighted`); a sign stays.
        let mut cur = String::new();
        let chars: Vec<char> = w.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            let sign_here = (c == '-' || c == '+')
                && cur.is_empty()
                && chars
                    .get(i + 1)
                    .is_none_or(|n| n.is_ascii_digit() || *n == '.');
            if c == '-' && !sign_here {
                if !cur.is_empty() {
                    raw.push(std::mem::take(&mut cur));
                }
                continue;
            }
            if c == '+' && !sign_here {
                if !cur.is_empty() {
                    raw.push(std::mem::take(&mut cur));
                }
                raw.push("+".into());
                continue;
            }
            cur.push(c);
        }
        if !cur.is_empty() {
            raw.push(cur);
        }
    }
    // Words to symbols and digits.
    let mut words: Vec<String> = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let w = raw[i].as_str();
        let two = raw.get(i + 1).map(String::as_str);
        let (out, k): (&str, usize) = match (w, two) {
            ("standard", Some("deviation" | "deviations")) => ("sd", 2),
            ("std", Some("dev" | "devs")) => ("sd", 2),
            ("sigma" | "sigmas" | "sds" | "stdev" | "stdevs" | "stddev", _) => ("sd", 1),
            ("plus" | "positive", _) => ("+", 1),
            ("minus" | "negative", _) => ("-", 1),
            ("1st", _) => ("first", 1),
            ("2nd", _) => ("second", 1),
            ("3rd", _) => ("third", 1),
            ("the", _) => ("", 1),
            (w, _) => match number_word(w) {
                Some(n) => (n, 1),
                None => ("", 0),
            },
        };
        if k > 0 {
            if !out.is_empty() {
                words.push(out.to_owned());
            }
            i += k;
            continue;
        }
        // `0.50`, `+.5` → `0.5`, `+0.5`.
        let (sign, body) = match w.strip_prefix(['+', '-']) {
            Some(b) => (&w[..1], b),
            None => ("", w),
        };
        if is_num(body) {
            words.push(format!("{sign}{}", canon_num(body)));
        } else {
            words.push(w.to_owned());
        }
        i += 1;
    }
    // Spoken terms: their words to their label's ("risk interval" → "ri").
    if !terms.is_empty() {
        let mut out: Vec<String> = Vec::with_capacity(words.len());
        let mut i = 0;
        'outer: while i < words.len() {
            for (spoken, label) in terms {
                let sw: Vec<&str> = spoken.split(' ').collect();
                if words.len() >= i + sw.len()
                    && words[i..i + sw.len()].iter().zip(&sw).all(|(a, b)| a == b)
                {
                    out.extend(label.split(' ').map(str::to_owned));
                    i += sw.len();
                    continue 'outer;
                }
            }
            out.push(words[i].clone());
            i += 1;
        }
        words = out;
    }
    // A sign before a number joins it (`+ 0.5` → `+0.5`); a number before `sd` too.
    let mut joined: Vec<String> = Vec::with_capacity(words.len());
    for w in words {
        if let Some(last) = joined.last_mut() {
            if (last == "+" || last == "-") && is_num(&w) {
                last.push_str(&w);
                continue;
            }
            let last_body = last.strip_prefix(['+', '-']).unwrap_or(last);
            if w == "sd" && is_num(last_body) {
                last.push_str("sd");
                continue;
            }
        }
        joined.push(w);
    }
    // `-0.5ri` and the like stay as typed; a trailing `band` / `line` goes.
    while joined.len() > 1
        && joined
            .last()
            .is_some_and(|w| TRAILING.contains(&w.as_str()))
    {
        joined.pop();
    }
    joined
}

/// `text` normalized to one string (see [`normalize_words`]).
pub fn normalize(text: &str, terms: &[(String, String)]) -> String {
    normalize_words(text, terms).join(" ")
}

/// A normalized phrase's position word and the name without it (`upper dd` → Upper, `dd`;
/// `bull zone top` → Upper, `bull zone`; `middle of bull zone` → Mid, `bull zone`).
pub fn positional(n: &str) -> Option<(Pos, String)> {
    const PRE: &[(&str, Pos)] = &[
        ("top of ", Pos::Upper),
        ("bottom of ", Pos::Lower),
        ("middle of ", Pos::Mid),
        ("mid of ", Pos::Mid),
        ("upper ", Pos::Upper),
        ("top ", Pos::Upper),
        ("higher ", Pos::Upper),
        ("lower ", Pos::Lower),
        ("bottom ", Pos::Lower),
        ("bot ", Pos::Lower),
        ("mid ", Pos::Mid),
        ("middle ", Pos::Mid),
    ];
    const POST: &[(&str, Pos)] = &[
        (" upper", Pos::Upper),
        (" top", Pos::Upper),
        (" high", Pos::Upper),
        (" lower", Pos::Lower),
        (" bottom", Pos::Lower),
        (" bot", Pos::Lower),
        (" low", Pos::Lower),
        (" mid", Pos::Mid),
        (" middle", Pos::Mid),
    ];
    for (p, pos) in PRE {
        if let Some(rest) = n.strip_prefix(p).filter(|r| !r.is_empty()) {
            return Some((*pos, strip_trailing(rest)));
        }
    }
    for (p, pos) in POST {
        if let Some(rest) = n.strip_suffix(p).filter(|r| !r.is_empty()) {
            return Some((*pos, strip_trailing(rest)));
        }
    }
    None
}

fn strip_trailing(s: &str) -> String {
    let mut w: Vec<&str> = s.split(' ').collect();
    while w.len() > 1 && w.last().is_some_and(|x| TRAILING.contains(x)) {
        w.pop();
    }
    w.join(" ")
}

// ---- the built-in studies' names ------------------------------------------------------------

/// A VWAP's every name: the plain ones, and its session's.
pub const VWAP_NAMES: &[&str] = &["vwap", "volume weighted average price", "v wap", "vee wap"];

/// A VWAP session's label and its qualifiers ("globex vwap").
pub fn vwap_session(reset: &lines_indicators::Reset) -> (&'static str, &'static [&'static str]) {
    use lines_indicators::Reset;
    match reset {
        Reset::Eth => (
            "ETH VWAP",
            &["eth", "globex", "session", "electronic", "overnight"],
        ),
        Reset::Rth => (
            "RTH VWAP",
            &[
                "rth",
                "regular",
                "regular trading hours",
                "cash",
                "day session",
                "day",
            ],
        ),
        Reset::Weekly => ("Weekly VWAP", &["weekly", "week"]),
        Reset::Monthly => ("Monthly VWAP", &["monthly", "month"]),
        Reset::Anchored { .. } => ("Anchored VWAP", &["anchored"]),
    }
}

/// Every name of a VWAP with session `reset`.
pub fn vwap_names(reset: &lines_indicators::Reset) -> Vec<String> {
    let (_, quals) = vwap_session(reset);
    let mut v: Vec<String> = VWAP_NAMES.iter().map(|s| (*s).to_owned()).collect();
    for q in quals {
        for b in VWAP_NAMES {
            v.push(format!("{q} {b}"));
        }
    }
    v
}

const ORDINALS: [&str; 3] = ["first", "second", "third"];

/// The names of band `k` (1..=3) on side `up` of a VWAP with session `reset`; `only_pair`: its
/// only enabled band pair (then "upper vwap band" names it too).
pub fn band_names(
    reset: &lines_indicators::Reset,
    k: u8,
    up: bool,
    only_pair: bool,
) -> Vec<String> {
    let (_, quals) = vwap_session(reset);
    let s = if up { '+' } else { '-' };
    let side = if up { "upper" } else { "lower" };
    let ord = ORDINALS[usize::from(k.clamp(1, 3) - 1)];
    let mut v = vec![
        format!("{s}{k}sd"),
        format!("{s}{k} sd"),
        format!("vwap {s}{k}sd"),
        format!("vwap {s}{k}"),
        format!("{ord} {side} vwap band"),
        format!("{ord} {side} band"),
    ];
    if only_pair {
        v.push(format!("{side} vwap band"));
    }
    for q in quals {
        v.push(format!("{q} vwap {s}{k}sd"));
        v.push(format!("{q} vwap {s}{k}"));
        v.push(format!("{ord} {side} {q} vwap band"));
    }
    v
}

/// A moving average's kind words: its short name and its spoken ones.
fn ma_words(kind: lines_indicators::ma::MaKind) -> (&'static str, &'static [&'static str]) {
    use lines_indicators::ma::MaKind;
    match kind {
        MaKind::Ema => ("ema", &["exponential moving average", "exponential"]),
        MaKind::Sma => ("sma", &["simple moving average", "simple"]),
        MaKind::Wma => ("wma", &["weighted moving average", "weighted"]),
    }
}

/// Every name of a moving average of `kind` over `n` bars (the bare kind among them: two of
/// one kind on a chart make it ambiguous, and it is refused).
pub fn ma_names(kind: lines_indicators::ma::MaKind, n: usize) -> Vec<String> {
    let (short, spoken) = ma_words(kind);
    let mut v = Vec::new();
    for k in std::iter::once(short).chain(spoken.iter().copied()) {
        v.push(format!("{k} {n}"));
        v.push(format!("{n} {k}"));
        v.push(format!("{n} period {k}"));
        v.push(format!("{n} bar {k}"));
        v.push(k.to_owned());
    }
    v
}

/// A session level's spoken names (its label is its first name).
pub fn session_names(kind: lines_indicators::session_levels::LevelKind) -> &'static [&'static str] {
    use lines_indicators::session_levels::LevelKind as K;
    match kind {
        K::Pdh => &[
            "prior day high",
            "previous day high",
            "yesterday high",
            "yesterdays high",
        ],
        K::Pdl => &[
            "prior day low",
            "previous day low",
            "yesterday low",
            "yesterdays low",
        ],
        K::Pdc => &[
            "prior day close",
            "previous day close",
            "prior close",
            "previous close",
            "yesterday close",
            "yesterdays close",
            "prior settlement",
        ],
        K::Onh => &["overnight high", "globex high"],
        K::Onl => &["overnight low", "globex low"],
        K::RthOpen => &[
            "rth open",
            "regular open",
            "regular trading hours open",
            "cash open",
            "pit open",
        ],
        K::EthOpen => &[
            "eth open",
            "globex open",
            "electronic open",
            "session open",
            "evening open",
        ],
        K::Orh => &["opening range high"],
        K::Orl => &["opening range low"],
    }
}

/// The volume profile's names: (label, spoken).
pub const PROFILE_NAMES: [(&str, &[&str]); 3] = [
    (
        "POC",
        &["vpoc", "point of control", "volume point of control"],
    ),
    ("VAH", &["value area high"]),
    ("VAL", &["value area low"]),
];

// ---- every name a phrase may mean, on any chart ---------------------------------------------

/// The names an order's words may use: the built-in studies' (on any chart), every registered
/// level source's and drawing tool's types and spoken terms, and the chart's own. A name not on
/// the chart is still known, so the order is refused as "isn't on the chart", not as an
/// unknown word.
#[derive(Clone, Debug, Default)]
pub struct Vocab {
    /// The built-in and registered names (made once per change of the registered sources).
    base: std::sync::Arc<Names>,
    /// The chart's own names (normalized) → label.
    chart: std::collections::HashMap<String, String>,
    /// Terms (spoken, label), normalized: the registered sources' and the chart's.
    terms: Vec<(String, String)>,
    /// The chart's terms' labels (normalized, as shown).
    chart_terms: Vec<(String, String)>,
}

/// Names known on any chart.
#[derive(Debug, Default)]
struct Names {
    /// Normalized name → its label.
    names: std::collections::HashMap<String, String>,
    terms: Vec<(String, String)>,
    /// Each term's label (normalized, as written: for `+0.5 RI`).
    term_labels: Vec<(String, String)>,
}

/// Words the order grammar owns: never read as a level's name on their own.
const GRAMMAR: &[&str] = &[
    "buy",
    "sell",
    "long",
    "short",
    "market",
    "mkt",
    "limit",
    "lmt",
    "lim",
    "stop",
    "stp",
    "sl",
    "tp",
    "target",
    "profit",
    "take",
    "bracket",
    "brackets",
    "oco",
    "at",
    "pt",
    "pts",
    "point",
    "points",
    "p",
    "t",
    "tk",
    "tick",
    "ticks",
    "tks",
    "order",
    "loss",
    "stoploss",
    "takeprofit",
    "and",
    "with",
    "a",
    "an",
    "of",
    "for",
    "to",
    "x",
    "plus",
    "minus",
    "above",
    "below",
    "over",
    "under",
    "+",
    "-",
];

/// Whether a word is the grammar's (a name never starts with one).
pub fn is_grammar(w: &str) -> bool {
    GRAMMAR.contains(&w)
}

impl Names {
    fn build() -> Names {
        let mut v = Names::default();
        let terms_src = registered_terms();
        let mut tmp = ChartRefs::default();
        tmp.add_terms(&terms_src);
        v.terms = tmp.terms;
        for (_, label) in &terms_src {
            v.term_labels
                .push((normalize_words(label, &[]).join(" "), (*label).to_owned()));
        }
        let add = |name: &str, label: &str, v: &mut Names| {
            let n = normalize(name, &v.terms);
            if !n.is_empty() && !GRAMMAR.contains(&n.as_str()) {
                v.names.entry(n).or_insert_with(|| label.to_owned());
            }
        };
        for name in VWAP_NAMES {
            add(name, "VWAP", &mut v);
        }
        for r in [
            lines_indicators::Reset::Eth,
            lines_indicators::Reset::Rth,
            lines_indicators::Reset::Weekly,
            lines_indicators::Reset::Monthly,
            lines_indicators::Reset::Anchored { from: 0 },
        ] {
            let (label, _) = vwap_session(&r);
            for name in vwap_names(&r) {
                add(&name, label, &mut v);
            }
            for k in 1..=3u8 {
                for up in [true, false] {
                    let l = format!("{}{k}\u{3c3}", if up { '+' } else { '\u{2212}' });
                    for name in band_names(&r, k, up, true) {
                        add(&name, &l, &mut v);
                    }
                }
            }
        }
        for kind in lines_indicators::ma::MaKind::ALL {
            let (short, spoken) = ma_words(kind);
            let label = short.to_uppercase();
            for k in std::iter::once(short).chain(spoken.iter().copied()) {
                add(k, &label, &mut v);
            }
        }
        for kind in lines_indicators::session_levels::LevelKind::ALL {
            add(kind.label(true), kind.label(true), &mut v);
            add(kind.label(false), kind.label(false), &mut v);
            for s in session_names(kind) {
                add(s, kind.label(true), &mut v);
            }
        }
        for (label, spoken) in PROFILE_NAMES {
            add(label, label, &mut v);
            for s in spoken {
                add(s, label, &mut v);
            }
        }
        let types = lines_feed::levels::registered()
            .iter()
            .flat_map(|s| s.types().iter().copied())
            .chain(
                lines_feed::levels::draw_tools()
                    .iter()
                    .flat_map(|t| t.types().iter().copied()),
            )
            .collect::<Vec<_>>();
        for t in types {
            add(t.label, t.label, &mut v);
            add(t.id, t.label, &mut v);
            for s in t.spoken {
                add(s, t.label, &mut v);
            }
        }
        v
    }

    /// The names for the sources registered now: made again only when they change.
    fn current() -> std::sync::Arc<Names> {
        type Cache = std::sync::Mutex<Option<(u64, usize, std::sync::Arc<Names>)>>;
        static CACHE: Cache = std::sync::Mutex::new(None);
        let key = (
            lines_feed::levels::serving_generation(),
            lines_feed::levels::registered().len() + lines_feed::levels::draw_tools().len(),
        );
        let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((g, n, names)) = c.as_ref()
            && (*g, *n) == key
        {
            return names.clone();
        }
        let names = std::sync::Arc::new(Names::build());
        *c = Some((key.0, key.1, names.clone()));
        names
    }
}

impl Vocab {
    /// The built-in names, the registered sources' and `chart`'s.
    pub fn new(chart: Option<&ChartRefs>) -> Vocab {
        let base = Names::current();
        let mut v = Vocab {
            terms: base.terms.clone(),
            base,
            ..Vocab::default()
        };
        if let Some(c) = chart {
            for t in &c.terms {
                if !v.terms.contains(t) {
                    v.terms.push(t.clone());
                }
                v.chart_terms.push((t.1.clone(), t.1.to_uppercase()));
            }
            v.terms
                .sort_by_key(|a| std::cmp::Reverse(a.0.split(' ').count()));
            for e in &c.entries {
                for n in &e.names {
                    if !GRAMMAR.contains(&n.as_str())
                        && !is_num(n.strip_prefix(['+', '-']).unwrap_or(n))
                        && lines_feed::catalog::by_symbol(n).is_none()
                    {
                        v.chart.entry(n.clone()).or_insert_with(|| e.label.clone());
                    }
                }
            }
        }
        v
    }

    pub fn terms(&self) -> &[(String, String)] {
        &self.terms
    }

    /// The label a normalized name means (`None`: no such name), positional forms included.
    pub fn label_of(&self, n: &str) -> Option<String> {
        if let Some(l) = self.plain(n) {
            return Some(l);
        }
        let (pos, base) = positional(n)?;
        let l = self.plain(&base)?;
        Some(format!(
            "{} {l}",
            match pos {
                Pos::Upper => "upper",
                Pos::Lower => "lower",
                Pos::Mid => "mid",
            }
        ))
    }

    fn plain(&self, n: &str) -> Option<String> {
        if let Some(l) = self.chart.get(n).or_else(|| self.base.names.get(n)) {
            return Some(l.clone());
        }
        // `20 ema`, `ema 20`, `20 period exponential moving average`.
        let w: Vec<&str> = n.split(' ').collect();
        let num = |s: &str| s.parse::<u32>().ok().filter(|n| (1..=5000).contains(n));
        let kind_label = |rest: &[&str]| -> Option<String> {
            let k = rest.join(" ");
            lines_indicators::ma::MaKind::ALL.iter().find_map(|kind| {
                let (short, spoken) = ma_words(*kind);
                (k == short || spoken.contains(&k.as_str())).then(|| short.to_uppercase())
            })
        };
        if w.len() >= 2 {
            if let Some(n) = num(w[0]) {
                let rest = match w.get(1) {
                    Some(&"period" | &"bar") => &w[2..],
                    _ => &w[1..],
                };
                if let Some(k) = kind_label(rest) {
                    return Some(format!("{k} {n}"));
                }
            }
            if let Some(n) = num(w[w.len() - 1])
                && let Some(k) = kind_label(&w[..w.len() - 1])
            {
                return Some(format!("{k} {n}"));
            }
        }
        // `+0.5 ri`, `-1 ri`, `ri`: a spoken term's label with a signed number before it.
        let (head, tail) = match w.as_slice() {
            [h, rest @ ..] if is_num(h.strip_prefix(['+', '-']).unwrap_or(h)) => {
                (Some(*h), rest.join(" "))
            }
            _ => (None, n.to_owned()),
        };
        if let Some((_, label)) = self
            .chart_terms
            .iter()
            .chain(&self.base.term_labels)
            .find(|(l, _)| *l == tail)
        {
            return Some(match head {
                Some(h) => format!("{} {label}", h.replacen('-', "\u{2212}", 1)),
                None => label.clone(),
            });
        }
        None
    }

    /// Whether the words `w` (as typed) are a name: normalized, then known.
    pub fn is_name(&self, w: &[&str]) -> bool {
        let n = normalize(&w.join(" "), &self.terms);
        !n.is_empty()
            && !GRAMMAR.contains(&n.as_str())
            && !is_num(n.strip_prefix(['+', '-']).unwrap_or(&n))
            && self.label_of(&n).is_some()
    }
}

/// `text` with every registered spoken term rewritten as its label, with its sign and size in
/// digits: "plus half risk interval" → "+0.5 RI", "minus one risk interval" → "-1 RI". Other
/// words are left exactly as they were (a voice transcript's tidy order words stay).
pub fn rewrite_spoken_terms(text: &str, terms: &[(&str, &str)]) -> String {
    if terms.is_empty() {
        return text.to_owned();
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let lower: Vec<String> = words
        .iter()
        .map(|w| {
            w.to_lowercase()
                .trim_matches(|c: char| matches!(c, ',' | '.' | ';'))
                .to_owned()
        })
        .collect();
    let mut sorted: Vec<(Vec<String>, &str)> = terms
        .iter()
        .map(|(s, l)| {
            (
                s.split_whitespace()
                    .map(str::to_lowercase)
                    .collect::<Vec<_>>(),
                *l,
            )
        })
        .filter(|(s, _)| !s.is_empty())
        .collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut i = 0;
    'outer: while i < words.len() {
        for (spoken, label) in &sorted {
            if lower.len() >= i + spoken.len()
                && lower[i..i + spoken.len()]
                    .iter()
                    .zip(spoken)
                    .all(|(a, b)| a == b)
            {
                // Its size and sign just before it: "plus half", "minus 1", "+0.5".
                let mut prefix = String::new();
                let num = out.last().and_then(|w| {
                    let l = w.to_lowercase();
                    number_word(&l)
                        .map(str::to_owned)
                        .or_else(|| is_num(&l).then(|| canon_num(&l)))
                });
                if let Some(n) = num {
                    out.pop();
                    let sign = match out.last().map(|w| w.to_lowercase()) {
                        Some(s) if s == "plus" || s == "+" => Some('+'),
                        Some(s) if s == "minus" || s == "-" || s == "\u{2212}" => Some('-'),
                        _ => None,
                    };
                    if let Some(s) = sign {
                        out.pop();
                        prefix.push(s);
                    }
                    prefix.push_str(&n);
                    prefix.push(' ');
                }
                out.push(format!("{prefix}{label}"));
                i += spoken.len();
                continue 'outer;
            }
        }
        out.push(words[i].to_owned());
        i += 1;
    }
    out.join(" ")
}

/// Every registered level source's and drawing tool's spoken terms.
pub fn registered_terms() -> Vec<(&'static str, &'static str)> {
    lines_feed::levels::registered()
        .iter()
        .flat_map(|s| s.spoken_terms().iter().copied())
        .chain(
            lines_feed::levels::draw_tools()
                .iter()
                .flat_map(|t| t.spoken_terms().iter().copied()),
        )
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn mes() -> Product {
        lines_feed::catalog::by_symbol("MES").unwrap()
    }

    fn px(s: &str) -> Price {
        crate::order_intent::parse_price(s, &mes()).unwrap()
    }

    const TERMS: &[(&str, &str)] = &[("risk interval", "RI"), ("half gap", "HG")];

    /// A chart with two DD lines, an HP line, RI bands, a zone and a VWAP.
    pub(crate) fn chart() -> ChartRefs {
        let mut c = ChartRefs::new(mes());
        c.add_terms(TERMS);
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        c.push(PriceRef::new(
            "DD",
            "Levels",
            RefValue::Line(px("7007.25")),
            s(&[]),
        ));
        c.push(PriceRef::new(
            "DD",
            "Levels",
            RefValue::Line(px("6895")),
            s(&[]),
        ));
        c.push(PriceRef::new(
            "HP",
            "Levels",
            RefValue::Line(px("6935")),
            s(&["hedge pressure", "weekly hedge pressure"]),
        ));
        c.push(PriceRef::new(
            "+0.5 RI",
            "Levels",
            RefValue::Line(px("6960")),
            s(&[]),
        ));
        c.push(PriceRef::new(
            "\u{2212}0.5 RI",
            "Levels",
            RefValue::Line(px("6930")),
            s(&[]),
        ));
        c.push(PriceRef::new(
            "\u{2212}1 RI",
            "Levels",
            RefValue::Line(px("6915")),
            s(&[]),
        ));
        c.push(PriceRef::new(
            "Bull Zone",
            "Levels",
            RefValue::Zone {
                lower: px("6890"),
                upper: px("6895.5"),
            },
            s(&[]),
        ));
        c.push(PriceRef::new(
            "ETH VWAP",
            "ETH VWAP",
            RefValue::Line(px("6948.5")),
            vwap_names(&lines_indicators::Reset::Eth),
        ));
        c
    }

    /// [`chart`] with the built-in studies a desk keeps on: session levels, the profile, an
    /// EMA, and a stale source's level.
    pub(crate) fn desk() -> ChartRefs {
        use lines_indicators::session_levels::LevelKind;
        let mut c = chart();
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        for (k, p) in [
            (LevelKind::Pdh, "7010"),
            (LevelKind::Pdl, "6920"),
            (LevelKind::Onh, "6990"),
            (LevelKind::Onl, "6918"),
        ] {
            let mut names = s(session_names(k));
            names.push(k.label(true).to_owned());
            c.push(PriceRef::new(
                k.label(true),
                "Session levels",
                RefValue::Line(px(p)),
                names,
            ));
        }
        c.push(PriceRef::new(
            "ORH",
            "Session levels",
            RefValue::Refused("ORH is partial: its window began before the chart's data".into()),
            s(session_names(LevelKind::Orh)),
        ));
        for ((label, spoken), p) in PROFILE_NAMES.iter().zip(["6950", "6975", "6925"]) {
            c.push(PriceRef::new(
                *label,
                "Volume profile",
                RefValue::Line(px(p)),
                s(spoken),
            ));
        }
        c.push(PriceRef::new(
            "EMA 20",
            "EMA 20",
            RefValue::Line(px("6940")),
            ma_names(lines_indicators::MaKind::Ema, 20),
        ));
        c.push(PriceRef::new(
            "EMA 200",
            "EMA 200",
            RefValue::Refused("EMA 200 doesn't have enough bars yet".into()),
            ma_names(lines_indicators::MaKind::Ema, 200),
        ));
        c.push(PriceRef::new(
            "MHP",
            "Levels",
            RefValue::Refused("MHP is stale on the chart".into()),
            s(&["monthly hedge pressure"]),
        ));
        c
    }

    fn price(c: &ChartRefs, s: &str) -> (Price, String) {
        match c.find(s) {
            Found::Price(n) => (n.price, n.label),
            other => panic!("{s}: {other:?}"),
        }
    }

    fn refused(c: &ChartRefs, s: &str) -> String {
        match c.find(s) {
            Found::Refused(w) => w,
            other => panic!("{s}: {other:?}"),
        }
    }

    #[test]
    fn spoken_terms_and_signs_normalize_to_the_label() {
        let c = chart();
        for s in [
            "+0.5 RI",
            "+0.5 risk interval",
            "plus 0.5 risk interval",
            "plus half risk interval",
            "Plus .5 risk interval band",
            "positive 0.50 RI",
        ] {
            assert_eq!(price(&c, s), (px("6960"), "+0.5 RI".into()), "{s}");
        }
        for s in [
            "-0.5 RI",
            "\u{2212}0.5 RI",
            "minus half risk interval",
            "-0.5 risk interval line",
        ] {
            assert_eq!(price(&c, s).0, px("6930"), "{s}");
        }
        assert_eq!(price(&c, "minus one risk interval").0, px("6915"));
    }

    #[test]
    fn a_types_spoken_names_match_its_levels() {
        let c = chart();
        for s in [
            "HP",
            "hp",
            "hedge pressure",
            "Weekly Hedge Pressure",
            "the hp level",
        ] {
            assert_eq!(price(&c, s), (px("6935"), "HP".into()), "{s}");
        }
    }

    #[test]
    fn a_pair_needs_upper_or_lower() {
        let c = chart();
        let why = refused(&c, "DD");
        assert_eq!(
            why,
            "multiple DD levels on chart (upper 7007.25, lower 6895.00): say upper DD or lower DD"
        );
        for s in ["upper DD", "upper dd band", "top dd", "DD upper", "dd high"] {
            assert_eq!(price(&c, s), (px("7007.25"), "upper DD".into()), "{s}");
        }
        for s in ["lower DD", "bottom DD", "dd low", "dd bot", "lower dd line"] {
            assert_eq!(price(&c, s).0, px("6895"), "{s}");
        }
    }

    #[test]
    fn a_position_never_moves_a_single_line_or_crosses_studies() {
        let mut c = chart();
        // One VWAP, no bands: "upper vwap band" is no price.
        for s in [
            "upper vwap band",
            "lower vwap",
            "vwap high",
            "hp low",
            "mid DD",
        ] {
            assert!(matches!(c.find(s), Found::Refused(_)), "{s}");
        }
        c.push(PriceRef::new(
            "RTH VWAP",
            "RTH VWAP",
            RefValue::Line(px("6952")),
            vwap_names(&lines_indicators::Reset::Rth),
        ));
        assert!(refused(&c, "upper vwap").contains("more than one study"));
    }

    #[test]
    fn a_zone_has_edges_and_a_middle() {
        let c = chart();
        assert!(refused(&c, "bull zone").contains("say top of Bull Zone or bottom of Bull Zone"));
        assert_eq!(
            price(&c, "top of bull zone"),
            (px("6895.5"), "top Bull Zone".into())
        );
        assert_eq!(price(&c, "Bull Zone high").0, px("6895.5"));
        assert_eq!(price(&c, "bottom of the bull zone").0, px("6890"));
        // 6892.75 is on the grid: the midpoint exactly.
        assert_eq!(price(&c, "middle of bull zone").0, px("6892.75"));
        assert_eq!(price(&c, "mid bull zone").0, px("6892.75"));
    }

    #[test]
    fn vwap_by_any_name_and_two_vwaps_are_named() {
        let mut c = chart();
        for s in [
            "vwap",
            "VWAP",
            "volume weighted average price",
            "v wap",
            "globex vwap",
        ] {
            assert_eq!(price(&c, s).0, px("6948.5"), "{s}");
        }
        c.push(PriceRef::new(
            "RTH VWAP",
            "RTH VWAP",
            RefValue::Line(px("6952")),
            vwap_names(&lines_indicators::Reset::Rth),
        ));
        assert_eq!(
            refused(&c, "VWAP"),
            "multiple VWAPs on chart (RTH VWAP 6952.00, ETH VWAP 6948.50): name which one"
        );
        assert!(refused(&c, "volume weighted average price").starts_with("multiple VWAPs"));
        assert_eq!(price(&c, "RTH VWAP").0, px("6952"));
        assert_eq!(price(&c, "cash vwap").0, px("6952"));
        assert_eq!(price(&c, "regular trading hours vwap").0, px("6952"));
        assert_eq!(price(&c, "ETH VWAP").0, px("6948.5"));
    }

    #[test]
    fn stale_and_missing_names() {
        let mut c = chart();
        assert_eq!(c.find("poc"), Found::None);
        c = desk();
        assert_eq!(
            refused(&c, "monthly hedge pressure"),
            "MHP is stale on the chart"
        );
        assert_eq!(
            refused(&c, "opening range high").split(':').next(),
            Some("ORH is partial")
        );
        assert_eq!(
            refused(&c, "200 ema"),
            "EMA 200 doesn't have enough bars yet"
        );
        // Two EMAs: the bare kind is ambiguous (one of them refused: refused first).
        assert!(matches!(c.find("ema"), Found::Refused(_)));
        assert_eq!(price(&c, "20 exponential moving average").0, px("6940"));
        assert_eq!(price(&c, "vpoc").0, px("6950"));
        assert_eq!(price(&c, "Yesterday's low").0, px("6920"));
    }

    #[test]
    fn continuous_values_snap_to_the_nearest_tick() {
        let p = mes();
        // 7007.24 in price units: the nearest quarter is 7007.25.
        let units = px("7007.25").0 as f64 - 0.01 * (px("1").0 as f64);
        assert_eq!(snap(units, &p), Some(px("7007.25")));
        assert_eq!(snap(f64::NAN, &p), None);
        assert_eq!(snap(-5.0, &p), None);
        assert_eq!(snap(f64::INFINITY, &p), None);
    }

    #[test]
    fn spoken_terms_rewrite_in_a_transcript() {
        let r = |s: &str| rewrite_spoken_terms(s, TERMS);
        assert_eq!(
            r("buy 2 MES at plus half risk interval"),
            "buy 2 MES at +0.5 RI"
        );
        assert_eq!(r("stop at minus one risk interval"), "stop at -1 RI");
        assert_eq!(r("target plus 0.5 risk interval"), "target +0.5 RI");
        assert_eq!(r("at risk interval"), "at RI");
        // Offsets and other words are untouched.
        assert_eq!(
            r("buy 2 MES at vwap plus 2 points"),
            "buy 2 MES at vwap plus 2 points"
        );
        assert_eq!(r("at weekly hedge pressure"), "at weekly hedge pressure");
    }

    #[test]
    fn built_in_names_are_known_off_the_chart() {
        let v = Vocab::new(None);
        let l = |s: &str| v.label_of(&normalize(s, v.terms()));
        assert_eq!(l("point of control").as_deref(), Some("POC"));
        assert_eq!(
            l("20 exponential moving average").as_deref(),
            Some("EMA 20")
        );
        assert_eq!(l("ema 200").as_deref(), Some("EMA 200"));
        assert_eq!(l("50 period sma").as_deref(), Some("SMA 50"));
        assert_eq!(l("prior day low").as_deref(), Some("PDL"));
        assert_eq!(l("yesterday's high").as_deref(), Some("PDH"));
        assert_eq!(l("value area high").as_deref(), Some("VAH"));
        assert_eq!(l("plus 1 standard deviation").as_deref(), Some("+1\u{3c3}"));
        assert_eq!(l("upper vwap band").as_deref(), Some("+1\u{3c3}"));
        assert_eq!(l("buy"), None);
        assert_eq!(l("7700"), None);
    }
}
