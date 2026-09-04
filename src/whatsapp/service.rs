use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use tokio::sync::RwLock;
use tracing::{error, info, warn};
use whatsapp_rust::prelude::*;

use crate::{
    error::AppError,
    observer::{
        Observer, ObserverStore, SharedObserverStore, dispatch_if_watched, matches_group_query,
        observer_store_path, parse_group_id, resolve_sender_phone, validate_bearer_token,
        validate_webhook_url, webhook_http_client,
    },
    store::{
        ChatSummary, ConversationIndex, MessageKind, classify_message, extract_history_messages,
        parse_since,
    },
    whatsapp::client::{Client, Jid},
};
use whatsapp_rust::wacore_binary::JidExt;

/// A long-lived WhatsApp client shared by every HTTP request.
pub struct WhatsAppService {
    client: Arc<Client>,
    current_qr: Arc<RwLock<Option<String>>>,
    tracked_messages: TrackedMessages,
    observers: SharedObserverStore,
    conversations: ConversationIndex,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
    pub size: Option<u32>,
}

type TrackedMessages = Arc<RwLock<HashMap<String, TrackedMessage>>>;

#[derive(Clone)]
struct TrackedMessage {
    masked_phone: String,
    created_at: Instant,
}

const TRACKED_MESSAGE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_TRACKED_MESSAGES: usize = 10_000;

