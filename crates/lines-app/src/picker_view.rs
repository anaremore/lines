//! The symbol picker's UI, shared by every pane (roadmap 4b; the logic is `crate::picker`).
//!
//! A pane holds a [`PickerUi`], routes keys to it while it is open and renders its overlay.
//! Recents and favourites are app-wide ([`AppSettings`], a GPUI global), so every pane ranks
//! the same way and saves go through one background writer.
//!
//! While closed the picker costs nothing per frame.
//!
//! The search line is a text field (`crate::text_edit`): Left/Right, Home/End, word moves,
//! Shift to select, Ctrl+A, Delete, a click or drag to place the caret, and paste, copy and cut
//! of the selection; Up/Down still move the selection in the list. Open, it is its pane's
//! popover (`popover::opened_with`): opening it closes any other (a header list that would draw
//! over it), and another opening closes it.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, FontFeatures, FontWeight, Global, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Styled, div, prelude::*,
};
use lines_core::{CivilDate, ProductId};
use lines_feed::catalog::{self, Target};

use crate::persist::Writer;
use crate::picker::{self, Picker, Settings};
use crate::text_edit::{self, TextEdit};
use crate::theme::Theme;

/// Lines shown at once: result rows and group headings.
const PICKER_ROWS: usize = 10;
/// Height of one line (a row or a heading), so the list's height doesn't depend on how many
/// headings are in view.
const LINE_H: f32 = 28.0;
/// The symbol column: one line wide enough for the longest catalog symbol (`BTC-PERP.KR`,
/// 11 characters, about 84 px in 13 px semibold), the row's 8 px gap after it. A longer one
/// ends in "…" rather than wrapping.
const SYMBOL_W: f32 = 92.0;
const PICKER_W: f32 = 600.0;

/// Recents and favourites for the whole app.
pub struct AppSettings {
    pub settings: Settings,
    /// `None` (screenshots, tests) or not writable (a file we couldn't back up): never saved.
    path: Option<PathBuf>,
    writer: Option<Writer>,
}

impl Global for AppSettings {}

impl AppSettings {
    /// Whether these settings are saved (a settings file we may write).
    pub fn writable(&self) -> bool {
        self.path.is_some()
    }
}

impl AppSettings {
    /// Load from `path` (reporting problems through `report`), saving through `writer`.
    pub fn load(path: Option<PathBuf>, writer: Option<Writer>) -> (AppSettings, Option<String>) {
        let Some(p) = path else {
            return (AppSettings::ephemeral(), None);
        };
        let (settings, report, writable) = Settings::load(&p);
        (
            AppSettings {
                settings,
                path: writable.then_some(p),
                writer,
            },
            report,
        )
    }

    /// Defaults that are never saved (screenshot mode: no user files are read or written).
    pub fn ephemeral() -> AppSettings {
        AppSettings {
            settings: Settings::default(),
            path: None,
            writer: None,
        }
    }

    /// Change the P&L display for the whole app (saved; every pane repaints).
    pub fn set_pnl_display(&mut self, m: crate::pnl::PnlDisplay) {
        if self.settings.pnl_display != m {
            self.settings.pnl_display = m;
            self.save();
            crate::pnl::display_changed();
            crate::journal_shots::set_pnl(m);
        }
    }

    pub(crate) fn save(&self) {
        if let (Some(p), Some(w)) = (&self.path, &self.writer) {
            w.write(p.clone(), self.settings.encode());
        }
    }
}

pub(crate) fn settings(cx: &App) -> &Settings {
    static EMPTY: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();
    cx.try_global::<AppSettings>()
        .map(|s| &s.settings)
        .unwrap_or_else(|| EMPTY.get_or_init(Settings::default))
}

pub(crate) fn update_settings(cx: &mut App, f: impl FnOnce(&mut Settings)) {
    if cx.has_global::<AppSettings>() {
        let g = cx.global_mut::<AppSettings>();
        f(&mut g.settings);
        g.save();
    }
}

/// A pane with a symbol picker: the shared overlay reaches it for the wheel and closing.
pub trait PickerHost {
    fn picker_ui(&mut self) -> &mut PickerUi;
}

/// What a key press in the open picker did.
pub enum PickerKey {
    /// Handled; redraw.
    Handled,
    /// Enter (or a row click): switch to this target.
    Confirm(Target, ProductId),
    /// Not a picker key.
    Ignored,
}

pub struct PickerUi {
    entries: Vec<picker::Entry>,
    picker: Option<Picker>,
    /// Shown inline (e.g. an unavailable row, a switch that failed to start).
    pub error: Option<String>,
    /// Tabular digits for dates and day counts.
    tnum: FontFeatures,
    /// What the panel keeps clear at the pane's right (a chart's price axis), px.
    right_inset: f32,
    /// The search line being typed (the picker's query follows it).
    edit: TextEdit,
    /// Whether the picker is open, for the popover registry's probe (it can't read the pane).
    alive: std::rc::Rc<std::cell::Cell<bool>>,
}

