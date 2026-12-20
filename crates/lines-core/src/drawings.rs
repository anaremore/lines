//! Chart drawings (roadmap 11): lines, rays, zones, notes and measures in **data space**.
//!
//! A drawing's anchors are a time and an exact [`Price`] (on the product's tick grid), never
//! pixels or bar indices, so a drawing survives zoom, pan, timeframe changes and restarts and
//! shows on every chart of its product. Each frame the chart *projects* its drawings to plot
//! coordinates through a [`TimeAxis`] (its timeframe's bars) and hit-tests the projections.
//! Projection, hit-testing and snapping are pure and allocation-free (`tests/no_alloc.rs`).
//!
//! Time ↔ x: a time inside a bar's bucket maps to that bar's slot plus the fraction of the
//! bucket elapsed (a bucket's start is the bar's centre), so an anchor placed on a 1-minute
//! bar sits proportionally inside the 15-minute bar holding it and returns exactly to its
//! minute on the 1-minute chart. Placing or moving an anchor snaps its time to the start of
//! the bar under the pointer (of the chart it is edited on) and its price to the tick grid,
//! or with the magnet to the bar's open, high, low or close.
//!
//! [`DrawingSet`] holds a product's drawings with undo and redo of every change.

use crate::bars::Bar;
use crate::geometry::magnet_price;
use crate::instrument::Ratio;
use crate::price::{Price, PriceFormat};
use crate::style::{Color, FillStyle, LineStyle, TextStyle};
use crate::time::UtcMillis;
use crate::timeframe::BarsView;
use crate::viewport::Viewport;

/// A point in data space.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Anchor {
    pub time: UtcMillis,
    pub price: Price,
}

/// The drawing tools.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Tool {
    /// A price level across the whole chart.
    HLine,
    /// A price level from an anchor to the right edge.
    HRay,
    /// A segment between two anchors.
    Trend,
    /// From the first anchor through the second, to the plot's edge.
    Ray,
    /// A zone: the rectangle between two anchors.
    Rect,
    /// A time across the whole chart.
    VLine,
    /// A text note at an anchor.
    Note,
    /// A price-range measure: ticks, points, $ per contract, bars and duration. Temporary
    /// unless pinned.
    Measure,
    /// A freehand stroke (press, drag, release): its smoothed, simplified points
    /// ([`Drawing::points`], at most [`MAX_STROKE`]); `a` and `b` are its first and last.
    Brush,
    /// A segment between two anchors with an arrowhead at the second (on by default).
    Arrow,
    /// A plugin's two-point tool (decision 0020): the app places its two anchors, shows their
    /// handles when selected and moves them; the plugin turns the points into levels, which
    /// the chart's levels layer draws. Nothing of it is drawn here, and it is never saved
    /// (the drawings file skips it): it lives for the run only. Not in [`Tool::ALL`].
    Plugin(PluginTool),
}

/// A plugin drawing tool's identity: its id (a level-source slug) and its name.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct PluginTool {
    pub id: &'static str,
    pub label: &'static str,
}

/// The most points a brush stroke keeps (after smoothing and simplification).
pub const MAX_STROKE: usize = 512;

impl Tool {
    /// The built-in tools (plugin tools are registered at run time).
    pub const ALL: [Tool; 10] = [
        Tool::HLine,
        Tool::HRay,
        Tool::Trend,
        Tool::Ray,
        Tool::Rect,
        Tool::VLine,
        Tool::Note,
        Tool::Measure,
        Tool::Brush,
        Tool::Arrow,
    ];

    /// Anchors placed to draw it: one click, or two (click, then click or drag-release).
    pub fn anchors(self) -> usize {
        match self {
            Tool::HLine | Tool::HRay | Tool::VLine | Tool::Note => 1,
            Tool::Trend
            | Tool::Ray
            | Tool::Rect
            | Tool::Measure
            | Tool::Brush
            | Tool::Arrow
            | Tool::Plugin(_) => 2,
        }
    }

    /// Its one name, lowercase (owner, 2026-11-11: one name per tool everywhere): the
    /// toolbar, the drawing-mode banner, the palette, menus and the style editor all say this.
    pub fn label(self) -> &'static str {
        match self {
            Tool::HLine => "horizontal line",
            Tool::HRay => "horizontal ray",
            Tool::Trend => "trend line",
            Tool::Ray => "ray",
            Tool::Rect => "rectangle",
            Tool::VLine => "vertical line",
            Tool::Note => "text",
            Tool::Measure => "measure",
            Tool::Brush => "brush",
            Tool::Arrow => "arrow",
            Tool::Plugin(p) => p.label,
        }
    }

    /// A plugin's tool (never saved).
    pub fn is_plugin(self) -> bool {
        matches!(self, Tool::Plugin(_))
    }

    /// The file's name for it (a plugin tool's is its id, though it is never saved).
    pub fn key(self) -> &'static str {
        match self {
            Tool::HLine => "hline",
            Tool::HRay => "hray",
            Tool::Trend => "trend",
            Tool::Ray => "ray",
            Tool::Rect => "rect",
            Tool::VLine => "vline",
            Tool::Note => "note",
            Tool::Measure => "measure",
            Tool::Brush => "brush",
            Tool::Arrow => "arrow",
            Tool::Plugin(p) => p.id,
        }
    }

    pub fn from_key(s: &str) -> Option<Tool> {
        Tool::ALL.into_iter().find(|t| t.key() == s)
    }
}

