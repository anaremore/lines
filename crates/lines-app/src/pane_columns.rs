//! The DOM's and time & sales' columns: which there are, their sizes, what is saved, and the
//! per-pane state the views use (layout math: `lines_core::columns`, pure and allocation-free).
//!
//! Each pane paints a slim header row with the column names. Its dividers can be dragged (the
//! pointer shows a resize cursor over them) and double-clicked to fit the column to its widest
//! current content; right-clicking the header row shows and hides columns and resets them.
//! Every one of those is a [`ColumnCmd`] (decision 0018), which the palette also issues on the
//! focused pane. A column is never narrower than what it currently shows: numbers are never
//! truncated (docs/design.md §4).
//!
//! Saved per pane as an optional `columns` map (only what differs from the defaults), so
//! workspace files without it load with defaults and need no version bump.

use std::collections::BTreeMap;

use gpui::{
    App, Bounds, CursorStyle, Hitbox, HitboxBehavior, Pixels, Point, Window, fill, point, px, size,
};
use lines_core::columns::{Cell, ColumnSet, ColumnSpec, MAX_COLS};
use serde::{Deserialize, Serialize};

use crate::text::Glyphs;
use crate::theme::Theme;

/// Height of the column header row.
pub const HEADER_ROW_H: f32 = 18.0;
/// [`HEADER_ROW_H`] at the UI zoom (`crate::zoom`): the header row as drawn. Layout decisions
/// made in 100 % units (`trade_bar::LADDER_MIN_H`) keep the constant.
#[inline]
pub fn header_row_h() -> f32 {
    crate::zoom::f(HEADER_ROW_H)
}
/// How close (px) to a divider the pointer must be to grab it.
pub const GRAB: f32 = 4.0;

const fn spec(min_w: f32, default_w: f32, hideable: bool, shown: bool) -> ColumnSpec {
    ColumnSpec {
        min_w,
        default_w,
        hideable,
        shown_by_default: shown,
    }
}

/// DOM columns, left to right.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomCol {
    /// The trader's working orders (milestone 7): drag to move, right-click to cancel.
    Orders,
    Bid,
    Price,
    /// The price trail beside the price (`crate::dom_trail`): fill only, no text. Shown while
    /// the trail is on.
    Trail,
    Ask,
    /// Traded volume at price.
    Volume,
}

impl DomCol {
    pub const ALL: [DomCol; 6] = [
        DomCol::Orders,
        DomCol::Bid,
        DomCol::Price,
        DomCol::Trail,
        DomCol::Ask,
        DomCol::Volume,
    ];

