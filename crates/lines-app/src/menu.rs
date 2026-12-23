//! Context menus (pane, tab, detached pane, an object under the pointer): rows of commands with
//! their hotkey hints (decision 0018: a menu entry is just another way to issue a command).
//! The rules (`docs/design.md`, "Menus"): about 12 top-level rows; a set is a submenu one level
//! deep (never deeper) whose row shows its current value; toggles are checkmarks; an object's
//! menu starts with its name as a header; destructive rows go last in `Theme::destructive`.
//!
//! Keyboard: ↑↓ skip separators and headers, Home/End and Page Up/Down jump, typing a row's
//! first letters goes to it, → or Enter opens a submenu, ← or Esc closes it, Enter runs (Space
//! too on a switch), Esc closes. The pointer opens a submenu by hovering its row, and may cross
//! other rows on its way to it ([`toward`]). A switch leaves the menu open, its rows read again
//! ([`Menu::set_items`]); any other row closes it. A submenu sits beside its row and flips to
//! the left at the window's right edge. A list taller than the window scrolls, the highlighted
//! row kept in view. Shared by the main and pane windows.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ParentElement, Pixels, Point, ScrollHandle, Size, Styled, Window, div,
    prelude::*, px,
};

use crate::commands::{self, Command};
use crate::drop_list::TypeAhead;
use crate::layout::Rect;
use crate::theme::Theme;
use crate::workspace::PaneId;

/// Widest a menu or submenu gets (narrower in a narrow window).
pub const MENU_W_100: f32 = 280.0;
/// [`MENU_W_100`] at the UI zoom (`crate::zoom`).
#[inline]
pub fn menu_w() -> f32 {
    crate::zoom::f(MENU_W_100)
}
pub const SUB_W_100: f32 = 260.0;
/// [`SUB_W_100`] at the UI zoom (`crate::zoom`).
#[inline]
pub fn sub_w() -> f32 {
    crate::zoom::f(SUB_W_100)
}
const ROW_H_100: f32 = 22.0;
/// [`ROW_H_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn row_h() -> f32 {
    crate::zoom::f(ROW_H_100)
}
const SEP_H_100: f32 = 9.0;
/// [`SEP_H_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn sep_h() -> f32 {
    // `my_1` (rem, zooms) above and below a 1 px line (doesn't).
    crate::zoom::f(SEP_H_100 - 1.0) + 1.0
}
/// The list's padding above its first row (`py_1`).
const PAD_100: f32 = 4.0;
/// [`PAD_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn pad() -> f32 {
    crate::zoom::f(PAD_100)
}
/// Space kept between a menu and the window's edge.
const EDGE_100: f32 = 4.0;
/// [`EDGE_100`] at the UI zoom (`crate::zoom`).
#[inline]
fn edge() -> f32 {
    crate::zoom::f(EDGE_100)
}

/// How long a submenu waits for a pointer on its way to it, from its last step closer.
const AIM: Duration = Duration::from_millis(250);

/// Rows Page Up and Page Down move by.
const PAGE: usize = 8;

/// What a menu's rows were built from, to build them again after a switch in it ran.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Source {
    /// Rows no switch changes.
    #[default]
    Fixed,
    Pane(PaneId),
    /// The active tab.
    Tab,
    /// A table's header row.
    Columns(PaneId),
    /// The footer, with the links ⋯ had folded.
    Footer(Vec<(String, Option<Command>)>),
    Object(crate::pane_menu::MenuObject),
}

pub struct MenuItem {
    pub label: String,
    /// What the row changes, as it is now, beside its shortcut ("ESZ26"): dim. A submenu's
    /// value is its [`MenuItem::hint`].
    pub value: String,
    /// Right side: the command's shortcut as text, or a submenu's current value. A row with a
    /// [`MenuItem::key`] draws that as caps instead.
    pub hint: String,
    /// The command whose shortcut the row shows as caps (`keycap`).
    pub key: Option<Command>,
    /// `None` with no submenu: a separator, or a header.
    pub cmd: Option<Command>,
    pub checked: bool,
    /// Non-empty: this row opens a submenu (one level: its rows have none).
    pub sub: Vec<MenuItem>,
    /// A non-clickable label: an object's name and value, or a section's name.
    pub header: bool,
    /// Drawn in `Theme::destructive` (delete, close, cancel).
    pub destructive: bool,
    /// An object menu's name and value: a header (dim, never highlighted) in normal case above a
    /// divider (a section's name is small capitals).
    pub title: bool,
    /// An on/off switch: drawn as a box (checked when on), told apart from one of a set (a
    /// check on the one in force) and from an action.
    pub toggle: bool,
    /// The hint is a key with no command of its own (a legend row's Del): drawn as a cap.
    pub hint_cap: bool,
}

impl MenuItem {
    /// A row for `cmd` with its usual label and hint.
    pub fn of(cmd: Command, checked: bool) -> MenuItem {
        MenuItem::named(&commands::label(cmd), cmd, checked)
    }

    pub fn named(label: &str, cmd: Command, checked: bool) -> MenuItem {
        MenuItem {
            label: label.to_owned(),
            hint: commands::hint(cmd),
            key: Some(cmd),
            cmd: Some(cmd),
            ..MenuItem::sep()
        }
        .checked(checked)
    }

    pub fn sep() -> MenuItem {
        MenuItem {
            label: String::new(),
            value: String::new(),
            hint: String::new(),
            key: None,
            cmd: None,
            checked: false,
            sub: Vec::new(),
            header: false,
            destructive: false,
            title: false,
            toggle: false,
            hint_cap: false,
        }
    }

