//! Call management module.
//!
//! Provides video/audio calling functionality via LiveKit integration.

#[cfg(target_os = "android")]
pub mod android_camera;
#[cfg(target_os = "android")]
pub mod android_screen;
mod audio_capture;
pub mod audio_format;
mod audio_playback;
pub mod audio_route;
#[cfg(target_os = "ios")]
mod ios_camera;
mod room_manager;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod screen_capture;
#[cfg(not(target_os = "ios"))]
mod screen_share_policy;
pub(crate) mod setup_diagnostics;
pub mod shared_frames;
pub mod tiles;
pub(crate) mod timing;
mod video_capture;
mod video_playback;

pub use audio_capture::{AudioCapture, AudioDevice};
#[cfg(target_os = "android")]
pub use audio_playback::notify_android_route_changed;
pub use audio_playback::AudioPlayback;
pub use room_manager::{RoomEvent as LiveKitRoomEvent, RoomManager, RoomState};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use screen_capture::{ScreenCapture, ScreenCaptureConfig, ScreenSource, ScreenSourceType};
pub use shared_frames::{SharedVideoFrames, VideoFrameData};
pub use video_capture::{VideoCapture, VideoCaptureConfig, VideoDevice};
pub use video_playback::{
    VideoPlayback, VideoStreamInfo, parse_video_frame_key, screen_share_frame_id,
};