/// How a drawing is drawn (decision 0026): its line, a zone's fill, a note's text, and the
/// drawing-only options. Which parts and options apply depends on the tool
/// ([`Tool::has_fill`], [`Tool::has_text`], [`Tool::extends`], [`Tool::has_axis_tag`]); the
/// others are kept but unused.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Style {
    pub line: LineStyle,
    /// Zones and measures.
    pub fill: FillStyle,
    /// Notes.
    pub text: TextStyle,
    /// Continue the line past its first anchor to the plot's edge (trend lines, rays,
    /// horizontal rays, zones).
    pub extend_left: bool,
    /// Continue past the second anchor (trend lines, zones; rays always do).
    pub extend_right: bool,
    /// The drawing's price on the price axis (horizontal lines and rays, a zone's two edges).
    pub axis_tag: bool,
    /// An arrowhead at the end (trend lines, arrows, brush strokes; [`Tool::has_arrowhead`]).
    pub arrow_end: bool,
}

impl Style {
    /// Drawing colors the theme offers (`Color::Palette` indices).
    pub const COLORS: u8 = 4;

    pub const DEFAULT: Style = Style {
        line: LineStyle::DEFAULT,
        fill: FillStyle::DEFAULT,
        text: TextStyle::DEFAULT,
        extend_left: false,
        extend_right: false,
        axis_tag: false,
        arrow_end: false,
    };

    /// A new `tool` drawing's style before any saved default: [`Style::DEFAULT`], with the
    /// arrowhead on for an arrow.
    pub fn for_tool(tool: Tool) -> Style {
        Style {
            arrow_end: tool == Tool::Arrow,
            ..Style::DEFAULT
        }
    }

    /// In range (a file may hold anything): widths 1–4, opacities 10–100 %, palette indices
    /// wrapped, no study-only color.
    pub fn normalised(self) -> Style {
        let wrap = |c: Color| match c {
            Color::Palette(i) => Color::Palette(i % Self::COLORS),
            // A study part's own color means nothing on a drawing: its default color.
            Color::Own => Color::Palette(0),
            c => c,
        };
        let mut s = self;
        s.line = s.line.normalised();
        s.line.color = wrap(s.line.color);
        s.fill = s.fill.normalised();
        s.fill.color = wrap(s.fill.color);
        s.text.color = wrap(s.text.color);
        s
    }

    /// The line in color `c`; a fill that matched the old line color follows it (a zone's or
    /// a measure's fill stays its line's color unless it was set apart).
    pub fn with_line_color(self, c: Color) -> Style {
        let mut s = self;
        if s.fill.color == s.line.color {
            s.fill.color = c;
        }
        s.line.color = c;
        s
    }

    /// The line's color as a palette index, if it is one (the legacy single color).
    pub fn palette_index(&self) -> Option<u8> {
        match self.line.color {
            Color::Palette(i) => Some(i),
            _ => None,
        }
    }
}

impl Default for Style {
    fn default() -> Self {
        Style::DEFAULT
    }
}

impl Tool {
    /// Zones and measures have a fill.
    pub fn has_fill(self) -> bool {
        matches!(self, Tool::Rect | Tool::Measure)
    }

    /// Notes have text.
    pub fn has_text(self) -> bool {
        self == Tool::Note
    }

    /// Which extensions apply: (left, right). A ray always extends right, so only left is
    /// offered; a horizontal ray likewise.
    pub fn extends(self) -> (bool, bool) {
        match self {
            Tool::Trend | Tool::Rect => (true, true),
            Tool::Ray | Tool::HRay => (true, false),
            _ => (false, false),
        }
    }

    /// Whether the drawing can tag its price on the axis (an exact price: horizontal lines and
    /// rays, a zone's top and bottom).
    pub fn has_axis_tag(self) -> bool {
        matches!(self, Tool::HLine | Tool::HRay | Tool::Rect)
    }

    /// Whether its line has a type and width (a note's line is only its edge marker; a plugin
    /// tool draws levels, styled by their kinds).
    pub fn has_stroke(self) -> bool {
        !matches!(self, Tool::Note | Tool::Plugin(_))
    }

    /// Whether it can end in an arrowhead (trend lines and brush strokes off by default,
    /// arrows on).
    pub fn has_arrowhead(self) -> bool {
        matches!(self, Tool::Trend | Tool::Arrow | Tool::Brush)
    }
}

pub type DrawingId = u64;

/// One drawing. `a` is the first anchor; `b` the second for two-anchor tools (equal to `a`
/// otherwise). A horizontal line uses only `a.price`, a vertical line only `a.time`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drawing {
    pub id: DrawingId,
    pub tool: Tool,
    pub a: Anchor,
    pub b: Anchor,
    pub style: Style,
    /// A note's text (empty for other tools).
    pub text: String,
    /// A brush stroke's points in order, `a` first and `b` last (empty for other tools).
    pub points: Vec<Anchor>,
}

impl Drawing {
    pub fn new(tool: Tool, a: Anchor, b: Anchor, style: Style) -> Drawing {
        let b = if tool.anchors() == 2 { b } else { a };
        Drawing {
            id: 0,
            tool,
            a,
            b,
            style,
            text: String::new(),
            points: Vec::new(),
        }
    }

    /// A brush stroke through `points` (at least two; `a` and `b` are the first and last).
    pub fn stroke(points: Vec<Anchor>, style: Style) -> Option<Drawing> {
        let (&a, &b) = (points.first()?, points.last()?);
        (points.len() >= 2).then(|| Drawing {
            points,
            ..Drawing::new(Tool::Brush, a, b, style)
        })
    }

