//! The Commands menu's order ticket: an order typed in plain words (`crate::order_intent`)
//! shown as a card above the commands, staged on a chart (Enter) or sent (Ctrl+Enter).
//!
//! - **Where it goes.** The focused DOM or chart, else the tab's first chart, else its first
//!   DOM: its account (or group) is the ticket's, with its badge; with none, the paper core's
//!   default account is shown and nothing can be sent until a pane is open.
//! - **Stage (Enter).** On the focused chart, else the tab's first: switched to the order's
//!   product when it shows another, then the dashed entry and its legs with Place ⏎ / × Esc.
//!   Nothing reaches the broker before Place. A market order can't be staged.
//! - **Send (Ctrl+Enter).** From a DOM on the product (its trading switch must be on) or a chart
//!   on it (through the chart's own window path: a linked DOM with trading on). Groups, size
//!   limits, read-only accounts and the cross-source confirmation apply as to any order.

use std::time::Instant;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Div, FontWeight, InteractiveElement, MouseButton, MouseDownEvent, ParentElement, Styled,
    Window, div,
};
use lines_core::{ContractKey, Product};
use lines_trading::{OrderKind, Side, Source};

use crate::order_intent::{Market, ParsedOrderIntent, Ticket, fmt_price, leg_line, resolve};
use crate::theme::Theme;
use crate::trade_bar::TradePane;
use crate::workspace::PaneHandle;

/// What the menu holds for the typed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypedOrder {
    /// The order's raw fields, or why the text is no order (shown on the card).
    pub intent: Result<ParsedOrderIntent, String>,
    /// From the local model, not the grammar (the card says so).
    pub from_ai: bool,
    /// The grammar didn't know a word: the local model may try (never for a refusal).
    pub unclear: bool,
    /// When a local model's ticket arrived: Enter and Ctrl+Enter wait [`AI_SETTLE`] after it,
    /// so a ticket that lands as a key is pressed is never acted on unseen.
    pub arrived: Option<Instant>,
}

/// How long a local model's ticket shows before Enter or Ctrl+Enter act on it.
pub const AI_SETTLE: std::time::Duration = std::time::Duration::from_millis(600);
/// Enter or Ctrl+Enter on a local model's ticket that just arrived.
pub const AI_JUST_ARRIVED: &str = "the local AI's ticket just changed: check it, then press again";

/// The palette's generation for the local model: one counter for the app's life, so an answer
/// from an earlier palette never matches a later one.
pub fn next_generation() -> u64 {
    static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The local model's part in the menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AiAsk {
    #[default]
    Idle,
    Asking,
    Failed(String),
}

/// Where the ticket goes: the pane whose account it is, and how it shows.
pub struct Target {
    pub pane: Option<PaneHandle>,
    pub label: String,
    pub badge: &'static str,
    /// Prices from another source than the account's broker (the cross-source chip).
    pub prices_from: Option<String>,
}

/// The order's pane: the focused DOM or chart, else the first chart, else the first DOM.
pub fn target_pane(focused: Option<&PaneHandle>, panes: &[PaneHandle]) -> Option<PaneHandle> {
    let trading = |h: &&PaneHandle| matches!(h, PaneHandle::Chart(_) | PaneHandle::Dom(_));
    focused
        .filter(trading)
        .or_else(|| panes.iter().find(|h| matches!(h, PaneHandle::Chart(_))))
        .or_else(|| panes.iter().find(|h| matches!(h, PaneHandle::Dom(_))))
        .cloned()
}

fn describe<V: TradePane>(v: &V, cx: &App) -> (String, &'static str, Option<String>) {
    let pt = v.trade_ref();
    let prices = crate::trade_bar::prices_from(v, cx);
    let t = crate::trading::Trading::try_global(cx);
    if let Some((name, _)) = &pt.group {
        let badge = pt
            .account
            .as_ref()
            .and_then(|a| t?.account(a))
            .map_or("GROUP", |a| a.badge);
        return (format!("{name} (group)"), badge, prices);
    }
    match pt.account.as_ref().and_then(|a| t?.account(a)) {
        Some(a) => (a.name, a.badge, prices),
        None => ("No account".to_owned(), "—", prices),
    }
}

/// The ticket's target in this tab.
pub fn target(focused: Option<&PaneHandle>, panes: &[PaneHandle], cx: &App) -> Target {
    let pane = target_pane(focused, panes);
    let (label, badge, prices_from) = match &pane {
        Some(PaneHandle::Chart(c)) => describe(c.read(cx), cx),
        Some(PaneHandle::Dom(d)) => describe(d.read(cx), cx),
        _ => {
            let t = crate::trading::Trading::try_global(cx);
            match t.and_then(|t| t.account(&t.default_account()?)) {
                Some(a) => (a.name, a.badge, None),
                None => ("Paper".to_owned(), "PAPER", None),
            }
        }
    };
    Target {
        pane,
        label,
        badge,
        prices_from,
    }
}

