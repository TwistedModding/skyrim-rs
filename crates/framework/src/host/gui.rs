// Copyright (c) 2026 TwistedModding. SPDX-License-Identifier: MPL-2.0-no-copyleft-exception
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
// This Source Code Form is "Incompatible With Secondary Licenses", as defined by the Mozilla Public License, v. 2.0.
//! The overlay's one window, in the look of the game's journal: a row of tabs across the top, Mods,
//! Plugins (the framework plugins with their version, file and state, buttons that reload, unload
//! and load each, the files the host did not load and a rescan of the folder), Legacy plugins (the SKSE plugins in `Data\SKSE\Plugins`) and Settings (every hotkey,
//! set by capturing the next key pressed or unbound, and the capture rule) and Debug (`debug`: load times, the data files, the logs,
//! the machine and the plugins' debug items). Mods has a sidebar of every plugin
//! that added a tab ([`crate::Host::add_tab`], in load order), each one's sections under it when
//! it has two or more once the mod is clicked, and the selected section beside it. A plugin's sections and HUD
//! painters draw with the plugin's own `egui` contexts ([`crate::ui`]): the window leaves the
//! selected section's rect empty and the overlay draws the plugin's meshes over it as its guest,
//! with the plugin's textures under overlay ids of their own. While a screen section
//! ([`crate::Tab::screen`]) is the selected one the window is not drawn. A plugin's debug section
//! ([`crate::Host::add_debug`]) is drawn the same way on the Debug tab's page for the plugin.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use overlay::egui::{self, Align, Layout, RichText, Sense, TextStyle, TextWrapMode, WidgetText, vec2};
use overlay::theme;

use super::owned::Owned;
use super::reload::{self, Request, Status};
use super::{HOSTED_BY, NAME, keys, plugins, refused, skse_plugins, support};
use crate::abi::{Record, Sink, read_sized, size};
use crate::settings::{self, Setting, Value};
use crate::ui::{CURSORS, RawEvent, RawFrameInput, RawFrameOutput, RawMesh, RawPlatformOutput, RawTexture, RawView, UiCallback, corners, raw_modifiers};

mod debug;

/// The host setting holding the capture rule: `focus` (the default) or `all`.
const CAPTURE: &str = "overlay.capture";
/// The host setting for the pointer Windows draws, on unless it is `false`.
const POINTER: &str = "overlay.windows-pointer";
/// The window's size until the player drags its corner, and the smallest it gets.
const DEFAULT_SIZE: egui::Vec2 = vec2(1120.0, 680.0);
const MIN_SIZE: egui::Vec2 = vec2(820.0, 500.0);
/// Space between the window's frame and its contents, and above and below the rules.
const MARGIN: egui::Margin = egui::Margin { left: 36, right: 36, top: 22, bottom: 18 };
const RULE_SPACE: f32 = 12.0;

/// One section of a plugin's tab; a `screen` one is drawn on the whole screen, without the window.
struct Section {
    owner: &'static str,
    name: String,
    screen: bool,
    draw: UiCallback,
}

static SECTIONS: Owned<Section> = Owned::new();

/// A plugin's HUD painter, or its debug section.
struct Drawn {
    owner: &'static str,
    draw: UiCallback,
}

static HUDS: Owned<Drawn> = Owned::new();
static DEBUG: Owned<Drawn> = Owned::new();

/// A plugin's verbose-log flag, kept for the life of the game, and whether its running generation
/// asked for the switch.
struct Verbose {
    owner: &'static str,
    on: &'static AtomicBool,
    shown: bool,
}

static VERBOSE: Mutex<Vec<Verbose>> = Mutex::new(Vec::new());
/// The rect this frame's window left for a plugin to draw in (none for a screen section, which has
/// no window), the plugin, and the section of its tab that goes there (its debug section for `None`).
static RESERVED: Mutex<Option<(String, Option<String>, egui::Rect)>> = Mutex::new(None);
/// The sections of one process draw in one `egui` context, alive while one of them is, so the
/// tests that add one take turns.
#[cfg(test)]
pub(super) static DRAWING: Mutex<()> = Mutex::new(());
static TEXTURES: Mutex<Textures> = Mutex::new(Textures { ids: Vec::new(), next: 0 });

/// The plugins' textures under overlay ids of their own (`TextureId::User`, never reused).
struct Textures {
    ids: Vec<(&'static str, u64, egui::TextureId)>,
    next: u64,
}

impl Textures {
    /// The overlay's id for the plugin `owner`'s texture `id`, made at its first use.
    fn id(&mut self, owner: &'static str, id: u64) -> egui::TextureId {
        if let Some((_, _, texture)) = self.ids.iter().find(|(o, i, _)| *o == owner && *i == id) {
            return *texture;
        }
        let texture = egui::TextureId::User(self.next);
        self.next += 1;
        self.ids.push((owner, id, texture));
        texture
    }

    fn free(&mut self, owner: &str, id: u64) -> Option<egui::TextureId> {
        let index = self.ids.iter().position(|(o, i, _)| *o == owner && *i == id)?;
        Some(self.ids.swap_remove(index).2)
    }

