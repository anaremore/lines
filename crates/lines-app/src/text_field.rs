//! Drawing of a text field being typed (`crate::text_edit` is the model): its text in the font
//! and color it inherits, the selection on `text_selection_bg` with `text_selection_fg`, a 1 px
//! caret in `caret` (no blink; nothing else in the app blinks), scrolled sideways to keep the
//! caret in view. Presses and drags on it come back as [`Mouse`] at a text offset, hit-tested
//! against the shaped line, for the view to apply to its model.
//!
//! Only a field being typed is drawn this way (one at a time, in menus, prompts and editors),
//! never in a chart's or DOM's paint path: shaping its text each frame allocates, as any typed
//! text does.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    App, Bounds, ContentMask, CursorStyle, DispatchPhase, Element, ElementId, GlobalElementId,
    Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ShapedLine, SharedString, Style,
    TextAlign, TextRun, Window, fill, point, px, size,
};

use crate::text_edit::{self, Mouse, TextEdit};
use crate::theme::Theme;

/// The caret's width.
pub const CARET_W: f32 = 1.0;

type OnMouse = Rc<dyn Fn(&Mouse, &mut Window, &mut App)>;

/// A field being typed, filling its parent's width at one line's height.
pub struct TextField {
    id: ElementId,
    text: SharedString,
    caret: usize,
    selection: std::ops::Range<usize>,
    sel_bg: Hsla,
    sel_fg: Hsla,
    caret_color: Hsla,
    /// Text that fits sits at the right edge (a number's box).
    right: bool,
    on_mouse: Option<OnMouse>,
}

/// `edit` drawn as a field being typed (`id`: unique in the window; it keeps the scroll).
pub fn field(id: impl Into<ElementId>, edit: &TextEdit, t: &Theme) -> TextField {
    TextField {
        id: id.into(),
        text: SharedString::from(edit.text().to_owned()),
        caret: edit.caret(),
        selection: edit.selection(),
        sel_bg: t.text_selection_bg,
        sel_fg: t.text_selection_fg,
        caret_color: t.caret,
        right: false,
        on_mouse: None,
    }
}

impl TextField {
    /// The text shaped in the inherited font, the selection in its own color.
    fn shape(&self, window: &mut Window) -> ShapedLine {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        shape(
            window,
            font_size,
            &self.text,
            style.font(),
            (style.color, self.sel_fg),
            self.selection.clone(),
        )
    }

    /// Text that fits sits at the field's right edge, as a number's value does when not typed
    /// (no jump from right to left as typing starts).
    pub fn align_right(mut self) -> Self {
        self.right = true;
        self
    }

    /// Presses and drags on the field, at text offsets (the view applies them to its model
    /// with [`TextEdit::mouse`] and redraws). The press stops there: nothing under the field
    /// sees it.
    pub fn on_mouse(mut self, f: impl Fn(&Mouse, &mut Window, &mut App) + 'static) -> Self {
        self.on_mouse = Some(Rc::new(f));
        self
    }
}

/// `text` shaped in `font` at `font_size`, its colors (`text`, selected text) split at the
/// selection: a field's line (the chart's note being typed shapes its own the same way).
pub fn shape(
    window: &mut Window,
    font_size: Pixels,
    text: &SharedString,
    font: gpui::Font,
    colors: (Hsla, Hsla),
    selection: std::ops::Range<usize>,
) -> ShapedLine {
    let run = |len: usize, color: Hsla| TextRun {
        len,
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let s = selection;
    let runs: Vec<TextRun> = [
        run(s.start, colors.0),
        run(s.end - s.start, colors.1),
        run(text.len() - s.end, colors.0),
    ]
    .into_iter()
    .filter(|r| r.len > 0)
    .collect();
    window
        .text_system()
        .shape_line(text.clone(), font_size, &runs, None)
}

/// Paint a field's `line` in `bounds` (clipped to them), scrolled left by `scroll`: the
/// selection's fill under it, or the 1 px caret (`at`: caret and selection; `colors`: the
/// selection's fill and the caret's).
pub fn paint(
    window: &mut Window,
    cx: &mut App,
    bounds: Bounds<Pixels>,
    line: &ShapedLine,
    scroll: Pixels,
    at: (usize, std::ops::Range<usize>),
    colors: (Hsla, Hsla),
) {
    let (caret, s) = at;
    let left = bounds.left();
    let h = bounds.size.height;
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        if s.is_empty() {
            let x = left + line.x_for_index(caret) - scroll;
            window.paint_quad(fill(
                Bounds::new(point(x, bounds.top()), size(px(CARET_W), h)),
                colors.1,
            ));
        } else {
            let x0 = left + line.x_for_index(s.start) - scroll;
            let x1 = left + line.x_for_index(s.end) - scroll;
            window.paint_quad(fill(
                Bounds::from_corners(point(x0, bounds.top()), point(x1, bounds.bottom())),
                colors.0,
            ));
        }
        let _ = line.paint(
            point(left - scroll, bounds.top()),
            h,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    });
}

