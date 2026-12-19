// Copyright (c) 2026 TwistedModding. SPDX-License-Identifier: MPL-2.0-no-copyleft-exception
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.
// This Source Code Form is "Incompatible With Secondary Licenses", as defined by the Mozilla Public License, v. 2.0.
//! The Windows mouse pointer while the overlay is open: shown over the game's window in the shape
//! `egui` asks for, read for the overlay's input, and put back when the overlay closes.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use egui::{CursorIcon, Pos2, Vec2};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{ClientToScreen, CreateBitmap, DeleteObject};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_CREATION_SCALING_DEFAULT, CURSOR_SHOWING, CURSORINFO, ClipCursor, CreateIconIndirect, DefWindowProcA, DestroyCursor, GCLP_WNDPROC, GetClassLongPtrA, GetClientRect, GetClipCursor, GetCursorInfo, GetForegroundWindow, GetWindowThreadProcessId, HCURSOR, ICONINFO, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
    IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, KillTimer, LoadCursorW, PostMessageW, RegisterWindowMessageW, SetCursor, SetCursorPos, SetTimer, ShowCursor, WM_ACTIVATE, WM_NCHITTEST,
};
use windows::core::{PCSTR, PCWSTR, s, w};

/// `ShowCursor` calls one frame may spend on bringing the pointer up.
const RAISE_LIMIT: u32 = 32;
const IDLE_TICK_MS: u32 = 100;
/// Timer ticks without a frame of the overlay after which the pointer is put back.
const IDLE_TICKS: u32 = 3;

static ON: AtomicBool = AtomicBool::new(true);
static HOOKED: OnceLock<Result<(), hook::Error>> = OnceLock::new();
static WINDOW_PROC: OnceLock<WindowProc> = OnceLock::new();
static STATE: Mutex<State> = Mutex::new(State { pointer: Pointer { raised: 0, session: None }, want: None, art: None, retired: Vec::new(), timer: 0, idle: 0 });

type WindowProc = unsafe extern "C" fn(*mut c_void, u32, usize, isize) -> isize;

/// Whether Windows draws the overlay's pointer (the default) or the overlay does; takes effect at the next frame.
pub fn set_windows_pointer(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Why Windows cannot draw the overlay's pointer, so that the overlay does; `None` while it can or
/// before the overlay first opened.
#[must_use]
pub fn pointer_failure() -> Option<&'static hook::Error> {
    HOOKED.get()?.as_ref().err()
}

/// Detours the procedure the game registered its window's class with.
fn hook_window(window: HWND) -> Result<(), hook::Error> {
    let target = unsafe { GetClassLongPtrA(window, GCLP_WNDPROC) };
    let hook = unsafe { hook::Hook::create(target, window_proc as WindowProc) }?;
    let _ = WINDOW_PROC.set(hook.original());
    hook.enable()
}

/// What the pointer code asks of Windows; the tests answer in its place.
trait Desktop {
    fn info(&self) -> Option<Info>;
    fn in_front(&self) -> bool;
    /// The window's client area on the screen.
    fn client(&self) -> Option<RECT>;
    fn count(&mut self, show: bool) -> i32;
    fn set_shape(&mut self, shape: isize) -> isize;
    fn move_to(&mut self, at: POINT);
    fn clip(&self) -> RECT;
    fn set_clip(&mut self, area: RECT);
}

#[derive(Clone, Copy)]
struct Info {
    showing: bool,
    shape: isize,
    at: POINT,
}

struct Windows(HWND);

impl Windows {
    fn game() -> Option<Self> {
        let hwnd = skyrim::render::game_window().hwnd;
        (hwnd != 0).then_some(Self(HWND(hwnd as *mut c_void)))
    }
}

impl Desktop for Windows {
    fn info(&self) -> Option<Info> {
        let mut info = CURSORINFO { cbSize: u32::try_from(size_of::<CURSORINFO>()).unwrap_or_default(), ..CURSORINFO::default() };
        unsafe { GetCursorInfo(&raw mut info) }.ok()?;
        Some(Info { showing: info.flags == CURSOR_SHOWING, shape: info.hCursor.0 as isize, at: info.ptScreenPos })
    }

    fn in_front(&self) -> bool {
        unsafe { GetForegroundWindow() == self.0 }
    }

