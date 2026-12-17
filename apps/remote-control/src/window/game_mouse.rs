//! Opt-in foreground mouse capture. All OS ownership lives on the viewer's UI thread.
use super::*;
use crate::game_mouse_state::{AutoAction, AutoState, CONNECTED, HINT, set_active};
pub(super) use crate::game_mouse_state::active;
pub(crate) use crate::game_mouse_state::accepts_motion;
use crate::{hotkeys::Action, i18n::{is_en, tr}};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};

pub(super) const TIMER: usize = 0x524d;
thread_local! {
    static LOCK: Cell<Option<RECT>> = const { Cell::new(None) };
    static BUTTONS: Cell<u8> = const { Cell::new(0) };
    // A physical Up can arrive after focus/keyboard capture has been reset.
    static RELEASED_BUTTONS: Cell<u8> = const { Cell::new(0) };
    static MOTION: Cell<Motion> = const { Cell::new(Motion::EMPTY) };
    static AUTO: Cell<AutoState> = const { Cell::new(AutoState::DEFAULT) };
    static ESC: Cell<EscHold> = const { Cell::new(EscHold { since: None, fired: false }) };
    /// An automatic start (the host's game hid its cursor) told how to leave once.
    static AUTO_NOTICE_SHOWN: Cell<bool> = const { Cell::new(false) };
    /// Persistent banner shown while game mouse is manually off but the host game still locks the cursor.
    static LOCK_NOTICE_SHOWN: Cell<bool> = const { Cell::new(false) };
}

/// From the keyboard hook: an Esc event. True when Esc has been held long
/// enough to leave game mouse.
pub(super) fn esc_held(down: bool, time: u32) -> bool {
    // Only a press while game mouse is on counts (not one held as it started).
    if !active() {
        ESC.set(EscHold::default());
        return false;
    }
    ESC.with(|e| {
        let mut s = e.get();
        let fired = s.on_esc(down, time);
        e.set(s);
        fired
    })
}

/// How long the notice "game mouse is on, here is how to leave" stays up.
const NOTICE_SHOWN: Duration = Duration::from_secs(5);
/// Holding Esc this long (ms) leaves game mouse even with shortcuts disabled.
/// Esc itself still goes to the host as always.
const ESC_HOLD_MS: u32 = 1000;

/// The title and capture notice follow the current profile, including disabled bindings.
pub(super) fn how_to_leave() -> String {
    let keys = viewer_hotkeys();
    let mut steps = Vec::new();
    if let Some(key) = keys.get(Action::GameMouse) {
        steps.push(if is_en() { format!("{key} to toggle") } else { format!("{key} 切换") });
    }
    if let Some(key) = keys.get(Action::Release) {
        steps.push(if is_en() { format!("{key} to release") } else { format!("{key} 释放键鼠") });
    }
    steps.push(tr("长按 Esc 退出", "Hold Esc to leave").to_owned());
    steps.join(" · ")
}

/// Longest wait (ms) for the next auto-repeated Esc while it is held: the
/// first repeat comes after the keyboard delay (up to 1 s in Windows' settings).
/// A longer gap means a key-up was missed and this is a new press.
const ESC_REPEAT_GAP_MS: u32 = 1500;

/// Esc held down: auto-repeated presses come until it is let go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EscHold {
    /// When it went down and when it last came (the hook's milliseconds).
    since: Option<(u32, u32)>,
    /// This press already ended game mouse.
    fired: bool,
}

impl EscHold {
    /// An Esc event at `time`; true when it is the one that has held Esc long enough.
    fn on_esc(&mut self, down: bool, time: u32) -> bool {
        if !down {
            *self = Self::default();
            return false;
        }
        let since = match self.since {
            Some((since, last)) if time.wrapping_sub(last) <= ESC_REPEAT_GAP_MS => since,
            _ => {
                self.fired = false;
                time
            }
        };
        self.since = Some((since, time));
        if self.fired || time.wrapping_sub(since) < ESC_HOLD_MS {
            return false;
        }
        self.fired = true;
        true
    }
}

pub(crate) fn connected(on: bool) {
    CONNECTED.store(on, Ordering::Release);
    if on { replay_hint(); } else { begin_hint_stream(); }
}

