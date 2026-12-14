//! The window footer as drawn (`crate::footer` decides what shows; this draws it), in every
//! main window (`workspace::footer_bar`) and every popped-out pane window (`pane_window`), so
//! the safety zone is the same wherever a trader looks (docs/design.md §3).
//!
//! Always one row ([`footer_h`]): a notice coming or going never moves a pane or a DOM row. At
//! an extreme width the safety items keep their order and shorten to an ellipsis (`footer::Fit`
//! `squeezed`), with their full words in each tooltip.

use gpui::{
    AnyElement, App, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::commands::Command;
use crate::footer::{self, Activity, LinkKind, Safety, SafetyKind};
use crate::theme::Theme;

/// An item's words shrink this much faster than its button, so the button stays whole while
/// the item's share allows.
const SHRINK_FIRST: f32 = 100.0;

/// The footer's height at 100 %.
pub const FOOTER_H_100: f32 = 22.0;

/// [`FOOTER_H_100`] at the UI zoom (`crate::zoom`): the footer's one and only height.
#[inline]
pub fn footer_h() -> f32 {
    crate::zoom::f(FOOTER_H_100)
}

/// A link: its kind, words, and what a click runs.
pub type Link = (LinkKind, String, Option<Command>);

/// Links folded into ⋯: their words and what each runs.
pub type Folded = Vec<(String, Option<Command>)>;

/// What one window's footer shows.
pub struct Input {
    pub safety: Safety,
    /// The safety notice holds reports a click dismisses (`Notices::action_text`).
    pub reports: bool,
    /// The update problem's action (roll back), run by a click on its own item.
    pub update_cmd: Option<Command>,
    /// Background work (fit to the width).
    pub activity: Option<Activity>,
    /// A passing confirmation or refusal (`Notices::info_text`): quiet, in the middle zone,
    /// ellipsized into whatever room is left; never a "!".
    pub info: Option<String>,
    pub links: Vec<Link>,
}

/// The safety zone, the activity and the common links from the workspace's gathered state, with
/// this frame's armed DOMs and account word (`own`: the main window being updated, which can't
/// be read through its handle). `recording`: the window's REC label. Returns the input and the
/// quiet trigger word (a link the caller places).
pub(crate) fn input(
    cx: &App,
    own: Option<(gpui::WindowId, &[crate::workspace::Tab])>,
    recording: Option<String>,
) -> (Input, Option<String>) {
    use crate::workspace::Workspace;
    let ws = cx.global::<Workspace>();
    let mut safety = ws.safety.clone();
    safety.recording = recording;
    // Armed DOMs and the account word from this frame (an arm shows at once).
    let panes = crate::workspace::trading_panes(cx, own);
    (safety.armed, safety.account) = footer::accounts(&panes, &safety.armed_elsewhere, cx);
    let ws = cx.global::<Workspace>();
    // Notices that need action: reports and a trigger that can't fire. An update problem is its
    // own item (its click rolls back; a report's click never hides it).
    let mut notices: Vec<String> = Vec::new();
    let reports = ws.notices.action_text();
    notices.extend(reports.clone());
    let update_cmd = ws
        .update_label
        .as_ref()
        .and_then(|(_, loud, cmd)| cmd.filter(|_| *loud));
    let (restart, update_notice, available) = footer::route_update(ws.update_label.clone());
    safety.restart = restart;
    safety.update = update_notice;
    let mut quiet_trigger = None;
    if let Some((text, loud)) = ws.trigger_status.clone() {
        if loud {
            notices.push(text);
        } else {
            quiet_trigger = Some(text);
        }
    }
    safety.notice = (!notices.is_empty()).then(|| notices.join(" · "));
    let activity = ws.activity.clone().or_else(|| {
        available.map(|text| Activity {
            full: format!("↑ {text}"),
            short: "↑ Update".to_owned(),
            tip: text,
        })
    });
    let mut links: Vec<Link> = Vec::new();
    // A study just removed: Undo, first (never hidden by the footer's menu).
    if let Some((u, _)) = ws
        .study_undo
        .as_ref()
        .filter(|(u, _)| u.live(std::time::Instant::now()))
    {
        links.push((
            LinkKind::Undo,
            format!("{} · Undo", u.text),
            Some(Command::Study(crate::commands::StudyCmd::Undo)),
        ));
    }
    if let Some(text) = ws.open_positions.and_then(crate::positions::open_label) {
        links.push((LinkKind::Positions, text, Some(Command::OpenPositions)));
    }
    (
        Input {
            safety,
            reports: reports.is_some(),
            update_cmd,
            activity,
            info: ws.notices.info_text(),
            links,
        },
        quiet_trigger,
    )
}

/// The footer's REC time while recording (`None`: not recording), redrawing the view once a
/// second while it is (`tick`: the view's flag that a redraw is scheduled; nothing ticks when
/// not recording).
pub(crate) fn recording_label<V: 'static>(
    view: &mut V,
    cx: &mut Context<V>,
    tick: fn(&mut V) -> &mut bool,
) -> Option<String> {
    use crate::feeds::Feeds;
    let (status, now) = match crate::recording::fixture() {
        Some(f) => f,
        None => (
            crate::recording::status(&Feeds::registry(cx).stores()),
            lines_feed::now_utc().0,
        ),
    };
    if !status.active() {
        return None;
    }
    let scheduled = std::mem::replace(tick(view), true);
    if crate::recording::fixture().is_some() {
        // A fixed time (screenshots): nothing to tick.
        *tick(view) = scheduled;
    } else if !scheduled {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            let _ = this.update(cx, |v, cx| {
                *tick(v) = false;
                cx.notify();
            });
        })
        .detach();
    }
    let label = crate::recording::label(status.since_ms, now);
    Some(label.as_str().trim_start_matches("REC").trim().to_owned())
}

