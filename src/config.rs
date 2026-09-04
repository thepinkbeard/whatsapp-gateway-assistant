use std::{env, net::IpAddr, path::PathBuf};

use thiserror::Error;

#[derive(Clone, Debug)]
pub struct Config {
    pub host: IpAddr,
    pub port: u16,
    pub api_key: String,
    pub whatsapp_database_path: PathBuf,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("HOST must be a valid IP address")]
    InvalidHost,
    #[error("PORT must be a valid u16")]
    InvalidPort,
    #[error("API_KEY must be set and non-empty")]
    MissingApiKey,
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

        Ok(Self {
            host,
            port,
            api_key,
            whatsapp_database_path: env::var("WHATSAPP_DATABASE_PATH")
                .unwrap_or_else(|_| "./data/whatsapp.db".to_owned())
                .into(),
        })
    }
}