    fn remove_owner(&mut self, owner: &str) -> Vec<egui::TextureId> {
        let (gone, kept): (Vec<_>, Vec<_>) = core::mem::take(&mut self.ids).into_iter().partition(|(o, _, _)| *o == owner);
        self.ids = kept;
        gone.into_iter().map(|(_, _, texture)| texture).collect()
    }
}

/// Runs a plugin's section or HUD painter over `input` and gathers what it drew, with its texture
/// ids made the overlay's, and its platform output.
fn paint(owner: &'static str, draw: &UiCallback, input: &RawFrameInput) -> (overlay::Painted, Option<RawPlatformOutput>) {
    let drawn = RefCell::new(overlay::Painted::default());
    let mut textures = TEXTURES.lock().unwrap_or_else(PoisonError::into_inner);
    let textures = RefCell::new(&mut *textures);
    let mut platform = None;
    let mut mesh = |m: *const RawMesh| {
        let Some(m) = (unsafe { read_sized(m) }) else { return };
        let texture = textures.borrow_mut().id(owner, m.texture);
        drawn.borrow_mut().primitives.push(unsafe { m.to_primitive(texture) });
    };
    let mut set = |t: *const RawTexture| {
        let Some(t) = (unsafe { read_sized(t) }) else { return };
        let texture = textures.borrow_mut().id(owner, t.id);
        drawn.borrow_mut().textures.push(texture, unsafe { t.to_delta() });
    };
    let mut free = |id: u64| {
        if let Some(texture) = textures.borrow_mut().free(owner, id) {
            drawn.borrow_mut().textures.free(texture);
        }
    };
    let mut keep = |p: *const RawPlatformOutput| platform = unsafe { read_sized(p) };
    let output = RawFrameOutput { size: size::<RawFrameOutput<'_>>(), meshes: Sink::new(&mut mesh), textures: Sink::new(&mut set), freed: Sink::new(&mut free), platform: Sink::new(&mut keep) };
    (draw.call)(draw.ctx, input, &raw const output);
    (drawn.into_inner(), platform)
}
/// Each plugin's tab title.
static TITLES: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Mods,
    Plugins,
    Legacy,
    Settings,
    Debug,
}

const TABS: [(Tab, &str); 5] = [(Tab::Mods, "Mods"), (Tab::Plugins, "Plugins"), (Tab::Legacy, "Legacy plugins"), (Tab::Settings, "Settings"), (Tab::Debug, "Debug")];

/// The selected tab, the selected mod (the first while `None`), each mod's selected section, by
/// name, so a reloaded generation finds its own again, the mods expanded in the sidebar and the window's size.
struct Shown {
    tab: Tab,
    plugin: Option<String>,
    sections: Vec<(String, String)>,
    expanded: Vec<String>,
    size: egui::Vec2,
}

static SHOWN: Mutex<Shown> = Mutex::new(Shown { tab: Tab::Mods, plugin: None, sections: Vec::new(), expanded: Vec::new(), size: DEFAULT_SIZE });

/// A plugin's tab as the sidebar lists it.
struct Mod {
    owner: String,
    title: String,
    sections: Vec<String>,
}

pub(super) fn set_title(owner: &'static str, title: &str) {
    let mut titles = TITLES.lock().unwrap_or_else(PoisonError::into_inner);
    match titles.iter_mut().find(|(o, _)| *o == owner) {
        Some(entry) => title.clone_into(&mut entry.1),
        None => titles.push((owner, title.to_owned())),
    }
}

pub(super) fn add_section(owner: &'static str, name: &str, draw: UiCallback) {
    SECTIONS.add(owner, Section { owner, name: name.to_owned(), screen: false, draw });
}

pub(super) fn add_screen(owner: &'static str, name: &str, draw: UiCallback) {
    SECTIONS.add(owner, Section { owner, name: name.to_owned(), screen: true, draw });
}

pub(super) fn add_hud(owner: &'static str, draw: UiCallback) {
    HUDS.add(owner, Drawn { owner, draw });
}

/// Adds the plugin's debug section; false, with `draw` dropped, when it has one.
pub(super) fn add_debug(owner: &'static str, draw: UiCallback) -> bool {
    let first = !DEBUG.owners().contains(&owner);
    if first {
        DEBUG.add(owner, Drawn { owner, draw });
    }
    first
}

/// The host setting holding a plugin's verbose-log switch.
fn verbose_key(owner: &str) -> String {
    format!("verbose.{owner}")
}

/// The plugin's verbose-log flag, with its switch on the Debug tab from now on. The flag starts
/// as the host's settings hold it, off when they hold none.
pub(super) fn verbose(owner: &'static str) -> &'static AtomicBool {
    let mut all = VERBOSE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(v) = all.iter_mut().find(|v| v.owner == owner) {
        v.shown = true;
        return v.on;
    }
    let stored = settings::get(NAME, &verbose_key(owner)).and_then(|s| bool::from_setting(&s)).unwrap_or(false);
    let on: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(stored)));
    all.push(Verbose { owner, on, shown: true });
    on
}

/// Switches a plugin's verbose log and keeps the choice in the host's settings.
pub(super) fn set_verbose(owner: &str, on: bool) {
    if let Some(v) = VERBOSE.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|v| v.owner == owner) {
        v.on.store(on, Ordering::Relaxed);
    }
    settings::set(NAME, &verbose_key(owner), Setting::Bool(on));
}

/// A plugin with debug items, as the Debug tab lists it.
struct DebugItems {
    owner: &'static str,
    title: String,
    verbose: Option<&'static AtomicBool>,
    section: bool,
}

/// Every plugin whose running generation asked for a verbose-log switch or added a debug section,
/// in load order.
fn debug_items() -> Vec<DebugItems> {
    let sections = DEBUG.owners();
    let switches: Vec<(&'static str, &'static AtomicBool)> = VERBOSE.lock().unwrap_or_else(PoisonError::into_inner).iter().filter(|v| v.shown).map(|v| (v.owner, v.on)).collect();
    let mut owners: Vec<&'static str> = Vec::new();
    for owner in switches.iter().map(|(o, _)| *o).chain(sections.iter().copied()) {
        if !owners.contains(&owner) {
            owners.push(owner);
        }
    }
    let loaded = plugins();
    owners.sort_by_key(|o| loaded.iter().position(|p| p.name == *o));
    owners.into_iter().map(|owner| DebugItems { owner, title: title_of(owner), verbose: switches.iter().find(|(o, _)| *o == owner).map(|(_, on)| *on), section: sections.contains(&owner) }).collect()
}

/// Puts the window, the selected section and every plugin's HUD painters on the overlay.
pub(super) fn install() {
    overlay::add(draw);
    overlay::on_guest(draw_section);
    overlay::on_hud(draw_hud);
}

/// The overlay's HUD callback: every plugin's painter in registration order, on the whole screen.
fn draw_hud(input: &overlay::HudInput) -> overlay::Painted {
    let screen = input.view.screen();
    let view = RawView { camera: input.view.camera(), screen: corners(screen) };
    let raw = RawFrameInput { rect: view.screen, screen: [screen.width(), screen.height()], pixels_per_point: input.pixels_per_point, time: input.time, view, ..RawFrameInput::base() };
    let mut all = overlay::Painted::default();
    HUDS.each_mut(|hud| {
        let (drawn, _) = paint(hud.owner, &hud.draw, &raw);
        all.primitives.extend(drawn.primitives);
        all.textures.append(drawn.textures);
    });
    all
}