/// How a view runs a footer command, and opens the footer's menu at a point (`Some`: the folded
/// links, from ⋯; `None`: a right click).
pub struct Hooks<V> {
    pub run: fn(&mut V, Command, &mut Window, &mut Context<V>),
    pub menu: fn(&mut V, Point<Pixels>, Option<Folded>, &mut Context<V>),
}

impl<V> Clone for Hooks<V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V> Copy for Hooks<V> {}

/// Draw the footer: safety items on the left, in a fixed order and never hidden (shortened when
/// narrow, then ellipsized, full words in their tooltips); one quiet line in the middle; links on
/// the right, folding into ⋯ from the last as the window narrows. One row at every width.
pub fn render<V: 'static>(
    input: Input,
    t: &Theme,
    window: &mut Window,
    cx: &mut Context<V>,
    hooks: Hooks<V>,
) -> AnyElement {
    let t = *t;
    let Input {
        safety,
        reports,
        update_cmd,
        activity,
        info,
        links,
    } = input;
    let items = safety.items();
    // Fit to the window, measured as drawn (11 px at the zoom).
    let size = crate::zoom::ui(11.0);
    // Measured bold: the badge is bold and the safety words semibold; a regular-weight link
    // measured bold only folds a little early, never overflows.
    let mut font = crate::fonts::ui();
    font.weight = FontWeight::BOLD;
    // Measured once per string this frame (`fit` asks for each many times).
    let seen: std::cell::RefCell<Vec<(String, f32)>> = Default::default();
    let measure_text = |s: &str| -> f32 {
        let run = gpui::TextRun {
            len: s.len(),
            font: font.clone(),
            color: t.text_dim,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window.text_system().shape_line(
            gpui::SharedString::from(s.to_owned()),
            size,
            &[run],
            None,
        );
        f32::from(line.width).ceil()
    };
    let measure = |s: &str| -> f32 {
        if let Some((_, w)) = seen.borrow().iter().find(|(t, _)| t == s) {
            return *w;
        }
        let w = measure_text(s);
        seen.borrow_mut().push((s.to_owned(), w));
        w
    };
    // Each item's own padding counts as part of its text.
    let pad = crate::zoom::f(8.0);
    let padded = |s: &str| {
        let w = measure(s) + pad;
        // ⋯ is drawn at least a 20 px target wide.
        if s == footer::MORE {
            w.max(crate::zoom::f(20.0))
        } else {
            w
        }
    };
    let width = f32::from(window.viewport_size().width) - crate::zoom::f(24.0);
    let texts: Vec<String> = links.iter().map(|(_, s, _)| s.clone()).collect();
    let fit = footer::fit(
        width,
        &items,
        activity.as_ref(),
        &texts,
        crate::zoom::f(footer::GAP),
        crate::zoom::get(),
        &padded,
    );
    let squeezed = fit.squeezed;
    // Squeezed, each item but the badge keeps at most an even share of the row, so none is
    // pushed out of sight.
    let share = footer::squeezed_share(
        width,
        &items,
        fit.more,
        crate::zoom::f(footer::GAP),
        crate::zoom::get(),
        &padded,
    );
    // Squeezed, an item gives way to an ellipsis (its tooltip has the words); else it keeps its
    // measured width. An item holding a button (Stop all, Stop recording) keeps room for it
    // while its share allows: its words give way first.
    let item_box = move |id: &'static str, tip: &str, button: bool| {
        let d = crate::tooltip::tip_div(div().id(id), tip, None, &t)
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_1()
            .whitespace_nowrap();
        if squeezed {
            let min = crate::zoom::f(if button { 72.0 } else { 16.0 }).min(share);
            d.flex_shrink_1().min_w(px(min)).overflow_hidden()
        } else {
            d.flex_none()
        }
    };
    let words_of = |w: String| div().min_w_0().truncate().child(w);
    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(crate::zoom::ui(footer::GAP))
        .when(squeezed, |d| d.flex_1().min_w_0().overflow_hidden())
        .when(!squeezed, |d| d.flex_none());
    for item in &items {
        let words = if fit.short_safety {
            item.short.clone()
        } else {
            item.full.clone()
        };
        let el = match item.kind {
            SafetyKind::Account => item_box("footer-account", &item.tip, false)
                .flex_none()
                .child(crate::trade_bar::account_badge(
                    safety.account.unwrap_or("PAPER"),
                    &t,
                )),
            SafetyKind::Trading => {
                let stop = safety.strategies > 0;
                let chip_words = if stop {
                    words
                        .trim_end_matches(footer::STOP_ALL.0)
                        .trim_end_matches(footer::STOP_ALL.1)
                        .trim_end()
                        .to_owned()
                } else {
                    words
                };
                item_box("footer-trading", &item.tip, safety.strategies > 0)
                    .child(
                        div()
                            .min_w_0()
                            .flex_shrink(SHRINK_FIRST)
                            .overflow_hidden()
                            .px_1()
                            .bg(t.warn)
                            .text_color(t.on_warn)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(words_of(chip_words)),
                    )
                    .when(stop, |d| {
                        d.child(
                            div()
                                .id("footer-stop-all")
                                .when(squeezed, |d| d.flex_shrink_1().min_w_0().overflow_hidden())
                                .when(!squeezed, |d| d.flex_none())
                                // At least the 20 px hit target (docs/design.md).
                                .min_h(crate::zoom::ui(20.0))
                                .flex()
                                .items_center()
                                .px_2()
                                .rounded_sm()
                                .border_1()
                                .border_color(t.control_edge)
                                .text_color(t.text_main)
                                .hover(|s| s.bg(t.element_hover))
                                .child(if fit.short_safety {
                                    footer::STOP_ALL.1
                                } else {
                                    footer::STOP_ALL.0
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                        cx.stop_propagation();
                                        (hooks.run)(
                                            this,
                                            Command::Strategy(
                                                crate::commands::StrategyCmd::StopAll,
                                            ),
                                            window,
                                            cx,
                                        );
                                    }),
                                ),
                        )
                    })
            }
            SafetyKind::Feeds => item_box("footer-feeds", &item.tip, false)
                .bg(t.warn)
                .text_color(t.on_warn)
                .font_weight(FontWeight::SEMIBOLD)
                .child(words_of(words)),
            SafetyKind::Recording => item_box("footer-recording", &item.tip, true)
                .child(
                    div()
                        .flex_none()
                        .size(crate::zoom::ui(8.0))
                        .rounded_full()
                        .bg(t.recording),
                )
                .child(
                    words_of(
                        words
                            .trim_start_matches("● ")
                            .trim_end_matches(footer::REC_STOP.0)
                            .trim_end_matches(footer::REC_STOP.1)
                            .trim_end()
                            .to_owned(),
                    )
                    .flex_shrink(SHRINK_FIRST)
                    .text_color(t.text_main)
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    div()
                        .id("recording-stop")
                        .when(squeezed, |d| d.flex_shrink_1().min_w_0().overflow_hidden())
                        .when(!squeezed, |d| d.flex_none())
                        // At least the 20 px hit target (docs/design.md), within the footer.
                        .min_h(crate::zoom::ui(20.0))
                        .flex()
                        .items_center()
                        .px_2()
                        .rounded_sm()
                        .border_1()
                        .border_color(t.control_edge)
                        .text_color(t.text_main)
                        .hover(|s| s.bg(t.element_hover))
                        .child(if fit.short_safety {
                            footer::REC_STOP.1
                        } else {
                            footer::REC_STOP.0
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                (hooks.run)(this, Command::StopRecording, window, cx);
                            }),
                        ),
                ),
            SafetyKind::Restart => item_box("footer-restart", &item.tip, false)
                .text_color(t.text_main)
                .cursor_pointer()
                .hover(|s| s.text_color(t.accent))
                .child(words_of(words))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        (hooks.run)(this, Command::RestartToUpdate, window, cx);
                    }),
                ),
            SafetyKind::Update => item_box("footer-update", &item.tip, false)
                .bg(t.warn)
                .text_color(t.on_warn)
                .when(update_cmd.is_some(), |d| d.cursor_pointer())
                .child(words_of(words))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if let Some(cmd) = update_cmd {
                            (hooks.run)(this, cmd, window, cx);
                        }
                    }),
                ),
            SafetyKind::Notice => item_box("footer-notice", &item.tip, false)
                .bg(t.warn)
                .text_color(t.on_warn)
                .when(reports, |d| d.cursor_pointer())
                .child(words_of(words))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |_, _: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        // A report is dismissed by a click (passing notices run out alone).
                        if reports {
                            crate::workspace::clear_reports(cx);
                        }
                    }),
                ),
        };
        left = left.child(el);
    }
    // The middle: a passing notice, quiet and ellipsized into what room is left; else the
    // background work as `fit` decided.
    let center = div()
        .flex_1()
        .min_w_0()
        .flex()
        .justify_center()
        .whitespace_nowrap()
        .overflow_hidden()
        .map(|d| match (info, activity.zip(fit.activity)) {
            (Some(text), _) if !squeezed => d.child(
                crate::tooltip::tip_div(div().id("footer-info"), &text, None, &t)
                    .min_w_0()
                    .px_1()
                    .text_color(t.text_dim)
                    .child(words_of(text.clone())),
            ),
            (_, Some((a, short))) => d.child(
                item_box("footer-activity", &a.tip, false)
                    .text_color(t.text_dim)
                    .child(if short { a.short } else { a.full }),
            ),
            _ => d,
        });
    let mut right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(crate::zoom::ui(footer::GAP));
    for (i, (kind, text, cmd)) in links.iter().enumerate().take(fit.links) {
        let (kind, cmd) = (*kind, *cmd);
        right = right.child(
            div()
                .id(("footer-link", i))
                .flex_none()
                .min_h(crate::zoom::ui(20.0))
                .flex()
                .items_center()
                .px_1()
                .whitespace_nowrap()
                .text_color(if kind == LinkKind::Layout {
                    t.text_main
                } else {
                    t.text_dim
                })
                .when(cmd.is_some(), |d| {
                    d.cursor_pointer().hover(|s| s.text_color(t.accent))
                })
                .map(|d| match text.strip_suffix(" · Undo") {
                    // "Removed VWAP from ES charts · Undo": the action in the accent.
                    Some(words) if kind == LinkKind::Undo => d
                        .gap_1()
                        .text_color(t.text_main)
                        .child(words.to_owned())
                        .child(div().text_color(t.text_dim).child("·"))
                        .child(div().text_color(t.accent).child("Undo")),
                    _ => d.child(text.clone()),
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if let Some(cmd) = cmd {
                            (hooks.run)(this, cmd, window, cx);
                        }
                        // This window's footer too (its own update is the one running).
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, e: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                        (hooks.menu)(this, e.position, None, cx);
                    }),
                ),
        );
    }
    if fit.more {
        let folded: Folded = links[fit.links..]
            .iter()
            .map(|(_, s, c)| (s.clone(), *c))
            .collect();
        right = right.child(
            crate::tooltip::tip_div(div().id("footer-more"), "More", None, &t)
                .flex_none()
                .min_w(crate::zoom::ui(20.0))
                .min_h(crate::zoom::ui(20.0))
                .flex()
                .items_center()
                .justify_center()
                .px_1()
                .text_color(t.text_main)
                .cursor_pointer()
                .hover(|s| s.text_color(t.accent))
                .child(footer::MORE)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                        (hooks.menu)(this, e.position, Some(folded.clone()), cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, e: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                        (hooks.menu)(this, e.position, None, cx);
                    }),
                ),
        );
    }
    // Squeezed: the safety items take the row, ⋯ last, no empty middle zone beside them.
    let zones = if squeezed {
        vec![left.into_any_element(), right.into_any_element()]
    } else {
        vec![
            left.into_any_element(),
            center.into_any_element(),
            right.into_any_element(),
        ]
    };
    div()
        .id("footer")
        .h(px(footer_h()))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .px_3()
        .gap(crate::zoom::ui(footer::GAP))
        .overflow_hidden()
        .text_size(crate::zoom::ui(11.0))
        .text_color(t.text_dim)
        .bg(t.panel)
        .border_t_1()
        .border_color(t.axis_line)
        // A right click anywhere on the footer opens its menu (show or hide each link), so a
        // hidden link always has a way back.
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, e: &MouseDownEvent, _window, cx| {
                cx.stop_propagation();
                (hooks.menu)(this, e.position, None, cx);
            }),
        )
        .children(zones)
        .into_any_element()
}