    /// The header row's text (the trail is too narrow for a title).
    pub fn header(self) -> &'static str {
        match self {
            DomCol::Orders => "Ord",
            DomCol::Volume => "Vol",
            DomCol::Trail => "",
            c => c.label(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DomCol::Orders => "Orders",
            DomCol::Bid => "Bid",
            DomCol::Price => "Price",
            DomCol::Trail => "Trail",
            DomCol::Ask => "Ask",
            DomCol::Volume => "Volume",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

pub const DOM_SPECS: [ColumnSpec; 6] = [
    // Orders (milestone 7): shown, wide enough for `S10` or `2/5`; grows with its content.
    spec(28.0, 40.0, true, true),
    spec(36.0, 64.0, true, true),
    spec(48.0, 76.0, false, true),
    // Trail: narrow, hidden until the trail is turned on.
    spec(8.0, 16.0, true, false),
    spec(36.0, 64.0, true, true),
    spec(36.0, 64.0, true, true),
];
/// The volume column takes the DOM's leftover width.
pub const DOM_FILL: usize = 5;

/// Time & sales columns, left to right.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TapeCol {
    Time,
    Price,
    Size,
    /// The aggressor marker (▲ ▼ ·).
    Side,
}

impl TapeCol {
    pub const ALL: [TapeCol; 4] = [TapeCol::Time, TapeCol::Price, TapeCol::Size, TapeCol::Side];

    /// The header row's text (the side marker needs none).
    pub fn header(self) -> &'static str {
        match self {
            TapeCol::Side => "",
            c => c.label(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TapeCol::Time => "Time",
            TapeCol::Price => "Price",
            TapeCol::Size => "Size",
            TapeCol::Side => "Side",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

pub const TAPE_SPECS: [ColumnSpec; 4] = [
    spec(48.0, 96.0, true, true),
    spec(48.0, 76.0, false, true),
    spec(28.0, 52.0, true, true),
    spec(16.0, 20.0, true, true),
];
/// The time column takes the tape's leftover width (prices and sizes stay together).
pub const TAPE_FILL: usize = 0;

/// Journal columns, left to right (roadmap 8c).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalCol {
    /// Entry time.
    Time,
    /// The account's name (every journal pane shows every account's trades).
    Account,
    Contract,
    Side,
    /// Largest size.
    Qty,
    /// Average entry and exit prices.
    Entry,
    Exit,
    /// Net P&L (after fees).
    Pnl,
    /// Ticks per contract.
    Ticks,
    Duration,
    /// Maximum adverse / favorable excursion.
    MaeMfe,
    /// "view" when the trade has a snapshot, else a dash. Saved as `chart`.
    Chart,
    Tags,
}

impl JournalCol {
    pub const ALL: [JournalCol; 13] = [
        JournalCol::Time,
        JournalCol::Account,
        JournalCol::Contract,
        JournalCol::Side,
        JournalCol::Qty,
        JournalCol::Entry,
        JournalCol::Exit,
        JournalCol::Pnl,
        JournalCol::Ticks,
        JournalCol::Duration,
        JournalCol::MaeMfe,
        JournalCol::Chart,
        JournalCol::Tags,
    ];

    pub fn header(self) -> &'static str {
        match self {
            JournalCol::MaeMfe => "MAE / MFE",
            JournalCol::Duration => "Held",
            JournalCol::Ticks => "Ticks/ct",
            // Averages over every fill on that side (they can sit between ticks).
            JournalCol::Entry => "Avg entry",
            JournalCol::Exit => "Avg exit",
            c => c.label(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            JournalCol::Time => "Time",
            JournalCol::Account => "Account",
            JournalCol::Contract => "Contract",
            JournalCol::Side => "Side",
            JournalCol::Qty => "Qty",
            JournalCol::Entry => "Entry",
            JournalCol::Exit => "Exit",
            JournalCol::Pnl => "P&L",
            JournalCol::Ticks => "Ticks per contract",
            JournalCol::Duration => "Duration",
            JournalCol::MaeMfe => "MAE/MFE",
            JournalCol::Chart => "Snapshot",
            JournalCol::Tags => "Tags",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }

    /// Text columns read left-aligned; numbers right-aligned.
    pub fn left_aligned(self) -> bool {
        matches!(
            self,
            JournalCol::Time
                | JournalCol::Account
                | JournalCol::Contract
                | JournalCol::Side
                | JournalCol::Chart
                | JournalCol::Tags
        )
    }
}

pub const JOURNAL_SPECS: [ColumnSpec; 13] = [
    spec(48.0, 96.0, false, true),
    spec(40.0, 72.0, true, true),
    spec(40.0, 64.0, true, true),
    spec(32.0, 44.0, true, true),
    spec(24.0, 36.0, true, true),
    spec(48.0, 76.0, true, true),
    spec(48.0, 76.0, true, true),
    spec(48.0, 80.0, true, true),
    spec(32.0, 52.0, true, true),
    spec(40.0, 60.0, true, true),
    spec(64.0, 130.0, true, true),
    spec(36.0, 44.0, true, true),
    spec(40.0, 96.0, true, true),
];
/// The tags column takes the journal's leftover width.
pub const JOURNAL_FILL: usize = 12;

/// Economic calendar columns, left to right (roadmap 8b, `crate::econ_view`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalCol {
    /// The release's time in the display zone.
    Time,
    Release,
    /// High, medium or low.
    Impact,
    /// The focused account's blackout window around it, if its rule counts the release.
    Window,
    /// Where the line comes from: FRED at the release's usual time, or the bundled calendar.
    Source,
}

impl CalCol {
    pub const ALL: [CalCol; 5] = [
        CalCol::Time,
        CalCol::Release,
        CalCol::Impact,
        CalCol::Window,
        CalCol::Source,
    ];

    pub fn header(self) -> &'static str {
        match self {
            CalCol::Window => "Blackout window",
            c => c.label(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            CalCol::Time => "Time",
            CalCol::Release => "Release",
            CalCol::Impact => "Impact",
            CalCol::Window => "Blackout",
            CalCol::Source => "Source",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

pub const CAL_SPECS: [ColumnSpec; 5] = [
    spec(64.0, 120.0, false, true),
    spec(80.0, 220.0, true, true),
    spec(40.0, 64.0, true, true),
    spec(64.0, 120.0, true, true),
    spec(64.0, 160.0, true, true),
];
/// The release column takes the calendar's leftover width.
pub const CAL_FILL: usize = 1;

/// A column of any table, for commands.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Column {
    Dom(DomCol),
    Tape(TapeCol),
    Journal(JournalCol),
    Calendar(CalCol),
}

impl Column {
    pub fn label(self) -> String {
        match self {
            Column::Dom(c) => format!("DOM column: {}", c.label()),
            Column::Tape(c) => format!("Time & sales column: {}", c.label()),
            Column::Journal(c) => format!("Journal column: {}", c.label()),
            Column::Calendar(c) => format!("Calendar column: {}", c.label()),
        }
    }
}

/// A column action on the focused pane's table (decision 0018).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum ColumnCmd {
    /// Show or hide a column (the price column always stays).
    Toggle(Column),
    /// Fit a column to its widest current content.
    AutoFit(Column),
    /// Fit every shown column.
    AutoFitAll,
    /// Back to the defaults.
    Reset,
    /// Set a column's width in logical px (what dragging a divider issues).
    Width(Column, u16),
}

/// A pane asks for its column menu at this window position (right-click on its header
/// row). The workspace shows it, window-wide: a narrow pane would clip a menu of its own.
#[derive(Clone, Copy, Debug)]
pub struct ColumnMenu(pub Point<Pixels>);

/// What is saved for one column (only what differs from the default).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ColumnDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<bool>,
}

/// Which table a pane has.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Table {
    Dom,
    Tape,
    Journal,
    Calendar,
}

/// The Time header's room: "Time " and the longest zone name (a city: "DumontDUrville").
const TIME_HEADER_CAP: usize = 40;

/// A pane's columns: the trader's choices, this frame's layout, and what the content needs.
#[derive(Clone, Debug)]
pub struct Columns {
    table: Table,
    pub set: ColumnSet,
    /// Where each column was placed in the last frame (x relative to the table's left).
    pub cells: [Cell; MAX_COLS],
    /// Each column's widest current content plus padding, measured in the last frame.
    pub needed: [f32; MAX_COLS],
    /// A divider being dragged.
    pub drag: Option<Drag>,
    /// The Time column's header with the display zone ("Time ET"; [`Columns::name_zone`]).
    /// Kept within its capacity, so writing it each frame never allocates.
    time_header: String,
    /// The DOM Volume column's header when it isn't plain "Vol" (the window it counts:
    /// "Vol sess", "Vol 15m"; [`Columns::set_volume_header`]).
    volume_header: &'static str,
    /// Each column's set width in 100 % units: the truth `set`'s widths are drawn from at the
    /// current zoom (`set` clamps to a column's least and the cap, so rescaling `set` itself
    /// would lose width). Saved as it is.
    base: [Option<f32>; MAX_COLS],
    /// The UI zoom factor `set`'s widths are drawn at ([`Columns::follow_zoom`]).
    widths_at: f32,
}

/// A divider drag, kept absolute (start width + pointer offset) so moves that arrive between
/// frames never compound against a stale layout.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Drag {
    col: usize,
    grows: bool,
    start_x: f32,
    start_w: f32,
    /// How wide the column may get before the fill column would have to go below its width.
    max_w: f32,
}

/// What a press on the column header row means.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum HeaderHit {
    /// Not on the header row (the pane handles it).
    Outside,
    /// On the row, not on a divider.
    Row,
    /// Grab divider `d`.
    Divider(usize),
    /// Double-click on a divider: fit this column.
    AutoFit(Column),
}

impl Columns {
    pub fn new(table: Table) -> Columns {
        Columns {
            table,
            set: match table {
                Table::Dom => ColumnSet::new(&DOM_SPECS, DOM_FILL),
                Table::Tape => ColumnSet::new(&TAPE_SPECS, TAPE_FILL),
                Table::Journal => ColumnSet::new(&JOURNAL_SPECS, JOURNAL_FILL),
                Table::Calendar => ColumnSet::new(&CAL_SPECS, CAL_FILL),
            },
            cells: [Cell::default(); MAX_COLS],
            needed: [0.0; MAX_COLS],
            drag: None,
            time_header: String::with_capacity(TIME_HEADER_CAP),
            volume_header: "",
            base: [None; MAX_COLS],
            widths_at: crate::zoom::get(),
        }
    }

