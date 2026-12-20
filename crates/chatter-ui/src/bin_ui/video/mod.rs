//! Cross-platform hardware-accelerated video rendering.
//!
//! Provides platform-specific GPU video rendering:
//! - Linux: EGL + GStreamer glsinkbin (zero-copy GL textures)
//! - Windows: D3D11 + GStreamer d3d11 (DXVA2/D3D11VA hardware decoding)
//!
//! Falls back to software rendering if hardware acceleration unavailable.

#[cfg(target_os = "linux")]
mod gl_linux;

/// Call-video GL texture uploader (Linux). Persistent per-participant GL
/// textures updated in place, fed by `timers.rs` and uploaded inside
/// `gl_linux`'s rendering notifier. Public so `features::calls::timers` can
/// publish frames into its inbox.
#[cfg(target_os = "linux")]
pub mod gl_call;

#[cfg(target_os = "windows")]
mod d3d11_windows;

use crate::MainWindow;

/// Register the main window for lazy hardware video / call-video GL notifier
/// activation on first playback without installing a rendering notifier or
/// initializing GStreamer at boot.
pub fn register_window(window: &MainWindow) {
    #[cfg(target_os = "linux")]
    gl_linux::register_window(window);

    #[cfg(target_os = "windows")]
    d3d11_windows::register_window(window);

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let _ = window;
}

/// Lazily install the rendering notifier needed for GL texture upload once
/// video playback or call video actually starts.
pub fn ensure_hw_video_notifier(window: &MainWindow) -> bool {
    #[cfg(target_os = "linux")]
    {
        gl_linux::ensure_notifier_installed(window)
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::ensure_d3d11_initialized(window)
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = window;
        false
    }
}

/// Initialize hardware-accelerated video for the window.
/// Returns true if hardware video was successfully initialized.
pub fn init_hw_video(window: &MainWindow) -> bool {
    ensure_hw_video_notifier(window)
}

/// Check if hardware video is available.
pub fn is_hw_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        gl_linux::is_gl_available()
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::is_d3d11_available()
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Check if hardware video context is connected and ready.
pub fn is_hw_connected() -> bool {
    #[cfg(target_os = "linux")]
    {
        gl_linux::is_gl_connected()
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::is_d3d11_connected()
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Start hardware-accelerated video playback from memory.
/// Returns duration in seconds, or None if failed.
pub fn start_hw_video(data: Vec<u8>) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        gl_linux::start_gl_video(data)
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::start_d3d11_video(data)
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = data;
        None
    }
}

/// Start hardware-accelerated video from an authenticated range decryptor
/// (streaming — no full decrypt-to-memory). Returns duration, or None if the
/// platform/backend can't stream (caller should fall back to software).
pub fn start_hw_video_range(
    dec: std::sync::Arc<chatter_core::media::CbcRangeDecryptor>,
) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        gl_linux::start_gl_video_range(dec)
    }

    #[cfg(not(target_os = "linux"))]
    {
        // Range streaming is wired for the GL/Linux backend only so far; other
        // platforms fall back to the in-memory path.
        let _ = dec;
        None
    }
}

#[cfg(target_os = "linux")]
pub use gl_linux::PreparedGlVideo;

/// Build and preroll a Linux GL video pipeline from memory on a background thread.
#[cfg(target_os = "linux")]
pub fn prepare_hw_video(
    data: Vec<u8>,
    still_current: impl Fn() -> bool,
) -> Option<PreparedGlVideo> {
    gl_linux::prepare_gl_video(data, still_current)
}

/// Build and preroll a Linux GL video pipeline from a range decryptor on a background thread.
#[cfg(target_os = "linux")]
pub fn prepare_hw_video_range(
    dec: std::sync::Arc<chatter_core::media::CbcRangeDecryptor>,
    still_current: impl Fn() -> bool,
) -> Option<PreparedGlVideo> {
    gl_linux::prepare_gl_video_range(dec, still_current)
}

/// Commit a prerolled Linux GL video pipeline on the Slint UI thread (non-blocking).
#[cfg(target_os = "linux")]
pub fn commit_hw_video(prepared: PreparedGlVideo) -> Option<f64> {
    gl_linux::commit_prepared_gl_video(prepared)
}

/// Discard an uncommitted Linux GL video pipeline without affecting active playback.
#[cfg(target_os = "linux")]
pub fn discard_prepared_hw_video(prepared: PreparedGlVideo) {
    gl_linux::discard_prepared_gl_video(prepared);
}

/// Stop hardware video playback.
pub fn stop_hw_video() {
    #[cfg(target_os = "linux")]
    {
        gl_linux::stop_gl_video();
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::stop_d3d11_video();
    }
}

/// Set hardware video playing state.
pub fn set_hw_video_playing(playing: bool) {
    #[cfg(target_os = "linux")]
    {
        gl_linux::set_gl_video_playing(playing);
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::set_d3d11_video_playing(playing);
    }

    // No hw video path on this platform (e.g. macOS) — see init_hw_video above.
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let _ = playing;
}

/// Check if hardware video is currently active.
pub fn is_hw_video_active() -> bool {
    #[cfg(target_os = "linux")]
    {
        gl_linux::is_gl_video_active()
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::is_d3d11_video_active()
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Get hardware video position in seconds.
pub fn get_hw_video_position() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        gl_linux::get_gl_video_position()
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::get_d3d11_video_position()
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Get hardware video duration in seconds.
pub fn get_hw_video_duration() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        gl_linux::get_gl_video_duration()
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::get_d3d11_video_duration()
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Seek hardware video to position in seconds.
pub fn seek_hw_video(position: f64) {
    #[cfg(target_os = "linux")]
    {
        gl_linux::seek_gl_video(position);
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::seek_d3d11_video(position);
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = position;
    }
}

/// Set hardware video volume (0.0 - 1.0).
pub fn set_hw_video_volume(volume: f64) {
    #[cfg(target_os = "linux")]
    {
        gl_linux::set_gl_video_volume(volume);
    }

    #[cfg(target_os = "windows")]
    {
        d3d11_windows::set_d3d11_video_volume(volume);
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = volume;
    }
}

/// Apply pending volume if audio is now ready (called during playback updates).
pub fn apply_pending_hw_volume() {
    #[cfg(target_os = "linux")]
    {
        gl_linux::apply_pending_volume();
    }

    // Other platforms don't have deferred volume handling
    #[cfg(not(target_os = "linux"))]
    {}
}
