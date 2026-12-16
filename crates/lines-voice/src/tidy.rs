//! Deterministic transcript clean-up. No model, no network: the same input always gives the same
//! output.
//!
//! - [`tidy_transcript`] cleans dictation: non-speech markers, filler hesitations and stutters go,
//!   numbers stay, sentences are capitalized and end with punctuation.
//! - [`tidy_trading_command`] turns a spoken trading phrase into the text Lines' command palette
//!   expects: spoken symbols become tickers (`micro e s` → `MES`), spoken numbers become digits
//!   (`sixty forty eight fifty` → `6048.50`), digit grouping commas go (`$7,700` → `$7700`),
//!   spoken chart levels and studies become their labels (`v wap` → `VWAP`, `d d` → `DD`), signed
//!   band multipliers are written compactly (`minus half r i` → `-0.5 RI`) and no trailing period
//!   is added.

/// Non-speech markers some ASR engines emit (matched case-insensitively).
const NOISE_MARKERS: &[&str] = &[
    "[blank_audio]",
    "[music]",
    "[applause]",
    "[laughter]",
    "[silence]",
    "[noise]",
    "[inaudible]",
    "[crosstalk]",
    "(music)",
    "(applause)",
    "(laughter)",
    "(silence)",
    "(inaudible)",
    "<|nospeech|>",
    "<|blank|>",
    "<unk>",
];

/// Pure hesitations, dropped wherever they stand. Real words that look like fillers (`er` as in
/// the ER, `mm` as in millimeters) are not here.
const FILLER_TOKENS: &[&str] = &[
    "uh", "uhh", "uhhh", "um", "umm", "ummm", "erm", "ah", "ahh", "hmm", "hm", "mhm",
];

const ONES: [&str; 10] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
];
const TEENS: [&str; 10] = [
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];
const SCALES: [(&str, u64); 3] = [
    ("hundred", 100),
    ("thousand", 1_000),
    ("million", 1_000_000),
];

/// Cleans a dictated transcript.
///
/// 1. Drops non-speech markers (`[BLANK_AUDIO]`, `[MUSIC]`, `<|nospeech|>`, ...).
/// 2. Drops filler hesitations (`uh`, `um`, `erm`, `hmm`, ...) and collapses immediate stutters
///    (`the the` → `the`), but never repeated numbers (`five five five`, `5 5 5`) or repeats
///    across a sentence end.
/// 3. Fixes spacing before punctuation, capitalizes sentence starts (not inside decimals,
///    e-mail addresses or `p.m.`) and ends with `.`, `?` or `!`.
///
/// Returns `None` when nothing but noise is left.
#[must_use]
pub fn tidy_transcript(raw: &str) -> Option<String> {
    let stripped = strip_noise_markers(raw);
    let mut tokens: Vec<String> = Vec::new();
    let mut prev: Option<String> = None;
    let mut prev_ended_sentence = false;

    for token in stripped.split_whitespace() {
        let core = trim_edge_punctuation(token);
        if core.is_empty() {
            // Stray punctuation joins the previous word.
            if let Some(last) = tokens.last_mut()
                && token
                    .chars()
                    .all(|c| matches!(c, '.' | ',' | '?' | '!' | ';' | ':'))
            {
                last.push_str(token);
                prev_ended_sentence = last.ends_with(['.', '?', '!']);
            }
            continue;
        }
        let lower = core.to_lowercase();
        if FILLER_TOKENS.contains(&lower.as_str()) {
            continue;
        }
        if !prev_ended_sentence && !is_number_token(&lower) && prev.as_deref() == Some(&lower) {
            // Keep the repeat's trailing punctuation if the first lacked it.
            if let Some(last) = tokens.last_mut()
                && let Some(trailing) = token.strip_prefix(core)
                && !trailing.is_empty()
                && !last.ends_with(trailing)
            {
                last.push_str(trailing);
                prev_ended_sentence = last.ends_with(['.', '?', '!']);
            }
            continue;
        }
        let token = if tokens.is_empty() {
            token.trim_start_matches([',', ';', ':', '-'])
        } else {
            token
        };
        if token.is_empty() {
            continue;
        }
        prev_ended_sentence = token.ends_with(['.', '?', '!']);
        prev = Some(lower);
        tokens.push(token.to_owned());
    }

    let joined = normalize_punctuation_spacing(&tokens.join(" "));
    let trimmed = joined.trim();
    if !trimmed.chars().any(char::is_alphanumeric) {
        return None;
    }
    let mut result = capitalize_sentences(trimmed);
    if !result.ends_with(['.', '?', '!']) {
        result.push('.');
    }
    Some(result)
}