    /// The drawing with handle `i` (0 = `a`, 1 = `b`) moved to `at`.
    pub fn with_handle(&self, i: usize, at: Anchor) -> Drawing {
        let mut d = self.clone();
        match (i, self.tool.anchors()) {
            (0, 1) => {
                d.a = at;
                d.b = at;
            }
            (0, _) => d.a = at,
            _ => d.b = at,
        }
        d
    }

    /// Whether it is on the tick grid (`tick` units); a file may hold anything.
    pub fn on_grid(&self, tick: i64) -> bool {
        let t = tick.max(1);
        self.a.price.0 % t == 0
            && self.b.price.0 % t == 0
            && self.points.iter().all(|p| p.price.0 % t == 0)
    }
}

// ---- time axis --------------------------------------------------------------------------

/// Maps times to fractional bar indices of one chart's bars (its timeframe) and back.
#[derive(Copy, Clone, Debug)]
pub struct TimeAxis<'a> {
    pub view: BarsView<'a>,
}

impl<'a> TimeAxis<'a> {
    pub fn new(view: BarsView<'a>) -> TimeAxis<'a> {
        TimeAxis { view }
    }

    /// The fractional index of `t`: bar `i`'s start is `i`, its end `i + 1` (a gap between
    /// buckets collapses onto the next bar's start); outside the bars, by whole periods.
    /// `None` without bars.
    pub fn index_of(&self, t: UtcMillis) -> Option<f64> {
        let bars = self.view.bars;
        let (first, last) = (bars.first()?, bars.len() - 1);
        let p = self.view.period_ms.max(1) as f64;
        if t < first.time {
            return Some((t.0 - first.time.0) as f64 / p);
        }
        let i = bars.partition_point(|b| b.time <= t) - 1;
        let start = bars[i].time.0;
        if i == last && t >= self.view.end(i) {
            return Some(last as f64 + (t.0 - start) as f64 / p);
        }
        let len = (self.view.end(i).0 - start).max(1) as f64;
        Some(i as f64 + ((t.0 - start) as f64 / len).min(1.0))
    }

    /// The time at fractional index `i` ([`Self::index_of`]'s inverse): inside bar `k`'s
    /// bucket by the fraction elapsed, outside the bars by whole periods. `None` without bars.
    pub fn time_at(&self, i: f64) -> Option<UtcMillis> {
        let bars = self.view.bars;
        let (first, last) = (bars.first()?, bars.len() - 1);
        let p = self.view.period_ms.max(1) as f64;
        if i < 0.0 {
            return Some(UtcMillis(first.time.0 + (i * p).round() as i64));
        }
        let k = (i.floor() as usize).min(last);
        let start = bars[k].time.0;
        let frac = i - k as f64;
        // Past the newest bucket: by whole periods from its start (as `index_of` reads it).
        if k == last && frac >= 1.0 {
            return Some(UtcMillis(start + (frac * p).round() as i64));
        }
        let len = (self.view.end(k).0 - start).max(1) as f64;
        Some(UtcMillis(start + (frac.min(1.0) * len).round() as i64))
    }

    /// The start of slot `slot`'s bar; outside the bars, extrapolated by whole periods.
    pub fn slot_time(&self, slot: i64) -> Option<UtcMillis> {
        let bars = self.view.bars;
        let (first, last) = (bars.first()?, bars.len() as i64 - 1);
        let p = self.view.period_ms.max(1);
        Some(if slot < 0 {
            UtcMillis(first.time.0 + slot * p)
        } else if slot > last {
            UtcMillis(bars[last as usize].time.0 + (slot - last) * p)
        } else {
            bars[slot as usize].time
        })
    }

    /// The bar in slot `slot`, if there is one.
    pub fn bar(&self, slot: i64) -> Option<&'a Bar> {
        usize::try_from(slot)
            .ok()
            .and_then(|i| self.view.bars.get(i))
    }

    /// Plot-local x of `t`.
    pub fn x_of(&self, vp: &Viewport, t: UtcMillis) -> Option<f32> {
        self.index_of(t).map(|i| vp.index_to_x(i) as f32)
    }
}

/// Snap a pointer at plot-local (`x`, `y`) to an anchor: the start of the bar under it and a
/// price on the tick grid, or with `magnet` the bar's open, high, low or close nearest the
/// pointer (off the bars, the grid). `None` without bars.
pub fn snap_anchor(
    axis: &TimeAxis<'_>,
    vp: &Viewport,
    tick: i64,
    magnet: bool,
    x: f64,
    y: f64,
) -> Option<Anchor> {
    let slot = (vp.x_to_index(x) + 0.5).floor() as i64;
    let time = axis.slot_time(slot)?;
    let raw = vp.y_to_price(y);
    let price = match axis.bar(slot) {
        Some(bar) if magnet => magnet_price(bar, raw),
        _ => grid_price(raw, tick),
    };
    Some(Anchor { time, price })
}

/// Snap a pointer at plot-local (`x`, `y`) to the high or the low of the bar under it,
/// whichever is nearer the pointer, at the time that bar traded it: the first trade at that
/// price where the bars are built from trades (tick, volume, range bars), else the bar's start.
/// A drawing tool that marks swings uses it (`DrawSnap::HighLow`). `None` off the bars.
pub fn snap_extreme(axis: &TimeAxis<'_>, vp: &Viewport, x: f64, y: f64) -> Option<Anchor> {
    let slot = (vp.x_to_index(x) + 0.5).floor() as i64;
    let bar = axis.bar(slot)?;
    let raw = vp.y_to_price(y);
    let high = (bar.high.0 as f64 - raw).abs() <= (raw - bar.low.0 as f64).abs();
    let times = axis.view.trades.and_then(|tb| {
        // The trade data is the view's own bars' only when they are the same bars.
        (tb.len() == axis.view.bars.len()).then(|| tb.extreme_times(slot as usize))?
    });
    Some(match (high, times) {
        (true, Some((t, _))) => Anchor {
            time: t,
            price: bar.high,
        },
        (false, Some((_, t))) => Anchor {
            time: t,
            price: bar.low,
        },
        (true, None) => Anchor {
            time: bar.time,
            price: bar.high,
        },
        (false, None) => Anchor {
            time: bar.time,
            price: bar.low,
        },
    })
}