impl Drop for PickerUi {
    /// A dropped picker (its pane closed) is shut for the popover registry's probe.
    fn drop(&mut self) {
        self.alive.set(false);
    }
}

impl PickerUi {
    pub fn new(open_on: Option<&str>, cx: &App) -> PickerUi {
        let entries = picker::entries(catalog::all());
        let picker = open_on.map(|q| Picker::open(q, &entries, settings(cx)));
        PickerUi {
            entries,
            picker,
            error: None,
            tnum: FontFeatures(Arc::new(vec![("tnum".into(), 1)])),
            right_inset: 0.0,
            edit: TextEdit::new(open_on.unwrap_or_default()),
            alive: Default::default(),
        }
    }

    /// Keep the panel clear of `px` at the pane's right (a chart's price axis).
    pub fn set_right_inset(&mut self, px: f32) {
        self.right_inset = px.max(0.0);
    }

    pub fn is_open(&self) -> bool {
        self.picker.is_some()
    }

    pub fn open(&mut self, query: &str, cx: &App) {
        self.error = None;
        self.edit = TextEdit::new(query);
        self.picker = Some(Picker::open(query, &self.entries, settings(cx)));
    }

    pub fn close(&mut self) -> bool {
        self.error = None;
        self.alive.set(false);
        let closed = self.picker.take().is_some();
        if closed {
            crate::popover::mark_moved_under_pointer();
        }
        closed
    }

    /// Route a key to the open picker.
    pub fn key(
        &mut self,
        ev: &KeyDownEvent,
        today: CivilDate,
        availability: &crate::sources::Pick,
        cx: &mut App,
    ) -> PickerKey {
        let k = &ev.keystroke;
        let m = k.modifiers;
        let Some(p) = self.picker.as_mut() else {
            return PickerKey::Ignored;
        };
        self.error = None;
        let entries = &self.entries;
        let edit = &mut self.edit;
        // The query follows the field when its text changed (a search again).
        let sync = |p: &mut Picker, edit: &TextEdit, cx: &App| {
            if p.query != edit.text() {
                p.query.clear();
                p.push_str(edit.text(), entries, settings(cx));
            }
        };
        if crate::field_clip::with(k, cx, |op, pasted| {
            edit.clip(op, pasted, usize::MAX, |_| true)
        }) {
            sync(p, edit, cx);
            return PickerKey::Handled;
        }
        match k.key.as_str() {
            "escape" => {
                self.picker = None;
                self.alive.set(false);
            }
            "enter" => return self.confirm(today, availability),
            "up" => p.move_selection(-1),
            "down" => p.move_selection(1),
            "tab" => p.cycle_contract(if m.shift { -1 } else { 1 }, entries, today),
            "m" if m.alt => {
                p.toggle_size(entries, settings(cx));
                // The field shows the query the swap searched (the next key keeps it).
                *edit = TextEdit::new(p.query.clone());
            }
            "d" if m.control => {
                if let Some(id) = p.selected_entry(entries).map(|e| e.product.id) {
                    update_settings(cx, |s| {
                        s.toggle_favourite(id);
                    });
                    if let Some(p) = self.picker.as_mut() {
                        p.refresh(&self.entries, settings(cx));
                    }
                }
            }
            _ => {
                // The field's keys: caret moves, selection, delete, typed text.
                if edit.key(&text_edit::Key::of(k), usize::MAX, |_| true)
                    == text_edit::Edited::Ignored
                {
                    return PickerKey::Ignored;
                }
                sync(p, edit, cx);
            }
        }
        PickerKey::Handled
    }

    /// Enter on the selected row. Unavailable rows stay open and say why.
    pub fn confirm(&mut self, today: CivilDate, availability: &crate::sources::Pick) -> PickerKey {
        let Some(row) = self
            .picker
            .as_ref()
            .and_then(|p| p.selected_row(&self.entries, today))
        else {
            return PickerKey::Handled;
        };
        if let Err(reason) = availability.check(&row.target) {
            self.error = Some(reason);
            return PickerKey::Handled;
        }
        PickerKey::Confirm(row.target, row.contract.product)
    }

    /// A row was clicked: select it and confirm.
    pub fn click(
        &mut self,
        row: usize,
        today: CivilDate,
        availability: &crate::sources::Pick,
    ) -> PickerKey {
        if let Some(p) = self.picker.as_mut()
            && p.selected != row
        {
            p.selected = row;
            p.offset = 0;
        }
        crate::popover::mark_moved_under_pointer();
        self.confirm(today, availability)
    }