/// Normalizes a spoken trading command.
///
/// - Spoken symbols and spelled letters become tickers, case-insensitively and only on whole
///   words: `micro e s` / `m e s` → `MES`, `e mini s and p` / `e s` → `ES`, `micro nasdaq` /
///   `m n q` → `MNQ`, `n q` → `NQ`, `micro dow` / `m y m` → `MYM`, `y m` → `YM`,
///   `micro russell` / `m two k` → `M2K`, `r t y` → `RTY`, `micro crude` / `m c l` → `MCL`,
///   `c l` → `CL`, `micro gold` / `m g c` → `MGC`, `g c` → `GC`.
/// - Spoken numbers become digits: `ten` → `10`, `seventy seven hundred` → `7700`,
///   `point two five` → `.25`; after a price word (`at`, `limit`, `stop`, ...) price idioms too:
///   `sixty forty eight fifty` → `6048.50`, `sixty forty eight quarter` → `6048.25`, and a
///   run-together `604850` → `6048.50`. Elsewhere side-by-side numbers stay apart
///   (`ten ten` → `10 10`), so a stutter never inflates a quantity.
/// - Spoken chart studies and levels become their labels ([`LEVEL_PHRASES`]): `v wap` /
///   `vee wap` → `VWAP`, `e m a` → `EMA`, `p d h` → `PDH`, `v a l` → `VAL`, `d d` / `dee dee` →
///   `DD`, `r i` → `RI`, `m h p` → `MHP`, `half gap` → `HG`, and so on.
/// - A spoken sign before a band multiplier is written compactly: `minus half r i` → `-0.5 RI`,
///   `plus one r i` → `+1 RI`, `minus two sigma` → `-2sd`. A sign before anything else
///   (`VWAP minus 2 points`) is left as spoken.
/// - Numbers already in digits keep their value and sign (`+0.5`); grouping commas go
///   (`$7,700` → `$7700`).
/// - Noise markers, fillers, stutters and edge punctuation go; no trailing period is added.
///
/// Returns `None` when nothing is left.
#[must_use]
pub fn tidy_trading_command(raw: &str) -> Option<String> {
    let stripped = strip_noise_markers(raw);
    let mut words: Vec<Word> = Vec::new();
    for token in stripped.split_whitespace() {
        for piece in split_command_token(token) {
            if FILLER_TOKENS.contains(&piece.lower.as_str()) {
                continue;
            }
            // `d d` / `dee dee` is the DD band, not a stutter.
            let stutter = words.last().is_some_and(|last| {
                last.lower == piece.lower
                    && !is_number_token(&piece.lower)
                    && !matches!(piece.lower.as_str(), "d" | "dee")
            });
            if !stutter {
                words.push(piece);
            }
        }
    }
    let mut words = replace_symbols(words);
    fix_order_verb(&mut words);
    let words = replace_levels(words);
    let quarter_tick_index = words
        .iter()
        .any(|w| w.symbol && QUARTER_TICK_INDEX_SYMBOLS.contains(&w.text.as_str()));
    let mut out = signed_multipliers(replace_numbers(&words));
    if quarter_tick_index {
        split_run_together_prices(&mut out);
    }
    let joined = out
        .iter()
        .map(|o| o.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    joined.chars().any(char::is_alphanumeric).then_some(joined)
}

/// One word of a command: its text as spoken (or as rewritten) and its lower-case form.
#[derive(Debug, Clone)]
struct Word {
    text: String,
    lower: String,
    /// A ticker produced by [`replace_symbols`]: never read as a number word.
    symbol: bool,
    /// Digits written with grouping commas (`$102,550`): a formatted number, never a
    /// run-together price.
    grouped: bool,
}

impl Word {
    fn new(text: String) -> Self {
        let lower = text.to_lowercase();
        Self {
            text,
            lower,
            symbol: false,
            grouped: false,
        }
    }
}

/// One word of the normalized command.
#[derive(Debug, Clone)]
struct Out {
    text: String,
    /// Six (or any number of) digits exactly as the speech engine wrote them, with no grouping
    /// comma and not built from spoken number words: the only kind of token
    /// [`split_run_together_prices`] may read as a run-together price.
    raw_digits: bool,
}

impl Out {
    fn new(text: String) -> Self {
        Self {
            text,
            raw_digits: false,
        }
    }
}

/// Splits one whitespace token into command words: edge punctuation trimmed (`$` kept), digit
/// grouping commas removed, dotted letters joined (`E.S.` → `ES`), and hyphenated words split
/// (`e-mini` → `e`, `mini`).
fn split_command_token(token: &str) -> Vec<Word> {
    // Strip outer wrapper punctuation (`(-10)`, `"-7700"`) before inspecting any leading sign,
    // including Unicode minus (`\u{2212}`) and signed currency (`-$7,700`, `$-7,700`).
    let is_sign = |c: char| matches!(c, '+' | '-' | '\u{2212}');
    let inner = token
        .trim_start_matches(|c: char| !c.is_alphanumeric() && !is_sign(c) && c != '$' && c != '.')
        .trim_end_matches(|c: char| !c.is_alphanumeric() && c != '%');
    let mut seen_minus = false;
    let mut seen_plus = false;
    let mut prefix_bytes = 0;
    for c in inner.chars() {
        match c {
            '-' | '\u{2212}' => {
                seen_minus = true;
                prefix_bytes += c.len_utf8();
            }
            '+' => {
                seen_plus = true;
                prefix_bytes += 1;
            }
            '$' => {
                prefix_bytes += 1;
            }
            _ => break,
        }
    }
    let after_prefix = &inner[prefix_bytes..];
    let starts_with_num = after_prefix
        .strip_prefix('.')
        .unwrap_or(after_prefix)
        .starts_with(|c: char| c.is_ascii_digit());
    let (sign, trimmed) = if (seen_minus || seen_plus) && starts_with_num {
        // When signed (`-$7,700`, `$-7,700`, `-7700`, `+0.5`), emit `-` or `+` directly on the
        // number (dropping any `$` between the sign and digits so downstream tokenizers keep `-`
        // attached to the digits).
        (Some(if seen_minus { "-" } else { "+" }), after_prefix)
    } else {
        (
            None,
            inner.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '$' && c != '.'),
        )
    };
    // A leading dot only belongs to a decimal (`.25`).
    let trimmed =
        if trimmed.starts_with('.') && !trimmed[1..].starts_with(|c: char| c.is_ascii_digit()) {
            trimmed.trim_start_matches('.')
        } else {
            trimmed
        };
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.chars().any(|c| c.is_ascii_digit()) {
        let digits = strip_digit_grouping(trimmed);
        let grouped = digits.len() != trimmed.len();
        let mut word = Word::new(format!("{}{digits}", sign.unwrap_or_default()));
        word.grouped = grouped;
        return vec![word];
    }
    if is_dotted_letters(trimmed) {
        return vec![Word::new(trimmed.replace('.', ""))];
    }
    trimmed
        .split('-')
        .filter(|part| !part.is_empty())
        .map(|part| Word::new(part.to_owned()))
        .collect()
}

/// `7,700` → `7700`, `$6,048.50` → `$6048.50`: commas between digits go.
fn strip_digit_grouping(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    let mut out = String::with_capacity(token.len());
    for (i, &c) in chars.iter().enumerate() {
        let between_digits = c == ','
            && i > 0
            && chars[i - 1].is_ascii_digit()
            && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        if !between_digits {
            out.push(c);
        }
    }
    out
}

/// `e.s`, `M.E.S.`: single letters separated by dots.
fn is_dotted_letters(token: &str) -> bool {
    token.contains('.')
        && token
            .split('.')
            .filter(|part| !part.is_empty())
            .all(|part| part.chars().count() == 1 && part.chars().all(char::is_alphabetic))
}

/// Tickers this normalizer knows, as single words (`mes` → `MES`).
const SYMBOLS: [&str; 12] = [
    "MES", "ES", "MNQ", "NQ", "MYM", "YM", "M2K", "RTY", "MCL", "CL", "MGC", "GC",
];

/// Spoken forms of the tickers, as lower-case word sequences. Longest forms are tried first.
const SYMBOL_PHRASES: &[(&[&str], &str)] = &[
    (&["micro", "e", "mini", "s", "and", "p"], "MES"),
    (&["micro", "e", "mini", "s&p"], "MES"),
    (&["micro", "s", "and", "p"], "MES"),
    (&["micro", "e", "s"], "MES"),
    (&["micro", "es"], "MES"),
    (&["micro", "s&p"], "MES"),
    (&["m", "e", "s"], "MES"),
    (&["e", "mini", "s", "and", "p"], "ES"),
    (&["emini", "s", "and", "p"], "ES"),
    (&["e", "mini", "s&p"], "ES"),
    (&["e", "s"], "ES"),
    (&["micro", "nasdaq"], "MNQ"),
    (&["micro", "n", "q"], "MNQ"),
    (&["micro", "nq"], "MNQ"),
    (&["m", "n", "q"], "MNQ"),
    (&["e", "mini", "nasdaq"], "NQ"),
    (&["n", "q"], "NQ"),
    (&["micro", "dow"], "MYM"),
    (&["micro", "ym"], "MYM"),
    (&["m", "y", "m"], "MYM"),
    (&["e", "mini", "dow"], "YM"),
    (&["y", "m"], "YM"),
    (&["micro", "russell"], "M2K"),
    (&["m", "two", "k"], "M2K"),
    (&["m", "2", "k"], "M2K"),
    (&["m", "2k"], "M2K"),
    (&["e", "mini", "russell"], "RTY"),
    (&["r", "t", "y"], "RTY"),
    (&["micro", "crude"], "MCL"),
    (&["m", "c", "l"], "MCL"),
    (&["c", "l"], "CL"),
    (&["micro", "gold"], "MGC"),
    (&["m", "g", "c"], "MGC"),
    (&["g", "c"], "GC"),
];

