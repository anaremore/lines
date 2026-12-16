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

use crate::chart_refs::ChartRefs;
use crate::order_intent::{Market, ParsedOrderIntent, Ticket, fmt_price, leg_line, resolve_with};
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
    /// When a ticket arrived without a key typed (a local model's answer, or spoken words):
    /// Enter and Ctrl+Enter wait [`AI_SETTLE`] after it, so a ticket that lands as a key is
    /// pressed is never acted on unseen.
    pub arrived: Option<Instant>,
}

/// How long a local model's ticket shows before Enter or Ctrl+Enter act on it.
pub const AI_SETTLE: std::time::Duration = std::time::Duration::from_millis(600);
/// Enter or Ctrl+Enter on a local model's ticket that just arrived.
pub const AI_JUST_ARRIVED: &str = "the local AI's ticket just changed: check it, then press again";
/// Enter or Ctrl+Enter on a spoken ticket that just arrived.
pub const VOICE_JUST_ARRIVED: &str = "the spoken ticket just changed: check it, then press again";

/// Why Enter or Ctrl+Enter must wait at `now`: the ticket arrived without a key typed less
/// than [`AI_SETTLE`] ago.
pub fn settling(typed: &TypedOrder, now: Instant) -> Option<&'static str> {
    let at = typed.arrived?;
    (typed.intent.is_ok() && now.saturating_duration_since(at) < AI_SETTLE).then_some(
        if typed.from_ai {
            AI_JUST_ARRIVED
        } else {
            VOICE_JUST_ARRIVED
        },
    )
}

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

/// Whether `a` and `b` are a micro and its mini (MES and ES, MNQ and NQ, M2K and RTY…): one
/// micro unit, on the same price grid, so one's chart prices the other's orders.
pub fn siblings(a: &Product, b: &Product) -> bool {
    a.id != b.id
        && a.price == b.price
        && a.micro
            .zip(b.micro)
            .is_some_and(|(x, y)| x.micro == y.micro)
}

fn charts(
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
) -> Vec<gpui::Entity<crate::chart_view::ChartView>> {
    target
        .into_iter()
        .chain(panes.iter())
        .filter_map(|h| match h {
            PaneHandle::Chart(c) => Some(c.clone()),
            _ => None,
        })
        .collect()
}

/// The chart whose names an order's words may use, before its product is known: the target
/// when it is a chart, else the tab's first chart (`ChartRefs::default()`: none).
pub fn typing_refs(target: Option<&PaneHandle>, panes: &[PaneHandle], cx: &App) -> ChartRefs {
    charts(target, panes)
        .first()
        .map(|c| c.read(cx).chart_refs())
        .unwrap_or_default()
}

/// The prices named on the tab's chart of `product` (the target first), else on a chart of its
/// micro or mini sibling on the same grid (`Some(contract)`: that chart's contract).
pub fn refs_for(
    product: &Product,
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
    cx: &App,
) -> (ChartRefs, Option<String>) {
    let all = charts(target, panes);
    if let Some(c) = all
        .iter()
        .find(|c| c.read(cx).trade_product().id == product.id)
    {
        return (c.read(cx).chart_refs(), None);
    }
    if let Some(c) = all
        .iter()
        .find(|c| siblings(c.read(cx).trade_product(), product))
    {
        let mut r = c.read(cx).chart_refs();
        let from = r.contract.clone();
        r.product = Some(product.clone());
        return (r, from);
    }
    (ChartRefs::new(product.clone()), None)
}

