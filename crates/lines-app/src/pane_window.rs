//! A detached pane in its own OS window (roadmap 5b).
//!
//! The pane is not moved: it stays in its tab (same link group, settings, feed and event
//! subscriptions), whose layout keeps its leaf with every ratio around it. The tab simply
//! doesn't place it while it is detached; this window renders it instead. So re-attaching is
//! exact (previous size and position), a detached DOM keeps following its chart's link group,
//! and the workspace file records it as a `detached` leaf plus this window's placement.
//!
//! Re-attach: the "re-attach" header control, Ctrl+Shift+O, the context menu, or closing the
//! window (a pane is never lost by closing its window). "Dock beside chart" (Ctrl+Shift+B)
//! moves it next to the chart that last had focus instead.
//!
//! A first-class window for its pane: the same one-row safety footer as main windows
//! (`footer_view`), the pane's own menu (`pane_menu::items`, with Re-attach and Dock beside
//! chart for the tab's layout rows), its column menu, and the chart's keys (drawings, studies,
//! links, the P&L display), run through the main window that owns the pane
//! (`workspace::run_on_pane`) exactly as for a focused pane there.

use anyhow::Result;
use gpui::{
    AnyElement, App, AppContext, Context, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Render, StyleRefinement, Styled,
    Subscription, TitlebarOptions, Window, WindowHandle, WindowOptions, div, point, px,
};

use crate::commands::{self, Command};
use crate::menu::{Menu, MenuItem, MenuKey};
use crate::pane_columns::ColumnMenu;
use crate::theme::Theme;
use crate::workspace::{
    self, PaneHandle, PaneId, Workspace, dock_beside_chart, header_controls, reattach_pane,
};
use crate::wsdoc::{Placement, WindowState};

pub struct PaneWindow {
    pub id: PaneId,
    handle: PaneHandle,
    theme: Theme,
    focus: FocusHandle,
    /// Where this window is, kept current for saving (read without entering the window).
    placement: Option<Placement>,
    /// The size it was opened at (screenshots: a hidden window reports no size).
    opened: (f32, f32),
    menu: Option<Menu>,
    /// A one-second redraw is scheduled (the footer's REC time).
    rec_tick: bool,
    _subs: Vec<Subscription>,
}

/// This pane window's commands: re-attach (also Pop out, which toggles), dock beside chart,
/// and the menu. Everything else belongs to main windows.
fn command(cmd: Command) -> Option<Command> {
    match cmd {
        Command::PopOut | Command::Reattach => Some(Command::Reattach),
        Command::DockBesideChart | Command::Menu | Command::Settings | Command::SettingsAt(_) => {
            Some(cmd)
        }
        // A chart's drawings: every tool key (Alt+H/T/Z/N/L/U, Alt+Shift+H/T), Ctrl+Z / Ctrl+Y,
        // the style editor, the menus' rows.
        Command::Draw(_) => Some(cmd),
        // The pane's column menu (a DOM's, tape's, journal's, calendar's header row).
        Command::Columns(_) => Some(cmd),
        // A chart's or DOM's own commands, run as for a focused pane in a main window
        // (`DELEGATED`): studies (Ctrl+I, Ctrl+Shift+I/L/M), the magnet (Ctrl+Shift+G), links
        // (Ctrl+L), the P&L display (Ctrl+Alt+P), and the pane menu's rows.
        c if DELEGATED(c) => Some(c),
        // Stop all strategies works from every window (decision 0025's kill switch).
        Command::Strategy(
            crate::commands::StrategyCmd::StopAll
            | crate::commands::StrategyCmd::StopAllKeep
            | crate::commands::StrategyCmd::ToggleMarks,
        ) => Some(cmd),
        // Trading keys act on this window's pane, as in main windows.
        Command::Trade(_) => Some(cmd),
        // A popped-out chart's trade history (Alt+E, its menu's switch).
        Command::ToggleTrades
        | Command::ToggleTradeLines
        | Command::ToggleTradeLabels
        | Command::TradeAccounts(_)
        | Command::TradePeriod(_) => Some(cmd),
        // Every open chart's trade history, from any window.
        Command::TradesOnAllCharts(_) => Some(cmd),
        // A popped-out chart's Volume, on the chart or in a pane (its menu's rows).
        Command::VolumeOverlay(_) => Some(cmd),
        // A popped-out chart's drawing toolbar (its menu's switch).
        Command::ToggleDrawingTools => Some(cmd),
        // An order tag's menu (no key reaches here with one).
        Command::Order(_) => Some(cmd),
        // The footer's Undo.
        Command::Undo => Some(cmd),
        // A legend row's menu; adding to every chart of a tab is the main window's.
        Command::Study(s) if s != crate::commands::StudyCmd::AddToTab => Some(cmd),
        // The UI zoom is app-wide: its keys work from every window.
        Command::ZoomIn | Command::ZoomOut | Command::ZoomReset => Some(cmd),
        // The replay is app-wide too (Go to is the main window's prompt).
        Command::Replay(r) if r != crate::commands::ReplayCmd::GoTo => Some(cmd),
        // A popped-out journal's own views (its menu's Show and Accounts lists).
        Command::JournalGroup(_)
        | Command::JournalAllDates
        | Command::JournalFilter(_)
        | Command::JournalWhatIf(_) => Some(cmd),
        // What the journal's menu does with the selected trade, and its export.
        Command::JournalEdit | Command::JournalOpenChart | Command::ExportJournal => Some(cmd),
        // This pane's own symbol picker.
        Command::ChangeSymbol => Some(cmd),
        // A popped-out positions pane's lists (its menu's Show and its tabs).
        Command::PositionsShow(_) => Some(cmd),
        _ => None,
    }
}

