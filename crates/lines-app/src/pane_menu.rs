//! What a pane's context menu holds, by the menu rules (`docs/design.md`, "Menus";
//! `crate::menu`): about 12 top-level rows; sets as submenus one level deep, each showing its
//! value (Timeframe ›, Show ›, Drawings ›, Columns ›, Pane ›, Link ›); show/hide as switches;
//! never a row per instance; destructive rows last; "Settings…" (at the pane's own section) then "All
//! commands…" at the end. An object under the
//! pointer (an order's tag, a drawing) gets its own menu instead, its name and value as a
//! header. Pure: the workspace and pane windows read the pane's state into [`PaneMenu`].

use lines_core::Timeframe;
use lines_core::drawings::Tool;

use crate::commands::{Command, DrawCmd, OrderCmd, StrategyCmd};
use crate::layout::{LinkGroup, PaneKind, link_letter};
use crate::menu::MenuItem;
use crate::pane_columns::{Column, ColumnCmd};
use crate::pnl::PnlDisplay;
use crate::wsdoc::{JournalGroup, PositionsList};

/// The timeframes a chart's Timeframe › lists; "All timeframes…" opens the full list.
pub const QUICK_TIMEFRAMES: [Timeframe; 9] = [
    Timeframe::Minutes(1),
    Timeframe::Minutes(2),
    Timeframe::Minutes(5),
    Timeframe::Minutes(15),
    Timeframe::Minutes(30),
    Timeframe::Hours(1),
    Timeframe::Day,
    Timeframe::Ticks(233),
    Timeframe::Ticks(1000),
];

/// The drawing tools Drawings › lists.
const DRAW_TOOLS: [(&str, Tool); 6] = [
    ("Trend line", Tool::Trend),
    ("Horizontal line", Tool::HLine),
    ("Vertical line", Tool::VLine),
    ("Rectangle", Tool::Rect),
    ("Text", Tool::Note),
    ("Measure", Tool::Measure),
];

/// A chart's state, as its menu shows it.
#[derive(Clone, Debug)]
pub struct ChartMenu {
    pub timeframe: Timeframe,
    /// Trade history's options (`trade_marks::TradesConfig`).
    pub trades: crate::trade_marks::TradesConfig,
    /// Trade-built bars (ticks, volume, range): their session switch shows.
    pub on_ticks: bool,
    pub tick_continuous: bool,
    /// The chart has level sources: (levels shown, labels shown, where its labels go).
    pub levels: Option<(bool, bool, crate::levels_layer::LabelPlace)>,
    pub studies_shown: bool,
    /// The chart keeps its own studies, not its symbol's (decision 0039).
    pub separate_studies: bool,
    /// The chart's Volume: on the chart (`Some(true)`) or in a pane; `None`: no Volume.
    pub volume: Option<bool>,
    pub study_labels_shown: bool,
    pub strategy_marks_shown: bool,
    pub clean: bool,
    pub order_strip: bool,
    pub magnet: bool,
    pub drawings_shown: bool,
    /// The drawing toolbar is shown (`crate::drawing_toolbar`).
    pub drawing_tools: bool,
    pub drawing_selected: bool,
    pub symbol: String,
    pub chart_only: bool,
    /// The order section a right click on the plot opens with (`None`: no section: not on
    /// the plot, or an option chart, which keeps its trigger flow).
    pub orders: Option<ChartOrders>,
}

/// The chart menu's order section (owner-approved mock, 2026-11-09).
#[derive(Clone, Debug, PartialEq)]
pub enum ChartOrders {
    /// The header ("At 6012.25 · 2 contracts · bracket 8/16") and the two orders.
    Rows {
        header: String,
        /// Each order's label, the order, and its "…with bracket" row's label (`None`: the
        /// order reduces the position, so no bracket goes on it).
        rows: Vec<(String, crate::chart_trade::MenuOrder, Option<String>)>,
        /// The contract and size they are offered with (checked again when one is chosen).
        offer: crate::chart_trade::Offer,
    },
    /// One dim row saying why there are none (trading off, no live price).
    Note(String),
}

#[derive(Clone, Debug)]
pub struct DomMenu {
    pub trail: bool,
    pub half_life_ms: u32,
    /// Which trades the Volume column counts.
    pub volume: lines_core::VapWindow,
}

#[derive(Clone, Debug)]
pub struct JournalMenu {
    pub group: JournalGroup,
    pub all_dates: bool,
    /// What it shows, in words ("All accounts", "Group · Evals", an account's label).
    pub filter: String,
    /// Every choice: its label, its key (`JournalFilter::key`, 0 for every account) and
    /// whether it is the one shown.
    pub filters: Vec<(String, u64, bool)>,
    /// What-if is on, and which rules are (`WhatIfPreset::ALL` order).
    pub what_if: bool,
    pub presets: [bool; 4],
}

/// A positions pane's state: which list it shows, and how many orders it lists.
#[derive(Clone, Copy, Debug)]
pub struct PositionsMenu {
    pub list: PositionsList,
    pub orders: usize,
}

/// A pane's state, as its menu shows it.
#[derive(Clone, Debug)]
pub struct PaneMenu {
    pub kind: PaneKind,
    /// The contract a market pane shows (`None`: a pane without a market).
    pub symbol: Option<String>,
    /// A table's columns that can be hidden: name, column, shown.
    pub columns: Option<Vec<(String, Column, bool)>>,
    pub link: LinkGroup,
    pub chart: Option<ChartMenu>,
    pub dom: Option<DomMenu>,
    pub journal: Option<JournalMenu>,
    pub positions: Option<PositionsMenu>,
    /// The app's P&L display (a DOM's menu sets it).
    pub pnl: PnlDisplay,
    /// The linked DOMs / time & sales a toggle acts on: shown, hidden, or none (no row).
    pub linked_dom: Option<bool>,
    pub linked_tape: Option<bool>,
    pub hidden_panes: bool,
    pub detached_panes: bool,
    pub closed_tabs: bool,
    /// Recording live feeds (`crate::recording`): on or off; `None` when there is nothing live
    /// to record (no row).
    pub recording: Option<bool>,
}

/// The thing under the pointer at a right click.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuObject {
    /// A working order's tag: its id, its tag's text and P&L, and whether breakeven would move
    /// it ([`offers_breakeven`]).
    Order { id: u64, title: String, stop: bool },
    /// An order's row in the positions pane's Orders list: its id, `Limit Buy 2 @ 6010.00`,
    /// and why it can't be canceled here (`None`: it can).
    ListedOrder {
        id: u64,
        title: String,
        off: Option<String>,
    },
    /// A drawing (now the selection): what it is, and whether it has a style to edit (a plugin
    /// tool's levels are styled by kind, in the Studies menu).
    Drawing { title: String, style: bool },
    /// The temporary measure: which parts its readout shows.
    Measure {
        show: crate::chart_draw::MeasureShow,
        /// The P&L display setting: off hides ticks and P&L whatever the choice, and the
        /// rows say so (money-relevant: never a checked box that shows nothing).
        pnl: crate::pnl::PnlDisplay,
    },
    /// A study's legend row (`crate::legend`): its title, whether it is hidden, whether it
    /// can be removed (a level source is only hidden), and whether it can move up or down.
    Study {
        title: String,
        hidden: bool,
        removable: bool,
        up: bool,
        down: bool,
    },
}

/// A menu a screenshot opens (`--context-menu`, decision 0009): the focused pane's, or the
/// focused chart's first working order's; with one submenu open; at a window point.
#[derive(Clone, Debug, PartialEq)]
pub struct ShotMenu {
    pub order: bool,
    /// A legend row's menu (`study:SPEC`, `crate::legend::study_spec`).
    pub study: Option<String>,
    /// The focused chart's temporary measure's menu (`measure`).
    pub measure: bool,
    /// The tab's menu (`tab`).
    pub tab: bool,
    pub sub: Option<String>,
    pub at: (f32, f32),
}