/// The tick-grid price nearest `raw` (units).
pub fn grid_price(raw: f64, tick: i64) -> Price {
    let t = tick.max(1) as f64;
    Price(((raw / t).round() * t) as i64)
}

// ---- projection -------------------------------------------------------------------------

/// A drawing in plot-local logical px for one frame. Lines are already extended or clipped
/// to the plot as drawn; `handles` are the anchors' points.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Projected {
    pub id: DrawingId,
    pub tool: Tool,
    pub style: Style,
    /// Line start and end; a zone's or measure's corners (any order); a note's anchor and the
    /// bottom-right of its text box (the chart widens it to the shaped text).
    pub p0: (f32, f32),
    pub p1: (f32, f32),
    pub handles: [(f32, f32); 2],
    pub n_handles: u8,
    /// The anchors' prices (for axis tags): `a`, `b`.
    pub prices: [Price; 2],
    /// A brush stroke's projected points ([`project_points`]), or a plugin drawing's levels
    /// as drawn ([`project_levels`]): their range in the frame's point buffer; empty for
    /// other tools.
    pub pts: (u32, u32),
}

/// Default size of a note's box before the chart measures its text (logical px).
pub const NOTE_BOX: (f32, f32) = (80.0, 18.0);

/// Project `d` for this frame. `None` when nothing of it can be placed (no bars) or it lies
/// wholly outside the plot (off-screen drawings are skipped, never clipped to a sliver).
pub fn project(d: &Drawing, axis: &TimeAxis<'_>, vp: &Viewport) -> Option<Projected> {
    let (w, h) = (vp.width as f32, vp.height as f32);
    let y = |p: Price| vp.price_to_y(p.0 as f64) as f32;
    let xa = axis.x_of(vp, d.a.time);
    let xb = axis.x_of(vp, d.b.time);
    let (ya, yb) = (y(d.a.price), y(d.b.price));
    let mut out = Projected {
        id: d.id,
        tool: d.tool,
        style: d.style,
        p0: (0.0, 0.0),
        p1: (0.0, 0.0),
        handles: [(0.0, 0.0); 2],
        n_handles: 1,
        prices: [d.a.price, d.b.price],
        pts: (0, 0),
    };
    let (ext_l, ext_r) = {
        let (l, r) = d.tool.extends();
        (l && d.style.extend_left, r && d.style.extend_right)
    };
    match d.tool {
        Tool::HLine => {
            if !(0.0..=h).contains(&ya) {
                return None;
            }
            out.p0 = (0.0, ya);
            out.p1 = (w, ya);
            out.handles[0] = (w * 0.5, ya);
        }
        Tool::HRay => {
            let x = xa?;
            // Anchored right of the plot it still crosses it when extended left.
            if !(0.0..=h).contains(&ya) || (x > w && !ext_l) {
                return None;
            }
            out.p0 = (if ext_l { 0.0 } else { x }, ya);
            out.p1 = (w, ya);
            out.handles[0] = (x, ya);
        }
        Tool::VLine => {
            let x = xa?;
            if !(0.0..=w).contains(&x) {
                return None;
            }
            out.p0 = (x, 0.0);
            out.p1 = (x, h);
            out.handles[0] = (x, h * 0.5);
        }
        Tool::Note => {
            let x = xa?;
            out.p0 = (x, ya);
            out.p1 = (x + NOTE_BOX.0, ya + NOTE_BOX.1);
            out.handles[0] = (x, ya);
            if x > w || x + NOTE_BOX.0 < 0.0 || ya > h || ya + NOTE_BOX.1 < 0.0 {
                return None;
            }
        }
        Tool::Rect | Tool::Measure => {
            let (x0, x1) = (xa?, xb?);
            // An extended zone runs to the plot's edge on that side (its handles stay put).
            let (lo, hi) = (x0.min(x1), x0.max(x1));
            let (lo, hi) = (
                if ext_l { lo.min(0.0) } else { lo },
                if ext_r { hi.max(w) } else { hi },
            );
            let (l, r) = if x0 <= x1 { (lo, hi) } else { (hi, lo) };
            out.p0 = (l, ya);
            out.p1 = (r, yb);
            out.handles = [(x0, ya), (x1, yb)];
            out.n_handles = 2;
            if lo.max(hi) < 0.0 || lo.min(hi) > w || ya.max(yb) < 0.0 || ya.min(yb) > h {
                return None;
            }
        }
        Tool::Brush => {
            // Its first and last points as handles (the selection's marks), its extent for
            // culling; the stroke itself is [`project_points`]'.
            let (x0, x1) = (xa?, xb?);
            out.handles = [(x0, ya), (x1, yb)];
            out.n_handles = 2;
            let (mut lo, mut hi, mut top, mut bottom) = (x0, x0, ya, ya);
            for p in &d.points {
                let x = axis.x_of(vp, p.time)?;
                let y = y(p.price);
                (lo, hi, top, bottom) = (lo.min(x), hi.max(x), top.min(y), bottom.max(y));
            }
            out.p0 = (lo, top);
            out.p1 = (hi, bottom);
            if hi < 0.0 || lo > w || bottom < 0.0 || top > h {
                return None;
            }
        }
        Tool::Plugin(_) => {
            // Its two points (handles) and the connector between them; its levels are the
            // levels layer's ([`project_levels`] places them for hit-testing). Anchors inside
            // a bar project onto that bar's centre (matching `levels::start_x` and
            // `levels::marker_xy`), so handles, dots and level starts line up on trade-built
            // bars whose anchors hold exact trade times. Never culled here: its levels run on
            // to the right of its points, so the caller keeps it while the connector or any
            // of its levels is on the plot.
            let bar_x = |t: UtcMillis| {
                axis.view
                    .bar_at(t)
                    .map(|i| vp.index_to_x(i as f64) as f32)
                    .or_else(|| axis.x_of(vp, t))
            };
            let (x0, x1) = (bar_x(d.a.time)?, bar_x(d.b.time)?);
            out.handles = [(x0, ya), (x1, yb)];
            out.n_handles = 2;
            out.p0 = (x0, ya);
            out.p1 = (x1, yb);
        }
        Tool::Trend | Tool::Ray | Tool::Arrow => {
            let (x0, x1) = (xa?, xb?);
            out.handles = [(x0, ya), (x1, yb)];
            out.n_handles = 2;
            let right = ext_r || d.tool == Tool::Ray;
            out.p0 = if ext_l {
                extend_to_edge((x1, yb), (x0, ya), w, h)
            } else {
                (x0, ya)
            };
            out.p1 = if right {
                extend_to_edge((x0, ya), (x1, yb), w, h)
            } else {
                (x1, yb)
            };
            let (lo, hi) = (out.p0.0.min(out.p1.0), out.p0.0.max(out.p1.0));
            let (top, bottom) = (out.p0.1.min(out.p1.1), out.p0.1.max(out.p1.1));
            if hi < 0.0 || lo > w || bottom < 0.0 || top > h {
                return None;
            }
        }
    }
    Some(out)
}

