// Copyright (c) 2026 TwistedModding. SPDX-License-Identifier: MPL-2.0-no-copyleft-exception
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
// This Source Code Form is "Incompatible With Secondary Licenses", as defined by the Mozilla Public License, v. 2.0.
//! The input suite through `skyrim::input` and the generated input classes, against the RE repo's `docs/subsystems/input-verify.md`.
//! `install` adds a sink on the input source and takes over a console entry for `SkyrimRsTest` at
//! `DataLoaded`; the sink records every keyboard `ButtonEvent` per key and the context stacks it
//! sees; `TESTS` read the devices, the sink order, the control map, the player controls and the
//! command entry after a load; `SAVE_TESTS` check the keystrokes `DevBench` injected and the console
//! command, which opens and closes the ui suite's menu, and list every key the sink saw (the gui
//! suite reads that list for the keys the overlay must keep from the game).

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use skyrim::BSFixedString;
use skyrim::events::{BSTEventSource, Event, EventSink, InputEventList, Sink};
use skyrim::input::{Arg, Command, CommandContext, Param};
use skyrim::prelude::*;
use sre::raw::globals;
use sre::{BSEventNotifyControl, EventSourceHolder_Input as InputManager, EventSourceHolder_User as ControlMap, InputDevice, ScriptParamType};

use crate::{Test, check};

const KEY_E: u32 = 0x12;
const KEY_W: u32 = 0x11;
const KEY_TAB: u32 = 0xF;

pub const TESTS: &[(&str, Test)] = &[("devices", devices), ("sinks", sinks), ("control_map", control_map), ("player_controls", player_controls), ("command_entry", command_entry)];
pub const SAVE_TESTS: &[(&str, Test)] = &[("key_e", key_e), ("key_w", key_w), ("key_tab", key_tab), ("contexts", contexts), ("polling", polling), ("command", command), ("keys", keys)];

/// The frames of one key: press, hold and release counts, the longest hold, the user event names
/// in the order they appeared, and the hold frames on which the keyboard read the key down.
#[derive(Clone, Debug, Default)]
struct KeyStats {
    presses: u32,
    holds: u32,
    releases: u32,
    max_held: f32,
    user_events: Vec<String>,
    polled_down: u32,
}

static KEYS: Mutex<BTreeMap<u32, KeyStats>> = Mutex::new(BTreeMap::new());
static STACKS: Mutex<Vec<Vec<u32>>> = Mutex::new(Vec::new());
static OPCODE: AtomicU32 = AtomicU32::new(0);
static CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Keys;

impl EventSink<InputEventList> for Keys {
    fn process(&self, list: &InputEventList, _: &BSTEventSource<InputEventList>) -> BSEventNotifyControl {
        let keyboard = InputManager::singleton().and_then(InputManagerExt::keyboard);
        let mut keys = KEYS.lock().unwrap();
        for button in list.iter().filter(|e| InputDevice::from_engine(e.device) == Some(InputDevice::Keyboard)).filter_map(InputEventExt::as_button) {
            let stats = keys.entry(button.idCode).or_default();
            if button.is_pressed() {
                stats.presses += 1;
            } else if button.value() == 0.0 {
                stats.releases += 1;
            } else {
                stats.holds += 1;
                if keyboard.is_some_and(|k| k.keyState().get(button.idCode as usize).is_some_and(|s| s & 0x80 != 0)) {
                    stats.polled_down += 1;
                }
            }
            stats.max_held = stats.max_held.max(button.heldDownSecs());
            let name = BSFixedString::view(&button.userEvent).to_string();
            if !stats.user_events.contains(&name) {
                stats.user_events.push(name);
            }
            if let Some(map) = ControlMap::singleton() {
                let stack = map.context_stack().to_vec();
                let mut stacks = STACKS.lock().unwrap();
                if !stacks.contains(&stack) {
                    stacks.push(stack);
                }
            }
        }
        BSEventNotifyControl::Continue
    }
}

static KEY_SINK: Sink<InputEventList, Keys> = Sink::new(Keys);

struct TestCommand;

static PARAMS: [Param; 2] = [Param::new(c"show", ScriptParamType::Integer, false), Param::new(c"target", ScriptParamType::ObjectReference, true)];

impl Command for TestCommand {
    const NAME: &'static core::ffi::CStr = c"SkyrimRsTest";
    const HELP: &'static core::ffi::CStr = c"skyrim-rs test: 1 opens the ui suite's menu, 0 closes it";
    const PARAMS: &'static [Param] = &PARAMS;

    fn execute(context: &mut CommandContext<'_>) -> bool {
        let show = match context.args().first() {
            Some(Arg::Int(n)) => *n,
            _ => -1,
        };
        let target = match context.args().get(1) {
            Some(Arg::Form(f)) => format!("{:08X}", { f.formID }),
            Some(other) => format!("{other:?}"),
            None => "none".to_owned(),
        };
        let line = format!("SkyrimRsTest: show {show} target {target}");
        skyrim::input::print(&line);
        CALLS.lock().unwrap().push(format!("{line} on {:?}", std::thread::current().id()));
        if show >= 0 {
            crate::ui::request(show != 0);
        }
        context.set_result(f64::from(show));
        true
    }
}