/// `pane`, `order` or `tab`, then `:Label` to open the submenu of that row, then `@X,Y` (logical px;
/// default 200,120): `pane:Show@1400,300`.
pub fn parse_shot_menu(s: &str) -> Result<ShotMenu, String> {
    let (rest, at) = match s.split_once('@') {
        Some((rest, at)) => {
            let (x, y) = at
                .split_once(',')
                .ok_or_else(|| format!("{at}: expected X,Y"))?;
            let n = |v: &str| {
                v.trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(|| format!("{v}: not a position"))
            };
            (rest, (n(x)?, n(y)?))
        }
        None => (s, (200.0, 120.0)),
    };
    let (what, sub) = match rest.split_once(':') {
        Some((w, sub)) => (w, Some(sub.to_owned())),
        None => (rest, None),
    };
    if what == "study" {
        let spec = sub.ok_or("study: expected study:SPEC (e.g. study:vwap:0)")?;
        crate::legend::study_spec(&spec)?;
        return Ok(ShotMenu {
            order: false,
            study: Some(spec),
            measure: false,
            tab: false,
            sub: None,
            at,
        });
    }
    let (order, tab, measure) = match what {
        "pane" => (false, false, false),
        "order" => (true, false, false),
        "tab" => (false, true, false),
        "measure" => (false, false, true),
        other => {
            return Err(format!(
                "{other}: expected pane, order, tab, measure or study"
            ));
        }
    };
    Ok(ShotMenu {
        order,
        study: None,
        measure,
        tab,
        sub,
        at,
    })
}

/// Whether an order's menu offers "Move all stops to breakeven": a stop order against an open
/// position (a long's sell stops, a short's buy stops), what `trade_bar::protective` moves.
pub fn offers_breakeven(stop_order: bool, sells: bool, position: Option<i64>) -> bool {
    stop_order && position.is_some_and(|q| q != 0 && sells == (q > 0))
}

fn row(label: &str, cmd: Command) -> MenuItem {
    MenuItem::named(label, cmd, false)
}

/// An on/off switch: a box, checked when on.
fn toggle(label: &str, cmd: Command, on: bool) -> MenuItem {
    MenuItem::named(label, cmd, on).switch()
}

/// One of a set (a timeframe, a link group): a check on the one in force.
fn pick(label: &str, cmd: Command, on: bool) -> MenuItem {
    MenuItem::named(label, cmd, on)
}

/// An object's menu: its name and value, what can be done to it, the destructive row last.
pub fn object_items(o: &MenuObject) -> Vec<MenuItem> {
    match o {
        MenuObject::Order { id, title, stop } => {
            let mut v = vec![MenuItem::title(title), MenuItem::sep()];
            if *stop {
                // The position's stops, through the modify path (`TradeCmd::Breakeven`).
                v.push(row(
                    "Move all stops to breakeven",
                    Command::Order(OrderCmd::Breakeven),
                ));
            }
            v.push(row("Change size…", Command::Order(OrderCmd::Resize(*id))));
            v.push(MenuItem::sep());
            v.push(row("Cancel order", Command::Order(OrderCmd::Cancel(*id))).destructive());
            v
        }
        MenuObject::ListedOrder { id, title, off } => {
            let mut v = vec![MenuItem::title(title), MenuItem::sep()];
            match off {
                // Said in its place, never a row that does nothing.
                Some(why) => v.push(MenuItem::title(&format!("Can't cancel here: {why}"))),
                None => {
                    v.push(row("Cancel order", Command::Order(OrderCmd::Cancel(*id))).destructive())
                }
            }
            v
        }
        MenuObject::Measure { show, pnl } => {
            use crate::chart_draw::MeasurePart;
            let mut v = vec![MenuItem::title("Measure"), MenuItem::sep()];
            for p in MeasurePart::ALL {
                let hidden = match p {
                    MeasurePart::Ticks => !pnl.ticks(),
                    MeasurePart::Pnl => !pnl.money(),
                    _ => false,
                };
                let label = if hidden {
                    format!("{} (P&L display: {})", p.label(), pnl.label())
                } else {
                    p.label().to_owned()
                };
                v.push(toggle(
                    &label,
                    Command::Draw(DrawCmd::MeasurePart(p)),
                    show.get(p),
                ));
            }
            v.push(MenuItem::sep());
            v.push(row("Remove measure", Command::Draw(DrawCmd::RemoveMeasure)).destructive());
            v
        }
        MenuObject::Study {
            title,
            hidden,
            removable,
            up,
            down,
        } => {
            use crate::commands::StudyCmd;
            let mut v = vec![
                MenuItem::title(title),
                MenuItem::sep(),
                // A switch, checked while shown (never a label that flips).
                toggle("Visible", Command::Study(StudyCmd::ToggleHidden), !*hidden),
                row("Settings…", Command::Study(StudyCmd::Settings)),
                row(
                    "Add to every chart in this tab",
                    Command::Study(StudyCmd::AddToTab),
                ),
            ];
            let mut moves = Vec::new();
            if *up {
                moves.push(row("Move up", Command::Study(StudyCmd::Move(true))));
            }
            if *down {
                moves.push(row("Move down", Command::Study(StudyCmd::Move(false))));
            }
            if !moves.is_empty() {
                v.push(MenuItem::submenu("Move up / down", "", moves));
            }
            if *removable {
                v.push(MenuItem::sep());
                let mut remove = row("Remove", Command::Study(StudyCmd::Remove)).destructive();
                // Del on the row under the pointer (no command key: the row is the pointer's).
                remove.hint = "Del".into();
                remove.key = None;
                remove.hint_cap = true;
                v.push(remove);
            }
            v
        }
        MenuObject::Drawing { title, style } => {
            let mut v = vec![MenuItem::title(title), MenuItem::sep()];
            if *style {
                v.push(row("Style…", Command::Draw(DrawCmd::Style)));
                v.push(MenuItem::sep());
            }
            v.push(row("Delete", Command::Draw(DrawCmd::DeleteSelected)).destructive());
            v
        }
    }
}

/// The chart menu's order section, its separator below (main and popped-out windows).
pub fn order_items(o: &ChartOrders) -> Vec<MenuItem> {
    let mut v = Vec::with_capacity(4);
    match o {
        ChartOrders::Rows {
            header,
            rows,
            offer,
        } => {
            v.push(MenuItem::title(header));
            // Each order twice: sent at once, then staged on the chart with its bracket's legs
            // (unsent until Place). A row whose order would reduce the position has no staged
            // twin: no bracket goes on it.
            for (label, o, stage) in rows {
                v.push(row(label, Command::Order(OrderCmd::Place(*o, *offer))));
                if let Some(staged) = stage {
                    v.push(row(staged, Command::Order(OrderCmd::Stage(*o, *offer))));
                }
            }
        }
        ChartOrders::Note(n) => v.push(MenuItem::title(n)),
    }
    v.push(MenuItem::sep());
    v
}

/// Whether a menu has a row that places an order: it opens with nothing highlighted, so a
/// stray Enter never sends one (design.md §6 rule 5).
pub fn places_orders(items: &[MenuItem]) -> bool {
    items.iter().any(|i| {
        matches!(
            i.cmd,
            Some(Command::Order(OrderCmd::Place(..) | OrderCmd::Stage(..)))
        )
    })
}