/// The overlay's guest: the plugin's section in the rect the window left for it this frame.
fn draw_section(input: &overlay::GuestInput) -> Option<overlay::GuestOutput> {
    let (owner, section, rect) = RESERVED.lock().unwrap_or_else(PoisonError::into_inner).take()?;
    let events: Vec<RawEvent> = input.events.iter().filter_map(RawEvent::new).collect();
    let raw = RawFrameInput {
        rect: corners(rect),
        screen: [input.screen.width(), input.screen.height()],
        pixels_per_point: input.pixels_per_point,
        time: input.time,
        events: events.as_ptr(),
        len: events.len(),
        modifiers: raw_modifiers(input.modifiers),
        focused: input.focused,
        view: RawView { camera: core::ptr::null(), screen: corners(input.screen) },
        ..RawFrameInput::base()
    };
    let screen = section.as_ref().is_some_and(|name| is_screen(&owner, name));
    let mut drawn = None;
    let mut draw = |of: &'static str, f: &UiCallback| {
        if drawn.is_none() && of == owner {
            drawn = Some(paint(of, f, &raw));
        }
    };
    match &section {
        Some(name) => SECTIONS.each_mut(|s| {
            if s.name == *name {
                draw(s.owner, &s.draw);
            }
        }),
        None => DEBUG.each_mut(|d| draw(d.owner, &d.draw)),
    }
    let (painted, platform) = drawn?;
    let (wants_pointer, wants_keyboard) = platform.as_ref().map_or((false, false), |p| (p.wants_pointer, p.wants_keyboard));
    let cursor = platform.and_then(|p| CURSORS.get(p.cursor as usize).copied()).unwrap_or_default();
    Some(overlay::GuestOutput { rect, painted, wants_pointer, wants_keyboard, screen, cursor })
}

pub(super) fn show_tab(owner: &'static str) {
    select(Tab::Mods, Some(owner.to_owned()), None);
    overlay::set_open(true);
}

pub(super) fn show_section(owner: &'static str, section: &str) {
    select(Tab::Mods, Some(owner.to_owned()), Some(section.to_owned()));
    overlay::set_open(true);
}

/// Drops a plugin's tab, HUD painters and debug items, frees its textures after the next frame,
/// and returns how many sections, painters and debug items (the section and the verbose-log
/// switch, whose flag stays as it is for the next generation) it had.
pub(super) fn remove(owner: &str) -> (usize, usize, usize) {
    TITLES.lock().unwrap_or_else(PoisonError::into_inner).retain(|(o, _)| *o != owner);
    overlay::free_textures(TEXTURES.lock().unwrap_or_else(PoisonError::into_inner).remove_owner(owner));
    let switch = VERBOSE.lock().unwrap_or_else(PoisonError::into_inner).iter_mut().find(|v| v.owner == owner).is_some_and(|v| core::mem::take(&mut v.shown));
    (SECTIONS.remove_owner(owner), HUDS.remove_owner(owner), DEBUG.remove_owner(owner) + usize::from(switch))
}

fn title_of(owner: &str) -> String {
    TITLES.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|(o, _)| *o == owner).map_or_else(|| owner.to_owned(), |(_, t)| t.clone())
}

fn mods() -> Vec<Mod> {
    let mut sections: Vec<(&'static str, String)> = Vec::new();
    SECTIONS.each(|s| {
        sections.push((s.owner, s.name.clone()));
        true
    });
    plugins()
        .iter()
        .filter_map(|p| {
            let names: Vec<String> = sections.iter().filter(|(o, _)| *o == p.name).map(|(_, n)| n.clone()).collect();
            (!names.is_empty()).then(|| Mod { owner: p.name.clone(), title: title_of(&p.name), sections: names })
        })
        .collect()
}

/// The selected tab, and the selected mod's index and its selected section's (none while no mod has a tab).
fn selection(mods: &[Mod]) -> (Tab, Option<(usize, usize)>) {
    let shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let index = shown.plugin.as_ref().and_then(|p| mods.iter().position(|m| m.owner == *p)).unwrap_or(0);
    let selected = mods.get(index).map(|m| (index, shown.sections.iter().find(|(o, _)| *o == m.owner).and_then(|(_, name)| m.sections.iter().position(|n| n == name)).unwrap_or(0)));
    (shown.tab, selected)
}

/// Whether the plugin `owner`'s section `name` is a screen section.
fn is_screen(owner: &str, name: &str) -> bool {
    let mut screen = false;
    SECTIONS.each(|s| {
        let found = s.owner == owner && s.name == name;
        screen = found && s.screen;
        !found
    });
    screen
}

/// Selects `tab` and, when given, the mod `plugin`, shown expanded, and its `section` (the one selected before when `None`).
fn select(tab: Tab, plugin: Option<String>, section: Option<String>) {
    let mut shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if let (Some(owner), Some(section)) = (&plugin, section) {
        shown.sections.retain(|(o, _)| o != owner);
        shown.sections.push((owner.clone(), section));
    }
    if let Some(owner) = plugin {
        if !shown.expanded.contains(&owner) {
            shown.expanded.push(owner.clone());
        }
        shown.plugin = Some(owner);
    }
    shown.tab = tab;
}

/// The pages `SkyrimRs gui` numbers: each mod's sections (Mods itself while no mod has a tab), then
/// the other tabs; each with whether it is shown, and what selects it.
#[allow(clippy::type_complexity)]
fn page_list() -> Vec<(String, bool, (Tab, Option<String>, Option<String>))> {
    let mods = mods();
    let (tab, selected) = selection(&mods);
    let mut pages = Vec::new();
    if mods.is_empty() {
        pages.push(("Mods".to_owned(), tab == Tab::Mods, (Tab::Mods, None, None)));
    }
    for (i, m) in mods.iter().enumerate() {
        for (j, s) in m.sections.iter().enumerate() {
            pages.push((format!("{} / {s}", m.title), tab == Tab::Mods && selected == Some((i, j)), (Tab::Mods, Some(m.owner.clone()), Some(s.clone()))));
        }
    }
    pages.extend(TABS[1..].iter().map(|(t, title)| ((*title).to_owned(), tab == *t, (*t, None, None))));
    pages
}

/// Every page as `SkyrimRs gui` numbers them, and whether it is shown.
pub(super) fn pages() -> Vec<(String, bool)> {
    page_list().into_iter().map(|(title, shown, _)| (title, shown)).collect()
}

/// Selects page `n` of [`pages`]; false when there is none.
pub(super) fn show_page(n: usize) -> bool {
    match page_list().into_iter().nth(n) {
        Some((_, _, (tab, plugin, section))) => {
            select(tab, plugin, section);
            true
        }
        None => false,
    }
}

pub(super) fn select_settings() {
    select(Tab::Settings, None, None);
}

fn focus_capture() -> bool {
    settings::get(NAME, CAPTURE).and_then(|s| String::from_setting(&s)).is_none_or(|v| v != "all")
}

/// Sets the overlay's capture rule from the host's settings, where it is written when missing.
pub(super) fn apply_capture() {
    let focus = focus_capture();
    if settings::get(NAME, CAPTURE).is_none() {
        settings::set(NAME, CAPTURE, Setting::Text("focus".to_owned()));
    }
    overlay::set_capture(if focus { overlay::Capture::Focus } else { overlay::Capture::All });
}

fn windows_pointer() -> bool {
    settings::get(NAME, POINTER).and_then(|s| bool::from_setting(&s)).unwrap_or(true)
}

pub(super) fn apply_pointer() {
    overlay::set_windows_pointer(windows_pointer());
}

pub(super) fn hosted_by() -> &'static str {
    HOSTED_BY.get().copied().unwrap_or("an unknown loader")
}