fn symbol_word(symbol: &str) -> Word {
    Word {
        text: symbol.to_owned(),
        lower: symbol.to_lowercase(),
        symbol: true,
        grouped: false,
    }
}

fn replace_symbols(words: Vec<Word>) -> Vec<Word> {
    replace_phrases(words, SYMBOL_PHRASES, |lower| {
        SYMBOLS
            .iter()
            .find(|s| s.eq_ignore_ascii_case(lower))
            .copied()
    })
}

/// Spoken chart studies, session and profile levels and band names, as lower-case word
/// sequences. Longest forms are tried first. Only whole, adjacent words match, so `d d` is DD but
/// `did` and `dead` are untouched.
const LEVEL_PHRASES: &[(&[&str], &str)] = &[
    (&["v", "w", "a", "p"], "VWAP"),
    (&["vee", "w", "a", "p"], "VWAP"),
    (&["v", "wap"], "VWAP"),
    (&["vee", "wap"], "VWAP"),
    (&["e", "m", "a"], "EMA"),
    (&["s", "m", "a"], "SMA"),
    (&["w", "m", "a"], "WMA"),
    (&["p", "d", "h"], "PDH"),
    (&["p", "d", "l"], "PDL"),
    (&["p", "d", "c"], "PDC"),
    (&["o", "n", "h"], "ONH"),
    (&["o", "n", "l"], "ONL"),
    (&["o", "r", "h"], "ORH"),
    (&["o", "r", "l"], "ORL"),
    (&["r", "t", "h"], "RTH"),
    (&["e", "t", "h"], "ETH"),
    (&["v", "p", "o", "c"], "POC"),
    (&["p", "o", "c"], "POC"),
    (&["v", "a", "h"], "VAH"),
    (&["v", "a", "l"], "VAL"),
    (&["d", "d"], "DD"),
    (&["dee", "dee"], "DD"),
    (&["r", "i"], "RI"),
    (&["s", "d"], "SD"),
    (&["o", "v", "n", "m", "h", "p"], "OVNMHP"),
    (&["o", "v", "n", "h", "p"], "OVNHP"),
    (&["overnight", "m", "h", "p"], "OVNMHP"),
    (&["overnight", "mhp"], "OVNMHP"),
    (&["ovn", "m", "h", "p"], "OVNMHP"),
    (&["ovn", "mhp"], "OVNMHP"),
    (&["overnight", "h", "p"], "OVNHP"),
    (&["overnight", "hp"], "OVNHP"),
    (&["ovn", "h", "p"], "OVNHP"),
    (&["ovn", "hp"], "OVNHP"),
    (&["dynamic", "m", "h", "p"], "Dyn MHP"),
    (&["dyn", "m", "h", "p"], "Dyn MHP"),
    (&["dynamic", "mhp"], "Dyn MHP"),
    (&["dyn", "mhp"], "Dyn MHP"),
    (&["dynamic", "h", "p"], "Dyn HP"),
    (&["dyn", "h", "p"], "Dyn HP"),
    (&["dynamic", "hp"], "Dyn HP"),
    (&["dyn", "hp"], "Dyn HP"),
    (&["m", "h", "p"], "MHP"),
    (&["h", "p"], "HP"),
    (&["h", "g"], "HG"),
    (&["half", "gap"], "HG"),
];

/// Level labels an engine may already write as one word (`vwap`, `Ema`, `D.D.`), matched
/// case-insensitively.
const LEVEL_WORDS: [&str; 24] = [
    "VWAP", "EMA", "SMA", "WMA", "PDH", "PDL", "PDC", "ONH", "ONL", "ORH", "ORL", "RTH", "ETH",
    "POC", "VAH", "VAL", "DD", "RI", "SD", "HP", "MHP", "OVNHP", "OVNMHP", "HG",
];

fn replace_levels(words: Vec<Word>) -> Vec<Word> {
    replace_phrases(words, LEVEL_PHRASES, |lower| match lower {
        "vpoc" => Some("POC"),
        _ => LEVEL_WORDS
            .iter()
            .find(|l| l.eq_ignore_ascii_case(lower))
            .copied(),
    })
}

/// Replaces each longest matching phrase (two or more words) with its label, then each single
/// word `single` maps. Replaced words are never read as number words. Words already replaced by
/// an earlier pass are left alone.
fn replace_phrases(
    words: Vec<Word>,
    phrases: &[(&[&str], &'static str)],
    single: impl Fn(&str) -> Option<&'static str>,
) -> Vec<Word> {
    let max_len = phrases.iter().map(|(p, _)| p.len()).max().unwrap_or(1);
    let mut out = Vec::with_capacity(words.len());
    let mut i = 0;
    'words: while i < words.len() {
        for len in (2..=max_len.min(words.len() - i)).rev() {
            let window = &words[i..i + len];
            if let Some((_, label)) = phrases.iter().find(|(phrase, _)| {
                phrase.len() == len
                    && phrase
                        .iter()
                        .zip(window)
                        .all(|(p, w)| !w.symbol && *p == w.lower)
            }) {
                out.push(symbol_word(label));
                i += len;
                continue 'words;
            }
        }
        let word = &words[i];
        match single(&word.lower).filter(|_| !word.symbol) {
            Some(label) => out.push(symbol_word(label)),
            None => out.push(word.clone()),
        }
        i += 1;
    }
    out
}

/// Band units a signed multiplier may scale.
const BAND_UNITS: [&str; 7] = ["ri", "sd", "sigma", "sigmas", "σ", "band", "bands"];

/// `minus half RI` → `-0.5 RI`, `plus 1 RI` → `+1 RI`, `minus 2 sigma` / `minus 2 SD` → `-2sd`:
/// a spoken sign, then a multiplier (a number or `half`), then a band unit ([`BAND_UNITS`]).
/// Anything else after a sign (`VWAP minus 2 points`) is left as spoken.
fn signed_multipliers(out: Vec<Out>) -> Vec<Out> {
    let mut result = Vec::with_capacity(out.len());
    let mut i = 0;
    while i < out.len() {
        if let [sign, magnitude, unit, ..] = &out[i..]
            && let Some(sign) = spoken_sign(&sign.text)
            && let Some(magnitude) = multiplier(&magnitude.text)
            && BAND_UNITS.contains(&unit.text.to_lowercase().as_str())
        {
            match unit.text.to_lowercase().as_str() {
                "sd" | "sigma" | "sigmas" | "σ" => {
                    result.push(Out::new(format!("{sign}{magnitude}sd")));
                }
                _ => {
                    result.push(Out::new(format!("{sign}{magnitude}")));
                    result.push(Out::new(unit.text.clone()));
                }
            }
            i += 3;
            continue;
        }
        result.push(out[i].clone());
        i += 1;
    }
    result
}

fn spoken_sign(text: &str) -> Option<char> {
    match text.to_lowercase().as_str() {
        "plus" | "positive" => Some('+'),
        "minus" | "negative" => Some('-'),
        _ => None,
    }
}

/// A band multiplier written plainly: `half` / `.5` / `0.50` → `0.5`, `1` → `1`, `1.50` → `1.5`.
fn multiplier(text: &str) -> Option<String> {
    if text.eq_ignore_ascii_case("half") {
        return Some("0.5".to_owned());
    }
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    if (int.is_empty() && frac.is_empty()) || !digits(int) || !digits(frac) {
        return None;
    }
    let int = int.trim_start_matches('0');
    let int = if int.is_empty() { "0" } else { int };
    let frac = frac.trim_end_matches('0');
    Some(if frac.is_empty() {
        int.to_owned()
    } else {
        format!("{int}.{frac}")
    })
}

/// What a number word is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumWord {
    /// `zero`..`nine` (and `oh` inside a number).
    Ones(u64),
    /// `ten`..`nineteen`.
    Teen(u64),
    /// `twenty`..`ninety`.
    Tens(u64),
    /// `hundred`, `thousand`, `million`.
    Scale(u64),
}