/// A pane's menu.
pub fn items(m: &PaneMenu) -> Vec<MenuItem> {
    let mut v = Vec::new();
    if let Some(c) = &m.chart {
        if let Some(o) = &c.orders {
            v.extend(order_items(o));
        }
        v.push(row("Studies…", Command::Studies));
        v.extend(symbol(m));
        v.push(timeframe(c));
        v.push(chart_show(c));
        v.push(chart_trades(c));
        v.push(MenuItem::sep());
        v.push(toggle(
            "Order strip",
            Command::ToggleOrderStrip,
            c.order_strip,
        ));
        v.push(toggle("Magnet crosshair", Command::ToggleMagnet, c.magnet));
        v.push(MenuItem::sep());
        v.push(drawings(c));
        v.push(MenuItem::sep());
    } else {
        v.extend(symbol(m));
    }
    if let Some(d) = &m.dom {
        let mut show = vec![
            toggle("Price trail", Command::DomTrail, d.trail),
            MenuItem::header("Trail half-life"),
        ];
        let half = |ms: u32| {
            let label = format!("{:.1} s", f64::from(ms) / 1000.0);
            pick(&label, Command::DomTrailFor(ms), ms == d.half_life_ms)
        };
        let presets = lines_core::trail::HALF_LIFE_PRESETS_MS;
        show.extend(presets.map(half));
        // A saved one that is no preset: shown, checked.
        if !presets.contains(&d.half_life_ms) {
            show.push(half(d.half_life_ms));
        }
        v.push(MenuItem::submenu("Show", "", show));
        v.extend(columns(m));
        // Which trades the Volume column counts; the current choice is the hint.
        v.push(MenuItem::submenu(
            "Volume",
            &capitalized(d.volume.words()),
            lines_core::VapWindow::ALL
                .iter()
                .map(|&w| {
                    pick(
                        &capitalized(w.words()),
                        Command::DomVolume(w),
                        w == d.volume,
                    )
                })
                .collect(),
        ));
        v.push(MenuItem::submenu(
            "P&L",
            &capitalized(m.pnl.label()),
            PnlDisplay::ALL
                .iter()
                .map(|&p| pick(&capitalized(p.label()), Command::SetPnl(p), p == m.pnl))
                .collect(),
        ));
        v.push(MenuItem::sep());
    }
    if let Some(j) = &m.journal {
        let mut show: Vec<MenuItem> = JournalGroup::ALL
            .iter()
            .map(|&g| pick(g.label(), Command::JournalGroup(g), g == j.group))
            .collect();
        show.push(MenuItem::sep());
        show.push(toggle("All dates", Command::JournalAllDates, j.all_dates));
        v.push(MenuItem::submenu("Show", j.group.label(), show));
        v.push(MenuItem::submenu(
            "Accounts",
            &j.filter,
            j.filters
                .iter()
                .map(|(label, key, on)| {
                    pick(
                        label,
                        Command::JournalFilter(crate::commands::JournalFilterCmd::Pick(*key)),
                        *on,
                    )
                })
                .collect(),
        ));
        let mut wi = vec![toggle("What-if", Command::JournalWhatIf(None), j.what_if)];
        wi.push(MenuItem::sep());
        wi.extend(
            crate::journal_view::WhatIfPreset::ALL
                .into_iter()
                .zip(j.presets)
                .map(|(p, on)| toggle(p.label(), Command::JournalWhatIf(Some(p)), j.what_if && on)),
        );
        v.push(MenuItem::submenu(
            "What-if",
            if j.what_if { "On" } else { "Off" },
            wi,
        ));
        v.push(row("Tags…", Command::JournalEdit));
        v.push(row("Open the trade's snapshot", Command::JournalOpenChart));
        v.push(MenuItem::of(Command::ExportJournal, false));
        v.extend(columns(m));
        v.push(MenuItem::sep());
    }
    if let Some(p) = &m.positions {
        v.push(positions_show(p));
        v.push(MenuItem::sep());
    }
    if matches!(
        m.kind,
        PaneKind::Tape | PaneKind::Calendar | PaneKind::Chain
    ) {
        v.extend(columns(m));
        if !v.is_empty() {
            v.push(MenuItem::sep());
        }
    }
    v.push(pane(m));
    v.push(link(m.link));
    v.push(MenuItem::sep());
    v.push(settings_row(m.kind));
    v.push(row("All commands…", Command::Palette));
    v
}

/// "Symbol…": the contract shown, and the picker that changes it.
fn symbol(m: &PaneMenu) -> Option<MenuItem> {
    let now = m.symbol.as_deref()?;
    Some(row("Symbol…", Command::ChangeSymbol).value(now))
}

/// Columns ›, the header row's own menu ([`column_rows`]).
fn columns(m: &PaneMenu) -> Option<MenuItem> {
    let cols = m.columns.as_deref()?;
    Some(MenuItem::submenu("Columns", "", column_rows(cols)))
}

/// A switch per column that can be hidden (one that can't isn't listed), then fit and reset.
pub fn column_rows(cols: &[(String, Column, bool)]) -> Vec<MenuItem> {
    let mut v: Vec<MenuItem> = cols
        .iter()
        .map(|(name, c, on)| toggle(name, Command::Columns(ColumnCmd::Toggle(*c)), *on))
        .collect();
    v.push(MenuItem::sep());
    v.push(MenuItem::of(Command::Columns(ColumnCmd::AutoFitAll), false));
    v.push(MenuItem::of(Command::Columns(ColumnCmd::Reset), false));
    v
}

/// A positions pane's Show ›: positions or working orders, a check on the one shown.
pub fn positions_show(p: &PositionsMenu) -> MenuItem {
    MenuItem::submenu(
        "Show",
        p.list.label(),
        PositionsList::ALL
            .iter()
            .map(|&l| {
                let label = match l {
                    PositionsList::Orders => format!("{} ({})", l.label(), p.orders),
                    PositionsList::Positions => l.label().to_owned(),
                };
                pick(&label, Command::PositionsShow(l), l == p.list)
            })
            .collect(),
    )
}

/// The Settings section a pane's "Settings…" opens at: its own kind's settings.
pub fn settings_section(kind: PaneKind) -> crate::settings_schema::Section {
    use crate::settings_schema::Section;
    match kind {
        PaneKind::Chart => Section::Charts,
        PaneKind::Dom | PaneKind::Tape => Section::Dom,
        PaneKind::Positions => Section::Accounts,
        // Where its refresh is set up (the FRED key).
        PaneKind::Calendar => Section::Connections,
        PaneKind::Journal | PaneKind::Strategies | PaneKind::Chain => Section::OrderEntry,
    }
}

/// "Settings…" with Settings' key, opening at `kind`'s section (every pane menu, second to last).
pub fn settings_row(kind: PaneKind) -> MenuItem {
    row("Settings…", Command::SettingsAt(settings_section(kind)))
}

/// A tab's state, as its menu shows it.
#[derive(Clone, Debug)]
pub struct TabMenu {
    pub tabs: usize,
    /// The tab the menu is for is pinned.
    pub pinned: bool,
    /// Other tabs Close others would close (not pinned).
    pub closable_others: usize,
    pub closed_tabs: bool,
    pub crosshair_sync: bool,
    pub crosshair_sync_price: bool,
    pub perf_stats: bool,
    pub latency_hud: bool,
}

