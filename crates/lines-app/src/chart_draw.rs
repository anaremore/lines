//! A chart's drawings (roadmap 11): drawing mode, selection, dragging, the temporary
//! measure and note typing, and painting. The model is `lines_core::drawings`; the shared
//! per-product set is `crate::drawings_store`.
//!
//! Input is kept separable from the rest of the chart: drawings take a click only in a
//! drawing mode (a tool chosen) or on a drawing (its line, zone, note, or a selected one's
//! handle), and never a Ctrl+click (reserved for chart trading). Handlers record what was
//! pressed; the frame's `prepare` snaps the pointer (as the crosshair does), so previews and
//! drags always match what is drawn.
//!
//! Styles (decision 0026): each drawing paints its own [`Style`] (color, line type, width,
//! opacity, a zone's fill, extensions, the axis price tag; a note's text is the chart's). New
//! drawings take their tool's default (settings, "Save as default for ..."). The style editor
//! (`crate::style_editor`) is opened on one drawing at a time; every change it makes is one
//! undo step.

use std::sync::Arc;

use gpui::{Bounds, Hsla, PathBuilder, Pixels, Window, fill, point, px, size};
use lines_core::drawings::{
    Anchor, Drawing, DrawingId, Hit, MAX_STROKE, MeasureStats, Projected, Style, TimeAxis, Tool,
    grid_price, measure, pick, project, project_levels, project_points, simplify_stroke,
    snap_anchor, snap_extreme,
};
use lines_core::instrument::Ratio;
use lines_core::levels::clip_segment;
use lines_core::style::DashPattern;
use lines_core::{PriceFormat, UtcMillis, Viewport};

use crate::draw_tools::{BarsPrices, NoBars, PREVIEW, ToolMaps};
use crate::drawings_store::{MAX_NOTE, ProductDrawings};
use crate::style_editor::{Outcome, StyleEditor};
use crate::text_edit::{Mouse, TextEdit};
use crate::theme::{Theme, drawing_dash};

/// Whether a press on the plot is the Shift+drag ruler's: Shift without Ctrl/Cmd or Alt, no
/// tool chosen, and nothing under it that keeps its own press (an order's tag, marker or
/// handle, the position tag, a drawing or its handles).
pub fn shift_measures(
    shift: bool,
    other_modifier: bool,
    tool_chosen: bool,
    order_under: bool,
    drawing_under: bool,
) -> bool {
    shift && !other_modifier && !tool_chosen && !order_under && !drawing_under
}

/// Each tool's style for new drawings, in `Tool::ALL` order.
pub type ToolStyles = [Style; Tool::ALL.len()];

/// `tool`'s place in `Tool::ALL` (and in [`ToolStyles`]).
pub fn tool_index(tool: Tool) -> usize {
    Tool::ALL.iter().position(|t| *t == tool).unwrap_or(0)
}

/// Pointer tolerance for a line (logical px).
pub const HIT_TOL: f32 = 5.0;
/// Half the size of a selected drawing's handle squares (logical px).
pub const HANDLE_R: f32 = 5.0;
/// A press that moves less than this is a click (two-anchor tools: click, click).
const CLICK_SLOP: f32 = 4.0;
/// A brush stroke's simplification tolerance (logical px at draw time).
const STROKE_EPS: f32 = 1.0;
/// Raw points a brush stroke records while drawn (one per frame the pointer moved).
const STROKE_RAW: usize = 8192;

/// Each tool's style for new drawings before any saved default (`Style::for_tool`: an arrow's
/// head on).
pub fn tool_defaults() -> ToolStyles {
    Tool::ALL.map(Style::for_tool)
}

/// What a press on a drawing started.
#[derive(Clone, Debug)]
struct Drag {
    hit: Hit,
    /// The drawing as it was, and the anchor under the pointer at the press.
    original: Drawing,
    from: Anchor,
    /// Where it was pressed (plot px): a release within `CLICK_SLOP` is a click (select only).
    press: (f32, f32),
}

/// What a key did.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Handled,
    Ignored,
}

/// The chart's drawing state.
pub struct ChartDrawings {
    data: Arc<ProductDrawings>,
    /// `data.revision()` last drawn.
    seen: u64,
    /// Hidden on this chart (saved with the pane): nothing drawn, nothing hit.
    pub hidden: bool,
    /// Drawing mode: the tool to place next.
    tool: Option<Tool>,
    /// A two-anchor tool's first anchor, and where it was pressed (plot px).
    pending: Option<(Anchor, (f32, f32))>,
    pub selected: Option<DrawingId>,
    drag: Option<Drag>,
    /// A drag's drawing this frame (committed on release as one undo step).
    dragged: Option<Drawing>,
    /// A press inside a plugin drawing's zone only (a weak hit, `Hit::Inside`): the chart pans;
    /// released without moving (a click), the drawing is selected. Where it was pressed.
    weak_press: Option<(DrawingId, (f32, f32))>,
    /// The temporary measure (pinned with Enter).
    measure: Option<(Anchor, Anchor)>,
    /// A Shift+drag measure in progress: the measure tool and its first anchor are set for
    /// this press only, and the release ends it (`quick_down`).
    quick: bool,
    /// The pointer's last anchor during a Shift+drag (a release off the plot ends there).
    quick_at: Option<Anchor>,
    /// The temporary measure being moved or resized by a drag on it.
    measure_drag: Option<MeasureDrag>,
    /// A note being typed at an anchor.
    note: Option<(Anchor, TextEdit)>,
    /// The placed note whose text `note` is editing (Enter on a selected note, or its menu's
    /// "Edit text…"): Enter writes it back (one undo step), Esc leaves it as it was. None
    /// while a new note is typed.
    note_editing: Option<DrawingId>,
    /// A brush stroke being drawn.
    stroke: Option<Stroke>,
    /// Each tool's style for new drawings (the saved defaults; the restyle keys change them
    /// for this session when nothing is selected).
    pub defaults: ToolStyles,
    /// The style editor, open on a drawing.
    editor: Option<(DrawingId, StyleEditor)>,
    /// The drawing as the color picker previews it (painted in place of the saved one; saved,
    /// one undo step, when the color is kept).
    restyled: Option<Drawing>,
    /// "Delete all for <product>" waiting for Enter.
    pub confirm_clear: bool,
    /// The pointer, plot-local (for previews and drags; set by the chart each frame).
    pointer: Option<(f32, f32)>,
    // ---- this frame (prepare → paint) ----
    drawn: Vec<Projected>,
    /// Brush strokes' projected points (`Projected::pts` index it; grows only with them).
    pts: Vec<(f32, f32)>,
    /// Note texts, by drawn index (copied once per change, not per frame).
    notes: Vec<(DrawingId, String)>,
    preview: Option<Projected>,
    /// Pinned measures' readings, by drawn index.
    pinned: Vec<(usize, MeasureStats)>,
    measure_drawn: Option<(Projected, MeasureStats)>,
    note_drawn: Option<Projected>,
    /// The plot's size this frame (px).
    plot: (f32, f32),
    /// The plugin drawing tools serving this product and their drawings' levels
    /// (`crate::draw_tools`), updated in `prepare` when a drawing's points change.
    tools: ToolMaps,
    /// The first and last visible bar's start (last `prepare`): a plugin tool's strip.
    visible: Option<(UtcMillis, UtcMillis)>,
    /// The chart's market clock (plugin tools that read prices).
    now: Option<UtcMillis>,
    /// The selected plugin drawing's point its card describes (0: `a`, 1: `b`): the handle
    /// last pressed, `b` after a placement.
    card_point: usize,
}

impl ChartDrawings {
    pub fn new(data: Arc<ProductDrawings>) -> ChartDrawings {
        let tools = ToolMaps::new(lines_feed::levels::DrawToolContext {
            product: data.product.clone(),
            contract: None,
        });
        ChartDrawings {
            tools,
            data,
            seen: u64::MAX,
            hidden: false,
            tool: None,
            pending: None,
            selected: None,
            drag: None,
            dragged: None,
            weak_press: None,
            measure: None,
            quick: false,
            quick_at: None,
            measure_drag: None,
            note: None,
            note_editing: None,
            stroke: None,
            defaults: tool_defaults(),
            editor: None,
            restyled: None,
            confirm_clear: false,
            pointer: None,
            drawn: Vec::with_capacity(64),
            pts: Vec::new(),
            notes: Vec::new(),
            preview: None,
            pinned: Vec::with_capacity(8),
            measure_drawn: None,
            note_drawn: None,
            plot: (0.0, 0.0),
            visible: None,
            now: None,
            card_point: 1,
        }
    }

    /// Another product's drawings (the chart switched markets): anything in progress ends.
    pub fn set_data(&mut self, data: Arc<ProductDrawings>) {
        if !Arc::ptr_eq(&data, &self.data) {
            // A color the picker previews is kept, on the product it was chosen for.
            self.close_editor();
            *self = ChartDrawings {
                hidden: self.hidden,
                defaults: self.defaults,
                ..ChartDrawings::new(data)
            };
        }
    }

    /// Horizontal lines and rays that carry text, `(text, price)`: names for prices in the
    /// Commands menu's order words (`crate::chart_refs`). None while drawings are hidden.
    pub fn labelled_levels(&self) -> Vec<(String, lines_core::Price)> {
        if self.hidden {
            return Vec::new();
        }
        self.data
            .lock()
            .items()
            .iter()
            .filter(|d| matches!(d.tool, Tool::HLine | Tool::HRay) && !d.text.trim().is_empty())
            .map(|d| (d.text.trim().to_owned(), d.a.price))
            .collect()
    }

    #[cfg(test)]
    pub fn data(&self) -> &Arc<ProductDrawings> {
        &self.data
    }

    /// New drawings or edits (from any chart of the product) since the last frame.
    pub fn changed(&mut self) -> bool {
        let r = self.data.revision();
        let changed = r != self.seen;
        self.seen = r;
        changed
    }

    pub fn tool(&self) -> Option<Tool> {
        self.tool
    }