/// The text offset under window x `x` on `line`, drawn from `left` scrolled by `scroll`.
pub fn offset_at(line: &ShapedLine, left: Pixels, scroll: Pixels, x: Pixels) -> usize {
    let x = f32::from(x - left + scroll);
    text_edit::offset_at(&line.text, x, |i| f32::from(line.x_for_index(i)))
}

/// Kept across frames for one field.
#[derive(Default)]
struct State {
    scroll: Pixels,
    /// A press on the field is held (the next moves select).
    dragging: Rc<Cell<bool>>,
}

pub struct Prepaint {
    line: ShapedLine,
    scroll: Pixels,
    hitbox: Hitbox,
    dragging: Rc<Cell<bool>>,
}

impl IntoElement for TextField {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for TextField {
    type RequestLayoutState = ShapedLine;
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, ShapedLine) {
        let line = self.shape(window);
        // As wide as its text (and caret) where the parent leaves the width to it, else the
        // parent's: it grows into room and shrinks (scrolling) below its text.
        let natural = line.width() + px(CARET_W);
        let h = window.line_height();
        let mut style = Style {
            flex_grow: 1.0,
            flex_shrink: 1.0,
            ..Style::default()
        };
        style.min_size.width = px(0.).into();
        let id = window.request_measured_layout(style, move |known, _, _, _| {
            size(known.width.unwrap_or(natural), known.height.unwrap_or(h))
        });
        (id, line)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        line: &mut ShapedLine,
        window: &mut Window,
        _cx: &mut App,
    ) -> Prepaint {
        let line = line.clone();
        let caret_x = f32::from(line.x_for_index(self.caret));
        let width = f32::from(bounds.size.width);
        let text_w = f32::from(line.width());
        let id = id.expect("a text field has an id");
        let (scroll, dragging) = window.with_element_state(id, |st: Option<State>, _| {
            let st = st.unwrap_or_default();
            let scroll = px(text_edit::scroll_for(
                f32::from(st.scroll),
                caret_x,
                CARET_W,
                width,
                text_w,
            ));
            let dragging = st.dragging.clone();
            (
                (scroll, dragging),
                State {
                    scroll,
                    dragging: st.dragging,
                },
            )
        });
        // Right-aligned while it fits: drawn from further right (a negative scroll).
        let room = width - text_w - CARET_W;
        let scroll = if self.right && room > 0.0 {
            px(-room)
        } else {
            scroll
        };
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        Prepaint {
            line,
            scroll,
            hitbox,
            dragging,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut ShapedLine,
        p: &mut Prepaint,
        window: &mut Window,
        cx: &mut App,
    ) {
        let left = bounds.left();
        let line = &p.line;
        let scroll = p.scroll;
        paint(
            window,
            cx,
            bounds,
            line,
            scroll,
            (self.caret, self.selection.clone()),
            (self.sel_bg, self.caret_color),
        );
        window.set_cursor_style(CursorStyle::IBeam, &p.hitbox);
        let Some(on_mouse) = self.on_mouse.clone() else {
            return;
        };
        let dragging = p.dragging.clone();
        let hitbox = p.hitbox.clone();
        let shaped = line.clone();
        let down = on_mouse.clone();
        window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || ev.button != MouseButton::Left
                || !hitbox.is_hovered(window)
            {
                return;
            }
            dragging.set(true);
            let at = offset_at(&shaped, left, scroll, ev.position.x);
            down(
                &Mouse::Down {
                    at,
                    shift: ev.modifiers.shift,
                    clicks: ev.click_count,
                },
                window,
                cx,
            );
            cx.stop_propagation();
        });
        let dragging = p.dragging.clone();
        let shaped = line.clone();
        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !dragging.get() {
                return;
            }
            if ev.pressed_button != Some(MouseButton::Left) {
                dragging.set(false);
                return;
            }
            let at = offset_at(&shaped, left, scroll, ev.position.x);
            on_mouse(&Mouse::Drag { at }, window, cx);
        });
        let dragging = p.dragging.clone();
        window.on_mouse_event(move |_: &MouseUpEvent, _, _, _| dragging.set(false));
    }
}
