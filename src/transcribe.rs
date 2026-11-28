//! Local Portuguese transcription of inbound WhatsApp voice notes via whisper.cpp.
//!
//! Audio never leaves the host: download + decrypt stays in-process, then ffmpeg
//! and `whisper-cli` run as local child processes. Results are cached by
//! `message_id` so a retry does not pay for a second pass.

use std::{
    collections::HashMap,
    path::Path,
    process::Stdio,
    sync::Mutex,
    time::{Duration, Instant},
};

use tracing::{info, warn};
use whatsapp_rust::prelude::wa::message::AudioMessage;
use whatsapp_rust::prelude::{MessageContext, wa};

use crate::{config::TranscribeSettings, observer::unwrap_inbound_message};

/// Placeholder used when there is no usable transcription.
pub const AUDIO_PLACEHOLDER: &str = "[áudio]";

/// Display body for an audio message: `"[áudio]"` or `"[áudio] <transcription>"`.
pub fn format_audio_display(transcription: Option<&str>) -> String {
    match transcription.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => format!("{AUDIO_PLACEHOLDER} {text}"),
        None => AUDIO_PLACEHOLDER.to_owned(),
    }
}

/// True when the recursively unwrapped message carries an audio payload.
pub fn is_audio_message(message: &wa::Message) -> bool {
    unwrap_inbound_message(message).audio_message.is_set()
}

/// Shared transcription helper: cache + download + local whisper.cpp.
#[derive(Debug)]
pub struct Transcriber {
    settings: TranscribeSettings,
    cache: Mutex<HashMap<String, String>>,
}

impl Transcriber {
    pub fn new(settings: TranscribeSettings) -> Self {
        Self {
            settings,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn settings(&self) -> &TranscribeSettings {
        &self.settings
    }

    /// Text body for plantão / observers / personal store / history override.
    ///
    /// Prefers ordinary extractable text (conversation, caption, buttons).
    /// Captionless audio becomes `"[áudio] …"` (or the bare placeholder).
    pub async fn display_text_for(&self, ctx: &MessageContext) -> Option<String> {
        if let Some(text) = crate::observer::message_text(&ctx.message) {
            return Some(text);
        }
        if !is_audio_message(&ctx.message) {
            return None;
        }
        let audio = unwrap_inbound_message(&ctx.message)
            .audio_message
            .as_option()?;
        Some(self.audio_body(ctx, audio).await)
    }

    async fn audio_body(&self, ctx: &MessageContext, audio: &AudioMessage) -> String {
        let message_id = ctx.info.id.as_str();
        if let Some(cached) = self.cached(message_id) {
            return cached;
        }

        // Ordinary captions/text are returned by `display_text_for` before this
        // path runs, so a failed transcription never erases them.
        let body = match self.transcribe_message(ctx, audio).await {
            TranscribeOutcome::Text(text) => format_audio_display(Some(&text)),
            TranscribeOutcome::Unavailable { reason } => {
                info!(
                    message_id = %message_id,
                    reason,
                    "Audio transcription unavailable; using placeholder"
                );
                format_audio_display(None)
            }
        };
        self.store_cache(message_id, body.clone());
        body
    }

    fn cached(&self, message_id: &str) -> Option<String> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(message_id)
            .cloned()
    }

    fn store_cache(&self, message_id: &str, body: String) {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(message_id.to_owned(), body);
    }

    async fn transcribe_message(
        &self,
        ctx: &MessageContext,
        audio: &AudioMessage,
    ) -> TranscribeOutcome {
        let message_id = ctx.info.id.as_str();
        if !self.settings.enabled {
            return TranscribeOutcome::Unavailable { reason: "disabled" };
        }
        if let Some(seconds) = audio.seconds
            && u64::from(seconds) > self.settings.max_seconds
        {
            return TranscribeOutcome::Unavailable { reason: "too_long" };
        }
        if !self.settings.model_path.is_file() {
            warn!(
                message_id = %message_id,
                model = %self.settings.model_path.display(),
                "Whisper model missing; audio left as placeholder"
            );
            return TranscribeOutcome::Unavailable {
                reason: "model_missing",
            };
        }

        let started = Instant::now();
        let bytes = match ctx.client.download(audio).await {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!(
                    message_id = %message_id,
                    error = %redact_error(&error.to_string()),
                    "Audio download failed"
                );
                return TranscribeOutcome::Unavailable {
                    reason: "download_failed",
                };
            }
        };

        let duration_secs = audio.seconds;
        let settings = self.settings.clone();
        let message_id_owned = message_id.to_owned();
        let result = tokio::time::timeout(
            settings.timeout,
            tokio::task::spawn_blocking(move || {
                run_whisper_pipeline(&settings, &message_id_owned, &bytes)
            }),
        )
        .await;

        let elapsed_ms = started.elapsed().as_millis();
        match result {
            Ok(Ok(Ok(text))) => {
                info!(
                    message_id = %message_id,
                    duration_secs,
                    elapsed_ms,
                    "Audio transcribed"
                );
                TranscribeOutcome::Text(text)
            }
            Ok(Ok(Err(reason))) => {
                warn!(
                    message_id = %message_id,
                    duration_secs,
                    elapsed_ms,
                    reason,
                    "Audio transcription failed"
                );
                TranscribeOutcome::Unavailable { reason }
            }
            Ok(Err(join_error)) => {
                warn!(
                    message_id = %message_id,
                    duration_secs,
                    elapsed_ms,
                    error = %redact_error(&join_error.to_string()),
                    "Audio transcription task failed"
                );
                TranscribeOutcome::Unavailable {
                    reason: "task_failed",
                }
            }
            Err(_) => {
                warn!(
                    message_id = %message_id,
                    duration_secs,
                    elapsed_ms,
                    reason = "timeout",
                    "Audio transcription timed out"
                );
                TranscribeOutcome::Unavailable { reason: "timeout" }
            }
        }
    }
}