    /// A label that can't be clicked: an object's "Stop 2 @ 7562.00", or a section's name.
    pub fn header(label: &str) -> MenuItem {
        MenuItem {
            label: label.to_owned(),
            header: true,
            ..MenuItem::sep()
        }
    }

    /// An object menu's first row: what the menu acts on ("Stop 2 @ 7562.00 · −8.0 t").
    pub fn title(label: &str) -> MenuItem {
        MenuItem {
            title: true,
            ..MenuItem::header(label)
        }
    }

    /// A row that opens `items`, showing `value` (what is set now; may be empty) on its right.
    /// Submenus are one level deep: rows of `items` that are submenus themselves are dropped.
    pub fn submenu(label: &str, value: &str, items: Vec<MenuItem>) -> MenuItem {
        MenuItem {
            label: label.to_owned(),
            hint: value.to_owned(),
            sub: items.into_iter().filter(|i| i.sub.is_empty()).collect(),
            ..MenuItem::sep()
        }
    }

    pub fn checked(mut self, on: bool) -> MenuItem {
        self.checked = on;
        self
    }

    pub fn value(mut self, now: &str) -> MenuItem {
        self.value = now.to_owned();
        self
    }

    pub fn switch(mut self) -> MenuItem {
        self.toggle = true;
        self
    }

    pub fn destructive(mut self) -> MenuItem {
        self.destructive = true;
        self
    }

    /// A row the pointer and the arrow keys stop on.
    pub fn selectable(&self) -> bool {
        self.cmd.is_some() || !self.sub.is_empty()
    }

    pub fn is_sep(&self) -> bool {
        !self.header && !self.selectable()
    }

    fn height(&self) -> f32 {
        if self.is_sep() { sep_h() } else { row_h() }
    }
}

pub struct Menu {
    /// Top-left, window coordinates.
    pub at: Point<Pixels>,
    pub items: Vec<MenuItem>,
    pub selected: usize,
    /// The submenu shown: its row in `items`.
    pub open: Option<usize>,
    /// The submenu's row the keys act on.
    pub sub_selected: usize,
    /// The keys move in the open submenu (else in the menu).
    pub in_sub: bool,
    pub source: Source,
    /// The first rows, kept as they are when the rest are read again ([`Menu::set_items`]): an
    /// order section's prices are the right click's.
    pub kept: usize,
    scroll: ScrollHandle,
    sub_scroll: ScrollHandle,
    typed: TypeAhead,
    /// Where the pointer was last on the open submenu's row.
    apex: Option<(f32, f32)>,
    /// The pointer is over another row on its way to the open submenu.
    waiting: Option<Waiting>,
}

#[derive(Clone, Copy, Debug)]
struct Waiting {
    /// The row it is over now: taken if the pointer stops short.
    row: usize,
    token: u64,
    /// How far it still is from the submenu.
    left: f32,
}

/// What the pointer over a row did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hover {
    Same,
    Changed,
    /// Nothing yet: [`Menu::expire`] with this after [`AIM`].
    Wait(u64),
}

/// How a view runs its menu's rows.
pub struct Hooks<V: 'static> {
    /// The view's menu.
    pub slot: fn(&mut V) -> &mut Option<Menu>,
    /// Runs a command, the menu closed.
    pub run: fn(&mut V, Command, &mut Window, &mut Context<V>),
    /// Runs a switch's command, the menu left open on rows read again.
    pub switch: fn(&mut V, Command, &mut Window, &mut Context<V>),
}

impl<V: 'static> Clone for Hooks<V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V: 'static> Copy for Hooks<V> {}

/// What a key did in an open menu.
#[derive(Debug, PartialEq)]
pub enum MenuKey {
    Close,
    Run(Command),
    /// A switch: run it and leave the menu open.
    Switch(Command),
    Moved,
    Ignored,
}

/// The next selectable row from `from`, `d` rows at a time, wrapping (`from` if none).
fn step(items: &[MenuItem], from: usize, d: isize) -> usize {
    let n = items.len() as isize;
    if n == 0 {
        return 0;
    }
    let mut i = from as isize;
    for _ in 0..n {
        i = (i + d).rem_euclid(n);
        if items[i as usize].selectable() {
            return i as usize;
        }
    }
    from
}

fn first(items: &[MenuItem]) -> usize {
    items.iter().position(MenuItem::selectable).unwrap_or(0)
}

/// The row a moving key goes to from `from` (past the end: none selected yet).
fn moved(items: &[MenuItem], from: usize, key: &str) -> Option<usize> {
    let n = items.len();
    let none = from >= n;
    let page = |d: isize| {
        let mut at = from;
        for _ in 0..PAGE {
            let next = step(items, at, d);
            // Never past an end.
            if (d > 0) != (next > at) {
                break;
            }
            at = next;
        }
        at
    };
    Some(match key {
        // Nothing selected yet: the first row, or the last.
        "down" if none => step(items, n.saturating_sub(1), 1),
        "up" if none => step(items, 0, -1),
        "down" => step(items, from, 1),
        "up" => step(items, from, -1),
        "home" => first(items),
        "end" => step(items, 0, -1),
        "pagedown" if none => first(items),
        "pageup" if none => step(items, 0, -1),
        "pagedown" => page(1),
        "pageup" => page(-1),
        _ => return None,
    })
}

/// What Enter (or Space on a switch) does on `i`.
fn chosen(i: Option<&MenuItem>) -> Option<MenuKey> {
    let i = i?;
    i.cmd.map(|c| {
        if i.toggle {
            MenuKey::Switch(c)
        } else {
            MenuKey::Run(c)
        }
    })
}