/// The commands a popped-out pane runs through the main window that owns it, as that window
/// runs them for its focused pane (`workspace::run_on_pane`).
#[allow(non_snake_case)]
fn DELEGATED(cmd: Command) -> bool {
    matches!(
        cmd,
        Command::Studies
            | Command::ToggleStudies
            | Command::ToggleStudyLabels
            | Command::CleanChart
            | Command::ToggleMagnet
            | Command::ToggleOrderStrip
            | Command::SeparateStudies
            | Command::TickBarsContinuous
            | Command::Timeframe(_)
            | Command::ToggleLevels
            | Command::ToggleLevelLabels
            | Command::LevelLabelPlace(_)
            | Command::ProfileLabel(_)
            | Command::CycleLink
            | Command::SetLink(_)
            | Command::CyclePnl
            | Command::SetPnl(_)
            | Command::DomTrail
            | Command::DomTrailHalfLife
            | Command::DomTrailFor(_)
            | Command::DomVolume(_)
    ) || APP_WIDE(cmd)
}

/// Of [`DELEGATED`], those that act on the app, not on this pane: run by the main window with
/// its tabs as they are (recording, the footer's links and actions).
#[allow(non_snake_case)]
fn APP_WIDE(cmd: Command) -> bool {
    matches!(
        cmd,
        Command::StartRecording
            | Command::StopRecording
            | Command::OpenPositions
            | Command::RestartToUpdate
            | Command::RollBackUpdate
    )
}

/// A section's name (an object's title, or a state said in a row's place, is no section).
fn section(i: &MenuItem) -> bool {
    i.header && !i.title
}

/// `items` without the rows this window can't run (`command`), submenus' rows included (a
/// submenu left with none goes), without separators left at an end or doubled, and without a
/// section's name left with no row under it.
fn runnable(items: Vec<MenuItem>) -> Vec<MenuItem> {
    let mut out: Vec<MenuItem> = Vec::with_capacity(items.len());
    for mut i in items {
        if i.cmd.is_some_and(|c| command(c).is_none()) {
            continue;
        }
        if !i.sub.is_empty() {
            i.sub = runnable(std::mem::take(&mut i.sub));
            if !i.sub.iter().any(|r| r.cmd.is_some()) {
                continue;
            }
        }
        // The section just above ended with no row: its name goes.
        if i.is_sep() || i.header {
            while out.last().is_some_and(section) {
                out.pop();
            }
        }
        if i.is_sep() && out.last().is_none_or(MenuItem::is_sep) {
            continue;
        }
        out.push(i);
    }
    while out.last().is_some_and(|i| i.is_sep() || section(i)) {
        out.pop();
    }
    out
}

/// A popped-out pane's menu from its state (`pane_menu::items`): the pane's own rows, the tab's
/// layout rows (split, show as, hide, close, tabs) left out, and in the Pane submenu Re-attach
/// and Dock beside chart in Pop out's place.
fn detached_items(mut m: crate::pane_menu::PaneMenu) -> Vec<MenuItem> {
    // Rows that act on the tab, not on this pane: never offered here.
    m.hidden_panes = false;
    m.detached_panes = false;
    m.closed_tabs = false;
    let mut items = crate::pane_menu::items(&m);
    for i in &mut items {
        if let Some(at) = i.sub.iter().position(|r| r.cmd == Some(Command::PopOut)) {
            i.sub[at] = MenuItem::named("Re-attach to its previous spot", Command::Reattach, false);
            i.sub
                .insert(at + 1, MenuItem::of(Command::DockBesideChart, false));
        }
    }
    runnable(items)
}

