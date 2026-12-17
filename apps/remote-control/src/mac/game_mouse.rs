//! AppKit owns the cursor only while the focused picture accepts input.
//! The network thread only publishes intent. AppKit reconciles it in run_loop.
use super::*;
use crate::game_mouse_state::{CONNECTED, HINT, set_active};
pub(super) use crate::game_mouse_state::active;
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGDisplayBounds, CGError, CGMainDisplayID,
    CGWarpMouseCursorPosition,
};
use objc2_quartz_core::{CATextLayer, kCAAlignmentCenter};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

static RESET: AtomicBool = AtomicBool::new(false);
static FRAME: AtomicBool = AtomicBool::new(false);
// Zero for normal MouseDelta. Otherwise the physical display size, not the
// downscaled stream or Retina view size. Published before enabling capture.
static CENTER_SIZE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Auto,        // Follow explicit host pointer-lock hints.
    Fullscreen,  // Also handle games which keep the Windows cursor unclipped.
    Relative,    // Force raw relative input, including in windowed games.
}

#[derive(Clone, Copy)]
struct Scan {
    revision: u64,
    requested: Instant,
    confirmed: Option<Instant>,
}

thread_local! {
    static CHOICE: Cell<Choice> = const { Cell::new(Choice::Auto) };
    static SCAN: Cell<Option<Scan>> = const { Cell::new(None) };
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
    if HINT.lock().unwrap().update(stream, want) {
        cursor_changed();
        refresh_chrome();
    }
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

// The Windows host converts normalized coordinates with integer truncation
// over [0, pixels-1]. Choose the first wire value mapping to the desired pixel.
fn center_axis(pixels: u32, step: i16) -> u16 {
    let last = i64::from(pixels.saturating_sub(1).max(1));
    let px = (i64::from(pixels / 2) + i64::from(step)).clamp(0, last);
    (px as u64 * 65535).div_ceil(last as u64) as u16
}

fn wire_motion(size: u64, dx: i16, dy: i16) -> Msg {
    if size == 0 { return Msg::MouseDelta { dx, dy }; }
    Msg::MouseMove { x: center_axis((size >> 32) as u32, dx), y: center_axis(size as u32, dy) }
}

/// Convert only after filtering and coalescing: two equal offsets represent
/// two turns. An ordinary desktop move to the same pixel can be discarded.
pub(crate) fn prepare_wire(msg: &mut Msg) {
    if let Msg::MouseDelta { dx, dy } = *msg {
        *msg = wire_motion(CENTER_SIZE.load(Ordering::Acquire), dx, dy);
    }
}

fn fullscreen_app(list: &[crate::proto::WindowDesc], display: usize) -> bool {
    // The host enumerates in Z-order. Ignore minimized windows, but do not
    // look through a foreground dialog or a window on a different display.
    list.iter().find(|w| !w.minimized).is_some_and(|w| {
        usize::from(w.monitor) == display && w.rx == 0 && w.ry == 0
            && w.rw == u16::MAX && w.rh == u16::MAX
    })
}

impl Scan {
    fn observe(&mut self, revision: u64, list: &[crate::proto::WindowDesc], display: usize, now: Instant) {
        self.revision = revision;
        self.confirmed = fullscreen_app(list, display).then_some(now);
    }

    fn current(&self, now: Instant) -> bool {
        self.confirmed.is_some_and(|t| now.duration_since(t) <= Duration::from_secs(2))
    }
}

fn stop_scan() {
    if SCAN.take().is_some() { window::request_remote_windows(false); }
}

// Desktop viewers get one snapshot per WatchWindows(LIST), not a live
// subscription. Only request metadata while the user has opted in and this
// window has focus. Discard stale snapshots on release or a missed reply.
fn fullscreen_size() -> Option<u64> {
    let now = Instant::now();
    let mut scan = SCAN.get().unwrap_or_else(|| {
        let revision = window::remote_windows_revision();
        window::request_remote_windows(true);
        Scan { revision, requested: now, confirmed: None }
    });
    if let Some((revision, windows)) = window::remote_windows_since(scan.revision) {
        scan.observe(revision, &windows, window::monitors().0, now);
    }
    if now.duration_since(scan.requested) >= Duration::from_millis(800) {
        window::request_remote_windows(true);
        scan.requested = now;
    }
    SCAN.set(Some(scan));
    if !scan.current(now) { return None; }
    let (width, height) = window::display_size()?;
    Some((u64::from(width) << 32) | u64::from(height))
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

fn start(win: &NSWindow, view: &PictureView, manual: bool, center: u64) -> bool {
    if active() || !available() || !input_active() || !focused(win, view)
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
    let result = CGAssociateMouseAndMouseCursorPosition(false);
    if result != CGError::Success {
        log!("game mouse: could not detach cursor: {result:?}");
        return false;
    }
    NSCursor::hide();
    CENTER_SIZE.store(center, Ordering::Release);
    set_active(true);
    log!("game mouse: capture started ({})", if center == 0 { "relative" } else { "screen center" });
    window::set_host_cursor(None);
    cursor_changed();
    refresh_chrome();
    if manual || !AUTO_NOTIFIED.replace(true) {
        notice(view, capture_label());
    }
    true
}

fn end_capture(release_buttons: bool) {
    if !active() { return; }
    set_active(false);
    let result = CGAssociateMouseAndMouseCursorPosition(true);
    NSCursor::unhide();
    if result != CGError::Success { log!("game mouse: could not restore cursor: {result:?}"); }
    log!("game mouse: capture stopped (motion queued: {})", MOTION.get().last.is_some());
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
    stop_scan();
    end_capture(true);
}

pub(super) fn enabled() -> bool {
    let hint = *HINT.lock().unwrap();
    CHOICE.get() != Choice::Auto || active() || (hint.want && !hint.suppressed)
}

pub(super) fn forced_relative() -> bool { CHOICE.get() == Choice::Relative }

pub(super) fn capture_label() -> &'static str {
    if CENTER_SIZE.load(Ordering::Acquire) != 0 {
        tr("游戏鼠标 · 屏幕中心 · 长按 Esc 退出", "Game mouse · Screen center · Hold Esc to leave")
    } else {
        tr("游戏鼠标 · 相对移动 · 长按 Esc 退出", "Game mouse · Relative · Hold Esc to leave")
    }
}

pub(super) fn show_arrow() -> bool { HINT.lock().unwrap().suppressed }

fn disable() {
    CHOICE.set(Choice::Auto);
    {
        let mut hint = HINT.lock().unwrap();
        hint.suppressed = hint.want;
    }
    stop();
    clear_notice();
    cursor_changed();
    refresh_chrome();
}

pub(super) fn toggle() {
    if enabled() { disable(); return; }
    if crate::quality::host_mac() { toggle_relative(); return; }
    if !available() { return; }
    let Some((win, view)) = current_view() else { return };
    win.makeFirstResponder(Some(&view));
    if !input_active() { set_released(false); }
    HINT.lock().unwrap().suppressed = false;
    CHOICE.set(Choice::Fullscreen);
    AUTO_NOTIFIED.set(false);
    notice(&view, tr("游戏鼠标待命 · 进入全屏游戏后锁定", "Game mouse ready · Waiting for full screen"));
    refresh_chrome();
}

fn current_view() -> Option<(Retained<NSWindow>, Retained<PictureView>)> {
    UI.with_borrow(|ui| ui.as_ref().map(|u| (u.window.clone(), u.view.clone())))
}

pub(super) fn toggle_relative() {
    if forced_relative() { disable(); return; }
    if !available() { return; }
    let Some((win, view)) = current_view() else { return };
    win.makeFirstResponder(Some(&view));
    if !input_active() { set_released(false); }
    stop();
    if start(&win, &view, true, 0) {
        HINT.lock().unwrap().suppressed = false;
        CHOICE.set(Choice::Relative);
    } else {
        notice(&view, tr("游戏鼠标未开启，请点击画面后重试", "Click the picture and retry Game mouse"));
    }
}

// Escape need not auto-repeat on macOS. The ordinary down/up still go to the game.
pub(super) fn escape(down: bool, repeat: bool) {
    if !down {
        // Key-up can arrive between the one-second deadline and the next UI tick.
        if escape_due(ESC.take()) { disable(); }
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
        CHOICE.set(Choice::Auto);
        clear_notice();
        cursor_changed();
        refresh_chrome();
    }
    if escape_due(ESC.get()) { disable(); }
    let hint = *HINT.lock().unwrap();
    if !active() && CHOICE.get() == Choice::Auto && (!hint.want || hint.suppressed) {
        return;
    }
    if !available() || !input_active() || !focused(win, view) {
        stop();
        return;
    }
    // Prefer an explicit lock signal. After seeing one, follow its release
    // into in-game menus even though the game window still fills the display.
    let center = if (hint.want && !hint.suppressed) || forced_relative() {
        if CHOICE.get() == Choice::Fullscreen { CHOICE.set(Choice::Auto); }
        stop_scan();
        Some(0)
    } else if CHOICE.get() == Choice::Fullscreen {
        fullscreen_size()
    } else { None };
    if active() && center != Some(CENTER_SIZE.load(Ordering::Acquire)) {
        // A game can switch cursor modes in the middle of a physical drag.
        end_capture(false);
    }
    if !active() && let Some(size) = center {
        start(win, view, false, size);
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

// A detached cursor need not move between NSView hit tests. Read the
// deltas once from the session application queue, including button drags.
pub(super) fn event(ev: &NSEvent) {
    use objc2_app_kit::NSEventType as Kind;
    if !active() || !input_active() || RESET.load(Ordering::Acquire) { return; }
    if !matches!(ev.r#type(), Kind::MouseMoved | Kind::LeftMouseDragged | Kind::RightMouseDragged | Kind::OtherMouseDragged) {
        return;
    }
    if !window::STATE.get().is_some_and(|s| s.focused.load(Ordering::Relaxed)) { return; }
    motion(ev.deltaX(), ev.deltaY());
}

fn motion(dx: f64, dy: f64) {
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
    fn center_offsets_round_trip_through_windows_pixel_mapping() {
        for pixels in [1280, 1920, 2160, 3840, 5121, 7680] {
            for step in [i16::MIN, -24, -1, 0, 1, 24, i16::MAX] {
                let wire = center_axis(pixels, step);
                let pixel = u32::from(wire) * (pixels - 1) / 65535;
                let expected = (pixels as i32 / 2 + i32::from(step)).clamp(0, pixels as i32 - 1);
                assert_eq!(pixel, expected as u32);
            }
        }
    }

    #[test]
    fn center_uses_physical_pixels_and_relative_mode_keeps_signed_deltas() {
        assert_eq!(wire_motion(0, 24, -1), Msg::MouseDelta { dx: 24, dy: -1 });
        let Msg::MouseMove { x, y } = wire_motion((3840 << 32) | 2160, 24, -1) else { panic!("expected center offset") };
        assert_eq!(u32::from(x) * 3839 / 65535, 1920 + 24);
        assert_eq!(u32::from(y) * 2159 / 65535, 1080 - 1);
    }

    #[test]
    fn only_the_front_fullscreen_window_on_this_display_qualifies() {
        use crate::proto::WindowDesc;
        let game = WindowDesc { rw: u16::MAX, rh: u16::MAX, ..Default::default() };
        let app = WindowDesc { rh: 64400, ..game.clone() };
        let mini = WindowDesc { minimized: true, ..game.clone() };
        assert!(!fullscreen_app(&[], 0));
        assert!(!fullscreen_app(std::slice::from_ref(&game), 1));
        assert!(!fullscreen_app(&[app, game.clone()], 0));
        assert!(!fullscreen_app(std::slice::from_ref(&mini), 0));
        assert!(fullscreen_app(&[mini, game], 0));
    }

    #[test]
    fn desktop_return_or_missing_replies_release_center_capture() {
        let now = Instant::now();
        let game = crate::proto::WindowDesc { rw: u16::MAX, rh: u16::MAX, ..Default::default() };
        let mut scan = Scan { revision: 0, requested: now, confirmed: None };
        assert!(!scan.current(now));
        scan.observe(1, &[game], 0, now);
        assert!(scan.current(now + Duration::from_millis(1000)));
        assert!(!scan.current(now + Duration::from_secs(3)));
        scan.observe(2, &[], 0, now);
        assert!(!scan.current(now));
    }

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