/// Where row `i` of `old` is in `new`: by its label, else the selectable row nearest its place.
fn follow(old: &[MenuItem], new: &[MenuItem], i: usize) -> usize {
    let Some(row) = old.get(i) else {
        return i;
    };
    let same = |r: &&MenuItem| r.selectable() && r.label == row.label;
    if new.get(i).filter(same).is_some() {
        return i;
    }
    if let Some(at) = new.iter().position(|r| same(&r)) {
        return at;
    }
    let near = |k: &usize| k.abs_diff(i);
    (0..new.len())
        .filter(|&k| new[k].selectable())
        .min_by_key(near)
        .unwrap_or(0)
}

/// Whether a pointer that left a submenu's row at `apex` and is now at `p` is on its way to the
/// submenu at `sub`: inside the triangle from `apex` to the submenu's near corners.
pub fn toward(apex: (f32, f32), p: (f32, f32), sub: Rect) -> bool {
    let near = near_edge(apex.0, sub);
    let t = (p.0 - apex.0) / (near - apex.0);
    if !t.is_finite() || t <= 0.0 || t > 1.0 {
        return false;
    }
    // A hand's wobble.
    let slack = 4.0;
    let at = |corner: f32| apex.1 + t * (corner - apex.1);
    p.1 >= at(sub.y) - slack && p.1 <= at(sub.bottom()) + slack
}

/// The submenu's edge facing `x`.
fn near_edge(x: f32, sub: Rect) -> f32 {
    if x <= sub.x + sub.w * 0.5 {
        sub.x
    } else {
        sub.x + sub.w
    }
}

impl Menu {
    pub fn new(at: Point<Pixels>, items: Vec<MenuItem>) -> Menu {
        let selected = first(&items);
        Menu {
            at,
            items,
            selected,
            open: None,
            sub_selected: 0,
            in_sub: false,
            source: Source::Fixed,
            kept: 0,
            scroll: ScrollHandle::new(),
            sub_scroll: ScrollHandle::new(),
            typed: TypeAhead::default(),
            apex: None,
            waiting: None,
        }
    }

    pub fn from(mut self, source: Source) -> Menu {
        self.source = source;
        self
    }

    /// `items` in place of the rows after [`Menu::kept`], read again after a switch ran: the
    /// same row highlighted, the same submenu open, scrolled as it was.
    pub fn set_items(&mut self, items: Vec<MenuItem>) {
        let kept = self.kept.min(self.items.len());
        let old = std::mem::take(&mut self.items);
        let sub_old_at = self.open;
        let selected = self.selected;
        let mut old = old;
        let rest = old.split_off(kept);
        let in_rest = |i: usize| i.checked_sub(kept);
        let to = |i: usize| match in_rest(i) {
            Some(k) if k < rest.len() => kept + follow(&rest, &items, k),
            _ => i,
        };
        self.selected = to(selected);
        self.open = sub_old_at.map(to);
        if let Some((was, now)) = sub_old_at.zip(self.open) {
            let now_sub = now
                .checked_sub(kept)
                .and_then(|k| items.get(k))
                .map_or(&[][..], |i| &i.sub);
            let was_sub = was
                .checked_sub(kept)
                .and_then(|k| rest.get(k))
                .map_or(&[][..], |i| &i.sub);
            if now_sub.is_empty() {
                self.open = None;
                self.in_sub = false;
            } else {
                self.sub_selected = follow(was_sub, now_sub, self.sub_selected);
            }
        }
        old.extend(items);
        self.items = old;
        self.waiting = None;
    }

    /// Nothing highlighted until a key or the pointer picks a row: an object's menu, where the
    /// first row may move or cancel an order, never runs on a stray Enter.
    pub fn unselected(mut self) -> Menu {
        self.selected = usize::MAX;
        self
    }

    /// The open submenu's rows.
    pub fn sub_items(&self) -> &[MenuItem] {
        self.open
            .and_then(|i| self.items.get(i))
            .map_or(&[], |i| &i.sub)
    }

    /// Open row `i`'s submenu (if it has one); `keys`: the keys move into it.
    pub fn open_sub(&mut self, i: usize, keys: bool) -> bool {
        let Some(item) = self.items.get(i).filter(|i| !i.sub.is_empty()) else {
            return false;
        };
        // On what is set now (a checked row), else the first row.
        self.sub_selected = item
            .sub
            .iter()
            .position(|i| i.checked && i.selectable())
            .unwrap_or_else(|| first(&item.sub));
        self.selected = i;
        self.open = Some(i);
        self.in_sub = keys;
        self.sub_scroll = ScrollHandle::new();
        self.reveal();
        true
    }

    /// The highlighted row scrolled into view.
    fn reveal(&self) {
        if self.selected < self.items.len() {
            self.scroll.scroll_to_item(self.selected);
        }
        if self.open.is_some() {
            self.sub_scroll.scroll_to_item(self.sub_selected);
        }
    }

    fn close_sub(&mut self) {
        self.open = None;
        self.in_sub = false;
        self.waiting = None;
    }

    /// The pointer over row `i` at `p` (window px), the open submenu at `sub`: as
    /// [`Menu::hover`], but a pointer crossing this row on its way to the submenu leaves it
    /// open a moment ([`AIM`] from its last step closer).
    pub fn hover_at(&mut self, i: usize, p: (f32, f32), sub: Option<Rect>) -> Hover {
        if self.open.is_some_and(|o| o != i)
            && let (Some(apex), Some(sub)) = (self.apex, sub)
            && toward(apex, p, sub)
        {
            let left = (near_edge(apex.0, sub) - p.0).abs();
            if let Some(w) = self.waiting.as_mut()
                && left >= w.left
            {
                w.row = i;
                return Hover::Same;
            }
            static TOKEN: AtomicU64 = AtomicU64::new(0);
            let token = TOKEN.fetch_add(1, Ordering::Relaxed);
            self.waiting = Some(Waiting {
                row: i,
                token,
                left,
            });
            return Hover::Wait(token);
        }
        self.waiting = None;
        let changed = self.hover(i);
        self.apex = Some(p);
        if changed { Hover::Changed } else { Hover::Same }
    }