impl PaneWindow {
    /// A new look (the Settings window's appearance): this window and its pane.
    pub(crate) fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.theme = theme;
        self.handle.set_theme(theme, cx);
        cx.notify();
    }

    fn new(
        id: PaneId,
        handle: PaneHandle,
        opened: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let env = cx.global::<Workspace>().env.clone();
        let mut subs = Vec::new();
        if env.track_visibility {
            subs.push(cx.observe_window_visibility(window, |this, vis, _, cx| {
                this.handle.set_visible(vis.is_visible(), cx);
            }));
        }
        subs.push(cx.observe_window_bounds(window, |this, window, cx| {
            this.placement = workspace::placement(window, cx);
            cx.notify();
        }));
        subs.push(crate::settings_view::observe_os_appearance(window, cx));
        // A popover left open here closes when this window deactivates or minimizes.
        subs.push(cx.observe_window_activation(window, |_, window, cx| {
            if !window.is_window_active() {
                crate::popover::window_deactivated(window.window_handle().window_id(), cx);
            }
            cx.notify();
        }));
        // The pane's column menu opens here, never on the main window (where it would take
        // the next press in this one).
        let on_columns = |this: &mut Self, ev: &ColumnMenu, cx: &mut Context<Self>| {
            this.open_column_menu(ev.0, cx);
        };
        match &handle {
            PaneHandle::Dom(e) => {
                subs.push(cx.subscribe(e, move |t, _, ev, cx| on_columns(t, ev, cx)))
            }
            PaneHandle::Tape(e) => {
                subs.push(cx.subscribe(e, move |t, _, ev, cx| on_columns(t, ev, cx)))
            }
            PaneHandle::Journal(e) => {
                subs.push(cx.subscribe(e, move |t, _, ev, cx| on_columns(t, ev, cx)))
            }
            PaneHandle::Calendar(e) => {
                subs.push(cx.subscribe(e, move |t, _, ev, cx| on_columns(t, ev, cx)))
            }
            _ => {}
        }
        handle.set_visible(true, cx);
        handle.focus(window, cx);
        PaneWindow {
            id,
            handle,
            theme: env.theme.get(),
            focus: cx.focus_handle(),
            placement: workspace::placement(window, cx),
            opened,
            menu: None,
            rec_tick: false,
            _subs: subs,
        }
    }

    /// A switch in the open menu: it runs, and the menu stays open on rows read again, after
    /// the main window has run what this one hands it.
    fn run_switch(&mut self, cmd: Command, window: &mut Window, cx: &mut Context<Self>) {
        let menu = self.menu.take();
        self.run(cmd, window, cx);
        if self.menu.is_none() {
            self.menu = menu;
            let me = cx.entity();
            cx.defer(move |cx| me.update(cx, |v, cx| v.refresh_menu(cx)));
        }
    }

    /// The open menu's rows as things are now (`menu::Source`).
    fn refresh_menu(&mut self, cx: &mut Context<Self>) {
        use crate::menu::Source;
        let items = match self.menu.as_ref().map(|m| m.source.clone()) {
            Some(Source::Pane(_)) => {
                match crate::workspace::detached_pane_menu(self.id, None, cx) {
                    Some(m) => detached_items(m),
                    None => self.pane_items(None, cx),
                }
            }
            Some(Source::Columns(_)) => {
                crate::workspace::column_items(&self.handle, cx).unwrap_or_default()
            }
            Some(Source::Object(o)) => runnable(crate::pane_menu::object_items(
                &crate::workspace::object_now(o, Some(&self.handle), cx),
            )),
            // This window's footer and tabs have no switches.
            Some(Source::Fixed | Source::Tab | Source::Footer(_)) | None => return,
        };
        if let Some(m) = self.menu.as_mut() {
            m.set_items(items);
        }
        cx.notify();
    }

    fn run(&mut self, cmd: Command, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let id = self.id;
        match command(cmd) {
            Some(Command::Reattach) => cx.defer(move |cx| reattach_pane(id, cx)),
            Some(Command::DockBesideChart) => cx.defer(move |cx| dock_beside_chart(id, cx)),
            Some(Command::Menu) => self.open_menu(point(px(24.0), px(24.0)), cx),
            Some(Command::Settings) => cx.defer(|cx| crate::settings_view::open(None, cx)),
            Some(Command::SettingsAt(s)) => {
                cx.defer(move |cx| crate::settings_view::open_section(s, cx));
            }
            // The replay bar from this window: steps by this chart's bars.
            Some(Command::Replay(rc)) => {
                let tf = match &self.handle {
                    PaneHandle::Chart(c) => Some(c.read(cx).timeframe()),
                    _ => None,
                };
                // A refusal (no replay) has nothing to show here; a jump's note reaches the bar.
                let _ = crate::replay_bar::run(rc, crate::replay_bar::step_ms(tf), cx);
            }
            Some(c @ (Command::ZoomIn | Command::ZoomOut | Command::ZoomReset)) => {
                cx.defer(move |cx| crate::workspace::zoom_command(c, cx));
            }
            Some(
                c @ (Command::JournalGroup(_)
                | Command::JournalAllDates
                | Command::JournalFilter(_)
                | Command::JournalWhatIf(_)),
            ) => {
                if let PaneHandle::Journal(j) = &self.handle {
                    j.update(cx, |v, cx| match c {
                        Command::JournalWhatIf(p) => crate::workspace::journal_what_if(v, p, cx),
                        Command::JournalGroup(g) => v.set_group(g, cx),
                        Command::JournalFilter(f) => {
                            // A row no longer listed: nothing changes (the menu reopens fresh).
                            let _ = crate::workspace::journal_filter(v, f, cx);
                        }
                        _ => v.toggle_all_dates(cx),
                    });
                }
            }
            Some(Command::ChangeSymbol) => {
                self.handle.change_symbol(window, cx);
            }
            Some(Command::ExportJournal) => crate::workspace::export_journal(cx),
            Some(c @ (Command::JournalEdit | Command::JournalOpenChart)) => {
                if let PaneHandle::Journal(j) = &self.handle {
                    let done = j.update(cx, |v, cx| match c {
                        Command::JournalEdit => v.start_edit(cx),
                        _ => v.open_selected_chart(cx),
                    });
                    if let Err(e) = done {
                        let e = e.to_string();
                        cx.defer(move |cx| crate::workspace::notice(e, cx));
                    }
                }
            }
            Some(Command::PositionsShow(list)) => {
                if let PaneHandle::Positions(p) = &self.handle {
                    p.update(cx, |v, cx| v.set_list(list, cx));
                }
            }
            Some(Command::VolumeOverlay(overlay)) => {
                if let PaneHandle::Chart(chart) = &self.handle {
                    chart.update(cx, |ch, cx| ch.place_volume(overlay, cx));
                }
            }
            Some(Command::ToggleDrawingTools) => {
                if let PaneHandle::Chart(chart) = &self.handle {
                    chart.update(cx, |ch, cx| ch.toggle_drawing_tools(cx));
                }
            }
            Some(Command::TradesOnAllCharts(show)) => {
                cx.defer(move |cx| crate::workspace::trades_on_all_charts(show, cx));
            }
            Some(
                c @ (Command::ToggleTrades
                | Command::ToggleTradeLines
                | Command::ToggleTradeLabels
                | Command::TradeAccounts(_)
                | Command::TradePeriod(_)),
            ) => {
                if let PaneHandle::Chart(chart) = &self.handle {
                    chart.update(cx, |ch, cx| {
                        let t = crate::trade_marks::apply(c, ch.trades_config());
                        ch.set_trades(t, cx);
                    });
                }
            }
            // Every strategy command by name: hiding markers must never fall through to a stop.
            Some(Command::Strategy(c)) => {
                use crate::commands::StrategyCmd as S;
                match c {
                    S::ToggleMarks => {
                        if let PaneHandle::Chart(chart) = &self.handle {
                            chart.update(cx, |c, cx| c.toggle_strategy_marks(cx));
                        }
                    }
                    S::StopAll | S::StopAllKeep => {
                        if let Some(t) = crate::trading::Trading::try_global(cx) {
                            crate::strategy_panel::submit_stop_all(
                                t,
                                c == S::StopAll,
                                lines_trading::Source::Hotkey,
                            );
                        }
                    }
                    // `command` lets none of these through to a pane window.
                    S::Open | S::Start | S::Stop => {}
                }
            }
            // Only keys reach here with a trading command (the window's menu has none).
            Some(Command::Trade(tc)) => {
                let issued = std::time::Instant::now();
                // A size being typed needs its keys; focus may sit on this window's root.
                if tc == crate::commands::TradeCmd::TypeQty {
                    self.handle.focus(window, cx);
                }
                match &self.handle {
                    PaneHandle::Dom(d) => {
                        d.update(cx, |v, cx| crate::trade_bar::run_key(v, tc, issued, cx));
                    }
                    PaneHandle::Chart(c) if crate::trade_bar::chart_runs(tc) => {
                        c.update(cx, |v, cx| crate::trade_bar::run_key(v, tc, issued, cx));
                    }
                    PaneHandle::Chain(c) if tc == crate::commands::TradeCmd::NextAccount => {
                        c.update(cx, |v, cx| v.next_account(cx));
                    }
                    PaneHandle::Chain(c)
                        if matches!(
                            tc,
                            crate::commands::TradeCmd::Flatten
                                | crate::commands::TradeCmd::CancelAll
                        ) =>
                    {
                        let flatten = tc == crate::commands::TradeCmd::Flatten;
                        c.update(cx, |v, cx| {
                            v.run_exit(flatten, lines_trading::Source::Hotkey, cx)
                        });
                    }
                    _ => {}
                }
            }
            Some(Command::Draw(d)) => {
                if let PaneHandle::Chart(chart) = &self.handle {
                    chart.update(cx, |c, cx| c.drawing_command(d, cx));
                }
            }
            Some(Command::Columns(c)) => {
                if let Err(e) = self.handle.column_command(c, cx) {
                    crate::workspace::notice(e.to_owned(), cx);
                }
            }
            Some(c) if DELEGATED(c) => {
                let pane = !APP_WIDE(c);
                cx.defer(move |cx| crate::workspace::run_on_pane(id, c, pane, cx));
            }
            Some(Command::Undo) => {
                crate::workspace::undo::undo(window.window_handle().window_id(), cx);
            }
            Some(Command::Study(s)) => {
                if let PaneHandle::Chart(chart) = &self.handle {
                    chart.update(cx, |c, cx| c.study_command(s, cx));
                }
            }
            Some(Command::Order(o)) => {
                // The size field needs the chart's focus (it closes without it).
                // So does a staged order's Enter and Esc.
                if matches!(
                    o,
                    crate::commands::OrderCmd::Resize(_) | crate::commands::OrderCmd::Stage(..)
                ) {
                    self.handle.focus(window, cx);
                }
                match &self.handle {
                    PaneHandle::Chart(chart) => chart.update(cx, |c, cx| c.order_command(o, cx)),
                    // An order row's menu in a popped-out positions pane.
                    PaneHandle::Positions(p) => p.update(cx, |v, cx| v.order_command(o, cx)),
                    _ => {}
                }
            }
            _ => {}
        }
        cx.notify();
    }

    /// The window's menu (`crate::menu` rules): an object's after a right click on an order's
    /// tag or a drawing, else the pane's, with what this window can run (`command`).
    fn open_menu(&mut self, at: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        // Any other popover closes (`crate::popover`).
        crate::popover::opened(
            cx,
            crate::popover::Kind::Menu,
            |this: &mut Self, cx| {
                if this.menu.take().is_some() {
                    cx.notify();
                }
            },
            |this: &Self| this.menu.is_some(),
        );
        let object = match &self.handle {
            PaneHandle::Chart(chart) => chart.update(cx, |c, _| c.take_menu_object()),
            PaneHandle::Positions(p) => p.update(cx, |v, _| v.take_menu_object()),
            _ => None,
        };
        // The right click's price is taken by this menu: no later one offers orders at it.
        let price = match &self.handle {
            PaneHandle::Chart(chart) => chart.update(cx, |c, _| c.take_menu_price()),
            _ => None,
        };
        self.menu = Some(match object {
            Some(o) => {
                let mut menu = crate::workspace::object_menu(at, o);
                menu.items = runnable(std::mem::take(&mut menu.items));
                menu
            }
            None => match crate::workspace::detached_pane_menu(self.id, price, cx) {
                Some(m) => crate::workspace::pane_menu(at, self.id, detached_items(m.clone()), &m),
                // Its tab is gone: what this window can still do.
                None => {
                    let items = self.pane_items(price, cx);
                    let mut menu = Menu::new(at, items).from(crate::menu::Source::Pane(self.id));
                    // The order section, up to its separator.
                    if crate::pane_menu::places_orders(&menu.items) {
                        menu.kept = menu
                            .items
                            .iter()
                            .position(MenuItem::is_sep)
                            .map_or(0, |i| i + 1);
                        menu = menu.unselected();
                    }
                    menu
                }
            },
        });
        cx.notify();
    }

    /// The column menu of this window's pane (its header row's right click).
    fn open_column_menu(&mut self, at: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let Some(items) = crate::workspace::column_items(&self.handle, cx) else {
            return;
        };
        let source = crate::menu::Source::Columns(self.id);
        self.show_menu(Menu::new(at, items).from(source), cx);
    }

    /// Open `menu` as this window's popover (any other closes).
    fn show_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        crate::popover::opened(
            cx,
            crate::popover::Kind::Menu,
            |this: &mut Self, cx| {
                if this.menu.take().is_some() {
                    cx.notify();
                }
            },
            |this: &Self| this.menu.is_some(),
        );
        self.menu = Some(menu);
        cx.notify();
    }

    /// The footer's ⋯: its folded links, as a menu (a right click elsewhere on it: nothing to
    /// switch here, the links' switches are the main window's).
    fn open_footer_menu(
        &mut self,
        at: gpui::Point<gpui::Pixels>,
        folded: Option<Vec<(String, Option<Command>)>>,
        cx: &mut Context<Self>,
    ) {
        let Some(folded) = folded else { return };
        let items: Vec<MenuItem> = folded
            .into_iter()
            .map(|(text, cmd)| match cmd {
                Some(cmd) => MenuItem::named(&text, cmd, false),
                None => MenuItem::header(&text),
            })
            .collect();
        self.show_menu(Menu::new(at, items), cx);
    }

    /// The fallback menu (the pane's tab is gone): what this window can still do.
    fn pane_items(&self, price: Option<lines_core::Price>, cx: &Context<Self>) -> Vec<MenuItem> {
        let mut items = Vec::with_capacity(7);
        if let PaneHandle::Chart(chart) = &self.handle {
            let c = chart.read(cx);
            // The order section first, as in the main window's chart menu.
            let switches = crate::workspace::dom_switches(cx, None);
            if let Some(o) = c.order_menu(price, crate::workspace::chart_trades(c, &switches), cx) {
                items.extend(crate::pane_menu::order_items(&o));
            }
            if c.drawing_selected() {
                items.push(MenuItem::named(
                    "Drawing style…",
                    Command::Draw(crate::commands::DrawCmd::Style),
                    false,
                ));
            }
            items.push(
                MenuItem::named(
                    "Strategy markers",
                    Command::Strategy(commands::StrategyCmd::ToggleMarks),
                    !c.strategy_marks_hidden(),
                )
                .switch(),
            );
            if let Some(overlay) = c.volume_overlay() {
                items.push(
                    MenuItem::named(
                        "Volume on the chart",
                        Command::VolumeOverlay(!overlay),
                        overlay,
                    )
                    .switch(),
                );
            }
            items.push(
                MenuItem::named(
                    "Drawing toolbar",
                    Command::ToggleDrawingTools,
                    c.drawing_tools(),
                )
                .switch(),
            );
            items.push(
                MenuItem::named(
                    "Show trades",
                    Command::ToggleTrades,
                    !c.trades_config().hidden,
                )
                .switch(),
            );
            items.push(MenuItem::named(
                "Hide trades on all charts",
                Command::TradesOnAllCharts(false),
                false,
            ));
            items.push(MenuItem::named(
                "Show trades on all charts",
                Command::TradesOnAllCharts(true),
                false,
            ));
            items.push(MenuItem::sep());
        }
        if let PaneHandle::Positions(p) = &self.handle {
            let v = p.read(cx);
            items.push(crate::pane_menu::positions_show(
                &crate::pane_menu::PositionsMenu {
                    list: v.list(),
                    orders: v.order_count(),
                },
            ));
            items.push(MenuItem::sep());
        }
        items.push(MenuItem::named(
            "Re-attach to its previous spot",
            Command::Reattach,
            false,
        ));
        items.push(MenuItem::of(Command::DockBesideChart, false));
        items.push(MenuItem::sep());
        // This window has no command palette: Settings stays here, at the pane's own section.
        items.push(crate::pane_menu::settings_row(self.handle.kind()));
        items
    }

    fn on_key_capture(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        crate::popover::note_input_window(window.window_handle().window_id());
        // Flatten and Cancel all always act: an open menu or popover closes and never takes
        // the key (as in main windows).
        let route = commands::key_route(
            commands::command_for(&ev.keystroke).and_then(command),
            self.menu.is_some(),
            false,
        );
        if let commands::KeyRoute::Emergency(cmd) = route {
            self.menu = None;
            crate::popover::close_any(cx);
            if !ev.is_held {
                self.run(cmd, window, cx);
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(menu) = self.menu.as_mut() {
            match menu.press(&ev.keystroke) {
                MenuKey::Close => self.menu = None,
                // A held key runs nothing: it was pressed to open the submenu, or on another row.
                MenuKey::Run(_) | MenuKey::Switch(_) if ev.is_held => {}
                MenuKey::Run(cmd) => self.run(cmd, window, cx),
                MenuKey::Switch(cmd) => self.run_switch(cmd, window, cx),
                MenuKey::Moved | MenuKey::Ignored => {}
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(cmd) = commands::command_for(&ev.keystroke).and_then(command) {
            // A pane taking typed text (a note, the style editor, the symbol search) keeps its
            // plain and Alt keys, as in main windows.
            if self.handle.takes_text(cx) && !commands::runs_while_typing(&ev.keystroke, cmd) {
                return;
            }
            // The replay's plain keys, by the main window's rule (`replay_bar::key_goes_to_pane`).
            if let Command::Replay(rc) = cmd {
                let replaying = cx.has_global::<crate::replay_bar::Replay>();
                let typing = self.handle.takes_text(cx) || self.handle.list_open(cx);
                let chain = matches!(self.handle, PaneHandle::Chain(_));
                if crate::replay_bar::key_goes_to_pane(rc, replaying, typing, chain) {
                    return;
                }
            }
            // A held key repeats only commands that may repeat: never an order or arming.
            if !ev.is_held || commands::repeats(cmd) {
                self.run(cmd, window, cx);
            }
            cx.stop_propagation();
        }
    }
}

impl Render for PaneWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(crate::zoom::rem());
        let t = self.theme;
        // The active window's DOM or chart is the calendar pane's account (as focus is in a
        // main window).
        if window.is_window_active() {
            use crate::trade_bar::TradePane as _;
            match &self.handle {
                PaneHandle::Dom(e) => {
                    crate::econ_ui::set_focused_account(e.read(cx).trade_ref().account.clone())
                }
                PaneHandle::Chart(e) => {
                    crate::econ_ui::set_focused_account(e.read(cx).trade_ref().account.clone())
                }
                _ => {}
            }
        }
        // Controls only while the pointer is over this window (no permanent chrome).
        let controls = window.is_window_hovered().then(|| {
            let kind = self.handle.kind();
            header_controls(
                &t,
                kind,
                true,
                false,
                f32::from(window.viewport_size().width),
                |this: &mut Self, cmd, _, at, window, cx| match (cmd, at) {
                    (Command::Menu, Some(at)) => this.open_menu(at, cx),
                    _ => this.run(cmd, window, cx),
                },
                self.id,
                cx,
            )
        });
        // The same one-row footer as main windows: the safety zone is never out of sight.
        let footer = {
            let doms = crate::workspace::dom_switches(cx, None);
            crate::chart_trade::publish_switches(&doms, cx);
            let rec = crate::footer_view::recording_label(self, cx, |v: &mut Self| &mut v.rec_tick);
            let (input, _) = crate::footer_view::input(cx, None, rec);
            crate::footer_view::render(
                input,
                &t,
                window,
                cx,
                crate::footer_view::Hooks {
                    run: |this: &mut Self, cmd, window, cx| this.run(cmd, window, cx),
                    menu: |this: &mut Self, at, folded, cx| this.open_footer_menu(at, folded, cx),
                },
            )
        };
        let menu: Option<AnyElement> = self.menu.as_ref().map(|m| {
            m.render(
                &t,
                window.viewport_size(),
                crate::menu::Hooks {
                    slot: |this: &mut Self| &mut this.menu,
                    run: |this, cmd, window, cx| this.run(cmd, window, cx),
                    switch: |this, cmd, window, cx| this.run_switch(cmd, window, cx),
                },
                cx,
            )
        });
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(t.bg)
            .track_focus(&self.focus)
            // The UI font (`crate::fonts`): every text in the window inherits it.
            .font_family(crate::fonts::ui_family())
            // Where input lands, before the pane sees it (`popover::note_input_window`).
            .capture_any_mouse_down(|_, window, _| {
                crate::popover::note_input_window(window.window_handle().window_id())
            })
            .capture_key_down(cx.listener(Self::on_key_capture))
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    // A press on the pane gives it the keys, its header included.
                    .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                        this.handle.focus(window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            this.open_menu(ev.position, cx)
                        }),
                    )
                    .child(
                        self.handle
                            .view()
                            .cached(StyleRefinement::default().size_full()),
                    )
                    .children(controls),
            )
            .child(footer)
            // A connector's logos strip, as in main windows (`crate::attribution`).
            .children(crate::attribution::strip(
                &t,
                f32::from(window.viewport_size().width),
                window.scale_factor(),
            ))
            .children(menu)
    }
}

