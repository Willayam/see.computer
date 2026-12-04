//! The Globe (Fn) key is shared with macOS. A double tap of the trigger locks a
//! take, and two Globe taps also start macOS Dictation when its shortcut is
//! "Press 🌐 twice", the default. [`Shield`] hides the second tap from macOS so
//! only see.computer answers it. A single tap can still run "Press 🌐 key to",
//! which nothing can hide without breaking it, so the tray names that clash.

use std::time::{Duration, Instant};

use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

use super::GLOBE_TAP_KEY;

/// The virtual key code on the FlagsChanged events of Globe's own edges.
pub const FN_KEY: i64 = 63;
/// How long after a bare Globe press comes up the next press stays hidden.
/// Longer than [`super::DOUBLE_TAP_WINDOW`], so a slow double tap that
/// see.computer reads as two single taps still reaches macOS as one.
const HIDE_WINDOW: Duration = Duration::from_millis(700);
const KEYBOARD_PANE: &str = "x-apple.systempreferences:com.apple.Keyboard-Settings.extension";

/// Which Globe presses macOS gets to see. Hiding a press hides both of its
/// edges, so macOS never sees Globe stuck down.
#[derive(Default)]
pub struct Shield {
    /// When the last press macOS saw came up, if no other key went with it.
    tapped_at: Option<Instant>,
    /// macOS saw the press now down, and no other key has gone down with it.
    bare: bool,
    /// The press now down is hidden, so its release is hidden too.
    hiding: bool,
}

impl Shield {
    /// Whether macOS gets this edge of the Globe key.
    pub fn pass(&mut self, down: bool, now: Instant) -> bool {
        if down {
            self.hiding = self
                .tapped_at
                .take()
                .is_some_and(|at| now.saturating_duration_since(at) < HIDE_WINDOW);
            self.bare = !self.hiding;
            return !self.hiding;
        }
        if std::mem::take(&mut self.hiding) {
            return false;
        }
        if std::mem::take(&mut self.bare) {
            self.tapped_at = Some(now);
        }
        true
    }

    /// A key went down, so a Globe press with it is a shortcut's modifier and
    /// the next press is not the second half of a tap.
    pub fn key_down(&mut self, key: i64) {
        if key != GLOBE_TAP_KEY {
            self.bare = false;
            self.tapped_at = None;
        }
    }

    /// A Globe press is down that macOS never saw, so its own key state says
    /// Globe is up while it is not.
    pub fn hiding(&self) -> bool {
        self.hiding
    }
}

/// "Press 🌐 key to" is set to something, so every bare Globe tap runs it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Claim;

impl Claim {
    pub fn label(self) -> &'static str {
        "A Globe tap also runs a macOS shortcut"
    }

    pub fn hint(self) -> &'static str {
        "Set “Press 🌐 key to” to Do nothing in Keyboard"
    }

    pub fn settings_url(self) -> String {
        KEYBOARD_PANE.to_owned()
    }
}

/// Read live on every query, so fixing the setting clears the warning the next
/// time the panel opens.
pub fn claim() -> Option<Claim> {
    (integer_pref("com.apple.HIToolbox", "AppleFnUsageType") != 0).then_some(Claim)
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFPreferencesCopyAppValue(key: CFStringRef, application_id: CFStringRef) -> CFTypeRef;
}

fn integer_pref(domain: &str, key: &str) -> i64 {
    let key = CFString::new(key);
    let domain = CFString::new(domain);
    let value = unsafe {
        CFPreferencesCopyAppValue(key.as_concrete_TypeRef(), domain.as_concrete_TypeRef())
    };
    if value.is_null() {
        return 0;
    }
    integer(&unsafe { CFType::wrap_under_create_rule(value) })
}

/// Numbers and booleans both count: `defaults` writes either.
fn integer(value: &CFType) -> i64 {
    if let Some(number) = value.downcast::<CFNumber>() {
        return number.to_i64().unwrap_or(0);
    }
    value
        .downcast::<CFBoolean>()
        .map_or(0, |flag| i64::from(bool::from(flag)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    /// What macOS sees of a run of Globe edges, each `(millis, down)`.
    fn seen(shield: &mut Shield, start: Instant, edges: &[(u64, bool)]) -> Vec<bool> {
        edges
            .iter()
            .map(|&(millis, down)| shield.pass(down, after(start, millis)))
            .collect()
    }

    #[test]
    fn macos_sees_one_tap_of_a_double_tap() {
        let start = Instant::now();
        let mut shield = Shield::default();
        assert_eq!(
            seen(
                &mut shield,
                start,
                &[(0, true), (80, false), (200, true), (280, false)]
            ),
            [true, true, false, false]
        );
    }

    #[test]
    fn a_hidden_press_is_hidden_until_it_comes_up() {
        let start = Instant::now();
        let mut shield = Shield::default();
        seen(&mut shield, start, &[(0, true), (80, false)]);
        assert!(!shield.pass(true, after(start, 200)));
        assert!(shield.hiding());
        // A tap and then a hold: see.computer dictates while macOS sees Globe up.
        assert!(!shield.pass(false, after(start, 4_000)));
        assert!(!shield.hiding());
    }

    #[test]
    fn the_press_after_a_hidden_one_is_seen() {
        let start = Instant::now();
        let mut shield = Shield::default();
        // A triple tap reaches macOS as two taps 400 ms apart, the first and third.
        assert_eq!(
            seen(
                &mut shield,
                start,
                &[
                    (0, true),
                    (80, false),
                    (200, true),
                    (280, false),
                    (400, true),
                    (480, false)
                ]
            ),
            [true, true, false, false, true, true]
        );
    }

    #[test]
    fn slow_taps_are_all_seen() {
        let start = Instant::now();
        let mut shield = Shield::default();
        assert_eq!(
            seen(
                &mut shield,
                start,
                &[(0, true), (80, false), (800, true), (880, false)]
            ),
            [true; 4]
        );
    }

    #[test]
    fn globe_as_a_shortcut_modifier_hides_nothing() {
        let start = Instant::now();
        let mut shield = Shield::default();
        // Globe+Delete twice in a row, the way forward delete repeats.
        shield.pass(true, start);
        shield.key_down(51);
        assert!(shield.pass(false, after(start, 100)));
        assert!(shield.pass(true, after(start, 200)));
    }

    #[test]
    fn the_echo_of_a_tap_keeps_the_pair() {
        let start = Instant::now();
        let mut shield = Shield::default();
        seen(&mut shield, start, &[(0, true), (80, false)]);
        shield.key_down(GLOBE_TAP_KEY);
        assert!(!shield.pass(true, after(start, 200)));
    }

    #[test]
    fn typing_between_taps_breaks_the_pair() {
        let start = Instant::now();
        let mut shield = Shield::default();
        seen(&mut shield, start, &[(0, true), (80, false)]);
        shield.key_down(0);
        assert!(shield.pass(true, after(start, 200)));
    }
}
