use std::{env, net::IpAddr, path::PathBuf, time::Duration};

use thiserror::Error;

#[derive(Clone, Debug)]
pub struct Config {
    pub host: IpAddr,
    pub port: u16,
    pub api_key: String,
    pub whatsapp_database_path: PathBuf,
    pub inbound_webhook: Option<InboundWebhook>,
    pub personal: Option<PersonalSettings>,
    pub checkin: CheckinSettings,
    pub mcp: Option<McpSettings>,
    pub media: MediaSettings,
    pub transcribe: TranscribeSettings,
    pub br_ninth_digit_keep_ddds: crate::whatsapp::phone::KeepNinthDigitDdds,
    pub takeover: TakeoverSettings,
    /// How long messages stay in `message_history.db`. Default 24 hours.
    pub history_retention: Duration,
}

/// Human takeover: 1:1 chats pause the assistant while staff reply from the
/// phone or WhatsApp Web. The clinic owner stays exempt.
#[derive(Clone, Debug)]
pub struct TakeoverSettings {
    pub timeout: std::time::Duration,
    pub exempt_phones: std::collections::HashSet<String>,
}

/// Local whisper.cpp transcription of inbound voice notes. All fields optional
/// via env; defaults work with the baked Docker image paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscribeSettings {
    pub enabled: bool,
    pub model_path: PathBuf,
    pub whisper_bin: PathBuf,
    pub ffmpeg_bin: PathBuf,
    pub timeout: Duration,
    pub max_seconds: u64,
    pub threads: u32,
}

impl Default for TranscribeSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            model_path: PathBuf::from("/opt/whisper/ggml-base.bin"),
            whisper_bin: PathBuf::from("whisper-cli"),
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            timeout: Duration::from_secs(45),
            max_seconds: 120,
            threads: 2,
        }
    }
}

/// Where `POST /message/video` and `POST /message/image` may download from.
/// Empty hosts disable those routes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSettings {
    pub allowed_hosts: Vec<String>,
    pub max_bytes: usize,
}

/// Personal WhatsApp session. Absent unless `PERSONAL_WHATSAPP_DATABASE_PATH` is set.
#[derive(Clone, Debug)]
pub struct PersonalSettings {
    pub database_path: PathBuf,
    pub webhook: Option<InboundWebhook>,
    pub silence: Duration,
    pub silence_minutes: u64,
    pub history: Duration,
    pub assistant_ttl: Duration,
}

/// MCP for the personal assistant tools. Absent unless `MCP_TOKEN` is set.
#[derive(Clone, Debug)]
pub struct McpSettings {
    pub token: String,
    pub allowed_hosts: Vec<String>,
}

/// Check-in replies stay off the on-call webhook while a phone is armed.
/// Independent of the personal assistant session.
#[derive(Clone, Debug)]
pub struct CheckinSettings {
    pub webhook: Option<InboundWebhook>,
    pub ttl: Duration,
}