/// A brush stroke's points in plot-local px, appended to `out` (the frame's point buffer, which
/// never grows past its capacity: points past it are dropped). Returns their range in `out`.
pub fn project_points(
    d: &Drawing,
    axis: &TimeAxis<'_>,
    vp: &Viewport,
    out: &mut Vec<(f32, f32)>,
) -> (u32, u32) {
    let start = out.len();
    for p in &d.points {
        if out.len() >= out.capacity() {
            break;
        }
        if let Some(x) = axis.x_of(vp, p.time) {
            out.push((x, vp.price_to_y(p.price.0 as f64) as f32));
        }
    }
    (start as u32, out.len() as u32)
}

/// A plugin drawing's levels `map` as the levels layer draws them, into `out` (pushed only
/// within its capacity, so this never allocates): each level on the plot as two points, a
/// line as its two ends `(x0, y), (x1, y)` (from its start bar, or the left edge, to its end
/// bar, or the right edge: [`crate::levels::extent_x`]), a zone as its top-left and
/// bottom-right corners (`top < bottom`). Kinds `shown(slug)` refuses aren't drawn and are
/// skipped; so are VWAP-relative levels (drawn along the chart's VWAP, not a fixed price).
/// Only its first `limit` levels (those the levels layer's map holds), and at most
/// [`crate::levels::MAX_LEVELS`] placed, as `levels::place` caps a slot. Returns their range
/// in `out`, for [`Projected::pts`].
pub fn project_levels(
    map: &crate::levels::LevelMap,
    limit: usize,
    axis: &TimeAxis<'_>,
    vp: &Viewport,
    shown: impl Fn(&str) -> bool,
    out: &mut Vec<(f32, f32)>,
) -> (u32, u32) {
    let start = out.len();
    let h = vp.height as f32;
    // As `levels::place`, at most a slot's worth of levels are drawn.
    let mut placed = 0;
    for l in map.levels.iter().take(limit) {
        if out.len() + 2 > out.capacity() || placed == crate::levels::MAX_LEVELS {
            break;
        }
        if l.is_vwap_relative() || !map.kinds.get(usize::from(l.kind)).is_some_and(|k| shown(k)) {
            continue;
        }
        let Some((lo, hi)) = l.span_at(None) else {
            continue;
        };
        let (top, bottom) = (vp.price_to_y(hi) as f32, vp.price_to_y(lo) as f32);
        if bottom < 0.0 || top > h {
            continue;
        }
        placed += 1;
        let Some((x0, x1)) = crate::levels::extent_x(&axis.view, vp, l) else {
            continue;
        };
        out.push((x0, top));
        out.push((x1, bottom));
    }
    (start as u32, out.len() as u32)
}

/// Where plot point `p` is on a plugin drawing's levels as [`project_levels`] placed them
/// (`pts`): [`Hit::Body`] within `tol` of a line or of a zone's edge, else [`Hit::Inside`]
/// inside a zone (weak), else `None`. No allocation.
fn on_levels(pts: &[(f32, f32)], p: (f32, f32), tol: f32) -> Option<Hit> {
    let (x, y) = p;
    let mut inside = false;
    for &[a, b] in pts.as_chunks::<2>().0 {
        if (b.1 - a.1).abs() < f32::EPSILON {
            if segment_distance(p, a, b) <= tol {
                return Some(Hit::Body);
            }
            continue;
        }
        let (c, d) = ((a.0, b.1), (b.0, a.1));
        if [(a, c), (c, b), (b, d), (d, a)]
            .iter()
            .any(|&(s, e)| segment_distance(p, s, e) <= tol)
        {
            return Some(Hit::Body);
        }
        inside |= x >= a.0 && x <= b.0 && y >= a.1 && y <= b.1;
    }
    inside.then_some(Hit::Inside)
}