fn store_of(h: &PaneHandle, cx: &App) -> Option<std::sync::Arc<lines_feed::store::ChartStore>> {
    match h {
        PaneHandle::Chart(c) => Some(c.read(cx).trade_store().clone()),
        PaneHandle::Dom(d) => Some(d.read(cx).trade_store().clone()),
        _ => None,
    }
}

/// The product's contract and market: from a pane in the tab showing it (the target first),
/// else any running feed of it, else its front month with no quote.
pub fn market_for(
    product: &Product,
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
    cx: &App,
) -> Option<(ContractKey, Market)> {
    let read = |st: &lines_feed::store::ChartStore| {
        let d = st.try_read()?;
        if d.product.id != product.id {
            return None;
        }
        Some((
            d.contract?,
            Market {
                bid: d.book.best_bid().map(|b| b.0).or(d.bid),
                ask: d.book.best_ask().map(|a| a.0).or(d.ask),
                last: d.last_trade,
            },
        ))
    };
    let from_panes = target
        .into_iter()
        .chain(panes.iter())
        .filter_map(|h| store_of(h, cx))
        .find_map(|st| read(&st));
    from_panes
        .or_else(|| {
            cx.try_global::<crate::feeds::Feeds>()?
                .0
                .stores()
                .iter()
                .find_map(|st| read(st))
        })
        .or_else(|| Some((lines_feed::front_month(product, None)?, Market::default())))
}

/// Resolve the typed order on the tab's market.
pub fn resolve_in(
    intent: &ParsedOrderIntent,
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
    cx: &App,
) -> Result<Ticket, String> {
    let product = lines_feed::catalog::by_symbol(&intent.symbol)
        .ok_or_else(|| format!("unknown product \u{201c}{}\u{201d}", intent.symbol))?;
    let (contract, market) = market_for(&product, target, panes, cx)
        .ok_or_else(|| format!("no contract for {}", product.symbol))?;
    resolve(intent, &product, contract, market)
}

/// The chart to stage on: the target itself when it is a chart; with a DOM as the target, the
/// tab's first chart on the same account (or group), so the order is staged on the account the
/// card shows. `Err`: why there is none.
pub fn stage_chart(
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
    cx: &App,
) -> Result<gpui::Entity<crate::chart_view::ChartView>, &'static str> {
    let same = |a: &crate::trade_bar::PaneTrade, b: &crate::trade_bar::PaneTrade| {
        a.account == b.account && a.group.as_ref().map(|g| &g.0) == b.group.as_ref().map(|g| &g.0)
    };
    match target {
        Some(PaneHandle::Chart(c)) => Ok(c.clone()),
        Some(PaneHandle::Dom(d)) => {
            let dom = d.read(cx).trade_ref();
            let mut charts = panes.iter().filter_map(|h| match h {
                PaneHandle::Chart(c) => Some(c),
                _ => None,
            });
            let any = charts.clone().next().is_some();
            charts
                .find(|c| same(c.read(cx).trade_ref(), dom))
                .cloned()
                .ok_or(if any { NO_CHART_ON_ACCOUNT } else { NO_CHART })
        }
        _ => Err(NO_CHART),
    }
}

/// No chart to stage on.
pub const NO_CHART: &str = "open a chart to stage on chart, or press Ctrl+Enter to send";
/// The focused DOM's account has no chart in the tab.
pub const NO_CHART_ON_ACCOUNT: &str =
    "no chart on this account in the tab: focus a chart, or press Ctrl+Enter to send";
/// A market order on Enter.
pub const MARKET_NOT_STAGED: &str = "a market order can't be staged: press Ctrl+Enter to send";
/// No DOM or chart to send from.
pub const NO_PANE: &str = "focus a DOM or chart on this product to send from it";

/// Stage `t` on the chart for the card's `target`. `Ok(note)`: what to say.
pub fn stage(
    t: &Ticket,
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
    cx: &mut App,
) -> Result<String, String> {
    let chart = stage_chart(target, panes, cx)?;
    let (stop, price) = match t.kind {
        OrderKind::Limit { price } => (false, price),
        OrderKind::Stop { trigger } => (true, trigger),
        _ => return Err(MARKET_NOT_STAGED.into()),
    };
    let p = crate::chart_trade::TypedStage {
        product: t.product.id,
        contract: t.contract,
        order: crate::chart_trade::MenuOrder {
            side: t.side,
            stop,
            price,
        },
        qty: t.qty,
        stop: t.stop,
        target: t.target,
    };
    let now = chart.update(cx, |c, cx| c.stage_typed(p, cx))?;
    Ok(if now {
        "Staged on the chart: Place \u{23ce} sends it".to_owned()
    } else {
        format!(
            "Switching the chart to {}: the order stages when its market comes",
            t.product.symbol
        )
    })
}