/// A tab's menu: tab, layout and workspace actions; Close tab last.
pub fn tab_items(m: &TabMenu) -> Vec<MenuItem> {
    let mut v = vec![
        MenuItem::of(Command::RenameTab, false),
        toggle("Pin tab", Command::TogglePinTab, m.pinned),
        MenuItem::sep(),
        MenuItem::of(Command::NewTab, false),
    ];
    if m.closed_tabs {
        v.push(MenuItem::of(Command::ReopenTab, false));
    }
    if m.tabs > 1 {
        v.push(MenuItem::of(Command::TabToNewWindow, false));
    }
    v.push(MenuItem::sep());
    v.push(MenuItem::submenu(
        "Layout",
        "",
        crate::layout::Preset::ALL
            .iter()
            .map(|&p| MenuItem::of(Command::Preset(p), false))
            .collect(),
    ));
    v.push(MenuItem::submenu(
        "Show",
        "",
        vec![
            toggle(
                "Crosshair sync",
                Command::ToggleCrosshairSync,
                m.crosshair_sync,
            ),
            toggle(
                "Crosshair price sync",
                Command::ToggleCrosshairSyncPrice,
                m.crosshair_sync_price,
            ),
            MenuItem::sep(),
            toggle("Performance stats", Command::TogglePerfStats, m.perf_stats),
            toggle("Latency HUD", Command::ToggleLatencyHud, m.latency_hud),
        ],
    ));
    v.push(MenuItem::submenu(
        "Workspace",
        "",
        vec![
            MenuItem::of(Command::Save, false),
            MenuItem::of(Command::SaveAs, false),
            MenuItem::of(Command::Open, false),
            MenuItem::of(Command::OpenRecording, false),
            MenuItem::sep(),
            MenuItem::of(Command::ExportDiagnostics, false),
        ],
    ));
    v.push(MenuItem::sep());
    v.push(row("Settings…", Command::Settings));
    v.push(row("All commands…", Command::Palette));
    v.push(MenuItem::sep());
    if m.closable_others > 0 {
        v.push(MenuItem::of(Command::CloseOtherTabs, false).destructive());
    }
    v.push(MenuItem::of(Command::CloseTab, false).destructive());
    v
}

fn timeframe(c: &ChartMenu) -> MenuItem {
    let tf = c.timeframe;
    let mut sub: Vec<MenuItem> = QUICK_TIMEFRAMES
        .iter()
        .map(|&t| pick(&t.to_string(), Command::Timeframe(t), t == tf))
        .collect();
    if !QUICK_TIMEFRAMES.contains(&tf) {
        sub.push(pick(&tf.to_string(), Command::Timeframe(tf), true));
    }
    sub.push(MenuItem::sep());
    sub.push(row("All timeframes…", Command::TimeframeMenu));
    if c.on_ticks {
        sub.push(toggle(
            "Run across sessions",
            Command::TickBarsContinuous,
            c.tick_continuous,
        ));
    }
    MenuItem::submenu("Timeframe", &tf.to_string(), sub)
}

fn chart_show(c: &ChartMenu) -> MenuItem {
    let mut sub = Vec::new();
    if let Some((on, labels, place)) = c.levels {
        sub.push(toggle("Levels", Command::ToggleLevels, on));
        sub.push(toggle("Level labels", Command::ToggleLevelLabels, labels));
        // Where they go (submenus are one level deep, so these are rows here).
        sub.push(MenuItem::header("Labels at"));
        for p in crate::levels_layer::LabelPlace::ALL {
            sub.push(pick(p.label(), Command::LevelLabelPlace(p), place == p));
        }
        // Opens the studies menu, which lists each level source's types, switches and styles.
        sub.push(row("Level types…", Command::Studies));
    }
    sub.push(toggle("Studies", Command::ToggleStudies, c.studies_shown));
    // With a Volume: on the chart (on) or in its pane (off).
    if let Some(overlay) = c.volume {
        sub.push(toggle(
            "Volume on the chart",
            Command::VolumeOverlay(!overlay),
            overlay,
        ));
    }
    sub.push(toggle(
        "Study labels",
        Command::ToggleStudyLabels,
        c.study_labels_shown,
    ));
    // Its own studies, not its symbol's (decision 0039).
    sub.push(toggle(
        "Separate studies",
        Command::SeparateStudies,
        c.separate_studies,
    ));
    sub.push(toggle(
        "Strategy markers",
        Command::Strategy(StrategyCmd::ToggleMarks),
        c.strategy_marks_shown,
    ));
    sub.push(MenuItem::sep());
    sub.push(toggle("Clean chart", Command::CleanChart, c.clean));
    MenuItem::submenu("Show", "", sub)
}

/// Trade history on the chart (`trade_marks`): its switches, then whose trades and which
/// period (submenus are one level deep, so they are rows here). Its value: the period, or off.
fn chart_trades(c: &ChartMenu) -> MenuItem {
    let t = c.trades;
    let mut sub = vec![
        toggle("Show trades", Command::ToggleTrades, !t.hidden),
        toggle("Entry–exit lines", Command::ToggleTradeLines, !t.no_lines),
        toggle("Labels", Command::ToggleTradeLabels, !t.no_labels),
        row("Hide on all charts", Command::TradesOnAllCharts(false)),
        row("Show on all charts", Command::TradesOnAllCharts(true)),
        MenuItem::header("Account"),
        pick(
            "This pane's account",
            Command::TradeAccounts(false),
            !t.all_accounts,
        ),
        pick("All accounts", Command::TradeAccounts(true), t.all_accounts),
        MenuItem::header("Period"),
    ];
    for p in crate::trade_marks::Period::ALL {
        sub.push(pick(p.label(), Command::TradePeriod(p), t.period == p));
    }
    let value = if t.hidden { "Off" } else { t.period.label() };
    MenuItem::submenu("Trades", value, sub)
}

fn drawings(c: &ChartMenu) -> MenuItem {
    let mut sub = Vec::new();
    if c.drawing_selected {
        sub.push(row("Drawing style…", Command::Draw(DrawCmd::Style)));
        sub.push(MenuItem::sep());
    }
    // The everyday tools; the rest are on the toolbar and their keys.
    for (name, tool) in DRAW_TOOLS {
        sub.push(row(name, Command::Draw(DrawCmd::Tool(tool))));
    }
    sub.push(MenuItem::sep());
    sub.push(toggle(
        "Drawing toolbar",
        Command::ToggleDrawingTools,
        c.drawing_tools,
    ));
    sub.push(toggle(
        "Show drawings",
        Command::Draw(DrawCmd::ToggleVisible),
        c.drawings_shown,
    ));
    sub.push(MenuItem::sep());
    // Asks first (`DrawCmd::DeleteAll`); undo brings them back.
    sub.push(
        row(
            &format!("Delete all drawings for {}…", c.symbol),
            Command::Draw(DrawCmd::DeleteAll),
        )
        .destructive(),
    );
    MenuItem::submenu(
        "Drawings",
        if c.drawings_shown { "" } else { "Hidden" },
        sub,
    )
}