fn post(action: usize, stream: u32) {
    let owner = hwnd();
    if !owner.is_invalid() {
        unsafe { let _ = PostMessageW(Some(owner), WM_APP_GAME_MOUSE, WPARAM(action), LPARAM(stream as isize)); }
    }
}
pub(crate) fn begin_hint_stream() -> u32 {
    let mut hint = HINT.lock().unwrap();
    let stream = hint.next();
    post(0, stream);
    stream
}
pub(crate) fn remote_hint(stream: u32, want: bool) {
    let mut hint = HINT.lock().unwrap();
    if hint.update(stream, want) { post(if want { 2 } else { 3 }, stream); }
}
pub(super) fn replay_hint() {
    let hint = HINT.lock().unwrap();
    if hint.want { post(2, hint.stream); }
}
pub(super) fn apply_hint(stream: u32, want: bool) {
    let suppressed = HINT.lock().unwrap().current(stream, want);
    if let Some(suppressed) = suppressed { set_remote(want, suppressed); }
}
pub(super) fn request_stop() {
    let owner = hwnd();
    let on_ui = !owner.is_invalid() && unsafe {
        GetWindowThreadProcessId(owner, None) == windows::Win32::System::Threading::GetCurrentThreadId()
    };
    let mut hint = HINT.lock().unwrap();
    hint.want = false;
    hint.suppressed = false;
    if on_ui {
        drop(hint); // Releasing capture can reenter the window procedure.
        reset("session/display reset");
    } else {
        post(0, hint.stream);
    }
}

fn register(target: Option<HWND>) -> windows::core::Result<()> {
    let device = RAWINPUTDEVICE {
        usUsagePage: 1, usUsage: 2, // generic desktop / mouse; foreground only, keep legacy buttons and wheel
        dwFlags: if target.is_some() { Default::default() } else { RIDEV_REMOVE },
        hwndTarget: target.unwrap_or_default(),
    };
    unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) }
}

pub(super) fn start_manual(from_menu: bool) {
    // The no-activate popup has closed by the time this message reaches the viewer.
    if from_menu {
        unsafe { let _ = SetForegroundWindow(hwnd()); }
    }
    if unsafe { GetForegroundWindow() } != hwnd() || !super::input() {
        start_failed();
        return;
    }
    if !captured() { super::capture(); }
    HINT.lock().unwrap().suppressed = false;
    AUTO.with(|a| {
        let mut s = a.get();
        s.on_manual_start(active());
        a.set(s);
    });
    if !start_with(true) {
        start_failed();
        return;
    }
    let title = if from_menu && viewer_hotkeys().get(Action::GameMouse).is_some() {
        tr("游戏鼠标已开启，窗口化 3D 游戏推荐用快捷键原地切换", "Game mouse on. Use the shortcut in windowed 3D games.")
    } else {
        tr("游戏鼠标已开启", "Game mouse is on")
    };
    super::notice::show(title, &how_to_leave(), NOTICE_SHOWN);
}

fn start_failed() {
    super::notice::show(
        tr("游戏鼠标未开启", "Game mouse could not start"),
        tr("请确认可控制远端，点击画面聚焦后重试", "Check control access, click the picture and retry."),
        NOTICE_SHOWN,
    );
}

fn start_auto() {
    let allowed = { let h = HINT.lock().unwrap(); h.want && !h.suppressed };
    if allowed { start_with(false); }
}

fn set_remote(want: bool, suppressed: bool) {
    let action = AUTO.with(|a| {
        let mut s = a.get();
        s.auto_suppressed = suppressed;
        let act = s.on_remote(want, active());
        a.set(s);
        act
    });
    if !want {
        hide_lock_notice();
    }
    match action {
        AutoAction::None => {}
        AutoAction::StartAuto => start_auto(),
        AutoAction::Stop => end_capture(false, "host hint off"),
    }
}

fn remote_lock_notice_line() -> String {
    match viewer_hotkeys().get(Action::GameMouse) {
        Some(key) => {
            if is_en() {
                format!("Remote game still locks the mouse: press Esc / Alt+Tab to unlock, or {key} to return.")
            } else {
                format!("远端游戏仍锁定鼠标：按游戏 Esc / Alt+Tab 解锁，或按 {key} 回到游戏")
            }
        }
        None => tr(
            "远端游戏仍锁定鼠标：按游戏 Esc / Alt+Tab 解锁，或从菜单开启游戏鼠标",
            "Remote game still locks the mouse: press Esc / Alt+Tab to unlock, or re-enable Game mouse from the menu.",
        )
        .to_owned(),
    }
}

fn show_lock_notice() {
    LOCK_NOTICE_SHOWN.set(true);
    super::notice::show_persistent(tr("游戏鼠标已关闭", "Game mouse is off"), &remote_lock_notice_line());
}

