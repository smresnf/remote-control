//! The viewer's session window: a title bar drawn by toolbar.rs (the window
//! has no system caption; it gives the picture's area to a child window) and
//! below it the picture, a child window the render thread draws into (see
//! present.rs). Mouse events on the picture and keyboard events in the
//! window go to the host.
//! While the window has focus and input is captured, a low-level keyboard
//! hook sends system keys (Win, Alt+Tab, Ctrl+Esc) to the host too.
//! Ctrl+Alt+Shift+Q closes the window (Alt+F4 goes to the host);
//! Ctrl+Alt+Shift+Z releases keyboard and mouse until the picture is clicked;
//! Ctrl+Alt+Shift+Left / Right / 1..9 switch the host's display;
//! Ctrl+Alt+End sends Ctrl+Alt+Del (needs the host's service).

#[allow(unused_imports)]
use std::{
    cell::Cell,
    sync::{
        Arc, LazyLock, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
#[allow(unused_imports)]
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForSystem,
            Input::KeyboardAndMouse::{GetFocus, SetCapture, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

#[allow(unused_imports)]
use crate::log;
use crate::{proto::Msg, theme, view::CtrlTx};

mod cursor_state;
mod detached;
mod displays;
pub(crate) mod game_mouse;
mod input;
mod notice;
mod placement;
mod proc;

#[allow(unused_imports)]
pub use cursor_state::{
    HostCursorOverlay, host_cursor_overlay, remote_cursor, set_cursor_dump, set_cursor_wake, set_host_cursor,
    take_host_cursor_dirty, viewer_cursor_target_size,
};
pub(crate) use detached::START_GRACE;
pub use detached::{
    cancel_starting_child, close_all_detached, detached, failed_ids, focus_tracked_child, mark_failed,
    opening_ids, pinned_display, preparing_display, set_detached, set_parent, show_popout_error,
    starting_child_shown, this_window, track_detached, tracked_child,
};
pub(crate) use displays::{active_monitor_dpi, can_switch_private, supports_dpi};
pub use displays::{
    clear_privacy_error, clear_vdisplay_error, monitors, monitors_list, move_window_to_monitor, no_display,
    on_vdisplay_memory, pending_privacy, pick_monitor, privacy_allowed, privacy_error, privacy_screen,
    remote_windows, request_privacy_screen, request_remote_windows, reset_session_monitor_dpi,
    reset_vdisplay_memory, select_monitor_index, set_monitor_dpi, set_monitors, set_no_display,
    set_privacy_screen, set_remote_windows, set_stream, set_vdisplay_error, set_vdriver_status,
    toggle_remember_monitor_dpi, toggle_remember_vdisplays, vdisplay_error, vdisplay_memory_supported,
    vdriver_status,
};
#[allow(unused_imports)]
pub use input::{
    HOOK_TEST_MARK, captured, disconnect, enable_lock_keys, gamepad_focus_state, lock_keys_enabled,
    release_mouse_capture, release_remote_keys, request_game_mouse, send_chord, send_sas,
    set_inject_loop_guard,
};
pub use placement::{fullscreen, initial_client_size, toggle_fullscreen};

use cursor_state::{clear_built_cursors, handle_app_cursor, refresh_cursor, set_cursor};
use detached::{
    SESSION_CLASS, clear_window_props, hand_off, hand_pointer_in, hands_off_to, init_window_props,
    parent_hwnd, sibling_foreground_state,
};
use displays::{active_display_label, current_monitor_wh};
#[allow(unused_imports)]
use input::{
    SKIP_UP, active, bump_gamepad_resync, button, capture, clear_router, deactivate, install_hook, key,
    lock_keys_pending, mouse_down_outside_picture, mouse_move, outside, release, release_on_focus_loss,
    releasing_capture, remove_hook, set_focused, should_release_mouse_capture, skip_button_up, sync_lock_keys,
    to_stream,
};
use placement::{
    bring_to_foreground, caption_px, place_picture, resolve_initial_placement, save_current_window_pref,
    show_quietly, toggle_fullscreen_on_ui,
};
use proc::{invalidate_caption, picture_proc, wndproc};

#[derive(Clone, Copy, PartialEq, Eq)]
enum LastPos {
    Stream(u16, u16),
    Away,
}

pub struct WindowState {
    pub ctrl: CtrlTx,
    /// Size of the streamed picture, for mapping the pointer.
    pub stream: Mutex<(u32, u32)>,
    pub closed: AtomicBool,
    /// Whether the viewer window currently has input focus (gates gamepad polling).
    pub focused: Arc<AtomicBool>,
    input: bool,
    /// Keyboard and mouse go to the host (until Ctrl+Alt+Shift+Z).
    captured: AtomicBool,
    /// The keyboard hook also takes injected events marked `HOOK_TEST_MARK`, and logs (for tests).
    hook_test: bool,
    title: Mutex<String>,
    last_pos: Mutex<Option<LastPos>>,
}

impl WindowState {
    pub fn new(ctrl: CtrlTx, stream: (u32, u32), input: bool, hook_test: bool) -> Arc<WindowState> {
        Arc::new(WindowState {
            ctrl,
            stream: Mutex::new(stream),
            closed: AtomicBool::new(false),
            focused: Arc::new(AtomicBool::new(input)),
            input,
            captured: AtomicBool::new(input),
            hook_test,
            title: Mutex::default(),
            last_pos: Mutex::new(None),
        })
    }

    // A reconnect must never drain a move while leaving its coordinate-less button behind.
    fn queue_pointer(&self, pos: LastPos, button: Option<Msg>) -> bool {
        let mut last = self.last_pos.lock().unwrap();
        let changed = *last != Some(pos);
        if changed && let LastPos::Stream(x, y) = pos
            && self.ctrl.send(Msg::MouseMove { x, y }).is_err()
        {
            *last = None;
            return false;
        }
        *last = Some(pos);
        if let Some(msg) = button {
            game_mouse::record_sent(&msg);
            if self.ctrl.send(msg).is_err() {
                *last = None;
                return false;
            }
        }
        drop(last);
        if changed {
            set_host_cursor(None);
        }
        changed
    }

    fn invalidate_absolute_position(&self) {
        self.last_pos.lock().unwrap().take();
    }
}

pub(crate) static STATE: OnceLock<Arc<WindowState>> = OnceLock::new();

pub(crate) fn invalidate_absolute_position() {
    if let Some(s) = STATE.get() {
        s.invalidate_absolute_position();
    }
}

pub(crate) fn reset_pointer_and_drain(drain: impl FnOnce()) {
    let mut position = STATE.get().map(|s| s.last_pos.lock().unwrap());
    if let Some(last) = &mut position {
        **last = None;
    }
    drain();
}

static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// The picture: a child window below the title bar (all of the window in full screen).
static PICTURE: AtomicIsize = AtomicIsize::new(0);
#[cfg(feature = "preview")]
static PREVIEW_MODE: AtomicBool = AtomicBool::new(false);
/// True once DXGI `Presenter` has presented at least one video frame into `PICTURE`.
/// Until then, `picture_proc` paints a clean dark canvas in `WM_PAINT` so the
/// uninitialized child window never shows solid white or lets background windows bleed through.
static HAS_FRAME: AtomicBool = AtomicBool::new(false);
/// Callback invoked on `WM_SIZE` to wake the render thread immediately.
static RESIZE_WAKE: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);

#[cfg(feature = "preview")]
pub fn set_preview_mode() {
    PREVIEW_MODE.store(true, Ordering::Relaxed);
}

/// The host's cursor changed.
const WM_APP_CURSOR: u32 = WM_APP + 2;
/// Posted by `toggle_fullscreen()` when called off the UI thread.
const WM_APP_FULLSCREEN: u32 = WM_APP + 3;
/// A drag that left another window's picture is over the window this lands on:
/// wparam and lparam hold the screen point.
const WM_APP_POINT: u32 = WM_APP + 4;
const WM_APP_GAME_MOUSE: u32 = WM_APP + 5;
const WM_APP_LOCK_KEYS: u32 = WM_APP + 6;
const WM_APP_PICK_MONITOR: u32 = WM_APP + 7;
const WM_APP_SESSION_SHORTCUT: u32 = WM_APP + 8;

// Shared registered-message and profile contract with the lobby tray.
use crate::hotkeys::win as hotkey_win;
const BOSS_HIDDEN_PROP: PCWSTR = w!("remote-control.boss-hidden");
static PROFILE_HASH: OnceLock<usize> = OnceLock::new();

static HOTKEY_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
static HOTKEYS: LazyLock<RwLock<crate::hotkeys::Hotkeys>> =
    LazyLock::new(|| RwLock::new(crate::hotkeys::Hotkeys::default()));
static BOSS_HIDDEN: AtomicBool = AtomicBool::new(false);
static BOSS_AVAILABLE: AtomicBool = AtomicBool::new(false);
thread_local! {
    static BOSS_SHOW: Cell<Option<(SHOW_WINDOW_CMD, bool)>> = const { Cell::new(None) };
    static START_FULLSCREEN_AFTER_BOSS: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn init_hotkeys(key: &std::path::Path) {
    let _ = HOTKEY_PATH.set(crate::store::settings_path(key));
    let _ = PROFILE_HASH.set(hotkey_win::profile_hash(key));
    refresh_boss_available();
    reload_hotkeys();
}

pub(super) fn refresh_boss_available() {
    let available = PROFILE_HASH
        .get()
        .copied()
        .is_some_and(|hash| hotkey_win::find_tray_window(hash).is_some());
    BOSS_AVAILABLE.store(available, Ordering::Relaxed);
}

pub(crate) fn boss_available() -> bool {
    BOSS_AVAILABLE.load(Ordering::Relaxed)
}

fn reload_hotkeys() {
    refresh_boss_available();
    if let Some(path) = HOTKEY_PATH.get() {
        let next = crate::store::Settings::load(path).hotkeys;
        *HOTKEYS.write().unwrap() = next;
        if game_mouse::active() { show_title(hwnd()); } else { crate::toolbar::refresh(); }
    }
}

pub(crate) fn viewer_hotkeys() -> crate::hotkeys::Hotkeys {
    *HOTKEYS.read().unwrap()
}

pub(crate) fn boss_hidden() -> bool {
    BOSS_HIDDEN.load(Ordering::Relaxed)
}

fn starting_boss_hidden() -> bool {
    let hash = PROFILE_HASH.get().copied().unwrap_or_default();
    let hidden = |hwnd| unsafe { !GetPropW(hwnd, BOSS_HIDDEN_PROP).is_invalid() };
    if let Some(tray) = hotkey_win::find_tray_window(hash) {
        return hidden(tray);
    }
    let parent = HWND(parent_hwnd() as *mut _);
    hotkey_win::window_matches_profile(parent, hash) && hidden(parent)
}

fn ask_tray_to_toggle_boss() {
    let hash = PROFILE_HASH.get().copied().unwrap_or_default();
    let msg = hotkey_win::wm_boss_toggle();
    if msg != 0 && let Some(tray) = hotkey_win::find_tray_window(hash)
        && let Err(err) = unsafe { PostMessageW(Some(tray), msg, WPARAM(0), LPARAM(hash as isize)) }
    {
        log!("boss shortcut: could not notify the lobby tray: {err}");
    }
}

fn set_boss_window_prop(hwnd: HWND, hidden: bool) {
    unsafe {
        if hidden {
            if let Err(err) = SetPropW(hwnd, BOSS_HIDDEN_PROP, Some(windows::Win32::Foundation::HANDLE(1 as *mut _))) {
                log!("boss window state: {err}");
            }
        } else {
            let _ = RemovePropW(hwnd, BOSS_HIDDEN_PROP);
        }
    }
}

fn sync_boss_window(hwnd: HWND, hidden: bool) {
    if BOSS_HIDDEN.swap(hidden, Ordering::Relaxed) == hidden {
        return;
    }
    invalidate_absolute_position();
    set_boss_window_prop(hwnd, hidden);
    if hidden {
        if unsafe { IsWindowVisible(hwnd).as_bool() } {
            let command = if unsafe { IsIconic(hwnd).as_bool() } { SW_SHOWMINNOACTIVE } else { SW_SHOWNA };
            BOSS_SHOW.set(Some((command, unsafe { GetForegroundWindow() == hwnd })));
            release_on_focus_loss();
            remove_hook();
            release_mouse_capture();
            game_mouse::manual_release(false);
            crate::toolbar::dismiss();
            crate::audio::config::set_boss_muted(true);
            unsafe { let _ = ShowWindow(hwnd, SW_HIDE); }
        } else {
            crate::audio::config::set_boss_muted(true);
        }
    } else {
        crate::audio::config::set_boss_muted(false);
        if let Some((command, focus)) = BOSS_SHOW.take() {
            unsafe {
                let _ = ShowWindow(hwnd, command);
                if START_FULLSCREEN_AFTER_BOSS.take() {
                    toggle_fullscreen_on_ui(hwnd);
                }
                if focus && command != SW_SHOWMINNOACTIVE {
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }
    }
    crate::toolbar::refresh();
}


pub fn mark_frame_shown() {
    HAS_FRAME.store(true, Ordering::Release);
    game_mouse::replay_hint();
}

/// Registers a callback invoked on `WM_SIZE` to wake the render thread immediately.
pub fn set_resize_wake(cb: Arc<dyn Fn() + Send + Sync>) {
    *RESIZE_WAKE.lock().unwrap() = Some(cb);
}

pub fn try_send_ctrl(msg: Msg) -> bool {
    STATE.get().is_some_and(|s| s.ctrl.send(msg).is_ok())
}

pub fn send_ctrl(msg: Msg) {
    let _ = try_send_ctrl(msg);
}

pub fn is_closed() -> bool {
    STATE.get().is_some_and(|s| s.closed.load(Ordering::Acquire))
}

/// The picture's window (null before and after).
pub fn picture() -> HWND {
    HWND(PICTURE.load(Ordering::Relaxed) as *mut _)
}

fn hwnd() -> HWND {
    HWND(WINDOW.load(Ordering::Relaxed) as *mut _)
}

/// The host's name, as the title bar shows it. In a detached display window,
/// appends the currently streamed display name so it tracks display switches.
pub fn name() -> String {
    let base = STATE.get().map(|s| s.title.lock().unwrap().clone()).unwrap_or_default();
    if game_mouse::active() {
        return format!("{base} · {}", game_mouse::how_to_leave());
    }
    if detached()
        && let Some(disp) = active_display_label()
    {
        return if base.is_empty() { disp } else { format!("{base} · {disp}") };
    }
    base
}

/// Sets the title, with the capture state in front.
fn set_title(hwnd: HWND, title: &str) {
    if let Some(s) = STATE.get() {
        *s.title.lock().unwrap() = title.to_string();
    }
    show_title(hwnd);
}

/// The title (for the taskbar), and the title bar drawn again.
fn show_title(hwnd: HWND) {
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(name()));
    }
    crate::toolbar::refresh();
}

/// Keyboard and mouse may go to the host (not watching only).
pub fn input() -> bool {
    STATE.get().is_some_and(|s| s.input)
}

/// Closes the session window (any thread).
pub fn close() {
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

fn send(m: Msg) {
    // A low-level keyboard callback can preempt the posted connection-ready message.
    if matches!(m, Msg::Key { .. }) && lock_keys_pending() {
        sync_lock_keys();
    }
    if game_mouse::active() {
        game_mouse::flush();
    }
    if let Some(s) = STATE.get()
        && s.input
    {
        game_mouse::record_sent(&m);
        let _ = s.ctrl.send(m);
    }
}

/// Opens the window with a picture of `client` pixels under the title bar;
/// returns the picture's window, which the render thread draws into.
pub fn create(state: Arc<WindowState>, title: &str, client: (u32, u32)) -> Result<HWND> {
    if STATE.set(state).is_err() {
        bail!("only one session window per process");
    }
    HAS_FRAME.store(false, Ordering::Release);
    unsafe {
        let inst = GetModuleHandleW(None)?;
        // One copy of the name: `is_session_window` tells this program's windows
        // apart by it, and a window registered under another name would silently
        // stop taking a drag from its siblings.
        let class = HSTRING::from(SESSION_CLASS);
        let class_ptr = PCWSTR(class.as_ptr());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class_ptr,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: theme::icon(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let pic_class = w!("remote-control-picture");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(picture_proc),
            hInstance: inst.into(),
            lpszClassName: pic_class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let (w, h) = (client.0 as i32, client.1 as i32);
        let mut r = RECT { left: 0, top: 0, right: w, bottom: h };
        AdjustWindowRectEx(&mut r, style, false, WINDOW_EX_STYLE::default())?;
        // The title bar is client area: no frame above it, only below.
        let caption = crate::toolbar::CAPTION * GetDpiForSystem().max(96) as i32 / 96;
        let default_w = r.right - r.left;
        let default_h = caption + h + (r.bottom - h);
        let (win_x, win_y, win_w, win_h, start_maximized, start_fullscreen) =
            resolve_initial_placement(default_w, default_h);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class_ptr,
            &HSTRING::from(title),
            style,
            win_x,
            win_y,
            win_w,
            win_h,
            None,
            None,
            Some(inst.into()),
            None,
        )?;
        WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
        init_window_props(hwnd);
        if let Some(&hash) = PROFILE_HASH.get() {
            hotkey_win::set_window_profile(hwnd, hash);
            reload_hotkeys();
        }
        let pic = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            pic_class,
            None,
            WS_CHILD | WS_VISIBLE,
            0,
            caption,
            w,
            h,
            Some(hwnd),
            None,
            Some(inst.into()),
            None,
        )?;
        PICTURE.store(pic.0 as isize, Ordering::Relaxed);
        // Coloured while still hidden, so the wrong frame tone never flashes.
        theme::viewer_frame(hwnd, crate::toolbar::caption_bg());
        theme::system_corners(hwnd);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
        crate::toolbar::create(hwnd);
        place_picture(hwnd);
        set_title(hwnd, title);
        // A window popped out of another one opens only once it is connected,
        // long after the user asked for it: take the front only while that
        // window still has it, and otherwise appear without taking it away from
        // whatever the user is doing by then.
        let starts_hidden = starting_boss_hidden();
        if starts_hidden {
            BOSS_HIDDEN.store(true, Ordering::Relaxed);
            set_boss_window_prop(hwnd, true);
            START_FULLSCREEN_AFTER_BOSS.set(start_fullscreen);
            BOSS_SHOW.set(Some((if start_maximized { SW_SHOWMAXIMIZED } else { SW_SHOWNA }, false)));
            crate::audio::config::set_boss_muted(true);
        }
        let parent = parent_hwnd();
        if !starts_hidden {
            if parent != 0 && GetForegroundWindow() != HWND(parent as *mut _) {
                show_quietly(hwnd, start_maximized);
            } else {
                bring_to_foreground(hwnd, start_maximized);
            }
        }
        if start_fullscreen && !starts_hidden {
            toggle_fullscreen_on_ui(hwnd);
        }
        Ok(pic)
    }
}

/// Runs the message loop until the window is closed.
pub fn run_loop() {
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if crate::toolbar::wants_keyboard() {
                let _ = TranslateMessage(&msg);
            }
            DispatchMessageW(&msg);
        }
    }
}