/// A packed plugin version (`major << 24 | minor << 16 | build << 4 | sub`) as `1.28.0`, with the sub when it is not 0.
pub(super) fn version_text(packed: u32) -> String {
    let [major, minor, build, sub] = skse::runtime::unpack(packed);
    if sub == 0 { format!("{major}.{minor}.{build}") } else { format!("{major}.{minor}.{build}.{sub}") }
}

/// A framework plugin, or a file the host did not load, as the Plugins tab lists it.
pub(super) struct PluginRow {
    pub name: String,
    pub version: String,
    pub file: String,
    pub status: String,
    /// Why it is not running, empty while it is.
    pub reason: String,
    /// The plugin's state; `None` for a file the host did not load.
    pub state: Option<Status>,
    pub runs_on: String,
    pub runs_on_hover: String,
}

pub(super) fn plugin_rows() -> Vec<PluginRow> {
    let generations = reload::generations();
    let mut rows: Vec<PluginRow> = plugins()
        .iter()
        .map(|p| {
            let (generation, state) = generations.iter().find(|g| g.0 == p.name).map_or((1, Status::Running), |g| (g.1, g.2));
            let (status, reason) = match (state, generation) {
                (Status::Stopped, _) => ("Stopped".to_owned(), "its load returned false".to_owned()),
                (Status::Unloaded, _) => ("Unloaded".to_owned(), "unloaded from this menu or the console; Load starts it again from its file".to_owned()),
                (Status::Running, 1) => ("Running".to_owned(), String::new()),
                (Status::Running, 2) => ("Running, reloaded once".to_owned(), String::new()),
                (Status::Running, n) => (format!("Running, reloaded {} times", n - 1), String::new()),
            };
            let (runs_on, runs_on_hover) = support::summary(&p.file);
            PluginRow { name: p.name.clone(), version: p.version.clone(), file: p.file.clone(), status, reason, state: Some(state), runs_on, runs_on_hover }
        })
        .collect();
    rows.extend(refused().into_iter().map(|(file, reason)| {
        let (runs_on, runs_on_hover) = support::summary(&file);
        let reason = support::refused_here(&file).unwrap_or(reason);
        PluginRow { name: String::new(), version: String::new(), file, status: "Not loaded".to_owned(), reason, state: None, runs_on, runs_on_hover }
    }));
    rows
}

fn dim(text: impl Into<String>) -> RichText {
    RichText::new(text).color(theme::DIM)
}

fn warn(ui: &egui::Ui, text: impl Into<String>) -> RichText {
    RichText::new(text).color(ui.visuals().warn_fg_color)
}

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text.to_uppercase()).text_style(TextStyle::Heading).size(22.0));
    ui.separator();
    ui.add_space(4.0);
}

/// The row of tab names, centred, the selected one white between the journal's arrows; the gaps
/// narrow when the window is. Returns the one clicked.
#[allow(clippy::cast_precision_loss)]
fn tab_row(ui: &mut egui::Ui, selected: Tab) -> Option<Tab> {
    let galleys: Vec<_> = TABS.iter().map(|(_, n)| WidgetText::from(n.to_uppercase()).into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Heading)).collect();
    let pad = vec2(26.0, 4.0);
    let names = galleys.iter().map(|g| g.size().x + 2.0 * pad.x).sum::<f32>();
    let gaps = (TABS.len() - 1) as f32;
    let gap = ((ui.available_width() - names) / gaps).clamp(4.0, 30.0);
    let total = names + gap * gaps;
    let mut clicked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.add_space(((ui.available_width() - total) / 2.0).max(0.0));
        for ((tab, _), galley) in TABS.iter().zip(galleys) {
            let (rect, response) = ui.allocate_exact_size(galley.size() + 2.0 * pad, Sense::click());
            let on = *tab == selected;
            let color = if on || response.hovered() { theme::TEXT } else { theme::DIM };
            let painter = ui.painter();
            if on {
                let (y, stroke) = (rect.center().y, egui::Stroke::new(1.5, color));
                let (l, r) = (rect.left() + 4.0, rect.right() - 4.0);
                painter.add(egui::Shape::convex_polygon(vec![egui::pos2(l, y), egui::pos2(l + 10.0, y - 7.0), egui::pos2(l + 10.0, y + 7.0)], egui::Color32::TRANSPARENT, stroke));
                painter.add(egui::Shape::convex_polygon(vec![egui::pos2(r, y), egui::pos2(r - 10.0, y + 7.0), egui::pos2(r - 10.0, y - 7.0)], egui::Color32::TRANSPARENT, stroke));
            }
            painter.galley(rect.min + pad, galley, color);
            if response.clicked() {
                clicked = Some(*tab);
            }
        }
    });
    clicked
}

/// One line of the sidebar across its width, white when selected, on the highlight when `marked`,
/// with an arrow that points down or right when `open` is given. Returns whether it was clicked.
fn sidebar_row(ui: &mut egui::Ui, text: &str, selected: bool, marked: bool, indent: f32, open: Option<bool>) -> bool {
    let pad = vec2(12.0 + indent, 7.0);
    let galley = WidgetText::from(text).into_galley(ui, Some(TextWrapMode::Truncate), ui.available_width() - pad.x - 10.0, TextStyle::Body);
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), galley.size().y + 2.0 * pad.y), Sense::click());
    if marked {
        ui.painter().rect_filled(rect, 0.0, theme::HIGHLIGHT);
    }
    let color = if selected || response.hovered() { theme::TEXT } else { theme::DIM };
    ui.painter().galley(rect.min + pad, galley, color);
    if let Some(open) = open {
        let center = egui::pos2(rect.left() + 14.0, rect.center().y);
        let points = if open { [vec2(-4.5, -3.0), vec2(4.5, -3.0), vec2(0.0, 4.0)] } else { [vec2(-3.0, -4.5), vec2(4.0, 0.0), vec2(-3.0, 4.5)] };
        ui.painter().add(egui::Shape::convex_polygon(points.map(|p| center + p).to_vec(), color, egui::Stroke::NONE));
    }
    response.clicked()
}

