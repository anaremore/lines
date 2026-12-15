//! Symbol picker logic (roadmap 4b): fuzzy search, ranking, contract choices, micro/mini
//! swapping and the recents/favourites settings file. Pure and GPUI-free so it is unit-tested;
//! the only I/O is the explicit [`Settings::load`]; saving goes through the app's writer.
//!
//! Ranking: recents first (most recent first), then favourites, then everything else; within
//! favourites and the rest, best fuzzy score first, then catalog order. Products are picked;
//! contracts are derived (decision 0013): row offset 0 follows the front month, Tab steps
//! through the next listed months as fixed contracts.

use std::path::Path;

use lines_core::calendar::{calendar_expiry, calendar_roll_date};
use lines_core::{CivilDate, ContractKey, FixedStr, Product, ProductId};
use lines_feed::catalog::{self, Target};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use serde::{Deserialize, Serialize};

use crate::versioned::{self, Format};

/// Recents kept in the settings file.
pub const MAX_RECENTS: usize = 8;
/// Contract months Tab offers after the front month.
pub const LATER_MONTHS: usize = 3;
/// A front month this close to its roll date is flagged.
pub const ROLL_SOON_DAYS: i64 = 5;

// ---- catalog entries ------------------------------------------------------------------

/// One searchable product.
#[derive(Clone, Debug)]
pub struct Entry {
    pub product: Product,
    pub exchange: &'static str,
    /// The market group the list is sorted and headed by (`catalog::Group`).
    pub group: Option<catalog::Group>,
    /// "SYMBOL description exchange", what the fuzzy matcher scores (not the group: its words,
    /// "Equity index" and the like, would match short queries such as "nq" everywhere).
    haystack: String,
}

pub fn entries(products: impl IntoIterator<Item = Product>) -> Vec<Entry> {
    products
        .into_iter()
        .map(|product| {
            let exchange = catalog::exchange(product.id);
            let group = catalog::group(product.id);
            let haystack = format!("{} {} {exchange}", product.symbol, product.description);
            Entry {
                product,
                exchange,
                group,
                haystack,
            }
        })
        .collect()
}

/// The heading over the symbols no enabled source serves (an empty query's list).
pub const UNSERVED_HEADING: &str = "No source";

/// The group heading shown above result `i` (Equity index, Rates, ...), if it starts one.
/// Only with an empty query, where everything after the recents and favorites is in catalog
/// order, which is group order; a search ranks by match, so headings would split it.
pub fn heading(entries: &[Entry], hits: &[Hit], query: &str, i: usize) -> Option<&'static str> {
    if !query.trim().is_empty() {
        return None;
    }
    let hit = hits.get(i)?;
    if hit.group == Group::Unserved {
        // One heading over the symbols no enabled source serves.
        let starts = i
            .checked_sub(1)
            .and_then(|j| hits.get(j))
            .is_none_or(|prev| prev.group != Group::Unserved);
        return starts.then_some(UNSERVED_HEADING);
    }
    if hit.group != Group::Other {
        return None;
    }
    let group = entries[hit.index].group?;
    let starts = match i.checked_sub(1).and_then(|j| hits.get(j)) {
        Some(prev) => prev.group != Group::Other || entries[prev.index].group != Some(group),
        None => true,
    };
    starts.then(|| group.label())
}

/// One line of the picker's list: a group heading or a result row (an index into the hits).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Heading(&'static str),
    Row(usize),
}

/// The lines the list shows: at most `n`, headings counted as lines, always including the
/// selected row (at the bottom when scrolled down, as before headings). It never ends on a
/// heading with no row under it: that can only happen in the top window, which then shows one
/// line fewer (the view reserves the height of `n` lines, so the list stays put).
pub fn visible_lines(
    entries: &[Entry],
    hits: &[Hit],
    query: &str,
    selected: usize,
    n: usize,
) -> Vec<Line> {
    let mut lines = Vec::with_capacity(hits.len() + 8);
    let mut at = 0;
    for i in 0..hits.len() {
        if let Some(h) = heading(entries, hits, query, i) {
            lines.push(Line::Heading(h));
        }
        if i == selected {
            at = lines.len();
        }
        lines.push(Line::Row(i));
    }
    // Scrolled (the selected row is past the first `n` lines), the window ends on it; only the
    // top window can end on a heading, and that heading is dropped.
    let mut end = (at + 1).max(n).min(lines.len());
    let start = end.saturating_sub(n);
    if end > start && matches!(lines[end - 1], Line::Heading(_)) {
        end -= 1;
    }
    lines[start..end].to_vec()
}

/// The other size of the same index: ES ↔ MES, NQ ↔ MNQ (from the products' micro
/// equivalence data). `None` for products without one.
pub fn size_partner(entries: &[Entry], id: ProductId) -> Option<ProductId> {
    let me = entries.iter().find(|e| e.product.id == id)?;
    match me.product.micro {
        // A mini: its micro.
        Some(m) if m.micro != id => Some(m.micro),
        // A micro: the mini that names it.
        Some(_) => entries
            .iter()
            .find(|e| e.product.id != id && e.product.micro.is_some_and(|m| m.micro == id))
            .map(|e| e.product.id),
        None => None,
    }
}

// ---- settings ---------------------------------------------------------------------------