    /// The plugin drawing tools on this chart and their levels (the toolbar's buttons; the
    /// levels layer's maps).
    pub fn tool_maps(&self) -> &ToolMaps {
        &self.tools
    }

    /// The plugin drawing tools on this chart, to change (a tool's button redraws it).
    pub fn tool_maps_mut(&mut self) -> &mut ToolMaps {
        &mut self.tools
    }

    /// Whether `tool` is a plugin tool whose points snap to bars' highs and lows
    /// (`DrawSnap::HighLow`).
    fn snaps_extremes(&self, tool: Tool) -> bool {
        match tool {
            Tool::Plugin(p) => self
                .tools
                .tool(p.id)
                .is_some_and(|t| t.snap() == lines_feed::levels::DrawSnap::HighLow),
            _ => false,
        }
    }

    /// The tool whose points the pointer places or moves now: the chosen tool, else a drag's.
    fn placing(&self) -> Option<Tool> {
        self.tool
            .or_else(|| self.drag.as_ref().map(|d| d.original.tool))
    }

    /// The pointer at plot-local (`x`, `y`) as an anchor for what it places or moves now: a
    /// bar's high or low at its trade time for a tool that snaps to them, else
    /// [`snap_anchor`]'s (the grid, or the magnet).
    pub fn snap(
        &self,
        axis: &TimeAxis<'_>,
        vp: &Viewport,
        tick: i64,
        magnet: bool,
        x: f64,
        y: f64,
    ) -> Option<Anchor> {
        match self.placing() {
            Some(t) if self.snaps_extremes(t) => snap_extreme(axis, vp, x, y),
            _ => snap_anchor(axis, vp, tick, magnet, x, y),
        }
    }

    /// The first and last visible bar's start, as of the last frame.
    pub fn visible(&self) -> Option<(UtcMillis, UtcMillis)> {
        self.visible
    }

    /// The selected plugin drawing's point its card describes (0: `a`, 1: `b`).
    pub fn card_point(&self) -> usize {
        self.card_point
    }

    /// The selected drawing, if it is a plugin tool's: its tool id and its points.
    pub fn selected_plugin(&self) -> Option<(&'static str, DrawingId, Anchor, Anchor)> {
        let id = self.selected.filter(|_| !self.hidden)?;
        let set = self.data.lock();
        let d = set.get(id)?;
        match d.tool {
            Tool::Plugin(p) => Some((p.id, id, d.a, d.b)),
            _ => None,
        }
    }

    /// The selected plugin drawing's projected handle for its point card (plot-local px), as
    /// of the last `prepare`.
    pub fn selected_plugin_handle(&self) -> Option<(f32, f32)> {
        let (_, id, _, _) = self.selected_plugin()?;
        let p = self.drawn.iter().find(|p| p.id == id)?;
        let i = self.card_point.min(usize::from(p.n_handles.max(1)) - 1);
        Some(p.handles[i])
    }

    /// Whether any serving plugin tool's overlay key moved since the last frame.
    pub fn overlay_changed(&self) -> bool {
        let view = self.visible.map(|visible| lines_feed::levels::DrawView {
            visible,
            now: self.now,
        });
        self.tools.overlay_changed(view)
    }

    /// Swap the selected plugin drawing's two points (its tool names them: the point card's
    /// buttons). One undo step. Keeps the card on the same physical point (now the other role).
    pub fn swap_selected_points(&mut self) -> bool {
        let Some(id) = self.selected.filter(|_| !self.hidden) else {
            return false;
        };
        let Some(mut d) = self.data.lock().get(id).cloned() else {
            return false;
        };
        if !d.tool.is_plugin() {
            return false;
        }
        std::mem::swap(&mut d.a, &mut d.b);
        if self.data.change(|s| (s.edit(d), true)) {
            self.card_point = 1 - self.card_point.min(1);
            true
        } else {
            false
        }
    }

    /// The chart's market clock (plugin tools that read prices).
    pub fn set_now(&mut self, now: Option<UtcMillis>) {
        self.now = now;
    }

    /// The chart's contract (plugin tools draw for it).
    pub fn set_contract(&mut self, contract: Option<lines_core::ContractKey>) {
        self.tools.set_contract(contract);
    }

    /// A clipboard key (`crate::field_clip`) on the note being typed. Returns the text to
    /// copy, if any.
    pub fn clip(&mut self, op: crate::field_clip::Clip, pasted: Option<&str>) -> Option<String> {
        let (_, text) = self.note.as_mut()?;
        text.clip(op, pasted, MAX_NOTE, |_| true)
    }

    /// A press or drag on the note being typed, at a text offset (the chart hit-tests it).
    pub fn note_mouse(&mut self, m: Mouse) {
        if let Some((_, text)) = self.note.as_mut() {
            text.mouse(m);
        }
    }

    /// Typing a note: every key goes to it.
    pub fn typing(&self) -> bool {
        self.note.is_some() || self.confirm_clear
    }

    /// Whether Enter or Esc has a drawing gesture to act on, so it goes there before a staged
    /// order (`chart_trade::staged_takes_key`): Esc backs out of a tool, a placement, a measure
    /// or a drag; Enter pins a measure or edits the selected note. A selection alone doesn't hold Esc: it stays on screen
    /// after the gesture, and the staged order is the more recent thing to back out of.
    pub fn wants(&self, key: &str) -> bool {
        self.typing()
            || match key {
                "escape" => {
                    self.stroke.is_some()
                        || self.tool.is_some()
                        || self.pending.is_some()
                        || self.measure_drag.is_some()
                        || self.measure.is_some()
                        || self.drag.is_some()
                }
                // A measure to pin, or a selected note to edit: never a staged order sent by
                // an Enter meant for the note.
                "enter" => self.measure.is_some() || self.can_edit_note(),
                _ => false,
            }
    }

    /// Drop the temporary measure (not a pinned one): an order staged after it takes Enter.
    pub fn drop_measure(&mut self) {
        self.measure = None;
        self.measure_drag = None;
    }

    /// Choose a tool (again: leave drawing mode).
    pub fn set_tool(&mut self, tool: Tool) {
        self.end_quick();
        self.measure_drag = None;
        self.pending = None;
        self.note = None;
        self.note_editing = None;
        self.stroke = None;
        self.measure = None;
        self.tool = (self.tool != Some(tool)).then_some(tool);
        if self.tool.is_some() {
            self.hidden = false;
            self.selected = None;
        }
    }

    /// Show or hide the drawings on this chart. Hiding ends everything in progress (tool,
    /// note, measure, selection, drag), so nothing hidden can be deleted or moved.
    pub fn set_hidden(&mut self, hidden: bool) {
        if hidden {
            self.tool = None;
            self.pending = None;
            self.note = None;
            self.note_editing = None;
            self.stroke = None;
            self.measure = None;
            self.measure_drag = None;
            self.selected = None;
            self.drag = None;
            self.dragged = None;
            self.weak_press = None;
            self.confirm_clear = false;
            self.close_editor();
        }
        self.hidden = hidden;
    }

    /// The style for a new `tool` drawing.
    pub fn default_style(&self, tool: Tool) -> Style {
        self.defaults[tool_index(tool)]
    }

    /// The drawing under plot-local (`x`, `y`), if any (top-most).
    /// Strong hits only: inside a plugin drawing's zone (`Hit::Inside`) is no drawing here, so
    /// a right-click there keeps the chart's price items and the Shift ruler starts there.
    pub fn hit_at(&self, x: f32, y: f32) -> Option<DrawingId> {
        self.strong_at(x, y).map(|(id, _)| id)
    }

    /// The drawing strongly hit at plot-local (`x`, `y`) (top-most; a weak hit inside a plugin
    /// drawing's zone doesn't count). `None` with drawings hidden.
    fn strong_at(&self, x: f32, y: f32) -> Option<(DrawingId, Hit)> {
        if self.hidden {
            return None;
        }
        pick(
            &self.drawn,
            &self.pts,
            self.selected,
            x,
            y,
            HIT_TOL,
            HANDLE_R,
        )
        .filter(|(_, h)| h.strong())
    }

    /// A double click at plot-local (`x`, `y`): the drawing whose style editor it opens. Never
    /// with Ctrl/Cmd (chart trading's), in drawing mode, or with drawings hidden.
    pub fn double_click(&self, x: f32, y: f32, ctrl: bool) -> Option<DrawingId> {
        if ctrl || self.tool.is_some() {
            return None;
        }
        self.hit_at(x, y)
    }

    /// A right click at plot-local (`x`, `y`): the drawing under it becomes the selection (the
    /// pane menu then offers its style); on empty chart the selection clears, so the menu never
    /// offers an older selection (one scrolled off screen). Whether a drawing is selected.
    pub fn right_click(&mut self, x: f32, y: f32) -> bool {
        if self.hidden || self.tool.is_some() {
            return false;
        }
        self.selected = self.hit_at(x, y);
        self.selected.is_some()
    }

    /// The selected drawing's tool, if it is shown on this chart now.
    pub fn selected_tool(&self) -> Option<Tool> {
        if self.hidden {
            return None;
        }
        let id = self.selected?;
        self.drawn.iter().find(|d| d.id == id).map(|d| d.tool)
    }

    /// Whether the selection is a drawing shown on this chart now (the pane menu's "Drawing
    /// style…", Alt+S).
    pub fn selection_shown(&self) -> bool {
        !self.hidden
            && self
                .selected
                .is_some_and(|id| self.drawn.iter().any(|d| d.id == id && !d.tool.is_plugin()))
    }

