//! Haptic feedback via `View.performHapticFeedback`.
//!
//! Not the `Vibrator` service on purpose. `performHapticFeedback` is routed
//! through the system's "Touch feedback" setting, so a user who has switched
//! haptics off gets silence without us checking anything; `Vibrator` ignores
//! that preference and additionally needs the VIBRATE permission. The whole
//! point of this file is a tick that carries information, and a tick the user
//! has asked not to receive carries none.
//!
//! Constants are inlined rather than read back over JNI — they are frozen ABI
//! in `android.view.HapticFeedbackConstants` and have been since API 3.

use super::activity::perform_haptic;

/// `HapticFeedbackConstants.LONG_PRESS` — the tick Android itself uses when a
/// long-press arms. Matching it means our hold feels like every other hold on
/// the device.
const LONG_PRESS: i32 = 0;
/// `HapticFeedbackConstants.CONTEXT_CLICK` — a short tick when reply arms.
const CONTEXT_CLICK: i32 = 6;

/// `HapticFeedbackConstants.REJECT` (API 30+). A distinctly different pattern
/// from LONG_PRESS, which is the point: "that did not work" must not feel like
/// "that worked".
const REJECT: i32 = 17;

/// Fire one haptic asynchronously on the Activity's decor view without blocking
/// the native UI thread on VibratorService IPC.
fn perform(effect: i32) {
    perform_haptic(effect);
}

/// A hold gesture just armed and its menu is about to open.
pub fn long_press() {
    perform(LONG_PRESS);
}

pub fn reply_ready() {
    perform(CONTEXT_CLICK);
}

/// An action failed. Only ever alongside a visible error, never instead of one.
pub fn error() {
    perform(REJECT);
}
