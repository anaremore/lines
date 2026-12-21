//! The chart's volume profile (roadmap 5): a [`ChartLayer`] drawing a horizontal histogram of
//! traded volume per price, anchored to the plot's left edge (over older bars, never the
//! live edge), with the point of control and the value area.
//!
//! Modes ([`ProfileMode`]): the current **session** (ETH by default, or RTH, from the
//! product's session calendar), the **visible range** of bars, or a **composite** of the last
//! N sessions. The data is kept per trade by the feed's store (`lines_core::profile`); this
//! layer only groups it into rows (exactly as the DOM groups prices) and paints them.
//!
//! - `prepare` (under the store lock) skips all work when nothing it depends on changed (the
//!   store's profile version, the mode, the grouping, the visible bars). Otherwise it groups
//!   the levels into a reused buffer (`ProfileRows::build`, allocation-free) and writes the
//!   label into a fixed string.
//! - `paint` emits quads for the rows on screen only; the chart calls it *before* the
//!   candles, so the profile sits behind them. `paint_label` (after the indicator lines)
//!   draws the label, shaped once per distinct text (a cache miss allocates, as for every
//!   chart label).
//!
//! Never obscuring the last price: the profile grows from the left edge, away from the newest
//! bars and the price axis, is translucent, and the chart draws the last-price line after all
//! layers (and its tag on the axis). The POC and value-area edges are hairlines.
//!
//! Missing data shows as missing (docs/design.md §7): a profile whose session (or range)
//! began before the first trade the store counted is labelled `partial from HH:MM ET` (the display zone).
//!
//! Keys (chart focused): Alt+V cycles off → session → visible range → composite;
//! Alt+R switches ETH/RTH; Alt+B toggles the buy/sell split; Alt+G cycles the grouping
//! (auto, then the DOM presets).

use lines_core::display_tz::DisplayTz;
use std::fmt::Write as _;

use gpui::{
    App, Bounds, Hsla, Pixels, ShapedLine, SharedString, TextAlign, TextRun, Window, fill, point,
    px, size,
};
use lines_core::geometry::snap;
use lines_core::ladder::{GROUPING_PRESETS, row_of};
use lines_core::{BarsView, FixedStr, Price, ProfileRows, SessionKind, UtcMillis, Viewport};
use lines_feed::ChartData;
use serde::{Deserialize, Serialize};

use crate::chart_view::ChartLayer;
use crate::study_style::{self, Look, PROFILE};
use crate::theme::Theme;
use lines_indicators::PartStyles;

/// Rows the grouping buffer holds; wider profiles get a coarser grouping
/// (`ProfileRows::fit_grouping`).
const MAX_ROWS: usize = 4096;
/// Auto grouping: the smallest DOM preset whose rows are at least this tall (logical px).
const AUTO_MIN_ROW_PX: f64 = 3.0;
const LABEL_PX: f32 = 11.0;

/// The label's text size at the UI zoom (`crate::zoom`).
fn label_px() -> f32 {
    crate::zoom::f(LABEL_PX)
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileMode {
    #[default]
    Off,
    /// The current session (or, between sessions, the last one).
    Session,
    /// The bars on screen.
    VisibleRange,
    /// The last `composite_sessions` sessions, current included.
    Composite,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileSession {
    /// Full electronic session (the default, as for VWAP: decision 0017).
    #[default]
    Eth,
    /// Regular trading hours.
    Rth,
}

impl ProfileSession {
    pub fn kind(self) -> SessionKind {
        match self {
            ProfileSession::Eth => SessionKind::Eth,
            ProfileSession::Rth => SessionKind::Rth,
        }
    }
}

/// A chart's volume profile settings: plain data, serialisable for workspace persistence.
/// Unknown or missing fields take their defaults; out-of-range values are clamped on use.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ProfileConfig {
    pub mode: ProfileMode,
    /// Session type for the session and composite modes.
    pub session: ProfileSession,
    /// Sessions in a composite (2..=30).
    pub composite_sessions: u8,
    /// Value area share of the volume, percent (1..=100).
    pub value_area_percent: u8,
    /// Split each row by aggressor side.
    pub split: bool,
    /// Ticks per row; `None` = auto (the smallest DOM preset with readable rows).
    pub grouping: Option<u32>,
    /// Profile width, percent of the plot width (5..=60).
    pub width_percent: u8,
    /// Hidden on this chart (the studies menu's eye): kept, not computed or drawn.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// No label at all (hiding study labels and Clean chart hide it too). Optional.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub label_hidden: bool,
    /// The label leaves out the session's date or the range's name. Optional.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_label_name: bool,
    /// The label leaves out where the counted trades start ("partial from"). Optional.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_label_partial: bool,
    /// The label says where the counted trades have gaps (off by default). Optional.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub label_gaps: bool,
}

/// One part of the profile's label (the studies menu's Label group, the palette).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProfileLabelPart {
    /// The label itself.
    Shown,
    /// The session's date or the range's name.
    Name,
    /// "partial from HH:MM", where the counted trades start after the range does.
    Partial,
    /// "gap HH:MM–HH:MM", where the counted trades have holes.
    Gaps,
}

impl ProfileLabelPart {
    pub const ALL: [ProfileLabelPart; 4] = [
        ProfileLabelPart::Shown,
        ProfileLabelPart::Name,
        ProfileLabelPart::Partial,
        ProfileLabelPart::Gaps,
    ];