    fn client(&self) -> Option<RECT> {
        let (mut area, mut origin) = (RECT::default(), POINT::default());
        unsafe { GetClientRect(self.0, &raw mut area) }.ok()?;
        unsafe { ClientToScreen(self.0, &raw mut origin) }.ok().ok()?;
        (area.right > 0 && area.bottom > 0).then(|| RECT { left: origin.x, top: origin.y, right: origin.x + area.right, bottom: origin.y + area.bottom })
    }

    fn count(&mut self, show: bool) -> i32 {
        unsafe { ShowCursor(show) }
    }

    fn set_shape(&mut self, shape: isize) -> isize {
        unsafe { SetCursor(Some(HCURSOR(shape as *mut c_void))) }.0 as isize
    }

    fn move_to(&mut self, at: POINT) {
        let _ = unsafe { SetCursorPos(at.x, at.y) };
    }

    fn clip(&self) -> RECT {
        let mut area = RECT::default();
        let _ = unsafe { GetClipCursor(&raw mut area) };
        area
    }

    fn set_clip(&mut self, area: RECT) {
        let _ = unsafe { ClipCursor(Some(&raw const area)) };
    }
}

/// The pointer as the overlay found it, and what the overlay set.
struct Session {
    found: Info,
    found_clip: RECT,
    shape: isize,
    clip: RECT,
}

struct Pointer {
    /// `ShowCursor(true)` calls not yet taken back.
    raised: u32,
    session: Option<Session>,
}

/// The shape to show and where the overlay's pointer was, for a pointer that comes up hidden.
#[derive(Clone, Copy)]
struct Want {
    shape: isize,
    at: POINT,
}

impl Pointer {
    fn show(&mut self, desktop: &mut impl Desktop, want: Want) {
        if !desktop.in_front() {
            return self.lower(desktop);
        }
        let (Some(client), Some(info)) = (desktop.client(), desktop.info()) else { return };
        if let Some(session) = &mut self.session {
            if info.shape != want.shape || session.shape != want.shape {
                desktop.set_shape(want.shape);
                session.shape = want.shape;
            }
        } else {
            let found_clip = desktop.clip();
            if !info.showing || !contains(client, info.at) {
                desktop.move_to(want.at);
            }
            let found = Info { shape: desktop.set_shape(want.shape), ..info };
            self.session = Some(Session { found, found_clip, shape: want.shape, clip: client });
        }
        if desktop.clip() != client {
            desktop.set_clip(client);
        }
        if let Some(session) = &mut self.session {
            session.clip = client;
        }
        if !info.showing {
            self.raise(desktop);
        }
    }

    fn raise(&mut self, desktop: &mut impl Desktop) {
        for _ in 0..RAISE_LIMIT {
            let count = desktop.count(true);
            self.raised += 1;
            if count > 0 {
                desktop.count(false);
                self.raised -= 1;
            }
            if count >= 0 {
                return;
            }
        }
        self.lower(desktop);
    }

    fn lower(&mut self, desktop: &mut impl Desktop) {
        for _ in 0..core::mem::take(&mut self.raised) {
            desktop.count(false);
        }
    }

    fn release(&mut self, desktop: &mut impl Desktop) {
        self.lower(desktop);
        let Some(session) = self.session.take() else { return };
        let current = desktop.set_shape(session.found.shape);
        if current != session.shape {
            desktop.set_shape(current);
        }
        if desktop.clip() == session.clip {
            desktop.set_clip(session.found_clip);
        }
        if desktop.in_front() {
            desktop.move_to(session.found.at);
        }
    }

    fn hides(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.shape == 0)
    }
}

fn contains(area: RECT, at: POINT) -> bool {
    (area.left..area.right).contains(&at.x) && (area.top..area.bottom).contains(&at.y)
}