    /// A drawing command that needs only the drawings (the chart handles choosing a tool and
    /// opening the style editor): undo/redo, delete, show/hide, the quick restyles, pin.
    pub fn run(&mut self, cmd: crate::commands::DrawCmd) {
        use crate::commands::DrawCmd;
        use lines_core::style::LineType;
        match cmd {
            DrawCmd::Undo => {
                self.undo();
            }
            DrawCmd::Redo => {
                self.redo();
            }
            DrawCmd::DeleteSelected => {
                self.delete_selected();
            }
            DrawCmd::ToggleVisible => {
                let hide = !self.hidden;
                self.set_hidden(hide);
            }
            DrawCmd::DeleteAll => self.confirm_clear = self.count() > 0,
            DrawCmd::NextColor => self.restyle(next_color),
            DrawCmd::ToggleWidth => self.restyle(|mut s| {
                s.line.width = s.line.width % lines_core::style::MAX_WIDTH + 1;
                s
            }),
            DrawCmd::ToggleDashed => self.restyle(|mut s| {
                s.line.line = match s.line.line {
                    LineType::Solid => LineType::Dashed,
                    _ => LineType::Solid,
                };
                s
            }),
            DrawCmd::PinMeasure => {
                self.pin_measure();
            }
            DrawCmd::RemoveMeasure => {
                self.measure = None;
                self.measure_drag = None;
            }
            DrawCmd::MeasurePart(_) => {}
            DrawCmd::Tool(_) | DrawCmd::Style => {}
        }
    }

