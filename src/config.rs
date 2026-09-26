use std::{env, net::IpAddr, path::PathBuf};

use thiserror::Error;

#[derive(Clone, Debug)]
pub struct Config {
    pub host: IpAddr,
    pub port: u16,
    pub api_key: String,
    pub whatsapp_database_path: PathBuf,
    pub inbound_webhook: Option<InboundWebhook>,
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

        Ok(Self {
            host,
            port,
            api_key,
            whatsapp_database_path: env::var("WHATSAPP_DATABASE_PATH")
                .unwrap_or_else(|_| "./data/whatsapp.db".to_owned())
                .into(),
            inbound_webhook,
        })
    }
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
    use super::inbound_webhook_from_parts;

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