/// A freehand stroke as kept (plot px, at draw time): smoothed (each inner point averaged with
/// its neighbours, the ends kept), then simplified (Ramer-Douglas-Peucker: every smoothed
/// point stays within `eps` px of the result), with the tolerance raised until at most `cap`
/// points remain. The first and last points are always kept.
pub fn simplify_stroke(raw: &[(f32, f32)], eps: f32, cap: usize) -> Vec<(f32, f32)> {
    let cap = cap.max(2);
    // Drop repeats (a press that didn't move draws nothing).
    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(raw.len());
    for &p in raw {
        if pts.last() != Some(&p) {
            pts.push(p);
        }
    }
    if pts.len() <= 2 {
        return pts;
    }
    let smooth: Vec<(f32, f32)> = (0..pts.len())
        .map(|i| {
            if i == 0 || i == pts.len() - 1 {
                pts[i]
            } else {
                let (a, b, c) = (pts[i - 1], pts[i], pts[i + 1]);
                ((a.0 + 2.0 * b.0 + c.0) / 4.0, (a.1 + 2.0 * b.1 + c.1) / 4.0)
            }
        })
        .collect();
    let mut eps = eps.max(0.01);
    loop {
        let out = rdp(&smooth, eps);
        if out.len() <= cap {
            return out;
        }
        eps *= 1.5;
    }
}

/// Ramer-Douglas-Peucker on `pts` with tolerance `eps` (iterative, ends kept).
fn rdp(pts: &[(f32, f32)], eps: f32) -> Vec<(f32, f32)> {
    let n = pts.len();
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    let mut stack = vec![(0usize, n - 1)];
    while let Some((i, j)) = stack.pop() {
        let (mut far, mut at) = (0.0f32, 0usize);
        for k in i + 1..j {
            let d = segment_distance(pts[k], pts[i], pts[j]);
            if d > far {
                (far, at) = (d, k);
            }
        }
        if far > eps {
            keep[at] = true;
            stack.push((i, at));
            stack.push((at, j));
        }
    }
    pts.iter()
        .zip(keep)
        .filter_map(|(p, k)| k.then_some(*p))
        .collect()
}

/// From `a` through `b` to where the line leaves the plot `[0, w] × [0, h]` (or `b` itself
/// if the two coincide).
fn extend_to_edge(a: (f32, f32), b: (f32, f32), w: f32, h: f32) -> (f32, f32) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    if dx.abs() < 1e-6 && dy.abs() < 1e-6 {
        return b;
    }
    // The largest t >= 1 that stays inside the box, from each side the direction heads to.
    let mut t = f32::INFINITY;
    if dx > 0.0 {
        t = t.min((w - a.0) / dx);
    } else if dx < 0.0 {
        t = t.min(-a.0 / dx);
    }
    if dy > 0.0 {
        t = t.min((h - a.1) / dy);
    } else if dy < 0.0 {
        t = t.min(-a.1 / dy);
    }
    let t = t.max(1.0);
    (a.0 + dx * t, a.1 + dy * t)
}

// ---- hit-testing ------------------------------------------------------------------------

/// What a pointer is on.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Hit {
    /// Anchor handle `i` (drag to reshape).
    Handle(usize),
    /// The drawing itself (drag to move).
    Body,
    /// Only the inside of a plugin drawing's zone: a *weak* hit. A click there selects the
    /// drawing, but it never drags it, never takes a right-click, the Shift ruler, the hover
    /// cursor or a hover highlight, and any drawing's strong hit ([`Hit::Body`],
    /// [`Hit::Handle`]) at the same point wins over it ([`pick`]).
    Inside,
}

impl Hit {
    /// A strong hit: a handle or the drawing's line, edge or body.
    pub fn strong(self) -> bool {
        self != Hit::Inside
    }
}

/// Distance from `p` to the segment `a`–`b`.
pub fn segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 <= f32::EPSILON {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    let (cx, cy) = (a.0 + dx * t, a.1 + dy * t);
    ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
}