    /// Why "Drawing style…" (Alt+S, the palette) can't open with no drawing selected on
    /// screen: the reason shown as a notice.
    pub fn style_unavailable(&self) -> &'static str {
        if self.hidden {
            "Drawings are hidden on this chart: show them to style one"
        } else if self.count() == 0 {
            "No drawings on this chart to style"
        } else {
            "Select a drawing first: click it (or double-click to open its style)"
        }
    }

    /// Drawing `id`'s extent on screen this frame, plot-local (x0, y0, x1, y1): a note with
    /// its box, a line with its handles. `None` when it isn't drawn.
    pub fn extent(&self, id: DrawingId) -> Option<(f32, f32, f32, f32)> {
        let d = self.drawn.iter().find(|d| d.id == id)?;
        // A note's `p1` is its box's far corner (`set_note_box`).
        let (mut x0, mut y0) = (d.p0.0.min(d.p1.0), d.p0.1.min(d.p1.1));
        let (mut x1, mut y1) = (d.p0.0.max(d.p1.0), d.p0.1.max(d.p1.1));
        for &(x, y) in &d.handles[..usize::from(d.n_handles)] {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
        Some((x0, y0, x1, y1))
    }

    // ---- the style editor ---------------------------------------------------------------

    /// Open the style editor on drawing `id` (selected). False if it isn't there.
    pub fn open_editor(&mut self, id: DrawingId) -> bool {
        let Some(d) = self.data.lock().get(id).cloned() else {
            return false;
        };
        // A plugin tool's levels are styled by kind (the Studies menu), not as a drawing.
        if self.hidden || d.tool.is_plugin() {
            return false;
        }
        self.tool = None;
        self.pending = None;
        self.drag = None;
        self.dragged = None;
        self.selected = Some(id);
        self.editor = Some((id, StyleEditor::for_drawing(d.tool, &d.style)));
        true
    }

    /// Close the editor. A color the picker still previews is kept (saved, one undo step):
    /// closing it any way but Esc keeps the color. (The chart keeps it through the editor
    /// first, so it is also remembered among the recent colors; this is the backstop.)
    pub fn close_editor(&mut self) -> bool {
        // (The lock is released before the change takes it again.)
        let saved = self
            .restyled
            .take()
            .and_then(|r| Some((self.data.lock().get(r.id).cloned()?, r.style)));
        if let Some((mut d, style)) = saved
            && d.style != style
        {
            d.style = style;
            self.data.change(|s| (s.edit(d), ()));
        }
        self.editor.take().is_some()
    }

    /// The open editor, to update in place (the recent colors).
    pub fn editor_mut(&mut self) -> Option<&mut StyleEditor> {
        self.editor.as_mut().map(|(_, e)| e)
    }

    /// The open editor, kept in step with its drawing (an undo or another chart may change
    /// it; deleted or hidden, the editor closes).
    pub fn editor(&mut self) -> Option<&StyleEditor> {
        let (id, _) = self.editor.as_ref()?;
        let d = self.data.lock().get(*id).cloned();
        match d {
            Some(d) if !self.hidden => {
                let previewing = self.restyled.is_some();
                let (_, e) = self.editor.as_mut()?;
                // (Not while the picker previews: the drawing is saved when it is kept.)
                if !previewing && e.drawing_style(&d.style) != d.style {
                    e.sync_drawing(&d.style);
                }
                Some(&*e)
            }
            _ => {
                self.editor = None;
                self.restyled = None;
                None
            }
        }
    }

    /// The editor's eyedropper is armed.
    pub fn dropping(&self) -> bool {
        self.editor.as_ref().is_some_and(|(_, e)| e.dropper)
    }

    /// The drawing the editor is open on.
    pub fn editor_target(&self) -> Option<DrawingId> {
        self.editor.as_ref().map(|(id, _)| *id)
    }

    pub fn editing(&self) -> bool {
        self.editor.is_some()
    }

    /// Feed the editor a key, click or tab change and apply what it changed (one undo step).
    /// With "save as default", also the drawing's tool and style to save.
    pub fn edit_style(
        &mut self,
        f: impl FnOnce(&mut StyleEditor) -> Outcome,
    ) -> (Outcome, Option<(Tool, Style)>) {
        let Some((id, e)) = self.editor.as_mut() else {
            return (Outcome::Nothing, None);
        };
        let id = *id;
        let was_picking = e.custom.is_some();
        let out = f(e);
        let Some(mut d) = self.data.lock().get(id).cloned() else {
            self.editor = None;
            self.restyled = None;
            return (Outcome::Close, None);
        };
        let (style, picking) = match &self.editor {
            Some((_, e)) => (e.drawing_style(&d.style), e.custom.is_some()),
            None => (d.style, false),
        };
        if out == Outcome::Preview {
            // Painted in place of the saved drawing until the color is kept.
            d.style = style;
            self.restyled = Some(d);
            return (Outcome::Preview, None);
        }
        // With the picker closed the editor holds the style to keep, whatever the input was
        // (a click on "Save as default" or another row keeps the previewed color first).
        // Saved only when it differs: one undo step, none for a revert.
        // Only a change, or the input that closed the picker (keeping its color), writes: a
        // plain move never saves the editor's copy over another chart's newer edit.
        if out == Outcome::Changed || (was_picking && !picking) {
            self.restyled = None;
            if style != d.style {
                d.style = style;
                let edited = d.clone();
                self.data.change(|s| (s.edit(edited), ()));
            }
        }
        match out {
            Outcome::SaveDefault => {
                self.defaults[tool_index(d.tool)] = d.style;
                (Outcome::SaveDefault, Some((d.tool, d.style)))
            }
            Outcome::Close => {
                self.editor = None;
                self.restyled = None;
                (Outcome::Close, None)
            }
            o => (o, None),
        }
    }

    /// The button was released where the chart didn't see it (another window took the
    /// pointer): a drag in progress is dropped, the drawing stays as it was.
    pub fn release_lost(&mut self) -> bool {
        self.dragged = None;
        // A brush stroke ends where the pointer last was (kept, as on a release).
        if let Some(st) = &mut self.stroke
            && !st.done
        {
            st.done = true;
            return true;
        }
        // A measure drag ends where it was last drawn.
        let measured = self.measure_drag.take().is_some();
        // A Shift+drag whose release was missed ends where the pointer last was.
        let quick = self.quick;
        if quick {
            let first = self.pending.map(|(a, _)| a);
            let last = self.quick_at;
            self.end_quick();
            self.measure = first.zip(last).filter(|(a, b)| a != b);
        }
        self.drag.take().is_some() || quick || measured
    }

    fn end_quick(&mut self) {
        if self.quick {
            self.quick = false;
            self.tool = None;
            self.pending = None;
        }
        self.quick_at = None;
    }

    /// Shift+press at plot-local (`x`, `y`) on empty plot: a measure from here, ended by the
    /// release (no tool to pick first; Alt+U and two clicks stay). The chart calls it only
    /// when no order line, tag or handle, and no drawing, is under the press, and with no
    /// tool chosen. False with no bars to anchor to (the chart then does nothing with the press).
    pub fn quick_down(&mut self, x: f32, y: f32, anchor: Option<Anchor>) -> bool {
        if self.tool.is_some() || self.drag.is_some() {
            return false;
        }
        let Some(at) = anchor else {
            return false;
        };
        if self.note.is_some() {
            self.commit_note();
        }
        self.hidden = false;
        self.selected = None;
        self.measure = None;
        self.measure_drag = None;
        // A pending "Delete all" must not take the Enter that pins this measure.
        self.confirm_clear = false;
        self.tool = Some(Tool::Measure);
        self.pending = Some((at, (x, y)));
        self.quick = true;
        self.quick_at = Some(at);
        true
    }

    /// Esc: cancel the tool, then the measure, then the selection.
    pub fn cancel(&mut self) -> bool {
        if self.stroke.take().is_some() {
            return true; // the stroke goes; the brush stays chosen
        }
        if self.tool.is_some() || self.pending.is_some() || self.note.is_some() {
            self.measure_drag = None;
            self.quick = false;
            self.quick_at = None;
            self.tool = None;
            self.pending = None;
            self.note = None;
            self.note_editing = None;
        } else if self.confirm_clear {
            self.confirm_clear = false;
        } else if let Some(md) = self.measure_drag.take() {
            self.measure = Some(md.original);
        } else if self.measure.is_some() {
            self.measure = None;
        } else if self.selected.is_some() || self.drag.is_some() {
            self.selected = None;
            self.drag = None;
            self.dragged = None;
            self.weak_press = None;
        } else {
            return false;
        }
        true
    }

    /// The pointer this frame (plot-local), or `None` off the plot.
    pub fn set_pointer(&mut self, p: Option<(f32, f32)>) {
        self.pointer = p;
        // A brush stroke records the pointer each frame it moved (`prepare` keeps only what is
        // on the plot, in data space).
        if let (Some(st), Some(at)) = (&mut self.stroke, p)
            && !st.done
        {
            st.sample(at);
        }
    }

    /// Screenshots (`--move-measure`): the measure moved as a drag inside it from `from` to
    /// `to` would move it (the same bar and tick steps).
    #[cfg_attr(not(feature = "screenshot"), allow(dead_code))]
    pub fn screenshot_move_measure(
        &mut self,
        from: Anchor,
        to: Anchor,
        axis: &TimeAxis<'_>,
        tick: i64,
    ) {
        if let Some(m) = self.measure {
            let d = MeasureDrag {
                grip: Grip::Move,
                original: m,
                from,
                press: (0.0, 0.0),
            };
            self.measure = Some(d.follow(to, axis, tick));
        }
    }

    /// A press at plot-local (`x`, `y`) on the temporary measure (drawn over the drawings):
    /// it moves or resizes it ([`grip`]). The chart asks before [`Self::on_down`], never with
    /// a tool chosen, Ctrl or Shift (a new ruler), or over an order's tag (its own press).
    pub fn measure_down(&mut self, x: f32, y: f32, anchor: Option<Anchor>) -> bool {
        if self.tool.is_some() || self.hidden {
            return false;
        }
        let (Some(g), Some((a, b)), Some(from)) =
            (self.measure_grip_at(x, y), self.measure, anchor)
        else {
            return false;
        };
        if self.note.is_some() {
            self.commit_note();
        }
        self.selected = None;
        self.measure_drag = Some(MeasureDrag {
            grip: g,
            original: (a, b),
            from,
            press: (x, y),
        });
        true
    }

    /// Whether a press at plot-local (`x`, `y`) belongs to the drawings (else the chart
    /// pans or scales as usual). `anchor`: the pointer snapped (grid or magnet). Ctrl+click
    /// never does: it is reserved for chart trading.
    pub fn on_down(&mut self, x: f32, y: f32, ctrl: bool, anchor: Option<Anchor>) -> bool {
        if ctrl || self.hidden {
            return false;
        }
        if self.note.is_some() {
            self.commit_note();
        }
        if let Some(tool) = self.tool {
            let Some(at) = anchor else {
                return true; // no bars yet: nothing to anchor to
            };
            match (tool.anchors(), self.pending) {
                // The brush draws while the button is held (`set_pointer`); the release ends it.
                _ if tool == Tool::Brush => {
                    let mut st = Stroke::new();
                    st.sample((x, y));
                    self.stroke = Some(st);
                }
                (1, _) if tool == Tool::Note => {
                    self.note = Some((at, TextEdit::default()));
                    self.note_editing = None;
                    self.tool = None;
                }
                (1, _) => {
                    self.add(Drawing::new(tool, at, at, self.default_style(tool)));
                    self.tool = None;
                }
                (_, None) => {
                    self.selected = None;
                    self.pending = Some((at, (x, y)));
                }
                (_, Some((first, _))) => self.finish(tool, first, at),
            }
            return true;
        }
        match pick(
            &self.drawn,
            &self.pts,
            self.selected,
            x,
            y,
            HIT_TOL,
            HANDLE_R,
        ) {
            // Only inside a plugin drawing's zone (weak): the chart pans, never a drag; a click
            // (released where it was pressed) selects it (`on_up`).
            Some((id, Hit::Inside)) => {
                self.measure = None;
                self.weak_press = Some((id, (x, y)));
                false
            }
            // The selected drawing (a handle or its body) drags; a drawing whose points sit on
            // bars' highs and lows moves only by its handles.
            Some((id, hit)) if Some(id) == self.selected => {
                let d = self.data.lock().get(id).cloned();
                if hit == Hit::Body && d.as_ref().is_some_and(|d| self.snaps_extremes(d.tool)) {
                    return false;
                }
                if let Hit::Handle(i) = hit {
                    self.card_point = i.min(1);
                }
                if let (Some(d), Some(from)) = (d, anchor) {
                    self.drag = Some(Drag {
                        hit,
                        original: d,
                        from,
                        press: (x, y),
                    });
                    return true;
                }
                false
            }
            // Another drawing: selected, and the press still pans the chart (a drawing
            // never captures the pointer before it is selected).
            Some((id, _)) => {
                self.selected = Some(id);
                false
            }
            // Elsewhere: the measure goes, the selection too; the chart pans.
            None => {
                self.measure = None;
                self.selected = None;
                false
            }
        }
    }

    /// The press ended at plot-local (`x`, `y`). Returns whether it was the drawings'.
    pub fn on_up(&mut self, x: f32, y: f32, anchor: Option<Anchor>) -> bool {
        if let Some((id, at)) = self.weak_press.take() {
            // A click inside a plugin drawing's zone selects it; a pan from there doesn't.
            let moved = (x - at.0).abs().max((y - at.1).abs()) > CLICK_SLOP;
            if !moved && !self.hidden {
                self.selected = Some(id);
                return true;
            }
            return false;
        }
        if let Some(st) = &mut self.stroke {
            // Where it was released, if on the plot (`prepare` drops points off it).
            if anchor.is_some() {
                st.sample((x, y));
            }
            st.done = true; // kept next frame (`prepare`)
            return true;
        }
        if self.quick {
            // The Shift+drag ends here: a measure if it moved (off the plot: where the pointer
            // last was on it); a Shift+click leaves nothing.
            let Some((first, at)) = self.pending else {
                self.end_quick();
                return true;
            };
            let moved = (x - at.0).abs().max((y - at.1).abs()) > CLICK_SLOP;
            let end = anchor.or(self.quick_at);
            self.end_quick();
            if moved && let Some(b) = end {
                self.measure = Some((first, b));
            }
            return true;
        }
        if let (Some(tool), Some((first, at))) = (self.tool, self.pending) {
            // Press-drag-release draws too (a click leaves the first anchor waiting).
            let moved = (x - at.0).abs().max((y - at.1).abs()) > CLICK_SLOP;
            if moved && let Some(b) = anchor {
                self.finish(tool, first, b);
            }
            return true;
        }
        if let Some(md) = self.measure_drag.take() {
            // A click on it (no move) leaves it where it was.
            let moved = (x - md.press.0).abs().max((y - md.press.1).abs()) > CLICK_SLOP;
            if !moved {
                self.measure = Some(md.original);
            }
            return true;
        }
        if let Some(drag) = self.drag.take() {
            let moved = (x - drag.press.0).abs().max((y - drag.press.1).abs()) > CLICK_SLOP;
            // A click on a drawing (or its handle) only selects it: nothing moves.
            if let Some(d) = self.dragged.take().filter(|_| moved) {
                self.data.change(|s| (s.edit(d), ()));
            }
            return true;
        }
        false
    }

    fn finish(&mut self, tool: Tool, a: Anchor, b: Anchor) {
        self.pending = None;
        // A plugin tool may stay chosen to place several in a row.
        let stays = match tool {
            Tool::Plugin(p) => self.tools.tool(p.id).is_some_and(|t| t.stays_chosen()),
            _ => false,
        };
        if !stays {
            self.tool = None;
        }
        self.card_point = 1;
        if tool == Tool::Measure {
            self.measure = Some((a, b));
        } else {
            self.add(Drawing::new(tool, a, b, self.default_style(tool)));
        }
    }

    /// A two-anchor drawing placed from `a` to `b` and selected, as two clicks would place it
    /// (screenshots, tests).
    #[cfg_attr(not(any(test, feature = "screenshot")), allow(dead_code))]
    pub fn place(&mut self, tool: Tool, a: Anchor, b: Anchor) {
        self.finish(tool, a, b);
    }

    fn add(&mut self, d: Drawing) {
        let id = self.data.change(|s| (true, s.add(d)));
        self.selected = Some(id);
    }

    fn commit_note(&mut self) {
        let editing = self.note_editing.take();
        if let Some((at, text)) = self.note.take() {
            let text = text.text().trim();
            // A placed note's new text: written back (one undo step); emptied, the note goes
            // (Undo brings it back).
            if let Some(id) = editing {
                let Some(mut d) = self.data.lock().get(id).cloned() else {
                    return;
                };
                if text.is_empty() {
                    self.data.change(|s| (s.remove(id), ()));
                    if self.selected == Some(id) {
                        self.selected = None;
                    }
                } else {
                    d.text = text.chars().take(MAX_NOTE).collect();
                    self.data.change(|s| (s.edit(d), ()));
                    self.selected = Some(id);
                }
                return;
            }
            if !text.is_empty() {
                let mut d = Drawing::new(Tool::Note, at, at, self.default_style(Tool::Note));
                d.text = text.chars().take(MAX_NOTE).collect();
                self.add(d);
            }
        }
    }

    /// [`Self::key_with`] for a key with no modifier (`text`: the character it types).
    #[cfg(test)]
    pub fn key(&mut self, key: &str, text: Option<&str>) -> Key {
        self.key_with(&crate::text_edit::Key::plain(key, text))
    }

    /// Keys for the drawings: note typing (`crate::text_edit`: caret, selection and word
    /// keys), the clear confirmation, Enter to pin a measure, Delete for the selection, Esc.
    pub fn key_with(&mut self, k: &crate::text_edit::Key) -> Key {
        let key = k.key;
        if self.confirm_clear {
            match key {
                "enter" => {
                    self.confirm_clear = false;
                    self.selected = None;
                    self.data.change(|s| (s.clear(), ()));
                }
                "escape" => self.confirm_clear = false,
                _ => {}
            }
            return Key::Handled;
        }
        if let Some((_, s)) = self.note.as_mut() {
            match key {
                "enter" => self.commit_note(),
                "escape" => {
                    self.note = None;
                    self.note_editing = None;
                }
                _ => {
                    s.key(k, MAX_NOTE, |_| true);
                }
            }
            return Key::Handled;
        }
        match key {
            "escape" if self.cancel() => Key::Handled,
            "enter" if self.pin_measure() => Key::Handled,
            "enter" if self.edit_note() => Key::Handled,
            "delete" | "backspace" if self.delete_selected() => Key::Handled,
            _ => Key::Ignored,
        }
    }

    /// Whether the selection is a placed note the trader can edit (shown, not being typed).
    pub fn can_edit_note(&self) -> bool {
        !self.hidden
            && self.note.is_none()
            && self.selected.is_some_and(|id| {
                self.data
                    .lock()
                    .get(id)
                    .is_some_and(|d| d.tool == Tool::Note)
            })
    }

    /// Edit the selected note's text: typed in place, at its anchor, with its text so far
    /// (Enter keeps it, Esc leaves it as it was). False with no note selected.
    pub fn edit_note(&mut self) -> bool {
        if !self.can_edit_note() {
            return false;
        }
        let Some(id) = self.selected else {
            return false;
        };
        let Some((at, text)) = self.data.lock().get(id).map(|d| (d.a, d.text.clone())) else {
            return false;
        };
        self.end_quick();
        self.tool = None;
        self.pending = None;
        self.drag = None;
        self.note = Some((at, TextEdit::new(text)));
        self.note_editing = Some(id);
        true
    }

    /// The placed note being edited (the chart draws the text being typed in its place).
    pub fn note_editing(&self) -> Option<DrawingId> {
        self.note_editing.filter(|_| self.note.is_some())
    }

    /// Keep the temporary measure as a drawing.
    pub fn pin_measure(&mut self) -> bool {
        self.measure_drag = None;
        let Some((a, b)) = self.measure.take() else {
            return false;
        };
        self.add(Drawing::new(
            Tool::Measure,
            a,
            b,
            self.default_style(Tool::Measure),
        ));
        true
    }

    /// Whether Delete (the key, the toolbar's button) has a drawing to delete: a selection
    /// that still exists, with drawings shown. Read from the data, not the last paint, so the
    /// toolbar is right on a chart's first frame.
    pub fn can_delete(&self) -> bool {
        !self.hidden
            && self
                .selected
                .is_some_and(|id| self.data.lock().get(id).is_some())
    }

    pub fn delete_selected(&mut self) -> bool {
        // Never a drawing the chart doesn't show (`can_delete`: the toolbar's Delete agrees).
        if self.hidden {
            return false;
        }
        let Some(id) = self.selected.take() else {
            return false;
        };
        self.editor = None;
        self.restyled = None;
        self.drag = None;
        self.dragged = None;
        self.data.change(|s| {
            let r = s.remove(id);
            (r, r)
        })
    }

    pub fn undo(&mut self) -> bool {
        self.drag = None;
        self.dragged = None;
        self.data.change(|s| {
            let r = s.undo();
            (r, r)
        })
    }

    pub fn redo(&mut self) -> bool {
        self.drag = None;
        self.dragged = None;
        self.data.change(|s| {
            let r = s.redo();
            (r, r)
        })
    }

    /// Restyle the selected drawing (one undo step), or every tool's style for new drawings
    /// this session (the saved defaults are "Save as default for ..." in the style editor).
    pub fn restyle(&mut self, f: impl Fn(Style) -> Style) {
        match self
            .selected
            .and_then(|id| self.data.lock().get(id).cloned())
        {
            // A plugin tool's drawing has no drawing style.
            Some(d) if d.tool.is_plugin() => {}
            Some(mut d) => {
                d.style = f(d.style).normalised();
                self.data.change(|s| (s.edit(d), ()));
            }
            None => {
                for s in &mut self.defaults {
                    *s = f(*s).normalised();
                }
            }
        }
    }

    pub fn count(&self) -> usize {
        self.data.lock().items().len()
    }

    /// The pointer's grip on the temporary measure (a drag under way, else the hovered one):
    /// the chart shows the matching cursor.
    pub fn measure_grip(&self) -> Option<Grip> {
        if let Some(d) = &self.measure_drag {
            return Some(d.grip);
        }
        if self.tool.is_some() || self.hidden {
            return None;
        }
        let (x, y) = self.pointer?;
        self.measure_grip_at(x, y)
    }

    /// A drag on the temporary measure is under way.
    pub fn measure_dragging(&self) -> bool {
        self.measure_drag.is_some()
    }

    /// What a press at plot-local (`x`, `y`) would grab of the temporary measure (last frame's
    /// box): an edge or corner resizes, inside moves.
    pub fn measure_grip_at(&self, x: f32, y: f32) -> Option<Grip> {
        let (p, _) = self.measure_drawn.filter(|_| self.measure.is_some())?;
        grip(p.p0, p.p1, x, y, HIT_TOL)
    }

    /// The drawing under the pointer (for the cursor).
    pub fn hover_hit(&self) -> Option<Hit> {
        if self.hidden || self.tool.is_some() {
            return None;
        }
        let (x, y) = self.pointer?;
        // Inside a plugin drawing's zone the cursor stays the chart's.
        self.strong_at(x, y).map(|(_, h)| h)
    }

    /// The plugin drawing under plot-local (`x`, `y`) (top-most, as a click would pick it):
    /// its tool's id and its id, so the levels layer highlights that drawing's levels while
    /// any part of it (a level, a zone, the connector, a point) is under the pointer. Not in
    /// drawing mode or with drawings hidden. No allocation.
    pub fn plugin_at(&self, x: f32, y: f32) -> Option<(&'static str, DrawingId)> {
        if self.tool.is_some() {
            return None;
        }
        // Strong hits only: inside its zone, a level source's event keeps its highlight.
        let (id, _) = self.strong_at(x, y)?;
        match self.drawn.iter().find(|d| d.id == id)?.tool {
            Tool::Plugin(t) => Some((t.id, id)),
            _ => None,
        }
    }

    /// Which kinds of each plugin tool the levels layer draws now (`kinds(tool id)`, a bit
    /// per merged kind), before [`Self::prepare`]: a plugin drawing is hit-tested only on
    /// levels that are drawn.
    pub fn set_drawn_kinds(&mut self, kinds: impl Fn(&str) -> u64) {
        self.tools.set_drawn_kinds(kinds);
    }

    /// Whether drawing mode or a drag owns the pointer (the chart shows a crosshair cursor
    /// and doesn't pan).
    pub fn active(&self) -> bool {
        self.tool.is_some()
            || self.drag.is_some()
            || self.measure_drag.is_some()
            || self.stroke.is_some()
    }

    // ---- per frame ------------------------------------------------------------------

    /// Under the store lock, after the viewport update: project this frame's drawings,
    /// preview, drag, measure and note. No allocation once the buffers have grown to the
    /// product's drawing count (notes' text is copied only when it changes).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &mut self,
        axis: &TimeAxis<'_>,
        vp: &Viewport,
        tick: i64,
        magnet: bool,
        fmt: &PriceFormat,
        point_value: Ratio,
    ) {
        self.drawn.clear();
        self.pts.clear();
        self.pinned.clear();
        self.plot = (vp.width as f32, vp.height as f32);
        self.visible = {
            let n = axis.view.bars.len();
            let r = vp.visible_range(n);
            let last = r.end.saturating_sub(1).max(r.start);
            axis.slot_time(r.start as i64)
                .zip(axis.slot_time(last as i64))
        };
        self.preview = None;
        self.measure_drawn = None;
        self.note_drawn = None;
        if self.hidden {
            // Hidden drawings draw no levels either.
            self.tools.update(std::iter::empty(), tick, &NoBars, None);
            return;
        }
        // A brush stroke: each new sample to data space on the frame it arrived (a view that
        // moves mid-stroke, a live bar or a fit, never shifts what was drawn); once released,
        // smoothed and simplified on screen and kept as times and prices.
        let mut kept: Option<Drawing> = None;
        if let Some(st) = &mut self.stroke {
            st.follow_view(axis, vp);
            if st.done {
                let simple = simplify_stroke(&st.screen, STROKE_EPS, MAX_STROKE);
                let mut points: Vec<Anchor> = Vec::with_capacity(simple.len());
                for (x, y) in simple {
                    let Some(time) = axis.time_at(vp.x_to_index(f64::from(x))) else {
                        continue;
                    };
                    let at = Anchor {
                        time,
                        price: grid_price(vp.y_to_price(f64::from(y)), tick),
                    };
                    if points.last() != Some(&at) {
                        points.push(at);
                    }
                }
                kept = Drawing::stroke(points, self.default_style(Tool::Brush));
                // A click draws nothing and leaves the brush chosen (as Esc, and the other
                // tools' first click); a stroke ends drawing mode.
                if kept.is_some() {
                    self.tool = None;
                }
                self.stroke = None;
            }
        }
        if let Some(d) = kept {
            self.add(d);
        }
        let pointer = self
            .pointer
            .and_then(|(x, y)| self.snap(axis, vp, tick, magnet, f64::from(x), f64::from(y)));
        // A drag's drawing follows the pointer.
        self.dragged = match (&self.drag, pointer) {
            (Some(drag), Some(at)) => Some(dragged(drag, at, axis, tick)),
            _ => self.dragged.take(),
        };
        let set = self.data.lock();
        // Plugin tools' levels: drawn again only for a drawing whose points moved (placed, a
        // handle dragged), and for the placement's preview. Before `report` so a tool that reads
        // prices has judged any newly placed or swapped drawing before `changed` saves it, and
        // before projecting so hit-testing sees the levels drawn for where it is now.
        let preview = match (self.tool, self.pending, pointer) {
            (Some(t @ Tool::Plugin(_)), Some((first, _)), Some(at)) => {
                Some((PREVIEW, t, first, at))
            }
            _ => None,
        };
        let dragged = &self.dragged;
        let plugin = set
            .items()
            .iter()
            .filter(|d| d.tool.is_plugin())
            .map(move |d| {
                let d = match dragged {
                    Some(x) if x.id == d.id => x,
                    _ => d,
                };
                (d.id, d.tool, d.a, d.b)
            })
            .chain(preview);
        let view = self.visible.map(|visible| lines_feed::levels::DrawView {
            visible,
            now: self.now,
        });
        self.tools
            .update(plugin, tick, &BarsPrices(axis, self.now), view);
        // Plugin tools hear of their saved drawings' changes (any chart of the product).
        self.tools.report(
            set.items()
                .iter()
                .filter(|d| d.tool.is_plugin())
                .map(|d| (d.tool, d.a, d.b)),
        );
        if self.drawn.capacity() < set.items().len() {
            self.drawn.reserve(set.items().len() - self.drawn.len());
        }
        let tools = &self.tools;
        let level_pts = |d: &Drawing| match d.tool {
            Tool::Plugin(p) => tools
                .drawing_map(p.id, d.id)
                .map_or(0, |(m, n, _)| 2 * n.min(m.levels.len())),
            _ => d.points.len(),
        };
        let buffer_pts: usize = set.items().iter().map(level_pts).sum();
        if self.pts.capacity() < buffer_pts {
            self.pts.reserve(buffer_pts - self.pts.len());
        }
        let notes_stale = set
            .items()
            .iter()
            .filter(|d| d.tool == Tool::Note)
            .map(|d| (d.id, d.text.as_str()))
            .ne(self.notes.iter().map(|(id, s)| (*id, s.as_str())));
        if notes_stale {
            self.notes = set
                .items()
                .iter()
                .filter(|d| d.tool == Tool::Note)
                .map(|d| (d.id, d.text.clone()))
                .collect();
        }
        for d in set.items() {
            let d = match (&self.dragged, &self.restyled) {
                (Some(x), _) if x.id == d.id => x,
                (_, Some(x)) if x.id == d.id => x,
                _ => d,
            };
            if let Some(mut p) = project(d, axis, vp) {
                if d.tool == Tool::Brush {
                    p.pts = project_points(d, axis, vp, &mut self.pts);
                }
                if let Tool::Plugin(t) = d.tool {
                    // Its levels as the levels layer draws them (the kinds it draws now).
                    if let Some((map, n, shown)) = self.tools.drawing_map(t.id, d.id) {
                        p.pts = project_levels(map, n, axis, vp, shown, &mut self.pts);
                    }
                    // Kept while its connector or any of its levels is on the plot.
                    let (w, h) = (vp.width as f32, vp.height as f32);
                    if p.pts.0 == p.pts.1 && clip_segment(p.p0, p.p1, w, h).is_none() {
                        continue;
                    }
                }
                if d.tool == Tool::Measure {
                    // Grows only with the number of pinned measures on screen.
                    self.pinned
                        .push((self.drawn.len(), measure(d.a, d.b, axis, fmt, point_value)));
                }
                self.drawn.push(p);
            }
        }
        drop(set);
        if self.quick && pointer.is_some() {
            self.quick_at = pointer;
        }
        // A measure drag follows the pointer, by whole bars and ticks (the magnet's snap).
        if let (Some(md), Some(at)) = (&self.measure_drag, pointer) {
            self.measure = Some(md.follow(at, axis, tick));
        }
        if let (Some(tool), Some((first, _)), Some(at)) = (self.tool, self.pending, pointer) {
            let d = Drawing::new(tool, first, at, self.default_style(tool));
            self.preview = project(&d, axis, vp);
            if tool == Tool::Measure {
                self.measure_drawn = self
                    .preview
                    .map(|p| (p, measure(first, at, axis, fmt, point_value)));
                self.preview = None;
            }
        }
        if let Some((a, b)) = self.measure {
            let d = Drawing::new(Tool::Measure, a, b, self.default_style(Tool::Measure));
            self.measure_drawn =
                project(&d, axis, vp).map(|p| (p, measure(a, b, axis, fmt, point_value)));
        }
        if let Some((at, _)) = &self.note {
            let style = self.default_style(Tool::Note);
            self.note_drawn = project(&Drawing::new(Tool::Note, *at, *at, style), axis, vp);
        }
    }

    /// A note's box as drawn (the chart measures its text): hit-tests use it.
    pub fn set_note_box(&mut self, i: usize, (w, h): (f32, f32)) {
        if let Some(d) = self.drawn.get_mut(i) {
            d.p1 = (d.p0.0 + w, d.p0.1 + h);
        }
    }

    /// This frame's projected drawings (for notes, the chart's text and hit-tests).
    pub fn drawn(&self) -> &[Projected] {
        &self.drawn
    }

    pub fn note_text(&self, id: DrawingId) -> Option<&str> {
        self.notes
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, s)| s.as_str())
    }

    /// The note being typed: where, and its text so far.
    pub fn note_entry(&self) -> Option<(Projected, &TextEdit)> {
        Some((self.note_drawn?, &self.note.as_ref()?.1))
    }

    /// Pinned measures on screen: drawn index and reading.
    pub fn pinned_measures(&self) -> &[(usize, MeasureStats)] {
        &self.pinned
    }

    /// The measure shown (temporary or being drawn) and what it reads.
    pub fn measure_shown(&self) -> Option<(Projected, MeasureStats)> {
        self.measure_drawn
    }

    /// Lines, zones and handles (inside the plot's content mask, after the studies), each in
    /// its own style. Text (notes, the measure's readout) and axis tags are the chart's: it
    /// owns the shaped-text cache and the axis.
    pub fn paint(&self, origin: (f32, f32), hair: f32, t: &Theme, window: &mut Window) {
        for d in self.drawn.iter().chain(self.preview.as_ref()) {
            paint_shape(d, &self.pts, None, t, origin, self.plot, hair, window);
        }
        // A brush stroke being drawn, in the brush's style (not for the eyedropper).
        if let Some(st) = &self.stroke {
            let s = self.default_style(Tool::Brush);
            let color = t.style_color(s.line.color, &t.drawing, s.line.opacity);
            let width = f32::from(s.line.width).max(hair);
            let dash = drawing_dash(s.line.line, width);
            paint_polyline(&st.screen, width, &dash, color, origin, false, window);
        }
        if let Some((m, stats)) = self.measure_drawn {
            let color = if stats.units >= 0 { t.up } else { t.down };
            paint_shape(
                &m,
                &self.pts,
                Some(color),
                t,
                origin,
                self.plot,
                hair,
                window,
            );
        }
        let selected = self
            .selected
            .and_then(|id| self.drawn.iter().find(|d| d.id == id));
        // A plugin tool's placement shows its points as handles (its levels are drawn apart).
        let placing = self.preview.as_ref().filter(|d| d.tool.is_plugin());
        for d in selected.into_iter().chain(placing) {
            // Handles are opaque in the line's color, whatever its opacity.
            let color = t.style_color(d.style.line.color, &t.drawing, 100);
            for &(x, y) in &d.handles[..usize::from(d.n_handles)] {
                let r = HANDLE_R - 1.0;
                let b = rect(origin, x - r, y - r, 2.0 * r, 2.0 * r);
                window.paint_quad(fill(b, t.bg));
                outline(window, b, color, hair.max(1.0));
            }
        }
    }

    /// Axis price tags this frame: each drawing with its tag on, its price and plot-local y
    /// (a zone has two, top and bottom). Allocation-free.
    /// Only tags on the plot (`0..=plot_h`): an off-screen zone edge takes no tag slot and
    /// hides no grid label.
    pub fn axis_tags(
        &self,
        plot_h: f32,
    ) -> impl Iterator<Item = (lines_core::Price, f32, Style)> + '_ {
        self.drawn
            .iter()
            .filter(|d| d.style.axis_tag && d.tool.has_axis_tag())
            .flat_map(|d| {
                let n = if d.tool == Tool::Rect && d.prices[0] != d.prices[1] {
                    2
                } else {
                    1
                };
                let ys = [d.p0.1, d.p1.1];
                (0..n).map(move |i| (d.prices[i], ys[i], d.style))
            })
            .filter(move |(_, y, _)| (0.0..=plot_h).contains(y))
    }
}