fn pane(m: &PaneMenu) -> MenuItem {
    let mut sub = vec![
        MenuItem::of(Command::Split(crate::layout::Axis::Row), false),
        MenuItem::of(Command::Split(crate::layout::Axis::Column), false),
        row("Pop out", Command::PopOut),
        MenuItem::sep(),
        // What the pane is (pick one); the top-level Show › is what a chart draws.
        MenuItem::header("Show as"),
    ];
    for k in [
        PaneKind::Chart,
        PaneKind::Dom,
        PaneKind::Tape,
        PaneKind::Positions,
        PaneKind::Calendar,
    ] {
        sub.push(pick(k.label(), Command::SetKind(k), k == m.kind));
    }
    sub.push(MenuItem::sep());
    if let Some(c) = &m.chart {
        sub.push(toggle("Chart only", Command::ChartOnly, c.chart_only));
    }
    if m.kind != PaneKind::Dom
        && let Some(on) = m.linked_dom
    {
        sub.push(toggle("Linked DOM", Command::Toggle(PaneKind::Dom), on));
    }
    if m.kind != PaneKind::Tape
        && let Some(on) = m.linked_tape
    {
        sub.push(toggle(
            "Linked time & sales",
            Command::Toggle(PaneKind::Tape),
            on,
        ));
    }
    if m.hidden_panes {
        sub.push(MenuItem::of(Command::ShowHidden, false));
    }
    if m.detached_panes {
        sub.push(MenuItem::of(Command::Reattach, false));
    }
    sub.push(MenuItem::sep());
    // Recording is app-wide (every live feed), reached from any pane: a switch, its command
    // the way out when on.
    if let Some(on) = m.recording {
        let cmd = if on {
            Command::StopRecording
        } else {
            Command::StartRecording
        };
        sub.push(toggle("Recording", cmd, on));
        sub.push(MenuItem::sep());
    }
    sub.push(MenuItem::of(Command::NewTab, false));
    if m.closed_tabs {
        sub.push(MenuItem::of(Command::ReopenTab, false));
    }
    sub.push(MenuItem::sep());
    // Hiding is for a DOM or time & sales (a chart is what they hide around).
    if m.chart.is_none() {
        sub.push(MenuItem::of(Command::HidePane, false));
        sub.push(MenuItem::sep());
    }
    sub.push(MenuItem::of(Command::ClosePane, false).destructive());
    MenuItem::submenu("Pane", m.kind.label(), sub)
}

fn link(l: LinkGroup) -> MenuItem {
    let mut sub = Vec::with_capacity(5);
    for g in [None, Some(0), Some(1), Some(2), Some(3)] {
        let label = match g {
            None => "Unlinked".to_owned(),
            Some(_) => format!("Group {}", link_letter(g)),
        };
        let mut r = pick(&label, Command::SetLink(g), g == l);
        if g.is_none() {
            r.hint = crate::commands::hint(Command::CycleLink);
            r.key = Some(Command::CycleLink);
        }
        sub.push(r);
    }
    let value = if l.is_none() {
        "None".to_owned()
    } else {
        link_letter(l).to_string()
    };
    MenuItem::submenu("Link", &value, sub)
}