/// `product`'s contract and market from a pane in the tab showing its micro or mini sibling on
/// the same grid: the same delivery month, that pane's quote, and its contract's label.
fn sibling_market(
    product: &Product,
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
    cx: &App,
) -> Option<(ContractKey, Market, String)> {
    target
        .into_iter()
        .chain(panes.iter())
        .filter_map(|h| store_of(h, cx))
        .find_map(|st| {
            let d = st.try_read()?;
            if !siblings(&d.product, product) {
                return None;
            }
            let theirs = d.contract?;
            let (y, m) = theirs.year_month()?;
            // Only onto the product's own front month: a mini and its micro may expire on
            // different days (CL and MCL), so a mapped month may already be gone.
            let ours = lines_feed::front_month(product, None)?;
            if ours.year_month() != Some((y, m)) {
                return None;
            }
            let market = Market {
                bid: d.book.best_bid().map(|b| b.0).or(d.bid),
                ask: d.book.best_ask().map(|a| a.0).or(d.ask),
                last: d.last_trade,
            };
            (market != Market::default()).then(|| {
                (
                    ContractKey::monthly(product.id, y, m),
                    market,
                    theirs.label(&d.product).as_str().to_owned(),
                )
            })
        })
}

/// Resolve the typed order on the tab's market, prices named on the product's chart (or its
/// micro or mini sibling's) read from it now.
pub fn resolve_in(
    intent: &ParsedOrderIntent,
    target: Option<&PaneHandle>,
    panes: &[PaneHandle],
    cx: &App,
) -> Result<Ticket, String> {
    let product = lines_feed::catalog::by_symbol(&intent.symbol)
        .ok_or_else(|| format!("unknown product \u{201c}{}\u{201d}", intent.symbol))?;
    let (mut contract, mut market) = market_for(&product, target, panes, cx)
        .ok_or_else(|| format!("no contract for {}", product.symbol))?;
    let mut quote_from = None;
    if market == Market::default()
        && let Some((k, m, from)) = sibling_market(&product, target, panes, cx)
    {
        (contract, market, quote_from) = (k, m, Some(from));
    }
    let (refs, refs_from) = refs_for(&product, target, panes, cx);
    let mut t = resolve_with(intent, &product, contract, market, &refs)?;
    let named = t.entry_ref.is_some() || t.stop_ref.is_some() || t.target_ref.is_some();
    named_month_check(named, &refs, contract, &product)?;
    t.quote_from = quote_from;
    // Prices named on a sibling's chart say so, whether or not the quote came from it too.
    t.refs_from = refs_from.filter(|_| named);
    Ok(t)
}