/// Recents and favourites, persisted as JSON in the OS config dir. Product ids are permanent
/// (catalog), so the file survives symbol renames.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub recents: Vec<u32>,
    #[serde(default)]
    pub favourites: Vec<u32>,
    /// Studies for new charts ("Save as default for new charts"; decision 0021: app-wide
    /// scope). Optional: absent means new charts start empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart_defaults: Option<crate::study_menu::StudySet>,
    /// Named study templates, in save order. Optional.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub study_templates: Vec<crate::study_menu::StudyTemplate>,
    /// Each product's studies, shared by every chart showing it (decision 0039,
    /// `crate::symbol_studies`), keyed by the catalog product id. Optional: absent for a
    /// product no chart has shown yet.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub symbol_studies: std::collections::BTreeMap<u32, crate::study_menu::StudySet>,
    /// The trader's guardrails per trading account, keyed by the account's name (or id)
    /// (roadmap 8b). Optional; no editor yet (the Settings window, decision 0021, will edit
    /// it). Read at start: tighter limits apply at once, looser ones from the next trade date.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub guardrails: std::collections::BTreeMap<String, lines_trading::Guardrails>,
    /// How P&L shows in the trading UI, every pane and account: off, ticks, currency or both
    /// (`crate::pnl`). Optional: absent (and the default, both) isn't written.
    #[serde(default, skip_serializing_if = "crate::pnl::PnlDisplay::is_default")]
    pub pnl_display: crate::pnl::PnlDisplay,
    /// Charts' working-order tags at the plot's left edge, in the position tag's column and
    /// mirrored (`order_tags::TagSide::Left`), instead of beside the price axis. Optional:
    /// absent (and the default, right) isn't written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub order_tags_left: bool,
    /// Settings › Order entry: dragging an unfilled bracket entry moves its held stop and
    /// target with it (owner, 2026-11-12). Optional: absent is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_bracket: Option<bool>,
    /// Settings › Order entry: a broker account's limit or stop from a pane on another source
    /// than the broker's own, this many ticks from the broker's last price, waits for a second
    /// press (decision 0042 §3, `crate::cross_source`). Optional: absent is
    /// `cross_source::DEFAULT_MAX_TICKS`; 0 is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_source_max_ticks: Option<u32>,
    /// Settings › Order entry › Trade copier: copy groups may send orders to Sim accounts
    /// (`CopierPermissions::sim`, roadmap 14). Optional: absent is off; turning it on asks
    /// first and no command sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copier_sim: Option<bool>,
    /// The app-wide UI zoom in percent (`crate::zoom::STEPS`). Optional: absent is 100 %.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::zoom::deserialize_saved"
    )]
    pub ui_zoom: Option<u16>,
    /// The order size per product symbol, shared by every DOM and chart on it. Optional: a
    /// symbol without one uses `new_panes.default_qty`, else 1.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub order_sizes: std::collections::BTreeMap<String, i64>,
    /// Bracket presets and their display unit per account and product (`crate::brackets`;
    /// trade panel v2). Optional: absent means the default presets, in ticks.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub bracket_presets: crate::brackets::BracketSettings,
    /// What turns DOM trading off besides the trader (all off by default: the switch is
    /// sticky). Optional.
    #[serde(
        default,
        skip_serializing_if = "crate::dom_trade::ArmPrefs::is_default"
    )]
    pub trading_prefs: crate::dom_trade::ArmPrefs,
    /// Settings › DOM: the trade panel's Join bid / Join ask buttons are hidden (trade panel mock
    /// 2). Optional: absent means shown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_join_buttons: bool,
    /// Theme, palette and hollow candles (the Settings window; decision 0021). Optional:
    /// absent means the built-in defaults; a CLI flag wins for its run.
    #[serde(
        default,
        skip_serializing_if = "crate::settings_schema::Appearance::is_default"
    )]
    pub appearance: crate::settings_schema::Appearance,
    /// The public data sources on or off (decision 0030; `coinbase`, `kraken`, an extension's
    /// name). Optional: a source absent is on. Read at startup.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub sources: std::collections::BTreeMap<String, crate::sources::SourcePrefs>,
    /// The command palette's memory (`crate::palette_rank`): a use count per command and the
    /// last ten queries. Optional: absent is none (no migration).
    #[serde(
        default,
        skip_serializing_if = "crate::palette_rank::PaletteHistory::is_empty"
    )]
    pub palette: crate::palette_rank::PaletteHistory,
    /// The color picker's last ten custom colors, newest first (`#rrggbb`). Optional.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_colors: Vec<String>,
    /// Sources' plain settings from Settings › Connections (decision 0030 §3): source → field
    /// → value. Optional. Secrets are never here: they are in the OS keychain.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub connections: crate::connections::Plain,
    /// The display time zone (Settings › General; `lines_core::display_tz`): absent is
    /// the exchange's (ET), "System" the OS zone, else an IANA name. Display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    /// The UI font (Settings › Appearance; `crate::fonts`): absent is the built-in IBM Plex
    /// Sans, "System" the OS's UI font, else an installed family's name (one that is gone
    /// shows Plex Sans). Numbers are always IBM Plex Mono.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_font: Option<String>,
    /// Defaults for panes created from now on (the Settings window). Optional.
    #[serde(
        default,
        skip_serializing_if = "crate::settings_schema::NewPanes::is_default"
    )]
    pub new_panes: crate::settings_schema::NewPanes,
    /// Drawing styles for new drawings per tool ("Save as default for ..." in the style
    /// editor; decision 0026), keyed by the tool's file name (`trend`, `hline`, ...).
    /// Optional: absent means the default style. Entries keep fields a newer build wrote
    /// (and tools this build doesn't have).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub drawing_styles: std::collections::BTreeMap<String, crate::style_doc::SavedStyle>,
    /// Level sources' styles, by source id (decision 0026: the style editor's Lines, Zones,
    /// level types and label mode, `study_style::set_level_style`): app-wide, so every chart
    /// of a source looks the same. Optional; fields and sources this build doesn't know are
    /// kept.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub level_styles: std::collections::BTreeMap<String, lines_indicators::PartStyles>,
    /// Each plugin's settings, by plugin id (`crate::plugin_settings`): only values that
    /// differ from its defaults, never secrets; a plugin this build doesn't have keeps its
    /// values untouched. App-wide: a level source's values reach every chart it serves.
    /// Optional.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub plugins: crate::plugin_settings::Saved,
    /// Key bindings that differ from the defaults (`crate::keymap`): each changed command's
    /// whole list of keys ("ctrl+shift+f"). Optional; unknown commands and keys are skipped
    /// and reported when loading, never fatal.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub key_bindings: crate::keymap::Saved,
    /// Prop rules per trading account, keyed by the account's name (the Settings window's
    /// Risk section). Optional: an account without an entry keeps its rules.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub prop_rules: std::collections::BTreeMap<String, crate::settings_schema::PropRulesDoc>,
    /// Where each pop-up panel was last dragged (`crate::popover::Panel::key`), window
    /// logical px of its top-left. Optional: a panel without one opens where it always has.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub panel_places: std::collections::BTreeMap<String, (i32, i32)>,
    /// Which parts the measure's readout shows (its right-click menu). Optional: absent is
    /// all of them.
    #[serde(
        default,
        skip_serializing_if = "crate::chart_draw::MeasureShow::is_default"
    )]
    pub measure: crate::chart_draw::MeasureShow,
    /// Where the drawing toolbar sits on every chart (Settings › Charts). Optional: absent is
    /// left.
    #[serde(
        default,
        skip_serializing_if = "crate::drawing_toolbar::Dock::is_default"
    )]
    pub drawing_tools_dock: crate::drawing_toolbar::Dock,
    /// Settings › General › Updates (decision 0031): automatic, notify only or off. Optional:
    /// absent is automatic.
    #[serde(default, skip_serializing_if = "crate::update::UpdateMode::is_default")]
    pub updates: crate::update::UpdateMode,
    /// Settings › General › Agent access (decision 0040): local-only MCP server over OS IPC.
    /// Off by default; every new connection requires in-app approval.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_access: bool,
    /// Settings › General › Agent paper trading (decision 0040, M2): allow staged paper/sim
    /// order actions behind in-app approval cards and fail-closed `AgentLimits`. Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_paper_trading: bool,
    /// Settings › General › Agent allowed products (decision 0040, M2): catalog symbols an agent
    /// may stage paper/sim orders on. Empty by default (deny all).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_allowed_products: Vec<String>,
    /// Settings › General › Agent max order qty: the core's `AgentLimits::max_order_qty`.
    /// Optional: absent is 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_max_order_qty: Option<i64>,
    /// Settings › General › Agent max position: the core's `AgentLimits::max_position`.
    /// Optional: absent is 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_max_position: Option<i64>,
    /// Settings › General › Local AI order parser (`crate::local_ai`): off by default.
    #[serde(
        default,
        skip_serializing_if = "crate::local_ai::LocalAiMode::is_default"
    )]
    pub local_ai: crate::local_ai::LocalAiMode,
    /// The custom endpoint (loopback only) for `local_ai` Custom URL. Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ai_url: Option<String>,
    /// The model name asked (`crate::local_ai::DEFAULT_MODEL` when absent). Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ai_model: Option<String>,
    /// Settings › General › Voice › Engine (`crate::voice_input`): offline Parakeet by default.
    #[serde(
        default,
        skip_serializing_if = "crate::voice_input::VoiceMode::is_default"
    )]
    pub voice_mode: crate::voice_input::VoiceMode,
    /// The speech server (loopback only) for Local HTTP. Optional: absent is
    /// `voice_input::DEFAULT_HTTP_URL`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_http_url: Option<String>,
    /// The model name sent to the speech server. Optional: absent is
    /// `voice_input::DEFAULT_HTTP_MODEL`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_http_model: Option<String>,
    /// The largest order per paper account, keyed by the account's name (or id), as
    /// Settings › Accounts › Largest order sets it (the core's `max_order_qty`). Optional: an
    /// account without one has no limit. `--max-order-qty` wins for its run.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub max_order_qty: std::collections::BTreeMap<String, i64>,
    /// Settings › Data folder: keep the local market-data store (`crate::data_dir::store_run`).
    /// Optional: absent is on. `--no-store` wins for its run; applies at the next start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    /// Settings › Data folder: the store's size budget in GiB. Optional: absent is 4.
    /// `--store-budget-gb` wins for its run; applies at the next start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_budget_gb: Option<f64>,
    /// Settings › Data folder: catalog symbols whose order-book depth is stored. Optional: absent is
    /// none. A symbol this build doesn't know is kept. `--store-depth` wins for its run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_depth: Option<Vec<String>>,
    /// Keys this version doesn't know (a newer version's), kept as they were so saving
    /// never drops them (decision 0021).
    #[serde(flatten)]
    pub unknown: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Files written before versioning (no `version` field) have exactly version 1's fields.