/// Which parts of a measure's readout the user shows (the measure's right-click menu; an
/// optional setting, all on by default). The P&L display setting still hides ticks and money
/// when it's off.
#[derive(Copy, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MeasureShow {
    pub ticks: bool,
    pub points: bool,
    pub pnl: bool,
    pub bars: bool,
    pub time: bool,
}

impl Default for MeasureShow {
    fn default() -> Self {
        MeasureShow {
            ticks: true,
            points: true,
            pnl: true,
            bars: true,
            time: true,
        }
    }
}

/// One part of a measure's readout (the menu's rows).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MeasurePart {
    Ticks,
    Points,
    Pnl,
    Bars,
    Time,
}

impl MeasurePart {
    pub const ALL: [MeasurePart; 5] = [
        MeasurePart::Ticks,
        MeasurePart::Points,
        MeasurePart::Pnl,
        MeasurePart::Bars,
        MeasurePart::Time,
    ];

    pub fn label(self) -> &'static str {
        match self {
            MeasurePart::Ticks => "Ticks",
            MeasurePart::Points => "Points",
            MeasurePart::Pnl => "P&L / contract",
            MeasurePart::Bars => "Bars",
            MeasurePart::Time => "Time",
        }
    }
}

impl MeasureShow {
    /// `ticks,bars` (screenshots' `--measure-parts`): only those parts on.
    #[cfg_attr(not(feature = "screenshot"), allow(dead_code))]
    pub fn parse(s: &str) -> Result<MeasureShow, String> {
        let mut m = MeasureShow {
            ticks: false,
            points: false,
            pnl: false,
            bars: false,
            time: false,
        };
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let p = match part {
                "ticks" => MeasurePart::Ticks,
                "points" => MeasurePart::Points,
                "pnl" => MeasurePart::Pnl,
                "bars" => MeasurePart::Bars,
                "time" => MeasurePart::Time,
                other => {
                    return Err(format!(
                        "{other}: expected ticks, points, pnl, bars or time"
                    ));
                }
            };
            if !m.get(p) {
                m.toggle(p);
            }
        }
        Ok(m)
    }

    pub fn is_default(&self) -> bool {
        *self == MeasureShow::default()
    }

    pub fn get(&self, p: MeasurePart) -> bool {
        match p {
            MeasurePart::Ticks => self.ticks,
            MeasurePart::Points => self.points,
            MeasurePart::Pnl => self.pnl,
            MeasurePart::Bars => self.bars,
            MeasurePart::Time => self.time,
        }
    }

    pub fn toggle(&mut self, p: MeasurePart) {
        let f = match p {
            MeasurePart::Ticks => &mut self.ticks,
            MeasurePart::Points => &mut self.points,
            MeasurePart::Pnl => &mut self.pnl,
            MeasurePart::Bars => &mut self.bars,
            MeasurePart::Time => &mut self.time,
        };
        *f = !*f;
    }

    /// The readout's parts: the user's choice, with ticks and money also needing the P&L
    /// display setting (off hides them whatever the choice).
    pub fn parts(&self, mode: crate::pnl::PnlDisplay) -> lines_core::drawings::MeasureParts {
        lines_core::drawings::MeasureParts {
            ticks: self.ticks && mode.ticks(),
            points: self.points,
            money: self.pnl && mode.money(),
            bars: self.bars,
            time: self.time,
        }
    }
}