/// Whether (`x`, `y`) is on `d`: a handle within `handle_r` (only when `handles` is set, i.e.
/// the drawing is selected) or the drawing within `tol` (zones and measures on their edges,
/// notes anywhere inside; a brush stroke on any of its segments, a plugin drawing on its
/// points, its connector or its levels, `pts` being the frame's point buffer). A
/// brush stroke's handles only mark it: a press on one moves the stroke ([`Hit::Body`]).
pub fn hit(
    d: &Projected,
    pts: &[(f32, f32)],
    x: f32,
    y: f32,
    tol: f32,
    handles: bool,
    handle_r: f32,
) -> Option<Hit> {
    let p = (x, y);
    if d.tool == Tool::Brush {
        let s = pts
            .get(d.pts.0 as usize..d.pts.1 as usize)
            .unwrap_or_default();
        let on_handle = handles
            && d.handles[..usize::from(d.n_handles)]
                .iter()
                .any(|&(hx, hy)| (x - hx).abs() <= handle_r && (y - hy).abs() <= handle_r);
        let on = on_handle || s.windows(2).any(|w| segment_distance(p, w[0], w[1]) <= tol);
        return on.then_some(Hit::Body);
    }
    if handles {
        for i in 0..d.n_handles as usize {
            let (hx, hy) = d.handles[i];
            if (x - hx).abs() <= handle_r && (y - hy).abs() <= handle_r {
                return Some(Hit::Handle(i));
            }
        }
    }
    let inside = |a: (f32, f32), b: (f32, f32)| {
        x >= a.0.min(b.0) - tol
            && x <= a.0.max(b.0) + tol
            && y >= a.1.min(b.1) - tol
            && y <= a.1.max(b.1) + tol
    };
    // Zones and measures are hit on their edges only, so the chart still pans from inside a
    // wide zone; a note (a small text box) anywhere on it.
    let edges = |a: (f32, f32), b: (f32, f32)| {
        let (c, d) = ((a.0, b.1), (b.0, a.1));
        [(a, c), (c, b), (b, d), (d, a)]
            .iter()
            .any(|&(s, e)| segment_distance(p, s, e) <= tol)
    };
    let near = |(hx, hy): (f32, f32)| (x - hx).abs() <= handle_r && (y - hy).abs() <= handle_r;
    let on = match d.tool {
        Tool::Note => inside(d.p0, d.p1),
        // Its points, the connector between them and its levels as drawn (`pts`: lines and
        // zone edges within `tol`); only inside a zone, a weak hit.
        Tool::Plugin(_) => {
            if near(d.handles[0]) || near(d.handles[1]) || segment_distance(p, d.p0, d.p1) <= tol {
                return Some(Hit::Body);
            }
            let s = pts
                .get(d.pts.0 as usize..d.pts.1 as usize)
                .unwrap_or_default();
            return on_levels(s, p, tol);
        }
        Tool::Rect | Tool::Measure => edges(d.p0, d.p1),
        _ => segment_distance(p, d.p0, d.p1) <= tol,
    };
    on.then_some(Hit::Body)
}

/// The top-most drawing under the pointer: the selected drawing's handles first, then the
/// drawings from the last drawn (on top) back. A strong hit on any drawing beats every weak
/// one ([`Hit::Inside`]); with none, the top-most weak hit. Allocation-free.
pub fn pick(
    drawn: &[Projected],
    pts: &[(f32, f32)],
    selected: Option<DrawingId>,
    x: f32,
    y: f32,
    tol: f32,
    handle_r: f32,
) -> Option<(DrawingId, Hit)> {
    if let Some(s) = selected
        && let Some(d) = drawn.iter().find(|d| d.id == s)
        && let Some(h) = hit(d, pts, x, y, tol, true, handle_r)
        && (matches!(h, Hit::Handle(_)) || d.tool == Tool::Brush)
    {
        return Some((s, h));
    }
    let mut weak = None;
    for d in drawn.iter().rev() {
        match hit(d, pts, x, y, tol, false, handle_r) {
            Some(h) if h.strong() => return Some((d.id, h)),
            Some(h) if weak.is_none() => weak = Some((d.id, h)),
            _ => {}
        }
    }
    weak
}

// ---- measure ----------------------------------------------------------------------------

/// What a measure from `a` to `b` reads.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MeasureStats {
    /// Price change in units (`b - a`).
    pub units: i64,
    /// In ticks (exact when both anchors are on the grid).
    pub ticks: i64,
    /// Per contract, in cents (rounded half away from zero; display only).
    pub cents: i128,
    /// Bars between the anchors on the chart measured on.
    pub bars: i64,
    pub duration_ms: i64,
}

pub fn measure(
    a: Anchor,
    b: Anchor,
    axis: &TimeAxis<'_>,
    fmt: &PriceFormat,
    point_value: Ratio,
) -> MeasureStats {
    let units = b.price.0 - a.price.0;
    let bars = match (axis.index_of(a.time), axis.index_of(b.time)) {
        (Some(i), Some(j)) => (j - i).round() as i64,
        _ => 0,
    };
    // units × (scale num/den) points × (point value num/den) dollars × 100 cents.
    let num = i128::from(units) * i128::from(fmt.scale.num()) * i128::from(point_value.num) * 100;
    let den = i128::from(fmt.scale.den()) * i128::from(point_value.den);
    let cents = if den == 0 {
        0
    } else {
        let q = num / den;
        let r = num % den;
        if 2 * r.abs() >= den.abs() {
            q + num.signum() * den.signum()
        } else {
            q
        }
    };
    MeasureStats {
        units,
        ticks: units / fmt.tick.max(1),
        cents,
        bars,
        duration_ms: b.time.0 - a.time.0,
    }
}

/// Which parts a measure's readout shows. The app combines the user's choice (the measure's
/// menu) with its P&L display setting: off hides ticks and money whatever the choice.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MeasureParts {
    pub ticks: bool,
    pub points: bool,
    pub money: bool,
    pub bars: bool,
    pub time: bool,
}

impl MeasureParts {
    pub const ALL: MeasureParts = MeasureParts {
        ticks: true,
        points: true,
        money: true,
        bars: true,
        time: true,
    };
}