fn settings_v0_to_v1(v: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(v)
}

/// `settings.json`'s format (`crate::versioned`).
pub const SETTINGS_FORMAT: Format = Format {
    what: "settings",
    current: 1,
    migrations: &[settings_v0_to_v1],
};

impl Settings {
    /// Whether dragging an unfilled entry moves its stop and target too (on unless set off).
    pub fn move_bracket(&self) -> bool {
        self.move_bracket.unwrap_or(true)
    }

    /// Price sanity's ticks for cross-source broker orders (0: off).
    pub fn cross_source_max_ticks(&self) -> u32 {
        self.cross_source_max_ticks
            .unwrap_or(crate::cross_source::DEFAULT_MAX_TICKS)
    }

    /// Missing file: defaults, no report. A file that can't be used is backed up and reported
    /// (`crate::versioned::load`); the last value says whether saving over `path` is safe.
    pub fn load(path: &Path) -> (Settings, Option<String>, bool) {
        let l = versioned::load::<Settings>(&SETTINGS_FORMAT, path);
        let mut s = l.value.unwrap_or_default();
        s.normalise();
        (s, l.report, l.writable)
    }

    /// The file's bytes (versioned JSON).
    pub fn encode(&self) -> Vec<u8> {
        versioned::encode(&SETTINGS_FORMAT, self).unwrap_or_default()
    }

    /// Write synchronously (tests); the app saves through `crate::persist::Writer`.
    #[cfg(test)]
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        versioned::save(path, &self.encode())
    }

    fn normalise(&mut self) {
        // The format's own key is written by `versioned`, not kept as an unknown one.
        self.unknown.remove("version");
        dedup_keep_first(&mut self.recents);
        self.recents.truncate(MAX_RECENTS);
        dedup_keep_first(&mut self.favourites);
    }

    pub fn is_favourite(&self, id: ProductId) -> bool {
        self.favourites.contains(&id.0)
    }

    fn recent_rank(&self, id: ProductId) -> Option<usize> {
        self.recents.iter().position(|&r| r == id.0)
    }

    /// Most recent first; capped at [`MAX_RECENTS`].
    pub fn push_recent(&mut self, id: ProductId) {
        self.recents.retain(|&r| r != id.0);
        self.recents.insert(0, id.0);
        self.recents.truncate(MAX_RECENTS);
    }

    /// Returns whether `id` is now a favourite.
    pub fn toggle_favourite(&mut self, id: ProductId) -> bool {
        if self.is_favourite(id) {
            self.favourites.retain(|&f| f != id.0);
            false
        } else {
            self.favourites.push(id.0);
            true
        }
    }
}

fn dedup_keep_first(v: &mut Vec<u32>) {
    let mut seen = Vec::with_capacity(v.len());
    v.retain(|x| {
        let new = !seen.contains(x);
        seen.push(*x);
        new
    });
}

// ---- search & ranking -------------------------------------------------------------------

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Recent,
    Favourite,
    Other,
    /// No enabled source serves it (decision 0030): after every symbol that can be shown.
    Unserved,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Index into the entries slice.
    pub index: usize,
    pub group: Group,
    pub score: u32,
}

/// Reusable matcher state (nucleo keeps scratch buffers between calls).
pub struct Searcher {
    matcher: Matcher,
    buf: Vec<char>,
    /// Per entry: whether an enabled source serves it (empty: all are). Unserved entries rank
    /// after every served one ([`Group::Unserved`]).
    served: Vec<bool>,
}

impl Default for Searcher {
    fn default() -> Self {
        Searcher {
            matcher: Matcher::new(Config::DEFAULT),
            buf: Vec::new(),
            served: Vec::new(),
        }
    }
}

const EXACT_SYMBOL_BONUS: u32 = 1 << 20;
const SYMBOL_PREFIX_BONUS: u32 = 1 << 16;