fn num_word(lower: &str) -> Option<NumWord> {
    if let Some(i) = ONES.iter().position(|w| *w == lower) {
        return Some(NumWord::Ones(i as u64));
    }
    if let Some(i) = TEENS.iter().position(|w| *w == lower) {
        return Some(NumWord::Teen(10 + i as u64));
    }
    if let Some(i) = TENS.iter().position(|w| *w == lower) {
        return Some(NumWord::Tens(20 + 10 * i as u64));
    }
    SCALES
        .iter()
        .find(|(w, _)| *w == lower)
        .map(|(_, v)| NumWord::Scale(*v))
}

fn word_num(word: &Word) -> Option<NumWord> {
    if word.symbol {
        None
    } else {
        num_word(&word.lower)
    }
}

/// Inside a number, `oh` is a zero when a number word follows the run of `oh`s
/// (`sixty oh five`, `point oh oh five`), or, after a price word, when two or more `oh`s end it
/// (`at twenty one oh oh` → `2100`). In `two, oh wait, three` it is just "oh".
/// `following` is every word after `word`; `after_oh` is whether the word before it was an `oh`
/// already read as zero.
fn word_num_in_run(
    word: &Word,
    following: &[Word],
    price: bool,
    after_oh: bool,
) -> Option<NumWord> {
    if word.symbol || word.lower != "oh" {
        return word_num(word);
    }
    let ohs = following.iter().take_while(|w| w.lower == "oh").count();
    let number_follows = following.get(ohs).and_then(word_num).is_some();
    (number_follows || (price && (ohs >= 1 || after_oh))).then_some(NumWord::Ones(0))
}

/// `by ten MES` → `buy ten MES`, `cell two` → `sell two`: a homophone of the order verb at the
/// start, when a quantity or a ticker follows.
fn fix_order_verb(words: &mut [Word]) {
    let [first, second, ..] = words else {
        return;
    };
    let order_follows = second.symbol
        || word_num(second).is_some()
        || second
            .lower
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit());
    let verb = match first.lower.as_str() {
        "by" | "bye" => "buy",
        "cell" => "sell",
        _ => return,
    };
    if order_follows {
        let capital = first.text.starts_with(char::is_uppercase);
        let mut text = verb.to_owned();
        if capital {
            text[..1].make_ascii_uppercase();
        }
        *first = Word::new(text);
    }
}

/// Words after which a number is a price.
const PRICE_WORDS: [&str; 7] = ["at", "@", "limit", "stop", "price", "target", "to"];

/// Tickers quoted in four integer digits with quarter-point ticks (`6048.25`): the only ones whose
/// run-together six digits ([`split_run_together_prices`]) are read as a price.
const QUARTER_TICK_INDEX_SYMBOLS: [&str; 2] = ["ES", "MES"];

/// Sizing and clause words that make a bare `quarter` / `half` after a number something other
/// than a fraction of a price (`half position`, `half now`).
const NOT_A_FRACTION_FOLLOWERS: [&str; 12] = [
    "position",
    "positions",
    "size",
    "lot",
    "lots",
    "contract",
    "contracts",
    "off",
    "now",
    "here",
    "share",
    "shares",
];

/// Speech engines that format numbers themselves write `sixty forty eight fifty` as `604850`.
/// Called only when the command names an ES or MES contract
/// ([`QUARTER_TICK_INDEX_SYMBOLS`]): after a price word, six raw digits starting `2`..`9` and
/// ending in a quarter (`25`, `50`, `75`) become `6048.50`. Endings of `00` are left alone
/// (`604800` is as likely a real number), and so is every number written with grouping commas
/// (`$102,550`) or built from spoken words: a six-digit price of another instrument is never
/// divided by 100.
fn split_run_together_prices(out: &mut [Out]) {
    for i in 1..out.len() {
        if !PRICE_WORDS.contains(&out[i - 1].text.to_lowercase().as_str()) || !out[i].raw_digits {
            continue;
        }
        let token = &out[i].text;
        let digits = token.strip_prefix('$').unwrap_or(token);
        if digits.len() == 6
            && digits.chars().all(|c| c.is_ascii_digit())
            && matches!(digits.as_bytes()[0], b'2'..=b'9')
            && matches!(&digits[4..], "25" | "50" | "75")
        {
            let dollar = if token.starts_with('$') { "$" } else { "" };
            out[i] = Out::new(format!("{dollar}{}.{}", &digits[..4], &digits[4..]));
        }
    }
}

fn is_price_word(out: &[Out]) -> bool {
    out.last()
        .is_some_and(|prev| PRICE_WORDS.contains(&prev.text.to_lowercase().as_str()))
}