/// Send `t` from the card's `target` pane only (the account it shows), never another pane:
/// it must show the order's product. `Ok(note)`: what happened.
///
/// `switches`: every DOM's trading switch (`workspace::dom_switches`): a chart sends only
/// through a linked DOM's, as its own orders do.
pub fn send(
    t: &Ticket,
    target: Option<&PaneHandle>,
    switches: &[crate::workspace::DomSwitch],
    cx: &mut App,
) -> Result<String, String> {
    let on_product = match target {
        Some(PaneHandle::Chart(c)) => c.read(cx).trade_product().id == t.product.id,
        Some(PaneHandle::Dom(d)) => d.read(cx).trade_product().id == t.product.id,
        _ => return Err(NO_PANE.into()),
    };
    if !on_product {
        return Err(format!(
            "the focused pane shows another product: switch it to {} to send",
            t.product.symbol
        ));
    }
    let issued = Instant::now();
    let ticket = t.clone();
    let build = move |ctx: &crate::dom_trade::EntryCtx| {
        if ctx.contract != ticket.contract {
            return Err(crate::dom_trade::Refusal(
                "the pane shows another contract: type it again",
            ));
        }
        Ok(ticket.command(ctx.account.clone()))
    };
    let headline = t.headline();
    match target {
        Some(PaneHandle::Dom(d)) => d.update(cx, |v, cx| {
            if !v.trade_ref().arming.is_armed() {
                return Err(crate::dom_trade::ENABLE_TO_TRADE.to_owned());
            }
            let ctx = crate::trade_bar::entry_ctx(v, cx).map_err(str::to_owned)?;
            let cmd = build(&ctx).map_err(|r| r.0.to_owned())?;
            if let Some(why) = crate::trade_bar::size_refusal(v, &cmd, cx) {
                return Err(why);
            }
            let cmd = crate::trade_bar::for_pane(v.trade_ref(), cmd).map_err(str::to_owned)?;
            let act = crate::trade_bar::group_act(&cmd);
            let check = crate::trade_bar::pane_check(v, cx);
            let trading =
                crate::trading::Trading::try_global(cx).ok_or("trading is not running")?;
            let (id, outcome) = trading.submit_checked(Source::Palette, issued, cmd, Some(check));
            match outcome {
                crate::trading::SubmitOutcome::Sent => {
                    if let Some(act) = act {
                        v.trade().group_sent(id, act);
                    }
                    Ok(format!("Sent: {headline}"))
                }
                outcome => Err(not_sent(&outcome)),
            }
        }),
        Some(PaneHandle::Chart(c)) => {
            let ev = c.read(cx).typed_order(build, cx)?;
            let enabled = crate::chart_trade::linked_dom_enabled(
                ev.link,
                &ev.account,
                ev.contract,
                switches
                    .iter()
                    .map(|(l, a, k, on)| (*l, a.as_ref(), *k, *on)),
            );
            if !enabled {
                return Err(ev.refused.to_owned());
            }
            let trading =
                crate::trading::Trading::try_global(cx).ok_or("trading is not running")?;
            let check = crate::trade_bar::pane_check(c.read(cx), cx);
            let (id, outcome) =
                trading.submit_checked(Source::Palette, ev.issued, ev.command.clone(), Some(check));
            if outcome != crate::trading::SubmitOutcome::Sent {
                // The chart flashes it too, as for its own orders.
                c.update(cx, |v, cx| v.order_held(&outcome, &ev, cx));
                return Err(not_sent(&outcome));
            }
            if let Some(act) = crate::trade_bar::group_act(&ev.command) {
                c.update(cx, |v, cx| {
                    v.trade().group_sent(id, act);
                    cx.notify();
                });
            }
            Ok(format!("Sent: {headline}"))
        }
        _ => Err(NO_PANE.into()),
    }
}

/// Held (the cross-source check asks for a second press: Ctrl+Enter again, soon, sends the
/// same order) or refused before it was sent.
fn not_sent(outcome: &crate::trading::SubmitOutcome) -> String {
    match outcome {
        crate::trading::SubmitOutcome::Confirm(why) => {
            format!("Not sent yet (Ctrl+Enter again confirms): {why}")
        }
        crate::trading::SubmitOutcome::Denied(why) => format!("Not sent: {why}"),
        crate::trading::SubmitOutcome::Sent => "Sent".to_owned(),
    }
}

// ---- the card ------------------------------------------------------------------------------