    /// Its name in the studies menu's Label group.
    pub fn label(self) -> &'static str {
        match self {
            ProfileLabelPart::Shown => "Show",
            ProfileLabelPart::Name => "Session or range",
            ProfileLabelPart::Partial => "Partial from",
            ProfileLabelPart::Gaps => "Gaps",
        }
    }

    /// Its name in the palette.
    pub fn words(self) -> &'static str {
        match self {
            ProfileLabelPart::Shown => "show/hide",
            ProfileLabelPart::Name => "session or range name",
            ProfileLabelPart::Partial => "partial from",
            ProfileLabelPart::Gaps => "gaps",
        }
    }
}

impl Default for ProfileConfig {
    fn default() -> Self {
        ProfileConfig {
            mode: ProfileMode::Off,
            session: ProfileSession::Eth,
            composite_sessions: 5,
            value_area_percent: 70,
            split: false,
            grouping: None,
            width_percent: 25,
            hidden: false,
            label_hidden: false,
            no_label_name: false,
            no_label_partial: false,
            label_gaps: false,
        }
    }
}

impl ProfileConfig {
    pub fn is_default(&self) -> bool {
        *self == ProfileConfig::default()
    }

    /// Whether one part of the label shows.
    pub fn label_part(&self, part: ProfileLabelPart) -> bool {
        match part {
            ProfileLabelPart::Shown => !self.label_hidden,
            ProfileLabelPart::Name => !self.no_label_name,
            ProfileLabelPart::Partial => !self.no_label_partial,
            ProfileLabelPart::Gaps => self.label_gaps,
        }
    }

    /// Turn one part of the label on or off.
    pub fn toggle_label_part(&mut self, part: ProfileLabelPart) {
        match part {
            ProfileLabelPart::Shown => self.label_hidden = !self.label_hidden,
            ProfileLabelPart::Name => self.no_label_name = !self.no_label_name,
            ProfileLabelPart::Partial => self.no_label_partial = !self.no_label_partial,
            ProfileLabelPart::Gaps => self.label_gaps = !self.label_gaps,
        }
    }

    fn composite(&self) -> usize {
        self.composite_sessions
            .clamp(2, lines_core::SessionProfiles::MAX_SESSIONS as u8) as usize
    }

    fn value_area(&self) -> u8 {
        self.value_area_percent.clamp(1, 100)
    }

    pub fn width(&self) -> f32 {
        f32::from(self.width_percent.clamp(5, 60)) / 100.0
    }

    /// Handle an Alt+key on the chart. `true` if it changed the config.
    pub fn on_alt_key(&mut self, key: &str) -> bool {
        match key {
            "v" => {
                self.mode = match self.mode {
                    ProfileMode::Off => ProfileMode::Session,
                    ProfileMode::Session => ProfileMode::VisibleRange,
                    ProfileMode::VisibleRange => ProfileMode::Composite,
                    ProfileMode::Composite => ProfileMode::Off,
                }
            }
            "r" => {
                self.session = match self.session {
                    ProfileSession::Eth => ProfileSession::Rth,
                    ProfileSession::Rth => ProfileSession::Eth,
                }
            }
            "b" => self.split = !self.split,
            "g" => {
                self.grouping = match self.grouping {
                    None => Some(GROUPING_PRESETS[0]),
                    Some(g) => GROUPING_PRESETS.iter().copied().find(|&p| p > g),
                }
            }
            _ => return false,
        }
        true
    }
}

/// What the last build was computed from; equal keys mean the rows are still valid.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct BuildKey {
    version: u64,
    config: ProfileConfig,
    grouping: u32,
    /// Session open (session/composite) or first visible bar time (visible range).
    from: i64,
    to: i64,
}

pub struct VolumeProfileLayer {
    config: ProfileConfig,
    rows: ProfileRows,
    key: Option<BuildKey>,
    /// Rows are valid and should be drawn.
    active: bool,
    label: FixedStr<96>,
    shaped: Option<(FixedStr<96>, ShapedLine)>,
    /// The label cut with "…" to the label column's room (its text, the room in whole px,
    /// the cut shaped, or `None` when not even one letter fits): made once per label and room.
    cut: Option<(FixedStr<96>, u32, Option<ShapedLine>)>,
    /// User styles (decision 0026), as saved, and resolved for paint.
    style: PartStyles,
    looks: [Look; 4],
}

impl VolumeProfileLayer {
    /// A new theme: the label is shaped again in its text color.
    pub fn theme_changed(&mut self) {
        self.shaped = None;
        self.cut = None;
    }

    pub fn new(config: ProfileConfig) -> Self {
        VolumeProfileLayer {
            style: PartStyles::new(),
            looks: Look::defaults(&PROFILE),
            config,
            rows: ProfileRows::with_capacity(MAX_ROWS),
            key: None,
            active: false,
            label: FixedStr::new(),
            shaped: None,
            cut: None,
        }
    }

    pub fn config(&self) -> ProfileConfig {
        self.config
    }

    /// Its user styles, as saved.
    pub fn style(&self) -> &PartStyles {
        &self.style
    }

    pub fn set_style(&mut self, style: &PartStyles) {
        if *style != self.style {
            self.style = style.clone();
            self.looks = study_style::read(style, &PROFILE);
        }
    }

    /// Rows were built at least once (tests: hidden studies do no work).
    #[cfg(test)]
    pub fn has_built(&self) -> bool {
        self.key.is_some()
    }

    /// The POC, value area high and low as drawn now, on a `tick` grid (`None`: off, hidden or
    /// nothing built). A row of several ticks: its middle tick (the POC, rounded down), its top
    /// tick (the VAH) and its bottom tick (the VAL).
    pub fn key_prices(&self, tick: i64) -> Option<[lines_core::Price; 3]> {
        if !self.active || self.config.hidden || self.config.mode == ProfileMode::Off {
            return None;
        }
        let r = &self.rows;
        let (poc, (lo, hi)) = (r.poc?, r.value_area?);
        let tick = tick.max(1);
        let top = r.row_units.saturating_sub(tick).max(0);
        let mid = (r.row_units / tick).saturating_sub(1) / 2 * tick;
        let at = |i: usize, off: i64| lines_core::Price(r.row_price(i).0.saturating_add(off));
        Some([at(poc, mid), at(hi, top), at(lo, 0)])
    }