/// Open pane `id` (detached in its tab) in its own window, at `place` if given (restored or
/// where it was dropped). Screenshots and the benchmark open it hidden at that size.
pub fn open(id: PaneId, handle: PaneHandle, place: Option<&Placement>, cx: &mut App) -> Result<()> {
    if find(id, cx).is_some() {
        return Ok(());
    }
    let env = cx.global::<Workspace>().env.clone();
    let opened = place.map_or((360.0, 640.0), |p| (p.w, p.h));
    let dom = handle.kind() == crate::layout::PaneKind::Dom;
    let options = if env.track_visibility {
        let (bounds, display) = workspace::window_options(place, cx);
        WindowOptions {
            window_bounds: bounds,
            display_id: display,
            titlebar: Some(TitlebarOptions {
                title: Some(format!("Lines · {}", handle.kind().label()).into()),
                ..Default::default()
            }),
            icon: crate::window_icon(),
            window_min_size: (handle.kind() == crate::layout::PaneKind::Dom).then(|| {
                // The trading panel's least size, at the zoom it opens with.
                // With the room a connector's logos strip takes (`crate::attribution`).
                gpui::size(
                    crate::zoom::ui(crate::trade_bar::MIN_DOM_WIDTH),
                    crate::zoom::ui(
                        crate::trade_bar::MIN_DOM_PANE_H
                            + crate::footer_view::FOOTER_H_100
                            + crate::attribution::min_h_100(),
                    ),
                )
            }),
            ..Default::default()
        }
    } else {
        workspace::hidden_window("Lines (pane)", opened)
    };
    let h = cx.open_window(options, move |window, cx| {
        cx.new(|cx| PaneWindow::new(id, handle, opened, window, cx))
    })?;
    // Its size in 100 % units from here (`window_size::Fit`), and a DOM's minimum the OS
    // holds it to.
    let floor = if env.track_visibility && dom {
        (
            crate::zoom::f(crate::trade_bar::MIN_DOM_WIDTH),
            crate::zoom::f(
                crate::trade_bar::MIN_DOM_PANE_H
                    + crate::footer_view::FOOTER_H_100
                    + crate::attribution::min_h_100(),
            ),
        )
    } else {
        (0.0, 0.0)
    };
    crate::window_size::remember(h.window_id(), opened, None, floor);
    cx.global_mut::<Workspace>().pane_windows.push(h);
    // Closing the window re-attaches the pane: it is never lost that way.
    let _ = h.update(cx, |_, window, cx| {
        window.on_window_should_close(cx, move |_, cx| {
            cx.global_mut::<Workspace>()
                .pane_windows
                .retain(|w| w.window_id() != h.window_id());
            crate::window_size::forget(h.window_id());
            cx.defer(move |cx| reattach_pane(id, cx));
            true
        });
    });
    Ok(())
}