    /// Keep the set's widths at the current UI zoom: after a zoom change they are drawn again
    /// from their 100 % widths, so a column keeps its size relative to its text and saves the
    /// same 100 % width. Called before every layout and width command.
    pub fn follow_zoom(&mut self) {
        self.rescale_to(crate::zoom::get());
    }

    fn rescale_to(&mut self, z: f32) {
        if z == self.widths_at || !(z > 0.0) {
            return;
        }
        let specs = self.specs();
        for i in 0..self.set.len() {
            if let Some(b) = self.base[i] {
                self.set.restore(specs, i, Some(b * z), None);
            }
        }
        self.widths_at = z;
    }

    fn widths(&self) -> [Option<f32>; MAX_COLS] {
        let mut widths = [None; MAX_COLS];
        for (i, w) in widths.iter_mut().enumerate().take(self.set.len()) {
            *w = self.set.width(i);
        }
        widths
    }

    /// After a command: the 100 % width of each column whose width it changed (drawn at
    /// `widths_at`). The others keep theirs, which may be drawn clamped now.
    fn widths_changed(&mut self, before: &[Option<f32>; MAX_COLS]) {
        let now = self.widths();
        for i in 0..self.set.len() {
            if now[i] != before[i] {
                self.base[i] = now[i].map(|w| w / self.widths_at);
            }
        }
    }

    /// Title the DOM's Volume column with the window it counts (`""`: plain "Vol"). The
    /// columns are measured again with it.
    pub fn set_volume_header(&mut self, title: &'static str) {
        self.volume_header = title;
    }

    /// Name the display zone in the Time column's header ("Time ET", "Time Chicago"): a time
    /// & sales or journal pane on its own still says which clock its times are on. A name that
    /// holds all year (`DisplayTz::write_name`): the rows can span a DST change. `at` only for
    /// a zone without a name.
    pub fn name_zone(&mut self, at: lines_core::UtcMillis) {
        let mut label = lines_core::FixedStr::<{ TIME_HEADER_CAP - 5 }>::new();
        let _ = lines_core::display_tz::current().write_name(at, &mut label);
        if self.time_header.get(5..) != Some(label.as_str()) {
            self.time_header.clear();
            self.time_header.push_str("Time ");
            self.time_header.push_str(label.as_str());
        }
    }

    pub fn specs(&self) -> &'static [ColumnSpec] {
        match self.table {
            Table::Dom => &DOM_SPECS,
            Table::Tape => &TAPE_SPECS,
            Table::Journal => &JOURNAL_SPECS,
            Table::Calendar => &CAL_SPECS,
        }
    }

    /// The column's index here, if it belongs to this table.
    fn index(&self, c: Column) -> Option<usize> {
        match (self.table, c) {
            (Table::Dom, Column::Dom(d)) => Some(d.index()),
            (Table::Tape, Column::Tape(t)) => Some(t.index()),
            (Table::Journal, Column::Journal(j)) => Some(j.index()),
            (Table::Calendar, Column::Calendar(c)) => Some(c.index()),
            _ => None,
        }
    }

    /// The column at index `i` of this table.
    pub fn column(&self, i: usize) -> Option<Column> {
        match self.table {
            Table::Dom => DomCol::ALL.get(i).map(|c| Column::Dom(*c)),
            Table::Tape => TapeCol::ALL.get(i).map(|c| Column::Tape(*c)),
            Table::Journal => JournalCol::ALL.get(i).map(|c| Column::Journal(*c)),
            Table::Calendar => CalCol::ALL.get(i).map(|c| Column::Calendar(*c)),
        }
    }