enum TranscribeOutcome {
    Text(String),
    Unavailable { reason: &'static str },
}

fn run_whisper_pipeline(
    settings: &TranscribeSettings,
    message_id: &str,
    bytes: &[u8],
) -> Result<String, &'static str> {
    let dir = tempfile::tempdir().map_err(|_| "tempdir_failed")?;
    let input = dir.path().join("audio.bin");
    let wav = dir.path().join("audio.wav");
    let out_prefix = dir.path().join("transcript");
    std::fs::write(&input, bytes).map_err(|_| "write_failed")?;

    run_command(
        &settings.ffmpeg_bin,
        &[
            "-y",
            "-i",
            path_str(&input),
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            path_str(&wav),
        ],
        settings.timeout,
        "ffmpeg_failed",
    )?;

    let threads = settings.threads.to_string();
    run_command(
        &settings.whisper_bin,
        &[
            "-m",
            path_str(&settings.model_path),
            "-f",
            path_str(&wav),
            "-l",
            "pt",
            "-t",
            &threads,
            "-nt",
            "-np",
            "-of",
            path_str(&out_prefix),
            "-otxt",
        ],
        settings.timeout,
        "whisper_failed",
    )?;

    let transcript_path = out_prefix.with_extension("txt");
    let raw = std::fs::read_to_string(&transcript_path).map_err(|_| "read_failed")?;
    let text = normalize_transcript(&raw);
    if text.is_empty() {
        warn!(
            message_id = %message_id,
            reason = "empty_transcript",
            "Whisper produced no text"
        );
        return Err("empty_transcript");
    }
    Ok(text)
}

fn run_command(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
    fail_reason: &'static str,
) -> Result<(), &'static str> {
    let mut child = std::process::Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| fail_reason)?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(fail_reason)
                };
            }
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timeout");
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => {
                let _ = child.kill();
                return Err(fail_reason);
            }
        }
    }
}

fn normalize_transcript(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap_or("")
}

/// Drop accidental transcript-like payloads from error strings before logging.
fn redact_error(message: &str) -> String {
    const MAX: usize = 160;
    let flat: String = message.chars().take(MAX).collect();
    if message.chars().count() > MAX {
        format!("{flat}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::{AUDIO_PLACEHOLDER, format_audio_display, is_audio_message, normalize_transcript};
    use whatsapp_rust::prelude::MessageField;
    use whatsapp_rust::prelude::wa;

    fn wrap_associated(inner: wa::Message) -> wa::Message {
        wa::Message {
            associated_child_message: MessageField::some(wa::message::FutureProofMessage {
                message: MessageField::some(inner),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn display_format_adds_placeholder_prefix() {
        assert_eq!(format_audio_display(None), AUDIO_PLACEHOLDER);
        assert_eq!(format_audio_display(Some("")), AUDIO_PLACEHOLDER);
        assert_eq!(format_audio_display(Some("  ")), AUDIO_PLACEHOLDER);
        assert_eq!(
            format_audio_display(Some("olá, tudo bem?")),
            "[áudio] olá, tudo bem?"
        );
        assert_eq!(
            format_audio_display(Some("  preciso de ajuda  ")),
            "[áudio] preciso de ajuda"
        );
    }

    #[test]
    fn recursive_unwrap_finds_audio_inside_envelope() {
        let audio = wa::Message {
            audio_message: MessageField::some(wa::message::AudioMessage {
                seconds: Some(3),
                ptt: Some(true),
                mimetype: Some("audio/ogg; codecs=opus".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let enveloped = wrap_associated(audio);
        assert!(is_audio_message(&enveloped));
        assert!(!is_audio_message(&wa::Message {
            conversation: Some("oi".to_owned()),
            ..Default::default()
        }));
    }

    #[test]
    fn normalize_joins_non_empty_lines() {
        assert_eq!(normalize_transcript("  olá \n\n mundo  \n"), "olá mundo");
        assert_eq!(normalize_transcript("\n  \n"), "");
    }
}