/// What a press grabs of the temporary measure's box: which anchor's time and which anchor's
/// price follow the pointer (an edge one of them, a corner both), or the whole box.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Grip {
    Move,
    /// `time`: the anchor (0 = a, 1 = b) whose time the vertical edge is; `price`: the anchor
    /// whose price the horizontal edge is.
    Resize {
        time: Option<u8>,
        price: Option<u8>,
    },
}

impl Grip {
    /// The cursor for this grip.
    pub fn cursor(self, p0: (f32, f32), p1: (f32, f32)) -> gpui::CursorStyle {
        use gpui::CursorStyle as C;
        match self {
            Grip::Move => C::OpenHand,
            Grip::Resize {
                time: Some(t),
                price: Some(p),
            } => {
                // The corner's diagonal: the moving corner and its opposite.
                let (cx, cy) = (
                    if t == 0 { p0.0 } else { p1.0 },
                    if p == 0 { p0.1 } else { p1.1 },
                );
                let (ox, oy) = (
                    if t == 0 { p1.0 } else { p0.0 },
                    if p == 0 { p1.1 } else { p0.1 },
                );
                if (cx < ox) == (cy < oy) {
                    C::ResizeUpLeftDownRight
                } else {
                    C::ResizeUpRightDownLeft
                }
            }
            Grip::Resize { time: Some(_), .. } => C::ResizeLeftRight,
            Grip::Resize { .. } => C::ResizeUpDown,
        }
    }
}

