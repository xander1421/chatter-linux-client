//! Audio playback for remote participant streams.
//!
//! Receives audio frames from remote participants via LiveKit and plays
//! them through the local audio output device using CPAL.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

#[cfg(not(target_os = "android"))]
use cpal::Device;
#[cfg(not(target_os = "android"))]
use cpal::StreamConfig;
#[cfg(not(target_os = "android"))]
use cpal::traits::StreamTrait;
#[cfg(not(target_os = "android"))]
use cpal::traits::{DeviceTrait, HostTrait};
use futures::StreamExt;
use livekit::track::RemoteAudioTrack;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use parking_lot::{Mutex, RwLock};
use tokio::sync::watch;

#[cfg(not(target_os = "android"))]
use super::audio_format::SYSTEM_DEFAULT;
#[cfg(target_os = "android")]
use super::audio_format::android_stream_rate;
use super::timing::CallTiming;
use crate::error::CallError;

/// Manages audio playback for remote participants.
///
/// Uses lazy initialization - the CPAL output stream is only created when
/// the first audio track is added, avoiding unnecessary PipeWire/ALSA streams
/// when no calls are active.
pub struct AudioPlayback {
    /// Active audio streams from remote participants.
    streams: Arc<RwLock<TrackMixer>>,
    /// CPAL output stream handle (lazily initialized).
    output_stream: Arc<RwLock<Option<OutputStream>>>,
    /// Sample rate for output (populated on init).
    sample_rate: Arc<RwLock<u32>>,
    /// Number of output channels (populated on init).
    channels: Arc<RwLock<u16>>,
    /// Whether playback is active.
    is_active: Arc<AtomicBool>,
    /// Volume (0.0 to 1.0).
    volume: Arc<AtomicU32>,
    /// 0 = no nonzero callback output, 1 = observed, 2 = reported off-thread.
    rendered_evidence: Arc<AtomicU8>,
    /// Output device chosen by the user (host-qualified CPAL device ID); `None` = default.
    /// Unused on Android, where AudioManager owns the route.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    output_device: RwLock<Option<String>>,
    #[cfg(not(target_os = "android"))]
    applied_device: RwLock<String>,
    stream_failed: Arc<AtomicBool>,
}

/// The live output stream. Desktop plays through CPAL on the chosen device;
/// Android opens a voice-communication stream through oboe (see
/// `ensure_stream_initialized`).
#[cfg(not(target_os = "android"))]
struct OutputStream {
    _stream: cpal::Stream,
    enabled: Arc<AtomicBool>,
    #[cfg(target_os = "ios")]
    _audio_session: crate::media::ios_audio_session::AudioSession,
}

/// The receive queues keep their session format across device replacements.
/// Convert in 10 ms blocks (the WebRTC resampler contract), retaining partial
/// device callbacks rather than dropping or duplicating samples at boundaries.
#[cfg(not(target_os = "android"))]
struct DesktopOutput {
    resampler: livekit::webrtc::native::audio_resampler::AudioResampler,
    mix: Vec<f32>,
    pcm: Vec<i16>,
    pending: Vec<i16>,
    offset: usize,
    input_rate: u32,
    input_channels: u16,
    output_rate: u32,
    output_channels: u16,
}

#[cfg(not(target_os = "android"))]
impl DesktopOutput {
    fn new(input_rate: u32, input_channels: u16, output_rate: u32, output_channels: u16) -> Self {
        Self {
            resampler: Default::default(),
            mix: vec![0.0; (input_rate / 100) as usize * input_channels as usize],
            pcm: vec![0; (input_rate / 100) as usize * input_channels as usize],
            pending: Vec::with_capacity((output_rate / 100) as usize * output_channels as usize),
            offset: 0,
            input_rate,
            input_channels,
            output_rate,
            output_channels,
        }
    }

    fn render<T: cpal::Sample + cpal::FromSample<f32>>(
        &mut self,
        data: &mut [T],
        mixer: &RwLock<TrackMixer>,
        active: &AtomicBool,
        volume: &AtomicU32,
        evidence: &AtomicU8,
    ) {
        if !active.load(Ordering::Relaxed) {
            data.fill(T::from_sample(0.0));
            self.pending.clear();
            self.offset = 0;
            return;
        }
        for sample in data {
            if self.offset == self.pending.len() {
                drain_mix(&mut self.mix, mixer, active, volume);
                for (pcm, mixed) in self.pcm.iter_mut().zip(&self.mix) {
                    *pcm = (mixed * 32768.0).clamp(-32768.0, 32767.0) as i16;
                }
                self.pending.clear();
                self.pending
                    .extend_from_slice(self.resampler.remix_and_resample(
                        &self.pcm,
                        self.input_rate / 100,
                        self.input_channels as u32,
                        self.input_rate,
                        self.output_channels as u32,
                        self.output_rate,
                    ));
                self.offset = 0;
            }
            let value = self.pending[self.offset] as f32 / 32768.0;
            self.offset += 1;
            record_rendered_samples(&[value], evidence);
            *sample = T::from_sample(value);
        }
    }
}