pub fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart() -> ChartMenu {
        ChartMenu {
            separate_studies: false,
            trades: Default::default(),
            timeframe: Timeframe::Minutes(5),
            on_ticks: false,
            tick_continuous: false,
            levels: Some((true, true, crate::levels_layer::LabelPlace::Axis)),
            studies_shown: true,
            volume: None,
            study_labels_shown: false,
            strategy_marks_shown: true,
            clean: false,
            order_strip: false,
            magnet: true,
            drawings_shown: true,
            drawing_tools: false,
            drawing_selected: true,
            symbol: "ES".into(),
            orders: None,
            chart_only: false,
        }
    }

    /// The DOM's Show › lists every trail half-life, the one in force checked (one that is no
    /// preset too).
    #[test]
    fn the_dom_menu_picks_a_trail_half_life() {
        let mut m = pane_of(PaneKind::Dom);
        let show = |m: &PaneMenu| {
            let mut v = items(m);
            v.swap_remove(1).sub
        };
        let rows = show(&m);
        assert_eq!(
            labels(&rows),
            [
                "Price trail",
                "Trail half-life",
                "0.5 s",
                "1.0 s",
                "1.5 s",
                "3.0 s",
                "5.0 s"
            ]
        );
        let on: Vec<_> = rows.iter().filter(|r| r.checked && !r.toggle).collect();
        assert_eq!(on.len(), 1);
        assert_eq!(on[0].cmd, Some(Command::DomTrailFor(1500)));
        m.dom.as_mut().unwrap().half_life_ms = 2000;
        let rows = show(&m);
        let last = rows.last().unwrap();
        assert!(last.checked && last.label == "2.0 s");
    }

    /// Columns ›: a switch for each column that can be hidden, in the DOM's, time & sales',
    /// journal's and calendar's menus.
    #[test]
    fn tables_have_a_columns_submenu_of_switches() {
        for kind in KINDS {
            let v = items(&pane_of(kind));
            let has = matches!(
                kind,
                PaneKind::Dom | PaneKind::Tape | PaneKind::Journal | PaneKind::Calendar
            );
            let cols = v.iter().find(|i| i.label == "Columns");
            assert_eq!(cols.is_some(), has, "{kind:?}");
            if let Some(c) = cols {
                assert!(c.sub[0].toggle && c.sub[0].checked, "{kind:?}");
                assert_eq!(c.sub.last().unwrap().label, "Reset columns");
            }
        }
    }

    /// Every market pane's menu names its symbol and opens the picker.
    #[test]
    fn market_panes_change_their_symbol_from_the_menu() {
        for kind in KINDS {
            let v = items(&pane_of(kind));
            let has = matches!(
                kind,
                PaneKind::Chart | PaneKind::Dom | PaneKind::Tape | PaneKind::Chain
            );
            let s = v.iter().find(|i| i.label == "Symbol…");
            assert_eq!(s.is_some(), has, "{kind:?}");
            if let Some(s) = s {
                assert_eq!(s.value, "ESZ26");
                assert_eq!(s.key, Some(Command::ChangeSymbol), "its key shows too");
            }
        }
    }

    /// The DOM's Volume submenu names the current window and checks it; every choice is a
    /// palette command too.
    #[test]
    fn the_volume_menu_shows_its_window() {
        let rows = items(&pane_of(PaneKind::Dom));
        let vol = rows
            .iter()
            .flat_map(|r| std::iter::once(r).chain(r.sub.iter()))
            .find(|r| r.label == "Volume")
            .expect("volume submenu");
        assert_eq!(vol.hint, "Last 15 min");
        let picks: Vec<_> = vol.sub.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            picks,
            [
                "This session",
                "Last 5 min",
                "Last 15 min",
                "Last 30 min",
                "Last 60 min",
                "Since data start"
            ]
        );
    }

    fn pane_of(kind: PaneKind) -> PaneMenu {
        let market = matches!(
            kind,
            PaneKind::Chart | PaneKind::Dom | PaneKind::Tape | PaneKind::Chain
        );
        let column = match kind {
            PaneKind::Dom => Some(Column::Dom(crate::pane_columns::DomCol::ALL[0])),
            PaneKind::Tape => Some(Column::Tape(crate::pane_columns::TapeCol::ALL[0])),
            PaneKind::Journal => Some(Column::Journal(crate::pane_columns::JournalCol::ALL[0])),
            PaneKind::Calendar => Some(Column::Calendar(crate::pane_columns::CalCol::ALL[0])),
            _ => None,
        };
        PaneMenu {
            kind,
            symbol: market.then(|| "ESZ26".to_owned()),
            columns: column.map(|c| vec![(c.label(), c, true)]),
            link: Some(0),
            chart: (kind == PaneKind::Chart).then(chart),
            dom: (kind == PaneKind::Dom).then_some(DomMenu {
                trail: true,
                half_life_ms: 1500,
                volume: lines_core::VapWindow::Minutes(15),
            }),
            journal: (kind == PaneKind::Journal).then_some(JournalMenu {
                group: JournalGroup::Trades,
                all_dates: false,
                filter: "All accounts".into(),
                filters: vec![
                    ("All accounts".into(), 0, true),
                    ("Group · Evals".into(), 7, false),
                    ("SIM · Sim1".into(), 9, false),
                ],
                what_if: false,
                presets: [true, true, false, false],
            }),
            positions: (kind == PaneKind::Positions).then_some(PositionsMenu {
                list: PositionsList::Positions,
                orders: 3,
            }),
            pnl: PnlDisplay::Both,
            linked_dom: Some(true),
            linked_tape: Some(false),
            hidden_panes: true,
            detached_panes: true,
            closed_tabs: true,
            recording: Some(false),
        }
    }

    /// Pane › Recording: a switch (checked while recording) whose command starts or stops it;
    /// no row when nothing live can be recorded.
    #[test]
    fn the_pane_menu_starts_and_stops_recording() {
        let sub = |m: &PaneMenu| pane(m).sub;
        let find = |items: Vec<MenuItem>| items.into_iter().find(|i| i.label == "Recording");
        let off = find(sub(&pane_of(PaneKind::Chart))).expect("a Recording row");
        assert_eq!(
            (off.cmd, off.checked),
            (Some(Command::StartRecording), false)
        );
        let mut m = pane_of(PaneKind::Dom);
        m.recording = Some(true);
        let on = find(sub(&m)).expect("a Recording row");
        assert_eq!((on.cmd, on.checked), (Some(Command::StopRecording), true));
        m.recording = None;
        assert!(find(sub(&m)).is_none(), "nothing live: no row");
    }

    const KINDS: [PaneKind; 8] = [
        PaneKind::Chart,
        PaneKind::Dom,
        PaneKind::Tape,
        PaneKind::Journal,
        PaneKind::Strategies,
        PaneKind::Chain,
        PaneKind::Positions,
        PaneKind::Calendar,
    ];

    fn labels(items: &[MenuItem]) -> Vec<&str> {
        items
            .iter()
            .map(|i| if i.is_sep() { "---" } else { i.label.as_str() })
            .collect()
    }

    /// The order section comes first, above a separator, then the approved chart menu as it
    /// was; a dim note stands alone (no order rows when trading is off or there's no price).
    #[test]
    fn the_order_section_tops_the_chart_menu() {
        use crate::chart_trade::{MenuOrder, NO_PRICE_ROW, TRADING_OFF_ROW};
        use lines_core::Price;
        use lines_trading::Side;
        let buy = MenuOrder {
            side: Side::Buy,
            stop: false,
            price: Price(601_000),
        };
        let sell = MenuOrder {
            side: Side::Sell,
            stop: true,
            price: Price(601_000),
        };
        let k = crate::chart_trade::Offer {
            contract: lines_core::ContractKey::monthly(
                lines_feed::catalog::ES,
                2026,
                lines_core::Month::new(12).unwrap(),
            ),
            qty: lines_core::Qty(2),
            bracket: None,
            account: 0,
        };
        let mut m = pane_of(PaneKind::Chart);
        let base = items(&m);
        let plain = labels(&base);
        m.chart.as_mut().unwrap().orders = Some(ChartOrders::Rows {
            header: "At 6010.00 · 2 contracts".into(),
            rows: vec![
                (
                    "▲ Buy limit 2 @ 6010.00".into(),
                    buy,
                    Some("▲ Buy limit 2 @ 6010.00 with bracket".into()),
                ),
                ("▼ Sell stop 2 @ 6010.00".into(), sell, None),
            ],
            offer: k,
        });
        let v = items(&m);
        assert!(places_orders(&v), "it opens with nothing highlighted");
        assert!(!places_orders(&items(&pane_of(PaneKind::Chart))));
        assert!(v[0].title && v[0].cmd.is_none());
        // Each order sends at once; one that may carry a bracket also stages, right below.
        assert_eq!(v[1].cmd, Some(Command::Order(OrderCmd::Place(buy, k))));
        assert_eq!(v[2].cmd, Some(Command::Order(OrderCmd::Stage(buy, k))));
        assert_eq!(v[2].label, "▲ Buy limit 2 @ 6010.00 with bracket");
        assert_eq!(v[3].cmd, Some(Command::Order(OrderCmd::Place(sell, k))));
        assert!(v[4].is_sep());
        assert_eq!(labels(&v[5..]), plain, "the rest unchanged");
        for note in [TRADING_OFF_ROW, NO_PRICE_ROW] {
            m.chart.as_mut().unwrap().orders = Some(ChartOrders::Note(note.into()));
            let v = items(&m);
            assert!(v[0].title && !v[0].selectable(), "{note}: a state label");
            assert!(v[1].is_sep());
            assert!(
                v.iter()
                    .all(|i| !matches!(i.cmd, Some(Command::Order(OrderCmd::Place(..))))),
                "{note}: no order rows"
            );
        }
    }

    #[test]
    fn the_chart_menu_is_the_approved_one() {
        let v = items(&pane_of(PaneKind::Chart));
        assert_eq!(
            labels(&v),
            [
                "Studies…",
                "Symbol…",
                "Timeframe",
                "Show",
                "Trades",
                "---",
                "Order strip",
                "Magnet crosshair",
                "---",
                "Drawings",
                "---",
                "Pane",
                "Link",
                "---",
                "Settings…",
                "All commands…"
            ]
        );
        assert_eq!(v[2].hint, "5m", "a submenu shows its value");
        assert_eq!(v[12].hint, "A");
        assert_eq!(v[11].hint, "Chart");
        assert_eq!(v[4].hint, "Today", "trades show their period");
        assert_eq!(
            labels(&v[9].sub),
            [
                "Drawing style…",
                "---",
                "Trend line",
                "Horizontal line",
                "Vertical line",
                "Rectangle",
                "Text",
                "Measure",
                "---",
                "Drawing toolbar",
                "Show drawings",
                "---",
                "Delete all drawings for ES…"
            ]
        );
        assert_eq!(
            labels(&v[4].sub),
            [
                "Show trades",
                "Entry–exit lines",
                "Labels",
                "Hide on all charts",
                "Show on all charts",
                "Account",
                "This pane's account",
                "All accounts",
                "Period",
                "Today",
                "This week",
                "All dates"
            ]
        );
        let show = &v[3].sub;
        assert_eq!(
            labels(show),
            [
                "Levels",
                "Level labels",
                "Labels at",
                "Axis",
                "Column",
                "Chart",
                "Level types…",
                "Studies",
                "Study labels",
                "Separate studies",
                "Strategy markers",
                "---",
                "Clean chart"
            ]
        );
        assert_eq!(
            labels(&v[11].sub),
            [
                "Split right",
                "Split down",
                "Pop out",
                "---",
                "Show as",
                "Chart",
                "DOM",
                "Time & sales",
                "Positions",
                "Calendar",
                "---",
                "Chart only",
                "Linked DOM",
                "Linked time & sales",
                "Show hidden panes",
                "Re-attach detached panes",
                "---",
                "Recording",
                "---",
                "New tab",
                "Reopen closed tab or pane",
                "---",
                "Close pane"
            ]
        );
    }

    #[test]
    fn every_menu_keeps_the_rules() {
        for kind in KINDS {
            let v = items(&pane_of(kind));
            let top = v.iter().filter(|i| !i.is_sep()).count();
            assert!(top <= 12, "{kind:?}: {top} top-level rows");
            assert_eq!(v.last().map(|i| i.label.as_str()), Some("All commands…"));
            // Settings… second to last, at this pane's own section, with Settings' key.
            let s = &v[v.len() - 2];
            assert_eq!(s.label, "Settings…", "{kind:?}");
            assert_eq!(s.cmd, Some(Command::SettingsAt(settings_section(kind))));
            assert_eq!(s.hint, crate::commands::hint(Command::Settings));
            assert!(!s.hint.is_empty());
            for i in &v {
                assert!(i.sub.iter().all(|s| s.sub.is_empty()), "one level deep");
                // Destructive rows come last in their list.
                if let Some(at) = i.sub.iter().position(|s| s.destructive) {
                    assert!(
                        i.sub[at..].iter().all(|s| s.destructive || s.is_sep()),
                        "{kind:?}: {} has a row after its destructive one",
                        i.label
                    );
                }
                // No "Hide X / Show X" labels that flip: a checkmark instead.
                for s in std::iter::once(i).chain(&i.sub) {
                    assert!(!s.label.contains("Hide/show"), "{}", s.label);
                    assert!(!s.label.starts_with("Hide strategy"), "{}", s.label);
                }
            }
        }
    }

    #[test]
    fn there_is_never_a_row_per_level_type() {
        let v = items(&pane_of(PaneKind::Chart));
        let all: Vec<&MenuItem> = v.iter().chain(v.iter().flat_map(|i| &i.sub)).collect();
        // One row opens the panel that lists them.
        assert_eq!(
            all.iter().filter(|i| i.label.starts_with("Level")).count(),
            3,
            "Levels, Level labels, Level types…"
        );
    }

    /// Every pane kind's "Settings…" opens at a section that has settings (never an empty page).
    #[test]
    fn every_pane_opens_settings_at_a_section_with_settings() {
        for kind in KINDS {
            let at = settings_section(kind);
            assert!(
                crate::settings_schema::all()
                    .iter()
                    .any(|s| s.section == at),
                "{kind:?}: {at:?} has no settings"
            );
        }
    }

    /// Every pane menu command is also in the palette (or opens it, or the menu itself): a
    /// menu is never the only way to an action.
    #[test]
    fn every_menu_action_is_in_the_palette() {
        let palette = crate::commands::palette();
        for kind in KINDS {
            for i in items(&pane_of(kind)) {
                for s in std::iter::once(&i).chain(&i.sub) {
                    if let Some(cmd) = s.cmd
                        && cmd != Command::Palette
                    {
                        // Settings at a section is the palette's Settings… (same window).
                        let cmd = match cmd {
                            Command::SettingsAt(_) => Command::Settings,
                            // One account or group from the list: the palette reaches each by
                            // showing the next (and every account by its own row).
                            Command::JournalFilter(crate::commands::JournalFilterCmd::Pick(0)) => {
                                Command::JournalFilter(crate::commands::JournalFilterCmd::All)
                            }
                            Command::JournalFilter(crate::commands::JournalFilterCmd::Pick(_)) => {
                                Command::JournalFilter(crate::commands::JournalFilterCmd::Next)
                            }
                            c => c,
                        };
                        assert!(
                            palette.contains(&cmd),
                            "{kind:?}: {cmd:?} not in the palette"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_measure_gets_its_own_menu() {
        use crate::chart_draw::{MeasurePart, MeasureShow};
        use crate::pnl::PnlDisplay;
        let mut show = MeasureShow::default();
        show.toggle(MeasurePart::Time);
        let v = object_items(&MenuObject::Measure {
            show,
            pnl: PnlDisplay::Both,
        });
        assert!(v[0].header && v[0].label == "Measure");
        assert_eq!(
            labels(&v),
            [
                "Measure",
                "---",
                "Ticks",
                "Points",
                "P&L / contract",
                "Bars",
                "Time",
                "---",
                "Remove measure"
            ]
        );
        assert!(v[2].checked && !v[6].checked, "Time off, the rest on");
        assert!(v.last().unwrap().destructive);
        // P&L display off: the rows it hides say so.
        let off = object_items(&MenuObject::Measure {
            show,
            pnl: PnlDisplay::Off,
        });
        assert_eq!(labels(&off)[2], "Ticks (P&L display: off)");
        assert_eq!(labels(&off)[4], "P&L / contract (P&L display: off)");
        assert_eq!(labels(&off)[3], "Points");
        // Ticks only: P&L is the hidden one, and the row names the mode.
        let ticks = object_items(&MenuObject::Measure {
            show,
            pnl: PnlDisplay::Ticks,
        });
        assert_eq!(labels(&ticks)[2], "Ticks");
        assert_eq!(labels(&ticks)[4], "P&L / contract (P&L display: ticks)");
        let money = object_items(&MenuObject::Measure {
            show,
            pnl: PnlDisplay::Currency,
        });
        assert_eq!(labels(&money)[2], "Ticks (P&L display: currency)");
        assert_eq!(labels(&money)[4], "P&L / contract");
    }

    #[test]
    fn a_listed_orders_menu_cancels_it_or_says_why_not() {
        let v = object_items(&MenuObject::ListedOrder {
            id: 9,
            title: "Limit Buy 2 @ 6010.00".into(),
            off: None,
        });
        assert_eq!(labels(&v), ["Limit Buy 2 @ 6010.00", "---", "Cancel order"]);
        assert!(v[0].header && !v[0].selectable());
        let last = v.last().unwrap();
        assert!(last.destructive);
        assert_eq!(last.cmd, Some(Command::Order(OrderCmd::Cancel(9))));
        let off = object_items(&MenuObject::ListedOrder {
            id: 9,
            title: "Stop Sell 1 @ 6000.00".into(),
            off: Some("unresolved".into()),
        });
        assert!(off.iter().all(|i| i.cmd.is_none()), "nothing to run");
        assert_eq!(labels(&off)[2], "Can't cancel here: unresolved");
    }

    /// A positions pane's Show › lists both lists, a check on the one shown, the orders'
    /// count beside theirs; every row is a palette command.
    #[test]
    fn a_positions_pane_shows_positions_or_orders() {
        let v = items(&pane_of(PaneKind::Positions));
        let show = v.iter().find(|i| i.label == "Show").expect("Show ›");
        assert_eq!(show.hint, "Positions");
        assert_eq!(labels(&show.sub), ["Positions", "Working orders (3)"]);
        assert!(show.sub[0].checked && !show.sub[1].checked);
        assert_eq!(
            show.sub[1].cmd,
            Some(Command::PositionsShow(PositionsList::Orders))
        );
        let palette = crate::commands::palette();
        for r in &show.sub {
            assert!(palette.contains(&r.cmd.unwrap()), "{}", r.label);
        }
        assert!(
            !items(&pane_of(PaneKind::Chart)).iter().any(|i| i
                .sub
                .iter()
                .any(|s| matches!(s.cmd, Some(Command::PositionsShow(_))))),
            "a chart's menu has none"
        );
    }

    #[test]
    fn an_order_and_a_drawing_get_their_own_menus() {
        let o = MenuObject::Order {
            id: 7,
            title: "Stop 2 @ 7562.00".into(),
            stop: true,
        };
        let v = object_items(&o);
        assert!(v[0].header && v[0].label == "Stop 2 @ 7562.00");
        assert_eq!(
            labels(&v),
            [
                "Stop 2 @ 7562.00",
                "---",
                "Move all stops to breakeven",
                "Change size…",
                "---",
                "Cancel order"
            ]
        );
        assert!(v.last().unwrap().destructive);
        assert_eq!(
            v.last().unwrap().cmd,
            Some(Command::Order(OrderCmd::Cancel(7)))
        );
        let target = object_items(&MenuObject::Order {
            id: 8,
            title: "Target 2 @ 7580.00".into(),
            stop: false,
        });
        assert!(
            !labels(&target).contains(&"Move all stops to breakeven"),
            "only a stop"
        );
        let d = object_items(&MenuObject::Drawing {
            title: "Trend line".into(),
            style: true,
        });
        assert_eq!(labels(&d), ["Trend line", "---", "Style…", "---", "Delete"]);
        assert!(d.last().unwrap().destructive);
        // A plugin tool's drawing: no drawing style (its levels are styled by kind).
        let d = object_items(&MenuObject::Drawing {
            title: "Span".into(),
            style: false,
        });
        assert_eq!(labels(&d), ["Span", "---", "Delete"]);
    }

    /// A legend row's menu: hide (or show), settings, add to the tab, the moves it can make
    /// in a submenu, and Remove last with its key; a level source has no Remove.
    #[test]
    fn a_study_rows_menu() {
        use crate::commands::StudyCmd;
        let v = object_items(&MenuObject::Study {
            title: "VWAP ETH".into(),
            hidden: false,
            removable: true,
            up: false,
            down: true,
        });
        assert_eq!(
            labels(&v),
            [
                "VWAP ETH",
                "---",
                "Visible",
                "Settings…",
                "Add to every chart in this tab",
                "Move up / down",
                "---",
                "Remove"
            ]
        );
        let moves = &v[5].sub;
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].cmd, Some(Command::Study(StudyCmd::Move(false))));
        let remove = v.last().unwrap();
        assert!(remove.destructive && remove.hint == "Del" && remove.hint_cap);
        assert!(v[2].toggle && v[2].checked, "shown: the switch is on");
        let levels = object_items(&MenuObject::Study {
            title: "RS Levels".into(),
            hidden: true,
            removable: false,
            up: false,
            down: false,
        });
        assert!(levels[2].toggle && !levels[2].checked, "hidden: off");
        assert_eq!(
            labels(&levels),
            [
                "RS Levels",
                "---",
                "Visible",
                "Settings…",
                "Add to every chart in this tab"
            ]
        );
    }

    #[test]
    fn switches_show_a_box_and_sets_a_check() {
        let v = items(&pane_of(PaneKind::Chart));
        let strip = v.iter().find(|i| i.label == "Order strip").unwrap();
        assert!(strip.toggle && !strip.checked, "off, and shown as a switch");
        let pane = v.iter().find(|i| i.label == "Pane").unwrap();
        let chart = pane.sub.iter().find(|i| i.label == "Chart").unwrap();
        assert!(!chart.toggle && chart.checked, "one of a set: a check");
        let link = v.iter().find(|i| i.label == "Link").unwrap();
        assert!(link.sub.iter().all(|i| !i.toggle));
        let show = v.iter().find(|i| i.label == "Show").unwrap();
        // Switches, and where the labels go: one of a set, a check on the one in force.
        let at = |i: &&MenuItem| matches!(i.cmd, Some(Command::LevelLabelPlace(_)));
        assert!(
            show.sub
                .iter()
                .filter(|i| i.cmd.is_some() && !at(i))
                .all(|i| i.toggle || i.label.ends_with('…'))
        );
        let places: Vec<&MenuItem> = show.sub.iter().filter(at).collect();
        assert_eq!(places.len(), 3);
        assert!(places.iter().all(|i| !i.toggle));
        assert_eq!(places.iter().filter(|i| i.checked).count(), 1);
    }

    /// With a Volume, Show has its placement as a switch: on the chart (on) or in a pane;
    /// its command moves it the other way. Without one, no row.
    #[test]
    fn volume_placement_is_a_switch_in_show() {
        let show = |volume| {
            let mut c = chart();
            c.volume = volume;
            let v = items(&PaneMenu {
                chart: Some(c),
                ..pane_of(PaneKind::Chart)
            });
            v.into_iter().find(|i| i.label == "Show").unwrap().sub
        };
        assert!(!show(None).iter().any(|i| i.label.starts_with("Volume")));
        for overlay in [false, true] {
            let sub = show(Some(overlay));
            let row = sub
                .iter()
                .find(|i| i.label == "Volume on the chart")
                .unwrap();
            assert!(row.toggle);
            assert_eq!(row.checked, overlay);
            assert_eq!(row.cmd, Some(Command::VolumeOverlay(!overlay)));
        }
    }

    #[test]
    fn the_tab_menu_keeps_the_rules() {
        let m = TabMenu {
            tabs: 2,
            pinned: false,
            closable_others: 1,
            closed_tabs: true,
            crosshair_sync: true,
            crosshair_sync_price: false,
            perf_stats: false,
            latency_hud: false,
        };
        let v = tab_items(&m);
        assert!(v.iter().filter(|i| !i.is_sep()).count() <= 12);
        let last = v.last().unwrap();
        assert!(last.destructive && last.cmd == Some(Command::CloseTab));
        // Rename and Pin first; Close others, destructive, just before Close tab.
        assert_eq!(v[0].cmd, Some(Command::RenameTab));
        assert!(v[1].toggle && v[1].cmd == Some(Command::TogglePinTab) && !v[1].checked);
        let others = &v[v.len() - 2];
        assert!(others.destructive && others.cmd == Some(Command::CloseOtherTabs));
        // Nothing to close: no Close others; a pinned tab's Pin is checked.
        let v = tab_items(&TabMenu {
            closable_others: 0,
            pinned: true,
            ..m
        });
        assert!(!v.iter().any(|i| i.cmd == Some(Command::CloseOtherTabs)));
        assert!(v[1].checked);
        let palette = crate::commands::palette();
        for i in &v {
            for s in std::iter::once(i).chain(&i.sub) {
                if let Some(cmd) = s.cmd
                    && cmd != Command::Palette
                {
                    assert!(palette.contains(&cmd), "{cmd:?} not in the palette");
                }
            }
        }
    }

    #[test]
    fn breakeven_is_offered_for_the_stops_it_moves() {
        assert!(offers_breakeven(true, true, Some(2)), "a long's sell stop");
        assert!(
            offers_breakeven(true, false, Some(-1)),
            "a short's buy stop"
        );
        assert!(!offers_breakeven(true, true, None), "flat: nothing to move");
        assert!(!offers_breakeven(true, true, Some(0)));
        assert!(
            !offers_breakeven(true, false, Some(2)),
            "a buy stop adds to a long"
        );
        assert!(
            !offers_breakeven(false, true, Some(2)),
            "a limit is no stop"
        );
    }

    #[test]
    fn screenshot_menus_parse() {
        assert!(parse_shot_menu("measure@700,300").unwrap().measure);
        assert_eq!(
            parse_shot_menu("pane:Show@1400,300"),
            Ok(ShotMenu {
                order: false,
                study: None,
                measure: false,
                tab: false,
                sub: Some("Show".into()),
                at: (1400.0, 300.0)
            })
        );
        assert_eq!(
            parse_shot_menu("study:levels:demo@300,90").map(|m| (m.study, m.at)),
            Ok((Some("levels:demo".into()), (300.0, 90.0)))
        );
        assert!(parse_shot_menu("study").is_err());
        assert!(parse_shot_menu("study:vwap").is_err());
        assert_eq!(
            parse_shot_menu("order").map(|m| (m.order, m.at)),
            Ok((true, (200.0, 120.0)))
        );
        assert_eq!(parse_shot_menu("tab").map(|m| m.tab), Ok(true));
        assert!(parse_shot_menu("tabs").is_err());
        assert!(parse_shot_menu("pane@1,").is_err());
        assert!(parse_shot_menu("pane@-1,4").is_err());
    }

    #[test]
    fn a_timeframe_off_the_quick_list_is_listed_and_checked() {
        let mut c = chart();
        c.timeframe = Timeframe::Ticks(500);
        c.on_ticks = true;
        let tf = timeframe(&c);
        assert_eq!(tf.hint, "500t");
        assert!(tf.sub.iter().any(|i| i.checked && i.label == "500t"));
        assert!(
            tf.sub
                .iter()
                .any(|i| i.cmd == Some(Command::TickBarsContinuous))
        );
        assert!(tf.sub.iter().filter(|i| !i.is_sep()).count() <= 13);
    }
}