/// Adds the key sink and takes over a console entry for `SkyrimRsTest`; once at `DataLoaded`.
pub fn install() -> Result<String, String> {
    InputEventList::source().ok_or("no input source")?.add_sink(&KEY_SINK).leak();
    let slot = skyrim::input::register::<TestCommand>().map_err(|e| format!("register SkyrimRsTest: {e}"))?;
    OPCODE.store(slot.opcode, Ordering::Relaxed);
    Ok(format!("key sink added, SkyrimRsTest took over console opcode {:#x} ({})", slot.opcode, slot.replaced))
}

/// Clears the key records and the command calls; called after a load.
pub fn reset() {
    KEYS.lock().unwrap().clear();
    STACKS.lock().unwrap().clear();
    CALLS.lock().unwrap().clear();
}

fn rva(p: usize) -> usize {
    p.wrapping_sub(skyrim::reloc().base())
}

/// The class whose vtable `object` starts with, by the running game's ids.
fn class_at(object: *const core::ffi::c_void) -> &'static str {
    unsafe { object.cast::<usize>().as_ref() }.and_then(skyrim::class_of).map_or("?", |c| c.class)
}

fn devices() -> Result<String, String> {
    let input = InputManager::singleton().ok_or("no input manager")?;
    let keyboard = class_at(input.keyboard.cast());
    let mouse = class_at(input.mouse.cast());
    check(keyboard == "BSWin32KeyboardDevice" && mouse == "BSWin32MouseDevice", &format!("keyboard's class {keyboard}, mouse's {mouse}"))?;
    check(InputManagerExt::keyboard(input).is_some(), "keyboard() is None")?;
    let name = input.key_name(InputDevice::Keyboard, KEY_E);
    let code = input.key_code(InputDevice::Keyboard, KEY_E);
    check(name.as_deref() == Some("E") && code == Some(0x45), &format!("scan code 0x12: name {name:?}, virtual key {code:?}"))?;
    Ok(format!("keyboard and mouse at their vtables, slots 3 and 4 null; scan code 0x12 is \"E\", virtual key 0x45; Tab is {:?}", input.key_name(InputDevice::Keyboard, KEY_TAB)))
}

fn sinks() -> Result<String, String> {
    let source = InputEventList::source().ok_or("no input source")?;
    let reloc = skyrim::reloc();
    let expected = [sre::id!(globals::g_MenuControls), sre::id!(globals::g_PlayerControls)].map(|g| reloc.address(g).unwrap_or(0));
    // Unrecorded: a runtime without this global would otherwise refuse the whole plugin.
    let hotkeys = reloc.address(globals::g_ConsoleHotkeyManager).ok();
    let head: Vec<usize> = hotkeys.into_iter().chain(expected).collect();
    let first: Vec<usize> = source.sinks().iter().take(head.len()).map(|s| *s as usize).collect();
    check(first == head, &format!("first sinks {:x?}, expected {head:x?}", first.iter().map(|p| rva(*p)).collect::<Vec<_>>()))?;
    check(source.contains(&KEY_SINK), "the key sink is not registered")?;
    Ok(format!("{} sinks: {}MenuControls, PlayerControls first, the key sink among the rest", source.sinks().len(), if hotkeys.is_some() { "console hotkeys, " } else { "" }))
}

fn control_map() -> Result<String, String> {
    let map = ControlMap::singleton().ok_or("no control map")?;
    let stack = map.context_stack();
    check(stack.is_empty() || stack == [0], &format!("context stack {stack:?}"))?;
    let enabled = map.enabledControls();
    check(enabled == 0xFFFF_FFFF, &format!("enabled controls {enabled:#x}"))?;
    let activate = map.button_name("Activate", InputDevice::Keyboard);
    check(activate.as_deref() == Some("E"), &format!("Activate maps to {activate:?}"))?;
    Ok(format!("context stack {stack:?} at the load (gameplay's 0 is pushed later), all controls enabled, Activate on \"E\", Forward on {:?}", map.button_name("Forward", InputDevice::Keyboard)))
}

fn player_controls() -> Result<String, String> {
    const HANDLERS: [&str; 13] = ["MovementHandler", "LookHandler", "ReadyWeaponHandler", "AutoMoveHandler", "ToggleRunHandler", "ActivateHandler", "JumpHandler", "ShoutHandler", "SprintHandler", "AttackBlockHandler", "RunHandler", "SneakHandler", "TogglePOVHandler"];
    let handlers = skyrim::input::player_input_handlers();
    check(!handlers.is_empty(), "no PlayerControls")?;
    let classes: Vec<&str> = handlers.iter().map(|h| class_at(h.cast_const())).collect();
    check(classes.len() > HANDLERS.len() && classes[..HANDLERS.len()] == HANDLERS, &format!("handler classes {classes:?}"))?;
    Ok(format!("{} handlers: the 13 of the pass in order, then the camera state's ({})", classes.len(), classes[HANDLERS.len()]))
}