/// A screen position in points of an overlay `screen` points large, `None` outside the window. The
/// frame fills the client area whatever its own resolution.
#[allow(clippy::cast_precision_loss)]
fn to_points(client: RECT, at: POINT, screen: Vec2) -> Option<Pos2> {
    contains(client, at).then(|| {
        let size = egui::vec2((client.right - client.left) as f32, (client.bottom - client.top) as f32);
        (egui::vec2((at.x - client.left) as f32, (at.y - client.top) as f32) * screen / size).to_pos2()
    })
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn to_pixels(client: RECT, at: Pos2, screen: Vec2) -> POINT {
    let along = |from: i32, to: i32, at: f32, screen: f32| (from + (at / screen * (to - from) as f32).round() as i32).clamp(from, to - 1);
    POINT { x: along(client.left, client.right, at.x, screen.x), y: along(client.top, client.bottom, at.y, screen.y) }
}

/// The Windows pointer in points while the overlay's input follows it, `None` while the overlay
/// moves its own by the mouse's counts.
pub(crate) fn position(screen: Vec2) -> Option<Pos2> {
    if !crate::is_open() || !ON.load(Ordering::Relaxed) || !matches!(HOOKED.get(), Some(Ok(()))) {
        return None;
    }
    let desktop = Windows::game()?;
    let info = desktop.info()?;
    if !desktop.in_front() || !(info.showing || STATE.lock().unwrap().pointer.hides()) {
        return None;
    }
    to_points(desktop.client()?, info.at, screen)
}

/// Shows `icon` as the Windows pointer, or puts the pointer back for `None`; `at` is the overlay's
/// pointer on a `screen` in points. Returns whether the overlay has no pointer to draw.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn frame(icon: Option<CursorIcon>, at: Pos2, screen: Vec2) -> bool {
    let Some(mut desktop) = Windows::game() else { return false };
    let icon = icon.filter(|_| ON.load(Ordering::Relaxed) && HOOKED.get_or_init(|| hook_window(desktop.0)).is_ok());
    let mut state = STATE.lock().unwrap();
    if icon.is_none() && state.pointer.session.is_none() {
        return false;
    }
    state.idle = 0;
    state.want = icon.zip(desktop.client()).map(|(icon, client)| Want { shape: state.shape(icon, (client.bottom - client.top) as f32 / screen.y, desktop.0), at: to_pixels(client, at, screen) });
    let hidden = state.want.is_some_and(|w| w.shape == 0);
    if unsafe { GetWindowThreadProcessId(desktop.0, None) == GetCurrentThreadId() } {
        state.apply(&mut desktop);
    } else {
        let _ = unsafe { PostMessageW(Some(desktop.0), apply_message(), WPARAM(0), LPARAM(0)) };
    }
    icon.is_some() && (hidden || desktop.info().is_some_and(|i| i.showing))
}

struct State {
    pointer: Pointer,
    want: Option<Want>,
    art: Option<Art>,
    /// Cursors replaced since the last [`State::apply`], which may still be on screen until it ran.
    retired: Vec<isize>,
    timer: usize,
    idle: u32,
}

/// The game's cursor as a Windows one, for the scale and DPI it was made at; 0 when it could not be made.
struct Art {
    pixels_per_point: f32,
    dpi: u32,
    shape: isize,
}

impl State {
    /// Runs on the window's thread: `ShowCursor` and `SetCursor` act on the calling thread's windows.
    fn apply(&mut self, desktop: &mut Windows) {
        match self.want {
            Some(want) => self.pointer.show(desktop, want),
            None => self.pointer.release(desktop),
        }
        for shape in self.retired.drain(..) {
            let _ = unsafe { DestroyCursor(HCURSOR(shape as *mut c_void)) };
        }
        if self.pointer.session.is_some() && self.timer == 0 {
            self.timer = unsafe { SetTimer(None, 0, IDLE_TICK_MS, Some(tick)) };
        } else if self.pointer.session.is_none() && self.timer != 0 {
            let _ = unsafe { KillTimer(None, core::mem::take(&mut self.timer)) };
        }
    }