/// The grip at (`x`, `y`) on a box with corners `p0` (anchor a) and `p1` (anchor b): within
/// `tol` of an edge resizes by it (a corner by both), inside moves, outside nothing.
pub fn grip(p0: (f32, f32), p1: (f32, f32), x: f32, y: f32, tol: f32) -> Option<Grip> {
    let (l, r) = (p0.0.min(p1.0), p0.0.max(p1.0));
    let (t, b) = (p0.1.min(p1.1), p0.1.max(p1.1));
    if x < l - tol || x > r + tol || y < t - tol || y > b + tol {
        return None;
    }
    // A box too small to tell edges from inside moves.
    if r - l < 3.0 * tol && b - t < 3.0 * tol {
        return Some(Grip::Move);
    }
    let near = |v: f32, edge: f32| (v - edge).abs() <= tol;
    let which = |v: f32, a: f32, b: f32| {
        if near(v, a) && (!near(v, b) || (v - a).abs() <= (v - b).abs()) {
            Some(0u8)
        } else if near(v, b) {
            Some(1u8)
        } else {
            None
        }
    };
    let time = (r - l >= 3.0 * tol).then(|| which(x, p0.0, p1.0)).flatten();
    let price = (b - t >= 3.0 * tol).then(|| which(y, p0.1, p1.1)).flatten();
    Some(match (time, price) {
        (None, None) => Grip::Move,
        (time, price) => Grip::Resize { time, price },
    })
}

/// A drag on the temporary measure.
#[derive(Copy, Clone, Debug)]
struct MeasureDrag {
    grip: Grip,
    original: (Anchor, Anchor),
    /// The anchor under the pointer at the press.
    from: Anchor,
    press: (f32, f32),
}

impl MeasureDrag {
    /// The measure with the pointer at `at`: moved by whole bars and ticks (its size in bars
    /// and ticks kept), or an edge or corner put on the pointer.
    fn follow(&self, at: Anchor, axis: &TimeAxis<'_>, tick: i64) -> (Anchor, Anchor) {
        let (a, b) = self.original;
        match self.grip {
            Grip::Move => {
                let d = Drawing::new(Tool::Measure, a, b, Style::DEFAULT);
                let drag = Drag {
                    hit: Hit::Body,
                    original: d,
                    from: self.from,
                    press: self.press,
                };
                let m = dragged(&drag, at, axis, tick);
                (m.a, m.b)
            }
            Grip::Resize { time, price } => {
                // An edge on the opposite one stops a bar or a tick short of it, on the side
                // it started from (at the press): the box never collapses to no width or height (it couldn't be
                // widened back by an edge). Past it, the box flips, as a ruler drawn back.
                let mut ends = [a, b];
                if let Some(i) = time {
                    let i = usize::from(i);
                    let other = ends[1 - i].time;
                    // Same bar (an anchor can sit inside its bar after a timeframe change).
                    let slot = |t| axis.index_of(t).map(|s| s.floor() as i64);
                    ends[i].time = if slot(at.time).is_some() && slot(at.time) == slot(other) {
                        let step = if ends[i].time > other { 1.0 } else { -1.0 };
                        axis.index_of(other)
                            .and_then(|s| axis.slot_time(s.floor() as i64 + step as i64))
                            .unwrap_or(ends[i].time)
                    } else {
                        at.time
                    };
                }
                if let Some(i) = price {
                    let i = usize::from(i);
                    let other = ends[1 - i].price;
                    ends[i].price = if at.price == other {
                        let step = if ends[i].price > other {
                            tick.max(1)
                        } else {
                            -tick.max(1)
                        };
                        lines_core::Price(other.0 + step)
                    } else {
                        at.price
                    };
                }
                (ends[0], ends[1])
            }
        }
    }
}

/// The drawing being dragged, with the pointer at `at`.
fn dragged(drag: &Drag, at: Anchor, axis: &TimeAxis<'_>, tick: i64) -> Drawing {
    match drag.hit {
        Hit::Handle(i) => drag.original.with_handle(i, at),
        // A weak hit never starts a drag (`on_down`).
        Hit::Inside => drag.original.clone(),
        Hit::Body => {
            // Move by whole bars of this chart and whole ticks. Each anchor keeps its offset
            // inside its bar's bucket, so a 1-minute anchor moved on a 15-minute chart keeps
            // its minute (and a drawing never collapses onto bucket starts).
            let slot = |t| axis.index_of(t).map(|i| i.floor() as i64);
            let dslot = match (slot(at.time), slot(drag.from.time)) {
                (Some(a), Some(b)) => a - b,
                _ => 0,
            };
            let dprice = (at.price.0 - drag.from.price.0) / tick.max(1) * tick.max(1);
            let shift = |a: Anchor| Anchor {
                time: slot(a.time)
                    .and_then(|s| Some((s, axis.slot_time(s)?, axis.slot_time(s + dslot)?)))
                    .map_or(a.time, |(_, start, to)| {
                        UtcMillis(to.0 + (a.time.0 - start.0))
                    }),
                price: lines_core::Price(a.price.0 + dprice),
            };
            let mut d = drag.original.clone();
            d.a = shift(d.a);
            d.b = if d.tool.anchors() == 2 {
                shift(d.b)
            } else {
                d.a
            };
            for p in &mut d.points {
                *p = shift(*p);
            }
            d
        }
    }
}

/// A brush stroke being drawn: the pointer's samples (plot px, one per frame it moved), the
/// same in data space (time, raw price; converted on the frame each arrived, only those on
/// the plot), and that again on this frame's screen (the preview, and what is simplified on
/// release). Buffers reserved at the press, never grown.
struct Stroke {
    raw: Vec<(f32, f32)>,
    /// Samples converted so far.
    conv: usize,
    data: Vec<(UtcMillis, f64)>,
    screen: Vec<(f32, f32)>,
    /// The button was released (or the release was lost): kept next frame.
    done: bool,
}

impl Stroke {
    fn new() -> Stroke {
        Stroke {
            raw: Vec::with_capacity(STROKE_RAW),
            conv: 0,
            data: Vec::with_capacity(STROKE_RAW),
            screen: Vec::with_capacity(STROKE_RAW),
            done: false,
        }
    }

    /// The pointer at `at`, if it moved (and the buffer has room).
    fn sample(&mut self, at: (f32, f32)) {
        let moved = self
            .raw
            .last()
            .is_none_or(|l| (l.0 - at.0).abs().max((l.1 - at.1).abs()) >= 0.75);
        if moved && self.raw.len() < self.raw.capacity() {
            self.raw.push(at);
        }
    }

    /// New samples to data space on this frame's view (those off the plot, over a lower pane
    /// or an axis, dropped), then everything back to this frame's screen.
    fn follow_view(&mut self, axis: &TimeAxis<'_>, vp: &Viewport) {
        let (w, h) = (vp.width as f32, vp.height as f32);
        for &(x, y) in &self.raw[self.conv..] {
            if !(0.0..=w).contains(&x) || !(0.0..=h).contains(&y) {
                continue;
            }
            if let Some(t) = axis.time_at(vp.x_to_index(f64::from(x))) {
                self.data.push((t, vp.y_to_price(f64::from(y))));
            }
        }
        self.conv = self.raw.len();
        self.screen.clear();
        for &(t, p) in &self.data {
            if let Some(x) = axis.x_of(vp, t) {
                self.screen.push((x, vp.price_to_y(p) as f32));
            }
        }
    }
}

fn rect(origin: (f32, f32), x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(
        point(px(origin.0 + x), px(origin.1 + y)),
        size(px(w.max(0.0)), px(h.max(0.0))),
    )
}

fn outline(window: &mut Window, b: Bounds<Pixels>, color: Hsla, w: f32) {
    let (x, y) = (f32::from(b.origin.x), f32::from(b.origin.y));
    let (bw, bh) = (f32::from(b.size.width), f32::from(b.size.height));
    let q = |x: f32, y: f32, w: f32, h: f32| Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
    window.paint_quad(fill(q(x, y, bw, w), color));
    window.paint_quad(fill(q(x, y + bh - w, bw, w), color));
    window.paint_quad(fill(q(x, y, w, bh), color));
    window.paint_quad(fill(q(x + bw - w, y, w, bh), color));
}