#[cfg(target_os = "android")]
type OutputStream = oboe::AudioStreamAsync<oboe::Output, VoiceOutput>;

/// A bounded queue in the output format, separate for each remote track.
struct SampleQueue {
    samples: VecDeque<f32>,
    capacity: usize,
    channels: usize,
    muted: bool,
}

impl SampleQueue {
    fn new(rate: usize, channels: usize, muted: bool) -> Self {
        let capacity = (rate / 2).max(1) * channels;
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
            channels,
            muted,
        }
    }

    fn push_pcm(&mut self, pcm: &[i16]) {
        if self.muted {
            return;
        }
        // NativeAudioStream converts to our output rate/channel count. Retain
        // whole interleaved frames so overflow never shifts channel alignment.
        for frame in pcm.chunks_exact(self.channels) {
            while self.samples.len() + self.channels > self.capacity {
                for _ in 0..self.channels {
                    self.samples.pop_front();
                }
            }
            self.samples
                .extend(frame.iter().map(|s| *s as f32 / 32768.0));
        }
    }

    fn set_muted(&mut self, muted: bool) {
        if self.muted != muted {
            self.muted = muted;
            self.samples.clear(); // Never play pre-mute speech when unmuting.
        }
    }
}

struct ActiveAudioStream {
    participant: String,
    queue: Arc<Mutex<SampleQueue>>,
    // Dropping the sender cancels even an idle receiver waiting for a frame.
    _stop: watch::Sender<()>,
}

#[derive(Default)]
struct TrackMixer {
    tracks: HashMap<String, ActiveAudioStream>,
    muted_peers: HashSet<String>,
}

impl TrackMixer {
    fn replace(
        &mut self,
        participant: String,
        sid: String,
        rate: usize,
        channels: usize,
    ) -> (Arc<Mutex<SampleQueue>>, watch::Receiver<()>) {
        let queue = Arc::new(Mutex::new(SampleQueue::new(
            rate,
            channels,
            self.muted_peers.contains(&participant),
        )));
        let (stop, receiver) = watch::channel(());
        // The old sender drops, its task stops, and its queued speech is no
        // longer in the mix. A late old frame can only reach its detached queue.
        self.tracks.insert(
            sid,
            ActiveAudioStream {
                participant,
                queue: queue.clone(),
                _stop: stop,
            },
        );
        (queue, receiver)
    }

    fn remove(&mut self, participant: &str, sid: Option<&str>) {
        self.tracks.retain(|track_sid, track| {
            !(track.participant == participant && sid.is_none_or(|sid| track_sid == sid))
        });
    }

    fn set_muted(&mut self, participant: &str, muted: bool) {
        if muted {
            self.muted_peers.insert(participant.to_owned());
        } else {
            self.muted_peers.remove(participant);
        }
        for track in self
            .tracks
            .values()
            .filter(|track| track.participant == participant)
        {
            track.queue.lock().set_muted(muted);
        }
    }
}

/// Sum the same output positions from every track. Starved tracks contribute
/// silence; they cannot consume another speaker's time. The realtime callback
/// never allocates, logs or waits for a lock. Contended input contributes silence
/// for this callback and retains its bounded queue for the next one.
fn drain_mix(
    data: &mut [f32],
    mixer: &RwLock<TrackMixer>,
    is_active: &AtomicBool,
    volume: &AtomicU32,
) {
    data.fill(0.0);
    if !is_active.load(Ordering::Relaxed) {
        return;
    }
    let Some(mixer) = mixer.try_read() else {
        return;
    };
    for track in mixer.tracks.values() {
        let Some(mut queue) = track.queue.try_lock() else {
            continue;
        };
        if queue.muted {
            continue;
        }
        for sample in data.iter_mut() {
            let Some(next) = queue.samples.pop_front() else {
                break;
            };
            *sample += next;
        }
    }
    let volume = f32::from_bits(volume.load(Ordering::Relaxed));
    for sample in data {
        *sample = (*sample * volume).clamp(-1.0, 1.0);
    }
}

// The output callback has already applied mute, mixing and volume. This marks
// consumption by the device API, not authenticated decryption or audibility.
fn record_rendered_samples(data: &[f32], evidence: &AtomicU8) {
    if evidence.load(Ordering::Relaxed) == 0
        && data
            .iter()
            .any(|sample| sample.is_finite() && *sample != 0.0)
    {
        let _ = evidence.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed);
    }
}

/// oboe data callback for the Android call stream: mono f32 from the mix.
#[cfg(target_os = "android")]
struct VoiceOutput {
    mixer: Arc<RwLock<TrackMixer>>,
    is_active: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    rendered_evidence: Arc<AtomicU8>,
    failed: Arc<AtomicBool>,
}

#[cfg(target_os = "android")]
impl oboe::AudioOutputCallback for VoiceOutput {
    type FrameType = (f32, oboe::Mono);