    /// The pointer that [`Hover::Wait`]ed with `token` came no closer since: the row under it
    /// is taken.
    pub fn expire(&mut self, token: u64) -> bool {
        let Some(w) = self.waiting.filter(|w| w.token == token) else {
            return false;
        };
        self.waiting = None;
        self.apex = None;
        self.hover(w.row)
    }

    /// The pointer over row `i`: it is selected, and opens its submenu (another one closes;
    /// one closed by ← opens again as the pointer moves on its row).
    pub fn hover(&mut self, i: usize) -> bool {
        let has_sub = self.items.get(i).is_some_and(|r| !r.sub.is_empty());
        let open_as_it_should = if has_sub {
            self.open == Some(i)
        } else {
            self.open.is_none()
        };
        if self.selected == i && !self.in_sub && open_as_it_should {
            return false;
        }
        if !self.items.get(i).is_some_and(MenuItem::selectable) {
            return false;
        }
        self.selected = i;
        if !self.open_sub(i, false) {
            self.close_sub();
        }
        true
    }

    /// The pointer over the open submenu's row `j`.
    pub fn hover_sub(&mut self, j: usize) -> bool {
        // It got there: going back, the first row it meets is taken at once.
        self.waiting = None;
        self.apex = None;
        if (self.in_sub && self.sub_selected == j)
            || !self.sub_items().get(j).is_some_and(MenuItem::selectable)
        {
            return false;
        }
        self.in_sub = true;
        self.sub_selected = j;
        true
    }

    /// A press on row `i` (of the submenu if `sub`): the highlight is there, whether or not the
    /// pointer moved first.
    fn click(&mut self, i: usize, sub: bool) {
        if sub {
            self.sub_selected = i;
            self.in_sub = true;
        } else {
            self.selected = i;
            self.close_sub();
        }
    }

    #[cfg(test)]
    pub fn key(&mut self, key: &str) -> MenuKey {
        self.key_at(key, None, Instant::now())
    }

    /// A key press: `ch` the text it types.
    pub fn press(&mut self, k: &gpui::Keystroke) -> MenuKey {
        let m = k.modifiers;
        let ch = k
            .key_char
            .as_deref()
            .filter(|_| !(m.control || m.alt || m.platform));
        self.key_at(k.key.as_str(), ch, Instant::now())
    }

    pub fn key_at(&mut self, key: &str, ch: Option<&str>, now: Instant) -> MenuKey {
        self.waiting = None;
        let k = if self.in_sub {
            self.sub_key(key, ch, now)
        } else {
            self.main_key(key, ch, now)
        };
        if k == MenuKey::Moved {
            self.reveal();
        }
        k
    }

    fn sub_key(&mut self, key: &str, ch: Option<&str>, now: Instant) -> MenuKey {
        let sub = self
            .open
            .and_then(|i| self.items.get(i))
            .map_or(&[][..], |i| &i.sub);
        if let Some(to) = moved(sub, self.sub_selected, key) {
            self.sub_selected = to;
            return MenuKey::Moved;
        }
        let at = sub.get(self.sub_selected);
        match key {
            "escape" | "left" => {
                self.close_sub();
                MenuKey::Moved
            }
            "enter" => chosen(at).unwrap_or(MenuKey::Ignored),
            "space" if at.is_some_and(|i| i.toggle) => chosen(at).unwrap_or(MenuKey::Ignored),
            _ => match typed_row(&mut self.typed, sub, self.sub_selected, ch, now) {
                Some(to) => {
                    self.sub_selected = to;
                    MenuKey::Moved
                }
                None => MenuKey::Ignored,
            },
        }
    }

    fn main_key(&mut self, key: &str, ch: Option<&str>, now: Instant) -> MenuKey {
        if key == "escape" {
            return MenuKey::Close;
        }
        let none = self.selected >= self.items.len();
        let to = moved(&self.items, self.selected, key).or_else(|| {
            if key == "enter" || key == "space" {
                return None;
            }
            typed_row(&mut self.typed, &self.items, self.selected, ch, now)
        });
        if let Some(to) = to {
            self.selected = to;
            self.close_sub();
            return MenuKey::Moved;
        }
        match key {
            "enter" | "space" if none => MenuKey::Ignored,
            "right" | "enter" if self.open_sub(self.selected, true) => MenuKey::Moved,
            "enter" => chosen(self.items.get(self.selected)).unwrap_or(MenuKey::Close),
            "space" if self.items[self.selected].toggle => {
                chosen(self.items.get(self.selected)).unwrap_or(MenuKey::Ignored)
            }
            _ => MenuKey::Ignored,
        }
    }

