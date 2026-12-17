//! Game mouse policy shared by the Windows and AppKit viewers. Capture itself
//! belongs to the UI thread. The control reader publishes hints and the writer
//! checks each queued movement against the most recent mode transition.
use std::sync::{Mutex, atomic::{AtomicBool, AtomicU64, Ordering}};

use crate::window::STATE;

pub(crate) static CONNECTED: AtomicBool = AtomicBool::new(false);
// Upper bits: last capture transition in local InputTick milliseconds. Low bit: relative mode.
static MODE: AtomicU64 = AtomicU64::new(0);
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AutoAction {
    #[default]
    None,
    StartAuto,
    Stop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AutoState {
    pub(crate) remote_want: bool,
    pub(crate) auto_suppressed: bool,
    pub(crate) manual: bool,
    pub(crate) rearm_on_click: bool,
}

impl AutoState {
    pub(crate) const DEFAULT: Self = Self { remote_want: false, auto_suppressed: false, manual: false, rearm_on_click: false };

    pub(crate) fn on_remote(&mut self, want: bool, is_active: bool) -> AutoAction {
        if want {
            self.remote_want = true;
            if self.should_sync_auto(is_active) {
                AutoAction::StartAuto
            } else {
                AutoAction::None
            }
        } else {
            self.remote_want = false;
            self.auto_suppressed = false;
            if is_active && !self.manual {
                AutoAction::Stop
            } else {
                AutoAction::None
            }
        }
    }

    pub(crate) fn on_manual_start(&mut self, is_active: bool) {
        self.rearm_on_click = false;
        self.auto_suppressed = false;
        if is_active {
            self.manual = true;
        }
    }

    pub(crate) fn on_manual_release(&mut self, release_input: bool, is_active: bool) {
        self.rearm_on_click = release_input && (is_active || self.remote_want || self.rearm_on_click);
        if self.remote_want {
            self.auto_suppressed = true;
        }
    }

    pub(crate) fn take_rearm(&mut self) -> bool {
        if !self.rearm_on_click { return false; }
        self.rearm_on_click = false;
        self.auto_suppressed = false;
        true
    }

    pub(crate) fn on_stop(&mut self) {
        self.manual = false;
    }

    pub(crate) fn on_reset(&mut self) {
        *self = Self::DEFAULT;
    }

    pub(crate) fn should_sync_auto(&self, is_active: bool) -> bool {
        self.remote_want && !self.auto_suppressed && !self.rearm_on_click && !is_active
    }
}

pub(crate) fn active() -> bool { MODE.load(Ordering::Acquire) & 1 != 0 }

pub(crate) fn set_active(on: bool) {
    if let Some(s) = STATE.get() {
        MODE.store((s.ctrl.elapsed_ms() << 1) | u64::from(on), Ordering::Release);
    }
}

/// Discard queued motion from the previous capture and stale game turns, not buttons/keys.
pub(crate) fn accepts_motion(relative: bool, tick: Option<u32>, now: u64) -> bool {
    (!relative || CONNECTED.load(Ordering::Acquire)) && permits(MODE.load(Ordering::Acquire), relative, tick, now)
}

fn permits(mode: u64, relative: bool, tick: Option<u32>, now: u64) -> bool {
    if relative != (mode & 1 != 0) { return false; }
    let Some(tick) = tick else { return !relative };
    let age = (now as u32).wrapping_sub(tick) as u64;
    age <= now.saturating_sub(mode >> 1) && (!relative || age < 250)
}

// The control reader can receive the only "on" edge before our window or first frame exists.
// Keep the latest intent for this reader only; reconnects must never replay the old game's hint.
#[derive(Clone, Copy, Default)]
// Suppression is captured at receipt time: an old queued off/on must not unlock a manual release.
pub(crate) struct Hint {
    pub(crate) stream: u32,
    pub(crate) want: bool,
    pub(crate) suppressed: bool,
}
pub(crate) static HINT: Mutex<Hint> = Mutex::new(Hint { stream: 0, want: false, suppressed: false });
impl Hint {
    pub(crate) fn next(&mut self) -> u32 {
        self.stream = self.stream.wrapping_add(1);
        self.want = false;
        self.suppressed = false;
        self.stream
    }
    pub(crate) fn update(&mut self, stream: u32, want: bool) -> bool {
        if self.stream != stream { return false; }
        self.want = want;
        if !want { self.suppressed = false; }
        true
    }
    pub(crate) fn current(&self, stream: u32, want: bool) -> Option<bool> {
        (self.stream == stream && self.want == want).then_some(self.suppressed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_mouse_stale_off_does_not_stop_capture_or_rearm_manual_release() {
        let mut h = Hint::default();
        let stream = h.next();
        h.update(stream, true);
        h.update(stream, false);
        h.update(stream, true); // all three edges queued before UI dispatch
        assert_eq!(h.current(stream, false), None);
        assert_eq!(h.current(stream, true), Some(false));
        h.suppressed = h.want; // user releases before those queued events are handled
        assert_eq!(h.current(stream, false), None);
        assert_eq!(h.current(stream, true), Some(true));
        h.update(stream, false);
        h.update(stream, true);
        assert_eq!(h.current(stream, true), Some(false)); // a genuinely new capture is allowed
    }

    #[test]
    fn game_mouse_early_hint_belongs_to_its_reader() {
        let mut h = Hint::default();
        let first = h.next();
        assert!(h.update(first, true)); // before HWND/first present
        assert!(h.want);
        let next = h.next();
        assert!(!h.want);
        assert!(!h.update(first, true));
        assert!(h.update(next, true));
        assert!(h.update(next, false));
        assert!(!h.want); // release before first frame must not capture
    }

    #[test]
    fn game_mouse_drops_old_motion_after_capture_release_and_reentry() {
        let mode = |ms: u64, on: bool| (ms << 1) | u64::from(on);
        assert!(permits(0, false, Some(10), 12));
        assert!(!permits(mode(20, true), false, Some(19), 26)); // paced desktop move
        assert!(permits(mode(20, true), true, Some(25), 26));
        assert!(!permits(mode(20, true), true, Some(25), 300)); // blocked network write
        assert!(!permits(mode(300, false), true, Some(299), 300));
        assert!(permits(mode(300, false), false, Some(300), 301));
        assert!(!permits(mode(315, true), true, Some(299), 317)); // previous game capture
        let wrap = 1u64 << 32;
        assert!(permits(mode(wrap - 10, true), true, Some(u32::MAX), wrap + 1));
    }

    #[test]
    fn auto_state_remote_true_starts_and_false_stops() {
        let mut s = AutoState::DEFAULT;
        assert_eq!(s.on_remote(true, false), AutoAction::StartAuto);
        assert!(s.remote_want);
        assert!(!s.auto_suppressed);
        assert_eq!(s.on_remote(false, true), AutoAction::Stop);
        assert!(!s.remote_want);
        assert!(!s.auto_suppressed);
    }

    #[test]
    fn auto_state_manual_release_suppresses_until_remote_false() {
        let mut s = AutoState::DEFAULT;
        assert_eq!(s.on_remote(true, false), AutoAction::StartAuto);
        s.on_manual_release(false, true);
        s.on_stop();
        assert!(s.remote_want);
        assert!(s.auto_suppressed);
        assert!(!s.should_sync_auto(false));
        // Repeated remote true does NOT re-grab while suppressed.
        assert_eq!(s.on_remote(true, false), AutoAction::None);
        // Remote false clears suppression without stopping an already-inactive session.
        assert_eq!(s.on_remote(false, false), AutoAction::None);
        assert!(!s.remote_want);
        assert!(!s.auto_suppressed);
        // Next remote true auto-starts again.
        assert_eq!(s.on_remote(true, false), AutoAction::StartAuto);
    }

    #[test]
    fn release_waits_for_one_picture_click_even_across_focus_and_hint_changes() {
        let mut s = AutoState::DEFAULT;
        s.on_manual_release(true, false);
        assert!(!s.take_rearm()); // ordinary desktop
        s.on_manual_release(true, true); // manual game capture with no host hint
        s.on_stop();
        assert!(s.take_rearm());
        assert!(!s.take_rearm());
        s.on_remote(true, false);
        s.on_manual_release(true, false); // host wants capture, but the viewer lost focus
        s.on_stop();
        assert!(s.auto_suppressed);
        assert!(!s.should_sync_auto(false));
        s.on_remote(false, false);
        assert_eq!(s.on_remote(true, false), AutoAction::None);
        assert!(s.take_rearm());
        assert!(s.should_sync_auto(false));
        assert!(!s.take_rearm());
        s.on_manual_release(true, true);
        s.on_manual_release(false, true); // explicit off / held Esc overrides a pending click
        assert!(!s.take_rearm());
        assert!(s.auto_suppressed);
    }

    #[test]
    fn auto_state_manual_start_ignores_remote_false() {
        let mut s = AutoState::DEFAULT;
        s.on_manual_start(true);
        assert!(s.manual);
        assert!(!s.auto_suppressed);
        assert_eq!(s.on_remote(false, true), AutoAction::None);
        assert!(s.manual);
    }

    #[test]
    fn auto_state_reset_clears_remote_want_and_suppression() {
        let mut s = AutoState::DEFAULT;
        assert_eq!(s.on_remote(true, false), AutoAction::StartAuto);
        s.on_manual_release(true, true);
        assert!(s.rearm_on_click);
        assert!(s.remote_want);
        assert!(s.auto_suppressed);
        s.on_reset();
        assert_eq!(s, AutoState::DEFAULT);
    }
}
