use super::*;

impl RoomManager {
    // =========================================================================
    // Device Enumeration
    // =========================================================================

    /// List available audio input devices.
    pub fn list_audio_devices() -> Result<Vec<AudioDevice>, CallError> {
        AudioCapture::list_devices()
    }

    #[cfg(not(target_os = "android"))]
    pub fn audio_device_snapshot(
        &self,
        output: bool,
    ) -> Result<(Vec<AudioDevice>, String), CallError> {
        let mut devices = if output {
            AudioCapture::list_output_devices()?
        } else {
            AudioCapture::list_devices()?
        };
        let (actual, requested) = if output {
            self.audio_playback
                .read()
                .as_ref()
                .map(|p| p.selected_output())
                .unwrap_or_default()
        } else {
            let capture = self.audio_capture.read();
            (
                capture.applied_device().to_owned(),
                capture.selected_device().map(str::to_owned),
            )
        };
        let missing = requested
            .as_ref()
            .is_some_and(|id| !devices.iter().any(|d| &d.id == id));
        let effective = devices
            .iter()
            .find(|d| d.id == actual)
            .or_else(|| {
                if actual.is_empty() {
                    devices.iter().find(|d| d.is_default)
                } else {
                    None
                }
            })
            .map(|d| d.name.as_str())
            .unwrap_or("system route");
        let label = if missing {
            format!(
                "System default — {} (preferred device disconnected)",
                effective
            )
        } else {
            format!("System default — {}", effective)
        };
        for device in &mut devices {
            device.is_default = false;
        }
        let default_id = super::super::audio_format::SYSTEM_DEFAULT.to_owned();
        devices.insert(
            0,
            AudioDevice {
                id: default_id.clone(),
                name: label,
                is_default: true,
            },
        );
        let selected = if requested.is_none() || missing {
            default_id
        } else {
            devices
                .iter()
                .find(|d| d.id == actual)
                .map(|d| d.id.clone())
                .unwrap_or_default()
        };
        Ok((devices, selected))
    }

    /// List available video input devices.
    pub fn list_video_devices() -> Result<Vec<VideoDevice>, CallError> {
        VideoCapture::list_devices()
    }