impl Searcher {
    /// Fill `out` with the entries matching `query`, ranked. An empty query matches all.
    pub fn search(
        &mut self,
        entries: &[Entry],
        query: &str,
        settings: &Settings,
        out: &mut Vec<Hit>,
    ) {
        out.clear();
        let query = query.trim();
        let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
        for (index, e) in entries.iter().enumerate() {
            let score = if query.is_empty() {
                0
            } else {
                let Some(s) =
                    pattern.score(Utf32Str::new(&e.haystack, &mut self.buf), &mut self.matcher)
                else {
                    continue;
                };
                let sym = e.product.symbol;
                s + if sym.eq_ignore_ascii_case(query) {
                    EXACT_SYMBOL_BONUS
                } else if sym.len() >= query.len()
                    && sym.is_char_boundary(query.len())
                    && sym[..query.len()].eq_ignore_ascii_case(query)
                {
                    SYMBOL_PREFIX_BONUS
                } else {
                    0
                }
            };
            let id = e.product.id;
            let group = if !self.served.get(index).copied().unwrap_or(true) {
                Group::Unserved
            } else if settings.recent_rank(id).is_some() {
                Group::Recent
            } else if settings.is_favourite(id) {
                Group::Favourite
            } else {
                Group::Other
            };
            out.push(Hit {
                index,
                group,
                score,
            });
        }
        out.sort_by(|a, b| {
            a.group.cmp(&b.group).then_with(|| match a.group {
                Group::Recent => {
                    let r = |h: &Hit| settings.recent_rank(entries[h.index].product.id);
                    r(a).cmp(&r(b))
                }
                _ => b.score.cmp(&a.score).then(a.index.cmp(&b.index)),
            })
        });
    }
}

impl Searcher {
    /// Which entries an enabled source serves (index-aligned; empty: all). `true` when it
    /// changed (the caller searches again).
    pub fn set_served(&mut self, served: Vec<bool>) -> bool {
        if self.served == served {
            return false;
        }
        self.served = served;
        true
    }

    /// Each text's fuzzy score for `query`, as the symbol search scores (`None`: no match). An
    /// empty query matches every text with score 0; each word is matched fuzzily, with no
    /// special characters (`!`, `^`, `$`, `'` are literal). Used by the command palette.
    pub fn score_texts<'a>(
        &mut self,
        query: &str,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> Vec<Option<u32>> {
        let query = query.trim();
        let pattern = Pattern::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            nucleo_matcher::pattern::AtomKind::Fuzzy,
        );
        texts
            .into_iter()
            .map(|t| {
                if query.is_empty() {
                    return Some(0);
                }
                pattern.score(Utf32Str::new(t, &mut self.buf), &mut self.matcher)
            })
            .collect()
    }
}

// ---- contracts --------------------------------------------------------------------------

/// The front month (calendar rule: no live volume before connecting, decision 0013's
/// fallback), followed by the next [`LATER_MONTHS`] listed contracts, and finally any
/// still-unexpired prior contract(s) during roll week (so `Shift+Tab` from the new front month
/// steps straight back to the expiring contract). Spot and equities: their one contract.
pub fn contract_choices(product: &Product, today: CivilDate) -> Vec<ContractKey> {
    let Some(front) = lines_core::roll::resolve_front(product, today, None, None, &[]) else {
        return Vec::new();
    };
    let mut out = vec![front.contract];
    if !product.is_spot() && !product.is_equity() {
        let mut k = front.contract;
        for _ in 0..LATER_MONTHS {
            match lines_core::roll::next_contract(product, k) {
                Some(n) => {
                    out.push(n);
                    k = n;
                }
                None => break,
            }
        }
        // Any listed contract before `front` that has not yet expired (e.g. during roll week):
        // appended at the end so offset 0 stays the front month and Shift+Tab reaches it in one
        // step.
        for k in product
            .contracts_from(today)
            .take_while(|&k| k < front.contract)
        {
            if calendar_expiry(product, k).is_some_and(|e| e >= today) {
                out.push(k);
            }
        }
    }
    out
}

/// What a result row shows for one contract choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContractRow {
    /// Offset 0 = the product (follows the front month); others = that fixed contract.
    pub target: Target,
    pub contract: ContractKey,
    pub label: FixedStr<24>,
    pub is_front: bool,
    pub expiry: Option<CivilDate>,
    /// Front month only: days until the calendar says the next contract takes over.
    pub days_to_roll: Option<i64>,
    pub roll_soon: bool,
}

/// Row for choice `offset` (wrapped into range). `None` if the product has no contract.
pub fn contract_row(product: &Product, today: CivilDate, offset: usize) -> Option<ContractRow> {
    let choices = contract_choices(product, today);
    let i = offset % choices.len().max(1);
    let contract = *choices.get(i)?;
    let is_front = i == 0;
    let days_to_roll = is_front
        .then(|| calendar_roll_date(product, contract))
        .flatten()
        .map(|d| d.days() - today.days());
    Some(ContractRow {
        target: if is_front {
            Target::Product(product.id)
        } else {
            Target::Contract(contract)
        },
        contract,
        label: contract.label(product),
        is_front,
        expiry: calendar_expiry(product, contract),
        days_to_roll,
        roll_soon: days_to_roll.is_some_and(|d| d <= ROLL_SOON_DAYS),
    })
}

// ---- picker state -----------------------------------------------------------------------

/// The open picker: query, ranked hits, selection and the selected row's contract choice.
pub struct Picker {
    pub query: String,
    pub hits: Vec<Hit>,
    pub selected: usize,
    /// Contract choice of the selected row (0 = front month, following rolls).
    pub offset: usize,
    searcher: Searcher,
}

impl Picker {
    pub fn open(query: &str, entries: &[Entry], settings: &Settings) -> Picker {
        let mut p = Picker {
            query: query.to_owned(),
            hits: Vec::with_capacity(entries.len()),
            selected: 0,
            offset: 0,
            searcher: Searcher::default(),
        };
        p.research(entries, settings, None);
        p
    }

    /// Re-run the search. Keeps the selection on `keep` if it is still a hit, else the top.
    fn research(&mut self, entries: &[Entry], settings: &Settings, keep: Option<ProductId>) {
        self.searcher
            .search(entries, &self.query, settings, &mut self.hits);
        let found = keep.and_then(|id| {
            self.hits
                .iter()
                .position(|h| entries[h.index].product.id == id)
        });
        match found {
            Some(i) => self.selected = i,
            None => {
                self.selected = 0;
                self.offset = 0;
            }
        }
    }

    /// Which entries an enabled source serves (index-aligned with `entries`): unserved ones
    /// rank last. Searches again when it changed, keeping the selected symbol while a source
    /// still serves it (else the top: the picker never opens on, or slides to, a symbol no
    /// source serves at the list's end).
    pub fn set_served(&mut self, served: Vec<bool>, entries: &[Entry], settings: &Settings) {
        if self.searcher.set_served(served) {
            let keep = self
                .hits
                .get(self.selected)
                .filter(|h| self.searcher.served.get(h.index).copied().unwrap_or(true))
                .map(|h| entries[h.index].product.id);
            self.research(entries, settings, keep);
        }
    }

