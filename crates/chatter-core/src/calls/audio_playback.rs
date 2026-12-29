//! Audio playback for remote participant streams.
//!
//! Receives audio frames from remote participants via LiveKit and plays
//! them through the local audio output device using CPAL.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
#[cfg(target_os = "android")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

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
use parking_lot::RwLock;
use tokio::sync::watch;

#[cfg(not(target_os = "android"))]
use super::audio_format::SYSTEM_DEFAULT;
#[cfg(target_os = "android")]
use super::audio_format::android_stream_rate;
use super::timing::CallTiming;
use crate::error::CallError;

/// Target downstream audio queue ceiling before active excess-latency trimming.
/// Keeps call audio responsive after OS/route stalls or clock drift instead of
/// letting the FIFO latch at 500 ms behind video.
const QUEUE_HIGH_WATER_MS: usize = 80;
const QUEUE_TRIM_TARGET_MS: usize = 40;
/// Cap on how far `VideoPlayback` may delay camera presentation to match audio
/// hardware latency (prevents excessive visual lag on broken HAL timestamps).
const MAX_VIDEO_SYNC_DELAY_MS: u32 = 400;
/// Approximate local video presentation latency after `NativeVideoStream`:
/// - Android: libyuv (~2 ms) + 16 ms subscriber interval + SurfaceView swap (~10 ms)
/// - Desktop: libyuv (~1 ms) + 4 ms subscriber interval + vsync (~15 ms)
#[cfg(target_os = "android")]
const VIDEO_PIPELINE_OVERHEAD_MS: u32 = 28;
#[cfg(not(target_os = "android"))]
const VIDEO_PIPELINE_OVERHEAD_MS: u32 = 20;

#[cfg(target_os = "android")]
static ANDROID_ROUTE_GEN: AtomicU64 = AtomicU64::new(0);

/// Notify `AudioPlayback` that Android's acknowledged communication audio route
/// changed (speaker / earpiece / wired / Bluetooth) so hardware output latency
/// can be re-measured for A/V synchronization.
#[cfg(target_os = "android")]
pub fn notify_android_route_changed() {
    ANDROID_ROUTE_GEN.fetch_add(1, Ordering::Release);
}

/// Shared downstream audio playout delay telemetry consumed by `VideoPlayback`
/// so remote camera frames are presented in sync with speaker output.
#[derive(Clone, Default)]
pub(crate) struct AudioPlayoutClock {
    inner: Arc<AudioPlayoutClockInner>,
}

#[derive(Default)]
struct AudioPlayoutClockInner {
    /// Measured (or estimated) hardware + OS mixer latency after audio callback.
    hw_output_delay_ms: AtomicU32,
    /// Smoothed local `SampleQueue` backlog in milliseconds.
    queue_delay_ms: AtomicU32,
    /// Active unmuted remote audio track counts per participant identity.
    active_peers: RwLock<HashMap<String, usize>>,
    #[cfg(target_os = "android")]
    probe_running: AtomicBool,
}