    fn on_audio_ready(
        &mut self,
        _stream: &mut dyn oboe::AudioOutputStreamSafe,
        data: &mut [f32],
    ) -> oboe::DataCallbackResult {
        drain_mix(data, &self.mixer, &self.is_active, &self.volume);
        record_rendered_samples(data, &self.rendered_evidence);
        oboe::DataCallbackResult::Continue
    }

    fn on_error_after_close(
        &mut self,
        _stream: &mut dyn oboe::AudioOutputStreamSafe,
        error: oboe::Error,
    ) {
        self.failed.store(true, Ordering::SeqCst);
        tracing::error!("Audio output stream closed: {:?}", error);
    }
}

impl AudioPlayback {
    /// Create a new audio playback manager.
    ///
    /// This does NOT create the CPAL output stream immediately. The stream
    /// is created lazily when `add_track()` is called for the first time.
    /// This prevents idle PipeWire/ALSA streams when no calls are active.
    pub fn new() -> Result<Self, CallError> {
        tracing::info!("Audio playback manager created (stream will be initialized on first use)");

        Ok(Self {
            streams: Arc::new(RwLock::new(TrackMixer::default())),
            output_stream: Arc::new(RwLock::new(None)),
            sample_rate: Arc::new(RwLock::new(48000)), // Default, updated on init
            channels: Arc::new(RwLock::new(2)),        // Default, updated on init
            is_active: Arc::new(AtomicBool::new(true)),
            volume: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            rendered_evidence: Arc::new(AtomicU8::new(0)),
            output_device: RwLock::new(None),
            #[cfg(not(target_os = "android"))]
            applied_device: RwLock::new(String::new()),
            stream_failed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Resolve a host-qualified device ID, or the host default for `None`.
    #[cfg(not(target_os = "android"))]
    fn find_output_device(name: Option<&str>) -> Result<Device, CallError> {
        if crate::system::null_audio() {
            return Err(CallError::DeviceError(
                "audio devices disabled (CHATTER_NULL_AUDIO)".to_string(),
            ));
        }
        let host = cpal::default_host();
        match name {
            None => host
                .default_output_device()
                .ok_or_else(|| CallError::DeviceError("No audio output device found".to_string())),
            Some(name) => host
                .output_devices()
                .map_err(|e| {
                    CallError::DeviceError(format!("Failed to list output devices: {}", e))
                })?
                .find(|d| d.id().map(|id| id.to_string()).is_ok_and(|n| n == name))
                .ok_or_else(|| {
                    CallError::DeviceError(format!("Output device '{}' not found", name))
                }),
        }
    }

    /// Route remote audio to the output device called `name` (an id from
    /// [`Self::list_devices`]).
    ///
    /// Before the first track this only records the choice. Mid-call the
    /// stream uses the new device's supported format, converting the retained
    /// mixer format at the output boundary. A failed open leaves the active
    /// stream and requested selection intact.
    #[cfg(not(target_os = "android"))]
    pub fn set_output_device(&self, name: &str) -> Result<(), CallError> {
        let device = Self::find_output_device((name != SYSTEM_DEFAULT).then_some(name))?;
        if self.output_stream.read().is_some() {
            let stream = self.build_stream(&device)?;
            self.install_stream(stream);
        }
        *self.applied_device.write() = device.id().map(|id| id.to_string()).unwrap_or_default();
        *self.output_device.write() = (name != SYSTEM_DEFAULT).then(|| name.to_string());
        tracing::info!("Audio playback: output device set to '{}'", name);
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    pub fn selected_output(&self) -> (String, Option<String>) {
        (
            self.applied_device.read().clone(),
            self.output_device.read().clone(),
        )
    }

    /// Keep the requested choice through a temporary unplug; rebuild only
    /// playback, preserving the mixer, participant mutes and volume.
    #[cfg(not(target_os = "android"))]
    pub fn refresh_device(&self) -> Result<(), CallError> {
        if crate::system::null_audio() || self.output_stream.read().is_none() {
            return Ok(());
        }
        let requested = self.output_device.read().clone();
        let device = Self::find_output_device(requested.as_deref())
            .or_else(|_| Self::find_output_device(None))?;
        let name = device.id().map(|id| id.to_string()).unwrap_or_default();
        if name != *self.applied_device.read() || self.stream_failed.load(Ordering::SeqCst) {
            let (device, stream) = match self.build_stream(&device) {
                Ok(stream) => (device, stream),
                Err(_) if requested.is_some() => {
                    let fallback = Self::find_output_device(None)?;
                    if fallback.id().map(|id| id.to_string()).unwrap_or_default()
                        == *self.applied_device.read()
                        && !self.stream_failed.load(Ordering::SeqCst)
                    {
                        return Ok(());
                    }
                    let stream = self.build_stream(&fallback)?;
                    (fallback, stream)
                }
                Err(error) => return Err(error),
            };
            self.install_stream(stream);
            *self.applied_device.write() = device.id().map(|id| id.to_string()).unwrap_or_default();
        }
        Ok(())
    }

    /// Android has no output-device list: the call route (earpiece, speaker,
    /// headset) is AudioManager's, chosen by the platform layer.
    #[cfg(target_os = "android")]
    pub fn set_output_device(&self, name: &str) -> Result<(), CallError> {
        Err(CallError::DeviceError(format!(
            "Output device '{name}' not selectable on Android; the call route is set by AudioManager"
        )))
    }

    #[cfg(target_os = "android")]
    pub fn recover_stream(&self) -> Result<(), CallError> {
        if crate::system::null_audio() {
            return Ok(());
        }
        if !self.stream_failed.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.streams.read().tracks.is_empty() {
            self.stream_failed.store(false, Ordering::SeqCst);
            return Ok(());
        }
        // Retain mixer, track receivers, per-peer mutes and fixed output format.
        self.output_stream.write().take();
        self.ensure_stream_initialized()?;
        self.stream_failed.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Open the Android call stream (called lazily on first track).
    ///
    /// `USAGE_VOICE_COMMUNICATION` is what makes the stream follow the call
    /// route AudioManager selects (`setCommunicationDevice` /
    /// `setSpeakerphoneOn`); CPAL opens every stream as media, which plays on
    /// the loudspeaker whatever the route says. OpenSL ES rather than AAudio:
    /// an AAudio stream is DISCONNECTED whenever its routed device changes (every
    /// speaker toggle, every headset plug), while an OpenSL ES player is moved
    /// to the new device by the framework and keeps playing.
    #[cfg(target_os = "android")]
    fn ensure_stream_initialized(&self) -> Result<(), CallError> {
        use oboe::{AudioStream as _, AudioStreamBase as _};

        if self.output_stream.read().is_some() {
            return Ok(());
        }
        let requested_rate = android_stream_rate();
        let mut stream = oboe::AudioStreamBuilder::default()
            .set_output()
            .set_f32()
            .set_mono()
            .set_audio_api(oboe::AudioApi::OpenSLES)
            .set_usage(oboe::Usage::VoiceCommunication)
            .set_content_type(oboe::ContentType::Speech)
            .set_sample_rate(requested_rate as i32)
            .set_sample_rate_conversion_quality(oboe::SampleRateConversionQuality::None)
            .set_callback(VoiceOutput {
                mixer: self.streams.clone(),
                is_active: self.is_active.clone(),
                volume: self.volume.clone(),
                rendered_evidence: self.rendered_evidence.clone(),
                failed: self.stream_failed.clone(),
            })
            .open_stream()
            .map_err(|e| {
                CallError::DeviceError(format!("Failed to open voice output stream: {:?}", e))
            })?;
        tracing::info!(requested_rate, actual_rate = stream.get_sample_rate(), channels = ?stream.get_channel_count(), "Communication output negotiated (not audibility proof)");
        if stream.get_sample_rate() as u32 != requested_rate
            || stream.get_channel_count() != oboe::ChannelCount::Mono
        {
            return Err(CallError::DeviceError(
                "Communication output refused fixed mono format".into(),
            ));
        }
        *self.sample_rate.write() = requested_rate;
        *self.channels.write() = 1;
        stream.start().map_err(|e| {
            CallError::DeviceError(format!("Failed to start audio playback: {:?}", e))
        })?;
        tracing::info!(
            "Audio playback: voice-communication stream at {}Hz mono",
            stream.get_sample_rate()
        );
        *self.output_stream.write() = Some(stream);
        Ok(())
    }

    /// Initialize the CPAL output stream (called lazily on first track).
    #[cfg(not(target_os = "android"))]
    fn ensure_stream_initialized(&self) -> Result<(), CallError> {
        // Tracks are mixed but never rendered to a speaker.
        if crate::system::null_audio() {
            return Ok(());
        }
        // Check if already initialized
        {
            let stream_guard = self.output_stream.read();
            if stream_guard.is_some() {
                return Ok(());
            }
        }

        // A chosen device that has since disappeared falls back to the default
        // rather than leaving the call silent.
        let chosen = self.output_device.read().clone();
        let output_device = match Self::find_output_device(chosen.as_deref()) {
            Ok(device) => device,
            Err(e) if chosen.is_some() => {
                tracing::warn!("{}; using the default output", e);
                Self::find_output_device(None)?
            }
            Err(e) => return Err(e),
        };

        let output_stream = self.build_stream(&output_device)?;
        self.install_stream(output_stream);
        *self.applied_device.write() = output_device
            .id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    fn install_stream(&self, stream: OutputStream) {
        let mut current = self.output_stream.write();
        if let Some(old) = current.as_ref() {
            old.enabled.store(false, Ordering::SeqCst);
        }
        stream.enabled.store(true, Ordering::SeqCst);
        *current = Some(stream);
        self.stream_failed.store(false, Ordering::SeqCst);
    }

    /// Open exactly the device's advertised default format, including its PCM
    /// sample type. Receive tasks always retain the session mixer format.
    #[cfg(not(target_os = "android"))]
    fn build_stream(&self, device: &Device) -> Result<OutputStream, CallError> {
        let mut candidates = Vec::new();
        if let Ok(default) = device.default_output_config() {
            candidates.push(default);
        }
        if let Ok(configs) = device.supported_output_configs() {
            for range in configs {
                let rate = 48000u32.clamp(range.min_sample_rate(), range.max_sample_rate());
                candidates.push(range.with_sample_rate(rate));
            }
        }
        let mut last_error =
            CallError::DeviceError("No compatible mono/stereo output format".into());
        for supported in candidates {
            // The existing WebRTC remix supports mono/stereo and 10 ms blocks.
            if !matches!(supported.channels(), 1 | 2)
                || supported.sample_rate() < 8000
                || supported.sample_rate() > 96000
                || supported.sample_rate() % 100 != 0
            {
                continue;
            }
            match self.build_supported_stream(device, supported) {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    #[cfg(not(target_os = "android"))]
    fn build_supported_stream(
        &self,
        device: &Device,
        supported: cpal::SupportedStreamConfig,
    ) -> Result<OutputStream, CallError> {
        let config = supported.config();
        match supported.sample_format() {
            cpal::SampleFormat::F32 => self.build_typed_stream::<f32>(device, config),
            cpal::SampleFormat::F64 => self.build_typed_stream::<f64>(device, config),
            cpal::SampleFormat::I8 => self.build_typed_stream::<i8>(device, config),
            cpal::SampleFormat::I16 => self.build_typed_stream::<i16>(device, config),
            cpal::SampleFormat::I24 => self.build_typed_stream::<cpal::I24>(device, config),
            cpal::SampleFormat::I32 => self.build_typed_stream::<i32>(device, config),
            cpal::SampleFormat::I64 => self.build_typed_stream::<i64>(device, config),
            cpal::SampleFormat::U8 => self.build_typed_stream::<u8>(device, config),
            cpal::SampleFormat::U16 => self.build_typed_stream::<u16>(device, config),
            cpal::SampleFormat::U24 => self.build_typed_stream::<cpal::U24>(device, config),
            cpal::SampleFormat::U32 => self.build_typed_stream::<u32>(device, config),
            cpal::SampleFormat::U64 => self.build_typed_stream::<u64>(device, config),
            format => Err(CallError::DeviceError(format!(
                "Unsupported output PCM: {format}"
            ))),
        }
    }

    #[cfg(not(target_os = "android"))]
    fn build_typed_stream<T>(
        &self,
        device: &Device,
        config: StreamConfig,
    ) -> Result<OutputStream, CallError>
    where
        T: cpal::SizedSample + cpal::FromSample<f32>,
    {
        #[cfg(target_os = "ios")]
        let audio_session = crate::media::ios_audio_session::AudioSession::acquire(false)
            .map_err(CallError::DeviceError)?;
        let mut output = DesktopOutput::new(
            *self.sample_rate.read(),
            *self.channels.read(),
            config.sample_rate,
            config.channels,
        );
        let mixer = self.streams.clone();
        let active = self.is_active.clone();
        let volume = self.volume.clone();
        let evidence = self.rendered_evidence.clone();
        let failed = self.stream_failed.clone();
        // A candidate may start before installation, but must not consume the
        // old stream's queues until build AND play have succeeded.
        let enabled = Arc::new(AtomicBool::new(false));
        let callback_enabled = enabled.clone();
        let error_enabled = enabled.clone();
        let stream = device
            .build_output_stream(
                config,
                move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                    if callback_enabled.load(Ordering::SeqCst) {
                        output.render(data, &mixer, &active, &volume, &evidence);
                    } else {
                        data.fill(T::from_sample(0.0));
                    }
                },
                move |err| {
                    if error_enabled.load(Ordering::SeqCst) {
                        failed.store(true, Ordering::SeqCst);
                        tracing::error!("Audio output error: {}", err);
                    }
                },
                None,
            )
            .map_err(|e| CallError::DeviceError(format!("Failed to build output stream: {e}")))?;
        stream
            .play()
            .map_err(|e| CallError::DeviceError(format!("Failed to start audio playback: {e}")))?;
        Ok(OutputStream {
            _stream: stream,
            enabled,
            #[cfg(target_os = "ios")]
            _audio_session: audio_session,
        })
    }

    /// Add a remote audio track for playback.
    pub fn add_track(&self, participant_id: String, track: RemoteAudioTrack) {
        self.add_track_timed(participant_id, track, None);
    }

    pub(crate) fn add_track_timed(
        &self,
        participant_id: String,
        track: RemoteAudioTrack,
        timing: Option<CallTiming>,
    ) {
        if let Some(timing) = &timing {
            timing.mark("remote_audio_track_subscribed");
        }
        tracing::info!("Adding audio track from participant: {}", participant_id);

        // Re-activate playback (may have been stopped by a previous call)
        self.is_active.store(true, Ordering::Relaxed);

        // Lazily initialize the CPAL stream on first track
        if let Err(e) = self.ensure_stream_initialized() {
            tracing::error!(
                "Failed to initialize audio output: {}. Remote audio will not be played.",
                e
            );
            return;
        }

        let target_sample_rate = *self.sample_rate.read() as i32;
        let target_channels = *self.channels.read() as usize;
        let (queue, mut stopped) = self.streams.write().replace(
            participant_id,
            track.sid().to_string(),
            target_sample_rate as usize,
            target_channels,
        );
        // libwebrtc 0.3.41's typed RTP stats use serde(default) on plain
        // u64 counters: absent received/concealed fields become zero. Their
        // availability cannot be established from this API, so do not report
        // fabricated zero deltas. A presence-preserving SDK API is required.
        tracing::debug!(
            sample_counters = "unavailable",
            "Remote audio evidence availability"
        );
        let rtc_track = track.rtc_track();
        let mut audio_stream =
            NativeAudioStream::new(rtc_track, target_sample_rate, target_channels as i32);
        let rendered_evidence = self.rendered_evidence.clone();

        tokio::spawn(async move {
            let mut first_nonzero = true;
            let mut first_frame = true;
            let mut last_output_probe = std::time::Instant::now();
            let mut evidence_tick = tokio::time::interval(std::time::Duration::from_millis(100));
            evidence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    _ = evidence_tick.tick() => {
                        if rendered_evidence.compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                            tracing::info!(stage = "remote_pcm_rendered", "Nonzero mixed PCM consumed by audio output callback (not decryption or audibility proof)");
                        }
                        // Sample again off the real-time callback so a later
                        // reconnect can establish fresh output evidence. This
                        // shared flag describes the mixed output, never a peer.
                        if last_output_probe.elapsed() >= std::time::Duration::from_secs(5)
                            && rendered_evidence.compare_exchange(2, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok()
                        {
                            last_output_probe = std::time::Instant::now();
                        }
                    },
                    frame = audio_stream.next() => {
                        let Some(frame) = frame else { break; };
                        if first_frame && !frame.data.is_empty() {
                            if let Some(timing) = &timing { timing.first_decoded_frame(); }
                            first_frame = false;
                        }
                        let mut queue = queue.lock();
                        if queue.muted { continue; }
                        let nonzero = first_nonzero && frame.data.iter().any(|&s| s != 0);
                        queue.push_pcm(&frame.data);
                        drop(queue);
                        if nonzero {
                            // Post-decoder PCM can include concealment. Neither
                            // queued PCM nor RTP counters prove cryptor success
                            // or audible output. Do not attach peer identifiers.
                            tracing::info!("First nonzero remote PCM queued (not decryption or audible-output proof)");
                            first_nonzero = false;
                        }
                    }
                }
            }
        });
    }

    /// Remove all audio from a departed participant.
    pub fn remove_track(&self, participant_id: &str) {
        self.streams.write().remove(participant_id, None);
    }

    /// An unsubscribe for an old track must not remove its replacement.
    pub fn remove_track_if_sid(&self, participant_id: &str, sid: &str) {
        self.streams.write().remove(participant_id, Some(sid));
    }

    /// Set playback volume (0.0 to 1.0).
    pub fn set_volume(&self, vol: f32) {
        self.volume.store(
            if vol.is_finite() {
                vol.clamp(0.0, 1.0)
            } else {
                0.0
            }
            .to_bits(),
            Ordering::Relaxed,
        );
    }

    /// Locally mute/unmute a remote participant's audio. Frames keep
    /// decoding (so the connection stays healthy and unmute is instant);
    /// muted frames are simply discarded before mixing.
    pub fn set_peer_muted(&self, participant_id: &str, muted: bool) {
        self.streams.write().set_muted(participant_id, muted);
    }

    pub fn is_peer_muted(&self, participant_id: &str) -> bool {
        self.streams.read().muted_peers.contains(participant_id)
    }

    /// Get current volume.
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    /// Stop all playback.
    pub fn stop(&self) {
        self.is_active.store(false, Ordering::Relaxed);

        // Drop cancellation senders and detach all queued speech before
        // shutting down output. Do not hold the registry lock while CPAL stops.
        self.streams.write().tracks.clear();
        *self.output_stream.write() = None;
        self.rendered_evidence.store(0, Ordering::Relaxed);
        self.stream_failed.store(false, Ordering::SeqCst);

        tracing::info!("Audio playback stopped");
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_failed_explicit_selection_preserves_requested_and_applied_snapshot() {
        assert!(crate::system::null_audio());
        let playback = AudioPlayback::new().unwrap();
        *playback.output_device.write() = Some("previous-request".into());
        *playback.applied_device.write() = "previous-actual".into();
        playback.set_volume(0.4);
        playback.set_peer_muted("alice", true);
        assert!(playback.set_output_device("unavailable-device").is_err());
        assert_eq!(
            playback.selected_output(),
            ("previous-actual".into(), Some("previous-request".into()))
        );
        assert_eq!(playback.volume(), 0.4);
        assert!(playback.is_peer_muted("alice"));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_replacement_formats_keep_receive_queues_mute_and_volume() {
        assert!(crate::system::null_audio());
        let mixer = RwLock::new(TrackMixer::default());
        let (audible, _receive) = mixer.write().replace("alice".into(), "a".into(), 48000, 2);
        let (muted, _muted_receive) = mixer.write().replace("bob".into(), "b".into(), 48000, 2);
        mixer.write().set_muted("bob", true);
        let active = AtomicBool::new(true);
        let volume = AtomicU32::new(0.5f32.to_bits());
        let evidence = AtomicU8::new(0);
        // 100 ms per device, without replacing receivers or mixer queues.
        for (rate, channels) in [(16000, 1), (44100, 2), (48000, 2)] {
            audible.lock().push_pcm(&vec![16384; 4800 * 2]);
            muted.lock().push_pcm(&vec![32767; 4800 * 2]);
            let mut output = DesktopOutput::new(48000, 2, rate, channels);
            let mut rendered = vec![0.0f32; rate as usize / 10 * channels as usize];
            // Deliberately split in the middle of an interleaved frame/block.
            for chunk in rendered.chunks_mut(137) {
                output.render(chunk, &mixer, &active, &volume, &evidence);
            }
            assert!(
                rendered[rendered.len() / 2..]
                    .iter()
                    .all(|s| (*s - 0.25).abs() < 0.005)
            );
            assert!(audible.lock().samples.is_empty());
            assert!(muted.lock().samples.is_empty());
            assert!(Arc::ptr_eq(&mixer.read().tracks["a"].queue, &audible));
            assert!(mixer.read().muted_peers.contains("bob"));
        }
        assert_eq!(evidence.load(Ordering::Relaxed), 1);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn desktop_stereo_to_mono_remixes_and_integer_silence_is_centered() {
        let mixer = RwLock::new(TrackMixer::default());
        let (queue, _receive) = mixer.write().replace("alice".into(), "a".into(), 48000, 2);
        queue.lock().push_pcm(&[16384, -16384].repeat(480));
        let mut output = DesktopOutput::new(48000, 2, 16000, 1);
        let mut rendered = [0u16; 160];
        output.render(
            &mut rendered,
            &mixer,
            &AtomicBool::new(true),
            &AtomicU32::new(1.0f32.to_bits()),
            &AtomicU8::new(0),
        );
        assert!(rendered.iter().all(|s| *s == 32768));
        assert!(queue.lock().samples.is_empty());
    }

    #[test]
    fn output_evidence_requires_nonzero_finite_rendered_samples_and_reports_once() {
        let evidence = AtomicU8::new(0);
        record_rendered_samples(&[0.0, -0.0, f32::NAN], &evidence);
        assert_eq!(evidence.load(Ordering::Relaxed), 0);
        record_rendered_samples(&[0.25], &evidence);
        assert_eq!(evidence.load(Ordering::Relaxed), 1);
        assert!(
            evidence
                .compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        );
        record_rendered_samples(&[0.5], &evidence);
        assert_eq!(evidence.load(Ordering::Relaxed), 2);
        assert!(
            evidence
                .compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        );
    }

    fn render(mixer: &RwLock<TrackMixer>, length: usize, volume: f32) -> Vec<f32> {
        let mut output = vec![9.0; length];
        drain_mix(
            &mut output,
            mixer,
            &AtomicBool::new(true),
            &AtomicU32::new(volume.to_bits()),
        );
        output
    }

    #[test]
    fn simultaneous_speakers_share_output_time_and_clip_after_volume() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _alice_stop) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        let (bob, _bob_stop) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        alice.lock().push_pcm(&[16384, -16384, 24576, -24576]);
        bob.lock().push_pcm(&[8192, 8192, 24576, -24576]);
        assert_eq!(render(&mixer, 4, 1.0), [0.75, -0.25, 1.0, -1.0]);
        assert_eq!(render(&mixer, 4, 1.0), [0.0; 4]);
        alice.lock().push_pcm(&[24576]);
        bob.lock().push_pcm(&[24576]);
        assert_eq!(render(&mixer, 1, 0.5), [0.75]);
    }

    #[test]
    fn starved_speaker_and_inactive_output_are_silent() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        let (_bob, _) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        alice.lock().push_pcm(&[8192, 16384]);
        assert_eq!(render(&mixer, 4, 1.0), [0.25, 0.5, 0.0, 0.0]);
        alice.lock().push_pcm(&[8192]);
        let mut output = [1.0; 2];
        drain_mix(
            &mut output,
            &mixer,
            &AtomicBool::new(false),
            &AtomicU32::new(1.0f32.to_bits()),
        );
        assert_eq!(output, [0.0; 2]);
    }

    #[test]
    fn mute_discards_backlog_and_input_but_other_speaker_keeps_playing() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        let (bob, _) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        alice.lock().push_pcm(&[16384; 4]);
        mixer.write().set_muted("alice", true);
        alice.lock().push_pcm(&[16384; 4]);
        bob.lock().push_pcm(&[8192; 4]);
        assert_eq!(render(&mixer, 4, 1.0), [0.25; 4]);
        mixer.write().set_muted("alice", false);
        assert_eq!(render(&mixer, 4, 1.0), [0.0; 4]);
        alice.lock().push_pcm(&[16384]);
        assert_eq!(render(&mixer, 1, 1.0), [0.5]);
    }

    #[test]
    fn removal_replacement_and_late_unsubscribe_cannot_replay_old_speech() {
        let mixer = RwLock::new(TrackMixer::default());
        let (old, old_stop) = mixer
            .write()
            .replace("alice".into(), "new".into(), 48000, 1);
        old.lock().push_pcm(&[16384; 4]);
        let (new, _new_stop) = mixer
            .write()
            .replace("alice".into(), "new".into(), 48000, 1);
        assert!(
            old_stop.has_changed().is_err(),
            "replacement drops cancellation sender"
        );
        old.lock().push_pcm(&[16384; 4]); // Frame racing cancellation is detached.
        mixer.write().remove("alice", Some("old"));
        new.lock().push_pcm(&[8192; 4]);
        assert_eq!(render(&mixer, 4, 1.0), [0.25; 4]);
        new.lock().push_pcm(&[8192; 4]);
        mixer.write().remove("alice", Some("new"));
        assert_eq!(render(&mixer, 4, 1.0), [0.0; 4]);
        // Clear/stop detaches every participant, including frames arriving late.
        let (late, _) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        mixer.write().tracks.clear();
        late.lock().push_pcm(&[16384]);
        assert_eq!(render(&mixer, 1, 1.0), [0.0]);
    }

    #[test]
    fn replacement_retains_participant_mute_and_queues_are_independently_bounded() {
        let mut mixer = TrackMixer::default();
        mixer.set_muted("alice", true);
        let (alice, _) = mixer.replace("alice".into(), "a".into(), 8, 2);
        alice.lock().push_pcm(&[16384; 20]);
        assert!(alice.lock().samples.is_empty());
        let (bob, _) = mixer.replace("bob".into(), "b".into(), 8, 2);
        bob.lock()
            .push_pcm(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert_eq!(
            bob.lock().samples.iter().copied().collect::<Vec<_>>(),
            [5, 6, 7, 8, 9, 10, 11, 12].map(|s| s as f32 / 32768.0)
        );
        assert_eq!(
            render(&RwLock::new(mixer), 8, 1.0),
            [5, 6, 7, 8, 9, 10, 11, 12].map(|s| s as f32 / 32768.0)
        );
    }

    #[test]
    fn one_participants_multiple_tracks_mix_and_remove_independently() {
        let mixer = RwLock::new(TrackMixer::default());
        let (mic, _) = mixer
            .write()
            .replace("alice".into(), "mic".into(), 48000, 2);
        let (screen, _) = mixer
            .write()
            .replace("alice".into(), "screen".into(), 48000, 2);
        mic.lock().push_pcm(&[16384, -16384]);
        screen.lock().push_pcm(&[8192, 8192]);
        assert_eq!(render(&mixer, 2, 1.0), [0.75, -0.25]);
        mixer.write().set_muted("alice", true);
        mic.lock().push_pcm(&[16384, -16384]);
        screen.lock().push_pcm(&[8192, 8192]);
        assert_eq!(render(&mixer, 2, 1.0), [0.0; 2]);
        mixer.write().set_muted("alice", false);
        mixer.write().remove("alice", Some("mic"));
        mic.lock().push_pcm(&[16384, -16384]);
        screen.lock().push_pcm(&[8192, 8192]);
        assert_eq!(render(&mixer, 2, 1.0), [0.25; 2]);
        mixer.write().remove("alice", None);
        assert!(mixer.read().tracks.is_empty());
    }

    #[test]
    fn repeated_unmuted_update_does_not_discard_live_audio() {
        let mixer = RwLock::new(TrackMixer::default());
        let (queue, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        queue.lock().push_pcm(&[8192]);
        mixer.write().set_muted("alice", false);
        assert_eq!(render(&mixer, 1, 1.0), [0.25]);
    }

    #[test]
    fn volume_rejects_nonfinite_values_and_stays_in_range() {
        let playback = AudioPlayback::new().unwrap();
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0] {
            playback.set_volume(invalid);
            assert_eq!(playback.volume(), 0.0);
        }
        playback.set_volume(2.0);
        assert_eq!(playback.volume(), 1.0);
        playback.set_volume(0.25);
        assert_eq!(playback.volume(), 0.25);
    }

    #[test]
    fn callback_does_not_wait_for_registry_or_producer_locks() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        alice.lock().push_pcm(&[16384]);
        let held = mixer.write();
        assert_eq!(render(&mixer, 1, 1.0), [0.0]);
        drop(held);
        let held = alice.lock();
        assert_eq!(render(&mixer, 1, 1.0), [0.0]);
        drop(held);
        assert_eq!(render(&mixer, 1, 1.0), [0.5]);
    }
}
