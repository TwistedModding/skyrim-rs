// Copyright (c) 2026 TwistedModding. SPDX-License-Identifier: MPL-2.0-no-copyleft-exception
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
// This Source Code Form is "Incompatible With Secondary Licenses", as defined by the Mozilla Public License, v. 2.0.
//! Installs hooks into a copy of a game's image, offline, to learn which would go in on that game.
//!
//! The image is the running executable's memory laid out by rva, dumped while the game sat at the
//! main menu, so it holds what other plugins had patched by then. The test maps a copy at the base
//! the game had, points `versionlib` at it, the executable file, a profile and an Address Library
//! file (`versionlib::emulate`), and subscribes a do-nothing hook through the dispatcher's real
//! path: resolve, validate, create the detour, write it. The writes land in the copy; no game
//! code runs. It reports per hook what the dispatcher did and fails under `SRE_EMULATE_STRICT`
//! when any was refused.
//!
//! What it tries: every typed operation, the overlay's present hook (as `overlay::install` places
//! it), and every function entry, call site and vtable slot the DLLs in `SRE_EMULATE_DLLS` record
//! in their manifests (a function id as an entry hook; globals are skipped).
//!
//! ```text
//! set SRE_EMULATE_IMAGE=E:\Dev\ref\SkyrimVR-1.4.15\SkyrimVR.image
//! set SRE_EMULATE_EXE=E:\SteamLibrary\steamapps\common\SkyrimVR\SkyrimVR.exe
//! set SRE_EMULATE_PROFILE=crates\host\profiles\1-4-15.profile
//! set SRE_EMULATE_LIBRARY=...\SKSE\Plugins\version-1-4-15-0.csv
//! set SRE_EMULATE_DLLS=a.dll;b.dll
//! cargo test -p framework --lib hooks::emulated -- --ignored --nocapture
//! ```
//!
//! It sets process-wide state (the emulated game, hooks), so it runs alone and is ignored by default.

use core::ffi::c_void;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;

use versionlib::manifest::Record;
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};

use super::ops::{self, Call, Raw, Vtable};
use super::{Hookable, Location, Options};

type Shape = unsafe extern "C" fn(usize, usize) -> usize;