    fn shape(&mut self, icon: CursorIcon, pixels_per_point: f32, window: HWND) -> isize {
        match shape_of(icon) {
            Shape::Hidden => 0,
            Shape::System(id) => system(id),
            Shape::Game => {
                let dpi = window_dpi(window);
                if self.art.as_ref().is_none_or(|a| a.dpi != dpi || a.pixels_per_point.to_bits() != pixels_per_point.to_bits()) {
                    let shape = crate::cursor().as_ref().ok().and_then(|c| build(&c.image_at(pixels_per_point), dpi)).unwrap_or_default();
                    if let Some(old) = self.art.replace(Art { pixels_per_point, dpi, shape }).filter(|a| a.shape != 0) {
                        self.retired.push(old.shape);
                    }
                }
                self.art.as_ref().map(|a| a.shape).filter(|s| *s != 0).unwrap_or_else(|| system(IDC_ARROW))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Hidden,
    /// The cursor of the game's menus.
    Game,
    System(PCWSTR),
}

fn shape_of(icon: CursorIcon) -> Shape {
    Shape::System(match icon {
        CursorIcon::None => return Shape::Hidden,
        CursorIcon::Default | CursorIcon::ContextMenu | CursorIcon::Alias | CursorIcon::Copy | CursorIcon::ZoomIn | CursorIcon::ZoomOut => return Shape::Game,
        CursorIcon::Help => IDC_HELP,
        CursorIcon::PointingHand => IDC_HAND,
        CursorIcon::Progress => IDC_APPSTARTING,
        CursorIcon::Wait => IDC_WAIT,
        CursorIcon::Cell | CursorIcon::Crosshair => IDC_CROSS,
        CursorIcon::Text | CursorIcon::VerticalText => IDC_IBEAM,
        CursorIcon::NoDrop | CursorIcon::NotAllowed => IDC_NO,
        CursorIcon::Move | CursorIcon::Grab | CursorIcon::Grabbing | CursorIcon::AllScroll => IDC_SIZEALL,
        CursorIcon::ResizeHorizontal | CursorIcon::ResizeEast | CursorIcon::ResizeWest | CursorIcon::ResizeColumn => IDC_SIZEWE,
        CursorIcon::ResizeVertical | CursorIcon::ResizeNorth | CursorIcon::ResizeSouth | CursorIcon::ResizeRow => IDC_SIZENS,
        CursorIcon::ResizeNeSw | CursorIcon::ResizeNorthEast | CursorIcon::ResizeSouthWest => IDC_SIZENESW,
        CursorIcon::ResizeNwSe | CursorIcon::ResizeNorthWest | CursorIcon::ResizeSouthEast => IDC_SIZENWSE,
    })
}

fn system(id: PCWSTR) -> isize {
    unsafe { LoadCursorW(None, id) }.map_or(0, |c| c.0 as isize)
}

/// `image` as a Windows cursor pointing with its top left corner, made for a window that takes its
/// monitor for a `dpi` one: Windows resizes cursors on any other monitor.
fn build(image: &egui::ColorImage, dpi: u32) -> Option<isize> {
    let [width, height] = image.size.map(|n| i32::try_from(n).unwrap_or_default());
    let bgra: Vec<u8> = image.pixels.iter().flat_map(|p| { let [r, g, b, a] = p.to_srgba_unmultiplied(); [b, g, r, a] }).collect();
    let mask = vec![0xFFu8; image.size[0].div_ceil(16) * 2 * image.size[1]];
    let intend: Option<unsafe extern "system" fn(u32) -> u32> = user32(s!("SetThreadCursorCreationScaling"));
    unsafe {
        let color = CreateBitmap(width, height, 1, 32, Some(bgra.as_ptr().cast()));
        let mask = CreateBitmap(width, height, 1, 1, Some(mask.as_ptr().cast()));
        if let Some(intend) = intend {
            intend(dpi);
        }
        let cursor = CreateIconIndirect(&ICONINFO { fIcon: false.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color });
        if let Some(intend) = intend {
            intend(CURSOR_CREATION_SCALING_DEFAULT);
        }
        let _ = (DeleteObject(color.into()), DeleteObject(mask.into()));
        cursor.ok().map(|c| c.0 as isize)
    }
}

/// The DPI `window` lays itself out for, 96 on a Windows without per-window DPI.
fn window_dpi(window: HWND) -> u32 {
    let dpi: Option<unsafe extern "system" fn(HWND) -> u32> = user32(s!("GetDpiForWindow"));
    dpi.map(|f| unsafe { f(window) }).filter(|d| *d != 0).unwrap_or(96)
}

/// A `user32.dll` function that Windows 8.1 lacks, so it cannot be imported. `F` must be its type.
fn user32<F: Copy>(name: PCSTR) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<usize>(), "F must be a function pointer type") };
    let f = unsafe { GetProcAddress(GetModuleHandleW(w!("user32.dll")).ok()?, name) }?;
    Some(unsafe { core::mem::transmute_copy(&f) })
}