    /// The menu over the whole window (a click outside closes it).
    pub fn render<V: 'static>(
        &self,
        theme: &Theme,
        viewport: Size<Pixels>,
        hooks: Hooks<V>,
        cx: &mut Context<V>,
    ) -> AnyElement {
        let t = *theme;
        let slot = hooks.slot;
        let vp = (f32::from(viewport.width), f32::from(viewport.height));
        let main = place(
            (f32::from(self.at.x), f32::from(self.at.y)),
            menu_w(),
            list_h(&self.items),
            vp,
        );
        let sub_rect = self.open.map(|o| {
            // Level with its row as the menu is scrolled, and beside the menu when the row is
            // scrolled out of it.
            let top = (row_top(&self.items, o) + f32::from(self.scroll.offset().y))
                .clamp(pad(), (main.h - row_h()).max(pad()));
            sub_place(main, top, sub_w(), list_h(self.sub_items()), vp)
        });
        let selected = (!self.in_sub).then_some(self.selected);
        let list = rows(
            &t,
            &List {
                rect: main,
                items: &self.items,
                selected,
                open: self.open,
                scroll: &self.scroll,
                sub: sub_rect,
                id: "menu",
                is_sub: false,
            },
            hooks,
            cx,
        );
        let mut rects = vec![main];
        let mut sub_list = None;
        if let Some(rect) = sub_rect {
            rects.push(rect);
            sub_list = Some(rows(
                &t,
                &List {
                    rect,
                    items: self.sub_items(),
                    selected: self.in_sub.then_some(self.sub_selected),
                    open: None,
                    scroll: &self.sub_scroll,
                    sub: None,
                    id: "submenu",
                    is_sub: true,
                },
                hooks,
                cx,
            ));
        }
        // The menu deferred above any open header dropdown (`dropdown::OVERLAY_PRIORITY`); its
        // backdrop at every popover's (under Flatten and Cancel all, `crate::popover`). Deferred
        // draws of one priority paint (and take the pointer) in the order they are added: the
        // submenu goes last, so where it overlaps the menu (flipped left in a narrow window) it
        // is on top.
        let root = div()
            .absolute()
            .size_full()
            .child(
                gpui::deferred(
                    // A press anywhere else closes the menu and does nothing else
                    // (`crate::popover`): it occludes, and stops the press.
                    div()
                        .id("menu-backdrop")
                        .absolute()
                        .size_full()
                        .occlude()
                        .on_any_mouse_down(cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            let p = (f32::from(ev.position.x), f32::from(ev.position.y));
                            if let Some(d) = crate::popover::outside_click(true, p, &rects) {
                                if d.consume {
                                    cx.stop_propagation();
                                }
                                crate::popover::mark_dismissing();
                                *slot(this) = None;
                                cx.notify();
                            }
                        })),
                )
                .with_priority(crate::dropdown::BACKDROP_PRIORITY),
            )
            .child(gpui::deferred(list).with_priority(crate::dropdown::OVERLAY_PRIORITY));
        match sub_list {
            Some(s) => {
                root.child(gpui::deferred(s).with_priority(crate::dropdown::OVERLAY_PRIORITY))
            }
            None => root,
        }
        .into_any_element()
    }
}

/// The row typing goes to.
fn typed_row(
    typed: &mut TypeAhead,
    items: &[MenuItem],
    from: usize,
    ch: Option<&str>,
    now: Instant,
) -> Option<usize> {
    typed.find(ch?, now, Some(from), items.len(), |i| {
        items[i].selectable().then_some(items[i].label.as_str())
    })
}

/// A list's height: its rows, padding and border.
pub fn list_h(items: &[MenuItem]) -> f32 {
    items.iter().map(MenuItem::height).sum::<f32>() + 2.0 * pad() + 2.0
}

/// Row `i`'s top, from the list's top.
fn row_top(items: &[MenuItem], i: usize) -> f32 {
    pad() + items.iter().take(i).map(MenuItem::height).sum::<f32>()
}

/// Where a menu of width `w` (narrower in a narrow window) and height `h` goes, its corner at
/// `at`: inside the window, `edge()` from its edges where it fits.
pub fn place(at: (f32, f32), w: f32, h: f32, (vw, vh): (f32, f32)) -> Rect {
    let w = w.min(vw - 2.0 * edge()).max(0.0);
    let h = h.min(vh - 2.0 * edge()).max(row_h());
    let x = at.0.min(vw - w - edge()).max(0.0);
    let y = at.1.min(vh - h - edge()).max(0.0);
    Rect::new(x, y, w, h)
}

/// A submenu beside its row (`row_top` from the menu's top): to the right of the menu, or to
/// its left where the window's right edge would cut it; level with the row, moved up to fit.
pub fn sub_place(main: Rect, row_top: f32, w: f32, h: f32, (vw, vh): (f32, f32)) -> Rect {
    let w = w.min(vw - 2.0 * edge()).max(0.0);
    let right = main.x + main.w - 2.0;
    let x = if right + w <= vw - edge() {
        right
    } else {
        (main.x - w + 2.0).max(0.0)
    };
    let top = main.y + row_top - pad();
    place((x, top), w, h, (vw, vh))
}

/// One list to draw: the menu, or its submenu.
struct List<'a> {
    rect: Rect,
    items: &'a [MenuItem],
    selected: Option<usize>,
    open: Option<usize>,
    scroll: &'a ScrollHandle,
    /// The open submenu, beside this list.
    sub: Option<Rect>,
    id: &'static str,
    is_sub: bool,
}