/// The dispatcher's log lines, every one.
static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn keep(line: &str) {
    LOG.lock().unwrap().push(line.to_owned());
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Maps the image at the base its own header names (the loader writes the base it chose there).
fn map(image: &[u8]) -> usize {
    let nt = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    let base = usize::from_le_bytes(image[nt + 48..nt + 56].try_into().unwrap());
    let size = u32::from_le_bytes(image[nt + 80..nt + 84].try_into().unwrap()) as usize;
    assert!(image.len() >= size, "the image holds {:#x} bytes, its header says {size:#x}", image.len());
    let at = unsafe { VirtualAlloc(base as *const c_void, size, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE) };
    assert_eq!(at as usize, base, "could not map the image at {base:#x}");
    unsafe { core::ptr::copy_nonoverlapping(image.as_ptr(), at.cast::<u8>(), size) };
    base
}

/// One hook tried: what, where, and what the dispatcher answered.
struct Tried {
    what: String,
    at: Option<usize>,
    outcome: Result<String, String>,
}

fn try_hook<H: Hookable>(what: String, at: Option<usize>, target: H) -> Tried {
    let before = LOG.lock().unwrap().len();
    let outcome = crate::host::hooks().before(target, Options::new("emulated"), |_| {}).map_err(|e| e.to_string());
    let lines = LOG.lock().unwrap()[before..].join("; ");
    Tried { what, at, outcome: outcome.map(|_| lines) }
}

macro_rules! typed {
    ($tried:ident, $reloc:ident: $($op:ident)*) => {{
        let names = [$(stringify!($op)),*];
        assert_eq!(names.len(), ops::OPS.len(), "the typed operations changed: list them here");
        $(
            let id = sre::raw::fns::$op;
            $tried.push(try_hook(format!("op {} (id {id})", stringify!($op)), $reloc.address(id).ok(), ops::$op));
        )*
    }};
}

#[test]
#[ignore = "offline emulation of a game image; needs SRE_EMULATE_* and runs alone"]
fn hooks_on_an_emulated_game() {
    let (Some(image), Some(exe), Some(profile), Some(library)) = (var("SRE_EMULATE_IMAGE"), var("SRE_EMULATE_EXE"), var("SRE_EMULATE_PROFILE"), var("SRE_EMULATE_LIBRARY")) else {
        eprintln!("skipped: set SRE_EMULATE_IMAGE, SRE_EMULATE_EXE, SRE_EMULATE_PROFILE and SRE_EMULATE_LIBRARY");
        return;
    };
    let image = std::fs::read(&image).unwrap();
    let base = map(&image);
    drop(image);
    let running = versionlib::emulate(base, &PathBuf::from(exe), &PathBuf::from(profile), &PathBuf::from(library)).unwrap();
    skyrim::init_emulated().unwrap();
    super::Hooks::set_logger(keep);
    let reloc = skyrim::reloc();
    println!("emulating {} at {base:#x}, Address Library {}", running.profile().name(), running.path().display());

    let mut tried = Vec::new();
    typed!(tried, reloc:
        Actor__ModActorValueImpl Actor__ActorValueOwner_ModActorValue Actor__ActorValueOwner_AddBaseActorValue
        Actor__ActorValueOwner_StoreBaseActorValue Actor__ActorValueOwner_GetActorValue Actor__ActorValueOwner_GetBaseActorValue
        Actor__ActorValueOwner_GetPermanentActorValue Actor__GetActorValueModifier Actor__GetLevel Actor__GetEquippedObject
        Actor__IsDead Actor__IsInCombat TESObjectREFR__GetScale TESObjectREFR__GetCurrentLocation TESObjectREFR__GetWorldspace
        TESObjectREFR__GetContainer TESObjectREFR__GetInventoryChanges TESObjectREFR__GetHandle PlayerCharacter__SetFirstPerson
        Sky__Update
    );

    // The overlay's placement, as `overlay::install` decides it: RenderFrame's call to PresentFrame,
    // else both entries.
    let render_frame = reloc.address(sre::id!(sre::raw::fns::RenderFrame)).ok();
    let present = reloc.address(sre::id!(sre::raw::fns::PresentFrame)).ok();
    match (render_frame, present) {
        (Some(frame), Some(present)) => match hook::find_call(frame, 0x800, present) {
            Some(site) => {
                let outcome = unsafe { hook::CallSite::create(site, dummy as Shape) }.and_then(|call| unsafe { call.enable() }).map(|()| format!("on RenderFrame's call at +{:#x}", site - frame)).map_err(|e| e.to_string());
                tried.push(Tried { what: "overlay: RenderFrame's call to PresentFrame".to_owned(), at: Some(site), outcome });
            }
            None => tried.push(Tried { what: "overlay: no call to PresentFrame in RenderFrame, would hook both entries".to_owned(), at: Some(frame), outcome: Err("fallback, check by hand".to_owned()) }),
        },
        _ => tried.push(Tried { what: "overlay: RenderFrame or PresentFrame".to_owned(), at: None, outcome: Err("no address on this runtime".to_owned()) }),
    }

    // What each DLL records: a function id becomes an entry hook, a site a call hook, a slot a vtable hook.
    let functions: BTreeSet<u32> = sre::raw::symbols::FUNCTIONS.iter().map(|f| f.id).collect();
    let mut seen = BTreeSet::new();
    for dll in var("SRE_EMULATE_DLLS").iter().flat_map(|v| v.split(';').map(str::to_owned).collect::<Vec<_>>()) {
        let pe = std::fs::read(&dll).unwrap();
        let file = PathBuf::from(&dll).file_name().unwrap().to_string_lossy().into_owned();
        for record in versionlib::manifest::read(&pe).unwrap() {
            if !seen.insert(record.clone()) {
                continue;
            }
            match record {
                Record::Id(id) | Record::AddressId(id) if functions.contains(&id) => {
                    let name = sre::raw::symbols::FUNCTIONS.iter().find(|f| f.id == id).map_or("", |f| f.name);
                    let at = reloc.address(u64::from(id)).ok();
                    let what = format!("{file}: entry {name} (id {id})");
                    match at {
                        Some(at) if tried.iter().any(|t: &Tried| t.at == Some(at)) => {
                            let first = tried.iter().find(|t| t.at == Some(at)).expect("found above");
                            let outcome = first.outcome.clone().map(|_| format!("the same function as {}", first.what));
                            tried.push(Tried { what, at: Some(at), outcome });
                        }
                        Some(at) => tried.push(try_hook(what, Some(at), Raw::<Shape>::at(at))),
                        None => tried.push(Tried { what, at, outcome: Err("no address on this runtime".to_owned()) }),
                    }
                }
                Record::Site { id, offset } | Record::OptionalSite { id, offset } => {
                    let location = Location::Id { id: u64::from(id), offset: offset as usize };
                    tried.push(try_hook(format!("{file}: call site id {id}+{offset:#x}"), location.resolve().ok(), Call::<Shape>::at(location)));
                }
                Record::Slot { class, vtable_offset, index } => {
                    let Some(table) = sre::raw::vtables::ALL.iter().find(|v| v.class == class && v.offset == vtable_offset) else { continue };
                    let location = Location::Id { id: table.id, offset: 0 };
                    tried.push(try_hook(format!("{file}: vtable {class}[{vtable_offset:#x}] slot {index:#x}"), location.table().ok().map(|t| t + 8 * index as usize), Vtable::<Shape>::slot(location, index as usize)));
                }
                _ => {}
            }
        }
    }

    let (mut ok, mut stacked, mut refused) = (0, 0, 0);
    for t in &tried {
        let at = t.at.map_or_else(|| "-".to_owned(), |a| format!("{:#x}", a - base));
        match &t.outcome {
            Ok(lines) if lines.contains("stacking") || (lines.starts_with("the same function as") && tried.iter().any(|f| f.at == t.at && f.outcome.as_ref().is_ok_and(|l| l.contains("stacking")))) => {
                stacked += 1;
                println!("STACKED  {at:>9}  {}  {lines}", t.what);
            }
            Ok(lines) => {
                ok += 1;
                println!("ok       {at:>9}  {}  {lines}", t.what);
            }
            Err(e) => {
                refused += 1;
                println!("REFUSED  {at:>9}  {}  {e}", t.what);
            }
        }
    }
    println!("{} hooks: {ok} installed on untouched code, {stacked} stacked on another module's patch, {refused} refused", tried.len());
    if var("SRE_EMULATE_STRICT").is_some() {
        assert_eq!(refused, 0, "hooks were refused");
    }
}

unsafe extern "C" fn dummy(a: usize, _: usize) -> usize {
    a
}