/// The Mods page: the sidebar of mods, the sections of each one clicked under it, and the selected
/// section. A click on the selected mod collapses or expands it, a click on another selects it.
fn mods_tab(ui: &mut egui::Ui, mods: &[Mod], selected: Option<(usize, usize)>) {
    let Some((index, section)) = selected else {
        ui.label(dim("No mod has added a tab. A framework plugin adds one with Host::add_tab."));
        return;
    };
    let expanded = SHOWN.lock().unwrap_or_else(PoisonError::into_inner).expanded.clone();
    egui::Panel::left("mods").resizable(false).exact_size(260.0).frame(egui::Frame::NONE.inner_margin(egui::Margin { right: 16, ..egui::Margin::ZERO })).show(ui, |ui| {
        egui::ScrollArea::vertical().id_salt("mod list").auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (i, m) in mods.iter().enumerate() {
                let has_list = m.sections.len() > 1;
                let open = has_list && expanded.contains(&m.owner);
                if sidebar_row(ui, &m.title, i == index, i == index && !open, 16.0, has_list.then_some(open)) {
                    if i == index && open {
                        SHOWN.lock().unwrap_or_else(PoisonError::into_inner).expanded.retain(|o| *o != m.owner);
                    } else {
                        select(Tab::Mods, Some(m.owner.clone()), None);
                    }
                }
                if open {
                    for (j, name) in m.sections.iter().enumerate() {
                        let shown = i == index && j == section;
                        if sidebar_row(ui, name, shown, shown, 34.0, None) {
                            select(Tab::Mods, Some(m.owner.clone()), Some(name.clone()));
                        }
                    }
                }
            }
        });
    });
    let (owner, name) = (&mods[index].owner, &mods[index].sections[section]);
    egui::CentralPanel::no_frame().frame(egui::Frame::NONE.inner_margin(egui::Margin { left: 28, right: 8, top: 4, bottom: 0 })).show(ui, |ui| {
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        *RESERVED.lock().unwrap_or_else(PoisonError::into_inner) = Some((owner.clone(), Some(name.clone()), rect));
    });
}

/// A striped table under a dim header row; each cell with its hover text, empty for none.
fn table(ui: &mut egui::Ui, id: &str, header: &[&str], rows: Vec<Vec<(RichText, String)>>) {
    egui::Grid::new(id).striped(true).spacing([36.0, 10.0]).show(ui, |ui| {
        for h in header {
            ui.label(dim(*h).small());
        }
        ui.end_row();
        for row in rows {
            for (text, hover) in row {
                let response = ui.label(text);
                if !hover.is_empty() {
                    response.on_hover_text(hover);
                }
            }
            ui.end_row();
        }
    });
}

/// The buttons of a plugin's row, each with its hover text and what it asks for.
fn plugin_buttons(name: &str, state: Status) -> Vec<(&'static str, &'static str, Request)> {
    match state {
        Status::Unloaded => vec![("Load", "Load the plugin from its file again", Request::Load(name.to_owned()))],
        Status::Running | Status::Stopped => vec![
            ("Reload", "Unload the plugin and load its file again, handing over its state", Request::Reload(name.to_owned())),
            ("Unload", "Unload the plugin until Load is clicked; it keeps its state for then", Request::Unload(name.to_owned())),
        ],
    }
}

fn plugins_tab(ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.label(dim(format!("Skyrim Runtime Extender {}, loaded by {}. Framework plugins are read from Data\\SKSE\\Plugins\\skyrim-runtime-extender.", super::VERSION, hosted_by())));
        if ui.button("Rescan folder").on_hover_text("Load the plugins added to the folder since the game started, and try the ones not loaded again").clicked() {
            reload::request(Request::Rescan);
        }
    });
    ui.add_space(RULE_SPACE);
    let rows = plugin_rows();
    if rows.is_empty() {
        ui.label(dim("No framework plugin is installed."));
        return;
    }
    egui::Grid::new("plugins").striped(true).spacing([36.0, 10.0]).show(ui, |ui| {
        for h in ["Name", "Version", "File", "Runs on", "Status", ""] {
            ui.label(dim(h).small());
        }
        ui.end_row();
        for r in rows {
            ui.label(RichText::new(&r.name));
            ui.label(dim(r.version));
            ui.label(dim(r.file));
            let runs_on = ui.label(dim(r.runs_on));
            if !r.runs_on_hover.is_empty() {
                runs_on.on_hover_text(r.runs_on_hover);
            }
            let status = ui.label(if r.reason.is_empty() { RichText::new(r.status) } else { warn(ui, r.status) });
            if !r.reason.is_empty() {
                status.on_hover_text(r.reason);
            }
            ui.horizontal(|ui| {
                for (label, hover, request) in r.state.map(|s| plugin_buttons(&r.name, s)).unwrap_or_default() {
                    if ui.button(label).on_hover_text(hover).clicked() {
                        reload::request(request);
                    }
                }
            });
            ui.end_row();
        }
    });
}

fn legacy_tab(ui: &mut egui::Ui) {
    let log = if hosted_by() == "the script extender" { format!("{}.log", skse::runtime::script_extender(skse::runtime::running().unwrap_or(0))) } else { "skyrim-runtime-extender-standalone.log".to_owned() };
    ui.label(dim(format!("SKSE plugins in Data\\SKSE\\Plugins, loaded by {}. The reason a plugin was not loaded is in {log}.", hosted_by())));
    ui.add_space(RULE_SPACE);
    let rows: Vec<_> = skse_plugins()
        .into_iter()
        .map(|p| {
            let status = if p.loaded { RichText::new("Loaded") } else { warn(ui, "Not loaded") };
            let (name, version, author) = p.data.map_or_else(|| (String::new(), String::new(), String::new()), |d| (d.name, version_text(d.version), d.author));
            vec![(RichText::new(name), String::new()), (dim(version), String::new()), (dim(author), String::new()), (dim(p.file), String::new()), (status, String::new())]
        })
        .collect();
    if rows.is_empty() {
        ui.label(dim("The plugins are read once the loader has loaded them all."));
    } else {
        table(ui, "legacy", &["Name", "Version", "Author", "File", "Status"], rows);
    }
}

/// What a binding does, as the Settings tab names it.
fn binding_label(index: usize, b: &keys::Binding) -> String {
    match index {
        keys::TOGGLE => "Open and close this menu".to_owned(),
        keys::CLOSE => "Close this menu".to_owned(),
        _ => format!("{}: {}", title_of(&b.owner), b.action()),
    }
}

