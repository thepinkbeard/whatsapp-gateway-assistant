mod store;

use std::{sync::Arc, time::Duration as StdDuration};

use chrono::{DateTime, Duration, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use whatsapp_rust::prelude::Jid;
use whatsapp_rust::wacore_binary::JidExt;

pub use store::{AssistantStore, DueChat, PersonalMessage, store_path};

use crate::{config::InboundWebhook, error::AppError};

/// One turn kept for the personal assistant. Only the last `history` window is stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMessage {
    pub message_id: String,
    pub from_me: bool,
    pub sender_name: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

#[derive(Clone)]
pub struct AssistantGate {
    pub store: Arc<AssistantStore>,
    pub webhook: Option<InboundWebhook>,
    pub history: StdDuration,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct UnansweredPayload {
    pub event: &'static str,
    pub account: &'static str,
    pub role: &'static str,
    pub chat_id: String,
    pub sender_phone: Option<String>,
    pub sender_name: String,
    pub silence_minutes: u64,
    pub messages: Vec<HistoryMessage>,
}

pub fn unanswered_payload(due: DueChat, silence_minutes: u64) -> UnansweredPayload {
    UnansweredPayload {
        event: "personal_unanswered",
        account: "personal",
        role: "secondary",
        chat_id: due.chat_id,
        sender_phone: due.sender_phone,
        sender_name: due.sender_name,
        silence_minutes,
        messages: due.messages,
    }
}

pub fn is_personal_dm(is_group: bool, chat: &Jid) -> bool {
    !is_group
        && !chat.is_group()
        && !chat.is_newsletter()
        && !chat.is_broadcast_list()
        && !chat.is_status_broadcast()
        && !chat.is_psa()
}

pub fn to_chrono(duration: StdDuration) -> Duration {
    Duration::from_std(duration).unwrap_or(Duration::hours(24))
}

pub async fn run_silence_loop(
    store: Arc<AssistantStore>,
    http: Client,
    webhook: InboundWebhook,
    history: StdDuration,
    silence_minutes: u64,
) {
    let mut ticker = tokio::time::interval(StdDuration::from_secs(5));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        match store.take_due(Utc::now(), to_chrono(history)).await {
            Ok(due) => {
                for chat in due {
                    if chat.sender_phone.is_none() {
                        warn!(
                            chat_id = %chat.chat_id,
                            "Personal silence elapsed without a resolved phone"
                        );
                    }
                    let message_id = chat
                        .messages
                        .last()
                        .map(|message| message.message_id.clone())
                        .unwrap_or_default();
                    let payload = unanswered_payload(chat, silence_minutes);
                    spawn_webhook(http.clone(), webhook.clone(), payload, message_id);
                }
            }
            Err(error) => warn!(error = %error, "Personal silence check failed"),
        }
    }
}

pub fn spawn_webhook(
    http: Client,
    webhook: InboundWebhook,
    payload: impl Serialize + Send + Sync + 'static,
    message_id: String,
) {
    tokio::spawn(async move {
        match deliver(&http, &webhook, &payload).await {
            Ok(()) => info!(message_id = %message_id, "Personal assistant webhook delivered"),
            Err(error) => {
                warn!(message_id = %message_id, error = %error, "Personal assistant webhook failed")
            }
        }
    });
}

pub async fn deliver(
    http: &Client,
    webhook: &InboundWebhook,
    payload: &impl Serialize,
) -> Result<(), AppError> {
    let response = http
        .post(&webhook.url)
        .bearer_auth(&webhook.bearer_token)
        .json(payload)
        .send()
        .await
        .map_err(|error| {
            warn!(error = %error, "Personal assistant webhook request failed");
            AppError::WebhookRejected
        })?;
    if response.status().is_success() {
        Ok(())
    } else {
        warn!(status = %response.status(), "Personal assistant webhook was rejected");
        Err(AppError::WebhookRejected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::HistoryMessage;

    fn chat_jid(value: &str) -> Jid {
        value.parse().expect("jid")
    }

    #[test]
    fn personal_dms_ignore_groups_status_and_newsletters() {
        assert!(is_personal_dm(
            false,
            &chat_jid("5551888888888@s.whatsapp.net")
        ));
        assert!(!is_personal_dm(
            true,
            &chat_jid("5551888888888@s.whatsapp.net")
        ));
        assert!(!is_personal_dm(false, &chat_jid("120363021033254949@g.us")));
        assert!(!is_personal_dm(false, &chat_jid("status@broadcast")));
        assert!(!is_personal_dm(
            false,
            &chat_jid("120363298765432100@newsletter")
        ));
    }

    #[test]
    fn unanswered_payload_names_the_secondary_account() {
        let payload = unanswered_payload(
            DueChat {
                chat_id: "5551888888888@s.whatsapp.net".to_owned(),
                sender_phone: Some("5551888888888".to_owned()),
                sender_name: "Ana".to_owned(),
                messages: vec![HistoryMessage {
                    message_id: "B".to_owned(),
                    from_me: false,
                    sender_name: "Ana".to_owned(),
                    text: "consegue falar agora?".to_owned(),
                    timestamp: DateTime::from_timestamp(1_700_000_000, 0).expect("time"),
                }],
            },
            15,
        );
        let json = serde_json::to_value(&payload).expect("json");
        assert_eq!(json["event"], "personal_unanswered");
        assert_eq!(json["account"], "personal");
        assert_eq!(json["role"], "secondary");
        assert_eq!(json["silence_minutes"], 15);
        assert_eq!(json["messages"][0]["from_me"], false);
        assert_eq!(json["messages"][0]["text"], "consegue falar agora?");
    }
}