    /// List available screen sources for sharing.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn list_screen_sources() -> Result<Vec<ScreenSource>, CallError> {
        ScreenCapture::list_sources()
    }

    // =========================================================================
    // Track Publishing
    // =========================================================================

    /// Publish microphone audio to the room.
    ///
    /// # Arguments
    /// * `device_id` - Optional device ID (uses default if None)
    pub async fn publish_microphone(&self, device_id: Option<&str>) -> Result<(), CallError> {
        if self
            .microphone_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return if device_id.is_some() {
                self.switch_microphone(
                    device_id.filter(|id| *id != super::super::audio_format::SYSTEM_DEFAULT),
                )
                .await
            } else {
                Ok(())
            };
        }
        self.publish_microphone_restored(device_id, false).await
    }

    pub(crate) async fn publish_microphone_restored(
        &self,
        device_id: Option<&str>,
        muted: bool,
    ) -> Result<(), CallError> {
        let local_participant = {
            let room = self.room.read();
            room.as_ref()
                .ok_or(CallError::NotInCall)?
                .local_participant()
        };

        // Start audio capture
        let audio_source = {
            let mut capture = self.audio_capture.write();
            capture.start_muted(device_id, muted)?
        };

        // Create and publish track
        let audio_track =
            LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(audio_source));

        let publish_options = TrackPublishOptions {
            source: TrackSource::Microphone,
            ..Default::default()
        };

        let publication = local_participant
            .publish_track(LocalTrack::Audio(audio_track), publish_options)
            .await
            .map_err(|e| {
                self.audio_capture.write().stop();
                CallError::TrackPublishFailed(e.to_string())
            })?;

        *self.microphone_track_sid.write() = Some(publication.sid());
        self.microphone_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        tracing::info!("Published microphone track");
        Ok(())
    }

    /// Keep the old capture and publication alive until the replacement is live.
    pub async fn switch_microphone(&self, device_id: Option<&str>) -> Result<(), CallError> {
        let local_participant = {
            let room = self.room.read();
            room.as_ref()
                .ok_or(CallError::NotInCall)?
                .local_participant()
        };
        let mut replacement = AudioCapture::new();
        let muted = self.audio_capture.read().is_muted();
        let source = replacement.start_muted(device_id, muted)?;
        let track =
            LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(source));
        let options = TrackPublishOptions {
            source: TrackSource::Microphone,
            ..Default::default()
        };
        let publication = match local_participant
            .publish_track(LocalTrack::Audio(track), options)
            .await
        {
            Ok(publication) => publication,
            Err(error) => {
                replacement.stop();
                return Err(CallError::TrackPublishFailed(format!(
                    "Could not publish replacement microphone: {error}"
                )));
            }
        };
        let new_sid = publication.sid();
        let old_sid = self.microphone_track_sid.read().clone();
        if let Some(ref sid) = old_sid
            && let Err(error) = local_participant.unpublish_track(sid).await
        {
            let _ = local_participant.unpublish_track(&new_sid).await;
            replacement.stop();
            return Err(CallError::TrackPublishFailed(format!(
                "Could not retire previous microphone: {error}"
            )));
        }
        self.audio_capture.write().stop();
        *self.audio_capture.write() = replacement;
        *self.microphone_track_sid.write() = Some(new_sid);
        self.microphone_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// Publish camera video to the room.
    ///
    /// # Arguments
    /// * `device_path` - Optional device path (uses default if None)
    /// * `config` - Optional capture configuration
    pub async fn publish_camera(
        &self,
        device_path: Option<&str>,
        config: Option<VideoCaptureConfig>,
    ) -> Result<(), CallError> {
        use std::sync::atomic::Ordering;

        // A requested device change is a handoff; a plain re-toggle is ignored.
        if self.camera_published.load(Ordering::SeqCst) {
            return if device_path.is_some() {
                self.switch_camera(device_path, config).await
            } else {
                Ok(())
            };
        }

        let local_participant = {
            let room = self.room.read();
            room.as_ref()
                .ok_or(CallError::NotInCall)?
                .local_participant()
        };

        // Tee the local camera to the self-preview ("You") tile, keyed by the
        // local participant identity (== the "You" tile's user_id).
        let local_preview =
            self.shared_frames
                .as_ref()
                .map(|shared| super::super::video_capture::LocalPreview {
                    shared: shared.clone(),
                    local_id: local_participant.identity().to_string(),
                    screen_share: false,
                });

        // A room reconnect retires publication, not the call-owned capture.
        let retained = self
            .camera_capture_retained
            .swap(false, Ordering::SeqCst)
            .then(|| self.video_capture.read().active_source())
            .flatten();
        let video_source = if let Some(source) = retained {
            source
        } else {
            let (source, ready_rx) =
                self.video_capture
                    .write()
                    .start(device_path, config, local_preview)?;
            if !matches!(
                tokio::time::timeout(std::time::Duration::from_secs(60), ready_rx).await,
                Ok(Ok(()))
            ) {
                self.video_capture.write().stop();
                return Err(CallError::CameraUnavailable);
            }
            source
        };

        // Create and publish track
        let video_track =
            LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(video_source));

        let publish_options = TrackPublishOptions {
            source: TrackSource::Camera,
            ..Default::default()
        };

        let publication = local_participant
            .publish_track(LocalTrack::Video(video_track), publish_options)
            .await
            .map_err(|e| {
                self.video_capture.write().stop();
                CallError::TrackPublishFailed(e.to_string())
            })?;

        *self.camera_track_sid.write() = Some(publication.sid());
        self.camera_published.store(true, Ordering::SeqCst);
        tracing::info!("Published camera track");
        Ok(())
    }

    /// Start and publish a new camera before retiring the current capture.
    #[cfg(not(target_os = "ios"))]
    pub async fn switch_camera(
        &self,
        device_path: Option<&str>,
        config: Option<VideoCaptureConfig>,
    ) -> Result<(), CallError> {
        let local_participant = {
            let room = self.room.read();
            room.as_ref()
                .ok_or(CallError::NotInCall)?
                .local_participant()
        };
        let preview =
            self.shared_frames
                .as_ref()
                .map(|shared| super::super::video_capture::LocalPreview {
                    shared: shared.clone(),
                    local_id: local_participant.identity().to_string(),
                    screen_share: false,
                });
        let mut replacement = VideoCapture::new();
        let (source, ready) = replacement.start(device_path, config, preview)?;
        if !matches!(
            tokio::time::timeout(std::time::Duration::from_secs(60), ready).await,
            Ok(Ok(()))
        ) {
            replacement.stop();
            return Err(CallError::CameraUnavailable);
        }
        let track = LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(source));
        let options = TrackPublishOptions {
            source: TrackSource::Camera,
            ..Default::default()
        };
        let publication = match local_participant
            .publish_track(LocalTrack::Video(track), options)
            .await
        {
            Ok(publication) => publication,
            Err(error) => {
                replacement.stop();
                return Err(CallError::TrackPublishFailed(format!(
                    "Could not publish replacement camera: {error}"
                )));
            }
        };
        let new_sid = publication.sid();
        let old_sid = self.camera_track_sid.read().clone();
        if let Some(ref sid) = old_sid
            && let Err(error) = local_participant.unpublish_track(sid).await
        {
            let _ = local_participant.unpublish_track(&new_sid).await;
            replacement.stop();
            return Err(CallError::TrackPublishFailed(format!(
                "Could not retire previous camera: {error}"
            )));
        }
        self.video_capture.write().stop();
        *self.video_capture.write() = replacement;
        *self.camera_track_sid.write() = Some(new_sid);
        Ok(())
    }

    /// AVFoundation's single-camera session needs the old capture released
    /// before opening another lens. Keep the published LiveKit source and
    /// restore the previous lens if the replacement cannot produce a frame.
    #[cfg(target_os = "ios")]
    pub async fn switch_camera(
        &self,
        device_path: Option<&str>,
        config: Option<VideoCaptureConfig>,
    ) -> Result<(), CallError> {
        let local_id = self
            .room
            .read()
            .as_ref()
            .ok_or(CallError::NotInCall)?
            .local_participant()
            .identity()
            .to_string();
        let publication = self
            .camera_track_sid
            .read()
            .clone()
            .ok_or(CallError::NotInCall)?;
        let (source, old_path, old_config) = {
            let capture = self.video_capture.read();
            let source = capture
                .active_source()
                .ok_or(CallError::CameraUnavailable)?;
            let (path, config) = capture.reconnect_selection();
            (source, path, config)
        };
        // The published source keeps its portrait dimensions across a lens
        // switch. A different native preset needs a fresh publication.
        if config
            .as_ref()
            .is_some_and(|next| (next.width <= 640) != (old_config.width <= 640))
        {
            return Err(CallError::TrackPublishFailed(
                "Turn the camera off before changing its resolution".into(),
            ));
        }
        let generation = self
            .camera_operation_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .wrapping_add(1);
        let still_current = || {
            self.camera_published
                .load(std::sync::atomic::Ordering::SeqCst)
                && self.camera_track_sid.read().as_ref() == Some(&publication)
                && self
                    .camera_operation_generation
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == generation
        };
        let preview =
            self.shared_frames
                .as_ref()
                .map(|shared| super::super::video_capture::LocalPreview {
                    shared: shared.clone(),
                    local_id,
                    screen_share: false,
                });
        let replacement = {
            let mut capture = self.video_capture.write();
            if !still_current() {
                return Err(CallError::CallEnded);
            }
            capture.stop();
            capture.start_with_source(
                device_path,
                Some(config.unwrap_or_else(|| old_config.clone())),
                preview.clone(),
                Some(source.clone()),
            )
        };
        let changed = match replacement {
            Ok((_, ready)) => matches!(
                tokio::time::timeout(std::time::Duration::from_secs(60), ready).await,
                Ok(Ok(()))
            ),
            Err(_) => false,
        };
        if !still_current() {
            return Err(CallError::CallEnded);
        }
        if changed {
            return Ok(());
        }
        let restore = {
            let mut capture = self.video_capture.write();
            // Camera-off/end can run while first-frame readiness is pending.
            // Hold the capture lock across ownership checking and restart so
            // a stale switch cannot undo that stop or replace a newer track.
            if !still_current() {
                return Err(CallError::CallEnded);
            }
            capture.stop();
            capture.start_with_source(Some(&old_path), Some(old_config), preview, Some(source))
        };
        if let Ok((_, ready)) = restore {
            if !matches!(
                tokio::time::timeout(std::time::Duration::from_secs(60), ready).await,
                Ok(Ok(()))
            ) {
                let mut capture = self.video_capture.write();
                if still_current() {
                    capture.stop();
                }
            }
        }
        Err(CallError::CameraUnavailable)
    }

    /// Flip the active camera between the front and back lens mid-call.
    ///
    /// The facing lives in the running `VideoCapture`'s device path
    /// ("front"/"back" on Android, see `video_capture::list_devices`), so this
    /// reads it, picks the opposite, and reuses `switch_camera` to republish
    /// the LiveKit track with the new lens. No-op error if the camera isn't
    /// published yet — there is nothing live to flip.
    pub async fn swap_camera_facing(&self) -> Result<(), CallError> {
        use std::sync::atomic::Ordering;
        if !self.camera_published.load(Ordering::SeqCst) {
            return Err(CallError::NotInCall);
        }
        let current = self.video_capture.read().device_path().to_string();
        let next = if current == "back" { "front" } else { "back" };
        tracing::info!("Swapping camera lens {} -> {}", current, next);
        self.switch_camera(Some(next), None).await
    }

    /// Publish screen share to the room.
    ///
    /// # Arguments
    /// * `source` - Screen source to capture
    /// * `config` - Optional capture configuration
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub async fn publish_screen_share(
        &self,
        source: ScreenSource,
        config: Option<ScreenCaptureConfig>,
    ) -> Result<(), CallError> {
        let local_participant = {
            let room = self.room.read();
            room.as_ref()
                .ok_or(CallError::NotInCall)?
                .local_participant()
        };

        // Two-phase startup so the `NativeVideoSource` is sized to the
        // real capture dims (e.g. 5120×1440). Previously we seeded at a
        // fixed 7680×4320 — libwebrtc then upscaled every capture frame
        // to that size before encode, and receivers decoded 33 MP frames
        // (~150 ms libyuv convert per frame, starving the tokio worker
        // and overflowing the audio relay queue).
        // Capture the negotiated frame rate before `config` is moved into
        // `begin`, so the LiveKit publish cap matches what the capturer
        // actually produces (otherwise raising one without the other is a
        // no-op — see the three coupled "60 fps" sites).
        let target_fps = config
            .as_ref()
            .map(|c| c.fps)
            .unwrap_or_else(|| ScreenCaptureConfig::default().fps);

        // Tee the local screen feed to its OWN tile (throttled inside the
        // capture loop), keyed by `screen_share_frame_id` — NOT the bare local
        // id — so it doesn't overwrite the camera in the shared "You" slot.
        let local_preview =
            self.shared_frames
                .as_ref()
                .map(|shared| super::super::video_capture::LocalPreview {
                    shared: shared.clone(),
                    local_id: super::super::screen_share_frame_id(
                        &local_participant.identity().to_string(),
                        true,
                    ),
                    screen_share: true,
                });

        let handshake = {
            let mut capture = self.screen_capture.write();
            capture.begin(source, config, local_preview)?
        };

        // Wait for the capture thread's probe frame to come back with
        // real dims. Portal selection can take a while; the timeout is
        // generous but bounded so a cancelled portal doesn't hang the
        // call worker forever.
        let dims_result =
            tokio::time::timeout(std::time::Duration::from_secs(120), handshake.dims_rx).await;

        let (width, height) = match dims_result {
            Ok(Ok(d)) => d,
            Ok(Err(_)) => {
                self.screen_capture.write().stop();
                return Err(CallError::TrackPublishFailed(
                    "Screen capture thread exited before sending probe dims".to_string(),
                ));
            }
            Err(_) => {
                self.screen_capture.write().stop();
                return Err(CallError::TrackPublishFailed(
                    "Timed out waiting for screen capture probe frame (portal dialog cancelled?)"
                        .to_string(),
                ));
            }
        };

        let video_source = NativeVideoSource::new(
            VideoResolution { width, height },
            true, // is_screencast
        );

        // Hand the source to the capture thread so it can start pushing
        // frames (including the buffered probe frame). If the channel is
        // dropped the thread has already given up.
        if handshake.source_tx.send(video_source.clone()).is_err() {
            self.screen_capture.write().stop();
            return Err(CallError::TrackPublishFailed(
                "Screen capture thread exited before source handoff".to_string(),
            ));
        }

        self.screen_capture.read().complete();

        let video_track =
            LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(video_source));

        // Screen-share track tuned for high-res content (e.g. 5120×1440
        // ultrawides). Settings validated by a live end-to-end wire sweep
        // (examples/screenshare_wire_bench.rs, since removed; see
        // `git log -- crates/chatter-core/examples`). The headline result at 5120×1440:
        //   default (MaintainResolution)      →  30 fps, 149 ms latency
        //   THIS (Disabled + H265 + NVENC)    → 104 fps,  30-45 ms, PSNR ~44
        // i.e. 3.5× the framerate at FULL native resolution, visually lossless.
        //
        // degradation_preference = MaintainFramerateAndResolution (== the old
        // "Disabled") is the single most important knob. The SDK defaults a
        // Screenshare source to MaintainResolution, which tells libwebrtc's
        // CPU-overuse detector to hold resolution and DROP FRAMERATE under load —
        // that was our hard ~30-35 fps wall, codec- and bitrate-independent
        // (measured flat from 60→800 Mbps). Disabled throttles neither axis.
        //
        // video_encoder = Nvenc forces the HW HEVC path (confirmed engaged via
        // NVENC session-init logs). H.265 is the winner ONLY once the throttle is
        // off: at the wall all codecs tied ~33 fps, but with Disabled+NVENC H.265
        // holds 104 fps steady while SW VP8/VP9 manage 45-75 and thrash. Our
        // earlier "H.265 = 36 fps regression" was MaintainResolution strangling
        // it, not the codec. On non-NVIDIA hosts the SDK falls back (VAAPI/SW);
        // per-GPU encoder selection is a follow-up.
        //
        // simulcast=false runs a single encoder and, with an explicit
        // `video_encoding`, keeps us off the hardcoded 1080p/30/3 Mbps
        // screenshare preset (which otherwise caps ~27 fps at any resolution).
        //
        // Bitrate CEILING scales with pixel count (~16 bits/px), clamped
        // [10, 150] Mbps. The sweep showed H.265 is near-lossless (PSNR 44) even
        // at 60 Mbps here, and fps is flat vs bitrate — this is just headroom, a
        // ceiling the congestion controller stays under on constrained links.
        let pixels = (width as u64) * (height as u64);
        let max_bitrate = (pixels * 16).clamp(10_000_000, 150_000_000);
        let publish_options = TrackPublishOptions {
            source: TrackSource::Screenshare,
            video_codec: VideoCodec::H265,
            video_encoder: VideoEncoderBackend::Nvenc,
            degradation_preference: Some(DegradationPreference::MaintainFramerateAndResolution),
            simulcast: false,
            video_encoding: Some(VideoEncoding {
                max_bitrate,
                max_framerate: target_fps as f64,
            }),
            ..Default::default()
        };

        let publication = local_participant
            .publish_track(LocalTrack::Video(video_track.clone()), publish_options)
            .await
            .map_err(|e| CallError::TrackPublishFailed(e.to_string()))?;

        let sid = publication.sid();
        *self.screen_share_track_sid.write() = Some(sid.clone());
        self.start_screen_adaptation(video_track, width, height, target_fps);

        tracing::info!(
            "Published screen share track (H.265/NVENC, degradation=disabled, simulcast off, {} fps cap, {} Mbps, {}x{}, sid={})",
            target_fps,
            max_bitrate / 1_000_000,
            width,
            height,
            sid
        );
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub async fn publish_screen_share(&self) -> Result<(), CallError> {
        use super::super::android_screen;
        let local_participant = {
            let room = self.room.read();
            room.as_ref()
                .ok_or(CallError::NotInCall)?
                .local_participant()
        };
        let preview =
            self.shared_frames
                .as_ref()
                .map(|shared| super::super::video_capture::LocalPreview {
                    shared: shared.clone(),
                    local_id: super::super::screen_share_frame_id(
                        &local_participant.identity().to_string(),
                        true,
                    ),
                    screen_share: true,
                });
        let (token, ready) =
            android_screen::begin(preview).map_err(CallError::TrackPublishFailed)?;
        let dims = tokio::time::timeout(std::time::Duration::from_secs(120), ready).await;
        let (width, height) = match dims {
            Ok(Ok(Ok(dims))) => dims,
            Ok(Ok(Err(error))) => {
                android_screen::stop();
                return Err(CallError::TrackPublishFailed(error));
            }
            _ => {
                android_screen::stop();
                return Err(CallError::TrackPublishFailed(
                    "Screen share unavailable".into(),
                ));
            }
        };
        let source = NativeVideoSource::new(VideoResolution { width, height }, true);
        let track =
            LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(source.clone()));
        // H.264 is broadly supported by Android MediaCodec; Hardware selects
        // CreateAndroidVideoEncoderFactory, never the desktop NVENC backend.
        let metered = android_screen::is_metered();
        let max_bitrate = if metered {
            2_000_000
        } else {
            super::super::screen_share_policy::Controller::android_max_bitrate(width, height, false)
        };
        let options = TrackPublishOptions {
            source: TrackSource::Screenshare,
            video_codec: VideoCodec::H264,
            video_encoder: VideoEncoderBackend::Hardware,
            degradation_preference: Some(DegradationPreference::MaintainFramerateAndResolution),
            simulcast: false,
            video_encoding: Some(VideoEncoding {
                max_bitrate,
                max_framerate: 30.0,
            }),
            ..Default::default()
        };
        let publication = local_participant
            .publish_track(LocalTrack::Video(track.clone()), options)
            .await
            .map_err(|error| {
                android_screen::stop();
                CallError::TrackPublishFailed(error.to_string())
            })?;
        *self.screen_share_track_sid.write() = Some(publication.sid());
        self.start_screen_adaptation(track, width, height, 30);
        // Only release the buffered first frame once the sender is published.
        if !android_screen::install_source(token, source) {
            self.stop_screen_share().await;
            return Err(CallError::TrackPublishFailed("Screen share stopped".into()));
        }
        Ok(())
    }

    /// Stop microphone capture and retire its published track.
    pub async fn stop_microphone(&self) {
        self.microphone_requested
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.audio_capture.write().stop();
        let sid = self.microphone_track_sid.write().take();
        let Some(sid) = sid else { return };
        let local_participant = {
            let room = self.room.read();
            match room.as_ref() {
                Some(room) => room.local_participant(),
                None => return,
            }
        };
        if let Err(error) = local_participant.unpublish_track(&sid).await {
            tracing::warn!(%error, %sid, "Could not unpublish microphone track");
        }
    }

    /// Stop camera capture AND unpublish the LiveKit track.
    ///
    /// Without the unpublish step the SFU keeps the track alive after the local
    /// capture loop ends, so remote viewers freeze on the last frame instead of
    /// showing the avatar. Mirrors `stop_screen_share`.
    pub async fn stop_camera(&self) {
        #[cfg(target_os = "ios")]
        self.camera_operation_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.camera_capture_retained
            .store(false, std::sync::atomic::Ordering::SeqCst);
        // Invalidate pending startup/rollback before waiting for capture's
        // lock. A switch that resumes after this stop must not restart it.
        self.camera_published
            .store(false, std::sync::atomic::Ordering::SeqCst);
        {
            let mut capture = self.video_capture.write();
            capture.stop();
        }
        let sid = self.camera_track_sid.write().take();
        let Some(sid) = sid else { return };
        let local_participant = {
            let room = self.room.read();
            match room.as_ref() {
                Some(r) => r.local_participant(),
                None => return,
            }
        };
        // Drop the self-preview frame so the "You" tile reverts to the avatar.
        if let Some(ref shared) = self.shared_frames {
            shared.remove_frame(&local_participant.identity().to_string());
        }
        match local_participant.unpublish_track(&sid).await {
            Ok(_) => tracing::info!("Unpublished camera track sid={}", sid),
            Err(e) => tracing::warn!("Failed to unpublish camera track {}: {}", sid, e),
        }
    }

    /// Stop screen share capture AND unpublish the LiveKit track.
    ///
    /// Without the unpublish step the SFU keeps the track alive after the
    /// local capture loop ends. Remote viewers stay subscribed to a
    /// frozen stream; restarting screen share creates a second track on
    /// top of the dead one and the receiver tile picks whichever
    /// subscription it had first.
    #[cfg(not(target_os = "ios"))]
    pub async fn stop_screen_share(&self) {
        if let Some(task) = self.screen_adaptation.write().take() {
            task.abort();
        }
        #[cfg(not(target_os = "android"))]
        {
            let mut capture = self.screen_capture.write();
            capture.stop();
        }
        #[cfg(target_os = "android")]
        super::super::android_screen::stop();
        let sid = self.screen_share_track_sid.write().take();
        let Some(sid) = sid else { return };
        let local_participant = {
            let room = self.room.read();
            match room.as_ref() {
                Some(r) => r.local_participant(),
                None => return,
            }
        };
        match local_participant.unpublish_track(&sid).await {
            Ok(_) => tracing::info!("Unpublished screen share track sid={}", sid),
            Err(e) => tracing::warn!("Failed to unpublish screen share track {}: {}", sid, e),
        }
        // Drop the local screen frame (its own tile key) so the screen tile
        // clears. The camera tile (bare local id) is untouched.
        if let Some(ref shared) = self.shared_frames {
            shared.remove_frame(&super::super::screen_share_frame_id(
                &local_participant.identity().to_string(),
                true,
            ));
        }
    }

    /// Toggle microphone mute.
    pub fn set_microphone_muted(&self, muted: bool) {
        self.audio_capture.write().set_muted(muted);
        // Starving the capture source does not reliably stop the published
        // track — on some platforms the RTP sender keeps emitting — so also
        // mute the publication itself, which disables the sender and signals
        // the mute to the SFU and remote peers.
        let sid = self.microphone_track_sid.read().clone();
        if let Some(sid) = sid
            && let Some(room) = self.room.read().as_ref()
        {
            if let Some(publication) = room.local_participant().get_track_publication(&sid) {
                if muted {
                    publication.mute();
                } else {
                    publication.unmute();
                }
            }
        }
    }

    pub(crate) fn reconnect_microphone_device(&self) -> Option<Option<String>> {
        self.microphone_requested
            .load(std::sync::atomic::Ordering::SeqCst)
            .then(|| {
                self.audio_capture
                    .read()
                    .selected_device()
                    .map(str::to_owned)
            })
    }

    #[cfg(not(target_os = "android"))]
    pub fn refresh_audio_devices(&self) {
        self.audio_capture.write().refresh_device();
        if let Some(playback) = self.audio_playback.read().as_ref()
            && let Err(error) = playback.refresh_device()
        {
            tracing::warn!(%error, "Could not refresh call output");
        }
    }

    pub fn recover_microphone_stream(&self) {
        if let Err(error) = self.audio_capture.write().recover_stream() {
            tracing::error!(%error, "Could not recover microphone capture stream");
        }
    }

    #[cfg(target_os = "android")]
    pub fn recover_audio_output_stream(&self) {
        if let Some(playback) = self.audio_playback.read().as_ref() {
            if let Err(error) = playback.recover_stream() {
                tracing::warn!(%error, "Could not reopen call output");
            }
        }
    }

    /// Check if microphone is muted.
    pub fn is_microphone_muted(&self) -> bool {
        self.audio_capture.read().is_muted()
    }

    /// Snapshot the effective selection before disconnect clears publication.
    pub(crate) fn reconnect_camera_selection(&self) -> Option<(String, VideoCaptureConfig)> {
        self.is_camera_enabled()
            .then(|| self.video_capture.read().reconnect_selection())
    }

    /// Check if the camera is currently on (track published).
    pub fn is_camera_enabled(&self) -> bool {
        self.camera_published
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A published track whose camera thread exited must be unpublished.
    pub fn camera_capture_failed(&self) -> bool {
        self.is_camera_enabled() && !self.video_capture.read().is_running()
    }

    /// Check if screen sharing is active.
    pub fn is_screen_sharing(&self) -> bool {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.screen_capture.read().is_running()
        }
        #[cfg(target_os = "android")]
        {
            super::super::android_screen::is_running()
        }
        #[cfg(target_os = "ios")]
        {
            false
        }
    }

    #[cfg(target_os = "android")]
    pub fn screen_share_capture_failed(&self) -> bool {
        self.screen_share_track_sid.read().is_some() && !super::super::android_screen::is_running()
    }

    /// Set playback volume for remote audio (0.0 to 1.0).
    pub fn set_playback_volume(&self, volume: f32) {
        if let Some(playback) = self.audio_playback.read().as_ref() {
            playback.set_volume(volume);
        }
    }

    /// Route remote audio to the named output device (see
    /// [`AudioPlayback::set_output_device`]).
    pub fn set_audio_output(&self, device: &str) -> Result<(), CallError> {
        match self.audio_playback.read().as_ref() {
            Some(playback) => playback.set_output_device(device),
            None => Err(CallError::DeviceError(
                "Audio playback unavailable".to_string(),
            )),
        }
    }

    /// Get current playback volume.
    pub fn playback_volume(&self) -> f32 {
        self.audio_playback
            .read()
            .as_ref()
            .map(|p| p.volume())
            .unwrap_or(1.0)
    }

    /// Locally mute/unmute a specific remote participant's audio. Frames
    /// keep decoding so the LiveKit stream stays healthy; muted frames are
    /// dropped before mixing.
    pub fn set_peer_audio_muted(&self, participant_id: &str, muted: bool) {
        if let Some(playback) = self.audio_playback.read().as_ref() {
            playback.set_peer_muted(participant_id, muted);
        }
    }

    /// Whether a remote participant is locally audio-muted.
    pub fn is_peer_audio_muted(&self, participant_id: &str) -> bool {
        self.audio_playback
            .read()
            .as_ref()
            .map(|p| p.is_peer_muted(participant_id))
            .unwrap_or(false)
    }

    /// Locally pause/resume rendering of a remote participant's video. The
    /// LiveKit subscription stays up; frames decode but are dropped before
    /// storage. The UI tile falls back to the avatar while paused.
    pub fn set_peer_video_paused(&self, participant_id: &str, paused: bool) {
        self.video_playback
            .read()
            .set_peer_paused(participant_id, paused);
    }

    /// Whether a remote participant's video is locally paused.
    pub fn is_peer_video_paused(&self, participant_id: &str) -> bool {
        self.video_playback.read().is_peer_paused(participant_id)
    }

    /// Pause or resume forwarding of an occluded remote video track at the SFU
    /// (`UpdateTrackSettings.disabled`) when hidden behind a maximized stage.
    /// Keeps the subscription alive so un-maximizing resumes cleanly.
    pub fn set_remote_video_occluded(&self, frame_key: &str, occluded: bool) {
        if frame_key.is_empty() {
            if !occluded {
                self.clear_occluded_remote_videos();
            }
            return;
        }
        let changed = {
            let mut set = self.occluded_remote_videos.write();
            if occluded {
                set.insert(frame_key.to_string())
            } else {
                set.remove(frame_key)
            }
        };
        if changed {
            self.apply_remote_video_enabled(frame_key, !occluded);
        }
    }

    /// Re-enable all remote video tracks previously paused due to UI occlusion.
    pub fn clear_occluded_remote_videos(&self) {
        let keys: Vec<String> = self.occluded_remote_videos.write().drain().collect();
        for key in keys {
            self.apply_remote_video_enabled(&key, true);
        }
    }

    fn apply_remote_video_enabled(&self, frame_key: &str, enabled: bool) {
        let (participant_id, want_screen) = super::super::parse_video_frame_key(frame_key);
        let room_guard = self.room.read();
        let Some(room) = room_guard.as_ref() else {
            return;
        };
        let identity = ParticipantIdentity(participant_id.to_string());
        let Some(participant) = room.remote_participants().get(&identity).cloned() else {
            return;
        };
        drop(room_guard);
        for publication in participant.track_publications().values() {
            if publication.kind() != TrackKind::Video {
                continue;
            }
            let is_screen = matches!(
                publication.source(),
                TrackSource::Screenshare | TrackSource::ScreenshareAudio
            );
            if is_screen != want_screen {
                continue;
            }
            if enabled
                && publication.simulcasted()
                && publication.dimension() == TrackDimension(0, 0)
            {
                publication.set_video_quality(livekit::track::VideoQuality::High);
            }
            publication.set_enabled(enabled);
        }
    }

    /// Get the latest video frame for a participant as raw data.
    ///
    /// Returns None if no frame is available for the participant.
    pub fn get_video_frame(
        &self,
        participant_id: &str,
    ) -> Option<super::super::shared_frames::VideoFrameData> {
        self.video_playback.read().get_frame(participant_id)
    }

    /// Get all remote video frames as raw data.
    pub fn get_all_video_frames(&self) -> Vec<super::super::shared_frames::VideoFrameData> {
        self.video_playback.read().get_all_frames()
    }

    /// Check if we have a video frame available for a participant.
    pub fn has_video_frame(&self, participant_id: &str) -> bool {
        self.video_playback.read().has_frame(participant_id)
    }

    /// Get the number of active video streams.
    pub fn video_stream_count(&self) -> usize {
        self.video_playback.read().stream_count()
    }
}