    pub fn label(&self, i: usize) -> &'static str {
        match self.column(i) {
            Some(Column::Dom(c)) => c.label(),
            Some(Column::Tape(c)) => c.label(),
            Some(Column::Journal(c)) => c.label(),
            Some(Column::Calendar(c)) => c.label(),
            None => "",
        }
    }

    /// Lay the columns out in a table `total` px wide (plain arithmetic, no allocation).
    #[cfg(test)]
    pub fn layout(&mut self, total: f32) {
        self.follow_zoom();
        let specs = self.specs();
        self.set.layout(specs, &self.needed, total, &mut self.cells);
    }

    /// Lay out in `total` px, this frame only (saved choices are untouched): while the
    /// columns overflow, leave out the next column of `drop` (least needed first); still too
    /// wide, every shown column narrows to the least its numbers need; still too wide, leave
    /// out the columns of `last` in turn; any that still doesn't fit whole is left out. A
    /// narrow pane never shows half a number. No allocation.
    pub fn layout_fitting(&mut self, total: f32, drop: &[usize], last: &[usize]) {
        self.follow_zoom();
        let specs = self.specs();
        let over =
            |cells: &[Cell; MAX_COLS]| cells.iter().any(|c| c.shown && c.right() > total + 0.5);
        let mut set = self.set;
        set.layout(specs, &self.needed, total, &mut self.cells);
        let shed = |set: &mut ColumnSet, cells: &mut [Cell; MAX_COLS], cols: &[usize]| {
            for &i in cols {
                if !over(cells) {
                    break;
                }
                if set.set_shown(specs, i, false) {
                    set.layout(specs, &self.needed, total, cells);
                }
            }
        };
        shed(&mut set, &mut self.cells, drop);
        if over(&self.cells) {
            for i in 0..specs.len() {
                if set.is_shown(i) {
                    set.set_width(specs, i, 0.0, &self.needed);
                }
            }
            set.layout(specs, &self.needed, total, &mut self.cells);
        }
        shed(&mut set, &mut self.cells, last);
        self.drop_overflow(total);
    }

    /// The journal's table in `total` px: a narrow pane keeps the time, side, quantity, P&L and
    /// the way to the chart longest, then the account (it says PAPER or LIVE) and contract.
    pub fn layout_journal(&mut self, total: f32) {
        self.layout_fitting(
            total,
            &[
                JournalCol::Tags.index(),
                JournalCol::MaeMfe.index(),
                JournalCol::Duration.index(),
                JournalCol::Ticks.index(),
                JournalCol::Exit.index(),
                JournalCol::Entry.index(),
            ],
            &[JournalCol::Contract.index(), JournalCol::Account.index()],
        );
    }

    /// The calendar in `total` px: a narrow pane gives up the source first, then the impact,
    /// then the blackout window; the time and the release stay.
    pub fn layout_calendar(&mut self, total: f32) {
        self.layout_fitting(
            total,
            &[CalCol::Source.index()],
            &[CalCol::Impact.index(), CalCol::Window.index()],
        );
    }

    /// Time & sales in `total` px: the columns narrow to their numbers first, then the time
    /// gives way, then the size; price and the side marker stay longest (direction is never
    /// shown by color alone).
    pub fn layout_tape(&mut self, total: f32) {
        self.layout_fitting(total, &[], &[TapeCol::Time.index(), TapeCol::Size.index()]);
    }

    /// This frame only: leave out columns that don't fit entirely in `total` px (header and
    /// rows alike), so a narrow pane never shows half a number. Saved choices are untouched.
    pub fn drop_overflow(&mut self, total: f32) {
        for c in self.cells.iter_mut() {
            if c.shown && c.right() > total + 0.5 {
                c.shown = false;
            }
        }
    }

    /// Run a column command. `Err` says why not (inline).
    pub fn apply(&mut self, cmd: ColumnCmd) -> Result<(), &'static str> {
        self.follow_zoom();
        self.run(cmd)
    }

    /// [`Columns::apply`] at the zoom the widths are drawn at.
    fn run(&mut self, cmd: ColumnCmd) -> Result<(), &'static str> {
        let before = self.widths();
        let specs = self.specs();
        let col = |c: Column| {
            self.index(c).ok_or(match self.table {
                Table::Dom => "that column isn't the DOM's",
                Table::Tape => "that column isn't time & sales'",
                Table::Journal => "that column isn't the journal's",
                Table::Calendar => "that column isn't the calendar's",
            })
        };
        match cmd {
            ColumnCmd::Toggle(c) => {
                let i = col(c)?;
                let shown = !self.set.is_shown(i);
                if !self.set.set_shown(specs, i, shown) {
                    return Err(if specs[i].hideable {
                        "the last column stays"
                    } else if matches!(self.table, Table::Journal | Table::Calendar) {
                        "the time column is always shown"
                    } else {
                        "the price column is always shown"
                    });
                }
            }
            ColumnCmd::AutoFit(c) => {
                let i = col(c)?;
                self.set.auto_fit(specs, i, &self.needed);
            }
            ColumnCmd::AutoFitAll => {
                let fill = self.set.fill_index();
                for i in 0..self.set.len() {
                    if self.set.is_shown(i) && Some(i) != fill {
                        self.set.auto_fit(specs, i, &self.needed);
                    }
                }
            }
            ColumnCmd::Reset => self.set.reset(specs),
            ColumnCmd::Width(c, w) => {
                let i = col(c)?;
                self.set.set_width(specs, i, f32::from(w), &self.needed);
            }
        }
        self.widths_changed(&before);
        Ok(())
    }

    /// The divider under table x `x`, if any.
    pub fn divider_at(&self, x: f32) -> Option<usize> {
        self.set.divider_at(&self.cells, x, GRAB)
    }

    /// The column a divider resizes (for double-click auto-fit).
    pub fn divider_column(&self, d: usize) -> Option<Column> {
        self.set.divider_column(d).and_then(|(i, _)| self.column(i))
    }

    /// What a press at table coordinates `x, y` (y from the header row's top) means.
    pub fn hit(&self, x: f32, y: f32, clicks: usize) -> HeaderHit {
        if !(0.0..header_row_h()).contains(&y) {
            return HeaderHit::Outside;
        }
        match self.divider_at(x) {
            Some(d) if clicks >= 2 => self
                .divider_column(d)
                .map_or(HeaderHit::Row, HeaderHit::AutoFit),
            Some(d) => HeaderHit::Divider(d),
            None => HeaderHit::Row,
        }
    }

    /// Grab divider `d` with the pointer at table x `x`.
    pub fn start_drag(&mut self, d: usize, x: f32) {
        let specs = self.specs();
        self.drag = self.set.divider_column(d).map(|(col, grows)| Drag {
            col,
            grows,
            start_x: x,
            start_w: self.cells[col].w,
            max_w: self.set.grow_limit(specs, &self.cells, col, &self.needed),
        });
    }

    /// The pointer moved to table x `x` during a drag: the width command to issue.
    pub fn drag_to(&self, x: f32) -> Option<ColumnCmd> {
        let d = self.drag?;
        let dx = x - d.start_x;
        let w = (d.start_w + if d.grows { dx } else { -dx }).min(d.max_w);
        Some(ColumnCmd::Width(
            self.column(d.col)?,
            w.round().clamp(0.0, f32::from(u16::MAX)) as u16,
        ))
    }

    /// Measure what each column needs this frame: its header text and widest content (from
    /// `content`, already measured, in px), plus padding on both sides.
    pub fn measure_headers(
        &mut self,
        glyphs: &mut Glyphs,
        t: &Theme,
        pad: f32,
        window: &mut Window,
    ) {
        for i in 0..self.set.len() {
            let label = self.header(i);
            self.needed[i] = glyphs.width(label, t.text_dim, false, window) + 2.0 * pad;
        }
    }

    /// Widen column `i`'s need to hold text `w` px wide (plus padding).
    pub fn need(&mut self, i: usize, w: f32, pad: f32) {
        let n = w + 2.0 * pad;
        if n > self.needed[i] {
            self.needed[i] = n;
        }
    }

    fn header(&self, i: usize) -> &str {
        match self.column(i) {
            Some(
                Column::Tape(TapeCol::Time)
                | Column::Journal(JournalCol::Time)
                | Column::Calendar(CalCol::Time),
            ) if !self.time_header.is_empty() => self.time_header.as_str(),
            Some(Column::Dom(DomCol::Volume)) if !self.volume_header.is_empty() => {
                self.volume_header
            }
            Some(Column::Dom(c)) => c.header(),
            Some(Column::Tape(c)) => c.header(),
            Some(Column::Journal(c)) => c.header(),
            Some(Column::Calendar(c)) => c.header(),
            None => "",
        }
    }

    /// A shown column's cell in window coordinates, given the table's left edge.
    pub fn cell(&self, i: usize, ox: f32) -> Option<(f32, f32)> {
        let c = self.cells[i];
        c.shown.then_some((ox + c.x, c.w))
    }

    /// Paint the header row: column titles in the dim text colour (right-aligned where the
    /// column's numbers are) and a rule under it. No allocation.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_header(
        &self,
        glyphs: &mut Glyphs,
        t: &Theme,
        bounds: Bounds<Pixels>,
        pad: f32,
        left_aligned: &[bool],
        window: &mut Window,
        cx: &mut App,
    ) {
        let (ox, oy) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
        let w = f32::from(bounds.size.width);
        let hair = 1.0 / window.scale_factor();
        window.paint_quad(fill(
            Bounds::new(point(px(ox), px(oy)), size(px(w), px(header_row_h()))),
            t.panel,
        ));
        for i in 0..self.set.len() {
            let Some((x, cw)) = self.cell(i, ox) else {
                continue;
            };
            let label = self.header(i);
            if left_aligned.get(i).copied().unwrap_or(false) {
                glyphs.paint(
                    label,
                    x + pad,
                    oy,
                    header_row_h(),
                    t.text_dim,
                    false,
                    window,
                    cx,
                );
            } else {
                glyphs.paint_right(
                    label,
                    x + cw - pad,
                    oy,
                    header_row_h(),
                    t.text_dim,
                    false,
                    window,
                    cx,
                );
            }
        }
        window.paint_quad(fill(
            Bounds::new(
                point(px(ox), px(oy + header_row_h() - hair)),
                size(px(w), px(hair)),
            ),
            t.axis_line,
        ));
    }

    /// Vertical rules between shown columns, over the whole table.
    pub fn paint_rules(&self, t: &Theme, bounds: Bounds<Pixels>, window: &mut Window) {
        let (ox, oy) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
        let h = f32::from(bounds.size.height);
        let hair = 1.0 / window.scale_factor();
        let last = (0..self.set.len()).rev().find(|&i| self.set.is_shown(i));
        for i in 0..self.set.len() {
            if Some(i) == last {
                continue;
            }
            if let Some((x, cw)) = self.cell(i, ox) {
                window.paint_quad(fill(
                    Bounds::new(point(px(x + cw), px(oy)), size(px(hair), px(h))),
                    t.grid,
                ));
            }
        }
    }

    /// Hitboxes over the dividers (canvas prepaint), so the pointer shows a resize cursor;
    /// while a drag is on, the whole table shows it.
    pub fn divider_hitboxes(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
    ) -> [Option<Hitbox>; MAX_COLS] {
        let mut out: [Option<Hitbox>; MAX_COLS] = Default::default();
        let (ox, oy) = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
        if self.drag.is_some() {
            out[0] = Some(window.insert_hitbox(bounds, HitboxBehavior::Normal));
            return out;
        }
        let last = (0..self.set.len()).rev().find(|&i| self.set.is_shown(i));
        for (i, slot) in out.iter_mut().enumerate().take(self.set.len()) {
            if Some(i) == last {
                continue;
            }
            if let Some((x, cw)) = self.cell(i, ox) {
                let b = Bounds::new(
                    point(px(x + cw - GRAB), px(oy)),
                    size(px(2.0 * GRAB), px(header_row_h())),
                );
                *slot = Some(window.insert_hitbox(b, HitboxBehavior::Normal));
            }
        }
        out
    }
}