/// Global inbound webhook. When set, every received text message is POSTed here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundWebhook {
    pub url: String,
    pub bearer_token: String,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("HOST must be a valid IP address")]
    InvalidHost,
    #[error("PORT must be a valid u16")]
    InvalidPort,
    #[error("API_KEY must be set and non-empty")]
    MissingApiKey,
    #[error("INBOUND_WEBHOOK_URL must be http or https")]
    InvalidInboundWebhookUrl,
    #[error("INBOUND_WEBHOOK_TOKEN must be set when INBOUND_WEBHOOK_URL is set")]
    MissingInboundWebhookToken,
    #[error("PERSONAL_WEBHOOK_URL must be http or https")]
    InvalidPersonalWebhookUrl,
    #[error("PERSONAL_WEBHOOK_TOKEN must be set when PERSONAL_WEBHOOK_URL is set")]
    MissingPersonalWebhookToken,
    #[error("PERSONAL_SILENCE_MINUTES must be a positive integer")]
    InvalidPersonalSilence,
    #[error("PERSONAL_HISTORY_HOURS must be a positive integer")]
    InvalidPersonalHistory,
    #[error("PERSONAL_ASSISTANT_TTL_HOURS must be a positive integer")]
    InvalidPersonalTtl,
    #[error("MCP_ALLOWED_HOSTS must list at least one host")]
    InvalidMcpHosts,
    #[error("CHECKIN_WEBHOOK_URL must be http or https")]
    InvalidCheckinWebhookUrl,
    #[error("CHECKIN_WEBHOOK_SECRET must be set when CHECKIN_WEBHOOK_URL is set")]
    MissingCheckinWebhookSecret,
    #[error("CHECKIN_TTL_HOURS must be a positive integer")]
    InvalidCheckinTtl,
    #[error("MEDIA_MAX_MB must be a positive integer up to 64")]
    InvalidMediaMax,
    #[error("TRANSCRIBE_TIMEOUT_SECS must be a positive integer")]
    InvalidTranscribeTimeout,
    #[error("TRANSCRIBE_MAX_SECONDS must be a positive integer")]
    InvalidTranscribeMaxSeconds,
    #[error("WHISPER_THREADS must be a positive integer")]
    InvalidWhisperThreads,
    #[error("{0}")]
    InvalidBrNinthDigitKeepDdds(&'static str),
    #[error("HUMAN_TAKEOVER_TIMEOUT_MINUTES must be a positive integer")]
    InvalidTakeoverTimeout,
    #[error("HISTORY_RETENTION_HOURS must be a positive integer")]
    InvalidHistoryRetention,
    #[error("{0}")]
    InvalidTakeoverExemptPhones(&'static str),
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let host = env::var("HOST")
            .unwrap_or_else(|_| "0.0.0.0".to_owned())
            .parse()
            .map_err(|_| ConfigError::InvalidHost)?;
        let port = env::var("PORT")
            .unwrap_or_else(|_| "8080".to_owned())
            .parse()
            .map_err(|_| ConfigError::InvalidPort)?;
        let api_key = env::var("API_KEY").map_err(|_| ConfigError::MissingApiKey)?;
        if api_key.trim().is_empty() {
            return Err(ConfigError::MissingApiKey);
        }
        let inbound_webhook = inbound_webhook_from_parts(
            env::var("INBOUND_WEBHOOK_URL").ok(),
            env::var("INBOUND_WEBHOOK_TOKEN").ok(),
        )?;
        let personal = personal_from_env()?;
        let checkin = checkin_from_env()?;
        let mcp = mcp_from_env()?;
        let media = media_from_parts(
            env::var("MEDIA_ALLOWED_HOSTS").ok(),
            env::var("MEDIA_MAX_MB").ok(),
        )?;
        let transcribe = transcribe_from_env()?;
        let br_ninth_digit_keep_ddds = crate::whatsapp::phone::parse_keep_ninth_digit_ddds(
            env::var("BR_NINTH_DIGIT_KEEP_DDDS").ok().as_deref(),
        )
        .map_err(ConfigError::InvalidBrNinthDigitKeepDdds)?;
        let takeover = takeover_from_env()?;
        let history_retention =
            history_retention_from_parts(env::var("HISTORY_RETENTION_HOURS").ok())?;

        Ok(Self {
            host,
            port,
            api_key,
            whatsapp_database_path: env::var("WHATSAPP_DATABASE_PATH")
                .unwrap_or_else(|_| "./data/whatsapp.db".to_owned())
                .into(),
            inbound_webhook,
            personal,
            checkin,
            mcp,
            media,
            transcribe,
            br_ninth_digit_keep_ddds,
            takeover,
            history_retention,
        })
    }
}

/// Default window of `message_history.db` when `HISTORY_RETENTION_HOURS` is unset.
pub const DEFAULT_HISTORY_RETENTION_HOURS: u64 = 24;

/// Parses `HISTORY_RETENTION_HOURS`. Unset or empty keeps the 24-hour default.
pub fn history_retention_from_parts(value: Option<String>) -> Result<Duration, ConfigError> {
    let hours = match value.map(|value| value.trim().to_owned()) {
        None => DEFAULT_HISTORY_RETENTION_HOURS,
        Some(value) if value.is_empty() => DEFAULT_HISTORY_RETENTION_HOURS,
        Some(value) => value
            .parse::<u64>()
            .ok()
            .filter(|hours| *hours > 0)
            .ok_or(ConfigError::InvalidHistoryRetention)?,
    };
    let seconds = hours
        .checked_mul(60 * 60)
        .ok_or(ConfigError::InvalidHistoryRetention)?;
    let retention = Duration::from_secs(seconds);
    chrono::Duration::from_std(retention).map_err(|_| ConfigError::InvalidHistoryRetention)?;
    Ok(retention)
}

