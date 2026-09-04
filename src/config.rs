use std::{env, net::IpAddr, path::PathBuf};

use thiserror::Error;

const DEFAULT_MCP_ALLOWED_HOSTS: &[&str] = &["localhost", "127.0.0.1", "::1"];

#[derive(Clone, Debug)]
pub struct Config {
    pub host: IpAddr,
    pub port: u16,
    pub api_key: String,
    pub whatsapp_database_path: PathBuf,
    pub mcp_auth_token: Option<String>,
    pub mcp_allowed_hosts: Vec<String>,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("HOST must be a valid IP address")]
    InvalidHost,
    #[error("PORT must be a valid u16")]
    InvalidPort,
    #[error("API_KEY must be set and non-empty")]
    MissingApiKey,
    #[error("MCP_AUTH_TOKEN must differ from API_KEY")]
    McpTokenMatchesApiKey,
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
        let mcp_auth_token = parse_mcp_auth_token(&api_key, env::var("MCP_AUTH_TOKEN").ok())?;

        Ok(Self {
            host,
            port,
            api_key,
            whatsapp_database_path: env::var("WHATSAPP_DATABASE_PATH")
                .unwrap_or_else(|_| "./data/whatsapp.db".to_owned())
                .into(),
            mcp_auth_token,
            mcp_allowed_hosts: csv_env("MCP_ALLOWED_HOSTS", DEFAULT_MCP_ALLOWED_HOSTS),
        })
    }
}

fn parse_mcp_auth_token(api_key: &str, raw: Option<String>) -> Result<Option<String>, ConfigError> {
    match raw {
        Some(token) => {
            let token = token.trim().to_owned();
            if token.is_empty() {
                Ok(None)
            } else if token == api_key {
                Err(ConfigError::McpTokenMatchesApiKey)
            } else {
                Ok(Some(token))
            }
        }
        None => Ok(None),
    }
}

fn csv_env(key: &str, default: &[&str]) -> Vec<String> {
    parse_csv(env::var(key).ok(), default)
}

fn parse_csv(raw: Option<String>, default: &[&str]) -> Vec<String> {
    match raw {
        Some(value) if !value.trim().is_empty() => value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        _ => default.iter().map(|item| (*item).to_string()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, parse_csv, parse_mcp_auth_token};

    #[test]
    fn empty_mcp_token_disables_the_endpoint() {
        assert!(matches!(parse_mcp_auth_token("api-key", None), Ok(None)));
        assert!(matches!(
            parse_mcp_auth_token("api-key", Some("   ".to_owned())),
            Ok(None)
        ));
    }

    #[test]
    fn mcp_token_must_differ_from_api_key() {
        assert!(matches!(
            parse_mcp_auth_token("same-secret", Some("same-secret".to_owned())),
            Err(ConfigError::McpTokenMatchesApiKey)
        ));
        assert!(matches!(
            parse_mcp_auth_token("api-key", Some("mcp-secret".to_owned())),
            Ok(Some(token)) if token == "mcp-secret"
        ));
    }

    #[test]
    fn allowed_hosts_split_csv_or_fall_back() {
        assert_eq!(
            parse_csv(
                Some("localhost, whatsapp-gateway.example".to_owned()),
                &["localhost"]
            ),
            vec!["localhost", "whatsapp-gateway.example"]
        );
        assert_eq!(
            parse_csv(None, &["localhost", "127.0.0.1"]),
            vec!["localhost", "127.0.0.1"]
        );
    }
}
