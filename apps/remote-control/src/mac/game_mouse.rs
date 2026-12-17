//! AppKit owns the cursor only while the focused picture accepts input.
//! The network thread only publishes intent. AppKit reconciles it in run_loop.
use super::*;
use crate::game_mouse_state::{AutoAction, AutoState, CONNECTED, HINT, set_active};
pub(super) use crate::game_mouse_state::active;
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGDisplayBounds, CGError, CGMainDisplayID,
    CGWarpMouseCursorPosition,
};
use objc2_quartz_core::{CATextLayer, kCAAlignmentCenter};
use std::time::{Duration, Instant};

static RESET: AtomicBool = AtomicBool::new(false);
static FRAME: AtomicBool = AtomicBool::new(false);

thread_local! {
    static AUTO: Cell<AutoState> = const { Cell::new(AutoState::DEFAULT) };
    static ESC: Cell<Option<Instant>> = const { Cell::new(None) };
    static BUTTONS: Cell<u8> = const { Cell::new(0) };
    static MOTION: Cell<Motion> = Cell::new(Motion::default());
    static NOTICE: Cell<Option<(Retained<CATextLayer>, Instant)>> = const { Cell::new(None) };
    static AUTO_NOTIFIED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn begin_hint_stream() -> u32 {
    let mut hint = HINT.lock().unwrap();
    FRAME.store(false, Ordering::Release);
    RESET.store(true, Ordering::Release);
    hint.next()
}

pub(crate) fn remote_hint(stream: u32, want: bool) {
    HINT.lock().unwrap().update(stream, want);
}

pub(crate) fn connected(on: bool) {
    CONNECTED.store(on, Ordering::Release);
    if !on { begin_hint_stream(); }
}

pub(crate) fn request_stop() {
    let mut hint = HINT.lock().unwrap();
    hint.want = false;
    hint.suppressed = false;
    RESET.store(true, Ordering::Release);
}

// The control writer may see a display switch before the next UI event.
pub(crate) fn accepts_motion(relative: bool, tick: Option<u32>, now: u64) -> bool {
    (!relative || !RESET.load(Ordering::Acquire))
        && crate::game_mouse_state::accepts_motion(relative, tick, now)
}

pub(super) fn frame_shown() {
    FRAME.store(true, Ordering::Release);
}

pub(super) fn available() -> bool {
    window::input() && CONNECTED.load(Ordering::Acquire) && FRAME.load(Ordering::Acquire)
        && !window::no_display() && !window::is_closed() && !CLOSE_REQ.load(Ordering::Acquire)
        && !MINIATURIZED.load(Ordering::Acquire) && !TRANSITION.load(Ordering::Acquire)
}

fn focused(win: &NSWindow, view: &PictureView) -> bool {
    win.isKeyWindow() && win.isVisible() && NSApplication::sharedApplication(win.mtm()).isActive()
        && win.attachedSheet().is_none()
        && win.firstResponder().is_some_and(|r| std::ptr::eq(&*r, view as &NSResponder))
}

fn start(win: &NSWindow, view: &PictureView, manual: bool) -> bool {
    if active() || !available() || (!manual && !input_active()) || !focused(win, view)
        || RESET.load(Ordering::Acquire)
    {
        return false;
    }
    let size = view.bounds().size;
    if size.width < 8.0 || size.height < 8.0 { return false; }
    let mouse = NSEvent::mouseLocation();
    let p = view.convertPoint_fromView(win.convertPointFromScreen(mouse), None);
    let visible = |pt| NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(pt, 0, win.mtm()) == win.windowNumber();
    let inside = resume_hit(size, Some(window::stream_size()), p) && visible(mouse);
    // A hint must never take a pointer from the toolbar, letterbox, or another window.
    // A menu command can place it inside the picture once, never once per move.
    if !inside {
        if !manual { return false; }
        let center = NSPoint::new(size.width / 2., size.height / 2.);
        let pt = win.convertPointToScreen(view.convertPoint_toView(center, None));
        if !visible(pt) { return false; }
        // AppKit and Quartz have opposite Y origins on the primary display.
        let quartz = NSPoint::new(pt.x, CGDisplayBounds(CGMainDisplayID()).size.height - pt.y);
        if CGWarpMouseCursorPosition(quartz) != CGError::Success { return false; }
    }
    if !manual {
        let hint = HINT.lock().unwrap();
        if !hint.want || hint.suppressed { return false; }
    }
    let result = CGAssociateMouseAndMouseCursorPosition(false);
    if result != CGError::Success {
        log!("game mouse: could not detach cursor: {result:?}");
        return false;
    }
    NSCursor::hide();
    set_active(true);
    let mut state = AUTO.get();
    if manual {
        state.on_manual_start(true);
        if !input_active() { set_released(false); }
    }
    AUTO.set(state);
    window::set_host_cursor(None);
    cursor_changed();
    refresh_chrome();
    if manual || !AUTO_NOTIFIED.replace(true) {
        notice(view, tr("游戏鼠标已开启 · 长按 Esc 退出", "Game mouse on · Hold Esc to leave"));
    }
    true
}

fn end_capture(release_buttons: bool) {
    if !active() { return; }
    set_active(false);
    let result = CGAssociateMouseAndMouseCursorPosition(true);
    NSCursor::unhide();
    if result != CGError::Success { log!("game mouse: could not restore cursor: {result:?}"); }
    let mut state = AUTO.get();
    state.on_stop();
    AUTO.set(state);
    MOTION.set(Motion::default());
    ESC.set(None);
    clear_notice();
    if release_buttons {
        let held = BUTTONS.replace(0);
        for button in 0..5 {
            if held & (1 << button) != 0 {
                window::send_input(Msg::MouseButton { button, down: false });
            }
        }
    }
    reset_local_cursor();
    refresh_chrome();
}

pub(super) fn stop() {
    end_capture(true);
}

pub(super) fn manual_release(release_input: bool) {
    let mut state = AUTO.get();
    {
        let mut hint = HINT.lock().unwrap();
        hint.suppressed = hint.want;
        state.remote_want = hint.want;
        state.on_manual_release(release_input, active());
    }
    AUTO.set(state);
    stop();
    cursor_changed();
    refresh_chrome();
}

pub(super) fn show_arrow() -> bool {
    let state = AUTO.get();
    state.auto_suppressed && state.remote_want && !state.rearm_on_click
}

pub(super) fn toggle() {
    if active() {
        manual_release(false);
        return;
    }
    let Some((win, view)) = UI.with_borrow(|ui| ui.as_ref().map(|u| (u.window.clone(), u.view.clone()))) else { return };
    if !available() { return; }
    win.makeFirstResponder(Some(&view));
    if start(&win, &view, true) {
        HINT.lock().unwrap().suppressed = false;
    } else {
        notice(&view, tr("游戏鼠标未开启，请点击画面后重试", "Click the picture and retry Game mouse"));
    }
}

pub(super) fn resume(view: &PictureView) {
    let mut state = AUTO.get();
    if !state.take_rearm() { return; }
    AUTO.set(state);
    let want = {
        let mut hint = HINT.lock().unwrap();
        hint.suppressed = false;
        hint.want
    };
    if let Some(win) = view.window() {
        start(&win, view, !want);
    }
}

// Escape need not auto-repeat on macOS. The ordinary down/up still go to the game.
pub(super) fn escape(down: bool, repeat: bool) {
    if !down {
        // Key-up can arrive between the one-second deadline and the next UI tick.
        if escape_due(ESC.take()) { manual_release(false); }
    } else if !repeat && active() {
        ESC.set(Some(Instant::now()));
    }
}

fn escape_due(pressed: Option<Instant>) -> bool {
    pressed.is_some_and(|start| start.elapsed() >= Duration::from_secs(1))
}

pub(super) fn sync(win: &NSWindow, view: &PictureView) {
    if let Some((layer, until)) = NOTICE.take() {
        if Instant::now() >= until { layer.removeFromSuperlayer(); }
        else { NOTICE.set(Some((layer, until))); }
    }
    if RESET.swap(false, Ordering::AcqRel) {
        stop();
        AUTO.set(AutoState::DEFAULT);
        cursor_changed();
        refresh_chrome();
    }
    if active() && (!available() || !focused(win, view)) {
        stop();
        return;
    }
    if escape_due(ESC.get()) {
        manual_release(false);
    }
    let hint = *HINT.lock().unwrap();
    let mut state = AUTO.get();
    let before = show_arrow();
    state.auto_suppressed = hint.suppressed;
    let action = state.on_remote(hint.want, active());
    AUTO.set(state);
    if before != show_arrow() {
        cursor_changed();
        refresh_chrome();
    }
    match action {
        AutoAction::StartAuto => { start(win, view, false); }
        // A game can hide/show its cursor in the middle of a physical drag.
        AutoAction::Stop => end_capture(false),
        AutoAction::None => {}
    }
    if MOTION.get().due() { flush(); }
}

pub(crate) fn clear_buttons() {
    BUTTONS.set(0);
}

/// Keep a single pressed set across absolute and relative mode. This also
/// consumes late ups after release and the up of the click used to resume.
pub(super) fn accept_button(button: u8, down: bool) -> bool {
    let bit = 1 << button;
    let held = BUTTONS.get();
    if (held & bit != 0) == down { return false; }
    BUTTONS.set(held ^ bit);
    true
}

const PACE: Duration = Duration::from_millis(4);

#[derive(Clone, Copy, Default)]
struct Motion {
    x: f64,
    y: f64,
    last: Option<Instant>,
}

impl Motion {
    fn add(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() { return; }
        let cap = |v: f64| v.clamp(i16::MIN.into(), i16::MAX.into());
        self.x += cap(dx);
        self.y += cap(dy);
    }

    fn pending(self) -> bool { self.x.abs() >= 1. || self.y.abs() >= 1. }
    fn due(self) -> bool { self.pending() && self.last.is_none_or(|last| last.elapsed() >= PACE) }

    // Retain sub-point trackpad motion. Large accumulated deltas are split
    // into signed wire-sized steps, never wrapped or discarded.
    fn take(&mut self) -> Option<(i16, i16)> {
        if !self.pending() { return None; }
        let (dx, dy) = (self.x as i16, self.y as i16);
        self.x -= f64::from(dx);
        self.y -= f64::from(dy);
        Some((dx, dy))
    }
}

pub(super) fn motion(dx: f64, dy: f64) {
    if !CONNECTED.load(Ordering::Acquire) { return; }
    let mut m = MOTION.get();
    m.add(dx, dy);
    MOTION.set(m);
    if m.due() { flush(); }
}

/// Shorten the normal AppKit wait only when a pending movement needs sending.
pub(super) fn wait_seconds() -> f64 {
    let m = MOTION.get();
    if m.pending() && let Some(last) = m.last {
        PACE.saturating_sub(last.elapsed()).as_secs_f64()
    } else { 0.03 }
}

pub(crate) fn flush() {
    let mut m = MOTION.get();
    if !m.pending() { return; }
    if active() && CONNECTED.load(Ordering::Acquire) && !RESET.load(Ordering::Acquire) {
        while let Some((dx, dy)) = m.take() {
            window::send_input(Msg::MouseDelta { dx, dy });
        }
        m.last = Some(Instant::now());
        MOTION.set(m);
    } else {
        MOTION.set(Motion::default());
    }
}

fn clear_notice() {
    if let Some((layer, _)) = NOTICE.take() { layer.removeFromSuperlayer(); }
}

/// A layer doesn't take keyboard focus or intercept clicks in full screen.
fn notice(view: &PictureView, text: &str) {
    clear_notice();
    let Some(parent) = view.layer() else { return };
    let layer = CATextLayer::new();
    let width = view.bounds().size.width.min(330.);
    let left = (view.bounds().size.width - width) / 2.;
    layer.setFrame(NSRect::new(NSPoint::new(left, 24.), NSSize::new(width, 22.)));
    layer.setContentsScale(view.window().map_or(1., |win| win.backingScaleFactor()));
    layer.setBackgroundColor(Some(&objc2_core_graphics::CGColor::new_generic_gray(0.07, 0.85)));
    layer.setForegroundColor(Some(&objc2_core_graphics::CGColor::new_generic_gray(1., 1.)));
    layer.setCornerRadius(6.);
    layer.setFontSize(14.);
    // SAFETY: CATextLayer copies the NSString, and kCAAlignmentCenter is a Quartz constant.
    unsafe {
        layer.setString(Some(&NSString::from_str(text)));
        layer.setAlignmentMode(kCAAlignmentCenter);
    }
    parent.addSublayer(&layer);
    NOTICE.set(Some((layer, Instant::now() + Duration::from_secs(5))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_motion_survives_flushes_and_direction_changes() {
        let mut m = Motion::default();
        m.add(0.5, -0.75);
        assert_eq!(m.take(), None);
        m.add(0.75, -0.5);
        assert_eq!(m.take(), Some((1, -1)));
        assert_eq!(m.take(), None);
        m.add(-1.25, 1.25);
        assert_eq!(m.take(), Some((-1, 1)));
        assert_eq!(m.take(), None);
        m.add(2., -6.);
        m.add(-2., 6.);
        assert_eq!(m.take(), None);
    }

    #[test]
    fn motion_preserves_both_axes_across_wire_limits() {
        let mut m = Motion::default();
        m.add(f64::NAN, 10.);
        m.add(10., f64::INFINITY);
        m.add(32000., -32000.);
        m.add(1000., -1000.);
        assert_eq!(m.take(), Some((i16::MAX, i16::MIN)));
        assert_eq!(m.take(), Some((233, -232)));
        assert_eq!(m.take(), None);
    }

    #[test]
    fn pressed_buttons_survive_mode_changes_but_not_release_all() {
        clear_buttons();
        for button in 0..5 {
            assert!(!accept_button(button, false)); // includes the click used to resume
            assert!(accept_button(button, true));
            assert!(!accept_button(button, true));
        }
        assert!(accept_button(1, false)); // desktop down, game up
        assert!(!accept_button(1, false));
        clear_buttons();
        for button in 0..5 {
            assert!(!accept_button(button, false)); // physical up after manual exit
            assert!(accept_button(button, true));
            assert!(accept_button(button, false));
        }
    }

    #[test]
    fn held_escape_needs_no_key_repeat_and_a_tap_cancels_it() {
        assert!(!escape_due(None));
        assert!(!escape_due(Some(Instant::now())));
        ESC.set(Some(Instant::now()));
        escape(false, false);
        assert!(ESC.get().is_none());
        assert!(escape_due(Some(Instant::now() - Duration::from_secs(1))));
    }
}