fn is_plain_integer(text: &str) -> bool {
    let digits = text.strip_prefix('$').unwrap_or(text);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn replace_numbers(words: &[Word]) -> Vec<Out> {
    let mut out: Vec<Out> = Vec::with_capacity(words.len());
    let mut i = 0;
    while i < words.len() {
        let word = &words[i];
        let starts_point = !word.symbol
            && word.lower == "point"
            && words
                .get(i + 1)
                .and_then(|next| word_num_in_run(next, &words[i + 2..], false, false))
                .is_some();
        let price = is_price_word(&out);
        if word_num(word).is_none() && !starts_point {
            // Digits already: a spoken decimal or fraction may follow (`6048 point five`).
            if is_plain_integer(&word.text) {
                let (suffix, used) = decimal_suffix(&words[i + 1..], price);
                out.push(Out {
                    raw_digits: suffix.is_empty() && !word.grouped,
                    text: format!("{}{suffix}", word.text),
                });
                i += 1 + used;
            } else {
                out.push(Out::new(word.text.clone()));
                i += 1;
            }
            continue;
        }
        // Collect the run of number words (with `and` only right after a scale word).
        // `ends[k]` is the word index just past `ints[k]`.
        let start = i;
        let mut end = i;
        let mut ints: Vec<NumWord> = Vec::new();
        let mut ends: Vec<usize> = Vec::new();
        if !starts_point {
            while end < words.len() {
                let w = &words[end];
                if let Some(n) = word_num_in_run(
                    w,
                    &words[end + 1..],
                    price,
                    end > start && words[end - 1].lower == "oh",
                )
                .filter(|_| end > start || w.lower != "oh")
                {
                    ints.push(n);
                    end += 1;
                    ends.push(end);
                } else if w.lower == "and"
                    && matches!(ints.last(), Some(NumWord::Scale(_)))
                    && words.get(end + 1).and_then(word_num).is_some()
                {
                    end += 1;
                } else {
                    break;
                }
            }
        }
        let integer = if ints.is_empty() {
            String::new()
        } else if let Some(integer) = spoken_integer(&ints, price) {
            integer
        } else {
            // Not one number: a stutter or a correction (`five hundred five hundred`,
            // `two thousand five million`). Read the longest leading number that the next word
            // does not extend, and start again after it, so a repeat never merges into one
            // inflated quantity. With none, keep the words as spoken.
            if let Some((k, head)) = (1..ints.len()).rev().find_map(|k| {
                if matches!(ints[k], NumWord::Scale(_)) {
                    return None;
                }
                spoken_integer(&ints[..k], price).map(|head| (k, head))
            }) {
                out.push(Out::new(head));
                i = ends[k - 1];
            } else {
                out.extend(words[start..end].iter().map(|w| Out::new(w.text.clone())));
                i = end;
            }
            continue;
        };
        // `X Y Z` price idiom: the last pair is already the decimal part.
        let has_decimal = integer.contains('.');
        let (suffix, used) = if has_decimal {
            (String::new(), 0)
        } else {
            // `three quarters` after a price: the `three` belongs to the fraction.
            if ints.len() > 1
                && ints.last() == Some(&NumWord::Ones(3))
                && words.get(end).is_some_and(|w| w.lower == "quarters")
                && let Some(head) = spoken_integer(&ints[..ints.len() - 1], price)
                && !head.contains('.')
            {
                out.push(Out::new(format!("{head}.75")));
                i = end + 1;
                continue;
            }
            decimal_suffix(&words[end..], price)
        };
        if integer.is_empty() && suffix.is_empty() {
            out.push(Out::new(word.text.clone()));
            i += 1;
            continue;
        }
        out.push(Out::new(format!("{integer}{suffix}")));
        i = end + used;
    }
    out
}

/// A spoken decimal or fraction right after a number: `point two five` → `.25`,
/// `and a quarter` → `.25`, `and a half` → `.50`. A bare `quarter` / `half` is a fraction only
/// after a price word (`price`) and not before a sizing or clause word: `at 6048 quarter` →
/// `6048.25`, but `sell 10 half now` and `at 7700 half position` keep their words. Returns the
/// suffix and the words used.
fn decimal_suffix(rest: &[Word], price: bool) -> (String, usize) {
    let lower = |k: usize| rest.get(k).map(|w| w.lower.as_str());
    if lower(0) == Some("point") {
        let mut digits = String::new();
        let mut k = 1;
        while let Some(n) = rest
            .get(k)
            .and_then(|w| word_num_in_run(w, &rest[k + 1..], false, false))
        {
            match n {
                NumWord::Ones(d) => digits.push_str(&d.to_string()),
                NumWord::Teen(v) => digits.push_str(&v.to_string()),
                NumWord::Tens(v) => {
                    // `point twenty five` → `.25`.
                    if let Some(NumWord::Ones(d)) = rest.get(k + 1).and_then(word_num)
                        && d > 0
                    {
                        digits.push_str(&(v + d).to_string());
                        k += 1;
                    } else {
                        digits.push_str(&v.to_string());
                    }
                }
                NumWord::Scale(_) => break,
            }
            k += 1;
        }
        return if digits.is_empty() {
            (String::new(), 0)
        } else {
            (format!(".{digits}"), k)
        };
    }
    let mut k = 0;
    if lower(k) == Some("and") {
        k += 1;
    }
    if matches!(lower(k), Some("a" | "an")) {
        k += 1;
    }
    let bare = k == 0;
    if bare && (!price || lower(1).is_some_and(|next| NOT_A_FRACTION_FOLLOWERS.contains(&next))) {
        return (String::new(), 0);
    }
    match lower(k) {
        Some("quarter") => (".25".to_owned(), k + 1),
        Some("half") => (".50".to_owned(), k + 1),
        _ => (String::new(), 0),
    }
}

/// The digits for a run of integer number words, or `None` if the run is not a number.
///
/// With a scale word it must be a well-formed cardinal (`seventy seven hundred` → `7700`,
/// `two thousand and five` → `2005`); after a price word ([`PRICE_WORDS`]) the spoken thousands
/// shorthand of five-digit futures prices is read too (`twenty one five hundred` → `21500`,
/// `forty two five hundred fifty` → `42550`). Without a scale word, after a price word, it is
/// read the way prices are spoken: two-digit
/// groups side by side (`sixty forty eight` → `6048`, `one twenty five` → `125`, `five five five`
/// → `555`), and with three or more two-digit groups the last is the decimal part
/// (`sixty forty eight fifty` → `6048.50`). Anywhere else each group stays its own number
/// (`buy ten ten` → `buy 10 10`).
fn spoken_integer(words: &[NumWord], price: bool) -> Option<String> {
    if words.iter().any(|w| matches!(w, NumWord::Scale(_))) {
        return cardinal(words)
            .or_else(|| price.then(|| thousands_shorthand(words)).flatten())
            .map(|v| v.to_string());
    }
    // (value, width, open: a `Tens` still waiting for its ones)
    let mut groups: Vec<(u64, usize, bool)> = Vec::new();
    for &w in words {
        match w {
            NumWord::Ones(d) => match groups.last_mut() {
                Some((v, _, open @ true)) if d > 0 => {
                    *v += d;
                    *open = false;
                }
                _ => groups.push((d, 1, false)),
            },
            NumWord::Teen(v) => groups.push((v, 2, false)),
            NumWord::Tens(v) => groups.push((v, 2, true)),
            NumWord::Scale(_) => return None,
        }
    }
    let [(first, ..), rest @ ..] = groups.as_slice() else {
        return None;
    };
    if rest.is_empty() {
        return Some(first.to_string());
    }
    if !price {
        // Outside a price, side-by-side groups are separate numbers (`ten ten` is a stutter, not
        // 1010): never inflate an order quantity.
        return Some(
            groups
                .iter()
                .map(|(v, ..)| v.to_string())
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    let joined = |groups: &[(u64, usize, bool)]| -> String {
        groups
            .iter()
            .enumerate()
            .map(|(i, (v, width, _))| {
                if i == 0 {
                    v.to_string()
                } else {
                    format!("{v:0width$}")
                }
            })
            .collect()
    };
    if groups.len() >= 3 && groups.iter().all(|(_, width, _)| *width == 2) {
        let (last, head) = groups.split_last()?;
        return Some(format!("{}.{:02}", joined(head), last.0));
    }
    Some(joined(&groups))
}

/// The spoken thousands shorthand of a five-digit price: a two-digit group `10`..`99`, then
/// `<1..9> hundred [<1..99>]` (`twenty one five hundred` → `21500`, `forty two five hundred
/// fifty` → `42550`).
fn thousands_shorthand(words: &[NumWord]) -> Option<u64> {
    let (prefix, rest) = match words {
        [NumWord::Tens(t), NumWord::Ones(d), rest @ ..] if *d > 0 => (t + d, rest),
        [NumWord::Tens(t) | NumWord::Teen(t), rest @ ..] => (*t, rest),
        _ => return None,
    };
    if !matches!(rest, [NumWord::Ones(1..=9), NumWord::Scale(100), ..]) {
        return None;
    }
    let tail = cardinal(rest).filter(|v| *v < 1_000)?;
    prefix.checked_mul(1_000)?.checked_add(tail)
}

/// A well-formed English cardinal with scale words. `hundred` multiplies only `1`..`99` once per
/// group, and the big scales only descend (`million` then `thousand`), so a repeated or stuttered
/// scale (`five hundred five hundred`, `one thousand one thousand`, `two thousand five million`)
/// is not a number.
fn cardinal(words: &[NumWord]) -> Option<u64> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Last {
        None,
        Ones,
        Teen,
        Tens,
        Hundred,
        Big,
    }
    let mut total: u64 = 0;
    let mut current: u64 = 0;
    let mut last = Last::None;
    let mut seen_hundred = false;
    let mut last_big_scale = u64::MAX;
    for &w in words {
        last = match (w, last) {
            (NumWord::Ones(d), Last::None | Last::Tens | Last::Hundred | Last::Big) => {
                current += d;
                Last::Ones
            }
            (NumWord::Teen(v), Last::None | Last::Hundred | Last::Big) => {
                current += v;
                Last::Teen
            }
            (NumWord::Tens(v), Last::None | Last::Hundred | Last::Big) => {
                current += v;
                Last::Tens
            }
            (NumWord::Scale(100), Last::Ones | Last::Teen | Last::Tens)
                if !seen_hundred && current > 0 && current < 100 =>
            {
                current *= 100;
                seen_hundred = true;
                Last::Hundred
            }
            (NumWord::Scale(scale), Last::Ones | Last::Teen | Last::Tens | Last::Hundred)
                if scale > 100 && scale < last_big_scale && current > 0 =>
            {
                total = total.checked_add(current.checked_mul(scale)?)?;
                current = 0;
                seen_hundred = false;
                last_big_scale = scale;
                Last::Big
            }
            _ => return None,
        };
    }
    total.checked_add(current)
}

fn is_number_token(lower: &str) -> bool {
    lower.chars().any(|c| c.is_ascii_digit())
        || num_word(lower).is_some()
        || lower == "oh"
        || lower == "point"
}

fn strip_noise_markers(input: &str) -> String {
    let mut out = input.to_owned();
    if !out.contains(['[', '(', '<']) {
        return out;
    }
    for marker in NOISE_MARKERS {
        while let Some(pos) = out.to_ascii_lowercase().find(marker) {
            out.replace_range(pos..pos + marker.len(), " ");
        }
    }
    out
}

fn trim_edge_punctuation(token: &str) -> &str {
    token.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '-')
}

fn normalize_punctuation_spacing(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, ',' | '.' | '?' | '!' | ';' | ':') && out.ends_with(' ') {
            out.pop();
        }
        out.push(ch);
    }
    out
}