/// `MeasureStats` as one line, e.g.
/// `+12 ticks · +3.00 pts · +$1,500.00/contract · 85 bars · 1h 25m`, without allocating.
/// Points, bars and duration always show; ticks and money as `parts` says.
pub fn write_measure<W: std::fmt::Write>(
    s: &MeasureStats,
    fmt: &PriceFormat,
    parts: MeasureParts,
    out: &mut W,
) -> std::fmt::Result {
    const SEP: &str = " \u{b7} ";
    let sign = |v: i128| match v.signum() {
        1 => "+",
        -1 => "-",
        _ => "",
    };
    // Each shown part, a separator before all but the first.
    let mut first = true;
    let mut sep = |out: &mut W| -> std::fmt::Result {
        if std::mem::take(&mut first) {
            Ok(())
        } else {
            out.write_str(SEP)
        }
    };
    if parts.ticks {
        sep(out)?;
        write!(out, "{}{} ticks", sign(s.ticks.into()), s.ticks.abs())?;
    }
    if parts.points {
        sep(out)?;
        out.write_str(sign(s.units.into()))?;
        fmt.write(Price(s.units.abs()), out)?;
        out.write_str(" pts")?;
    }
    if parts.money {
        sep(out)?;
        write!(out, "{}$", sign(s.cents))?;
        write_thousands(s.cents.unsigned_abs() / 100, out)?;
        write!(out, ".{:02}/contract", s.cents.unsigned_abs() % 100)?;
    }
    if parts.bars {
        sep(out)?;
        write!(out, "{} bars", s.bars.abs())?;
    }
    if parts.time {
        sep(out)?;
        let mins = s.duration_ms.abs() / 60_000;
        match (mins / 1_440, (mins / 60) % 24, mins % 60) {
            (0, 0, m) => write!(out, "{m}m")?,
            (0, h, m) => write!(out, "{h}h {m:02}m")?,
            (d, h, _) => write!(out, "{d}d {h}h")?,
        }
    }
    Ok(())
}

/// `n` with US thousands separators (`1,500`), without allocating.
fn write_thousands<W: std::fmt::Write>(n: u128, out: &mut W) -> std::fmt::Result {
    if n >= 1_000 {
        write_thousands(n / 1_000, out)?;
        write!(out, ",{:03}", n % 1_000)
    } else {
        write!(out, "{n}")
    }
}

// ---- the set, with undo --------------------------------------------------------------------

/// One undoable change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Add(Drawing),
    Remove(Drawing),
    Edit { before: Drawing, after: Drawing },
    Clear(Vec<Drawing>),
}

/// A product's drawings, in drawing order (later on top), with undo and redo.
#[derive(Clone, Debug, Default)]
pub struct DrawingSet {
    items: Vec<Drawing>,
    next_id: DrawingId,
    undo: Vec<Change>,
    redo: Vec<Change>,
    revision: u64,
}

/// Undo steps kept per product.
pub const UNDO_DEPTH: usize = 100;

impl DrawingSet {
    /// From saved drawings (ids are kept; new ones continue after the largest).
    pub fn from_drawings(items: Vec<Drawing>) -> DrawingSet {
        let next_id = items.iter().map(|d| d.id).max().unwrap_or(0) + 1;
        DrawingSet {
            items,
            next_id,
            ..DrawingSet::default()
        }
    }

    pub fn items(&self) -> &[Drawing] {
        &self.items
    }

    /// New drawings get ids above `id` (ids held elsewhere, e.g. entries a file kept that
    /// this version can't use).
    pub fn reserve_ids_through(&mut self, id: DrawingId) {
        self.next_id = self.next_id.max(id + 1);
    }

    pub fn get(&self, id: DrawingId) -> Option<&Drawing> {
        self.items.iter().find(|d| d.id == id)
    }

    /// Bumped by every change (including undo and redo).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Add `d` (its id is assigned); returns the id.
    pub fn add(&mut self, mut d: Drawing) -> DrawingId {
        d.id = self.next_id.max(1);
        self.next_id = d.id + 1;
        let id = d.id;
        self.record(Change::Add(d));
        id
    }

    /// Replace drawing `after.id` with `after`. False if it isn't there or nothing changed.
    pub fn edit(&mut self, after: Drawing) -> bool {
        match self.get(after.id) {
            Some(before) if *before != after => {
                let before = before.clone();
                self.record(Change::Edit { before, after });
                true
            }
            _ => false,
        }
    }

    pub fn remove(&mut self, id: DrawingId) -> bool {
        match self.get(id).cloned() {
            Some(d) => {
                self.record(Change::Remove(d));
                true
            }
            None => false,
        }
    }

    /// Remove every drawing (one undo step).
    pub fn clear(&mut self) -> bool {
        if self.items.is_empty() {
            return false;
        }
        let all = self.items.clone();
        self.record(Change::Clear(all));
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(c) = self.undo.pop() else {
            return false;
        };
        self.apply(&c, true);
        self.redo.push(c);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(c) = self.redo.pop() else {
            return false;
        };
        self.apply(&c, false);
        self.undo.push(c);
        true
    }

    fn record(&mut self, c: Change) {
        self.apply(&c, false);
        self.undo.push(c);
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    fn apply(&mut self, c: &Change, reverse: bool) {
        self.revision += 1;
        match (c, reverse) {
            (Change::Add(d), false) | (Change::Remove(d), true) => self.insert(d.clone()),
            (Change::Add(d), true) | (Change::Remove(d), false) => {
                self.items.retain(|x| x.id != d.id)
            }
            (Change::Edit { after, .. }, false) => self.replace(after),
            (Change::Edit { before, .. }, true) => self.replace(before),
            (Change::Clear(_), false) => self.items.clear(),
            (Change::Clear(all), true) => self.items = all.clone(),
        }
    }

    /// Insert keeping id order (drawing order is creation order).
    fn insert(&mut self, d: Drawing) {
        let i = self.items.partition_point(|x| x.id < d.id);
        self.items.insert(i, d);
    }

    fn replace(&mut self, d: &Drawing) {
        if let Some(x) = self.items.iter_mut().find(|x| x.id == d.id) {
            *x = d.clone();
        }
    }
}

#[cfg(test)]
mod tests;