    pub fn selected_entry<'a>(&self, entries: &'a [Entry]) -> Option<&'a Entry> {
        self.hits.get(self.selected).map(|h| &entries[h.index])
    }

    pub fn push_str(&mut self, s: &str, entries: &[Entry], settings: &Settings) {
        self.query.push_str(s);
        self.research(entries, settings, None);
    }

    /// Backspace on the search (the picker's field types through `text_edit` now).
    #[cfg(test)]
    pub fn backspace(&mut self, entries: &[Entry], settings: &Settings) {
        if self.query.pop().is_some() {
            self.research(entries, settings, None);
        }
    }

    /// Move the selection, wrapping at either end. Resets the contract choice.
    pub fn move_selection(&mut self, delta: isize) {
        let n = self.hits.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(n as isize) as usize;
        self.offset = 0;
    }

    /// Tab / Shift+Tab: next or previous contract month of the selected row (wraps).
    pub fn cycle_contract(&mut self, delta: isize, entries: &[Entry], today: CivilDate) {
        let Some(e) = self.selected_entry(entries) else {
            return;
        };
        let n = contract_choices(&e.product, today).len().max(1) as isize;
        self.offset = (self.offset as isize + delta).rem_euclid(n) as usize;
    }

    /// Swap the selection to the other size (ES ↔ MES), keeping the contract month. If the
    /// partner doesn't match the query, the query becomes its symbol.
    pub fn toggle_size(&mut self, entries: &[Entry], settings: &Settings) {
        let Some(id) = self.selected_entry(entries).map(|e| e.product.id) else {
            return;
        };
        let Some(partner) = size_partner(entries, id) else {
            return;
        };
        let offset = self.offset;
        if !self
            .hits
            .iter()
            .any(|h| entries[h.index].product.id == partner)
        {
            self.query = entries
                .iter()
                .find(|e| e.product.id == partner)
                .map_or_else(String::new, |e| e.product.symbol.to_owned());
        }
        self.research(entries, settings, Some(partner));
        self.offset = offset;
    }

    /// Re-rank after settings changed (e.g. a favourite toggled), keeping the selection.
    pub fn refresh(&mut self, entries: &[Entry], settings: &Settings) {
        let keep = self.selected_entry(entries).map(|e| e.product.id);
        let offset = self.offset;
        self.research(entries, settings, keep);
        self.offset = offset;
    }

    /// The selected row's contract choice.
    pub fn selected_row(&self, entries: &[Entry], today: CivilDate) -> Option<ContractRow> {
        let e = self.selected_entry(entries)?;
        contract_row(&e.product, today, self.offset)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn join_buttons_show_unless_hidden_and_absent_is_shown() {
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(
            !json.contains("hide_join_buttons"),
            "absent when shown: {json}"
        );
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert!(!old.hide_join_buttons, "a file from before shows them");
        let s = Settings {
            hide_join_buttons: true,
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"hide_join_buttons\":true"), "{json}");
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert!(back.hide_join_buttons);
    }

    #[test]
    fn ui_zoom_is_written_only_off_100_and_reads_back() {
        let s = Settings::default();
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("ui_zoom"), "absent at 100 %: {json}");
        let s = Settings {
            ui_zoom: crate::zoom::saved(125),
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ui_zoom, Some(125));
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.ui_zoom, None, "a file from before reads as 100 %");
        // Hand-edited: the nearest step, never a settings file that fails to load.
        for (json, want) in [
            (r#"{"ui_zoom": 70000}"#, Some(150)),
            (r#"{"ui_zoom": -5}"#, Some(80)),
            (r#"{"ui_zoom": 112}"#, Some(110)),
            (r#"{"ui_zoom": "big"}"#, None),
        ] {
            let s: Settings = serde_json::from_str(json).unwrap();
            assert_eq!(s.ui_zoom, want, "{json}");
        }
    }

    use super::*;
    use lines_core::Month;
    use lines_feed::catalog::{BTC_USD, ES, ETH_USD, MES, MNQ, NQ, ZN};

    fn all() -> Vec<Entry> {
        entries(catalog::all())
    }

    fn symbols(entries: &[Entry], query: &str, settings: &Settings) -> Vec<&'static str> {
        let mut out = Vec::new();
        Searcher::default().search(entries, query, settings, &mut out);
        out.iter()
            .map(|h| entries[h.index].product.symbol)
            .collect()
    }

    fn day(y: u16, m: u8, d: u8) -> CivilDate {
        CivilDate::new(y, m, d).unwrap()
    }

    #[test]
    fn fuzzy_search_by_symbol_description_and_exchange() {
        let e = all();
        let none = Settings::default();
        let nq = symbols(&e, "nq", &none);
        assert_eq!(
            &nq[..2],
            ["NQ", "MNQ"],
            "exact symbol, then symbol containing it"
        );
        let nas = symbols(&e, "nas", &none);
        assert!(nas.contains(&"NQ") && nas.contains(&"MNQ"), "{nas:?}");
        assert!(!nas.contains(&"ES"));
        assert_eq!(
            symbols(&e, "100", &none),
            ["NQ", "MNQ", "QQQ"],
            "Nasdaq-100 (the futures, then the ETF)"
        );
        assert_eq!(symbols(&e, "mnq", &none)[0], "MNQ");
        assert_eq!(symbols(&e, "MNQ", &none)[0], "MNQ", "case-insensitive");
        let cbot = symbols(&e, "cbot", &none);
        assert!(cbot.len() >= 9, "{cbot:?}");
        assert!(
            cbot[..9]
                .iter()
                .all(|s| catalog::by_symbol(s).is_some_and(|p| catalog::exchange(p.id) == "CBOT")),
            "exchange first; fuzzy may add weaker hits: {cbot:?}"
        );
        let coinbase = symbols(&e, "coinbase", &none);
        assert_eq!(coinbase, ["BTC/USD", "ETH/USD"]);
        assert!(symbols(&e, "zzzz", &none).is_empty());
        assert_eq!(
            symbols(&e, "", &none).len(),
            e.len(),
            "empty query lists everything"
        );
        assert_eq!(symbols(&e, "  ", &none).len(), e.len());
    }

    #[test]
    fn recents_then_favourites_then_the_rest() {
        let e = all();
        let mut s = Settings::default();
        s.push_recent(ZN);
        s.push_recent(ES); // most recent
        s.toggle_favourite(BTC_USD);
        s.toggle_favourite(ES); // recent wins over favourite
        let ranked = symbols(&e, "", &s);
        assert_eq!(&ranked[..4], ["ES", "ZN", "BTC/USD", "NQ"]);
        // With a query, the groups still lead, even over better-scoring matches.
        let mut s = Settings::default();
        s.push_recent(MNQ);
        assert_eq!(symbols(&e, "nq", &s)[..2], ["MNQ", "NQ"]);
        s = Settings::default();
        s.toggle_favourite(MNQ);
        assert_eq!(symbols(&e, "nq", &s)[..2], ["MNQ", "NQ"]);
        // Recents that don't match the query are not shown.
        let mut s = Settings::default();
        s.push_recent(ES);
        assert!(!symbols(&e, "nq", &s).contains(&"ES"));
    }

    #[test]
    fn settings_recents_and_favourites() {
        let mut s = Settings::default();
        for id in [ES, NQ, ZN, MES, MNQ, BTC_USD, ETH_USD, ES, NQ, ZN] {
            s.push_recent(id);
        }
        assert_eq!(s.recents.len(), 7, "deduplicated");
        assert_eq!(&s.recents[..3], [ZN.0, NQ.0, ES.0], "most recent first");
        for i in 0..20 {
            s.push_recent(ProductId(100 + i));
        }
        assert_eq!(s.recents.len(), MAX_RECENTS);
        assert!(s.toggle_favourite(ES));
        assert!(s.is_favourite(ES));
        assert!(!s.toggle_favourite(ES));
        assert!(!s.is_favourite(ES));
    }

    #[test]
    fn order_sizes_are_an_optional_setting() {
        let empty = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!empty.contains("order_sizes"), "{empty}");
        let old: Settings = serde_json::from_str("{}").unwrap();
        assert!(old.order_sizes.is_empty());
        let mut s = Settings::default();
        s.order_sizes.insert("ES".to_owned(), 5);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""order_sizes":{"ES":5}"#), "{json}");
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), s);
    }

    #[test]
    fn the_time_zone_is_an_optional_setting() {
        // A file from before the setting: the exchange's (absent), no version bump needed.
        let empty = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!empty.contains("time_zone"), "{empty}");
        let old: Settings = serde_json::from_str(r#"{"recents":[1]}"#).unwrap();
        assert_eq!(old.time_zone, None);
        let s = Settings {
            time_zone: Some("Asia/Tokyo".to_owned()),
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""time_zone":"Asia/Tokyo""#), "{json}");
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), s);
    }

    #[test]
    fn the_ui_font_is_an_optional_setting() {
        // A file from before the setting: the built-in font (absent), no version bump needed.
        let empty = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!empty.contains("ui_font"), "{empty}");
        let old: Settings = serde_json::from_str(r#"{"recents":[1]}"#).unwrap();
        assert_eq!(old.ui_font, None);
        let s = Settings {
            ui_font: Some("Calibri".to_owned()),
            ..Settings::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""ui_font":"Calibri""#), "{json}");
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), s);
    }

    /// Key bindings: absent in older files (the defaults), written only when changed, and an
    /// unknown command or key in the file reads (and is skipped by the keymap), never fatal.
    #[test]
    fn key_bindings_are_an_optional_setting() {
        let empty = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!empty.contains("key_bindings"), "{empty}");
        let old: Settings = serde_json::from_str(r#"{"recents":[1]}"#).unwrap();
        assert!(old.key_bindings.is_empty());
        let odd: Settings = serde_json::from_str(
            r#"{"key_bindings":{"NoSuchCommand":["ctrl+shift+q"],"NewTab":["ctrl+alt+f11"]}}"#,
        )
        .unwrap();
        let (m, skipped) = crate::keymap::Keymap::with(&odd.key_bindings);
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert_eq!(
            m.lookup(true, false, true, "f11"),
            Some(crate::commands::Command::NewTab)
        );
        let json = serde_json::to_string(&odd).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), odd);
    }

    #[test]
    fn pnl_display_is_an_optional_setting() {
        use crate::pnl::PnlDisplay;
        // A file from before the setting: the default (both), no version bump needed.
        let old: Settings = serde_json::from_str(r#"{"recents":[1],"favourites":[]}"#).unwrap();
        assert_eq!(old.pnl_display, PnlDisplay::Both);
        // The default isn't written; any other mode is, and reads back.
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!json.contains("pnl_display"), "{json}");
        let off = Settings {
            pnl_display: PnlDisplay::Off,
            ..Settings::default()
        };
        let json = serde_json::to_string(&off).unwrap();
        assert!(json.contains(r#""pnl_display":"off""#), "{json}");
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.pnl_display, PnlDisplay::Off);
        assert_eq!(SETTINGS_FORMAT.current, 1, "no version bump");
    }

    #[test]
    fn order_tags_left_is_an_optional_setting() {
        // A file from before the setting: right, today's place; the default isn't written.
        let old: Settings = serde_json::from_str(r#"{"recents":[1],"favourites":[]}"#).unwrap();
        assert!(!old.order_tags_left);
        let json = serde_json::to_string(&Settings::default()).unwrap();
        assert!(!json.contains("order_tags_left"), "{json}");
        let left = Settings {
            order_tags_left: true,
            ..Settings::default()
        };
        let json = serde_json::to_string(&left).unwrap();
        assert!(json.contains(r#""order_tags_left":true"#), "{json}");
        assert!(
            serde_json::from_str::<Settings>(&json)
                .unwrap()
                .order_tags_left
        );
        assert_eq!(SETTINGS_FORMAT.current, 1, "no version bump");
    }

    /// Panel places: optional (a file without them reads, none are written), kept through a
    /// save, and read beside keys a newer build wrote.
    #[test]
    fn panel_places_are_optional_and_round_trip() {
        let none: Settings = serde_json::from_str("{}").unwrap();
        assert!(none.panel_places.is_empty());
        assert!(
            !serde_json::to_string(&none)
                .unwrap()
                .contains("panel_places")
        );
        let mut s = Settings::default();
        s.panel_places.insert("palette".into(), (420, 96));
        let json = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.panel_places.get("palette"), Some(&(420, 96)));
        let newer: Settings = serde_json::from_str(
            r#"{"panel_places": {"picker": [10, 20], "someday": [1, 2]}, "future": true}"#,
        )
        .unwrap();
        assert_eq!(newer.panel_places.get("picker"), Some(&(10, 20)));
        assert!(newer.unknown.contains_key("future"));
    }

    #[test]
    fn settings_file_roundtrip_missing_corrupt_and_unversioned() {
        let dir = lines_core::scratch::Scratch::new("picker-test");
        let path = dir.join("nested").join("settings.json");
        assert_eq!(
            Settings::load(&path),
            (Settings::default(), None, true),
            "missing = defaults"
        );

        let mut s = Settings::default();
        s.push_recent(NQ);
        s.toggle_favourite(ZN);
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), (s.clone(), None, true));
        assert!(
            String::from_utf8(s.encode())
                .unwrap()
                .contains(r#""version": 1"#)
        );

        // Corrupt: defaults, reported, and the file kept aside (never silently discarded).
        std::fs::write(&path, b"{ not json").unwrap();
        let (loaded, report, writable) = Settings::load(&path);
        assert_eq!(loaded, Settings::default());
        assert!(writable);
        assert!(report.unwrap().contains("couldn't be read"));
        let kept: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("settings.unreadable-"))
            .collect();
        assert_eq!(kept.len(), 1);

        // A file from before versioning migrates (and is kept as settings.v0.json); wrong
        // shapes and duplicates are tolerated.
        std::fs::write(&path, br#"{"recents":[2,2,1],"future_field":true}"#).unwrap();
        let (loaded, report, _) = Settings::load(&path);
        assert_eq!(report, None);
        assert_eq!(loaded.recents, [2, 1]);
        assert!(loaded.favourites.is_empty());
        assert!(path.with_file_name("settings.v0.json").exists());
    }

    #[test]
    fn front_month_expiry_and_roll() {
        let es = catalog::get(ES).unwrap();
        let row = contract_row(&es, day(2026, 11, 6), 0).unwrap();
        assert_eq!(row.label.as_str(), "ESZ26");
        assert_eq!(
            row.target,
            Target::Product(ES),
            "offset 0 follows the front month"
        );
        assert!(row.is_front);
        assert_eq!(row.expiry, Some(day(2026, 12, 18)), "third Friday");
        assert_eq!(
            row.days_to_roll,
            Some(34),
            "rolls 8 days before expiry, Dec 10"
        );
        assert!(!row.roll_soon);
        let near = contract_row(&es, day(2026, 12, 7), 0).unwrap();
        assert_eq!((near.days_to_roll, near.roll_soon), (Some(3), true));
        let rolled = contract_row(&es, day(2026, 12, 10), 0).unwrap();
        assert_eq!(
            rolled.label.as_str(),
            "ESH27",
            "on the roll date the next month is front"
        );
    }

    #[test]
    fn tab_cycles_contract_months() {
        let es = catalog::get(ES).unwrap();
        let today = day(2026, 11, 6);
        let labels: Vec<_> = (0..=LATER_MONTHS + 1)
            .map(|o| {
                contract_row(&es, today, o)
                    .unwrap()
                    .label
                    .as_str()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            labels,
            ["ESZ26", "ESH27", "ESM27", "ESU27", "ESZ26"],
            "wraps"
        );
        let h27 = contract_row(&es, today, 1).unwrap();
        assert_eq!(
            h27.target,
            Target::Contract(ContractKey::monthly(ES, 2027, Month::new(3).unwrap()))
        );
        assert_eq!(
            h27.days_to_roll, None,
            "only the front month shows days to roll"
        );

        let e = all();
        let mut p = Picker::open("es", &e, &Settings::default());
        assert_eq!(p.selected_entry(&e).unwrap().product.symbol, "ES");
        p.cycle_contract(1, &e, today);
        p.cycle_contract(1, &e, today);
        assert_eq!(p.selected_row(&e, today).unwrap().label.as_str(), "ESM27");
        p.cycle_contract(-3, &e, today);
        assert_eq!(
            p.selected_row(&e, today).unwrap().label.as_str(),
            "ESU27",
            "Shift+Tab wraps"
        );
        p.move_selection(1);
        assert_eq!(p.offset, 0, "a new row starts at its front month");
    }

    #[test]
    fn roll_week_keeps_unexpired_prior_contract_on_shift_tab() {
        let es = catalog::get(ES).unwrap();
        // Dec 11, 2026: past the Dec 10 calendar roll date (front = ESH27), before Dec 18 expiry.
        let roll_week = day(2026, 12, 11);
        let choices = contract_choices(&es, roll_week);
        let labels: Vec<_> = choices
            .iter()
            .map(|c| c.label(&es).as_str().to_owned())
            .collect();
        assert_eq!(labels, ["ESH27", "ESM27", "ESU27", "ESZ27", "ESZ26"]);

        let e = all();
        let mut p = Picker::open("es", &e, &Settings::default());
        assert_eq!(
            p.selected_row(&e, roll_week).unwrap().label.as_str(),
            "ESH27"
        );
        // One Shift+Tab from the new front month selects the still-live expiring Dec contract.
        p.cycle_contract(-1, &e, roll_week);
        let dec = p.selected_row(&e, roll_week).unwrap();
        assert_eq!(dec.label.as_str(), "ESZ26");
        assert!(!dec.is_front);
        assert_eq!(
            dec.target,
            Target::Contract(ContractKey::monthly(ES, 2026, Month::new(12).unwrap()))
        );
        assert_eq!(dec.expiry, Some(day(2026, 12, 18)));

        // Still available on expiry day itself (Dec 18), gone the day after (Dec 19).
        assert!(
            contract_choices(&es, day(2026, 12, 18))
                .iter()
                .any(|c| c.label(&es).as_str() == "ESZ26")
        );
        assert!(
            !contract_choices(&es, day(2026, 12, 19))
                .iter()
                .any(|c| c.label(&es).as_str() == "ESZ26")
        );
    }

    #[test]
    fn spot_has_one_contract_and_no_roll() {
        let btc = catalog::get(BTC_USD).unwrap();
        let today = day(2026, 11, 6);
        assert_eq!(contract_choices(&btc, today).len(), 1);
        let row = contract_row(&btc, today, 3).unwrap();
        assert_eq!(row.target, Target::Product(BTC_USD));
        assert_eq!(
            (row.expiry, row.days_to_roll, row.roll_soon),
            (None, None, false)
        );
    }

    #[test]
    fn micro_mini_toggle() {
        let e = all();
        assert_eq!(size_partner(&e, ES), Some(MES));
        assert_eq!(size_partner(&e, MES), Some(ES));
        assert_eq!(size_partner(&e, NQ), Some(MNQ));
        assert_eq!(size_partner(&e, MNQ), Some(NQ));
        assert_eq!(size_partner(&e, ZN), None);
        assert_eq!(size_partner(&e, BTC_USD), None);

        let s = Settings::default();
        let today = day(2026, 11, 6);
        let mut p = Picker::open("nq", &e, &s);
        p.cycle_contract(1, &e, today);
        p.toggle_size(&e, &s);
        assert_eq!(p.selected_entry(&e).unwrap().product.symbol, "MNQ");
        assert_eq!(
            p.selected_row(&e, today).unwrap().label.as_str(),
            "MNQH27",
            "month kept"
        );
        p.toggle_size(&e, &s);
        assert_eq!(p.selected_entry(&e).unwrap().product.symbol, "NQ");
        // Partner outside the results: the query follows it.
        let mut p = Picker::open("cbot", &e, &s);
        p.toggle_size(&e, &s); // ZN has no partner: nothing happens
        assert_eq!(p.query, "cbot");
    }

    #[test]
    fn typing_and_favourites_keep_a_sensible_selection() {
        let e = all();
        let mut s = Settings::default();
        let mut p = Picker::open("", &e, &s);
        p.push_str("m", &e, &s);
        p.push_str("n", &e, &s);
        assert_eq!(p.query, "mn");
        p.backspace(&e, &s);
        p.backspace(&e, &s);
        p.backspace(&e, &s); // already empty
        assert_eq!(p.hits.len(), e.len());
        p.move_selection(-1);
        assert_eq!(p.selected, e.len() - 1, "Up from the top wraps");
        let id = p.selected_entry(&e).unwrap().product.id;
        s.toggle_favourite(id);
        p.refresh(&e, &s);
        assert_eq!(p.selected, 0, "favourite moved to the top");
        assert_eq!(
            p.selected_entry(&e).unwrap().product.id,
            id,
            "selection follows it"
        );
    }

    /// The empty query lists products by market group, headed once per group; recents and
    /// favorites stay on top without headings; a search has no headings.
    #[test]
    fn grouped_by_market_with_headings() {
        let e = all();
        let none = Settings::default();
        let mut hits = Vec::new();
        Searcher::default().search(&e, "", &none, &mut hits);
        let heads: Vec<_> = (0..hits.len())
            .filter_map(|i| heading(&e, &hits, "", i).map(|h| (h, e[hits[i].index].product.symbol)))
            .collect();
        assert_eq!(
            heads,
            [
                ("Equity index", "ES"),
                ("Rates", "ZT"),
                ("Energy", "CL"),
                ("Metals", "GC"),
                ("FX", "6E"),
                ("Agriculture", "ZC"),
                ("Crypto", "BTC/USD"),
                ("ETFs", "SPY"),
            ]
        );
        // Every product sits under its own group's heading.
        let mut current = None;
        for (i, h) in hits.iter().enumerate() {
            if heading(&e, &hits, "", i).is_some() {
                current = e[h.index].group;
            }
            assert_eq!(e[h.index].group, current, "{}", e[h.index].product.symbol);
        }
        // A recent product stays on top, unheaded; its group's heading still starts the rest.
        let mut s = Settings::default();
        s.push_recent(catalog::GC);
        Searcher::default().search(&e, "", &s, &mut hits);
        assert_eq!(e[hits[0].index].product.symbol, "GC");
        assert_eq!(heading(&e, &hits, "", 0), None);
        assert_eq!(heading(&e, &hits, "", 1), Some("Equity index"));
        // The list window keeps its line count (headings included) wherever the selection is,
        // and always shows the selected row.
        Searcher::default().search(&e, "", &none, &mut hits);
        for sel in 0..hits.len() {
            let v = visible_lines(&e, &hits, "", sel, 10);
            assert!(v.len() == 10 || (v.len() == 9 && v[0] == Line::Heading("Equity index")));
            assert!(v.contains(&Line::Row(sel)), "selection {sel}: {v:?}");
            assert!(
                matches!(v.last(), Some(Line::Row(_))),
                "ends on a row: {v:?}"
            );
        }
        // The top: "Equity index" and its 8 rows, not a lone "Rates" heading under them.
        let v = visible_lines(&e, &hits, "", 0, 10);
        assert_eq!(v[0], Line::Heading("Equity index"));
        assert_eq!(v.len(), 9);
        assert_eq!(v.iter().filter(|l| matches!(l, Line::Row(_))).count(), 8);
        let last = hits.len() - 1;
        assert_eq!(visible_lines(&e, &hits, "", last, 10)[9], Line::Row(last));
        // Searching ranks by match, without headings.
        Searcher::default().search(&e, "nq", &none, &mut hits);
        assert!((0..hits.len()).all(|i| heading(&e, &hits, "nq", i).is_none()));
    }

    /// Symbols no enabled source serves rank after every served one, under one "No source"
    /// heading (a recent or a favorite too); a search keeps that order, unheaded.
    #[test]
    fn unserved_symbols_rank_last() {
        let e = all();
        let off = |sym: &str| sym == "ES" || sym == "GC";
        let served: Vec<bool> = e.iter().map(|x| !off(x.product.symbol)).collect();
        let mut s = Settings::default();
        s.push_recent(catalog::GC);
        let mut searcher = Searcher::default();
        assert!(searcher.set_served(served.clone()));
        assert!(!searcher.set_served(served), "unchanged");
        let mut hits = Vec::new();
        searcher.search(&e, "", &s, &mut hits);
        let n = hits.len();
        let tail: Vec<_> = hits[n - 2..]
            .iter()
            .map(|h| e[h.index].product.symbol)
            .collect();
        assert_eq!(tail, ["ES", "GC"], "catalog order, the recent GC included");
        assert!(hits[n - 2..].iter().all(|h| h.group == Group::Unserved));
        assert!(hits[..n - 2].iter().all(|h| h.group != Group::Unserved));
        assert_eq!(heading(&e, &hits, "", n - 2), Some(UNSERVED_HEADING));
        assert_eq!(heading(&e, &hits, "", n - 1), None);
        // The served equity index products keep their own heading.
        assert_eq!(heading(&e, &hits, "", 0), Some("Equity index"));
        // A search: every served match first.
        searcher.search(&e, "es", &s, &mut hits);
        let first_off = hits.iter().position(|h| off(e[h.index].product.symbol));
        let first_off = first_off.expect("ES matches \"es\"");
        assert!(
            hits[first_off..]
                .iter()
                .all(|h| off(e[h.index].product.symbol))
        );
        assert!(first_off > 0, "a served match (MES) ranks above ES");
        assert!((0..hits.len()).all(|i| heading(&e, &hits, "es", i).is_none()));
    }

    /// The picker opens before it knows what is served, on its first recent; when that symbol
    /// turns out unserved, the selection goes to the top (a served symbol), never to the
    /// "No source" tail. A served selection stays where it is.
    #[test]
    fn an_unserved_selection_goes_to_the_top() {
        let e = all();
        let mut s = Settings::default();
        s.push_recent(catalog::ES);
        let mut p = Picker::open("", &e, &s);
        assert_eq!(p.selected_entry(&e).map(|x| x.product.symbol), Some("ES"));
        let served: Vec<bool> = e.iter().map(|x| x.product.symbol != "ES").collect();
        p.set_served(served, &e, &s);
        assert_eq!(p.selected, 0);
        assert_ne!(p.selected_entry(&e).map(|x| x.product.symbol), Some("ES"));
        // A served selection is kept through a change.
        p.selected = 3;
        let kept = p.selected_entry(&e).map(|x| x.product.id);
        let served: Vec<bool> = e.iter().map(|x| x.product.symbol != "GC").collect();
        p.set_served(served, &e, &s);
        assert_eq!(p.selected_entry(&e).map(|x| x.product.id), kept);
    }
}