/// Capitalizes the first letter, and any letter after `.`, `?` or `!` followed by whitespace, so
/// decimals (`3.5`), e-mail addresses and `p.m.` are left alone.
fn capitalize_sentences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut capitalize_next = true;
    let mut saw_terminal = false;
    for ch in input.chars() {
        if capitalize_next && ch.is_alphabetic() {
            out.extend(ch.to_uppercase());
            capitalize_next = false;
            saw_terminal = false;
            continue;
        }
        out.push(ch);
        if matches!(ch, '.' | '?' | '!') {
            saw_terminal = true;
        } else if ch.is_whitespace() {
            if saw_terminal {
                capitalize_next = true;
                saw_terminal = false;
            }
        } else {
            saw_terminal = false;
            if ch.is_alphanumeric() {
                // "5 mm wide": a leading number starts the sentence.
                capitalize_next = false;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(raw: &str) -> String {
        tidy_trading_command(raw).unwrap_or_default()
    }

    #[test]
    fn noise_and_filler_only_is_nothing() {
        for raw in [
            "",
            "  \t\n ",
            "[BLANK_AUDIO]",
            "  [MUSIC]  [BLANK_AUDIO] ",
            "uh",
            "um, uh...",
            "(silence) hmm",
            "<|nospeech|>",
        ] {
            assert_eq!(tidy_transcript(raw), None, "{raw:?}");
            assert_eq!(tidy_trading_command(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn dictation_is_cleaned_deterministically() {
        assert_eq!(
            tidy_transcript("  um,   we we   need to   ship the the build  [BLANK_AUDIO] ")
                .as_deref(),
            Some("We need to ship the build.")
        );
        assert_eq!(
            tidy_transcript("hello , world ! how are you ?").as_deref(),
            Some("Hello, world! How are you?")
        );
        assert_eq!(
            tidy_transcript("uh, remind me to check the open orders").as_deref(),
            Some("Remind me to check the open orders.")
        );
    }

    #[test]
    fn numbers_abbreviations_and_sentence_repeats_survive() {
        for (raw, want) in [
            ("dial 5 5 5 now", "Dial 5 5 5 now."),
            ("code is five five five", "Code is five five five."),
            ("split it fifty fifty", "Split it fifty fifty."),
            (
                "counts are 1,000 1,000 today",
                "Counts are 1,000 1,000 today.",
            ),
            ("I sold. Sold again", "I sold. Sold again."),
            ("take mom to the ER", "Take mom to the ER."),
            ("5 mm wide", "5 mm wide."),
            ("rate is 3.5 percent", "Rate is 3.5 percent."),
            (
                "email bob@example.com today",
                "Email bob@example.com today.",
            ),
            ("meet at 5 p.m.", "Meet at 5 p.m."),
        ] {
            assert_eq!(tidy_transcript(raw).as_deref(), Some(want), "{raw:?}");
        }
    }

    #[test]
    fn spoken_tickers_become_symbols() {
        for (raw, want) in [
            ("buy micro e s", "buy MES"),
            ("buy m e s", "buy MES"),
            ("Buy Micro E S.", "Buy MES"),
            ("buy M.E.S.", "buy MES"),
            ("buy mes", "buy MES"),
            ("buy e mini s and p", "buy ES"),
            ("buy e-mini S&P", "buy ES"),
            ("buy e s", "buy ES"),
            ("chart micro nasdaq", "chart MNQ"),
            ("chart micro n q", "chart MNQ"),
            ("chart m n q", "chart MNQ"),
            ("chart n q", "chart NQ"),
            ("chart micro dow", "chart MYM"),
            ("chart m y m", "chart MYM"),
            ("chart y m", "chart YM"),
            ("chart micro russell", "chart M2K"),
            ("chart m two k", "chart M2K"),
            ("chart m 2 k", "chart M2K"),
            ("chart r t y", "chart RTY"),
            ("chart micro crude", "chart MCL"),
            ("chart m c l", "chart MCL"),
            ("chart c l", "chart CL"),
            ("chart micro gold", "chart MGC"),
            ("chart m g c", "chart MGC"),
            ("chart g c", "chart GC"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn letters_inside_words_are_never_tickers() {
        assert_eq!(cmd("close messages"), "close messages");
        assert_eq!(cmd("show gold chart"), "show gold chart");
        assert_eq!(cmd("yes"), "yes");
        assert_eq!(cmd("Escape"), "Escape");
    }

    #[test]
    fn spoken_quantities_and_prices_become_digits() {
        for (raw, want) in [
            ("buy ten", "buy 10"),
            ("buy ten MES", "buy 10 MES"),
            ("sell two", "sell 2"),
            ("sell twenty five", "sell 25"),
            ("limit at seventy seven hundred", "limit at 7700"),
            ("limit at seventy seven hundred fifty", "limit at 7750"),
            ("limit at two thousand and five", "limit at 2005"),
            ("at sixty forty eight", "at 6048"),
            ("at sixty forty eight fifty", "at 6048.50"),
            ("at sixty forty eight quarter", "at 6048.25"),
            ("at sixty forty eight and a quarter", "at 6048.25"),
            ("at sixty forty eight and a half", "at 6048.50"),
            ("at sixty forty eight three quarters", "at 6048.75"),
            ("at sixty forty eight seventy five", "at 6048.75"),
            ("at sixty forty eight point two five", "at 6048.25"),
            ("at sixty oh five", "at 6005"),
            ("at one twenty five", "at 125"),
            ("point two five", ".25"),
            ("tick size point twenty five", "tick size .25"),
            ("at 6048 point five", "at 6048.5"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn formatted_numbers_are_kept() {
        assert_eq!(cmd("Buy 10 MES at $7,700"), "Buy 10 MES at $7700");
        assert_eq!(cmd("Buy 10 MES at $7,700."), "Buy 10 MES at $7700");
        assert_eq!(cmd("sell 3 at 6,048.50"), "sell 3 at 6048.50");
        assert_eq!(cmd("stop at .25 below"), "stop at .25 below");
    }

    #[test]
    fn whole_commands_normalize_end_to_end() {
        assert_eq!(
            cmd("Um, buy ten micro e s at sixty forty eight fifty."),
            "buy 10 MES at 6048.50"
        );
        assert_eq!(
            cmd("sell sell two m n q at twenty one thousand five hundred"),
            "sell 2 MNQ at 21500"
        );
        assert_eq!(cmd("flatten all"), "flatten all");
        // What Parakeet wrote for a synthesized "Buy ten micro E S at sixty forty eight fifty."
        assert_eq!(cmd("By 10 micro ES at 604850."), "Buy 10 MES at 6048.50");
        assert_eq!(cmd("cell two m n q at 2150075"), "sell 2 MNQ at 2150075");
        assert_eq!(cmd("stop MES at $604825"), "stop MES at $6048.25");
        assert_eq!(cmd("at 604800"), "at 604800");
        assert_eq!(cmd("stand by 10 minutes"), "stand by 10 minutes");
        assert_eq!(cmd("by the close"), "by the close");
        // A stutter or a correction never inflates the quantity.
        assert_eq!(cmd("buy ten ten MES"), "buy 10 10 MES");
        assert_eq!(cmd("buy two three MES"), "buy 2 3 MES");
        assert_eq!(cmd("buy two, oh wait, three"), "buy 2 oh wait 3");
        assert_eq!(cmd("sell one oh never mind"), "sell 1 oh never mind");
        assert_eq!(cmd("code five five five"), "code 5 5 5");
        assert_eq!(
            cmd("sell two m n q at twenty one oh oh"),
            "sell 2 MNQ at 2100"
        );
        assert_eq!(cmd("tick point oh oh five"), "tick .005");
        assert_eq!(cmd("at two oh wait"), "at 2 oh wait");
        // "and" between two quantities is not part of a number.
        assert_eq!(cmd("buy two and sell three"), "buy 2 and sell 3");
        // Not a well-formed cardinal: kept as spoken.
        assert_eq!(cmd("hundred hundred"), "hundred hundred");
    }

    #[test]
    fn six_digit_prices_of_other_instruments_are_never_divided() {
        for (raw, want) in [
            ("Buy 1 BTC at $102,550", "Buy 1 BTC at $102550"),
            ("Buy 1 BTC at 102550", "Buy 1 BTC at 102550"),
            ("Sell 1 MBT limit 100025", "Sell 1 MBT limit 100025"),
            (
                "Buy 1 BTC at one hundred two thousand five hundred fifty",
                "Buy 1 BTC at 102550",
            ),
            ("stop at 102550", "stop at 102550"),
            // No ES or MES named: context-free digits are kept.
            ("stop at $604825", "stop at $604825"),
            ("buy 2 NQ at 215025", "buy 2 NQ at 215025"),
            // Even with ES named: grouping commas, spoken words and a leading `1` are kept.
            ("Buy 1 ES at $604,850", "Buy 1 ES at $604850"),
            (
                "Buy 1 ES at six hundred four thousand eight hundred fifty",
                "Buy 1 ES at 604850",
            ),
            (
                "Buy 1 ES at six zero four eight five zero",
                "Buy 1 ES at 604850",
            ),
            ("Buy 1 ES at 102550", "Buy 1 ES at 102550"),
            ("Buy 1 MES at 100025", "Buy 1 MES at 100025"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
        // The engine-formatted ES price still splits.
        assert_eq!(cmd("By 10 micro ES at 604850."), "Buy 10 MES at 6048.50");
        assert_eq!(cmd("sell 1 ES limit 604875"), "sell 1 ES limit 6048.75");
    }

    #[test]
    fn stuttered_scale_words_never_inflate_a_quantity() {
        for (raw, want) in [
            ("buy five hundred five hundred", "buy 500 500"),
            ("buy one hundred one hundred", "buy 100 100"),
            ("buy one thousand one thousand", "buy 1000 1000"),
            ("buy two thousand five million", "buy 2000 5000000"),
            ("buy five hundred five hundred MES", "buy 500 500 MES"),
            // Well-formed cardinals still read.
            ("buy one hundred thousand", "buy 100000"),
            (
                "buy one million two hundred thousand five hundred",
                "buy 1200500",
            ),
            ("buy twenty five hundred", "buy 2500"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn bare_half_and_quarter_are_fractions_only_in_a_price() {
        for (raw, want) in [
            ("sell 10 half now", "sell 10 half now"),
            ("buy ten half size", "buy 10 half size"),
            (
                "take profit at 7700 half position",
                "take profit at 7700 half position",
            ),
            ("sell ten quarter", "sell 10 quarter"),
            ("Buy 10 MES at 6048 quarter", "Buy 10 MES at 6048.25"),
            ("Buy 10 MES at 6048 half", "Buy 10 MES at 6048.50"),
            ("at sixty forty eight half", "at 6048.50"),
            ("at sixty forty eight quarter off", "at 6048 quarter off"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn five_digit_prices_in_thousands_shorthand() {
        for (raw, want) in [
            ("Buy 2 MNQ at twenty one five hundred", "Buy 2 MNQ at 21500"),
            (
                "Sell 1 MYM at forty two five hundred fifty",
                "Sell 1 MYM at 42550",
            ),
            ("Sell 1 MYM at nineteen five hundred", "Sell 1 MYM at 19500"),
            ("limit at forty two five hundred and five", "limit at 42505"),
            // Outside a price the shorthand is never read: no merged quantity.
            ("buy twenty one five hundred", "buy 21 500"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn spoken_studies_and_levels_become_labels() {
        for (raw, want) in [
            ("at v w a p", "at VWAP"),
            ("at v. w. a. p.", "at VWAP"),
            ("at V.W.A.P.", "at VWAP"),
            ("at v wap", "at VWAP"),
            ("at vee wap", "at VWAP"),
            ("at Vwap", "at VWAP"),
            ("at e m a", "at EMA"),
            ("at s m a", "at SMA"),
            ("at w m a", "at WMA"),
            ("e m a twenty", "EMA 20"),
            ("at p d h", "at PDH"),
            ("at p d l", "at PDL"),
            ("at p d c", "at PDC"),
            ("at o n h", "at ONH"),
            ("at o n l", "at ONL"),
            ("at o r h", "at ORH"),
            ("at o r l", "at ORL"),
            ("r t h v wap", "RTH VWAP"),
            ("e t h open", "ETH open"),
            ("at p o c", "at POC"),
            ("at v p o c", "at POC"),
            ("at v a h", "at VAH"),
            ("at v a l", "at VAL"),
            ("at d d", "at DD"),
            ("at d. d.", "at DD"),
            ("at D.D.", "at DD"),
            ("at upper d d band", "at upper DD band"),
            ("at lower dee dee", "at lower DD"),
            ("at r i", "at RI"),
            ("at r. i.", "at RI"),
            ("at h p", "at HP"),
            ("at m h p", "at MHP"),
            ("at o v n h p", "at OVNHP"),
            ("at overnight h p", "at OVNHP"),
            ("at o v n m h p", "at OVNMHP"),
            ("at overnight m h p", "at OVNMHP"),
            ("at dynamic h p", "at Dyn HP"),
            ("at dyn h p", "at Dyn HP"),
            ("at dynamic m h p", "at Dyn MHP"),
            ("at dyn m h p", "at Dyn MHP"),
            ("at h g", "at HG"),
            ("at half gap", "at HG"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn level_letters_inside_words_are_untouched() {
        for (raw, want) in [
            ("did the dead deed", "did the dead deed"),
            ("show the map", "show the map"),
            ("eth", "ETH"),
            ("hide help", "hide help"),
            ("sell 10 half now", "sell 10 half now"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn signed_band_multipliers_are_compact() {
        for (raw, want) in [
            ("at plus half r i", "at +0.5 RI"),
            ("at plus point five r i", "at +0.5 RI"),
            ("at plus zero point five r i", "at +0.5 RI"),
            ("at minus half r i", "at -0.5 RI"),
            ("at minus point five r i", "at -0.5 RI"),
            ("at minus zero point five r i", "at -0.5 RI"),
            ("at negative half r i", "at -0.5 RI"),
            ("at positive one r i", "at +1 RI"),
            ("at plus one r i", "at +1 RI"),
            ("at minus one r i", "at -1 RI"),
            ("at plus two r i", "at +2 RI"),
            ("at minus two r i", "at -2 RI"),
            ("at plus one and a half r i", "at +1.5 RI"),
            ("at plus one sigma", "at +1sd"),
            ("at plus one s d", "at +1sd"),
            ("at minus two sigma", "at -2sd"),
            ("at minus two s d", "at -2sd"),
            ("at minus two σ", "at -2sd"),
            ("at plus one band", "at +1 band"),
            // Already written: kept as written.
            ("at +0.5 RI", "at +0.5 RI"),
            ("at -2σ", "at -2σ"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn offsets_from_a_level_keep_their_words() {
        for (raw, want) in [
            (
                "Buy two micro e s at v wap minus two points",
                "Buy 2 MES at VWAP minus 2 points",
            ),
            (
                "Buy two micro e s two points below v wap",
                "Buy 2 MES 2 points below VWAP",
            ),
            (
                "Sell two micro e s four ticks below lower d d band",
                "Sell 2 MES 4 ticks below lower DD band",
            ),
            ("at v wap plus four ticks", "at VWAP plus 4 ticks"),
            ("at v wap minus two", "at VWAP minus 2"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn orders_at_levels_normalize_end_to_end() {
        for (raw, want) in [
            (
                "Buy two micro e s at vee wap with a ten point stop and take profit",
                "Buy 2 MES at VWAP with a 10 point stop and take profit",
            ),
            (
                "Sell two micro e s at upper d d band stop five points target v w a p",
                "Sell 2 MES at upper DD band stop 5 points target VWAP",
            ),
            (
                "Buy two m e s at minus half r i stop at minus one r i target at plus point five r i",
                "Buy 2 MES at -0.5 RI stop at -1 RI target at +0.5 RI",
            ),
            (
                "Buy five e s two points below twenty e m a stop ten points target p d h",
                "Buy 5 ES 2 points below 20 EMA stop 10 points target PDH",
            ),
            (
                "Buy one m n q at v a l stop twenty ticks target p o c",
                "Buy 1 MNQ at VAL stop 20 ticks target POC",
            ),
            ("buy two micro e s at twenty e m a", "buy 2 MES at 20 EMA"),
            // Engine-written commands keep every number exactly.
            (
                "Buy 2 MES at VWAP with a 10 point stop and take profit",
                "Buy 2 MES at VWAP with a 10 point stop and take profit",
            ),
            (
                "Sell 2 MES at +0.5 RI stop at +1 RI target at VWAP",
                "Sell 2 MES at +0.5 RI stop at +1 RI target at VWAP",
            ),
            (
                "By 10 micro ES at 604850 stop at p d l",
                "Buy 10 MES at 6048.50 stop at PDL",
            ),
            (
                "Buy 1 BTC at 102550 target v wap",
                "Buy 1 BTC at 102550 target VWAP",
            ),
            ("Buy 1 M2K at r t h v wap", "Buy 1 M2K at RTH VWAP"),
            (
                "buy 2 NQ at 215025 stop at o n l",
                "buy 2 NQ at 215025 stop at ONL",
            ),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }

    #[test]
    fn dictation_keeps_spoken_level_letters() {
        // Dictation is plain text: no level labels and no signed multipliers.
        assert_eq!(
            tidy_transcript("sell near v wap and r i").as_deref(),
            Some("Sell near v wap and r i.")
        );
        assert_eq!(
            tidy_transcript("minus half r i").as_deref(),
            Some("Minus half r i.")
        );
        let band = tidy_transcript("at upper d d band").unwrap_or_default();
        assert!(!band.contains("DD"), "{band:?}");
    }

    #[test]
    fn wrapped_currency_unicode_and_repeated_minus_signs_are_never_stripped() {
        for (raw, want) in [
            ("Buy (-10) MES at 7700", "Buy -10 MES at 7700"),
            ("Buy 10 MES at (-7700)", "Buy 10 MES at -7700"),
            ("Buy 10 MES at \"-7700\"", "Buy 10 MES at -7700"),
            ("Buy 2 MES at (-0.5) RI", "Buy 2 MES at -0.5 RI"),
            ("Buy 10 MES at -$7,700", "Buy 10 MES at -7700"),
            ("Buy 10 MES at $-7,700", "Buy 10 MES at -7700"),
            ("Buy 10 MES at -$604850", "Buy 10 MES at -604850"),
            ("Buy 10 MES at \u{2212}7700", "Buy 10 MES at -7700"),
            ("Buy 2 MES at \u{2212}0.5 RI", "Buy 2 MES at -0.5 RI"),
            ("Buy 10 MES at --7700", "Buy 10 MES at -7700"),
            ("Buy 2 MES at (+0.5) RI", "Buy 2 MES at +0.5 RI"),
            ("Buy 2 MES at O.V.N. H.P.", "Buy 2 MES at OVNHP"),
            ("Buy 2 MES at OVN MHP", "Buy 2 MES at OVNMHP"),
        ] {
            assert_eq!(cmd(raw), want, "{raw:?}");
        }
    }
}