fn settings_tab(ui: &mut egui::Ui) {
    heading(ui, "Keys");
    let capturing = keys::capturing();
    egui::Grid::new("keys").striped(true).spacing([40.0, 10.0]).min_col_width(90.0).show(ui, |ui| {
        for (i, b) in keys::list().iter().enumerate().filter(|(_, b)| !b.in_tab) {
            ui.label(binding_label(i, b)).on_hover_text(format!("Default: {}", keys::show(b.default)));
            let key = ui.label(if b.key.is_some() { RichText::new(keys::show(b.key)) } else { warn(ui, "Unbound") });
            if !b.game.is_empty() {
                key.on_hover_text(format!("The game uses this key too: {}", b.game));
            }
            let armed = capturing == Some(i);
            ui.horizontal(|ui| {
                if ui.button(if armed { "Press a key" } else { "Set" }).clicked() {
                    keys::capture((!armed).then_some(i));
                }
                if ui.add_enabled(b.key.is_some(), egui::Button::new("Unbind")).clicked() {
                    keys::capture(None);
                    keys::unbind(i);
                }
            });
            ui.end_row();
        }
    });
    let message = keys::last_message();
    if !message.is_empty() {
        ui.add_space(4.0);
        ui.label(if message.contains("refused") || message.contains("unbound") { warn(ui, message) } else { dim(message) });
    }
    ui.add_space(2.0 * RULE_SPACE);
    heading(ui, "Input");
    let mut focus = focus_capture();
    if ui.checkbox(&mut focus, "Keys reach the game while no field in this menu has the focus").changed() {
        settings::set(NAME, CAPTURE, Setting::Text(if focus { "focus" } else { "all" }.to_owned()));
        apply_capture();
    }
    let mut pointer = windows_pointer();
    if ui.checkbox(&mut pointer, "Windows draws this menu's mouse pointer, at the mouse's own speed").changed() {
        settings::set(NAME, POINTER, Setting::Bool(pointer));
        apply_pointer();
    }
    if let Some(e) = overlay::pointer_failure() {
        ui.label(warn(ui, format!("This menu draws its own pointer: the game's window could not be hooked: {e}")));
    }
}

/// The journal's key hint at the bottom right: the close key and "Exit", which closes the overlay when clicked.
fn footer(ui: &mut egui::Ui) {
    ui.add_space(RULE_SPACE);
    ui.separator();
    ui.add_space(4.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if ui.add(egui::Label::new(dim("Exit")).sense(Sense::click()).selectable(false)).clicked() {
            overlay::set_open(false);
        }
        if let Some(key) = keys::key(keys::CLOSE).or_else(|| keys::key(keys::TOGGLE)) {
            egui::Frame::new().stroke(egui::Stroke::new(1.0, theme::DIM)).inner_margin(egui::Margin::symmetric(5, 0)).show(ui, |ui| ui.label(dim(key.to_string()).small()));
        }
    });
}

/// The grip at the window's bottom right corner: dragging it resizes the window, down to [`MIN_SIZE`] and up to the screen.
fn resize_grip(ctx: &egui::Context, window: egui::Rect) {
    let size = vec2(18.0, 18.0);
    egui::Area::new(egui::Id::unique((NAME, "resize"))).order(egui::Order::Foreground).fixed_pos(window.max - size).show(ctx, |ui| {
        let (rect, response) = ui.allocate_exact_size(size, Sense::drag());
        let color = if response.hovered() || response.dragged() { theme::TEXT } else { theme::DIM };
        for inset in [4.0, 9.0, 14.0] {
            ui.painter().line_segment([egui::pos2(rect.right() - 3.0, rect.top() + inset), egui::pos2(rect.left() + inset, rect.bottom() - 3.0)], egui::Stroke::new(1.0, color));
        }
        if response.dragged() {
            let max = ctx.content_rect().size() - vec2(16.0, 16.0);
            let mut shown = SHOWN.lock().unwrap_or_else(PoisonError::into_inner);
            shown.size = (shown.size + response.drag_delta()).clamp(MIN_SIZE, max.max(MIN_SIZE));
        }
    });
}