/// A horizontal or vertical line's band across its length: (thickness, start), both on the
/// device-pixel grid (`hair` = one device pixel), centred on `at` as nearly as the grid allows.
pub fn crisp_band(at: f32, width: f32, hair: f32) -> (f32, f32) {
    let hair = if hair > 0.0 { hair } else { 1.0 };
    let w = (width / hair).round().max(1.0) * hair;
    let start = ((at - w * 0.5) / hair).round() * hair;
    (w, start)
}

/// A line from `a` to `b` (plot-local) in `dash`: axis-aligned ones as quads (crisp at every
/// DPI), others as a stroked path. No allocation of ours (GPUI tessellates the path).
#[allow(clippy::too_many_arguments)]
fn paint_line(
    a: (f32, f32),
    b: (f32, f32),
    width: f32,
    dash: &DashPattern,
    color: Hsla,
    origin: (f32, f32),
    hair: f32,
    window: &mut Window,
) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.5 {
        return;
    }
    let (ux, uy) = (dx / len, dy / len);
    // The eyedropper sees the whole line, gaps of a dash included.
    crate::eyedropper::segment(
        (origin.0 + a.0, origin.1 + a.1),
        (origin.0 + b.0, origin.1 + b.1),
        width,
        color,
        "Drawing",
    );
    if dy.abs() < 0.01 || dx.abs() < 0.01 {
        // Crisp at every DPI: a whole number of device pixels wide, on device-pixel edges.
        let horizontal = dy.abs() < 0.01;
        let (w, cross) = crisp_band(if horizontal { a.1 } else { a.0 }, width, hair);
        dash.segments(len, |s, e| {
            let (x0, y0) = (a.0 + ux * s, a.1 + uy * s);
            let (x1, y1) = (a.0 + ux * e, a.1 + uy * e);
            let b = if horizontal {
                rect(origin, x0.min(x1), cross, (x1 - x0).abs(), w)
            } else {
                rect(origin, cross, y0.min(y1), w, (y1 - y0).abs())
            };
            window.paint_quad(fill(b, color));
        });
        return;
    }
    let mut path = PathBuilder::stroke(px(width));
    dash.segments(len, |s, e| {
        path.move_to(point(
            px(origin.0 + a.0 + ux * s),
            px(origin.1 + a.1 + uy * s),
        ));
        path.line_to(point(
            px(origin.0 + a.0 + ux * e),
            px(origin.1 + a.1 + uy * e),
        ));
    });
    if let Ok(p) = path.build() {
        window.paint_path(p, color);
    }
}

/// A polyline through `pts` (plot-local) in `dash`, one stroked path (GPUI tessellates it; no
/// allocation of ours).
fn paint_polyline(
    pts: &[(f32, f32)],
    width: f32,
    dash: &DashPattern,
    color: Hsla,
    origin: (f32, f32),
    record: bool,
    window: &mut Window,
) {
    if pts.len() < 2 {
        return;
    }
    let seg: [Pixels; 4] = dash.seg.map(px);
    let mut path = PathBuilder::stroke(px(width));
    if dash.n > 0 {
        path = path.dash_array(&seg[..dash.n]);
    }
    let at = |p: (f32, f32)| point(px(origin.0 + p.0), px(origin.1 + p.1));
    path.move_to(at(pts[0]));
    for w in pts.windows(2) {
        if record {
            crate::eyedropper::segment(
                (origin.0 + w[0].0, origin.1 + w[0].1),
                (origin.0 + w[1].0, origin.1 + w[1].1),
                width,
                color,
                "Drawing",
            );
        }
        path.line_to(at(w[1]));
    }
    if let Ok(p) = path.build() {
        window.paint_path(p, color);
    }
}

/// An arrowhead's length and half its width for a line `width` px wide.
fn head_size(width: f32) -> (f32, f32) {
    (6.0 + 2.5 * width, 3.0 + 1.5 * width)
}

/// Where a line ending in an arrowhead at `tip` (coming from `from`) stops, so it never pokes
/// past the head's sides: well inside the head, short of its tip.
fn short_of_head(from: (f32, f32), tip: (f32, f32), width: f32) -> (f32, f32) {
    let (dx, dy) = (tip.0 - from.0, tip.1 - from.1);
    let len = (dx * dx + dy * dy).sqrt();
    let back = head_size(width).0 * 0.7;
    if len <= back {
        return tip;
    }
    (tip.0 - dx / len * back, tip.1 - dy / len * back)
}

/// A filled arrowhead with its tip exactly at `tip`, pointing from `from` (the shared head of
/// trend lines, arrows and brush strokes).
fn paint_head(
    from: (f32, f32),
    tip: (f32, f32),
    width: f32,
    color: Hsla,
    origin: (f32, f32),
    window: &mut Window,
) {
    let (dx, dy) = (tip.0 - from.0, tip.1 - from.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.5 {
        return;
    }
    let (ux, uy) = (dx / len, dy / len);
    let (l, half) = head_size(width);
    let (bx, by) = (tip.0 - ux * l, tip.1 - uy * l);
    let at = |x: f32, y: f32| point(px(origin.0 + x), px(origin.1 + y));
    let mut path = PathBuilder::fill();
    path.move_to(at(tip.0, tip.1));
    path.line_to(at(bx - uy * half, by + ux * half));
    path.line_to(at(bx + uy * half, by - ux * half));
    path.close();
    if let Ok(p) = path.build() {
        window.paint_path(p, color);
    }
}

/// Where a stroke's arrowhead is aimed from: the index of the last point at least a head's
/// length back from the end (else the first). The body is drawn to it, then a straight line
/// short of the head, so no point inside the head pokes past its sides.
fn aim(pts: &[(f32, f32)], width: f32) -> Option<usize> {
    let tip = *pts.last()?;
    if pts.len() < 2 {
        return None;
    }
    let want = head_size(width).0;
    Some(
        pts[..pts.len() - 1]
            .iter()
            .rposition(|p| ((p.0 - tip.0).powi(2) + (p.1 - tip.1).powi(2)).sqrt() >= want)
            .unwrap_or(0),
    )
}

/// One drawing in its style (`color`: a fixed line color instead: the temporary measure's
/// direction color). `pts`: the frame's brush point buffer; `plot`: the plot's size.
#[allow(clippy::too_many_arguments)]
fn paint_shape(
    d: &Projected,
    pts: &[(f32, f32)],
    color: Option<Hsla>,
    t: &Theme,
    origin: (f32, f32),
    plot: (f32, f32),
    hair: f32,
    window: &mut Window,
) {
    let s = &d.style;
    let line = color.unwrap_or_else(|| t.style_color(s.line.color, &t.drawing, s.line.opacity));
    let width = f32::from(s.line.width).max(hair);
    let dash = drawing_dash(s.line.line, width);
    let head = s.arrow_end && d.tool.has_arrowhead();
    match d.tool {
        Tool::Trend | Tool::Arrow if head => {
            paint_line(
                d.p0,
                short_of_head(d.p0, d.p1, width),
                width,
                &dash,
                line,
                origin,
                hair,
                window,
            );
            paint_head(d.p0, d.p1, width, line, origin, window);
        }
        Tool::HLine | Tool::HRay | Tool::VLine | Tool::Trend | Tool::Ray | Tool::Arrow => {
            paint_line(d.p0, d.p1, width, &dash, line, origin, hair, window);
        }
        Tool::Brush => {
            let s = pts
                .get(d.pts.0 as usize..d.pts.1 as usize)
                .unwrap_or_default();
            match aim(s, width).filter(|_| head) {
                Some(k) => {
                    // The body to the point the head is aimed from, then straight on to just
                    // short of the head.
                    let (from, tip) = (s[k], s[s.len() - 1]);
                    paint_polyline(&s[..=k], width, &dash, line, origin, true, window);
                    let end = short_of_head(from, tip, width);
                    paint_polyline(&[from, end], width, &dash, line, origin, true, window);
                    paint_head(from, tip, width, line, origin, window);
                }
                None => paint_polyline(s, width, &dash, line, origin, true, window),
            }
        }
        Tool::Rect | Tool::Measure => {
            let (x0, x1) = (d.p0.0.min(d.p1.0), d.p0.0.max(d.p1.0));
            let (y0, y1) = (d.p0.1.min(d.p1.1), d.p0.1.max(d.p1.1));
            let fill_color = match color {
                Some(c) => c.opacity(0.12),
                None => t.style_color(s.fill.color, &t.drawing, s.fill.opacity),
            };
            window.paint_quad(fill(rect(origin, x0, y0, x1 - x0, y1 - y0), fill_color));
            for (a, b) in [
                ((x0, y0), (x1, y0)),
                ((x0, y1), (x1, y1)),
                ((x0, y0), (x0, y1)),
                ((x1, y0), (x1, y1)),
            ] {
                paint_line(a, b, width, &dash, line, origin, hair, window);
            }
        }
        Tool::Note => {
            // The chart draws the note's box and text; the line color marks its edge.
            let (x, y) = d.p0;
            window.paint_quad(fill(rect(origin, x, y, 2.0, d.p1.1 - y), line));
        }
        // Its levels are the levels layer's; its points show as handles when selected. The
        // connector between them, thin and dashed, is always drawn: the drawing's own spine
        // (clipped to the plot, so a far-off point never walks a long dash pattern).
        Tool::Plugin(_) => {
            let w = hair.max(1.0);
            let dash = drawing_dash(lines_core::style::LineType::Dashed, w);
            if let Some((a, b)) = clip_segment(d.p0, d.p1, plot.0, plot.1) {
                paint_line(a, b, w, &dash, line, origin, hair, window);
            }
        }
    }
}

/// "Drawings: next color": the next theme drawing color; a fill that matched the line follows
/// it (`Style::with_line_color`).
pub fn next_color(s: Style) -> Style {
    let next = s.palette_index().map_or(0, |i| i + 1) % Style::COLORS;
    s.with_line_color(lines_core::style::Color::Palette(next))
}

#[cfg(test)]
mod tests;