fn rows<V: 'static>(
    t: &Theme,
    l: &List<'_>,
    hooks: Hooks<V>,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    let t = *t;
    let List {
        rect,
        items,
        selected,
        open,
        sub,
        id,
        is_sub,
        ..
    } = *l;
    let slot = hooks.slot;
    let mut list = div()
        .id("rows")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(l.scroll)
        .py_1()
        .flex()
        .flex_col();
    for (i, item) in items.iter().enumerate() {
        if item.is_sep() {
            list = list.child(div().my_1().h(px(1.0)).flex_none().bg(t.axis_line));
            continue;
        }
        if item.header {
            // Level with the rows' labels: padding, the 2 px edge, the check column and the
            // gap. An object's title in the main text, a section's name in small capitals.
            let (color, size, text) = if item.title {
                (t.text_dim, 12.0, item.label.clone())
            } else {
                (t.text_dim, 10.5, item.label.to_uppercase())
            };
            list = list.child(
                div()
                    .h(px(row_h()))
                    .flex_none()
                    .px_2()
                    .pl(crate::zoom::ui(30.0))
                    .flex()
                    .items_center()
                    .text_size(crate::zoom::ui(size))
                    .text_color(color)
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(text),
            );
            continue;
        }
        let lit = selected == Some(i) || open == Some(i);
        let label_color = if item.destructive {
            t.destructive
        } else {
            t.text_main
        };
        // Shortcut or value, then the submenu's chevron in a column every row keeps, so all
        // of them end at one edge.
        let right = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .when(!item.value.is_empty(), |d| {
                d.child(div().text_color(t.text_dim).child(item.value.clone()))
            })
            .child(match item.key.and_then(|k| crate::keycap::caps(k, &t)) {
                Some(caps) => caps,
                None => match crate::keycap::caps_of(std::slice::from_ref(&item.hint), &t)
                    .filter(|_| item.hint_cap)
                {
                    Some(cap) => cap,
                    None => div().text_color(t.text_dim).child(item.hint.clone()),
                },
            })
            .child(
                div()
                    .w(crate::zoom::ui(8.0))
                    .text_color(t.text_main)
                    .child(if item.sub.is_empty() { "" } else { "›" }),
            );
        let mark = if item.toggle {
            // A switch: a box, checked when on.
            div()
                .size(crate::zoom::ui(11.0))
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(t.control_edge)
                .rounded_sm()
                .text_size(crate::zoom::ui(10.0))
                .text_color(t.text_main)
                .child(if item.checked { "✓" } else { "" })
        } else {
            div()
                .text_color(t.text_main)
                .child(if item.checked { "✓" } else { "" })
        };
        let (cmd, toggle) = (item.cmd, item.toggle);
        let has_sub = !item.sub.is_empty();
        list = list.child(
            div()
                .id((id, i))
                .h(px(row_h()))
                .flex_none()
                .px_2()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .border_l_2()
                .border_color(if lit {
                    t.accent
                } else {
                    gpui::transparent_black()
                })
                .when(lit, |d| d.bg(t.ghost_selected))
                .child(div().w(crate::zoom::ui(12.0)).flex_none().child(mark))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(label_color)
                        .child(item.label.clone()),
                )
                .child(right.flex_none())
                .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                    let Some(m) = slot(this).as_mut() else { return };
                    let did = if is_sub {
                        if m.hover_sub(i) {
                            Hover::Changed
                        } else {
                            Hover::Same
                        }
                    } else {
                        let p = (f32::from(ev.position.x), f32::from(ev.position.y));
                        m.hover_at(i, p, sub)
                    };
                    match did {
                        Hover::Changed => cx.notify(),
                        Hover::Same => {}
                        Hover::Wait(token) => cx
                            .spawn(async move |this, cx| {
                                cx.background_executor().timer(AIM).await;
                                let _ = this.update(cx, |this, cx| {
                                    if slot(this).as_mut().is_some_and(|m| m.expire(token)) {
                                        cx.notify();
                                    }
                                });
                            })
                            .detach(),
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        if has_sub {
                            // A submenu's row opens it; it runs nothing.
                            if let Some(m) = slot(this).as_mut() {
                                m.open_sub(i, false);
                            }
                            cx.notify();
                            return;
                        }
                        let Some(cmd) = cmd else { return };
                        if toggle {
                            if let Some(m) = slot(this).as_mut() {
                                m.click(i, is_sub);
                            }
                            (hooks.switch)(this, cmd, window, cx);
                        } else {
                            *slot(this) = None;
                            crate::popover::mark_moved_under_pointer();
                            (hooks.run)(this, cmd, window, cx);
                        }
                        cx.notify();
                    }),
                ),
        );
    }
    // More below what shows.
    let more = list_h(items) + f32::from(l.scroll.offset().y) > rect.h + 1.0;
    div()
        .id(id)
        .occlude()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w))
        .h(px(rect.h))
        .flex()
        .flex_col()
        .bg(t.panel)
        .border_1()
        .border_color(t.axis_line)
        .rounded_md()
        .text_size(crate::zoom::ui(12.0))
        .child(list)
        .when(more, |d| {
            d.child(crate::popover::bottom_fade(t.panel).rounded_b_md())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    fn menu(items: Vec<MenuItem>) -> Menu {
        Menu::new(point(px(0.0), px(0.0)), items)
    }

    #[test]
    fn keys_skip_separators_and_headers_and_run_the_selection() {
        let mut m = menu(vec![
            MenuItem::header("Stop 2 @ 7562.00"),
            MenuItem::of(Command::ClosePane, false),
            MenuItem::sep(),
            MenuItem::of(Command::NewTab, false),
        ]);
        assert_eq!(
            m.selected, 1,
            "starts on the first command, past the header"
        );
        assert_eq!(m.key("down"), MenuKey::Moved);
        assert_eq!(m.selected, 3);
        assert_eq!(m.key("down"), MenuKey::Moved);
        assert_eq!(m.selected, 1, "wraps, skipping separators and the header");
        assert_eq!(m.key("up"), MenuKey::Moved);
        assert_eq!(m.key("enter"), MenuKey::Run(Command::NewTab));
        assert_eq!(m.key("escape"), MenuKey::Close);
        assert_eq!(m.key("x"), MenuKey::Ignored);
        assert_eq!(
            MenuItem::of(Command::ReopenTab, false).label,
            "Reopen closed tab or pane"
        );
    }

    fn with_sub() -> Menu {
        menu(vec![
            MenuItem::of(Command::Studies, false),
            MenuItem::submenu(
                "Link",
                "A",
                vec![
                    MenuItem::header("Group"),
                    MenuItem::of(Command::SetLink(None), false),
                    MenuItem::of(Command::SetLink(Some(0)), true),
                ],
            ),
            MenuItem::of(Command::Palette, false),
        ])
    }

    #[test]
    fn right_or_enter_opens_a_submenu_and_left_or_escape_closes_it() {
        let mut m = with_sub();
        assert_eq!(m.key("right"), MenuKey::Ignored, "not a submenu row");
        m.key("down");
        assert_eq!(m.key("right"), MenuKey::Moved);
        assert_eq!(
            (m.open, m.in_sub, m.sub_selected),
            (Some(1), true, 2),
            "on the checked row"
        );
        assert_eq!(m.key("down"), MenuKey::Moved);
        assert_eq!(m.sub_selected, 1, "wraps past the header");
        assert_eq!(m.key("enter"), MenuKey::Run(Command::SetLink(None)));
        assert_eq!(m.key("left"), MenuKey::Moved);
        assert_eq!((m.open, m.in_sub, m.selected), (None, false, 1));
        assert_eq!(m.key("enter"), MenuKey::Moved, "Enter opens it too");
        assert!(m.in_sub);
        assert_eq!(m.key("escape"), MenuKey::Moved, "Esc steps back out first");
        assert_eq!(m.key("escape"), MenuKey::Close);
    }

    #[test]
    fn an_object_menu_opens_with_nothing_selected() {
        let mut m = menu(vec![
            MenuItem::title("Stop 2 @ 7562.00"),
            MenuItem::of(Command::NewTab, false),
            MenuItem::sep(),
            MenuItem::of(Command::ClosePane, false),
        ])
        .unselected();
        assert_eq!(
            m.key("enter"),
            MenuKey::Ignored,
            "a stray Enter runs nothing"
        );
        assert_eq!(m.key("down"), MenuKey::Moved);
        assert_eq!(m.selected, 1, "↓: the first row");
        let mut m = menu(vec![
            MenuItem::title("x"),
            MenuItem::of(Command::NewTab, false),
            MenuItem::of(Command::ClosePane, false),
        ])
        .unselected();
        m.key("up");
        assert_eq!(m.selected, 2, "↑: the last row");
    }

    #[test]
    fn a_submenu_closed_by_left_opens_again_on_the_pointer() {
        let mut m = with_sub();
        m.hover(1);
        m.key("right");
        m.key("left");
        assert_eq!(m.open, None);
        assert!(m.hover(1), "the pointer moving on its row opens it again");
        assert_eq!(m.open, Some(1));
    }

    #[test]
    fn hover_opens_and_closes_submenus() {
        let mut m = with_sub();
        assert!(m.hover(1));
        assert_eq!((m.open, m.in_sub), (Some(1), false));
        assert!(m.hover_sub(2));
        assert!(m.in_sub);
        assert!(!m.hover_sub(0), "a header is never selected");
        assert_eq!(m.key("enter"), MenuKey::Run(Command::SetLink(Some(0))));
        assert!(m.hover(2));
        assert_eq!(m.open, None, "another row closes it");
        assert!(!m.hover(2), "nothing changed");
    }

    #[test]
    fn submenus_are_one_level_deep() {
        let inner = MenuItem::submenu("Inner", "", vec![MenuItem::of(Command::NewTab, false)]);
        let outer = MenuItem::submenu("Outer", "", vec![inner, MenuItem::of(Command::Open, false)]);
        assert_eq!(outer.sub.len(), 1);
        assert!(outer.sub.iter().all(|i| i.sub.is_empty()));
    }

    #[test]
    fn a_submenu_flips_left_at_the_right_edge_and_stays_in_the_window() {
        let vp = (1000.0, 600.0);
        let main = place((100.0, 100.0), MENU_W_100, 200.0, vp);
        let s = sub_place(main, 30.0, SUB_W_100, 120.0, vp);
        assert!(s.x >= main.x + main.w - 2.0, "right of the menu");
        assert_eq!(s.y, main.y + 30.0 - PAD_100, "level with its row");
        let main = place((900.0, 100.0), MENU_W_100, 200.0, vp);
        assert!(main.x + main.w <= vp.0, "the menu itself stays in");
        let s = sub_place(main, 30.0, SUB_W_100, 120.0, vp);
        assert!(s.x + s.w <= main.x + 2.0, "flipped to the left");
        // Near the bottom: moved up to fit.
        let s = sub_place(main, 180.0, SUB_W_100, 300.0, (1000.0, 400.0));
        assert!(s.y + s.h <= 400.0 - EDGE_100);
        // A narrow window: nothing outside it.
        let vp = (300.0, 400.0);
        let main = place((250.0, 10.0), MENU_W_100, 200.0, vp);
        let s = sub_place(main, 10.0, SUB_W_100, 100.0, vp);
        for r in [main, s] {
            assert!(r.x >= 0.0 && r.x + r.w <= vp.0, "{r:?}");
        }
    }
    fn at_key(m: &mut Menu, key: &str, ch: Option<&str>) -> MenuKey {
        m.key_at(key, ch, Instant::now())
    }

    #[test]
    fn home_end_pages_and_letters_move_over_the_rows() {
        let mut items: Vec<MenuItem> = (0..20)
            .map(|i| MenuItem::named(&format!("Row {i}"), Command::NewTab, false))
            .collect();
        items.insert(0, MenuItem::header("Name"));
        items.insert(11, MenuItem::sep());
        items.push(MenuItem::named("Zoom", Command::Palette, false));
        let last = items.len() - 1;
        let mut m = menu(items);
        assert_eq!(m.key("end"), MenuKey::Moved);
        assert_eq!(m.selected, last);
        m.key("pagedown");
        assert_eq!(m.selected, last, "a page stops at the end");
        m.key("home");
        assert_eq!(m.selected, 1, "past the name");
        m.key("pagedown");
        assert_eq!(m.selected, 9);
        m.key("pagedown");
        assert_eq!(m.selected, 18, "eight rows, the divider not counted");
        m.key("pageup");
        assert_eq!(m.selected, 9);
        assert_eq!(at_key(&mut m, "z", Some("z")), MenuKey::Moved);
        assert_eq!(m.selected, last);
        assert_eq!(at_key(&mut m, "q", Some("q")), MenuKey::Ignored);
        assert_eq!(m.key("space"), MenuKey::Ignored, "only a switch");
    }

    /// Enter and Space flip a switch with the menu open; a pick or an action closes it.
    #[test]
    fn a_switch_runs_without_closing() {
        let mut m = menu(vec![
            MenuItem::of(Command::DomTrail, false).switch(),
            MenuItem::of(Command::NewTab, true),
        ]);
        assert_eq!(m.key("enter"), MenuKey::Switch(Command::DomTrail));
        assert_eq!(m.key("space"), MenuKey::Switch(Command::DomTrail));
        m.key("down");
        assert_eq!(m.key("enter"), MenuKey::Run(Command::NewTab));
    }

    /// Rows read again: the highlight and the open submenu stay on their rows, and an order
    /// section's stay as offered.
    #[test]
    fn rows_read_again_keep_the_place() {
        let sub = |trail: bool, extra: bool| {
            let mut v = vec![MenuItem::of(Command::Palette, false)];
            if extra {
                v.insert(0, MenuItem::of(Command::Studies, false));
            }
            v.push(MenuItem::of(Command::DomTrail, trail).switch());
            MenuItem::submenu("Show", "", v)
        };
        let order = MenuItem::named("Buy limit", Command::ClosePane, false);
        let mut m = menu(vec![
            order,
            MenuItem::of(Command::NewTab, false),
            sub(false, false),
        ]);
        m.kept = 1;
        m.open_sub(2, true);
        m.sub_selected = 1;
        // A row more above it, and one more inside.
        m.set_items(vec![
            MenuItem::of(Command::ReopenTab, false),
            MenuItem::of(Command::NewTab, false),
            sub(true, true),
        ]);
        assert_eq!(m.items[0].label, "Buy limit");
        assert_eq!((m.selected, m.open, m.in_sub), (3, Some(3), true));
        let i = &m.sub_items()[m.sub_selected];
        assert_eq!((i.cmd, i.checked), (Some(Command::DomTrail), true));
        // The submenu gone: closed, the keys back in the menu on a row there is.
        m.set_items(vec![MenuItem::of(Command::NewTab, false)]);
        assert_eq!((m.open, m.in_sub, m.selected), (None, false, 1));
    }

    /// On the way to the open submenu the rows crossed don't take over; stopping, or turning
    /// away, does.
    #[test]
    fn a_diagonal_move_reaches_the_submenu() {
        let sub = Rect {
            x: 200.0,
            y: 100.0,
            w: 150.0,
            h: 200.0,
        };
        assert!(toward((100.0, 110.0), (150.0, 160.0), sub));
        assert!(
            !toward((100.0, 110.0), (110.0, 260.0), sub),
            "straight down"
        );
        assert!(!toward((100.0, 110.0), (90.0, 120.0), sub), "away");
        // A submenu flipped to the left.
        let left = Rect { x: 0.0, ..sub };
        assert!(toward((250.0, 110.0), (200.0, 160.0), left));
        assert!(!toward((250.0, 110.0), (260.0, 120.0), left));

        let mut m = with_sub();
        assert_eq!(m.hover_at(1, (100.0, 110.0), None), Hover::Changed);
        assert_eq!(m.open, Some(1));
        let Hover::Wait(a) = m.hover_at(2, (150.0, 140.0), Some(sub)) else {
            panic!("waits");
        };
        assert_eq!((m.open, m.selected), (Some(1), 1));
        let Hover::Wait(b) = m.hover_at(2, (170.0, 150.0), Some(sub)) else {
            panic!("closer: waits anew");
        };
        assert!(!m.expire(a), "the first wait is over");
        assert_eq!(m.hover_at(2, (170.0, 150.0), Some(sub)), Hover::Same);
        assert!(m.expire(b), "it stopped there");
        assert_eq!((m.open, m.selected), (None, 2));
        // Reached: no wait left to take it away.
        m.hover_at(1, (100.0, 110.0), None);
        let Hover::Wait(c) = m.hover_at(2, (150.0, 140.0), Some(sub)) else {
            panic!("waits");
        };
        assert!(m.hover_sub(1));
        assert!(!m.expire(c));
        assert_eq!((m.open, m.in_sub), (Some(1), true));
        // Turning away takes the row at once.
        m.hover_at(1, (100.0, 110.0), Some(sub));
        assert_eq!(m.hover_at(2, (101.0, 290.0), Some(sub)), Hover::Changed);
        assert_eq!(m.open, None);
    }
}
