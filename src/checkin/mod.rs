mod store;

use std::{sync::Arc, time::Duration as StdDuration};

use reqwest::Client;
use serde::Serialize;
use tracing::{info, warn};

pub use store::{CheckinStore, store_path};

use crate::{assistant, config::InboundWebhook, error::AppError};

#[derive(Clone)]
pub struct CheckinGate {
    pub store: Arc<CheckinStore>,
    pub webhook: Option<InboundWebhook>,
    pub ttl: StdDuration,
}

pub fn to_chrono(duration: StdDuration) -> chrono::Duration {
    chrono::Duration::from_std(duration).unwrap_or(chrono::Duration::hours(24))
}

pub fn spawn_webhook(
    http: Client,
    webhook: InboundWebhook,
    payload: impl Serialize + Send + Sync + 'static,
    message_id: String,
) {
    tokio::spawn(async move {
        match deliver(&http, &webhook, &payload).await {
            Ok(()) => info!(message_id = %message_id, "Check-in webhook delivered"),
            Err(error) => {
                warn!(message_id = %message_id, error = %error, "Check-in webhook failed")
            }
        }
    });
}

async fn deliver(
    http: &Client,
    webhook: &InboundWebhook,
    payload: &impl Serialize,
) -> Result<(), AppError> {
    assistant::deliver(http, webhook, payload).await
}