/// Draws the window; the overlay's one window callback. The window's size is the host's (the grip
/// sets it), so its contents fill it and never grow it. While a screen section is shown there is
/// no window: the plugin draws on the whole screen.
fn draw(ctx: &egui::Context) {
    let mods = mods();
    let (tab, selected) = selection(&mods);
    if tab == Tab::Mods
        && let Some((index, section)) = selected
        && is_screen(&mods[index].owner, &mods[index].sections[section])
    {
        *RESERVED.lock().unwrap_or_else(PoisonError::into_inner) = Some((mods[index].owner.clone(), Some(mods[index].sections[section].clone()), egui::Rect::NOTHING));
        return;
    }
    let size = SHOWN.lock().unwrap_or_else(PoisonError::into_inner).size;
    let frame = theme::window(&ctx.global_style()).inner_margin(MARGIN);
    let window = egui::Window::new(NAME).id(egui::Id::unique((NAME, "gui"))).title_bar(false).frame(frame).default_pos(ctx.content_rect().center() - DEFAULT_SIZE / 2.0).fixed_size(size);
    let shown = window.show(ctx, |ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 9.0);
        egui::Panel::top("tabs").frame(egui::Frame::NONE).show_separator_line(false).show(ui, |ui| {
            if let Some(clicked) = tab_row(ui, tab) {
                select(clicked, None, None);
            }
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(RULE_SPACE);
        });
        egui::Panel::bottom("footer").frame(egui::Frame::NONE).show_separator_line(false).show(ui, footer);
        egui::CentralPanel::no_frame().show(ui, |ui| match tab {
            Tab::Mods => mods_tab(ui, &mods, selected),
            Tab::Debug => debug::tab(ui),
            _ => {
                egui::ScrollArea::both().id_salt(TABS.iter().position(|(t, _)| *t == tab)).auto_shrink(false).show(ui, |ui| match tab {
                    Tab::Plugins => plugins_tab(ui),
                    Tab::Legacy => legacy_tab(ui),
                    _ => settings_tab(ui),
                });
            }
        });
    });
    if let Some(shown) = shown {
        resize_grip(ctx, shown.response.rect);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use egui::epaint::Primitive;

    use super::*;
    use crate::abi::Api;
    use crate::ui::{self, RawFrameInput};

    /// A frame of the section in `rect` on a 1920 by 1080 screen, the events crossing as the host
    /// sends them: the primitives, the textures uploaded whole, and the platform output.
    fn frame(owner: &str, rect: egui::Rect, events: &[egui::Event], focused: bool, time: f64) -> (Vec<egui::ClippedPrimitive>, Vec<egui::TextureId>, Option<RawPlatformOutput>) {
        let events: Vec<RawEvent> = events.iter().filter_map(RawEvent::new).collect();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1920.0, 1080.0));
        let raw = RawFrameInput { rect: corners(rect), screen: [1920.0, 1080.0], time, events: events.as_ptr(), len: events.len(), focused, view: RawView { camera: core::ptr::null(), screen: corners(screen) }, ..RawFrameInput::base() };
        let mut drawn = None;
        SECTIONS.each_mut(|s| {
            if s.owner == owner {
                drawn = Some(paint(s.owner, &s.draw, &raw));
            }
        });
        let (mut painted, platform) = drawn.expect("the section was added");
        let whole = painted.textures.set.iter().filter(|(_, deltas)| deltas.iter().any(|d| d.pos.is_none())).map(|(id, _)| *id).collect();
        painted.textures.clear();
        (painted.primitives, whole, platform)
    }

    #[test]
    fn a_section_draws_through_the_c_path_with_its_own_textures() {
        let _turn = DRAWING.lock().unwrap_or_else(PoisonError::into_inner);
        let rect = egui::Rect::from_min_size(egui::pos2(400.0, 200.0), vec2(600.0, 400.0));
        for owner in ["gui-test-a", "gui-test-b"] {
            let mut text = String::new();
            assert!(ui::add_section(Api(super::super::api::build(owner, core::ptr::null())), "Main", move |ui| {
                ui.label("Damage scale");
                ui.text_edit_singleline(&mut text);
            }));
        }
        let (a, font, platform) = frame("gui-test-a", rect, &[], true, 0.0);
        let meshes: Vec<_> = a.iter().filter_map(|p| if let Primitive::Mesh(m) = &p.primitive { Some(m) } else { None }).collect();
        assert!(!meshes.is_empty() && meshes.iter().all(|m| !m.vertices.is_empty()), "the label and the field are meshes");
        assert_eq!(font.len(), 1, "the font atlas is uploaded whole in the first frame");
        assert!(meshes.iter().any(|m| m.texture_id == font[0]));
        assert!(meshes.iter().all(|m| m.vertices.iter().all(|v| rect.expand(1.0).contains(v.pos))), "the section stays in its rect");
        assert!(platform.is_some_and(|p| !p.wants_keyboard && !p.wants_pointer));

        let (_, b, _) = frame("gui-test-b", rect, &[], true, 0.0);
        assert!(matches!(font[0], egui::TextureId::User(_)));
        assert_ne!(b, font, "each plugin's atlas has an id of its own");
        let (_, again, _) = frame("gui-test-a", rect, &[], true, 0.1);
        assert!(again.is_empty(), "the atlas is not sent again");

        let field = egui::pos2(420.0, 245.0);
        let click = |pressed| egui::Event::PointerButton { pos: field, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        let (_, _, hovered) = frame("gui-test-a", rect, &[egui::Event::PointerMoved(field)], true, 0.2);
        assert!(hovered.is_some_and(|p| p.wants_pointer), "the pointer over the section");
        let (_, _, clicked) = frame("gui-test-a", rect, &[click(true), click(false)], true, 0.3);
        assert!(clicked.is_some_and(|p| p.wants_keyboard), "a click on the field focuses it");
        let (typed, _, _) = frame("gui-test-a", rect, &[egui::Event::Text("x".to_owned())], true, 0.4);
        assert!(!typed.is_empty());
        let (_, _, released) = frame("gui-test-a", rect, &[], false, 0.5);
        assert!(released.is_some_and(|p| !p.wants_keyboard), "a press on the host's widgets takes the focus away");

        let owned = TEXTURES.lock().unwrap().ids.iter().filter(|(o, _, _)| *o == "gui-test-a").count();
        assert_eq!(remove("gui-test-a"), (1, 0, 0));
        assert!(owned > 0 && !TEXTURES.lock().unwrap().ids.iter().any(|(o, _, _)| *o == "gui-test-a"), "the plugin's textures go with it");
        assert_eq!(remove("gui-test-b"), (1, 0, 0));
    }

    #[test]
    fn a_screen_section_draws_on_the_whole_screen_and_is_a_section_on_an_older_loader() {
        let _turn = DRAWING.lock().unwrap_or_else(PoisonError::into_inner);
        let corner = egui::pos2(1700.0, 900.0);
        let api = Api(super::super::api::build("gui-test-screen", core::ptr::null()));
        assert!(ui::add_screen(api, "Photo", move |ctx| {
            egui::Area::new(egui::Id::unique("corner")).fixed_pos(corner).show(ctx, |ui| ui.label("panel"));
        }));
        assert!(is_screen("gui-test-screen", "Photo") && !is_screen("gui-test-screen", "Other"));
        frame("gui-test-screen", egui::Rect::NOTHING, &[], true, 0.0);
        let (drawn, _, _) = frame("gui-test-screen", egui::Rect::NOTHING, &[], true, 0.1);
        let meshes: Vec<_> = drawn.iter().filter_map(|p| if let Primitive::Mesh(m) = &p.primitive { Some(m) } else { None }).collect();
        assert!(!meshes.is_empty() && meshes.iter().all(|m| m.vertices.iter().all(|v| v.pos.x >= corner.x && v.pos.y >= corner.y)), "where the plugin put its area");
        let (_, _, over) = frame("gui-test-screen", egui::Rect::NOTHING, &[egui::Event::PointerMoved(corner + vec2(4.0, 4.0))], true, 0.2);
        let (_, _, beside) = frame("gui-test-screen", egui::Rect::NOTHING, &[egui::Event::PointerMoved(egui::pos2(200.0, 200.0))], true, 0.3);
        assert!(over.is_some_and(|p| p.wants_pointer) && beside.is_some_and(|p| !p.wants_pointer), "the open screen beside the area is not claimed");

        let older = unsafe { crate::abi::HostApi { size: u32::try_from(core::mem::offset_of!(crate::abi::HostApi, add_screen)).unwrap(), name: crate::abi::Str::from("gui-test-screen-old"), ..*api.0 } };
        assert!(ui::add_screen(Api(&raw const older), "Photo", |_| {}));
        assert!(!is_screen("gui-test-screen-old", "Photo"), "the window stays on a loader without screen sections");
        assert_eq!((remove("gui-test-screen"), remove("gui-test-screen-old")), ((1, 0, 0), (1, 0, 0)));
    }

    #[test]
    fn hover_text_is_drawn_at_once_and_while_the_pointer_moves() {
        let _turn = DRAWING.lock().unwrap_or_else(PoisonError::into_inner);
        let rect = egui::Rect::from_min_size(egui::pos2(400.0, 200.0), vec2(600.0, 400.0));
        let marker = Arc::new(Mutex::new(egui::Rect::NOTHING));
        let drawn_at = marker.clone();
        assert!(ui::add_section(Api(super::super::api::build("gui-test-hover", core::ptr::null())), "Main", move |ui| {
            *drawn_at.lock().unwrap() = crate::theme::help(ui, "What this setting does").rect;
        }));
        // The section holds the marker alone, so whatever is drawn under it is its hover text.
        let hover_text = |events: &[egui::Event], time: f64| {
            let (primitives, _, _) = frame("gui-test-hover", rect, events, true, time);
            let under = marker.lock().unwrap().bottom() + 2.0;
            primitives.iter().filter_map(|p| if let Primitive::Mesh(m) = &p.primitive { Some(m) } else { None }).any(|m| m.vertices.iter().any(|v| v.pos.y > under))
        };
        assert!(!hover_text(&[], 0.0), "nothing while the pointer is elsewhere");
        let over = marker.lock().unwrap().center();
        assert!(rect.contains(over));
        // The game reports every count of the mouse as a move, and a mouse in a hand sends one now and then.
        let shown: Vec<bool> = (1..=6).map(|i| hover_text(&[egui::Event::PointerMoved(over + vec2(0.02 * f32::from(i % 2 == 0), 0.0))], f64::from(i) / 60.0)).collect();
        assert!(shown[1..].iter().all(|shown| *shown), "from the frame after the pointer arrives, with a move in every frame");
        assert!(hover_text(&[], 7.0 / 60.0), "and with the pointer at rest");
        let away = egui::Event::PointerMoved(over + vec2(200.0, 100.0));
        assert!(!hover_text(&[away], 8.0 / 60.0) && !hover_text(&[], 9.0 / 60.0), "gone when the pointer leaves the marker");
        assert_eq!(remove("gui-test-hover"), (1, 0, 0));
    }

    #[test]
    fn a_row_too_wide_for_its_section_is_cut_at_the_edge_and_scrolls_sideways() {
        let _turn = DRAWING.lock().unwrap_or_else(PoisonError::into_inner);
        let rect = egui::Rect::from_min_size(egui::pos2(400.0, 200.0), vec2(600.0, 400.0));
        let rows = Arc::new(Mutex::new([egui::Rect::NOTHING; 2]));
        let drawn_at = rows.clone();
        assert!(ui::add_section(Api(super::super::api::build("gui-test-wide", core::ptr::null())), "Main", move |ui| {
            let row = |ui: &mut egui::Ui| (0..30).map(|_| ui.button("A setting").rect).reduce(egui::Rect::union).unwrap();
            *drawn_at.lock().unwrap() = [ui.horizontal_wrapped(row).inner, ui.horizontal(row).inner];
        }));
        frame("gui-test-wide", rect, &[], true, 0.0);
        let (primitives, _, _) = frame("gui-test-wide", rect, &[], true, 0.1);
        let [wrapped, wide] = *rows.lock().unwrap();
        assert!(wrapped.right() <= rect.right() && wide.right() > rect.right(), "a row that can wrap does, the other is wider than the page");
        let seen = primitives.iter().filter_map(|p| if let Primitive::Mesh(m) = &p.primitive { Some(p.clip_rect.intersect(m.calc_bounds())) } else { None });
        assert!(seen.filter(egui::Rect::is_positive).all(|seen| rect.expand(4.0).contains_rect(seen)), "nothing is drawn past the page's edge");

        let over = egui::Event::PointerMoved(rect.center());
        let shift = egui::Modifiers { shift: true, ..egui::Modifiers::NONE };
        let wheel = egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: vec2(0.0, -3.0), phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Wheel, modifiers: shift };
        frame("gui-test-wide", rect, &[over, wheel], true, 0.2);
        for i in 0..30 {
            frame("gui-test-wide", rect, &[], true, 0.3 + f64::from(i) / 60.0);
        }
        assert!(rows.lock().unwrap()[1].left() < wide.left(), "Shift and the wheel bring the rest of the row in");
        assert_eq!(remove("gui-test-wide"), (1, 0, 0));
    }

    #[test]
    fn a_verbose_switch_starts_off_is_kept_in_the_hosts_settings_and_outlives_its_generation() {
        assert!(super::super::keys::open_test_settings().is_ok());
        let (owner, key) = ("gui-test-verbose", "verbose.gui-test-verbose");
        let listed = || debug_items().into_iter().find(|d| d.owner == owner).map(|d| (d.verbose.is_some(), d.section));
        assert_eq!(listed(), None, "a plugin that asked for nothing is not listed");
        let log = crate::VerboseLog::new(Api(super::super::api::build(owner, core::ptr::null())));
        assert!(!log.on() && settings::get(NAME, key).is_none(), "off until the player ticks it");
        assert_eq!(listed(), Some((true, false)));
        set_verbose(owner, true);
        assert_eq!(settings::get(NAME, key), Some(Setting::Bool(true)));
        assert!(std::thread::spawn(move || log.on()).join().unwrap(), "read on another thread");

        assert_eq!(remove(owner), (0, 0, 1));
        assert_eq!(listed(), None, "the switch goes with the generation that asked for it");
        assert!(core::ptr::eq(verbose(owner), log.on) && log.on(), "the next generation finds the flag as the player left it");
        assert_eq!(listed(), Some((true, false)));
        set_verbose(owner, false);
        assert!(!log.on());
        assert_eq!(settings::get(NAME, key), Some(Setting::Bool(false)));
        assert_eq!(remove(owner), (0, 0, 1));

        assert!(verbose("gui-test-session").load(Ordering::Relaxed), "a later game session starts from the settings file");
        assert_eq!(remove("gui-test-session"), (0, 0, 1));
    }

    #[test]
    fn texture_ids_are_per_plugin_and_never_reused() {
        let mut t = Textures { ids: Vec::new(), next: 0 };
        let (a, b) = (t.id("a", 1), t.id("b", 1));
        assert_ne!(a, b);
        assert_eq!(t.id("a", 1), a);
        assert_eq!(t.free("a", 1), Some(a));
        assert_eq!(t.free("a", 1), None);
        assert_ne!(t.id("a", 1), a, "an id freed is not given out again");
        t.id("a", 2);
        assert_eq!(t.remove_owner("a").len(), 2);
        assert_eq!(t.ids, [("b", 1, b)]);
    }
}