    /// The pane switched successfully: close and remember the product.
    pub fn switched(&mut self, product: ProductId, cx: &mut App) {
        self.picker = None;
        self.alive.set(false);
        self.error = None;
        update_settings(cx, |s| s.push_recent(product));
    }

    /// The wheel over the open list: the selection moves a row per notch (the list follows it).
    pub fn wheel(&mut self, rows: isize) {
        if let Some(p) = self.picker.as_mut() {
            p.move_selection(rows);
        }
    }

    /// The open picker in its panel (`popover::floating`): query line and ranked rows. Built
    /// only while open. Row clicks call `on_row(view, row, cx)`; the wheel, the × and a press
    /// outside reach the pane's picker through [`PickerHost`].
    pub fn overlay<V: PickerHost + 'static>(
        &mut self,
        theme: &Theme,
        availability: &crate::sources::Pick,
        today: CivilDate,
        on_row: fn(&mut V, usize, &mut Context<V>),
        cx: &mut Context<V>,
    ) -> Option<AnyElement> {
        // Symbols an enabled source serves rank above those none does (the run's sources can
        // change while the picker is open: a source turned on or off, a pane's own moving).
        if let Some(p) = self.picker.as_mut() {
            let served = self
                .entries
                .iter()
                .map(|e| availability.check(&Target::Product(e.product.id)).is_ok())
                .collect();
            p.set_served(served, &self.entries, settings(cx));
        }
        self.picker.as_ref()?;
        // Open: this pane's popover. Opening it closes any other (in any pane or window).
        if !self.alive.get() {
            self.alive.set(true);
            let alive = self.alive.clone();
            crate::popover::opened_with(
                cx,
                crate::popover::Kind::Menu,
                |v: &mut V, cx| {
                    if v.picker_ui().close() {
                        cx.notify();
                    }
                },
                move |_| alive.get(),
            );
        }
        let p = self.picker.as_ref()?;
        let t = *theme;
        let settings = settings(cx).clone();
        // Headings count as lines, and every line is one height, so the list keeps its height
        // as the selection moves (docs/design.md §7). In a short pane the list gives way first
        // (clipped), never the query or the hints line.
        let mut rows = div()
            .relative()
            .flex()
            .flex_col()
            .py_1()
            .flex_shrink(1.0)
            .min_h_0()
            .overflow_hidden()
            // A full list reserves all its lines, so a window shown one short (it won't end
            // on a heading with no row) keeps the same height.
            .when(p.hits.len() >= PICKER_ROWS, |d| {
                d.h(crate::zoom::ui(PICKER_ROWS as f32 * LINE_H + 8.0))
            });
        let lines =
            picker::visible_lines(&self.entries, &p.hits, &p.query, p.selected, PICKER_ROWS);
        // Hits past the last row shown: a fade says the list goes on.
        let last = lines.iter().rev().find_map(|l| match l {
            picker::Line::Row(i) => Some(*i),
            picker::Line::Heading(_) => None,
        });
        let more = last.is_some_and(|i| i + 1 < p.hits.len());
        for line in lines {
            let i = match line {
                picker::Line::Heading(label) => {
                    rows = rows.child(
                        div()
                            .flex_none()
                            .h(crate::zoom::ui(LINE_H))
                            .flex()
                            .items_end()
                            .px_3()
                            .pb_1()
                            .text_size(crate::zoom::ui(11.0))
                            .text_color(t.text_dim)
                            .child(label),
                    );
                    continue;
                }
                picker::Line::Row(i) => i,
            };
            let hit = &p.hits[i];
            let e = &self.entries[hit.index];
            let selected = i == p.selected;
            let row = picker::contract_row(&e.product, today, if selected { p.offset } else { 0 });
            let unavailable = match &row {
                Some(r) => availability.check(&r.target).err(),
                None => Some("no listed contract".to_owned()),
            };
            let fg = if unavailable.is_some() {
                t.text_dim
            } else {
                t.text_main
            };
            // One line: in a narrow pane each part shrinks to "…" (after the description, which
            // gives way first), never wraps or clips mid-glyph.
            let part = || div().min_w_0().truncate();
            let mut right = div()
                .flex_shrink(1.0)
                .min_w_0()
                .overflow_hidden()
                .flex()
                .flex_row()
                .gap_2()
                .text_color(t.text_dim);
            match (&unavailable, &row) {
                (Some(reason), _) => right = right.child(part().child(reason.clone())),
                (None, Some(r)) => {
                    right = right.child(part().text_color(fg).child(r.label.as_str().to_owned()));
                    if r.is_front && !e.product.is_spot() && !e.product.is_equity() {
                        right = right.child(part().child("front"));
                    }
                    if let Some(x) = r.expiry {
                        right = right.child(part().child(format!("exp {x}")));
                    }
                    if let Some(d) = r.days_to_roll {
                        let roll = part().child(if r.roll_soon {
                            format!("roll soon · {d}d")
                        } else {
                            format!("roll {d}d")
                        });
                        right = right.child(if r.roll_soon {
                            roll.text_color(t.text_main).font_weight(FontWeight::BOLD)
                        } else {
                            roll
                        });
                    }
                    // In a run with several sources: which one the pick shows it from.
                    if let Some(src) = availability.tag(&r.target) {
                        right = right.child(
                            div()
                                .flex_none()
                                .px_1()
                                .rounded_sm()
                                .border_1()
                                .border_color(t.axis_line)
                                .text_size(crate::zoom::ui(11.0))
                                .child(src),
                        );
                    }
                }
                (None, None) => {}
            }
            let star = if settings.is_favourite(e.product.id) {
                "★"
            } else {
                ""
            };
            rows = rows.child(
                div()
                    .id(("picker-row", i))
                    .flex_none()
                    .h(crate::zoom::ui(LINE_H))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .border_l_2()
                    .border_color(if selected {
                        t.accent
                    } else {
                        gpui::transparent_black()
                    })
                    .when(selected, |d| d.bg(t.ghost_selected))
                    .when(!selected, |d| d.hover(|s| s.bg(t.ghost_hover)))
                    .cursor_pointer()
                    .child(
                        div()
                            .w(crate::zoom::ui(12.0))
                            .text_color(t.text_dim)
                            .child(star),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(crate::zoom::ui(SYMBOL_W))
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(e.product.symbol),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(t.text_dim)
                            .child(format!("{}  ·  {}", e.product.description, e.exchange)),
                    )
                    .child(right)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            on_row(view, i, cx);
                            cx.notify();
                        }),
                    ),
            );
        }
        if more {
            rows = rows.child(crate::popover::bottom_fade(t.panel));
        }
        if p.hits.is_empty() {
            rows = rows.child(
                div()
                    .px_3()
                    .py_1()
                    .text_color(t.text_dim)
                    .child("no matching symbols"),
            );
        }
        // The search line: a placeholder and the caret while empty, else the field (caret,
        // selection, a click or drag to place it).
        let query = if self.edit.is_empty() {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(div().text_color(t.text_dim).child("Search symbols"))
                .child(
                    div()
                        .w(crate::zoom::ui(2.0))
                        .h(crate::zoom::ui(15.0))
                        .bg(t.accent),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .text_color(t.text_main)
                .child(
                    crate::text_field::field("picker-query", &self.edit, &t).on_mouse(cx.listener(
                        |v: &mut V, m: &text_edit::Mouse, _, cx| {
                            v.picker_ui().edit.mouse(*m);
                            cx.notify();
                        },
                    )),
                )
                .into_any_element()
        };
        // A refusal (an unavailable contract) says why; no key hints (the title bar carries the
        // panel).
        let error = self.error.clone().map(|err| {
            div()
                .flex_none()
                .px_3()
                .py_1()
                .border_t_1()
                .border_color(t.axis_line)
                .text_size(crate::zoom::ui(11.0))
                .text_color(t.text_main)
                .child(err)
        });
        let rows = rows.on_scroll(
            cx.listener(|v: &mut V, ev: &gpui::ScrollEvent, window, cx| {
                let n = crate::popover::wheel_rows(ev, window);
                if n != 0 {
                    v.picker_ui().wheel(n);
                    cx.notify();
                }
            }),
        );
        let dismiss: crate::popover::OnDismiss =
            Box::new(cx.listener(|v: &mut V, _: &MouseDownEvent, _, cx| {
                v.picker_ui().close();
                cx.notify();
            }));
        Some(
            div()
                .absolute()
                .top(crate::zoom::ui(24.0))
                .left_0()
                // Off a chart's price axis (its width; 0 elsewhere).
                .right(gpui::px(self.right_inset))
                .bottom_0()
                .flex()
                .justify_center()
                .items_start()
                .child(crate::popover::floating(
                    crate::popover::Panel::Picker,
                    "Symbol",
                    &t,
                    div()
                        .id("symbol-picker")
                        .occlude()
                        .w(crate::zoom::ui(PICKER_W))
                        .max_w_full()
                        .max_h_full()
                        .flex()
                        .flex_col()
                        .bg(t.panel)
                        .border_1()
                        .border_color(t.axis_line)
                        .rounded_b_md()
                        .text_size(crate::zoom::ui(13.0))
                        .font_features(self.tnum.clone())
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .px_3()
                                .py_2()
                                .border_b_1()
                                .border_color(t.axis_line)
                                .child(query),
                        )
                        .child(rows)
                        .children(error),
                    dismiss,
                ))
                .into_any_element(),
        )
    }
}