impl WhatsAppService {
    pub async fn start(database_path: &Path) -> whatsapp_rust::anyhow::Result<(Self, BotHandle)> {
        if let Some(parent) = database_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let store = SqliteStore::new(database_path.to_string_lossy().as_ref()).await?;
        let current_qr = Arc::new(RwLock::new(None));
        let qr_for_callback = Arc::clone(&current_qr);
        let qr_after_connect = Arc::clone(&current_qr);
        let had_connected = Arc::new(AtomicBool::new(false));
        let had_connected_callback = Arc::clone(&had_connected);
        let tracked_messages: TrackedMessages = Arc::new(RwLock::new(HashMap::new()));
        let tracked_ack_messages = Arc::clone(&tracked_messages);
        let tracked_receipt_messages = Arc::clone(&tracked_messages);
        let observers: SharedObserverStore =
            Arc::new(ObserverStore::load(observer_store_path(database_path))?);
        let observers_for_messages = Arc::clone(&observers);
        let webhook_http = webhook_http_client()?;
        let conversations = ConversationIndex::new();
        let conversations_for_messages = conversations.clone();
        let conversations_for_history = conversations.clone();

        let bot = Bot::builder()
            .with_backend(store)
            .on_qr_code(move |code, _timeout| {
                let current_qr = Arc::clone(&qr_for_callback);
                async move {
                    *current_qr.write().await = Some(code);
                    info!("WhatsApp pairing QR code received");
                }
            })
            .on_connected(move |_client| {
                let current_qr = Arc::clone(&qr_after_connect);
                let was_connected = had_connected_callback.swap(true, Ordering::AcqRel);
                async move {
                    *current_qr.write().await = None;
                    if was_connected {
                        info!("WhatsApp reconnected");
                    } else {
                        info!("WhatsApp connected");
                    }
                }
            })
            .on_event_for(&[EventKind::Disconnected], |_event, _client| async move {
                warn!("WhatsApp disconnected; the library will manage reconnection");
            })
            .on_event_for(&[EventKind::ServerAck], move |event, _client| {
                let tracked_messages = Arc::clone(&tracked_ack_messages);
                async move {
                    let Event::ServerAck(ack) = &*event else {
                        return;
                    };
                    let message_id = ack.id.clone();
                    let error_code = ack.error.clone();
                    let tracked_message = tracked_messages.read().await.get(&message_id).cloned();
                    let Some(tracked_message) = tracked_message else {
                        return;
                    };

                    match error_code {
                        Some(error_code) => warn!(
                            message_id = %message_id,
                            phone = %tracked_message.masked_phone,
                            error_code = %error_code,
                            "WhatsApp server rejected outgoing message"
                        ),
                        None => info!(
                            message_id = %message_id,
                            phone = %tracked_message.masked_phone,
                            "WhatsApp server acknowledged outgoing message"
                        ),
                    }
                }
            })
            .on_event_for(&[EventKind::Receipt], move |event, _client| {
                let tracked_messages = Arc::clone(&tracked_receipt_messages);
                async move {
                    let Event::Receipt(receipt) = &*event else {
                        return;
                    };
                    let message_ids = receipt.message_ids.clone();
                    let receipt_type = format!("{:?}", receipt.r#type);
                    for message_id in message_ids {
                        let tracked_message =
                            tracked_messages.read().await.get(&message_id).cloned();
                        if let Some(tracked_message) = tracked_message {
                            info!(
                                message_id = %message_id,
                                phone = %tracked_message.masked_phone,
                                receipt_type = %receipt_type,
                                "WhatsApp message receipt received"
                            );
                        }
                    }
                }
            })
            .on_event_for(&[EventKind::HistorySync], move |event, _client| {
                let conversations = conversations_for_history.clone();
                async move {
                    let Event::HistorySync(sync) = &*event else {
                        return;
                    };
                    let sync = (**sync).clone();
                    let extracted =
                        match tokio::task::spawn_blocking(move || extract_history_messages(&sync))
                            .await
                        {
                            Ok(messages) => messages,
                            Err(error) => {
                                warn!(error = %error, "Failed to join HistorySync ingest task");
                                return;
                            }
                        };
                    if extracted.is_empty() {
                        return;
                    }
                    info!(
                        messages = extracted.len(),
                        "Ingested WhatsApp history sync into the in-memory index"
                    );
                    conversations.ingest_history(extracted).await;
                }
            })
            .on_logged_out(|_event| async move {
                warn!("WhatsApp device was logged out");
            })
            .on_message(move |ctx| {
                let observers = Arc::clone(&observers_for_messages);
                let http = webhook_http.clone();
                let conversations = conversations_for_messages.clone();
                async move {
                    let sender_phone = resolve_sender_phone(&ctx).await;
                    conversations.ingest_live(&ctx, sender_phone).await;
                    dispatch_if_watched(&observers, &http, &ctx).await;
                }
            })
            .build()
            .await?;

        let handle = bot.spawn();
        let service = Self {
            client: handle.client(),
            current_qr,
            tracked_messages,
            observers,
            conversations,
        };
        Ok((service, handle))
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    pub async fn current_qr(&self) -> Option<String> {
        self.current_qr.read().await.clone()
    }

    pub async fn list_groups(&self, query: Option<&str>) -> Result<Vec<GroupSummary>, AppError> {
        let mut groups: Vec<_> = self
            .participating_groups()
            .await?
            .into_iter()
            .map(|(jid, metadata)| GroupSummary {
                id: jid.to_string(),
                name: metadata.subject,
                size: metadata.size.or(Some(metadata.participants.len() as u32)),
            })
            .filter(|group| matches_group_query(&group.name, query))
            .collect();
        groups.sort_by(|left, right| {
            left.name
                .to_lowercase()
                .cmp(&right.name.to_lowercase())
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(groups)
    }

    pub async fn list_observers(&self) -> Vec<Observer> {
        self.observers.list().await
    }

    pub async fn upsert_observer(
        &self,
        group_id: String,
        url: String,
        bearer_token: String,
    ) -> Result<Observer, AppError> {
        let group_id = parse_group_id(&group_id)?;
        validate_webhook_url(&url)?;
        validate_bearer_token(&bearer_token)?;
        self.ensure_participating_group(&group_id).await?;
        self.observers
            .upsert(Observer {
                group_id,
                url: url.trim().to_owned(),
                bearer_token,
            })
            .await
    }

    pub async fn delete_observer(&self, group_id: &str) -> Result<Observer, AppError> {
        let group_id = parse_group_id(group_id)?;
        self.observers.remove(&group_id).await
    }

    async fn participating_groups(
        &self,
    ) -> Result<HashMap<Jid, whatsapp_rust::GroupMetadata>, AppError> {
        if !self.client.is_connected() {
            return Err(AppError::WhatsAppNotConnected);
        }
        self.client
            .groups()
            .get_participating()
            .await
            .map_err(|error| {
                error!(error = %error, "Failed to list participating WhatsApp groups");
                AppError::WhatsAppQueryFailed
            })
    }

    async fn ensure_participating_group(&self, group_id: &str) -> Result<(), AppError> {
        let jid: Jid = group_id
            .parse()
            .map_err(|_| AppError::InvalidRequest("Invalid group id"))?;
        if !jid.is_group() {
            return Err(AppError::InvalidRequest("Invalid group id"));
        }
        let groups = self.participating_groups().await?;
        if groups.contains_key(&jid) {
            Ok(())
        } else {
            Err(AppError::GroupNotFound)
        }
    }

    pub async fn send_text(&self, phone: String, message: String) -> Result<String, AppError> {
        self.send_text_to(&phone, message).await
    }

    pub async fn send_text_to(&self, to: &str, message: String) -> Result<String, AppError> {
        if message.trim().is_empty() {
            return Err(AppError::InvalidRequest("Message must not be empty"));
        }
        let recipient = parse_destination(to)?;
        self.send_to_jid(recipient, wa::Message::text(message.clone()), Some(message))
            .await
    }

    pub async fn reply_text(
        &self,
        chat_id: &str,
        message_id: &str,
        message: String,
    ) -> Result<String, AppError> {
        if message.trim().is_empty() {
            return Err(AppError::InvalidRequest("Message must not be empty"));
        }
        let quoted = self
            .conversations
            .get(chat_id, message_id)
            .await
            .ok_or_else(|| {
                AppError::Unprocessable(
                "Message not found in the in-memory index; it may have expired or never been seen"
                    .to_owned(),
            )
            })?;
        let recipient: Jid = chat_id
            .parse()
            .map_err(|_| AppError::InvalidRequest("Invalid chat id"))?;
        let quoted_body = wa::Message::text(quoted.text.clone().unwrap_or_default());
        let context = whatsapp_rust::proto_helpers::build_quote_context(
            quoted.message_id.clone(),
            quoted.sender_id.clone(),
            &quoted_body,
        );
        self.send_to_jid(
            recipient,
            wa::Message::text_with_context(message.clone(), context),
            Some(message),
        )
        .await
    }

    pub async fn find_chats(&self, query: &str) -> Result<Vec<ChatSummary>, AppError> {
        let mut chats = self.conversations.find_chats(query).await;
        if let Ok(groups) = self.list_groups(Some(query)).await {
            for group in groups {
                if chats.iter().any(|chat| chat.chat_id == group.id) {
                    continue;
                }
                chats.push(ChatSummary {
                    chat_id: group.id,
                    name: group.name,
                    is_group: true,
                    last_timestamp: DateTime::from_timestamp(0, 0).unwrap_or(Utc::now()),
                    last_from_me: true,
                    last_text: None,
                    last_kind: MessageKind::Other,
                });
            }
        }
        Ok(chats)
    }

    pub async fn recent_chats(&self, since: DateTime<Utc>) -> Vec<ChatSummary> {
        self.conversations.recent_chats(since).await
    }

    pub async fn unanswered_chats(
        &self,
        since: DateTime<Utc>,
        include_groups: bool,
    ) -> Vec<ChatSummary> {
        self.conversations
            .unanswered_chats(since, include_groups)
            .await
    }

    pub async fn chat_messages(
        &self,
        chat_id: &str,
        since: Option<&str>,
        limit: usize,
        older: bool,
    ) -> Result<serde_json::Value, AppError> {
        let chat_id = chat_id.trim();
        if chat_id.is_empty() {
            return Err(AppError::InvalidRequest("chat_id must not be empty"));
        }
        let since = match since.map(str::trim).filter(|value| !value.is_empty()) {
            None => None,
            Some(value) => Some(parse_since(Some(value))?),
        };
        let mut older_fetch_requested = false;
        if older {
            older_fetch_requested = self.request_older_history(chat_id, limit as i32).await?;
        }
        let messages = self.conversations.messages(chat_id, since, limit).await;
        Ok(serde_json::json!({
            "chat_id": chat_id,
            "older_fetch_requested": older_fetch_requested,
            "messages": messages,
        }))
    }

    async fn request_older_history(&self, chat_id: &str, count: i32) -> Result<bool, AppError> {
        if !self.client.is_connected() {
            return Err(AppError::WhatsAppNotConnected);
        }
        let Some(anchor) = self.conversations.oldest_in_chat(chat_id).await else {
            return Ok(false);
        };
        let jid: Jid = chat_id
            .parse()
            .map_err(|_| AppError::InvalidRequest("Invalid chat id"))?;
        match self
            .client
            .fetch_message_history(
                &jid,
                &anchor.message_id,
                anchor.from_me,
                anchor.timestamp.timestamp_millis(),
                count.max(1),
            )
            .await
        {
            Ok(_) => {
                info!(chat_id = %chat_id, "Requested on-demand message history from the phone");
                Ok(true)
            }
            Err(error) => {
                warn!(chat_id = %chat_id, error = %error, "On-demand history fetch failed");
                Err(AppError::WhatsAppQueryFailed)
            }
        }
    }

    /// Sends a native interactive message whose button copies `copy_code` to
    /// the recipient's clipboard. This is not a Meta Authentication template.
    pub async fn send_copy_code(
        &self,
        phone: String,
        message: String,
        copy_code: String,
    ) -> Result<String, AppError> {
        let message = bold_copy_code(message, &copy_code);
        self.send_to_jid(
            parse_destination(&phone)?,
            copy_code_message(message, copy_code),
            None,
        )
        .await
    }

    async fn send_to_jid(
        &self,
        recipient: Jid,
        message: wa::Message,
        index_text: Option<String>,
    ) -> Result<String, AppError> {
        let destination = recipient.to_string();
        if !self.client.is_connected() {
            warn!(to = %destination, "WhatsApp send rejected because it is disconnected");
            return Err(AppError::WhatsAppNotConnected);
        }

        if recipient.is_pn() || recipient.is_lid() {
            let label = if recipient.is_pn() {
                mask_phone(&recipient.user)
            } else {
                destination.clone()
            };
            info!(to = %label, "WhatsApp message send requested");
            let contact_results = self
                .client
                .contacts()
                .is_on_whatsapp(std::slice::from_ref(&recipient))
                .await
                .map_err(|error| {
                    error!(to = %label, error = %error, "WhatsApp contact verification failed");
                    AppError::WhatsAppSendFailed
                })?;
            if !contact_results.iter().any(|result| result.is_registered) {
                warn!(to = %label, "WhatsApp send rejected because recipient is not registered");
                return Err(AppError::InvalidRequest(
                    "Phone number is not registered on WhatsApp",
                ));
            }
            info!(to = %label, "WhatsApp recipient verified");
        } else if recipient.is_group() {
            self.ensure_participating_group(&destination).await?;
            info!(group_id = %destination, "WhatsApp group message send requested");
        } else {
            return Err(AppError::InvalidRequest("Unsupported destination"));
        }

        let tracked_label = if recipient.is_pn() {
            mask_phone(&recipient.user)
        } else {
            destination.clone()
        };
        let message_id = self.client.generate_message_id();
        track_message(&self.tracked_messages, &message_id, &tracked_label).await;
        let send_options = SendOptions::default().with_message_id(message_id.clone());
        let (kind, classified_text) = classify_message(&message);
        match self
            .client
            .send_message_with_options(recipient.clone(), message, send_options)
            .await
        {
            Ok(result) => {
                info!(
                    message_id = %result.message_id,
                    to = %destination,
                    "WhatsApp message submitted to WhatsApp"
                );
                let chat_name = self.conversations.chat_name(&destination).await;
                self.conversations
                    .ingest_outgoing(
                        destination,
                        result.message_id.clone(),
                        recipient.is_group(),
                        chat_name,
                        index_text.or(classified_text),
                        kind,
                    )
                    .await;
                Ok(result.message_id)
            }
            Err(error) => {
                self.tracked_messages.write().await.remove(&message_id);
                error!(to = %destination, error = %error, "WhatsApp message send failed");
                if !self.client.is_connected() {
                    Err(AppError::WhatsAppNotConnected)
                } else {
                    Err(AppError::WhatsAppSendFailed)
                }
            }
        }
    }
}

fn copy_code_message(message: String, copy_code: String) -> wa::Message {
    use wa::message::interactive_message::{
        self, NativeFlowMessage, native_flow_message::NativeFlowButton,
    };

    let button_params = serde_json::json!({
        "display_text": "Copiar código",
        "copy_code": copy_code,
    })
    .to_string();

    wa::Message {
        interactive_message: MessageField::some(wa::message::InteractiveMessage {
            body: MessageField::some(interactive_message::Body {
                text: Some(message),
            }),
            interactive_message: Some(interactive_message::InteractiveMessage::NativeFlowMessage(
                Box::new(NativeFlowMessage {
                    buttons: vec![NativeFlowButton {
                        name: Some("cta_copy".to_owned()),
                        button_params_json: Some(button_params),
                    }],
                    message_params_json: Some("{}".to_owned()),
                    message_version: Some(1),
                }),
            )),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn bold_copy_code(message: String, copy_code: &str) -> String {
    let bold_code = format!("*{copy_code}*");
    if message.contains(&bold_code) {
        message
    } else {
        message.replace(copy_code, &bold_code)
    }
}

async fn track_message(tracked_messages: &TrackedMessages, message_id: &str, masked_phone: &str) {
    let mut tracked_messages = tracked_messages.write().await;
    let now = Instant::now();
    tracked_messages
        .retain(|_, message| now.duration_since(message.created_at) < TRACKED_MESSAGE_TTL);
    while tracked_messages.len() >= MAX_TRACKED_MESSAGES {
        let oldest_message_id = tracked_messages
            .iter()
            .min_by_key(|(_, message)| message.created_at)
            .map(|(message_id, _)| message_id.clone());
        let Some(oldest_message_id) = oldest_message_id else {
            break;
        };
        tracked_messages.remove(&oldest_message_id);
    }
    tracked_messages.insert(
        message_id.to_owned(),
        TrackedMessage {
            masked_phone: masked_phone.to_owned(),
            created_at: now,
        },
    );
}

fn parse_destination(value: &str) -> Result<Jid, AppError> {
    let value = value.trim();
    if value.contains('@') {
        value
            .parse()
            .map_err(|_| AppError::InvalidRequest("Invalid chat id"))
    } else {
        Ok(Jid::pn(normalize_phone(value)?))
    }
}

pub fn normalize_phone(value: &str) -> Result<String, AppError> {
    let mut normalized = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_ascii_digit() {
            normalized.push(character);
        } else if !matches!(character, '+' | ' ' | '(' | ')' | '-') {
            return Err(AppError::InvalidRequest("Invalid phone number"));
        }
    }

    let valid_length = (7..=15).contains(&normalized.len());
    let starts_with_non_zero = normalized
        .as_bytes()
        .first()
        .is_some_and(|digit| *digit != b'0');
    if !valid_length || !starts_with_non_zero {
        return Err(AppError::InvalidRequest("Invalid phone number"));
    }
    Ok(normalized)
}

fn mask_phone(phone: &str) -> String {
    let visible_prefix = phone.chars().take(5).collect::<String>();
    let visible_suffix = phone
        .chars()
        .rev()
        .take(3)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    let hidden_count = phone
        .len()
        .saturating_sub(visible_prefix.len() + visible_suffix.len());
    format!(
        "{visible_prefix}{}{}",
        "*".repeat(hidden_count),
        visible_suffix
    )
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use tokio::sync::RwLock;

    use super::{
        TrackedMessages, bold_copy_code, copy_code_message, normalize_phone, parse_destination,
        track_message,
    };
    use whatsapp_rust::wacore_binary::JidExt;

    #[test]
    fn destination_accepts_phone_or_jid() {
        let phone = parse_destination("+55 (51) 99999-9999").expect("phone");
        assert_eq!(phone.to_string(), "5551999999999@s.whatsapp.net");
        let group = parse_destination("120363021033254949@g.us").expect("group");
        assert!(group.is_group());
        assert!(parse_destination("not-a-jid").is_err());
    }

    #[test]
    fn rejects_invalid_phone_values() {
        for phone in [
            "",
            "0000000",
            "123456",
            "1234567890123456",
            "55abc999999999",
        ] {
            assert!(
                normalize_phone(phone).is_err(),
                "{phone} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn tracks_message_id_without_message_content() {
        let tracked_messages: TrackedMessages = Arc::new(RwLock::new(HashMap::new()));
        track_message(&tracked_messages, "3EB0TEST", "55519*****565").await;

        let tracked_message = tracked_messages.read().await.get("3EB0TEST").cloned();
        assert!(matches!(
            tracked_message
                .as_ref()
                .map(|message| message.masked_phone.as_str()),
            Some("55519*****565")
        ));
    }

    #[test]
    fn copy_code_message_contains_a_native_copy_button() {
        let message = copy_code_message("Seu código é 583921".to_owned(), "583921".to_owned());
        let interactive = message
            .interactive_message
            .as_option()
            .expect("interactive message must be present");
        let Some(whatsapp_rust::prelude::wa::message::interactive_message::InteractiveMessage::NativeFlowMessage(native_flow)) = interactive.interactive_message.as_ref() else {
            panic!("native flow must be present");
        };
        assert_eq!(native_flow.buttons.len(), 1);
        assert_eq!(native_flow.buttons[0].name.as_deref(), Some("cta_copy"));
        assert_eq!(
            native_flow.buttons[0].button_params_json.as_deref(),
            Some(r#"{"copy_code":"583921","display_text":"Copiar código"}"#)
        );
    }

    #[test]
    fn code_in_the_message_is_bolded() {
        assert_eq!(
            bold_copy_code("Seu código é 583921".to_owned(), "583921"),
            "Seu código é *583921*"
        );
        assert_eq!(
            bold_copy_code("Seu código é *583921*".to_owned(), "583921"),
            "Seu código é *583921*"
        );
    }
}