/// The card above the commands: the order on its product's grid, or why it isn't one.
#[allow(clippy::too_many_arguments)]
pub fn card(
    typed: &TypedOrder,
    resolved: Option<&Result<Ticket, String>>,
    target: &Target,
    ai: &AiAsk,
    ai_on: bool,
    mode: crate::pnl::PnlDisplay,
    t: &Theme,
    on_stage: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    on_send: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let dim = |s: String| div().text_color(t.text_dim).child(s);
    let mono = |s: String| {
        div()
            .font_family(crate::fonts::MONO)
            .text_color(t.text_main)
            .whitespace_nowrap()
            .child(s)
    };
    let mut body = div().flex().flex_col().gap_1().px_3().py_2();
    let head = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .text_size(crate::zoom::ui(11.0))
                .text_color(t.text_dim)
                .child(if typed.from_ai {
                    "ORDER TICKET \u{b7} read by the local AI"
                } else {
                    "ORDER TICKET"
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .text_color(t.text_main)
                        .whitespace_nowrap()
                        .child(target.label.clone()),
                )
                .child(crate::trade_bar::badge(target.badge, t)),
        );
    body = body.child(head);
    let ticket = match (resolved, &typed.intent) {
        (Some(Ok(tk)), _) => Some(tk),
        (Some(Err(e)), _) | (None, Err(e)) => {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(t.warn)
                            .text_color(t.on_warn)
                            .font_weight(FontWeight::BOLD)
                            .child("Not an order"),
                    )
                    .child(div().text_color(t.text_main).child(e.clone())),
            );
            if typed.unclear && ai_on {
                body = body.child(dim(match ai {
                    AiAsk::Idle => "Tab: ask the local AI".to_owned(),
                    AiAsk::Asking => "Asking the local AI\u{2026}".to_owned(),
                    AiAsk::Failed(e) => format!("Local AI: {e}"),
                }));
            }
            None
        }
        (None, Ok(_)) => None,
    };
    let Some(tk) = ticket else {
        return div().border_b_1().border_color(t.axis_line).child(body);
    };
    let buy = tk.side == Side::Buy;
    let side_color = if buy { t.up } else { t.down };
    let contract = tk.contract.label(&tk.product).as_str().to_owned();
    body = body.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                div()
                    .font_family(crate::fonts::MONO)
                    .font_weight(FontWeight::BOLD)
                    .text_color(side_color)
                    .whitespace_nowrap()
                    .child(tk.headline()),
            )
            .child(dim(contract)),
    );
    let line = |tag: &'static str, value: String| {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .child(
                div()
                    .w(crate::zoom::ui(28.0))
                    .text_color(t.text_dim)
                    .child(tag),
            )
            .child(mono(value))
    };
    if let Some(p) = tk.target {
        body = body.child(line("TP", leg_line(tk, p, tk.target_ticks, mode)));
    }
    if let Some(p) = tk.stop {
        body = body.child(line("SL", leg_line(tk, p, tk.stop_ticks, mode)));
    }
    if tk.kind == OrderKind::Market
        && tk.has_legs()
        && let Some(a) = tk.anchor
    {
        body = body.child(dim(format!(
            "Legs measured from {} {} now",
            if buy { "the ask" } else { "the bid" },
            fmt_price(a, &tk.product)
        )));
    }
    let mut warnings: Vec<String> = tk.warnings.clone();
    if let Some(src) = &target.prices_from {
        warnings.push(format!("Prices from {src}: far orders ask to CONFIRM"));
    }
    for w in warnings {
        body = body.child(
            div().flex().flex_row().child(
                div()
                    .px_1()
                    .rounded_sm()
                    .bg(t.warn)
                    .text_color(t.on_warn)
                    .child(w),
            ),
        );
    }
    let button = |id: &'static str, label: &'static str, primary: bool| {
        div()
            .id(id)
            .px_2()
            .py(crate::zoom::ui(2.0))
            .rounded_sm()
            .border_1()
            .border_color(if primary { t.accent } else { t.control_edge })
            .text_color(t.text_main)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(|s| s.bg(t.ghost_hover))
            .child(label)
    };
    let stageable = tk.kind != OrderKind::Market;
    body = body.child(
        div()
            .flex()
            .flex_row()
            .justify_end()
            .gap_2()
            .pt_1()
            .when(stageable, |d| {
                d.child(
                    button("ticket-stage", "Stage on chart \u{23ce}", true).on_mouse_down(
                        MouseButton::Left,
                        move |e, w, cx| {
                            cx.stop_propagation();
                            on_stage(e, w, cx);
                        },
                    ),
                )
            })
            .child(
                button("ticket-send", "Send order Ctrl+\u{23ce}", !stageable).on_mouse_down(
                    MouseButton::Left,
                    move |e, w, cx| {
                        cx.stop_propagation();
                        on_send(e, w, cx);
                    },
                ),
            ),
    );
    div().border_b_1().border_color(t.axis_line).child(body)
}