fn find(id: PaneId, cx: &App) -> Option<WindowHandle<PaneWindow>> {
    cx.global::<Workspace>()
        .pane_windows
        .iter()
        .find(|w| w.read(cx).is_ok_and(|pw| pw.id == id))
        .copied()
}

/// Close pane `id`'s window, if it has one (without re-attaching: the caller decided).
pub fn close(id: PaneId, cx: &mut App) {
    let Some(h) = find(id, cx) else { return };
    cx.global_mut::<Workspace>()
        .pane_windows
        .retain(|w| w.window_id() != h.window_id());
    crate::window_size::forget(h.window_id());
    let _ = h.update(cx, |_, window, _| window.remove_window());
}

/// Where pane `id`'s window is (for saving).
pub fn placement_of(id: PaneId, cx: &App) -> Option<Placement> {
    let h = find(id, cx)?;
    h.read(cx).ok()?.placement.clone().map(|p| Placement {
        state: WindowState::Windowed,
        ..p
    })
}

/// After a UI zoom change: every popped-out pane takes its size at the new zoom
/// (`window_size::fit_to_zoom`: up or down, the trader's size kept relative to the zoom); a
/// DOM never below the trading panel's least size at that zoom.
pub fn zoom_changed(cx: &mut App) {
    let wins: Vec<(WindowHandle<PaneWindow>, (f32, f32))> = all(cx)
        .into_iter()
        .filter_map(|(h, _)| {
            let kind = h.read(cx).ok()?.handle.kind();
            let min = if kind == crate::layout::PaneKind::Dom {
                (
                    crate::trade_bar::MIN_DOM_WIDTH,
                    crate::trade_bar::MIN_DOM_PANE_H + crate::footer_view::FOOTER_H_100,
                )
            } else {
                (0.0, 0.0)
            };
            Some((h, min))
        })
        .collect();
    for (h, min) in wins {
        let _ = h.update(cx, |_, window, cx| {
            crate::window_size::fit_to_zoom(window, min, cx);
        });
    }
}