fn takeover_from_env() -> Result<TakeoverSettings, ConfigError> {
    let timeout_minutes = required_positive(
        "HUMAN_TAKEOVER_TIMEOUT_MINUTES",
        30,
        ConfigError::InvalidTakeoverTimeout,
    )?;
    let exempt_phones = crate::takeover::parse_exempt_phones(
        env::var("HUMAN_TAKEOVER_EXEMPT_PHONES").ok().as_deref(),
    )
    .map_err(ConfigError::InvalidTakeoverExemptPhones)?;
    Ok(TakeoverSettings {
        timeout: Duration::from_secs(
            timeout_minutes
                .checked_mul(60)
                .ok_or(ConfigError::InvalidTakeoverTimeout)?,
        ),
        exempt_phones,
    })
}

pub fn transcribe_from_parts(
    enabled: Option<String>,
    model_path: Option<String>,
    whisper_bin: Option<String>,
    ffmpeg_bin: Option<String>,
    timeout_secs: Option<String>,
    max_seconds: Option<String>,
    threads: Option<String>,
) -> Result<TranscribeSettings, ConfigError> {
    let defaults = TranscribeSettings::default();
    let enabled = match enabled.map(|value| value.trim().to_owned()) {
        None => defaults.enabled,
        Some(value) if value.is_empty() => defaults.enabled,
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
    };
    let model_path = match model_path.map(|value| value.trim().to_owned()) {
        None => defaults.model_path,
        Some(value) if value.is_empty() => defaults.model_path,
        Some(value) => PathBuf::from(value),
    };
    let whisper_bin = match whisper_bin.map(|value| value.trim().to_owned()) {
        None => defaults.whisper_bin,
        Some(value) if value.is_empty() => defaults.whisper_bin,
        Some(value) => PathBuf::from(value),
    };
    let ffmpeg_bin = match ffmpeg_bin.map(|value| value.trim().to_owned()) {
        None => defaults.ffmpeg_bin,
        Some(value) if value.is_empty() => defaults.ffmpeg_bin,
        Some(value) => PathBuf::from(value),
    };
    let timeout_secs = match timeout_secs.map(|value| value.trim().to_owned()) {
        None => defaults.timeout.as_secs(),
        Some(value) if value.is_empty() => defaults.timeout.as_secs(),
        Some(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or(ConfigError::InvalidTranscribeTimeout)?,
    };
    let max_seconds = match max_seconds.map(|value| value.trim().to_owned()) {
        None => defaults.max_seconds,
        Some(value) if value.is_empty() => defaults.max_seconds,
        Some(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or(ConfigError::InvalidTranscribeMaxSeconds)?,
    };
    let threads = match threads.map(|value| value.trim().to_owned()) {
        None => defaults.threads,
        Some(value) if value.is_empty() => defaults.threads,
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or(ConfigError::InvalidWhisperThreads)?,
    };
    Ok(TranscribeSettings {
        enabled,
        model_path,
        whisper_bin,
        ffmpeg_bin,
        timeout: Duration::from_secs(timeout_secs),
        max_seconds,
        threads,
    })
}

fn transcribe_from_env() -> Result<TranscribeSettings, ConfigError> {
    transcribe_from_parts(
        env::var("TRANSCRIBE_ENABLED").ok(),
        env::var("WHISPER_MODEL_PATH").ok(),
        env::var("WHISPER_BIN").ok(),
        env::var("FFMPEG_BIN").ok(),
        env::var("TRANSCRIBE_TIMEOUT_SECS").ok(),
        env::var("TRANSCRIBE_MAX_SECONDS").ok(),
        env::var("WHISPER_THREADS").ok(),
    )
}

pub fn media_from_parts(
    hosts: Option<String>,
    max_mb: Option<String>,
) -> Result<MediaSettings, ConfigError> {
    let allowed_hosts = hosts
        .unwrap_or_default()
        .split(',')
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty())
        .collect();
    let max_mb = match max_mb.map(|value| value.trim().to_owned()) {
        None => 16,
        Some(value) if value.is_empty() => 16,
        Some(value) => value
            .parse::<usize>()
            .ok()
            .filter(|value| (1..=64).contains(value))
            .ok_or(ConfigError::InvalidMediaMax)?,
    };
    Ok(MediaSettings {
        allowed_hosts,
        max_bytes: max_mb * 1024 * 1024,
    })
}

fn personal_from_env() -> Result<Option<PersonalSettings>, ConfigError> {
    let Some(database_path) = optional_path("PERSONAL_WHATSAPP_DATABASE_PATH") else {
        return Ok(None);
    };
    let silence_minutes = required_positive(
        "PERSONAL_SILENCE_MINUTES",
        15,
        ConfigError::InvalidPersonalSilence,
    )?;
    let history_hours = required_positive(
        "PERSONAL_HISTORY_HOURS",
        24,
        ConfigError::InvalidPersonalHistory,
    )?;
    let ttl_hours = required_positive(
        "PERSONAL_ASSISTANT_TTL_HOURS",
        24,
        ConfigError::InvalidPersonalTtl,
    )?;
    let webhook = match inbound_webhook_from_parts(
        env::var("PERSONAL_WEBHOOK_URL").ok(),
        env::var("PERSONAL_WEBHOOK_TOKEN").ok(),
    ) {
        Ok(webhook) => webhook,
        Err(ConfigError::InvalidInboundWebhookUrl) => {
            return Err(ConfigError::InvalidPersonalWebhookUrl);
        }
        Err(ConfigError::MissingInboundWebhookToken) => {
            return Err(ConfigError::MissingPersonalWebhookToken);
        }
        Err(error) => return Err(error),
    };
    Ok(Some(PersonalSettings {
        database_path,
        webhook,
        silence: Duration::from_secs(
            silence_minutes
                .checked_mul(60)
                .ok_or(ConfigError::InvalidPersonalSilence)?,
        ),
        silence_minutes,
        history: Duration::from_secs(
            history_hours
                .checked_mul(60 * 60)
                .ok_or(ConfigError::InvalidPersonalHistory)?,
        ),
        assistant_ttl: Duration::from_secs(
            ttl_hours
                .checked_mul(60 * 60)
                .ok_or(ConfigError::InvalidPersonalTtl)?,
        ),
    }))
}

fn checkin_from_env() -> Result<CheckinSettings, ConfigError> {
    let ttl_hours = required_positive("CHECKIN_TTL_HOURS", 24, ConfigError::InvalidCheckinTtl)?;
    let webhook = match inbound_webhook_from_parts(
        env::var("CHECKIN_WEBHOOK_URL").ok(),
        env::var("CHECKIN_WEBHOOK_SECRET").ok(),
    ) {
        Ok(webhook) => webhook,
        Err(ConfigError::InvalidInboundWebhookUrl) => {
            return Err(ConfigError::InvalidCheckinWebhookUrl);
        }
        Err(ConfigError::MissingInboundWebhookToken) => {
            return Err(ConfigError::MissingCheckinWebhookSecret);
        }
        Err(error) => return Err(error),
    };
    Ok(CheckinSettings {
        webhook,
        ttl: Duration::from_secs(
            ttl_hours
                .checked_mul(60 * 60)
                .ok_or(ConfigError::InvalidCheckinTtl)?,
        ),
    })
}

fn mcp_from_env() -> Result<Option<McpSettings>, ConfigError> {
    let Some(token) = optional_string("MCP_TOKEN") else {
        return Ok(None);
    };
    let hosts =
        env::var("MCP_ALLOWED_HOSTS").unwrap_or_else(|_| "localhost,127.0.0.1,[::1]".to_owned());
    let allowed_hosts: Vec<String> = hosts
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
        .collect();
    if allowed_hosts.is_empty() {
        return Err(ConfigError::InvalidMcpHosts);
    }
    Ok(Some(McpSettings {
        token,
        allowed_hosts,
    }))
}

fn optional_path(name: &str) -> Option<PathBuf> {
    optional_string(name).map(PathBuf::from)
}

fn optional_string(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn positive_u64(name: &str, default: u64) -> Result<u64, ()> {
    match optional_string(name) {
        None => Ok(default),
        Some(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or(()),
    }
}

fn required_positive(name: &str, default: u64, invalid: ConfigError) -> Result<u64, ConfigError> {
    positive_u64(name, default).map_err(|_| invalid)
}

pub fn inbound_webhook_from_parts(
    url: Option<String>,
    token: Option<String>,
) -> Result<Option<InboundWebhook>, ConfigError> {
    let url = url
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let Some(url) = url else {
        return Ok(None);
    };
    let parsed = reqwest::Url::parse(&url).map_err(|_| ConfigError::InvalidInboundWebhookUrl)?;
    if (parsed.scheme() != "http" && parsed.scheme() != "https") || parsed.host_str().is_none() {
        return Err(ConfigError::InvalidInboundWebhookUrl);
    }
    let token = token
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or(ConfigError::MissingInboundWebhookToken)?;
    Ok(Some(InboundWebhook {
        url,
        bearer_token: token,
    }))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        TranscribeSettings, history_retention_from_parts, inbound_webhook_from_parts,
        media_from_parts, transcribe_from_parts,
    };

    #[test]
    fn transcribe_defaults_when_vars_are_unset() {
        let settings = transcribe_from_parts(None, None, None, None, None, None, None).unwrap();
        assert_eq!(settings, TranscribeSettings::default());
        assert!(settings.enabled);
        assert_eq!(
            settings.model_path.as_os_str(),
            "/opt/whisper/ggml-base.bin"
        );
        assert_eq!(settings.timeout, Duration::from_secs(45));
        assert_eq!(settings.max_seconds, 120);
        assert_eq!(settings.threads, 2);
    }

    #[test]
    fn transcribe_parses_optional_overrides() {
        let settings = transcribe_from_parts(
            Some("false".to_owned()),
            Some("/models/ggml-small.bin".to_owned()),
            Some("/usr/local/bin/whisper-cli".to_owned()),
            Some("/usr/bin/ffmpeg".to_owned()),
            Some("30".to_owned()),
            Some("60".to_owned()),
            Some("4".to_owned()),
        )
        .unwrap();
        assert!(!settings.enabled);
        assert_eq!(settings.model_path.as_os_str(), "/models/ggml-small.bin");
        assert_eq!(settings.timeout, Duration::from_secs(30));
        assert_eq!(settings.max_seconds, 60);
        assert_eq!(settings.threads, 4);
        assert!(
            transcribe_from_parts(None, None, None, None, Some("0".to_owned()), None, None)
                .is_err()
        );
    }

    #[test]
    fn media_hosts_are_optional_and_normalized() {
        let media = media_from_parts(None, None).unwrap();
        assert!(media.allowed_hosts.is_empty());
        assert_eq!(media.max_bytes, 16 * 1024 * 1024);

        let media = media_from_parts(
            Some(" HA.example.com , ,cdn.example ".to_owned()),
            Some("8".to_owned()),
        )
        .unwrap();
        assert_eq!(media.allowed_hosts, vec!["ha.example.com", "cdn.example"]);
        assert_eq!(media.max_bytes, 8 * 1024 * 1024);

        assert!(media_from_parts(None, Some("0".to_owned())).is_err());
        assert!(media_from_parts(None, Some("65".to_owned())).is_err());
        assert!(media_from_parts(None, Some("dez".to_owned())).is_err());
    }

    #[test]
    fn history_retention_defaults_to_twenty_four_hours() {
        assert_eq!(
            history_retention_from_parts(None).unwrap(),
            Duration::from_secs(24 * 60 * 60)
        );
        assert_eq!(
            history_retention_from_parts(Some(String::new())).unwrap(),
            Duration::from_secs(24 * 60 * 60)
        );
        assert_eq!(
            history_retention_from_parts(Some("  ".to_owned())).unwrap(),
            Duration::from_secs(24 * 60 * 60)
        );
    }

    #[test]
    fn history_retention_accepts_a_custom_hour_count() {
        assert_eq!(
            history_retention_from_parts(Some("72".to_owned())).unwrap(),
            Duration::from_secs(72 * 60 * 60)
        );
        assert_eq!(
            history_retention_from_parts(Some(" 720 ".to_owned())).unwrap(),
            Duration::from_secs(720 * 60 * 60)
        );
    }

    #[test]
    fn history_retention_rejects_invalid_values() {
        assert!(history_retention_from_parts(Some("0".to_owned())).is_err());
        assert!(history_retention_from_parts(Some("-1".to_owned())).is_err());
        assert!(history_retention_from_parts(Some("24h".to_owned())).is_err());
        assert!(history_retention_from_parts(Some("trinta".to_owned())).is_err());
        let error = history_retention_from_parts(Some("0".to_owned())).unwrap_err();
        assert_eq!(
            error.to_string(),
            "HISTORY_RETENTION_HOURS must be a positive integer"
        );
    }

    #[test]
    fn inbound_webhook_is_optional() {
        assert!(inbound_webhook_from_parts(None, None).unwrap().is_none());
        assert!(
            inbound_webhook_from_parts(Some("  ".to_owned()), None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn inbound_webhook_requires_an_http_url_and_token() {
        let webhook = inbound_webhook_from_parts(
            Some(" https://plantao.example/hooks/whatsapp ".to_owned()),
            Some(" segredo ".to_owned()),
        )
        .unwrap()
        .expect("configured");
        assert_eq!(webhook.url, "https://plantao.example/hooks/whatsapp");
        assert_eq!(webhook.bearer_token, "segredo");

        assert!(
            inbound_webhook_from_parts(Some("https://plantao.example/hook".to_owned()), None)
                .is_err()
        );
        assert!(
            inbound_webhook_from_parts(
                Some("ftp://plantao.example/hook".to_owned()),
                Some("t".to_owned())
            )
            .is_err()
        );
    }
}