    pub fn set_config(&mut self, config: ProfileConfig) {
        self.config = config;
        self.key = None;
    }

    /// The chart switched market: the rows built on the old one are dropped (no POC or value
    /// area until they are built on the new one).
    pub fn feed_changed(&mut self) {
        self.active = false;
        self.key = None;
        self.rows.rows.clear();
        (self.rows.poc, self.rows.value_area) = (None, None);
        self.label.clear();
        self.shaped = None;
        self.cut = None;
    }

    /// The profile's label (mode, session, coverage), drawn after the indicator lines so it
    /// stays readable: the rows themselves are painted behind the candles. At the bottom of
    /// the plot, or of the chart's label column (`column`: its left edge with its margin, and
    /// its width, plot px), cut with "…" to fit it.
    pub fn paint_label(
        &mut self,
        plot: Bounds<Pixels>,
        column: Option<(f32, f32)>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut App,
    ) {
        if !self.active || self.label.is_empty() {
            return;
        }
        let t = theme;
        // At the UI zoom, as the level labels (`crate::zoom`).
        let (chrome, pad) = (crate::zoom::f(12.0), crate::zoom::f(6.0));
        let scale = window.scale_factor();
        let (ox, oy) = (f32::from(plot.origin.x), f32::from(plot.origin.y));
        let ph = f32::from(plot.size.height);
        let paint = |window: &mut Window, x: f32, y: f32, w: f32, h: f32, c: Hsla| {
            window.paint_quad(fill(
                Bounds::new(point(px(ox + x), px(oy + y)), size(px(w), px(h))),
                c,
            ));
        };
        // Label, at the bottom of the profile (the hover readout owns the top-left corner).
        if self
            .shaped
            .as_ref()
            .is_none_or(|(s, _)| s.as_str() != self.label.as_str())
        {
            let line = shape_label(window, self.label.as_str().to_owned(), t.text_dim);
            self.shaped = Some((self.label, line));
        }
        if let Some((left, col_w)) = column {
            // In the label column: as much as its room holds, the rest cut with "…".
            let room = (col_w - 2.0 * crate::levels_layer::column_pad() - chrome).max(0.0);
            let fits = self
                .shaped
                .as_ref()
                .is_some_and(|(_, l)| f32::from(l.width) <= room);
            if !fits
                && self
                    .cut
                    .as_ref()
                    .is_none_or(|(s, r, _)| s.as_str() != self.label.as_str() || *r != room as u32)
            {
                let line = cut_to(self.label.as_str(), room, t.text_dim, window);
                self.cut = Some((self.label, room as u32, line));
            }
            let line = if fits {
                self.shaped.as_ref().map(|(_, l)| l)
            } else {
                self.cut.as_ref().and_then(|(_, _, l)| l.as_ref())
            };
            if let Some(line) = line {
                let w = f32::from(line.width) + chrome;
                let box_h = label_px() * 1.6;
                let x = snap(f64::from(left), scale);
                let y = snap(f64::from((ph - box_h - pad).max(0.0)), scale);
                paint(window, x, y, w, box_h, t.label_bg);
                let _ = line.paint(
                    point(
                        px(ox + x + pad),
                        px(oy + y + box_h * 0.5 - label_px() * 0.65),
                    ),
                    px(label_px() * 1.3),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            return;
        }
        if let Some((_, line)) = &self.shaped {
            let w = f32::from(line.width) + chrome;
            let box_h = label_px() * 1.6;
            let x = snap(f64::from(pad), scale);
            let y = snap(f64::from((ph - box_h - pad).max(0.0)), scale);
            paint(window, x, y, w, box_h, t.label_bg);
            let _ = line.paint(
                point(
                    px(ox + x + pad),
                    px(oy + y + box_h * 0.5 - label_px() * 0.65),
                ),
                px(label_px() * 1.3),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }

    /// Group `levels` (called up to three times) into rows; grouping `wanted` ticks, coarser
    /// if the profile wouldn't fit the buffer.
    fn build<I>(&mut self, tick: i64, wanted: u32, levels: impl Fn() -> I)
    where
        I: Iterator<Item = (Price, lines_core::SideVolume)>,
    {
        let mut extent: Option<(Price, Price)> = None;
        for (p, _) in levels() {
            extent = Some(extent.map_or((p, p), |(a, b)| (a.min(p), b.max(p))));
        }
        let Some((lo, hi)) = extent else {
            self.rows.build(tick, 70, std::iter::empty);
            return;
        };
        // No grouping fits (absurd prices from a corrupt file): no profile.
        let Some(g) = ProfileRows::fit_grouping(wanted, tick, lo, hi, MAX_ROWS) else {
            self.rows.build(tick, 70, std::iter::empty);
            return;
        };
        self.rows.build(
            i64::from(g).saturating_mul(tick),
            self.config.value_area(),
            levels,
        );
    }
}

/// The label's text shaped in `color` (the label, and its cuts).
fn shape_label(window: &mut Window, text: String, color: Hsla) -> ShapedLine {
    let run = TextRun {
        len: text.len(),
        font: crate::fonts::ui(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(SharedString::from(text), px(label_px()), &[run], None)
}

/// `text` cut with "…" to fit `room` px, shaped in `color` (the longest head that fits);
/// `None` when not even one letter does. Allocates: only when the label or the room changes.
fn cut_to(text: &str, room: f32, color: Hsla, window: &mut Window) -> Option<ShapedLine> {
    let n = text.chars().count();
    for k in (1..n).rev() {
        let head: String = text.chars().take(k).collect();
        let line = shape_label(window, format!("{}…", head.trim_end()), color);
        if f32::from(line.width) <= room {
            return Some(line);
        }
    }
    None
}

/// The smallest DOM preset whose rows are at least [`AUTO_MIN_ROW_PX`] tall.
fn auto_grouping(vp: &Viewport, tick: i64) -> u32 {
    let px_per_unit = vp.height / (vp.price_hi - vp.price_lo).abs().max(1e-9);
    GROUPING_PRESETS
        .iter()
        .copied()
        .find(|&g| g as f64 * tick as f64 * px_per_unit >= AUTO_MIN_ROW_PX)
        .unwrap_or(GROUPING_PRESETS[GROUPING_PRESETS.len() - 1])
}

fn write_partial(s: &mut FixedStr<96>, from: UtcMillis, zone: &DisplayTz) {
    let _ = s.write_str(" · partial from ");
    let _ = zone.write_hhmm(from, s);
    let _ = s.write_char(' ');
    let _ = zone.write_label(from, s);
}

/// ` · gap 10:02–10:40 ET` (on the display zone's clock; and ` +N` more): counted trades are
/// missing inside the range.
fn write_gap(s: &mut FixedStr<96>, (a, b): (i64, i64), more: u32, zone: &DisplayTz) {
    let _ = s.write_str(" · gap ");
    let _ = zone.write_hhmm(UtcMillis(a), s);
    let _ = s.write_char('–');
    let _ = zone.write_hhmm(UtcMillis(b), s);
    let _ = s.write_char(' ');
    let _ = zone.write_label(UtcMillis(b), s);
    if more > 0 {
        let _ = write!(s, " +{more}");
    }
}

impl ChartLayer for VolumeProfileLayer {
    fn prepare(&mut self, data: &ChartData, bars: BarsView<'_>, vp: &Viewport) {
        let cfg = self.config;
        self.active = false;
        if cfg.mode == ProfileMode::Off || cfg.hidden {
            return;
        }
        let Some(now) = data.market_time else {
            return;
        };
        let tick = data.product.price.tick.max(1);
        let grouping = cfg
            .grouping
            .unwrap_or_else(|| auto_grouping(vp, tick))
            .max(1);
        let profiles = &data.profiles;
        let kind = cfg.session.kind();
        let name = match cfg.session {
            ProfileSession::Eth => "ETH",
            ProfileSession::Rth => "RTH",
        };
        let mut label = FixedStr::<96>::new();
        // The range the profile covers, for the key and the partial check.
        let (from, to) = match cfg.mode {
            ProfileMode::Off => return,
            ProfileMode::Session => {
                let Some(s) = profiles.current(kind, now) else {
                    return;
                };
                let _ = write!(label, "{name} {}", s.session.trade_date);
                (s.session.open, s.session.close)
            }
            ProfileMode::Composite => {
                let list = profiles.sessions(kind);
                let Some(newest) = list.back() else {
                    return;
                };
                let first = &list[list.len().saturating_sub(cfg.composite())];
                let n = list.len().min(cfg.composite());
                let plural = if n == 1 { "" } else { "s" };
                let _ = write!(label, "{name} {n} session{plural}");
                if n < cfg.composite() {
                    let _ = write!(label, " (of {})", cfg.composite());
                }
                (first.session.open, newest.session.close)
            }
            ProfileMode::VisibleRange => {
                // The footprint is per 1-minute bar: a higher timeframe's bars merge theirs.
                let r = vp.visible_range(bars.len());
                if r.is_empty() {
                    return;
                }
                let _ = label.write_str("visible range");
                (bars.bars[r.start].time, bars.end(r.end - 1))
            }
        };
        // Where the counted trades (stored and live) don't cover the range: it starts later
        // (`partial from`), or has holes (`gap`).
        // The label's parts as the chart wants them (none: no label).
        let gaps = data.counted_gaps(from.0, to.0 - 1);
        let mut text = FixedStr::<96>::new();
        if !cfg.label_hidden {
            if !cfg.no_label_name {
                let _ = text.write_str(label.as_str());
            }
            if gaps.any {
                let zone = lines_core::display_tz::current();
                if let (Some(s), false) = (gaps.data_from, cfg.no_label_partial) {
                    write_partial(&mut text, UtcMillis(s), &zone);
                }
                if let (Some(g), true) = (gaps.first_gap, cfg.label_gaps) {
                    write_gap(&mut text, g, gaps.more_gaps, &zone);
                }
            }
        }
        // Without the name, a part starts it: no leading separator.
        self.label = match text.as_str().strip_prefix(" · ") {
            Some(rest) => {
                let mut s = FixedStr::<96>::new();
                let _ = s.write_str(rest);
                s
            }
            None => text,
        };
        let key = BuildKey {
            version: profiles.version(),
            config: cfg,
            grouping,
            from: from.0,
            to: to.0,
        };
        if self.key != Some(key) {
            match cfg.mode {
                ProfileMode::Session => {
                    let s = profiles.current(kind, now).map(|s| &s.volume);
                    self.build(tick, grouping, || s.into_iter().flat_map(|v| v.iter()));
                }
                ProfileMode::Composite => {
                    let list = profiles.sessions(kind);
                    let skip = list.len().saturating_sub(cfg.composite());
                    self.build(tick, grouping, || {
                        list.iter().skip(skip).flat_map(|s| s.volume.iter())
                    });
                }
                ProfileMode::VisibleRange => match bars.trades {
                    // Tick bars: exactly the visible bars' own trades.
                    Some(tb) => {
                        let r = vp.visible_range(bars.len());
                        self.build(tick, grouping, || r.clone().flat_map(|i| tb.levels(i)));
                    }
                    None => {
                        let fp = profiles.footprint();
                        self.build(tick, grouping, || fp.range(from, to));
                    }
                },
                ProfileMode::Off => {}
            }
            self.key = Some(key);
        }
        self.active = !self.rows.rows.is_empty() && self.rows.max_row.0 > 0;
    }

    fn paint(
        &mut self,
        plot: Bounds<Pixels>,
        vp: &Viewport,
        theme: &Theme,
        window: &mut Window,
        _cx: &mut App,
    ) {
        if !self.active {
            return;
        }
        let t = theme;
        let r = &self.rows;
        let scale = window.scale_factor();
        let hair = 1.0 / scale;
        let (ox, oy) = (f32::from(plot.origin.x), f32::from(plot.origin.y));
        let (pw, ph) = (f32::from(plot.size.width), f32::from(plot.size.height));
        let width = snap(f64::from(pw * self.config.width()), scale);
        let paint = |window: &mut Window, x: f32, y: f32, w: f32, h: f32, c: Hsla| {
            if w > 0.0 && h > 0.0 {
                window.paint_quad(fill(
                    Bounds::new(point(px(ox + x), px(oy + y)), size(px(w), px(h))),
                    c,
                ));
            }
        };
        // Rows on screen only.
        let (plo, phi) = (vp.price_lo.min(vp.price_hi), vp.price_lo.max(vp.price_hi));
        let u = r.row_units;
        let last = r.rows.len() as i64 - 1;
        let i_lo = (row_of(Price(plo.floor() as i64), u) - r.base_row).clamp(0, last.max(0));
        let i_hi = (row_of(Price(phi.ceil() as i64), u) - r.base_row).clamp(0, last.max(0));
        let max = r.max_row.0.max(1) as f64;
        let (va_lo, va_hi) = r.value_area.unwrap_or((usize::MAX, 0));
        let colors = ProfileColors::of(t, &self.looks);
        let poc = self.looks[study_style::PROFILE_POC].line();
        let poc_h = f32::from(poc.width) * hair;
        let poc_dash = crate::theme::drawing_dash(poc.line, poc_h);
        let row_y = |i: usize| {
            let lo = r.row_price(i).0 as f64;
            (
                snap(vp.price_to_y(lo + u as f64), scale),
                snap(vp.price_to_y(lo), scale),
            )
        };
        for i in i_lo as usize..=i_hi as usize {
            let row = &r.rows[i];
            if row.total.0 <= 0 {
                continue;
            }
            let (top, bottom) = row_y(i);
            let mut h = bottom - top;
            if h >= 3.0 * hair {
                h -= hair; // a device-pixel gap between rows
            }
            let h = h.max(hair);
            let len = snap(row.total.0 as f64 / max * f64::from(width), scale).max(hair);
            let in_va = i >= va_lo && i <= va_hi;
            let dim = if in_va { 1.0 } else { 0.55 };
            let base = if in_va { colors.va } else { t.volume_bar };
            if self.config.split {
                // Sells from the base edge, then buys, then unknown: position tells them
                // apart, not only colour.
                let v = row.volume;
                let seg = |q: i64| snap(q as f64 / max * f64::from(width), scale);
                let (s, b) = (seg(v.sell.0), seg(v.buy.0));
                let k = (len - s - b).max(0.0);
                paint(window, 0.0, top, s, h, colors.sell.opacity(dim));
                paint(window, s, top, b, h, colors.buy.opacity(dim));
                paint(window, s + b, top, k, h, base);
            } else {
                paint(window, 0.0, top, len, h, base);
            }
            if Some(i) == r.poc {
                // Point of control: a line through the row, the bar's length (by default a
                // hairline; its width in device pixels, dashed by its line type).
                let y = snap(f64::from(top + (h - poc_h) * 0.5), scale);
                poc_dash.segments(len, |a, b| {
                    paint(window, a, y, b - a, poc_h, colors.poc);
                });
            }
        }
        // Value-area edges: hairlines across the profile's width.
        if let Some((a, b)) = r.value_area {
            let (top, _) = row_y(b);
            let (_, bottom) = row_y(a);
            for y in [top, bottom - hair] {
                if (0.0..ph).contains(&y) {
                    paint(window, 0.0, y, width, hair, colors.edge);
                }
            }
        }
    }
}

/// The profile's colors in a theme, from its looks (decision 0026): each part's own color is
/// the theme's profile token, as drawn before styles; the value-area edges follow its rows'
/// color with the edge token's translucency.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ProfileColors {
    pub buy: Hsla,
    pub sell: Hsla,
    pub poc: Hsla,
    pub va: Hsla,
    pub edge: Hsla,
}

impl ProfileColors {
    pub fn of(t: &Theme, looks: &[Look; 4]) -> ProfileColors {
        let c = |i: usize, own: Hsla| t.part_color(looks[i].color(), own, looks[i].opacity());
        ProfileColors {
            buy: c(study_style::PROFILE_BUY, t.profile_buy),
            sell: c(study_style::PROFILE_SELL, t.profile_sell),
            poc: c(study_style::PROFILE_POC, t.profile_poc),
            va: c(study_style::PROFILE_VA, t.profile_va),
            edge: c(study_style::PROFILE_VA, t.profile_edge),
        }
    }
}

/// The style editor's warning on the profile's buy and sell tabs when the rows' colors, as
/// seen on the chart, are perceptually close (CIEDE2000 under the guard's "looks like" gap)
/// in some theme or palette: the side then rests on the rows' place alone. Unstyled rows
/// aren't warned about. `themes` in the order of `ctxs`.
pub fn sides_warning(
    looks: &[Look; 4],
    themes: &[Theme],
    ctxs: &[crate::style_editor::ThemeCtx],
) -> Option<crate::style_editor::Warning> {
    use lines_core::style::{NEAR_MEANING, delta_e_2000};
    let (b, s) = (study_style::PROFILE_BUY, study_style::PROFILE_SELL);
    if looks[b].style == PROFILE[b].style && looks[s].style == PROFILE[s].style {
        return None;
    }
    let hit: Vec<bool> = themes
        .iter()
        .map(|t| {
            let c = ProfileColors::of(t, looks);
            let bg = crate::theme::rgb_of(t.bg);
            let seen = |h: Hsla| crate::footprint::blend(crate::theme::rgb_of(h), h.a, bg);
            delta_e_2000(seen(c.buy), seen(c.sell)) < NEAR_MEANING
        })
        .collect();
    hit.iter().any(|h| *h).then(|| crate::style_editor::Warning {
        text: format!(
            "Buy and sell rows look alike{}; only their place tells them apart (sells at the base edge, buys after them).",
            crate::style_editor::where_phrase(ctxs, &hit)
        ),
        swatch: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A theme switch drops the label shaped in the old theme's text color.
    #[test]
    fn theme_change_drops_the_shaped_label() {
        let mut layer = VolumeProfileLayer::new(ProfileConfig::default());
        layer.shaped = Some((layer.label, gpui::ShapedLine::default()));
        layer.theme_changed();
        assert!(layer.shaped.is_none());
    }

    /// P8: buy and sell rows styled alike are warned about, naming theme and palette;
    /// unstyled and clearly different rows aren't.
    #[test]
    fn alike_buy_and_sell_rows_are_warned_about() {
        use crate::style_editor::PartStyle;
        use lines_core::style::{Color, Rgb};
        let themes = Theme::all();
        let ctxs: Vec<_> = themes.iter().map(Theme::study_ctx).collect();
        let mut looks = Look::defaults(&PROFILE);
        assert_eq!(sides_warning(&looks, &themes, &ctxs), None);
        let recolor = |looks: &mut [Look; 4], i: usize, c: Color| {
            let PartStyle::Fill(f) = &mut looks[i].style else {
                panic!("rows are fills");
            };
            f.color = c;
        };
        // Sells in the buys' own color: alike everywhere.
        let teal = Color::Custom(Rgb::hex(0x3fcf9a));
        recolor(&mut looks, study_style::PROFILE_SELL, teal);
        recolor(&mut looks, study_style::PROFILE_BUY, teal);
        let w = sides_warning(&looks, &themes, &ctxs).expect("alike");
        assert!(w.text.contains("every theme and palette"), "{}", w.text);
        assert!(w.text.contains("base edge"), "{}", w.text);
        // Blue and orange: never alike.
        recolor(
            &mut looks,
            study_style::PROFILE_BUY,
            Color::Custom(Rgb::hex(0x3d7bf5)),
        );
        recolor(
            &mut looks,
            study_style::PROFILE_SELL,
            Color::Custom(Rgb::hex(0xff9f1a)),
        );
        assert_eq!(sides_warning(&looks, &themes, &ctxs), None);
    }

    /// Unstyled, every part is the theme token it always was; a custom value area keeps the
    /// rows' and edges' translucency.
    #[test]
    fn profile_colors_default_to_the_theme_and_follow_styles() {
        use crate::style_editor::PartStyle;
        use lines_core::style::{Color, Rgb};
        for t in Theme::all() {
            let d = ProfileColors::of(&t, &Look::defaults(&PROFILE));
            assert_eq!(
                (d.buy, d.sell, d.poc, d.va, d.edge),
                (
                    t.profile_buy,
                    t.profile_sell,
                    t.profile_poc,
                    t.profile_va,
                    t.profile_edge
                )
            );
            let mut looks = Look::defaults(&PROFILE);
            let PartStyle::Fill(f) = &mut looks[study_style::PROFILE_VA].style else {
                panic!("the value area is a fill");
            };
            f.color = Color::Custom(Rgb::hex(0x3d7bf5));
            f.opacity = 50;
            let c = ProfileColors::of(&t, &looks);
            assert!((c.va.a - t.profile_va.a * 0.5).abs() < 1e-6);
            assert!((c.edge.a - t.profile_edge.a * 0.5).abs() < 1e-6);
            assert_eq!(crate::theme::rgb_of(c.va), Rgb::hex(0x3d7bf5));
            assert_eq!(c.buy, t.profile_buy, "other parts stay");
        }
    }

    /// The label's parts: on by default except gaps; saved only when changed; each toggles.
    #[test]
    fn the_label_parts_default_and_toggle() {
        let d = ProfileConfig::default();
        assert!(d.label_part(ProfileLabelPart::Shown));
        assert!(d.label_part(ProfileLabelPart::Name));
        assert!(d.label_part(ProfileLabelPart::Partial));
        assert!(!d.label_part(ProfileLabelPart::Gaps), "gaps off by default");
        for part in ProfileLabelPart::ALL {
            let mut c = d;
            c.toggle_label_part(part);
            assert_ne!(c.label_part(part), d.label_part(part), "{part:?}");
            let json = serde_json::to_string(&c).unwrap();
            assert_eq!(serde_json::from_str::<ProfileConfig>(&json).unwrap(), c);
            c.toggle_label_part(part);
            assert_eq!(c, d);
        }
        let json = serde_json::to_string(&d).unwrap();
        assert!(!json.contains("label"), "{json}");
    }

    #[test]
    fn config_round_trips_and_tolerates_missing_fields() {
        let c = ProfileConfig {
            mode: ProfileMode::Composite,
            session: ProfileSession::Rth,
            composite_sessions: 10,
            value_area_percent: 68,
            split: true,
            grouping: Some(5),
            width_percent: 30,
            hidden: false,
            ..Default::default()
        };
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(
            json,
            r#"{"mode":"composite","session":"rth","composite-sessions":10,"value-area-percent":68,"split":true,"grouping":5,"width-percent":30}"#
        );
        assert_eq!(serde_json::from_str::<ProfileConfig>(&json).unwrap(), c);
        let partial: ProfileConfig = serde_json::from_str(r#"{"mode":"session"}"#).unwrap();
        assert_eq!(
            partial,
            ProfileConfig {
                mode: ProfileMode::Session,
                ..ProfileConfig::default()
            }
        );
        // Out-of-range values are clamped on use, never trusted.
        let wild = ProfileConfig {
            composite_sessions: 200,
            value_area_percent: 0,
            width_percent: 99,
            ..c
        };
        assert_eq!((wild.composite(), wild.value_area()), (30, 1));
        assert_eq!(wild.width(), 0.6);
    }

    #[test]
    fn alt_keys_cycle_the_config() {
        let mut c = ProfileConfig::default();
        let modes: Vec<_> = (0..4)
            .map(|_| {
                assert!(c.on_alt_key("v"));
                c.mode
            })
            .collect();
        assert_eq!(
            modes,
            [
                ProfileMode::Session,
                ProfileMode::VisibleRange,
                ProfileMode::Composite,
                ProfileMode::Off
            ]
        );
        c.on_alt_key("r");
        assert_eq!(c.session, ProfileSession::Rth);
        c.on_alt_key("b");
        assert!(c.split);
        let groupings: Vec<_> = (0..6)
            .map(|_| {
                c.on_alt_key("g");
                c.grouping
            })
            .collect();
        assert_eq!(
            groupings,
            [Some(1), Some(2), Some(5), Some(10), Some(25), None]
        );
        assert!(!c.on_alt_key("x"));
    }

    /// The label says what its parts say: the name, "partial from", gaps only when asked, no
    /// leading separator without the name, nothing at all when hidden.
    #[test]
    fn the_label_has_the_parts_asked_for() {
        use lines_core::{Aggressor, Capabilities, Month, Qty};
        use lines_feed::catalog;
        use lines_feed::provider::MarketEvent;
        use lines_feed::store::ChartStore;

        let es = catalog::get(catalog::ES).unwrap();
        let z26 = lines_core::ContractKey::monthly(es.id, 2026, Month::new(12).unwrap());
        let store = ChartStore::new(es, Some(z26), Capabilities::default(), "test", 60_000, 1000);
        let mut d = store.read();
        let trade = |at: &str, p: i64, q: i64| MarketEvent::Trade {
            time: UtcMillis::parse_iso(at).unwrap(),
            price: Price(p),
            qty: Qty(q),
            aggressor: Some(Aggressor::Buy),
        };
        // Data from 13:00 UTC (partial), then a hole: a gap ends the counted run at 15:01 and
        // the next trade starts one at 16:00.
        d.apply(&[
            trade("2026-11-05T13:00:00", 600_000, 5),
            trade("2026-11-05T15:01:00", 600_050, 3),
        ]);
        d.apply(&[MarketEvent::Gap { missed: 4 }]);
        d.apply(&[trade("2026-11-05T16:00:00", 600_025, 2)]);
        let mut vp = Viewport::default();
        vp.set_size(800.0, 600.0);
        (vp.price_lo, vp.price_hi) = (599_000.0, 601_000.0);
        vp.right_index = 61.0;
        let label = |cfg: ProfileConfig| {
            let mut layer = VolumeProfileLayer::new(cfg);
            layer.prepare(
                &d,
                BarsView::fixed(d.series.bars(), d.series.period_ms()),
                &vp,
            );
            layer.label.as_str().to_owned()
        };
        let base = ProfileConfig {
            mode: ProfileMode::Session,
            ..ProfileConfig::default()
        };
        let plain = label(base);
        assert_eq!(plain, "ETH 2026-11-05 · partial from 13:00 UTC", "gaps off");
        let gaps = label(ProfileConfig {
            label_gaps: true,
            ..base
        });
        assert!(
            gaps.starts_with("ETH 2026-11-05 · partial from 13:00 UTC · gap "),
            "{gaps}"
        );
        let no_name = label(ProfileConfig {
            no_label_name: true,
            ..base
        });
        assert_eq!(no_name, "partial from 13:00 UTC", "no leading separator");
        let name_only = label(ProfileConfig {
            no_label_partial: true,
            ..base
        });
        assert_eq!(name_only, "ETH 2026-11-05");
        let hidden = label(ProfileConfig {
            label_hidden: true,
            label_gaps: true,
            ..base
        });
        assert_eq!(hidden, "", "no label at all");
    }

    /// `prepare` on a real store: session selection, ETH vs RTH, partial coverage, composite
    /// and visible-range sources, and no rebuild when nothing changed.
    #[test]
    fn prepare_picks_the_source_and_labels_coverage() {
        use lines_core::{Aggressor, Capabilities, Month, Qty};
        use lines_feed::catalog;
        use lines_feed::provider::MarketEvent;
        use lines_feed::store::ChartStore;

        let es = catalog::get(catalog::ES).unwrap();
        let z26 = lines_core::ContractKey::monthly(es.id, 2026, Month::new(12).unwrap());
        let store = ChartStore::new(es, Some(z26), Capabilities::default(), "test", 60_000, 1000);
        let mut d = store.read();
        let trade = |at: &str, p: i64, q: i64| MarketEvent::Trade {
            time: UtcMillis::parse_iso(at).unwrap(),
            price: Price(p),
            qty: Qty(q),
            aggressor: Some(Aggressor::Buy),
        };
        // Trade date 11-05 (ETH opened 11-04 23:00 UTC): data starts at 13:00 UTC, so the ETH
        // profile is partial; RTH (14:30-21:00 UTC) is complete.
        d.apply(&[
            trade("2026-11-05T13:00:00", 600_000, 5), // 07:00 CT, ETH only
            trade("2026-11-05T15:00:00", 600_025, 2),
            trade("2026-11-05T15:01:00", 600_050, 3),
        ]);
        let mut vp = Viewport::default();
        vp.set_size(800.0, 600.0);
        (vp.price_lo, vp.price_hi) = (599_000.0, 601_000.0);
        vp.right_index = 61.0;
        let mut layer = VolumeProfileLayer::new(ProfileConfig {
            mode: ProfileMode::Session,
            ..ProfileConfig::default()
        });
        layer.prepare(
            &d,
            BarsView::fixed(d.series.bars(), d.series.period_ms()),
            &vp,
        );
        assert!(layer.active);
        assert_eq!(
            layer.label.as_str(),
            "ETH 2026-11-05 · partial from 13:00 UTC"
        );
        assert_eq!(layer.rows.total, Qty(10));
        assert_eq!(
            layer.rows.row_price(layer.rows.poc.unwrap()),
            Price(600_000)
        );
        // Nothing changed: the rows are not rebuilt (the key is the same).
        let key = layer.key;
        layer.prepare(
            &d,
            BarsView::fixed(d.series.bars(), d.series.period_ms()),
            &vp,
        );
        assert_eq!(layer.key, key);

        layer.set_config(ProfileConfig {
            session: ProfileSession::Rth,
            ..layer.config()
        });
        layer.prepare(
            &d,
            BarsView::fixed(d.series.bars(), d.series.period_ms()),
            &vp,
        );
        assert_eq!(layer.label.as_str(), "RTH 2026-11-05");
        assert_eq!(layer.rows.total, Qty(5));
        assert_eq!(
            layer.rows.row_price(layer.rows.poc.unwrap()),
            Price(600_050)
        );

        // A new trade changes the version: rebuilt, incrementally fed by the store.
        d.apply(&[trade("2026-11-05T15:02:00", 600_025, 4)]);
        layer.prepare(
            &d,
            BarsView::fixed(d.series.bars(), d.series.period_ms()),
            &vp,
        );
        assert_eq!(layer.rows.total, Qty(9));
        assert_eq!(
            layer.rows.row_price(layer.rows.poc.unwrap()),
            Price(600_025)
        );

        layer.set_config(ProfileConfig {
            mode: ProfileMode::Composite,
            session: ProfileSession::Eth,
            ..layer.config()
        });
        layer.prepare(
            &d,
            BarsView::fixed(d.series.bars(), d.series.period_ms()),
            &vp,
        );
        assert_eq!(
            layer.label.as_str(),
            "ETH 1 session (of 5) · partial from 13:00 UTC"
        );

        layer.set_config(ProfileConfig {
            mode: ProfileMode::VisibleRange,
            ..layer.config()
        });
        layer.prepare(
            &d,
            BarsView::fixed(d.series.bars(), d.series.period_ms()),
            &vp,
        );
        assert_eq!(layer.label.as_str(), "visible range");
        assert_eq!(layer.rows.total, Qty(14));

        // Tick bars (roadmap 9b): the visible bars' own trades, not the minutes they touch.
        // 2-trade bars: [13:00, 15:00] [15:01, 15:02]; only the second in view.
        let mut tb = lines_core::TickBars::new(2, lines_core::TickReset::Continuous, None, 64);
        for (at, p, q) in [
            ("2026-11-05T13:00:00", 600_000, 5),
            ("2026-11-05T15:00:00", 600_025, 2),
            ("2026-11-05T15:01:00", 600_050, 3),
            ("2026-11-05T15:02:00", 600_025, 4),
        ] {
            let t = UtcMillis::parse_iso(at).unwrap();
            tb.push(t, Price(p), Qty(q), Some(Aggressor::Buy));
        }
        let mut tick_vp = vp;
        tick_vp.right_index = 1.0;
        tick_vp.bar_px = 2_000.0;
        layer.prepare(&d, tb.view(), &tick_vp);
        assert_eq!(layer.rows.total, Qty(7));

        layer.set_config(ProfileConfig::default());
        layer.prepare(
            &d,
            BarsView::fixed(d.series.bars(), d.series.period_ms()),
            &vp,
        );
        assert!(!layer.active);
    }

    #[test]
    fn auto_grouping_keeps_rows_readable() {
        let mut vp = Viewport::default();
        vp.set_size(800.0, 600.0);
        (vp.price_lo, vp.price_hi) = (600_000.0, 602_500.0); // 100 ticks of 25 over 600 px
        assert_eq!(auto_grouping(&vp, 25), 1); // 6 px per tick
        (vp.price_lo, vp.price_hi) = (600_000.0, 625_000.0); // 1000 ticks: 0.6 px
        assert_eq!(auto_grouping(&vp, 25), 5); // 3 px
        (vp.price_lo, vp.price_hi) = (0.0, 1e9);
        assert_eq!(auto_grouping(&vp, 25), 25);
    }
}