/// Every pane window and its size: the one last given (a zoom change since), else the one it
/// opened at (screenshots, zoom changes).
pub fn all(cx: &App) -> Vec<(WindowHandle<PaneWindow>, (f32, f32))> {
    cx.global::<Workspace>()
        .pane_windows
        .iter()
        // The size last given (a zoom change since), else the one it opened at.
        .filter_map(|w| {
            w.read(cx).ok().map(|pw| {
                (
                    *w,
                    crate::window_size::applied(w.window_id()).unwrap_or(pw.opened),
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::PaneKind;

    /// Stop all strategies (the kill switch) runs from a popped-out window too.
    #[test]
    fn stop_all_strategies_runs_in_pane_windows() {
        use crate::commands::StrategyCmd;
        for c in [StrategyCmd::StopAll, StrategyCmd::StopAllKeep] {
            assert_eq!(command(Command::Strategy(c)), Some(Command::Strategy(c)));
        }
        // A popped-out chart's menu toggles its markers.
        let marks = Command::Strategy(StrategyCmd::ToggleMarks);
        assert_eq!(command(marks), Some(marks));
        // A popped-out chart's drawing toolbar.
        let tools = Command::ToggleDrawingTools;
        assert_eq!(command(tools), Some(tools));
        // Every open chart's trade history, from a popped-out window too.
        for show in [false, true] {
            let c = Command::TradesOnAllCharts(show);
            assert_eq!(command(c), Some(c));
            // A popped-out chart's Volume placement.
            let v = Command::VolumeOverlay(show);
            assert_eq!(command(v), Some(v));
        }
        // Trade history on a popped-out chart, too.
        for c in [
            Command::ToggleTrades,
            Command::TradePeriod(crate::trade_marks::Period::Week),
        ] {
            assert_eq!(command(c), Some(c));
        }
        // A popped-out positions pane's Show › runs here.
        for l in crate::wsdoc::PositionsList::ALL {
            let c = Command::PositionsShow(l);
            assert_eq!(command(c), Some(c));
        }
        // Starting stays in main windows (the strategy panel).
        assert_eq!(command(Command::Strategy(StrategyCmd::Start)), None);
    }

    /// Every object menu keeps its rows in a popped-out window: an order's, a drawing's and
    /// the measure's (nothing filtered down to a bare header).
    #[test]
    fn object_menus_keep_their_rows_here() {
        use crate::pane_menu::{MenuObject, object_items};
        for o in [
            MenuObject::Order {
                id: 1,
                title: "Stop 1 @ 1.00".into(),
                stop: true,
            },
            MenuObject::Drawing {
                title: "Trend line".into(),
                style: true,
            },
            MenuObject::ListedOrder {
                id: 2,
                title: "Limit Buy 2 @ 6010.00".into(),
                off: None,
            },
            MenuObject::Measure {
                show: crate::chart_draw::MeasureShow::default(),
                pnl: crate::pnl::PnlDisplay::Both,
            },
        ] {
            let n = object_items(&o).len();
            assert_eq!(runnable(object_items(&o)).len(), n, "{o:?}");
        }
    }

    /// A popped-out pane's menu is its own (`pane_menu::items`): every row, in submenus too,
    /// runs here; Re-attach and Dock beside chart stand in for Pop out; the tab's layout rows
    /// (split, show as, new tab) are gone, and so is a submenu left with none.
    #[test]
    fn a_detached_menu_is_the_pane_menu_with_reattach() {
        use crate::pane_menu::{DomMenu, PaneMenu};
        let m = PaneMenu {
            kind: PaneKind::Dom,
            link: Some(0),
            chart: None,
            dom: Some(DomMenu {
                trail: false,
                half_life_ms: 2000,
                volume: lines_core::VapWindow::Session,
            }),
            journal: None,
            positions: None,
            pnl: crate::pnl::PnlDisplay::Both,
            symbol: Some("ESZ26".into()),
            columns: None,
            linked_dom: None,
            linked_tape: Some(false),
            hidden_panes: true,
            detached_panes: true,
            closed_tabs: true,
            recording: Some(false),
        };
        let items = detached_items(m);
        let mut all: Vec<Command> = Vec::new();
        for i in &items {
            all.extend(i.cmd);
            assert!(
                i.sub.is_empty() || i.sub.iter().any(|r| r.cmd.is_some()),
                "{}",
                i.label
            );
            all.extend(i.sub.iter().filter_map(|r| r.cmd));
        }
        for c in &all {
            assert_eq!(
                command(*c),
                Some(*c).map(|c| if c == Command::PopOut {
                    Command::Reattach
                } else {
                    c
                }),
                "{c:?}"
            );
        }
        assert!(all.contains(&Command::Reattach));
        assert!(all.contains(&Command::DockBesideChart));
        assert!(all.contains(&Command::DomTrail), "the DOM's own rows stay");
        assert!(all.contains(&Command::SetLink(None)), "its link group");
        for gone in [
            Command::PopOut,
            Command::NewTab,
            Command::ShowHidden,
            Command::Palette,
            Command::SetKind(PaneKind::Chart),
        ] {
            assert!(!all.contains(&gone), "{gone:?}");
        }
    }

    /// Every control a pane window's header shows is a command the window runs.
    #[test]
    fn detached_controls_all_run_here() {
        for kind in [
            PaneKind::Chart,
            PaneKind::Dom,
            PaneKind::Tape,
            PaneKind::Journal,
            PaneKind::Strategies,
            PaneKind::Chain,
            PaneKind::Positions,
            PaneKind::Calendar,
        ] {
            for c in crate::pane::controls(kind, true) {
                assert_eq!(command(c.cmd), Some(c.cmd), "{kind:?} {}", c.name);
            }
        }
    }
    /// A section whose rows can't run in this window goes with its name.
    #[test]
    fn a_section_with_no_row_left_loses_its_name() {
        let names = |v: Vec<MenuItem>| -> Vec<String> {
            runnable(v).into_iter().map(|i| i.label).collect()
        };
        let here = || MenuItem::of(Command::DomTrail, false);
        let gone = || MenuItem::of(Command::NewTab, false);
        assert_eq!(
            names(vec![
                here(),
                MenuItem::sep(),
                MenuItem::header("Tabs"),
                gone(),
                MenuItem::header("Trail"),
                here(),
            ])
            .len(),
            4
        );
        assert_eq!(
            names(vec![
                here(),
                MenuItem::sep(),
                MenuItem::header("Tabs"),
                gone()
            ])
            .len(),
            1,
            "nor its divider"
        );
    }

    /// In a popped-out window too: a switch leaves the menu open on its new state, and Ctrl+K's
    /// command opens the pane's picker.
    #[cfg(feature = "screenshot")]
    #[gpui::test]
    fn a_popped_out_menu_stays_open_on_a_switch(cx: &mut gpui::TestAppContext) {
        use crate::workspace::undo::tests::{focus, open_app, run};
        let w = open_app(None, cx);
        focus(w, 1, cx);
        run(w, Command::PopOut, cx);
        let p = cx
            .windows()
            .into_iter()
            .find_map(|w| w.downcast::<PaneWindow>())
            .expect("popped out");
        let trail = |p: &PaneWindow| {
            let m = p.menu.as_ref().expect("still open");
            let show = m.items.iter().find(|i| i.label == "Show").unwrap();
            let row = show
                .sub
                .iter()
                .find(|i| i.cmd == Some(Command::DomTrail))
                .unwrap();
            row.checked
        };
        let was = p
            .update(cx, |p, window, cx| {
                p.open_menu(point(px(24.0), px(24.0)), cx);
                let was = trail(p);
                p.run_switch(Command::DomTrail, window, cx);
                was
            })
            .unwrap();
        cx.run_until_parked();
        p.update(cx, |p, window, cx| {
            assert_ne!(trail(p), was, "read again");
            p.run(Command::ChangeSymbol, window, cx);
            assert!(p.menu.is_none());
        })
        .unwrap();
        cx.run_until_parked();
        p.update(cx, |p, _, cx| assert!(p.handle.picker_open(cx)))
            .unwrap();
    }
}