pub(super) fn hide_lock_notice() {
    if LOCK_NOTICE_SHOWN.replace(false) {
        super::notice::hide();
    }
}

pub(super) fn sync_lock_notice() {
    let visible = !active()
        && captured()
        && CONNECTED.load(Ordering::Acquire)
        && !no_display()
        && !super::boss_hidden()
        && show_arrow_after_manual_off()
        && unsafe {
            let h = hwnd();
            !h.is_invalid()
                && GetForegroundWindow() == h
                && !IsIconic(h).as_bool()
                && IsWindowVisible(h).as_bool()
        };
    if visible {
        show_lock_notice();
    } else {
        hide_lock_notice();
    }
}

/// Only Release hands control to the local PC until the next picture click.
/// A toggle-off, long Esc or hidden session must not arm a future capture.
pub(super) fn manual_release(release_input: bool) {
    let was_active = active();
    let remote_locked = AUTO.with(|a| {
        let mut s = a.get();
        let mut hint = HINT.lock().unwrap();
        hint.suppressed = hint.want;
        s.remote_want |= hint.want;
        s.on_manual_release(release_input, was_active);
        a.set(s);
        hint.want
    });
    stop("manual release");
    if show_remote_lock_notice(was_active, remote_locked, release_input, super::boss_hidden()) {
        show_lock_notice();
    } else {
        hide_lock_notice();
    }
}

fn show_remote_lock_notice(was_active: bool, remote_locked: bool, release_input: bool, boss_hidden: bool) -> bool {
    was_active && remote_locked && !release_input && !boss_hidden
}

pub(super) fn show_arrow_after_manual_off() -> bool {
    let state = AUTO.get();
    state.auto_suppressed && !state.rearm_on_click && HINT.lock().unwrap().want
}

pub(super) fn rearm_on_click() -> bool {
    let mut state = AUTO.get();
    if !state.take_rearm() { return false; }
    AUTO.set(state);
    let want = {
        let mut hint = HINT.lock().unwrap();
        hint.suppressed = false;
        hint.want
    };
    let pic = picture();
    if !pic.is_invalid() && unsafe { GetFocus() } != pic {
        unsafe { let _ = SetFocus(Some(pic)); }
    }
    // With a live host hint, keep following it (Esc opening a game menu should release).
    // Windowed games without a hint need an explicit start instead.
    if !start_with(!want) {
        start_failed();
        return false;
    }
    if !want {
        super::notice::show(tr("游戏鼠标已开启", "Game mouse is on"), &how_to_leave(), NOTICE_SHOWN);
    }
    true
}

pub(super) fn reset(reason: &'static str) {
    AUTO.with(|a| {
        let mut s = a.get();
        s.on_reset();
        a.set(s);
    });
    stop(reason);
    hide_lock_notice();
}

pub(super) fn sync_auto() {
    if AUTO.with(|a| a.get().should_sync_auto(active())) {
        start_auto();
    }
}

fn start_with(manual: bool) -> bool {
    if active() { return true; }
    let pic = picture();
    if !CONNECTED.load(Ordering::Acquire) || !captured() || no_display()
        || !HAS_FRAME.load(Ordering::Acquire) || crate::toolbar::has_popup()
        || crate::toolbar::has_modal_popup()
        || unsafe { GetForegroundWindow() } != hwnd() || pic.is_invalid()
    { return false; }
    unsafe {
        // Only explicit user actions can move keyboard focus into the picture.
        if manual && GetFocus() != pic { let _ = SetFocus(Some(pic)); }
        if GetFocus() != pic { return false; }
        if !manual {
            // Foreground keyboard focus is not pointer consent: it may be on a
            // toolbar, another monitor, or another app that the user hasn't clicked.
            let mut p = POINT::default();
            if GetCursorPos(&mut p).is_err() || WindowFromPoint(p) != pic { return false; }
        }
        // SetFocus can synchronously trigger WM_SETFOCUS -> sync_auto.
        if active() {
            if manual { AUTO.with(|a| { let mut s = a.get(); s.on_manual_start(true); a.set(s); }); }
            return true;
        }
        let mut r = RECT::default();
        if GetWindowRect(pic, &mut r).is_err() || r.right - r.left < 8 || r.bottom - r.top < 8 { return false; }
        let x = r.left + (r.right - r.left) / 2;
        let y = r.top + (r.bottom - r.top) / 2;
        let anchor = RECT { left: x, top: y, right: x + 1, bottom: y + 1 };
        // Never trap the pointer if registration fails; never recenter it per event.
        if let Err(e) = register(Some(pic)) { log!("game mouse: raw input unavailable: {e}"); return false; }
        if let Err(e) = ClipCursor(Some(&anchor)) {
            let _ = register(None);
            log!("game mouse: cursor confinement unavailable: {e}"); return false;
        }
        let mut applied = anchor;
        let _ = GetClipCursor(&mut applied);
        LOCK.set(Some(applied));
        AUTO.with(|a| {
            let mut s = a.get();
            s.manual = manual;
            if manual {
                s.auto_suppressed = false;
            }
            a.set(s);
        });
        set_active(true);
        SetCursor(None);
    }
    hide_lock_notice();
    set_host_cursor(None);
    log!("game mouse: started ({})", if manual { "manual" } else { "auto" });
    show_title(hwnd());
    // The pointer is gone now; say how to get it back (an automatic start, once a session).
    if !manual && !AUTO_NOTICE_SHOWN.replace(true) {
        super::notice::show(tr("游戏鼠标已开启", "Game mouse is on"), &how_to_leave(), NOTICE_SHOWN);
    }
    true
}