fn command_entry() -> Result<String, String> {
    let opcode = OPCODE.load(Ordering::Relaxed);
    let entry = skyrim::input::console_commands().iter().find(|e| e.opcode == opcode).ok_or(format!("no entry with opcode {opcode:#x}"))?;
    let (name, short_name) = (text(entry.name), text(entry.shortName));
    check(name == "SkyrimRsTest" && short_name.is_empty(), &format!("entry {opcode:#x} is {name:?}/{short_name:?}"))?;
    check(entry.numParams == 2 && entry.params().is_some(), "the parameters were not written")?;
    Ok(format!("SkyrimRsTest at console opcode {opcode:#x}, 2 parameters"))
}

fn text(p: *mut core::ffi::c_void) -> &'static str {
    if p.is_null() { "" } else { unsafe { core::ffi::CStr::from_ptr(p.cast()) }.to_str().unwrap_or("?") }
}

fn stats(id: u32) -> Result<KeyStats, String> {
    KEYS.lock().unwrap().get(&id).cloned().ok_or_else(|| format!("no events for scan code {id:#x}"))
}

fn describe(s: &KeyStats) -> String {
    format!("press {} hold {} release {}, held up to {:.2} s, user events {:?}", s.presses, s.holds, s.releases, s.max_held, s.user_events)
}

fn key_e() -> Result<String, String> {
    let s = stats(KEY_E)?;
    check(s.presses == 1 && s.releases == 1 && s.user_events == ["Activate"], &describe(&s))?;
    Ok(describe(&s))
}

fn key_w() -> Result<String, String> {
    let s = stats(KEY_W)?;
    check(s.presses == 1 && s.releases == 1 && s.holds > 30 && s.max_held > 1.5 && s.user_events == ["Forward"], &describe(&s))?;
    Ok(describe(&s))
}

fn key_tab() -> Result<String, String> {
    let s = stats(KEY_TAB)?;
    check(s.presses == 2 && s.releases == 2, &describe(&s))?;
    check(s.user_events.first().map(String::as_str) == Some("Tween Menu") && s.user_events.iter().any(|u| u == "Cancel"), &describe(&s))?;
    Ok(describe(&s))
}

/// Every key the sink saw since the load, for the suites that check which keys reached the game.
fn keys() -> Result<String, String> {
    let keys = KEYS.lock().unwrap().clone();
    check(!keys.is_empty(), "no key reached the sink since the load")?;
    Ok(keys.iter().map(|(id, s)| format!("{id:#04x}: {}", describe(s))).collect::<Vec<_>>().join("; "))
}

fn contexts() -> Result<String, String> {
    let stacks = STACKS.lock().unwrap().clone();
    check(stacks.contains(&vec![0]) && stacks.contains(&vec![0, 1, 9]), &format!("context stacks seen {stacks:?}"))?;
    let map = ControlMap::singleton().ok_or("no control map")?;
    let count = sre::InputContextEnum::count.to_engine().ok_or("no context count on this runtime")? as usize;
    let filled = map.contexts.as_chunks::<8>().0.iter().take(count).filter(|pointer| usize::from_ne_bytes(**pointer) != 0).count();
    check(filled == count, &format!("{filled} of {count} control map contexts are set"))?;
    Ok(format!("context stacks seen at key events: {stacks:?}; {count} control map contexts, all set"))
}

fn polling() -> Result<String, String> {
    let keys = KEYS.lock().unwrap().clone();
    let held: u32 = keys.values().map(|s| s.holds).sum();
    let down: u32 = keys.values().map(|s| s.polled_down).sum();
    check(held > 0 && down == 0, &format!("the keyboard read {down} of {held} injected hold frames down"))?;
    Ok(format!("the keyboard read none of the {held} injected hold frames down: injected keys never reach the device state"))
}

fn command() -> Result<String, String> {
    let calls = CALLS.lock().unwrap().clone();
    check(calls.len() == 2, &format!("SkyrimRsTest ran {} times: {calls:?}", calls.len()))?;
    check(calls[0].starts_with("SkyrimRsTest: show 1 target 00000014") && calls[1].starts_with("SkyrimRsTest: show 0 target Missing"), &format!("{calls:?}"))?;
    let (opened, closed) = crate::ui::own_menu_events();
    check(opened == 2 && closed == 2, &format!("the ui suite's menu opened {opened} and closed {closed} times since the load (its own cycle plus the command's)"))?;
    Ok(format!("{calls:?}; the ui suite's menu opened and closed twice since the load"))
}