/// Paint: the resize cursor over the hitboxes from [`Columns::divider_hitboxes`].
pub fn set_divider_cursors(hitboxes: &[Option<Hitbox>; MAX_COLS], window: &mut Window) {
    for h in hitboxes.iter().flatten() {
        window.set_cursor_style(CursorStyle::ResizeLeftRight, h);
    }
}

impl Columns {
    /// Only what differs from the defaults, keyed by column.
    pub fn save<C: Copy + Ord>(&self, all: &[C]) -> BTreeMap<C, ColumnDoc> {
        let specs = self.specs();
        all.iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let d = ColumnDoc {
                    // Saved in 100 % units (`crate::zoom`), so a width dragged at 150 % reads
                    // back the same size at 100 %.
                    width: self.base[i],
                    shown: (self.set.is_shown(i) != specs[i].shown_by_default)
                        .then_some(self.set.is_shown(i)),
                };
                (d != ColumnDoc::default()).then_some((*c, d))
            })
            .collect()
    }

    pub fn load<C: Copy + Ord>(&mut self, all: &[C], doc: &BTreeMap<C, ColumnDoc>) {
        self.load_at(all, doc, crate::zoom::get());
    }

    fn load_at<C: Copy + Ord>(&mut self, all: &[C], doc: &BTreeMap<C, ColumnDoc>, z: f32) {
        // Widths already set are drawn at this zoom first, so every width is in one zoom.
        self.rescale_to(z);
        let specs = self.specs();
        for (i, c) in all.iter().enumerate() {
            if let Some(d) = doc.get(c) {
                self.set.restore(specs, i, d.width.map(|w| w * z), d.shown);
                // The saved 100 % width as it is (unless unusable), not what the clamp drew.
                self.base[i] = d.width.filter(|_| self.set.width(i).is_some());
            }
        }
        // A file can't hide every column: keep the price column in that case.
        if (0..self.set.len()).all(|i| !self.set.is_shown(i)) {
            let price = specs.iter().position(|s| !s.hideable).unwrap_or(0);
            self.set.restore(specs, price, None, Some(true));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_header_names_the_display_zone() {
        let mut c = Columns::new(Table::Tape);
        let time = (0..c.set.len())
            .find(|&i| c.column(i) == Some(Column::Tape(TapeCol::Time)))
            .unwrap();
        assert_eq!(c.header(time), "Time", "before a zone is named");
        // The process-wide zone is UTC in tests (only the app sets it).
        c.name_zone(lines_core::UtcMillis(0));
        assert_eq!(c.header(time), "Time UTC");
        let cap = c.time_header.capacity();
        c.name_zone(lines_core::UtcMillis(1));
        assert_eq!(c.time_header.capacity(), cap, "no reallocation");
    }

    #[test]
    fn dom_defaults_show_the_orders_column() {
        let c = Columns::new(Table::Dom);
        assert!(c.set.is_shown(DomCol::Orders.index()));
        assert!(c.set.is_shown(DomCol::Price.index()));
        assert!(
            !c.set.is_shown(DomCol::Trail.index()),
            "trail off by default"
        );
        assert!(c.save(&DomCol::ALL).is_empty(), "defaults save nothing");
    }

    #[test]
    fn commands_hide_show_fit_and_reset() {
        let mut c = Columns::new(Table::Dom);
        assert_eq!(
            c.apply(ColumnCmd::Toggle(Column::Dom(DomCol::Price))),
            Err("the price column is always shown")
        );
        c.apply(ColumnCmd::Toggle(Column::Dom(DomCol::Volume)))
            .unwrap();
        c.apply(ColumnCmd::Toggle(Column::Dom(DomCol::Orders)))
            .unwrap();
        assert!(!c.set.is_shown(DomCol::Volume.index()) && !c.set.is_shown(0));
        assert!(
            c.apply(ColumnCmd::Toggle(Column::Tape(TapeCol::Side)))
                .is_err()
        );
        c.needed[1] = 41.0;
        c.apply(ColumnCmd::AutoFit(Column::Dom(DomCol::Bid)))
            .unwrap();
        assert_eq!(c.set.width(1), Some(41.0));
        c.apply(ColumnCmd::Width(Column::Dom(DomCol::Ask), 5))
            .unwrap();
        assert_eq!(
            c.set.width(DomCol::Ask.index()),
            Some(36.0),
            "clamped to the minimum"
        );
        c.apply(ColumnCmd::Reset).unwrap();
        assert!(c.save(&DomCol::ALL).is_empty());
    }

    #[test]
    fn dragging_issues_width_commands() {
        let mut c = Columns::new(Table::Tape);
        c.layout(300.0);
        // Time fills; its divider resizes the price column (dragging left widens it).
        let x = c.cells[0].right();
        let HeaderHit::Divider(d) = c.hit(x + 1.0, 5.0, 1) else {
            panic!("divider")
        };
        assert_eq!(c.divider_column(d), Some(Column::Tape(TapeCol::Price)));
        c.start_drag(d, x);
        // Several moves before the next frame: each is relative to where the drag began.
        for (to, want) in [(x - 10.0, 86), (x - 20.0, 96), (x - 20.0, 96)] {
            let cmd = c.drag_to(to).unwrap();
            assert_eq!(cmd, ColumnCmd::Width(Column::Tape(TapeCol::Price), want));
            c.apply(cmd).unwrap();
        }
        c.layout(300.0);
        assert_eq!(c.cells[1].w, 96.0);
        // Double-click the divider: fit the price column; off the row: not ours.
        assert_eq!(
            c.hit(x - 20.0, 5.0, 2),
            HeaderHit::AutoFit(Column::Tape(TapeCol::Price))
        );
        assert_eq!(c.hit(5.0, 5.0, 1), HeaderHit::Row);
        assert_eq!(c.hit(5.0, 40.0, 1), HeaderHit::Outside);
    }

    /// The owner's bug: dragging time & sales dividers moved them against the pointer. Every
    /// divider of every real table (DOM, time & sales, journal), both ways, through the same path the panes use (hit,
    /// start_drag, drag_to, apply, layout): it ends under the pointer, or at a limit, and
    /// never on the wrong side of where it started.
    #[test]
    fn real_tables_dividers_follow_the_pointer() {
        for table in [Table::Dom, Table::Tape, Table::Journal, Table::Calendar] {
            // Widths that hold the table's defaults (a narrower journal leaves columns out
            // per frame: `drop_overflow`, tested on its own).
            let widths: [f32; 2] = match table {
                Table::Journal => [1000.0, 1400.0],
                Table::Calendar => [700.0, 1000.0],
                _ => [420.0, 700.0],
            };
            for width in widths {
                let mut fresh = Columns::new(table);
                fresh.layout(width);
                let last = (0..fresh.set.len())
                    .rev()
                    .find(|&i| fresh.set.is_shown(i))
                    .unwrap();
                for d in (0..fresh.set.len()).filter(|&d| fresh.set.is_shown(d) && d != last) {
                    for dx in [-12.0f32, 12.0, -400.0, 400.0] {
                        let mut c = fresh.clone();
                        let x0 = c.cells[d].right();
                        assert_eq!(c.hit(x0, 5.0, 1), HeaderHit::Divider(d), "{table:?} {d}");
                        c.start_drag(d, x0);
                        c.apply(c.drag_to(x0 + dx).unwrap()).unwrap();
                        c.drag = None;
                        c.layout(width);
                        let x = c.cells[d].right();
                        let moved = x - x0;
                        assert!(
                            moved * dx >= 0.0,
                            "{table:?} divider {d} dragged {dx} moved {moved} (wrong way)"
                        );
                        // Under the pointer, unless the resized column stopped at its
                        // minimum (or what its numbers need) or at the fill column's limit.
                        let (col, _) = fresh.set.divider_column(d).unwrap();
                        let specs = fresh.specs();
                        let lo = specs[col].min_w.max(fresh.needed[col]);
                        let hi = fresh
                            .set
                            .grow_limit(specs, &fresh.cells, col, &fresh.needed);
                        let w = c.set.width(col).unwrap();
                        let at_limit = (w - lo).abs() < 0.51 || (w - hi).abs() < 0.51;
                        assert!(
                            (x - (x0 + dx)).abs() < 0.51 || at_limit,
                            "{table:?} divider {d} dragged {dx}: at {x}, pointer at {}",
                            x0 + dx
                        );
                        if dx.abs() < 20.0 && !at_limit {
                            assert!((x - (x0 + dx)).abs() < 0.51);
                        }
                        let edge = c.cells[last].right();
                        assert!(edge <= width + 0.51, "{table:?}: pushed off the table");
                    }
                }
            }
        }
    }

    /// The journal's narrow pane keeps the P&L and the way to the snapshot.
    #[test]
    fn a_narrow_journal_keeps_the_pnl_and_the_snapshot() {
        let mut j = Columns::new(Table::Journal);
        let saved = j.set;
        j.layout_journal(420.0);
        for col in [
            JournalCol::Time,
            JournalCol::Side,
            JournalCol::Qty,
            JournalCol::Pnl,
            JournalCol::Chart,
        ] {
            let cell = j.cells[col.index()];
            assert!(cell.shown && cell.right() <= 420.5, "{col:?} {:?}", j.cells);
        }
        assert!(!j.cells[JournalCol::MaeMfe.index()].shown);
        assert_eq!(j.set, saved, "saved columns untouched by narrowing");
        j.layout_journal(3000.0);
        assert!(j.cells[JournalCol::MaeMfe.index()].shown, "wide: all shown");
    }

    /// A narrow DOM gives up volume and the trail, then narrows the rest to what their
    /// numbers need: working orders, bid, price and ask all stay whole.
    #[test]
    fn a_narrow_dom_keeps_the_book_whole() {
        let mut c = Columns::new(Table::Dom);
        // About what the panel's DOM font needs: two order marks, sizes, a price.
        for (col, w) in [
            (DomCol::Orders, 84.0),
            (DomCol::Bid, 30.0),
            (DomCol::Price, 60.0),
            (DomCol::Ask, 30.0),
            (DomCol::Volume, 40.0),
        ] {
            c.need(col.index(), w, 0.0);
        }
        let order = [DomCol::Volume.index(), DomCol::Trail.index()];
        let last = [DomCol::Orders.index()];
        c.set
            .set_width(c.specs(), DomCol::Bid.index(), 120.0, &c.needed);
        let saved = c.set;
        // The narrowest DOM the trading panel is laid out for (`trade_bar::MIN_DOM_WIDTH`).
        c.layout_fitting(240.0, &order, &last);
        for col in [DomCol::Orders, DomCol::Bid, DomCol::Price, DomCol::Ask] {
            let cell = c.cells[col.index()];
            assert!(cell.shown && cell.right() <= 240.5, "{col:?} {:?}", c.cells);
        }
        assert!(!c.cells[DomCol::Volume.index()].shown);
        assert!(
            c.set.is_shown(DomCol::Volume.index()),
            "saved choice untouched"
        );
        // Wide: nothing given up.
        assert_eq!(c.set, saved, "saved widths untouched by narrowing");
        c.layout_fitting(2000.0, &order, &last);
        assert!(c.cells[DomCol::Volume.index()].shown);
        // Crypto sizes (8 decimals): the book outranks working orders.
        for (col, w) in [
            (DomCol::Bid, 82.0),
            (DomCol::Ask, 82.0),
            (DomCol::Price, 74.0),
        ] {
            c.need(col.index(), w, 0.0);
        }
        c.layout_fitting(240.0, &order, &last);
        for col in [DomCol::Bid, DomCol::Price, DomCol::Ask] {
            let cell = c.cells[col.index()];
            assert!(cell.shown && cell.right() <= 240.5, "{col:?} {:?}", c.cells);
        }
        assert!(!c.cells[DomCol::Orders.index()].shown);
    }

    /// A narrow time & sales keeps price, size and the side marker inside the pane: the
    /// columns narrow first, then the time gives way (the gallery's 480 px window at 150 %).
    #[test]
    fn a_narrow_tape_keeps_price_size_and_side() {
        let mut c = Columns::new(Table::Tape);
        for (col, w) in [
            (TapeCol::Time, 90.0),
            (TapeCol::Price, 60.0),
            (TapeCol::Size, 24.0),
            (TapeCol::Side, 12.0),
        ] {
            c.need(col.index(), w, 0.0);
        }
        let saved = c.set;
        // Room for everything once the columns narrow to their numbers: time stays.
        c.layout_tape(200.0);
        for col in TapeCol::ALL {
            let cell = c.cells[col.index()];
            assert!(cell.shown && cell.right() <= 200.5, "{col:?} {:?}", c.cells);
        }
        // Too narrow for the time too: it gives way, the rest stay whole.
        c.layout_tape(120.0);
        assert!(!c.cells[TapeCol::Time.index()].shown);
        for col in [TapeCol::Price, TapeCol::Size, TapeCol::Side] {
            let cell = c.cells[col.index()];
            assert!(cell.shown && cell.right() <= 120.5, "{col:?} {:?}", c.cells);
        }
        // Narrower still: the size goes too; price and the side marker stay.
        c.layout_tape(92.0);
        assert!(!c.cells[TapeCol::Size.index()].shown);
        for col in [TapeCol::Price, TapeCol::Side] {
            let cell = c.cells[col.index()];
            assert!(cell.shown && cell.right() <= 92.5, "{col:?} {:?}", c.cells);
        }
        assert_eq!(c.set, saved, "saved columns untouched by narrowing");
        c.layout_tape(700.0);
        assert!(c.cells[TapeCol::Time.index()].shown, "wide: all shown");
    }

    #[test]
    fn columns_that_dont_fit_are_left_out_not_cut() {
        let mut c = Columns::new(Table::Journal);
        c.layout(400.0);
        c.drop_overflow(400.0);
        let shown: Vec<_> = c.cells.iter().filter(|c| c.shown).collect();
        assert!(!shown.is_empty() && shown.len() < JournalCol::ALL.len());
        assert!(
            shown.iter().all(|c| c.right() <= 400.5),
            "nothing cut at the edge"
        );
        assert!(
            c.set.is_shown(JournalCol::MaeMfe.index()),
            "saved choice untouched"
        );
    }

    #[test]
    fn auto_fit_all_fits_every_column_but_the_filler() {
        let mut c = Columns::new(Table::Tape);
        c.needed = [
            70.0, 58.5, 30.0, 18.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
        ];
        c.apply(ColumnCmd::AutoFitAll).unwrap();
        assert_eq!(c.set.width(0), None, "time fills: not fitted");
        assert_eq!(
            (c.set.width(1), c.set.width(2), c.set.width(3)),
            (Some(58.5), Some(30.0), Some(18.0))
        );
    }

    /// A workspace saved before the Chart column has no word about it: it loads, showing it.
    /// Column widths saved then stay on their own columns (saved by name, not position).
    #[test]
    fn the_chart_column_is_optional_in_saved_columns() {
        let mut c = Columns::new(Table::Journal);
        let old = BTreeMap::from([(
            JournalCol::Tags,
            ColumnDoc {
                width: Some(120.0),
                shown: None,
            },
        )]);
        c.load(&JournalCol::ALL, &old);
        assert!(c.set.is_shown(JournalCol::Chart.index()));
        assert_eq!(c.set.width(JournalCol::Tags.index()), Some(120.0));
        assert_eq!(c.set.width(JournalCol::Chart.index()), None);
        assert_eq!(JournalCol::ALL[JOURNAL_FILL], JournalCol::Tags);
        // Untouched, it isn't saved at all.
        assert!(!c.save(&JournalCol::ALL).contains_key(&JournalCol::Chart));
        let text =
            serde_json::to_string(&BTreeMap::from([(JournalCol::Chart, ColumnDoc::default())]))
                .unwrap();
        assert!(text.contains("\"chart\""), "{text}");
    }

    #[test]
    fn a_zoom_change_keeps_the_saved_width() {
        // A Bid width of 120 at 100 % (as loaded), then the UI zooms to 150 %: on screen it
        // grows with the text, and it still saves as 120.
        let doc: BTreeMap<DomCol, ColumnDoc> =
            serde_json::from_str(r#"{"bid":{"width":120.0}}"#).unwrap();
        let mut c = Columns::new(Table::Dom);
        c.load_at(&DomCol::ALL, &doc, 1.0);
        let bid = DomCol::Bid.index();
        assert_eq!(c.set.width(bid), Some(120.0));
        c.rescale_to(1.5);
        assert_eq!(c.set.width(bid), Some(180.0));
        assert_eq!(c.save(&DomCol::ALL)[&DomCol::Bid].width, Some(120.0));
        // Loaded at 150 % (a pane opened after the zoom): the same, and back at 100 % too.
        let mut d = Columns::new(Table::Dom);
        d.load_at(&DomCol::ALL, &doc, 1.5);
        assert_eq!(d.set.width(bid), Some(180.0));
        assert_eq!(d.save(&DomCol::ALL)[&DomCol::Bid].width, Some(120.0));
        d.rescale_to(1.0);
        assert_eq!(d.set.width(bid), Some(120.0));
        assert_eq!(d.save(&DomCol::ALL)[&DomCol::Bid].width, Some(120.0));
        // A width at the column's least, zoomed down (drawn clamped) and back: nothing grows.
        let least = DOM_SPECS[bid].min_w;
        let mut e = Columns::new(Table::Dom);
        e.load_at(&DomCol::ALL, &BTreeMap::new(), 1.0);
        e.apply(ColumnCmd::Width(Column::Dom(DomCol::Bid), least as u16))
            .unwrap();
        e.rescale_to(0.8);
        assert_eq!(e.set.width(bid), Some(least), "drawn at its least");
        assert_eq!(e.save(&DomCol::ALL)[&DomCol::Bid].width, Some(least));
        e.rescale_to(1.0);
        assert_eq!(e.set.width(bid), Some(least));
        // Near the cap, zoomed up and back: the same.
        let mut f = Columns::new(Table::Dom);
        f.load_at(&DomCol::ALL, &BTreeMap::new(), 1.0);
        f.apply(ColumnCmd::Width(Column::Dom(DomCol::Bid), 600))
            .unwrap();
        f.rescale_to(1.5);
        f.rescale_to(1.0);
        assert_eq!(f.set.width(bid), Some(600.0));
        assert_eq!(f.save(&DomCol::ALL)[&DomCol::Bid].width, Some(600.0));
        // Another column resized while this one is drawn clamped: this one keeps its width.
        let ask = Column::Dom(DomCol::Ask);
        for (mut c, zoom, width) in [(e, 0.8, least), (f, 1.5, 600.0)] {
            c.rescale_to(zoom);
            assert_ne!(c.set.width(bid), Some(width * zoom), "drawn clamped");
            c.run(ColumnCmd::Width(ask, 90)).unwrap();
            assert_eq!(c.save(&DomCol::ALL)[&DomCol::Bid].width, Some(width));
            c.rescale_to(1.0);
            assert_eq!(c.set.width(bid), Some(width));
            c.run(ColumnCmd::Reset).unwrap();
            assert!(c.save(&DomCol::ALL).is_empty(), "reset forgets every width");
        }
    }

    #[test]
    fn saved_form_round_trips_and_ignores_nonsense() {
        let mut c = Columns::new(Table::Dom);
        c.apply(ColumnCmd::Width(Column::Dom(DomCol::Bid), 90))
            .unwrap();
        c.apply(ColumnCmd::Toggle(Column::Dom(DomCol::Volume)))
            .unwrap();
        let saved = c.save(&DomCol::ALL);
        let json = serde_json::to_string(&saved).unwrap();
        assert_eq!(json, r#"{"bid":{"width":90.0},"volume":{"shown":false}}"#);
        let back: BTreeMap<DomCol, ColumnDoc> = serde_json::from_str(&json).unwrap();
        let mut d = Columns::new(Table::Dom);
        d.load(&DomCol::ALL, &back);
        assert_eq!(d.set, c.set);
        // Hand-edited: every column hidden, a negative width: the price column stays.
        let bad: BTreeMap<DomCol, ColumnDoc> = serde_json::from_str(
            r#"{"orders":{"shown":false},"bid":{"shown":false,"width":-4},"price":{"shown":false},"trail":{"shown":false},"ask":{"shown":false},"volume":{"shown":false}}"#,
        )
        .unwrap();
        let mut e = Columns::new(Table::Dom);
        e.load(&DomCol::ALL, &bad);
        assert!(e.set.is_shown(DomCol::Price.index()));
        assert_eq!(e.set.width(1), None);
    }
}