/// A price named on a chart of another delivery month is off by the spread: refused. So is
/// one named while the chart's contract can't be read (still loading, or its data busy): the
/// month is never assumed.
fn named_month_check(
    named: bool,
    refs: &ChartRefs,
    contract: ContractKey,
    product: &Product,
) -> Result<(), String> {
    if !named {
        return Ok(());
    }
    let Some(chart) = refs.key else {
        return Err("the chart's contract isn't ready yet: try again".into());
    };
    if chart.year_month() != contract.year_month() {
        return Err(format!(
            "the chart shows {}, the order is for {}: name prices on the order's own month",
            refs.contract.as_deref().unwrap_or("another month"),
            contract.label(product).as_str()
        ));
    }
    Ok(())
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
    let build = move |ctx: &crate::dom_trade::EntryCtx| send_command(&ticket, ctx);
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

/// The command `t` sends from a pane whose entry context is `ctx`: on the pane's contract
/// only, and a stop or target only on an order that opens or adds (as Enter refuses them on
/// a reducing one: a bracket's legs on a reducing order would outlive the position).
pub fn send_command(
    t: &Ticket,
    ctx: &crate::dom_trade::EntryCtx,
) -> Result<lines_trading::Command, crate::dom_trade::Refusal> {
    if ctx.contract != t.contract {
        return Err(crate::dom_trade::Refusal(
            "the pane shows another contract: type it again",
        ));
    }
    if t.has_legs() && !crate::dom_trade::opens_or_adds(t.side, ctx.position) {
        return Err(crate::dom_trade::Refusal(crate::chart_trade::TYPED_REDUCES));
    }
    Ok(t.command(ctx.account.clone()))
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

// ---- focus ---------------------------------------------------------------------------------

/// Whether Enter acts on the ticket card: there is one, and it has the focus (or there are no
/// command rows to have it). Otherwise Enter runs the selected command row.
pub fn ticket_has_focus(has_ticket: bool, ticket_focused: bool, rows: usize) -> bool {
    has_ticket && (ticket_focused || rows == 0)
}

/// â†‘ (`down` false) or â†“ in the palette. With a ticket the card is one more stop before the
/// first row (â†“ from the card goes to row 0, â†‘ from row 0 back to the card, and the ends
/// wrap through it); without one the rows wrap as before.
pub fn palette_step(
    has_ticket: bool,
    ticket_focused: &mut bool,
    selected: &mut usize,
    rows: usize,
    down: bool,
) {
    if !has_ticket {
        *ticket_focused = false;
        let n = rows.max(1);
        *selected = if down {
            (*selected + 1) % n
        } else {
            (*selected + n - 1) % n
        };
        return;
    }
    if rows == 0 {
        *ticket_focused = true;
        return;
    }
    match (*ticket_focused, down) {
        (true, true) => {
            *ticket_focused = false;
            *selected = 0;
        }
        (true, false) => {
            *ticket_focused = false;
            *selected = rows - 1;
        }
        (false, true) if *selected + 1 >= rows => *ticket_focused = true,
        (false, true) => *selected += 1,
        (false, false) if *selected == 0 => *ticket_focused = true,
        (false, false) => *selected -= 1,
    }
}

// ---- the card ------------------------------------------------------------------------------

/// The keys that stage the ticket, as caps: `Enter`.
pub fn stage_keys(mac: bool) -> Vec<String> {
    vec![crate::keymap::key_name("enter", mac)]
}

/// The keys that send it: `Ctrl` `Enter`, or `âŒ˜` `Enter` on macOS.
pub fn send_keys(mac: bool) -> Vec<String> {
    vec![
        if mac { "\u{2318}" } else { "Ctrl" }.to_owned(),
        crate::keymap::key_name("enter", mac),
    ]
}

/// The card above the commands: the order on its product's grid, or why it isn't one.
/// `focused`: Enter acts on the card (not on a command row): an accent edge marks it.
#[allow(clippy::too_many_arguments)]
pub fn card(
    typed: &TypedOrder,
    resolved: Option<&Result<Ticket, String>>,
    target: &Target,
    ai: &AiAsk,
    ai_on: bool,
    focused: bool,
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
    // The focus edge: always 2 px wide (transparent when not focused) so nothing shifts.
    let mut body = div()
        .flex()
        .flex_col()
        .gap_1()
        .px_3()
        .py_2()
        .border_l_2()
        .border_color(if focused {
            t.accent
        } else {
            gpui::transparent_black()
        });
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
                    .items_start()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .px_1()
                            .rounded_sm()
                            .bg(t.warn)
                            .text_color(t.on_warn)
                            .font_weight(FontWeight::BOLD)
                            .whitespace_nowrap()
                            .child("Not an order"),
                    )
                    // A long reason wraps inside the card.
                    .child(div().min_w_0().text_color(t.text_main).child(e.clone())),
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
    // Where a named price came from: its own child, so a long name wraps onto a continuation
    // line (it may break between words) while every price, size, tick count, amount and
    // contract stays whole and on the card (`docs/design.md` §4).
    let provenance = |r: String| {
        div()
            .min_w_0()
            .font_family(crate::fonts::MONO)
            .text_color(t.text_main)
            .child(format!("({r})"))
    };
    body = body.child(
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_x_2()
            .child(
                div()
                    .flex_none()
                    .font_family(crate::fonts::MONO)
                    .font_weight(FontWeight::BOLD)
                    .text_color(side_color)
                    .whitespace_nowrap()
                    .child(tk.headline()),
            )
            .when_some(tk.entry_ref.clone(), |d, r| d.child(provenance(r)))
            .child(dim(contract).flex_none().whitespace_nowrap()),
    );
    let line = |tag: &'static str, value: String, r: &Option<String>| {
        div()
            .flex()
            .flex_row()
            .gap_2()
            .child(
                div()
                    .flex_none()
                    .w(crate::zoom::ui(28.0))
                    .text_color(t.text_dim)
                    .child(tag),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .flex_1()
                    .min_w_0()
                    .gap_x_2()
                    .child(mono(value).flex_none())
                    .when_some(r.clone(), |d, r| d.child(provenance(r))),
            )
    };
    if let Some(p) = tk.target {
        body = body.child(line(
            "TP",
            leg_line(tk, p, tk.target_ticks, mode),
            &tk.target_ref,
        ));
    }
    if let Some(p) = tk.stop {
        body = body.child(line(
            "SL",
            leg_line(tk, p, tk.stop_ticks, mode),
            &tk.stop_ref,
        ));
    }
    match (&tk.quote_from, &tk.refs_from) {
        (Some(q), Some(r)) if q == r => {
            body = body.child(dim(format!("Quote and prices from {q}")));
        }
        (q, r) => {
            if let Some(q) = q {
                body = body.child(dim(format!("Quote from {q}")));
            }
            if let Some(r) = r {
                body = body.child(dim(format!("Prices from the {r} chart")));
            }
        }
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
    let mac = cfg!(target_os = "macos");
    let button = |id: &'static str, label: &'static str, keys: Vec<String>, primary: bool| {
        let hover = t.element_hover;
        div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_2()
            .py(crate::zoom::ui(2.0))
            .rounded_sm()
            .border_1()
            .border_color(if primary { t.accent } else { t.control_edge })
            .text_color(t.text_main)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .child(label)
            .children(crate::keycap::caps_of(&keys, t))
    };
    let stageable = tk.kind != OrderKind::Market;
    body =
        body.child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .gap_2()
                .pt_1()
                .when(stageable, |d| {
                    d.child(
                        button("ticket-stage", "Stage on chart", stage_keys(mac), true)
                            .on_mouse_down(MouseButton::Left, move |e, w, cx| {
                                cx.stop_propagation();
                                on_stage(e, w, cx);
                            }),
                    )
                })
                .child(
                    button("ticket-send", "Send order", send_keys(mac), !stageable).on_mouse_down(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_intent::{Reflex, parse};
    use lines_core::Month;
    use lines_trading::{AccountId, Command};

    fn ticket(text: &str) -> Ticket {
        let Reflex::Parsed(i) = parse(text) else {
            panic!("{text}");
        };
        let p = lines_feed::catalog::by_symbol("MES").unwrap();
        let k = ContractKey::monthly(p.id, 2026, Month::new(12).unwrap());
        crate::order_intent::resolve(&i, &p, k, Market::default()).unwrap()
    }

    /// Regression (review round 1, PR 300): with the chart's contract unreadable (loading, or
    /// its data busy), a named price skipped the month check. It fails closed now.
    #[test]
    fn a_named_price_needs_the_charts_month() {
        let p = lines_feed::catalog::by_symbol("ES").unwrap();
        let z26 = ContractKey::monthly(p.id, 2026, Month::new(12).unwrap());
        let h27 = ContractKey::monthly(p.id, 2027, Month::new(3).unwrap());
        let mut refs = ChartRefs::new(p.clone());
        // Nothing named: no chart needed.
        assert!(named_month_check(false, &refs, z26, &p).is_ok());
        // Named, the chart's contract unknown: refused, never assumed.
        let e = named_month_check(true, &refs, z26, &p).unwrap_err();
        assert!(e.contains("isn't ready"), "{e}");
        refs.key = Some(z26);
        refs.contract = Some("ESZ26".into());
        assert!(named_month_check(true, &refs, z26, &p).is_ok());
        let e = named_month_check(true, &refs, h27, &p).unwrap_err();
        assert!(e.contains("ESZ26") && e.contains("ESH27"), "{e}");
    }

    fn ctx(t: &Ticket, position: i64) -> crate::dom_trade::EntryCtx {
        crate::dom_trade::EntryCtx {
            account: AccountId::new("paper-1"),
            contract: t.contract,
            qty: t.qty,
            position,
            bracket: None,
            tick: t.product.price.tick,
            best_bid: None,
            best_ask: None,
            last: None,
        }
    }

    #[test]
    fn send_refuses_legs_on_a_reducing_order() {
        // LONG 5: a sell with a bracket reduces, so Ctrl+Enter refuses it as Enter does.
        let t = ticket("sell 2 MES at 7710 10pt bracket");
        assert_eq!(
            send_command(&t, &ctx(&t, 5)),
            Err(crate::dom_trade::Refusal(crate::chart_trade::TYPED_REDUCES))
        );
        // Flat or short: it opens or adds, and goes as one bracket.
        for pos in [0, -3] {
            assert!(matches!(
                send_command(&t, &ctx(&t, pos)),
                Ok(Command::PlaceBracket(_))
            ));
        }
        // No legs: a plain reducing order is fine.
        let plain = ticket("sell 2 MES at 7710");
        assert!(matches!(
            send_command(&plain, &ctx(&plain, 5)),
            Ok(Command::PlaceOrder(_))
        ));
    }

    #[test]
    fn send_refuses_another_contract() {
        let t = ticket("buy 1 MES at 7700");
        let mut c = ctx(&t, 0);
        c.contract = ContractKey::monthly(t.product.id, 2027, Month::new(3).unwrap());
        assert!(send_command(&t, &c).is_err());
    }

    #[test]
    fn the_ticket_and_the_rows_take_the_focus_in_turn() {
        let (mut focus, mut sel) = (true, 0);
        // The card first: Enter acts on it.
        assert!(ticket_has_focus(true, focus, 3));
        palette_step(true, &mut focus, &mut sel, 3, true);
        assert_eq!((focus, sel), (false, 0));
        assert!(!ticket_has_focus(true, focus, 3), "row 0 runs its command");
        palette_step(true, &mut focus, &mut sel, 3, true);
        palette_step(true, &mut focus, &mut sel, 3, true);
        assert_eq!((focus, sel), (false, 2));
        // Past the last row: back to the card.
        palette_step(true, &mut focus, &mut sel, 3, true);
        assert!(focus);
        // â†‘ from the card: the last row; â†‘ from row 0: the card.
        palette_step(true, &mut focus, &mut sel, 3, false);
        assert_eq!((focus, sel), (false, 2));
        sel = 0;
        palette_step(true, &mut focus, &mut sel, 3, false);
        assert!(focus);
        // No rows: the card keeps the focus, and Enter acts on it whatever the flag says.
        palette_step(true, &mut focus, &mut sel, 0, true);
        assert!(focus);
        assert!(ticket_has_focus(true, false, 0));
        // No ticket: rows wrap and the card never has the focus.
        let (mut focus, mut sel) = (true, 0);
        palette_step(false, &mut focus, &mut sel, 3, false);
        assert_eq!((focus, sel), (false, 2));
        assert!(!ticket_has_focus(false, true, 3));
    }

    #[test]
    fn the_send_key_is_the_platforms_secondary() {
        assert_eq!(send_keys(false), ["Ctrl", "Enter"]);
        assert_eq!(send_keys(true), ["\u{2318}", "Enter"]);
        assert_eq!(stage_keys(false), ["Enter"]);
    }

    #[test]
    fn micro_and_mini_share_a_chart() {
        let by = |s: &str| lines_feed::catalog::by_symbol(s).unwrap();
        for (a, b) in [
            ("ES", "MES"),
            ("NQ", "MNQ"),
            ("YM", "MYM"),
            ("RTY", "M2K"),
            ("CL", "MCL"),
            ("GC", "MGC"),
        ] {
            assert!(siblings(&by(a), &by(b)), "{a} {b}");
            assert!(siblings(&by(b), &by(a)), "{b} {a}");
        }
        assert!(!siblings(&by("ES"), &by("ES")));
        assert!(!siblings(&by("ES"), &by("NQ")));
        assert!(!siblings(&by("MES"), &by("MNQ")));
    }
}