fn apply_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("skyrim-runtime-extender pointer")) })
}

/// Puts the pointer back when the overlay stopped drawing with it up: a loading screen, a movie.
unsafe extern "system" fn tick(_: HWND, _: u32, _: usize, _: u32) {
    let mut state = STATE.lock().unwrap();
    state.idle += 1;
    if state.idle >= IDLE_TICKS
        && let Some(mut desktop) = Windows::game()
    {
        state.want = None;
        state.apply(&mut desktop);
    }
}

/// The game answers `WM_ACTIVATE` and `WM_NCHITTEST` by calling `ShowCursor` until its own copy of
/// the count changes sign, which would use up the overlay's calls: they are taken back before the
/// first, and the second gets the answer without the game's calls.
unsafe extern "C" fn window_proc(window: *mut c_void, message: u32, wparam: usize, lparam: isize) -> isize {
    let hwnd = HWND(window);
    if message == WM_ACTIVATE {
        STATE.lock().unwrap().pointer.lower(&mut Windows(hwnd));
    } else if message == WM_NCHITTEST && STATE.lock().unwrap().pointer.session.is_some() {
        return unsafe { DefWindowProcA(hwnd, message, WPARAM(wparam), LPARAM(lparam)) }.0;
    } else if message == apply_message() {
        STATE.lock().unwrap().apply(&mut Windows(hwnd));
        return 0;
    }
    unsafe { WINDOW_PROC.get().expect("stored before the hook was enabled")(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::Graphics::Gdi::{BITMAP, GetObjectW};
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExA, DestroyWindow, GetIconInfo, HICON, RegisterClassA, SendMessageA, WINDOW_EX_STYLE, WM_USER, WNDCLASSA, WS_POPUP};

    use super::*;

    const WINDOW: RECT = RECT { left: 100, top: 50, right: 2020, bottom: 1130 };
    const SCREEN: RECT = RECT { left: 0, top: 0, right: 3840, bottom: 2160 };
    const SHAPE: isize = 7;
    const AT: POINT = POINT { x: 400, y: 300 };
    const WANT: Want = Want { shape: SHAPE, at: AT };

    /// A desktop with the pointer hidden by the game and `DirectInput`.
    struct Fake {
        count: i32,
        shape: isize,
        at: POINT,
        clip: RECT,
        front: bool,
        touch: bool,
        calls: u32,
    }

    impl Fake {
        fn hidden() -> Self {
            Self { count: -3, shape: 0, at: POINT { x: 3000, y: 20 }, clip: SCREEN, front: true, touch: false, calls: 0 }
        }

        fn state(&self) -> (i32, isize, (i32, i32), RECT) {
            (self.count, self.shape, (self.at.x, self.at.y), self.clip)
        }

        fn showing(&self) -> bool {
            self.count >= 0 && !self.touch
        }
    }

    impl Desktop for Fake {
        fn info(&self) -> Option<Info> {
            Some(Info { showing: self.showing(), shape: self.shape, at: self.at })
        }

        fn in_front(&self) -> bool {
            self.front
        }

        fn client(&self) -> Option<RECT> {
            Some(WINDOW)
        }

        fn count(&mut self, show: bool) -> i32 {
            self.calls += 1;
            self.count += if show { 1 } else { -1 };
            self.count
        }

        fn set_shape(&mut self, shape: isize) -> isize {
            core::mem::replace(&mut self.shape, shape)
        }

        fn move_to(&mut self, at: POINT) {
            self.at = at;
        }

        fn clip(&self) -> RECT {
            self.clip
        }

        fn set_clip(&mut self, area: RECT) {
            self.clip = area;
        }
    }

    fn pointer() -> Pointer {
        Pointer { raised: 0, session: None }
    }

    #[test]
    fn a_hidden_pointer_comes_up_where_the_overlay_had_it_and_goes_back_exactly() {
        let (mut p, mut d) = (pointer(), Fake::hidden());
        let before = d.state();
        p.show(&mut d, WANT);
        assert!(d.showing());
        assert_eq!(d.state(), (0, SHAPE, (AT.x, AT.y), WINDOW));
        let calls = d.calls;
        d.at = POINT { x: 900, y: 700 };
        p.show(&mut d, WANT);
        assert_eq!((d.calls, d.at.x), (calls, 900), "a frame with nothing changed calls nothing and leaves the pointer");
        p.release(&mut d);
        assert_eq!(d.state(), before);
        p.release(&mut d);
        assert_eq!(d.state(), before, "putting it back twice does nothing more");
    }

    #[test]
    fn a_pointer_another_mod_shows_keeps_its_place_and_its_count() {
        let (mut p, mut d) = (pointer(), Fake { count: 1, shape: 3, at: POINT { x: 500, y: 600 }, ..Fake::hidden() });
        let before = d.state();
        p.show(&mut d, WANT);
        assert_eq!(d.state(), (1, SHAPE, (500, 600), WINDOW));
        p.release(&mut d);
        assert_eq!((d.state(), d.calls), (before, 0));
    }

    #[test]
    fn a_count_or_shape_changed_by_others_is_set_again_and_only_our_calls_are_undone() {
        let (mut p, mut d) = (pointer(), Fake::hidden());
        p.show(&mut d, WANT);
        d.count -= 2;
        d.shape = 99;
        p.show(&mut d, WANT);
        assert!(d.showing());
        assert_eq!(d.shape, SHAPE);
        p.release(&mut d);
        assert_eq!(d.count, -5, "the two calls of the others stand");
    }

    #[test]
    fn a_shape_set_by_others_last_is_left_to_them() {
        let (mut p, mut d) = (pointer(), Fake::hidden());
        p.show(&mut d, WANT);
        d.shape = 99;
        d.clip = RECT { left: 1, top: 2, right: 3, bottom: 4 };
        p.release(&mut d);
        assert_eq!((d.shape, d.clip.left), (99, 1));
    }

    /// The game's helper: calls until the count it gets back has the sign it wants, guarded by its own copy.
    fn game(d: &mut Fake, copy: &mut i32, show: bool) {
        while (*copy < 0) == show {
            *copy = d.count(show);
        }
    }

    #[test]
    fn alt_tab_leaves_the_count_as_the_game_would_have_it() {
        let run = |overlay: bool| {
            let (mut p, mut d, mut copy) = (pointer(), Fake::hidden(), -1);
            if overlay {
                p.show(&mut d, WANT);
            }
            p.lower(&mut d);
            (d.front, d.clip) = (false, SCREEN);
            d.count += 2;
            game(&mut d, &mut copy, true);
            if overlay {
                p.show(&mut d, WANT);
                assert_eq!((d.clip, p.raised), (SCREEN, 0), "nothing is held while another window is in front");
            }
            p.lower(&mut d);
            d.front = true;
            game(&mut d, &mut copy, false);
            d.count -= 2;
            if overlay {
                p.show(&mut d, WANT);
                assert!(d.showing());
                assert_eq!(d.clip, WINDOW);
                p.release(&mut d);
            }
            d.state()
        };
        assert_eq!(run(true), run(false));
    }

    #[test]
    fn a_pointer_windows_will_not_show_is_not_raised_forever() {
        let (mut p, mut d) = (pointer(), Fake { touch: true, ..Fake::hidden() });
        for _ in 0..100 {
            p.show(&mut d, WANT);
        }
        assert!(!d.showing() && d.count == 0);
        p.release(&mut d);
        assert_eq!(d.count, -3);
    }

    #[test]
    fn closing_behind_another_window_does_not_move_its_pointer() {
        let (mut p, mut d) = (pointer(), Fake::hidden());
        p.show(&mut d, WANT);
        d.front = false;
        d.at = POINT { x: 5, y: 5 };
        p.release(&mut d);
        assert_eq!((d.at.x, d.count), (5, -3));
    }

    #[test]
    fn positions_map_between_the_window_and_the_overlay_at_any_resolution() {
        for (screen, at, point) in [(egui::vec2(1920.0, 1080.0), POINT { x: 1060, y: 590 }, egui::pos2(960.0, 540.0)), (egui::vec2(3840.0, 2160.0) / 2.0, POINT { x: 100, y: 50 }, Pos2::ZERO), (egui::vec2(1280.0, 720.0), POINT { x: 1060, y: 320 }, egui::pos2(640.0, 180.0))] {
            assert_eq!(to_points(WINDOW, at, screen), Some(point));
            let back = to_pixels(WINDOW, point, screen);
            assert_eq!((back.x, back.y), (at.x, at.y));
        }
        let screen = egui::vec2(1706.7, 960.0);
        for x in WINDOW.left..WINDOW.right {
            let back = to_pixels(WINDOW, to_points(WINDOW, POINT { x, y: 77 }, screen).unwrap(), screen);
            assert_eq!((back.x, back.y), (x, 77));
        }
        assert_eq!(to_points(WINDOW, POINT { x: 2020, y: 60 }, screen), None, "the second monitor");
        let corner = to_pixels(WINDOW, screen.to_pos2(), screen);
        assert_eq!((corner.x, corner.y), (2019, 1129), "the far corner is still in the window");
    }

    #[test]
    fn every_icon_has_a_shape() {
        for icon in CursorIcon::ALL {
            match shape_of(icon) {
                Shape::Hidden => assert_eq!(icon, CursorIcon::None),
                Shape::Game => {}
                Shape::System(id) => assert_ne!(system(id), 0, "{icon:?}"),
            }
        }
        assert_eq!(shape_of(CursorIcon::Default), Shape::Game);
        assert_eq!(shape_of(CursorIcon::ResizeNwSe), Shape::System(IDC_SIZENWSE));
    }

    #[test]
    fn a_cursor_is_built_at_its_size_with_its_corner_as_the_point() {
        let image = egui::ColorImage::filled([45, 47], egui::Color32::from_rgba_unmultiplied(200, 100, 50, 128));
        let shape = build(&image, 96).unwrap();
        let (mut info, mut color) = (ICONINFO::default(), BITMAP::default());
        unsafe {
            GetIconInfo(HICON(shape as *mut c_void), &raw mut info).unwrap();
            GetObjectW(info.hbmColor.into(), i32::try_from(size_of::<BITMAP>()).unwrap(), Some((&raw mut color).cast()));
            let _ = (DeleteObject(info.hbmColor.into()), DeleteObject(info.hbmMask.into()));
            DestroyCursor(HCURSOR(shape as *mut c_void)).unwrap();
        }
        assert_eq!((info.fIcon.as_bool(), info.xHotspot, info.yHotspot), (false, 0, 0));
        assert_eq!((color.bmWidth, color.bmHeight, color.bmBitsPixel), (45, 47, 32));
    }

    /// Answers the two messages the detour looks at, and any other, with a mark of its own.
    unsafe extern "system" fn game_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match message {
            WM_ACTIVATE | WM_NCHITTEST | WM_USER => LRESULT(1000 + isize::try_from(wparam.0).unwrap()),
            _ => unsafe { DefWindowProcA(window, message, wparam, lparam) },
        }
    }

    #[test]
    fn the_procedure_of_the_window_class_is_detoured_and_still_gets_its_messages() {
        unsafe {
            let class = WNDCLASSA { lpfnWndProc: Some(game_proc), lpszClassName: s!("overlay pointer test"), ..WNDCLASSA::default() };
            assert_ne!(RegisterClassA(&raw const class), 0);
            let window = CreateWindowExA(WINDOW_EX_STYLE(0), class.lpszClassName, s!(""), WS_POPUP, 0, 0, 10, 10, None, None, None, None).unwrap();
            hook_window(window).unwrap();
            let send = |message: u32| SendMessageA(window, message, WPARAM(5), LPARAM(0)).0;
            assert_eq!([WM_ACTIVATE, WM_NCHITTEST, WM_USER].map(send), [1005; 3]);
            let found = Info { showing: false, shape: 0, at: POINT::default() };
            STATE.lock().unwrap().pointer.session = Some(Session { found, found_clip: SCREEN, shape: SHAPE, clip: WINDOW });
            assert!(send(WM_NCHITTEST) < 1000, "answered without the game while the overlay has the pointer");
            assert_eq!(send(WM_USER), 1005);
            STATE.lock().unwrap().pointer.session = None;
            DestroyWindow(window).unwrap();
        }
    }
}
