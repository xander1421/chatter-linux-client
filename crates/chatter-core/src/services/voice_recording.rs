//! Conversation-bound microphone recording. The non-Send CPAL stream stays on
//! one worker thread; dropping the handle cancels and discards the recording.
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use crate::media::AudioRecorder;
use crate::state::{ActiveConversation, ChatState};

pub const MAX_RECORDING_SECONDS: u64 = 300;

/// The `Finished` error when no input device could be opened.
pub const NO_MICROPHONE: &str = "No microphone found. Connect one to record a voice message.";

pub enum RecordingEvent {
    Started,
    Elapsed(u64),
    Level(u8),
    Ready,
    Finished(Result<RecordedVoiceNote, String>),
    Cancelled,
}

enum Command {
    Finish,
    Cancel,
}

pub struct RecordingSession {
    commands: Sender<Command>,
}

pub struct RecordedVoiceNote {
    pub(crate) file: tempfile::NamedTempFile,
    pub(crate) conversation: ActiveConversation,
    pub(crate) waveform: Vec<u8>,
    pub(crate) duration_ms: u64,
}

impl RecordedVoiceNote {
    pub fn conversation(&self) -> ActiveConversation {
        self.conversation
    }
}

impl RecordingSession {
    pub fn start(
        chat: ChatState,
        conversation: ActiveConversation,
        cache: std::path::PathBuf,
    ) -> (Self, tokio::sync::mpsc::UnboundedReceiver<RecordingEvent>) {
        let (commands, receiver) = mpsc::channel();
        let (events, output) = tokio::sync::mpsc::unbounded_channel();
        std::thread::spawn(move || {
            if !chat.is_app_visible() || !recording_context_is_current(&chat, conversation) {
                let _ = events.send(RecordingEvent::Cancelled);
                return;
            }
            let result = record(receiver, &events, &chat, conversation, &cache);
            match result {
                Ok(Some(note)) => {
                    let _ = events.send(RecordingEvent::Finished(Ok(note)));
                }
                Ok(None) => {
                    let _ = events.send(RecordingEvent::Cancelled);
                }
                Err(error) => {
                    let _ = events.send(RecordingEvent::Finished(Err(error)));
                }
            }
        });
        (Self { commands }, output)
    }

    pub fn finish(&self) {
        let _ = self.commands.send(Command::Finish);
    }
}

impl Drop for RecordingSession {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Cancel);
    }
}

pub fn recording_context_is_current(chat: &ChatState, conversation: ActiveConversation) -> bool {
    conversation != ActiveConversation::None && chat.active_conversation() == conversation
}

