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
    pub mcp: Option<McpSettings>,
    pub media: MediaSettings,
}

/// Where `POST /message/video` and `POST /message/image` may download from.
/// Empty hosts disable those routes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSettings {
    pub allowed_hosts: Vec<String>,
    pub max_bytes: usize,
}

/// Read-only personal WhatsApp session. Absent unless `PERSONAL_WHATSAPP_DATABASE_PATH` is set.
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
    #[error("MEDIA_MAX_MB must be a positive integer up to 64")]
    InvalidMediaMax,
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
        let mcp = mcp_from_env()?;
        let media = media_from_parts(
            env::var("MEDIA_ALLOWED_HOSTS").ok(),
            env::var("MEDIA_MAX_MB").ok(),
        )?;

        Ok(Self {
            host,
            port,
            api_key,
            whatsapp_database_path: env::var("WHATSAPP_DATABASE_PATH")
                .unwrap_or_else(|_| "./data/whatsapp.db".to_owned())
                .into(),
            inbound_webhook,
            personal,
            mcp,
            media,
        })
    }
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
    use super::{inbound_webhook_from_parts, media_from_parts};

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