pub(super) fn stop(reason: &'static str) { end_capture(true, reason); }

fn end_capture(release_buttons: bool, reason: &'static str) {
    AUTO.with(|a| {
        let mut s = a.get();
        s.on_stop();
        a.set(s);
    });
    // Focus, capture, popup and session resets also end ordinary absolute ownership.
    invalidate_absolute_position();
    let Some(ours) = LOCK.take() else { return };
    set_active(false);
    LOCK_NOTICE_SHOWN.set(false);
    super::notice::hide();
    // A press that was going on belongs to this capture, not the next one.
    ESC.set(EscHold::default());
    unsafe {
        // Don't undo a *different* app's clip after it has taken foreground.
        let mut current = RECT::default();
        let release = match GetClipCursor(&mut current) {
            Ok(()) => current == ours,
            Err(_) => GetForegroundWindow() == hwnd(),
        };
        if release { let _ = ClipCursor(None); }
        let _ = register(None);
        let _ = KillTimer(Some(picture()), TIMER);
    }
    MOTION.set(Motion::EMPTY);
    if release_buttons {
        let held = BUTTONS.replace(0);
        RELEASED_BUTTONS.set(RELEASED_BUTTONS.get() | held);
        for button in 0..5 {
            if held & (1 << button) != 0 { send(Msg::MouseButton { button, down: false }); }
        }
    } else if BUTTONS.get() != 0 && super::active() {
        // Switching to desktop mode mid-drag is not a physical button release.
        unsafe { SetCapture(picture()); }
    }
    show_title(hwnd());
    refresh_cursor(picture());
    log!("game mouse: stopped ({reason})");
}

pub(super) fn stale_button_up(bit: u8, down: bool) -> bool {
    skip_button_up(&RELEASED_BUTTONS, bit, down)
}

// One pressed set across both modes: a desktop RMB-down may itself cause a game
// to hide the cursor. The matching Up then arrives as relative input.
pub(super) fn record_sent(msg: &Msg) {
    match *msg {
        Msg::MouseButton { button, down } if button < 5 => {
            let bit = 1u8 << button;
            BUTTONS.set(if down { BUTTONS.get() | bit } else { BUTTONS.get() & !bit });
        }
        Msg::ReleaseAll => BUTTONS.set(0),
        _ => {}
    }
}
fn button_changed(button: u8, down: bool) -> bool {
    (BUTTONS.get() & (1 << button) != 0) != down
}
pub(super) fn button(button: u8, down: bool) {
    if button_changed(button, down) { send(Msg::MouseButton { button, down }); }
}

#[derive(Clone, Copy)]
struct Motion {
    dx: i16, dy: i16,
    last: Option<Instant>,
}
impl Motion {
    const EMPTY: Self = Self { dx: 0, dy: 0, last: None };
    fn add(&mut self, x: i16, y: i16) -> bool {
        let (Some(dx), Some(dy)) = (self.dx.checked_add(x), self.dy.checked_add(y)) else { return false };
        (self.dx, self.dy) = (dx, dy);
        true
    }
}

/// One tail timer during movement only. First motion is immediate; don't overwrite
/// deltas like absolute positions. Flush before each click, wheel or key.
pub(super) fn flush() {
    let m = MOTION.get();
    if (m.dx, m.dy) != (0, 0) {
        MOTION.set(Motion { last: Some(Instant::now()), ..Motion::EMPTY });
        unsafe { let _ = KillTimer(Some(picture()), TIMER); }
        if CONNECTED.load(Ordering::Acquire) && super::active() && let Some(s) = STATE.get() {
            let _ = s.ctrl.send(Msg::MouseDelta { dx: m.dx, dy: m.dy });
        }
    }
}

pub(super) fn raw(lp: LPARAM) {
    if !active() || !CONNECTED.load(Ordering::Acquire) || !super::active() { return; }
    let mut r = RAWINPUT::default();
    let mut n = size_of::<RAWINPUT>() as u32;
    let m = unsafe {
        if GetRawInputData(HRAWINPUT(lp.0 as _), RID_INPUT, Some((&raw mut r).cast()), &mut n,
            size_of::<RAWINPUTHEADER>() as u32) != size_of::<RAWINPUT>() as u32 || r.header.dwType != RIM_TYPEMOUSE.0
        { return; }
        r.data.mouse
    };
    if m.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 { return; } // digitizer, not a relative mouse
    let cap = |x: i32| x.clamp(i16::MIN as _, i16::MAX as _) as i16;
    let (x, y) = (cap(m.lLastX), cap(m.lLastY));
    if (x, y) == (0, 0) { return; }
    let mut pending = MOTION.get();
    let mut needs_timer = (pending.dx, pending.dy) == (0, 0);
    if !pending.add(x, y) {
        needs_timer = true;
        flush();
        pending = MOTION.get();
        pending.add(x, y);
    }
    MOTION.set(pending);
    if (pending.dx, pending.dy) == (0, 0) {
        unsafe { let _ = KillTimer(Some(picture()), TIMER); }
    } else if pending.last.is_none_or(|last| last.elapsed() >= Duration::from_millis(4)) {
        flush();
    } else if needs_timer && unsafe { SetTimer(Some(picture()), TIMER, 4, None) } == 0 {
        flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holding_esc_leaves_game_mouse_once_per_press() {
        let mut e = EscHold::default();
        assert!(!e.on_esc(true, 5000));
        // Auto-repeat while held; a quick tap never gets there.
        assert!(!e.on_esc(true, 5500));
        assert!(e.on_esc(true, 6000));
        assert!(!e.on_esc(true, 6100));
        assert!(!e.on_esc(false, 6200));
        assert!(!e.on_esc(true, 9000));
        assert!(!e.on_esc(false, 9100));
        assert!(!e.on_esc(true, 9200));
        // Its key-up was missed (focus went elsewhere): a later tap is a new press.
        let mut e = EscHold::default();
        assert!(!e.on_esc(true, 20_000));
        assert!(!e.on_esc(true, 30_000));
        assert!(!e.on_esc(true, 30_400));
        assert!(e.on_esc(true, 31_000));
        // The slowest keyboard delay: the first repeat a second after the press.
        let mut e = EscHold::default();
        assert!(!e.on_esc(true, 40_000));
        assert!(e.on_esc(true, 41_000));
        // The hook's clock wraps.
        let mut e = EscHold::default();
        assert!(!e.on_esc(true, u32::MAX - 100));
        assert!(e.on_esc(true, 900));
    }

    #[test]
    fn game_mouse_absolute_press_has_relative_release() {
        record_sent(&Msg::ReleaseAll);
        SKIP_UP.set(2); // recapture click lost its Up outside the picture
        assert!(!skip_button_up(&SKIP_UP, 2, true)); // this Down starts a new gesture
        assert!(!skip_button_up(&SKIP_UP, 2, false));
        record_sent(&Msg::MouseButton { button: 1, down: true }); // absolute: hold to look
        assert!(button_changed(1, false)); // release after auto-capture
        record_sent(&Msg::MouseButton { button: 1, down: false });
        assert!(!button_changed(1, false));
    }

    #[test]
    fn game_mouse_accumulates_both_axes_without_partial_overflow() {
        let mut p = Motion::EMPTY;
        assert!(p.add(-1200, 32000));
        assert!(p.add(2200, -100));
        assert!(!p.add(7, 1000));
        assert_eq!((p.dx, p.dy), (1000, 31900));
        assert!(p.add(-1000, -31900));
        assert_eq!((p.dx, p.dy), (0, 0));
    }

    #[test]
    fn only_active_manual_off_with_a_live_hint_shows_remote_lock_notice() {
        assert!(show_remote_lock_notice(true, true, false, false));
        assert!(!show_remote_lock_notice(false, true, false, false));
        assert!(!show_remote_lock_notice(true, false, false, false));
        assert!(!show_remote_lock_notice(true, true, true, false));
        assert!(!show_remote_lock_notice(true, true, false, true));
    }
}