fn record(
    commands: Receiver<Command>,
    events: &tokio::sync::mpsc::UnboundedSender<RecordingEvent>,
    chat: &ChatState,
    conversation: ActiveConversation,
    cache: &std::path::Path,
) -> Result<Option<RecordedVoiceNote>, String> {
    // No usable input device (none, unplugged, or ALSA refusing it) is not
    // something "try again" fixes: say what is missing.
    let mut recorder = AudioRecorder::new().map_err(|e| {
        tracing::warn!(error = %e, "No microphone available for voice recording");
        if let crate::error::MediaError::RecordingError(ref message) = e {
            if message == crate::media::audio_recorder::MICROPHONE_PERMISSION_DENIED {
                return message.clone();
            }
        }
        NO_MICROPHONE.to_string()
    })?;
    recorder.start().map_err(|e| e.to_string())?;
    let _ = events.send(RecordingEvent::Started);
    let mut stopped = false;
    let mut elapsed = 0;
    loop {
        if !recording_context_is_current(chat, conversation) || events.is_closed() {
            recorder.cancel();
            return Ok(None);
        }
        match commands.recv_timeout(Duration::from_millis(40)) {
            Ok(Command::Cancel) | Err(RecvTimeoutError::Disconnected) => {
                recorder.cancel();
                return Ok(None);
            }
            Ok(Command::Finish) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if !stopped {
            let _ = events.send(RecordingEvent::Level(recorder.take_live_level()));
            let seconds = recorder.duration().unwrap_or_default().as_secs();
            if seconds != elapsed {
                elapsed = seconds;
                let _ = events.send(RecordingEvent::Elapsed(seconds));
            }
            if seconds >= MAX_RECORDING_SECONDS {
                recorder.stop().map_err(|e| e.to_string())?;
                stopped = true;
                let _ = events.send(RecordingEvent::Ready);
            }
        }
    }
    let prepare_start = std::time::Instant::now();
    if !stopped {
        recorder.stop().map_err(|e| e.to_string())?;
    }
    let file = tempfile::Builder::new()
        .prefix("voice-")
        .suffix(if cfg!(target_os = "android") {
            ".m4a"
        } else {
            ".wav"
        })
        .tempfile_in(cache)
        .map_err(|e| e.to_string())?;
    let encode_start = std::time::Instant::now();
    let duration_ms = recorder.sample_count() as u64 * 1000
        / (recorder.sample_rate() as u64 * recorder.channels() as u64);
    if duration_ms < 300 {
        return Err("Recording is too short".into());
    }
    #[cfg(target_os = "android")]
    let samples = recorder.take_pcm_i16();
    #[cfg(target_os = "android")]
    super::android_aac::encode(
        file.path(),
        &samples,
        recorder.sample_rate(),
        recorder.channels(),
    )?;
    #[cfg(not(target_os = "android"))]
    recorder.save(file.path()).map_err(|e| e.to_string())?;
    tracing::info!(
        elapsed_ms = encode_start.elapsed().as_millis(),
        "voice recording: encoded"
    );
    let waveform_start = std::time::Instant::now();
    #[cfg(target_os = "android")]
    let waveform = waveform(
        &samples,
        recorder.sample_rate() as usize * recorder.channels() as usize,
    );
    #[cfg(not(target_os = "android"))]
    let waveform = recorder.waveform_i16();
    tracing::info!(
        elapsed_ms = waveform_start.elapsed().as_millis(),
        "voice recording: waveform ready"
    );
    tracing::info!(
        elapsed_ms = prepare_start.elapsed().as_millis(),
        "voice recording: preparation complete"
    );
    Ok(Some(RecordedVoiceNote {
        file,
        conversation,
        waveform,
        duration_ms,
    }))
}

#[cfg(any(target_os = "android", test))]
fn waveform(samples: &[i16], samples_per_second: usize) -> Vec<u8> {
    crate::media::waveform::waveform_from_pcm(samples, samples_per_second)
}

#[cfg(test)]
mod tests {
    #[test]
    fn focus_loss_preserves_capture_but_changing_conversation_cancels_it() {
        use super::*;
        let chat = ChatState::new();
        let conversation = ActiveConversation::Channel(crate::domain::ChannelId::new());
        assert!(!recording_context_is_current(
            &chat,
            ActiveConversation::None
        ));
        chat.set_active_conversation(conversation);
        assert!(recording_context_is_current(&chat, conversation));
        chat.set_app_visible(false);
        assert!(recording_context_is_current(&chat, conversation));
        chat.set_app_visible(true);
        chat.set_active_conversation(ActiveConversation::None);
        assert!(!recording_context_is_current(&chat, conversation));
    }

    #[tokio::test]
    async fn a_new_capture_cannot_start_while_hidden() {
        use super::*;
        let chat = ChatState::new();
        let conversation = ActiveConversation::Channel(crate::domain::ChannelId::new());
        chat.set_active_conversation(conversation);
        chat.set_app_visible(false);
        let cache = tempfile::tempdir().unwrap();
        let (_session, mut events) =
            RecordingSession::start(chat, conversation, cache.path().into());
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap();
        assert!(matches!(event, Some(RecordingEvent::Cancelled)));
        assert_eq!(std::fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn near_silent_recordings_stay_at_floor() {
        let samples: Vec<i16> = (0..32).map(|i| i * 2).collect();
        assert_eq!(super::waveform(&samples, 8000), vec![13; 32]);
    }

    #[test]
    fn waveform_handles_silence_short_input_and_negative_full_scale() {
        assert_eq!(super::waveform(&[], 8000), vec![13; 32]);
        assert_eq!(super::waveform(&[0; 64], 8000), vec![13; 32]);
        assert_eq!(super::waveform(&[i16::MIN; 64], 8000), vec![255; 32]);
        assert_eq!(super::waveform(&[i16::MIN], 8000)[0], 255);
    }
}
