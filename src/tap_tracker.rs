//! Platform-agnostic bookkeeping for a keyboard event tap that can silently
//! miss events (macOS CGEventTap).
//!
//! The tap can lose events: macOS disables it when its callback is slow
//! (`kCGEventTapDisabledByTimeout`, typically under CPU load), and Secure
//! Keyboard Entry hides keyboard events from taps entirely. A key-up lost that
//! way never reaches the daemon, so whatever it was driving (a virtual
//! modifier, a layer) stays stuck. [`KeyTracker`] remembers which keys the tap
//! has reported as held so that, once events are known to have been lost,
//! all of them can be released.
//!
//! There is no way to ask macOS which keys are physically held while the tap
//! consumes them: `CGEventSourceKeyState` (HID system state) reports such keys
//! as up. Recovery is therefore "release everything" at the moments events
//! are known to be lost, never a periodic comparison.

/// Number of key codes tracked (CGKeyCode 0–127).
pub const TRACKED_KEYS: usize = 128;

pub struct KeyTracker {
    /// Keys the tap has reported to the daemon as pressed and not yet released.
    down: [bool; TRACKED_KEYS],
}

impl Default for KeyTracker {
    fn default() -> Self { Self::new() }
}

impl KeyTracker {
    pub const fn new() -> Self {
        KeyTracker { down: [false; TRACKED_KEYS] }
    }

    /// Record a key event seen by the tap. Returns the `pressed` value to
    /// forward to the daemon, or `None` to drop it.
    ///
    /// Presses are always forwarded. A release is dropped when the key is not
    /// reported down: either the daemon never saw the press, or
    /// [`release_all`] already released it, and a second release must not
    /// follow.
    ///
    /// [`release_all`]: KeyTracker::release_all
    pub fn on_key(&mut self, key: u16, pressed: bool) -> Option<u8> {
        let Some(i) = index(key) else {
            // Untracked code: forward unchanged, as before tracking existed.
            return Some(u8::from(pressed));
        };
        if pressed {
            self.down[i] = true;
            Some(1)
        } else if self.down[i] {
            self.down[i] = false;
            Some(0)
        } else {
            None
        }
    }

    /// Record a modifier `FlagsChanged` event. FlagsChanged carries no
    /// press/release direction, only the resulting modifier flags, so the
    /// direction is inferred: the key is pressed if its flag is set and it
    /// was not already down. Returns what to forward, as for [`on_key`].
    ///
    /// [`on_key`]: KeyTracker::on_key
    pub fn on_flags_changed(&mut self, key: u16, flag_set: bool) -> Option<u8> {
        let i = index(key)?;
        let pressed = flag_set && !self.down[i];
        self.on_key(key, pressed)
    }

    /// Mark every reported-down key as up and return them, for the caller to
    /// send releases. Use when events are known to have been lost. A key that
    /// is in fact still held is released too; its eventual real key-up is
    /// then dropped by [`on_key`].
    ///
    /// [`on_key`]: KeyTracker::on_key
    pub fn release_all(&mut self) -> Vec<u16> {
        let mut released = Vec::new();
        for (i, down) in self.down.iter_mut().enumerate() {
            if std::mem::take(down) {
                released.push(i as u16);
            }
        }
        released
    }
}

fn index(key: u16) -> Option<usize> {
    let i = key as usize;
    (i < TRACKED_KEYS).then_some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u16 = 0x00;
    const SHIFT: u16 = 0x38;

    #[test]
    fn press_and_release_forwarded() {
        let mut t = KeyTracker::new();
        assert_eq!(t.on_key(A, true), Some(1));
        assert_eq!(t.on_key(A, false), Some(0));
    }

    #[test]
    fn release_without_press_dropped() {
        let mut t = KeyTracker::new();
        assert_eq!(t.on_key(A, false), None);
    }

    #[test]
    fn untracked_codes_pass_through() {
        let mut t = KeyTracker::new();
        assert_eq!(t.on_key(200, false), Some(0));
        assert_eq!(t.on_flags_changed(200, true), None);
    }

    #[test]
    fn flags_changed_infers_direction() {
        let mut t = KeyTracker::new();
        assert_eq!(t.on_flags_changed(SHIFT, true), Some(1));
        // Flag still set by another holder (e.g. the other Shift): release.
        assert_eq!(t.on_flags_changed(SHIFT, true), Some(0));
        // Already up: nothing to forward.
        assert_eq!(t.on_flags_changed(SHIFT, false), None);
    }

    #[test]
    fn release_all_returns_held_keys_once() {
        let mut t = KeyTracker::new();
        t.on_key(A, true);
        t.on_flags_changed(SHIFT, true);
        assert_eq!(t.release_all(), vec![A, SHIFT]);
        assert_eq!(t.release_all(), Vec::<u16>::new());
    }

    #[test]
    fn real_release_after_release_all_is_dropped() {
        let mut t = KeyTracker::new();
        t.on_key(A, true);
        assert_eq!(t.release_all(), vec![A]);
        assert_eq!(t.on_key(A, false), None);
    }

    #[test]
    fn modifier_tracking_recovers_after_release_all() {
        let mut t = KeyTracker::new();
        t.on_flags_changed(SHIFT, true);
        t.release_all();
        // Shift's key-up was lost; the next press must read as a press.
        assert_eq!(t.on_flags_changed(SHIFT, true), Some(1));
    }
}