impl AudioPlayoutClock {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(any(target_os = "android", test))]
    pub(crate) fn set_hw_output_delay_ms(&self, delay_ms: u32) {
        self.inner
            .hw_output_delay_ms
            .store(delay_ms.min(600), Ordering::Relaxed);
    }

    pub(crate) fn hw_output_delay_ms(&self) -> u32 {
        self.inner.hw_output_delay_ms.load(Ordering::Relaxed)
    }

    pub(crate) fn queue_delay_ms(&self) -> u32 {
        self.inner.queue_delay_ms.load(Ordering::Relaxed)
    }

    fn update_queue_delay_ms(&self, sample_ms: u32) {
        // Lightweight integer EMA on the realtime callback (no locks/allocs).
        let prev = self.inner.queue_delay_ms.load(Ordering::Relaxed);
        let next = if prev == 0 {
            sample_ms
        } else {
            (prev.saturating_mul(3).saturating_add(sample_ms)) / 4
        };
        self.inner.queue_delay_ms.store(next, Ordering::Relaxed);
    }

    fn sync_active_peers(&self, mixer: &TrackMixer) {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for track in mixer.tracks.values() {
            if !mixer.muted_peers.contains(&track.participant) {
                *counts.entry(track.participant.clone()).or_insert(0) += 1;
            }
        }
        *self.inner.active_peers.write() = counts;
    }

    fn clear_active_peers(&self) {
        self.inner.active_peers.write().clear();
        self.inner.queue_delay_ms.store(0, Ordering::Relaxed);
    }

    pub(crate) fn has_active_audio(&self, participant_id: &str) -> bool {
        self.inner
            .active_peers
            .read()
            .get(participant_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// Additional delay `VideoPlayback` should apply to a remote camera frame
    /// from `participant_id` so video lands on screen when matching audio exits
    /// the speaker. Returns `Duration::ZERO` when the peer has no active audio
    /// or when downstream audio delay already matches local video render cost.
    pub(crate) fn video_sync_delay_for_peer(&self, participant_id: &str) -> Duration {
        if !self.has_active_audio(participant_id) {
            return Duration::ZERO;
        }
        let audio_ms = self
            .hw_output_delay_ms()
            .saturating_add(self.queue_delay_ms());
        let hold_ms = audio_ms
            .saturating_sub(VIDEO_PIPELINE_OVERHEAD_MS)
            .min(MAX_VIDEO_SYNC_DELAY_MS);
        Duration::from_millis(hold_ms as u64)
    }
}

/// Non-disruptive one-shot AAudio `USAGE_VOICE_COMMUNICATION` latency probe.
///
/// OpenSL ES does not implement `calculate_latency_millis()`, while Android's
/// `VoiceCommunication` AudioFlinger path can add ~250+ ms of deep-buffer
/// output latency (verified on Galaxy S9+ at ~260–276 ms). Opening a brief
/// silent shared AAudio stream alongside OpenSL ES converges in ~200–300 ms
/// with zero OpenSL ES callback loss and reports the true device/route HAL
/// latency.
#[cfg(target_os = "android")]
fn spawn_android_latency_probe(clock: AudioPlayoutClock, active: Arc<AtomicBool>, settle_ms: u64) {
    if crate::system::null_audio() {
        return;
    }
    if clock
        .inner
        .probe_running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    struct SilentProbe;
    impl oboe::AudioOutputCallback for SilentProbe {
        type FrameType = (f32, oboe::Mono);
        fn on_audio_ready(
            &mut self,
            _stream: &mut dyn oboe::AudioOutputStreamSafe,
            data: &mut [f32],
        ) -> oboe::DataCallbackResult {
            data.fill(0.0);
            oboe::DataCallbackResult::Continue
        }
        fn on_error_after_close(
            &mut self,
            _stream: &mut dyn oboe::AudioOutputStreamSafe,
            _error: oboe::Error,
        ) {
        }
    }
    let _ = std::thread::Builder::new()
        .name("android-audio-lat-probe".into())
        .spawn(move || {
            use oboe::{AudioStream as _, AudioStreamSafe as _};
            struct Guard(Arc<AudioPlayoutClockInner>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.probe_running.store(false, Ordering::Release);
                }
            }
            let _guard = Guard(clock.inner.clone());
            if settle_ms > 0 {
                std::thread::sleep(Duration::from_millis(settle_ms));
            }
            if !active.load(Ordering::Relaxed) {
                return;
            }
            let Ok(mut stream) = oboe::AudioStreamBuilder::default()
                .set_output()
                .set_f32()
                .set_mono()
                .set_audio_api(oboe::AudioApi::AAudio)
                .set_usage(oboe::Usage::VoiceCommunication)
                .set_content_type(oboe::ContentType::Speech)
                .set_sample_rate(48_000)
                .set_performance_mode(oboe::PerformanceMode::LowLatency)
                .set_callback(SilentProbe)
                .open_stream()
            else {
                return;
            };
            if stream.start().is_err() {
                let _ = stream.close();
                return;
            }
            // Wait ~280 ms for AAudioStream_getTimestamp to settle.
            let mut measured = None;
            for _ in 0..4 {
                std::thread::sleep(Duration::from_millis(80));
                if !active.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(ms) = stream.calculate_latency_millis()
                    && ms.is_finite()
                    && (1.0..=800.0).contains(&ms)
                {
                    measured = Some(ms);
                }
            }
            let _ = stream.stop();
            let _ = stream.close();
            if let Some(ms) = measured {
                let rounded = ms.round() as u32;
                clock.set_hw_output_delay_ms(rounded);
                tracing::info!(
                    hw_output_delay_ms = rounded,
                    "Measured Android voice-communication output latency for A/V sync"
                );
            }
        });
}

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
    /// Shared downstream audio playout delay clock for `VideoPlayback` A/V sync.
    playout_clock: AudioPlayoutClock,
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
        clock: &AudioPlayoutClock,
    ) {
        if !active.load(Ordering::Relaxed) {
            data.fill(T::from_sample(0.0));
            self.pending.clear();
            self.offset = 0;
            return;
        }
        for sample in data {
            if self.offset == self.pending.len() {
                drain_mix(&mut self.mix, mixer, active, volume, Some(clock));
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

/// Lock-free SPSC sample ring buffer in the output format, separate for each
/// remote track.
///
/// Single producer (`NativeAudioStream` task via `push_pcm`), single consumer
/// (realtime Oboe/CPAL audio callback via `pop_mix`), plus atomic mute/flush
/// control from any thread. Eliminates `Mutex::try_lock` misses on the
/// realtime callback (which previously skipped draining 20 ms bursts and caused
/// runaway audio lag) and trims excess backlog above `high_water` back down to
/// `trim_target` so clock skew or brief stalls recover in a single callback.
struct SampleQueue {
    buf: Box<[AtomicU32]>,
    capacity: usize,
    rate: usize,
    channels: usize,
    high_water: usize,
    trim_target: usize,
    /// Monotonic sample counter owned by consumer (`pop_mix`).
    head: AtomicUsize,
    /// Monotonic sample counter owned by producer (`push_pcm`).
    tail: AtomicUsize,
    /// When set, consumer skips ahead to at least this tail before popping
    /// (flushes pre-mute audio without racing with post-unmute pushes).
    discard_until: AtomicUsize,
    muted: AtomicBool,
}

impl SampleQueue {
    fn new(rate: usize, channels: usize, muted: bool) -> Self {
        let channels = channels.max(1);
        let capacity_frames = (rate / 2).max(1);
        let capacity = capacity_frames * channels;
        let (high_water_frames, trim_target_frames) = if rate >= 100 {
            (
                (rate * QUEUE_HIGH_WATER_MS / 1000)
                    .max(1)
                    .min(capacity_frames),
                (rate * QUEUE_TRIM_TARGET_MS / 1000)
                    .max(1)
                    .min(capacity_frames),
            )
        } else {
            (capacity_frames, capacity_frames)
        };
        let buf = (0..capacity)
            .map(|_| AtomicU32::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buf,
            capacity,
            rate: rate.max(1),
            channels,
            high_water: high_water_frames * channels,
            trim_target: trim_target_frames * channels,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            discard_until: AtomicUsize::new(0),
            muted: AtomicBool::new(muted),
        }
    }

    fn push_pcm(&self, pcm: &[i16]) {
        if self.muted.load(Ordering::Acquire) {
            return;
        }
        let head = self.head.load(Ordering::Acquire);
        let mut tail = self.tail.load(Ordering::Relaxed);
        // NativeAudioStream converts to our output rate/channel count. Write
        // whole interleaved frames so overflow never shifts channel alignment.
        for frame in pcm.chunks_exact(self.channels) {
            if tail.wrapping_sub(head) + self.channels > self.capacity {
                break;
            }
            for &s in frame {
                let sample = s as f32 / 32768.0;
                self.buf[tail % self.capacity].store(sample.to_bits(), Ordering::Relaxed);
                tail = tail.wrapping_add(1);
            }
        }
        self.tail.store(tail, Ordering::Release);
    }

    fn set_muted(&self, muted: bool) {
        let prev = self.muted.load(Ordering::Acquire);
        if prev == muted {
            return;
        }
        if muted {
            self.muted.store(true, Ordering::Release);
            let tail = self.tail.load(Ordering::Acquire);
            self.discard_until.store(tail, Ordering::Release);
        } else {
            // Flush anything pushed before/during the mute transition before
            // reopening pushes, so pre-mute speech can never replay on unmute.
            let tail = self.tail.load(Ordering::Acquire);
            self.discard_until.store(tail, Ordering::Release);
            self.muted.store(false, Ordering::Release);
        }
    }

    /// Mix up to `data.len()` samples into `data` (additive) and return
    /// remaining queued audio depth in milliseconds. Consumer thread only.
    fn pop_mix(&self, data: &mut [f32]) -> u32 {
        let mut head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if self.muted.load(Ordering::Acquire) {
            self.head.store(tail, Ordering::Release);
            return 0;
        }
        // Apply any pending mute-flush fence without touching post-unmute audio.
        let discard = self.discard_until.load(Ordering::Acquire);
        let available_all = tail.wrapping_sub(head);
        let discard_offset = discard.wrapping_sub(head);
        if discard_offset > 0 && discard_offset <= available_all {
            head = discard;
        }

        let mut available = tail.wrapping_sub(head);
        // Active excess-latency trim: if backlog grew beyond high_water (e.g.
        // clock skew or OS/route stall), drop oldest whole frames down to
        // trim_target so audio immediately re-syncs to video.
        if self.rate >= 100 && data.len() >= self.channels {
            let cb_frames = data.len() / self.channels;
            let ten_ms_frames = (self.rate / 100).max(1);
            let dyn_high = self
                .high_water
                .max(cb_frames.saturating_mul(3) * self.channels)
                .min(self.capacity);
            let dyn_target = self
                .trim_target
                .max(cb_frames.saturating_add(ten_ms_frames) * self.channels)
                .min(dyn_high);
            if available > dyn_high {
                let excess_frames = (available - dyn_target) / self.channels;
                head = head.wrapping_add(excess_frames * self.channels);
                available = tail.wrapping_sub(head);
            }
        }

        let take = available.min(data.len());
        for dst in data.iter_mut().take(take) {
            let bits = self.buf[head % self.capacity].load(Ordering::Relaxed);
            *dst += f32::from_bits(bits);
            head = head.wrapping_add(1);
        }
        self.head.store(head, Ordering::Release);

        let remaining = tail.wrapping_sub(head);
        let samples_per_sec = self.rate.saturating_mul(self.channels).max(1);
        ((remaining as u64 * 1000) / samples_per_sec as u64) as u32
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        let discard = self.discard_until.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let discard_off = discard.wrapping_sub(head);
        if discard_off > 0 && discard_off <= avail {
            tail.wrapping_sub(discard)
        } else {
            avail
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

struct ActiveAudioStream {
    participant: String,
    queue: Arc<SampleQueue>,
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
    ) -> (Arc<SampleQueue>, watch::Receiver<()>) {
        let queue = Arc::new(SampleQueue::new(
            rate,
            channels,
            self.muted_peers.contains(&participant),
        ));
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
            track.queue.set_muted(muted);
        }
    }
}

/// Sum the same output positions from every track. Starved tracks contribute
/// silence; they cannot consume another speaker's time. The realtime callback
/// never allocates, logs or waits for a lock: per-track queues are lock-free
/// SPSC rings so producer pushes never block or cause `try_lock` drops.
fn drain_mix(
    data: &mut [f32],
    mixer: &RwLock<TrackMixer>,
    is_active: &AtomicBool,
    volume: &AtomicU32,
    clock: Option<&AudioPlayoutClock>,
) {
    data.fill(0.0);
    if !is_active.load(Ordering::Relaxed) {
        return;
    }
    let Some(mixer) = mixer.try_read() else {
        return;
    };
    let mut max_queued_ms = 0u32;
    let mut any_unmuted = false;
    for track in mixer.tracks.values() {
        if track.queue.muted.load(Ordering::Acquire) {
            let _ = track.queue.pop_mix(&mut []);
            continue;
        }
        any_unmuted = true;
        let queued_ms = track.queue.pop_mix(data);
        if queued_ms > max_queued_ms {
            max_queued_ms = queued_ms;
        }
    }
    if let Some(clock) = clock {
        clock.update_queue_delay_ms(if any_unmuted { max_queued_ms } else { 0 });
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
    playout_clock: AudioPlayoutClock,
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
        drain_mix(
            data,
            &self.mixer,
            &self.is_active,
            &self.volume,
            Some(&self.playout_clock),
        );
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
            playout_clock: AudioPlayoutClock::new(),
            output_device: RwLock::new(None),
            #[cfg(not(target_os = "android"))]
            applied_device: RwLock::new(String::new()),
            stream_failed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Handle exposing live downstream audio playout latency to `VideoPlayback`.
    pub(crate) fn playout_clock(&self) -> AudioPlayoutClock {
        self.playout_clock.clone()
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
            .set_performance_mode(oboe::PerformanceMode::LowLatency)
            .set_sample_rate(requested_rate as i32)
            .set_sample_rate_conversion_quality(oboe::SampleRateConversionQuality::None)
            .set_callback(VoiceOutput {
                mixer: self.streams.clone(),
                is_active: self.is_active.clone(),
                volume: self.volume.clone(),
                rendered_evidence: self.rendered_evidence.clone(),
                playout_clock: self.playout_clock.clone(),
                failed: self.stream_failed.clone(),
            })
            .open_stream()
            .map_err(|e| {
                CallError::DeviceError(format!("Failed to open voice output stream: {:?}", e))
            })?;
        tracing::info!(requested_rate, actual_rate = stream.get_sample_rate(), channels = ?stream.get_channel_count(), perf = ?stream.get_performance_mode(), "Communication output negotiated (not audibility proof)");
        if stream.get_sample_rate() as u32 != requested_rate
            || stream.get_channel_count() != oboe::ChannelCount::Mono
        {
            return Err(CallError::DeviceError(
                "Communication output refused fixed mono format".into(),
            ));
        }
        *self.sample_rate.write() = requested_rate;
        *self.channels.write() = 1;
        // Seed initial Android hardware output latency immediately from the
        // negotiated OpenSL ES buffer, then refine via the live AAudio probe.
        let buf_ms = ((stream.get_buffer_size_in_frames().max(0) as u64 * 1000)
            / requested_rate.max(1) as u64) as u32;
        let initial_hw_ms = if stream.get_performance_mode() == oboe::PerformanceMode::LowLatency {
            buf_ms.saturating_add(20)
        } else {
            buf_ms.saturating_add(160)
        };
        if self.playout_clock.hw_output_delay_ms() == 0 {
            self.playout_clock.set_hw_output_delay_ms(initial_hw_ms);
        }
        stream.start().map_err(|e| {
            CallError::DeviceError(format!("Failed to start audio playback: {:?}", e))
        })?;
        tracing::info!(
            "Audio playback: voice-communication stream at {}Hz mono (initial_hw_ms={})",
            stream.get_sample_rate(),
            self.playout_clock.hw_output_delay_ms(),
        );
        *self.output_stream.write() = Some(stream);
        spawn_android_latency_probe(self.playout_clock.clone(), self.is_active.clone(), 0);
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
        let clock = self.playout_clock.clone();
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
                        output.render(data, &mixer, &active, &volume, &evidence, &clock);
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
        let (queue, mut stopped) = {
            let mut mixer = self.streams.write();
            let pair = mixer.replace(
                participant_id,
                track.sid().to_string(),
                target_sample_rate as usize,
                target_channels,
            );
            self.playout_clock.sync_active_peers(&mixer);
            pair
        };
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
        #[cfg(target_os = "android")]
        let route_clock = self.playout_clock.clone();
        #[cfg(target_os = "android")]
        let route_active = self.is_active.clone();

        tokio::spawn(async move {
            let mut first_nonzero = true;
            let mut first_frame = true;
            let mut last_output_probe = std::time::Instant::now();
            #[cfg(target_os = "android")]
            let mut observed_route_gen = ANDROID_ROUTE_GEN.load(Ordering::Acquire);
            let mut evidence_tick = tokio::time::interval(std::time::Duration::from_millis(100));
            evidence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    _ = evidence_tick.tick() => {
                        #[cfg(target_os = "android")]
                        {
                            let route_gen = ANDROID_ROUTE_GEN.load(Ordering::Acquire);
                            if route_gen != observed_route_gen {
                                observed_route_gen = route_gen;
                                spawn_android_latency_probe(
                                    route_clock.clone(),
                                    route_active.clone(),
                                    350,
                                );
                            }
                        }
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
                        if queue.muted.load(Ordering::Acquire) { continue; }
                        let nonzero = first_nonzero && frame.data.iter().any(|&s| s != 0);
                        queue.push_pcm(&frame.data);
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
        let mut mixer = self.streams.write();
        mixer.remove(participant_id, None);
        self.playout_clock.sync_active_peers(&mixer);
    }

    /// An unsubscribe for an old track must not remove its replacement.
    pub fn remove_track_if_sid(&self, participant_id: &str, sid: &str) {
        let mut mixer = self.streams.write();
        mixer.remove(participant_id, Some(sid));
        self.playout_clock.sync_active_peers(&mixer);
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
        let mut mixer = self.streams.write();
        mixer.set_muted(participant_id, muted);
        self.playout_clock.sync_active_peers(&mixer);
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
        self.playout_clock.clear_active_peers();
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
        let clock = AudioPlayoutClock::new();
        // 100 ms per device, without replacing receivers or mixer queues.
        for (rate, channels) in [(16000, 1), (44100, 2), (48000, 2)] {
            // Feed in <= 40 ms chunks so active excess-latency trimming does not
            // discard samples before the consumer starts draining.
            let mut output = DesktopOutput::new(48000, 2, rate, channels);
            let mut rendered = vec![0.0f32; rate as usize / 10 * channels as usize];
            // Deliberately split in the middle of an interleaved frame/block,
            // feeding 20 ms frames as playback drains (matching WebRTC cadence
            // without tripping the 80 ms stall-trim high-water mark).
            let mut fed_frames = 0usize;
            for chunk in rendered.chunks_mut(137) {
                while fed_frames < 4800 && audible.len() < 1920 * 2 {
                    let batch = (4800 - fed_frames).min(960);
                    audible.push_pcm(&vec![16384; batch * 2]);
                    muted.push_pcm(&vec![32767; batch * 2]);
                    fed_frames += batch;
                }
                output.render(chunk, &mixer, &active, &volume, &evidence, &clock);
            }
            assert!(
                rendered[rendered.len() / 2..]
                    .iter()
                    .all(|s| (*s - 0.25).abs() < 0.005)
            );
            assert!(audible.is_empty());
            assert!(muted.is_empty());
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
        queue.push_pcm(&[16384, -16384].repeat(480));
        let mut output = DesktopOutput::new(48000, 2, 16000, 1);
        let mut rendered = [0u16; 160];
        let clock = AudioPlayoutClock::new();
        output.render(
            &mut rendered,
            &mixer,
            &AtomicBool::new(true),
            &AtomicU32::new(1.0f32.to_bits()),
            &AtomicU8::new(0),
            &clock,
        );
        assert!(rendered.iter().all(|s| *s == 32768));
        assert!(queue.is_empty());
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
            None,
        );
        output
    }

    #[test]
    fn simultaneous_speakers_share_output_time_and_clip_after_volume() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _alice_stop) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        let (bob, _bob_stop) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        alice.push_pcm(&[16384, -16384, 24576, -24576]);
        bob.push_pcm(&[8192, 8192, 24576, -24576]);
        assert_eq!(render(&mixer, 4, 1.0), [0.75, -0.25, 1.0, -1.0]);
        assert_eq!(render(&mixer, 4, 1.0), [0.0; 4]);
        alice.push_pcm(&[24576]);
        bob.push_pcm(&[24576]);
        assert_eq!(render(&mixer, 1, 0.5), [0.75]);
    }

    #[test]
    fn starved_speaker_and_inactive_output_are_silent() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        let (_bob, _) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        alice.push_pcm(&[8192, 16384]);
        assert_eq!(render(&mixer, 4, 1.0), [0.25, 0.5, 0.0, 0.0]);
        alice.push_pcm(&[8192]);
        let mut output = [1.0; 2];
        drain_mix(
            &mut output,
            &mixer,
            &AtomicBool::new(false),
            &AtomicU32::new(1.0f32.to_bits()),
            None,
        );
        assert_eq!(output, [0.0; 2]);
    }

    #[test]
    fn mute_discards_backlog_and_input_but_other_speaker_keeps_playing() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        let (bob, _) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        alice.push_pcm(&[16384; 4]);
        mixer.write().set_muted("alice", true);
        alice.push_pcm(&[16384; 4]);
        bob.push_pcm(&[8192; 4]);
        assert_eq!(render(&mixer, 4, 1.0), [0.25; 4]);
        mixer.write().set_muted("alice", false);
        assert_eq!(render(&mixer, 4, 1.0), [0.0; 4]);
        alice.push_pcm(&[16384]);
        assert_eq!(render(&mixer, 1, 1.0), [0.5]);
    }

    #[test]
    fn mute_unmute_without_intervening_render_discards_only_pre_mute_audio() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        alice.push_pcm(&[16384; 4]);
        mixer.write().set_muted("alice", true);
        mixer.write().set_muted("alice", false);
        alice.push_pcm(&[8192; 2]);
        assert_eq!(render(&mixer, 4, 1.0), [0.25, 0.25, 0.0, 0.0]);
    }

    #[test]
    fn removal_replacement_and_late_unsubscribe_cannot_replay_old_speech() {
        let mixer = RwLock::new(TrackMixer::default());
        let (old, old_stop) = mixer
            .write()
            .replace("alice".into(), "new".into(), 48000, 1);
        old.push_pcm(&[16384; 4]);
        let (new, _new_stop) = mixer
            .write()
            .replace("alice".into(), "new".into(), 48000, 1);
        assert!(
            old_stop.has_changed().is_err(),
            "replacement drops cancellation sender"
        );
        old.push_pcm(&[16384; 4]); // Frame racing cancellation is detached.
        mixer.write().remove("alice", Some("old"));
        new.push_pcm(&[8192; 4]);
        assert_eq!(render(&mixer, 4, 1.0), [0.25; 4]);
        new.push_pcm(&[8192; 4]);
        mixer.write().remove("alice", Some("new"));
        assert_eq!(render(&mixer, 4, 1.0), [0.0; 4]);
        // Clear/stop detaches every participant, including frames arriving late.
        let (late, _) = mixer.write().replace("bob".into(), "b".into(), 48000, 1);
        mixer.write().tracks.clear();
        late.push_pcm(&[16384]);
        assert_eq!(render(&mixer, 1, 1.0), [0.0]);
    }

    #[test]
    fn replacement_retains_participant_mute_and_queues_are_independently_bounded() {
        let mut mixer = TrackMixer::default();
        mixer.set_muted("alice", true);
        let (alice, _) = mixer.replace("alice".into(), "a".into(), 8, 2);
        alice.push_pcm(&[16384; 20]);
        assert!(alice.is_empty());
        let (bob, _) = mixer.replace("bob".into(), "b".into(), 8, 2);
        bob.push_pcm(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        // Lock-free SPSC ring keeps whole frames up to capacity (8 samples).
        assert_eq!(bob.len(), 8);
        assert_eq!(
            render(&RwLock::new(mixer), 8, 1.0),
            [1, 2, 3, 4, 5, 6, 7, 8].map(|s| s as f32 / 32768.0)
        );
    }

    #[test]
    fn excess_backlog_after_stall_trims_back_to_target_keeping_fresh_audio() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 8000, 1);
        // Simulate 200 ms stall: 160 ms stale low-value audio + 40 ms fresh high-value audio.
        alice.push_pcm(&vec![1000; 1280]); // 160 ms stale
        alice.push_pcm(&vec![16384; 320]); // 40 ms fresh
        assert_eq!(alice.len(), 1600);
        // First 20 ms callback (160 samples) must trim backlog down to 40 ms (320 samples)
        // and immediately play the fresh audio instead of staying 160 ms behind.
        let out = render(&mixer, 160, 1.0);
        assert!(
            out.iter().all(|&s| (s - 0.5).abs() < 1e-4),
            "expected fresh trimmed audio (0.5), got {:?}",
            &out[..4]
        );
        // Remaining backlog is <= 20 ms (160 samples), never 180 ms.
        assert_eq!(alice.len(), 160);
    }

    #[test]
    fn playout_clock_computes_video_sync_delay_only_for_active_unmuted_peers() {
        let clock = AudioPlayoutClock::new();
        let mut mixer = TrackMixer::default();
        let (_q, _) = mixer.replace("alice".into(), "a".into(), 48000, 1);
        clock.sync_active_peers(&mixer);
        clock.set_hw_output_delay_ms(260);
        clock.update_queue_delay_ms(30);

        let expected = Duration::from_millis((260 + 30 - VIDEO_PIPELINE_OVERHEAD_MS) as u64);
        assert_eq!(clock.video_sync_delay_for_peer("alice"), expected);
        assert_eq!(clock.video_sync_delay_for_peer("bob"), Duration::ZERO);

        mixer.set_muted("alice", true);
        clock.sync_active_peers(&mixer);
        assert_eq!(clock.video_sync_delay_for_peer("alice"), Duration::ZERO);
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
        mic.push_pcm(&[16384, -16384]);
        screen.push_pcm(&[8192, 8192]);
        assert_eq!(render(&mixer, 2, 1.0), [0.75, -0.25]);
        mixer.write().set_muted("alice", true);
        mic.push_pcm(&[16384, -16384]);
        screen.push_pcm(&[8192, 8192]);
        assert_eq!(render(&mixer, 2, 1.0), [0.0; 2]);
        mixer.write().set_muted("alice", false);
        mixer.write().remove("alice", Some("mic"));
        mic.push_pcm(&[16384, -16384]);
        screen.push_pcm(&[8192, 8192]);
        assert_eq!(render(&mixer, 2, 1.0), [0.25; 2]);
        mixer.write().remove("alice", None);
        assert!(mixer.read().tracks.is_empty());
    }

    #[test]
    fn repeated_unmuted_update_does_not_discard_live_audio() {
        let mixer = RwLock::new(TrackMixer::default());
        let (queue, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        queue.push_pcm(&[8192]);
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
    fn callback_does_not_wait_for_registry_lock() {
        let mixer = RwLock::new(TrackMixer::default());
        let (alice, _) = mixer.write().replace("alice".into(), "a".into(), 48000, 1);
        alice.push_pcm(&[16384]);
        let held = mixer.write();
        assert_eq!(render(&mixer, 1, 1.0), [0.0]);
        drop(held);
        assert_eq!(render(&mixer, 1, 1.0), [0.5]);
    }
}
