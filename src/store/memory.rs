use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::America::Sao_Paulo;
use serde::Serialize;
use tokio::sync::RwLock;
use whatsapp_rust::prelude::{Jid, MessageContext, MessageExt, wa};
use whatsapp_rust::wacore_binary::JidExt;

use crate::observer::inbound_text;

const MAX_STORED_MESSAGES: usize = 10_000;
const MESSAGE_TTL: Duration = Duration::hours(48);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Text,
    Image,
    Video,
    Audio,
    Document,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredMessage {
    pub chat_id: String,
    pub message_id: String,
    pub timestamp: DateTime<Utc>,
    pub from_me: bool,
    pub is_group: bool,
    pub chat_name: String,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_phone: Option<String>,
    pub text: Option<String>,
    pub kind: MessageKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChatSummary {
    pub chat_id: String,
    pub name: String,
    pub is_group: bool,
    pub last_timestamp: DateTime<Utc>,
    pub last_from_me: bool,
    pub last_text: Option<String>,
    pub last_kind: MessageKind,
}

#[derive(Clone, Default)]
pub struct ConversationIndex {
    inner: Arc<RwLock<Inner>>,
}

#[derive(Default)]
struct Inner {
    messages: Vec<StoredMessage>,
    seen: HashSet<(String, String)>,
}

impl ConversationIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn ingest_live(&self, ctx: &MessageContext, sender_phone: Option<String>) {
        if let Some(message) = stored_from_live(ctx, sender_phone) {
            self.insert(message).await;
        }
    }

    pub async fn ingest_outgoing(
        &self,
        chat_id: String,
        message_id: String,
        is_group: bool,
        chat_name: String,
        text: Option<String>,
        kind: MessageKind,
    ) {
        self.insert(StoredMessage {
            chat_id,
            message_id,
            timestamp: Utc::now(),
            from_me: true,
            is_group,
            chat_name,
            sender_id: "me".to_owned(),
            sender_name: String::new(),
            sender_phone: None,
            text,
            kind,
        })
        .await;
    }

    pub async fn ingest_history(&self, messages: Vec<StoredMessage>) {
        for message in messages {
            self.insert(message).await;
        }
    }

    pub async fn insert(&self, message: StoredMessage) {
        let mut inner = self.inner.write().await;
        let key = (message.chat_id.clone(), message.message_id.clone());
        if !inner.seen.insert(key) {
            return;
        }
        inner.messages.push(message);
        prune(&mut inner, Utc::now());
    }

    pub async fn find_chats(&self, query: &str) -> Vec<ChatSummary> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.summaries(None)
            .await
            .into_iter()
            .filter(|chat| chat_matches(chat, &query))
            .collect()
    }

    pub async fn recent_chats(&self, since: DateTime<Utc>) -> Vec<ChatSummary> {
        self.summaries(Some(since)).await
    }

    pub async fn messages(
        &self,
        chat_id: &str,
        since: Option<DateTime<Utc>>,
        limit: usize,
    ) -> Vec<StoredMessage> {
        let inner = self.inner.read().await;
        let mut matched: Vec<_> = inner
            .messages
            .iter()
            .filter(|message| message.chat_id == chat_id)
            .filter(|message| since.is_none_or(|since| message.timestamp >= since))
            .cloned()
            .collect();
        matched.sort_by_key(|message| message.timestamp);
        if matched.len() > limit {
            matched.drain(0..matched.len() - limit);
        }
        matched
    }

    pub async fn unanswered_chats(
        &self,
        since: DateTime<Utc>,
        include_groups: bool,
    ) -> Vec<ChatSummary> {
        self.summaries(Some(since))
            .await
            .into_iter()
            .filter(|chat| !chat.last_from_me)
            .filter(|chat| include_groups || !chat.is_group)
            .collect()
    }

    pub async fn get(&self, chat_id: &str, message_id: &str) -> Option<StoredMessage> {
        let inner = self.inner.read().await;
        inner
            .messages
            .iter()
            .find(|message| message.chat_id == chat_id && message.message_id == message_id)
            .cloned()
    }

    pub async fn oldest_in_chat(&self, chat_id: &str) -> Option<StoredMessage> {
        let inner = self.inner.read().await;
        inner
            .messages
            .iter()
            .filter(|message| message.chat_id == chat_id)
            .min_by_key(|message| message.timestamp)
            .cloned()
    }

    pub async fn chat_name(&self, chat_id: &str) -> String {
        self.summaries(None)
            .await
            .into_iter()
            .find(|chat| chat.chat_id == chat_id)
            .map(|chat| chat.name)
            .unwrap_or_default()
    }

    async fn summaries(&self, since: Option<DateTime<Utc>>) -> Vec<ChatSummary> {
        let inner = self.inner.read().await;
        let mut chats: HashMap<String, ChatSummary> = HashMap::new();
        for message in &inner.messages {
            if since.is_some_and(|since| message.timestamp < since) {
                continue;
            }
            let entry = chats
                .entry(message.chat_id.clone())
                .or_insert_with(|| ChatSummary {
                    chat_id: message.chat_id.clone(),
                    name: message.chat_name.clone(),
                    is_group: message.is_group,
                    last_timestamp: message.timestamp,
                    last_from_me: message.from_me,
                    last_text: message.text.clone(),
                    last_kind: message.kind,
                });
            if !message.chat_name.is_empty() {
                entry.name = message.chat_name.clone();
            }
            if message.timestamp >= entry.last_timestamp {
                entry.last_timestamp = message.timestamp;
                entry.last_from_me = message.from_me;
                entry.last_text = message.text.clone();
                entry.last_kind = message.kind;
            }
        }
        let mut chats: Vec<_> = chats.into_values().collect();
        chats.sort_by(|left, right| {
            right
                .last_timestamp
                .cmp(&left.last_timestamp)
                .then_with(|| left.chat_id.cmp(&right.chat_id))
        });
        chats
    }
}

pub fn start_of_today_sao_paulo() -> DateTime<Utc> {
    let today = Utc::now().with_timezone(&Sao_Paulo).date_naive();
    Sao_Paulo
        .from_local_datetime(&today.and_hms_opt(0, 0, 0).expect("midnight"))
        .single()
        .unwrap_or_else(|| {
            Sao_Paulo.from_utc_datetime(&today.and_hms_opt(0, 0, 0).expect("midnight"))
        })
        .with_timezone(&Utc)
}

pub fn parse_since(value: Option<&str>) -> Result<DateTime<Utc>, crate::error::AppError> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(start_of_today_sao_paulo()),
        Some(value) if value.len() == 10 => NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .and_then(|naive| Sao_Paulo.from_local_datetime(&naive).single())
            .map(|local| local.with_timezone(&Utc))
            .ok_or(crate::error::AppError::InvalidRequest("Invalid since date")),
        Some(value) => DateTime::parse_from_rfc3339(value)
            .map(|parsed| parsed.with_timezone(&Utc))
            .map_err(|_| crate::error::AppError::InvalidRequest("Invalid since timestamp")),
    }
}

pub fn extract_history_messages(
    sync: &whatsapp_rust::types::events::LazyHistorySync,
) -> Vec<StoredMessage> {
    let mut stream = sync.stream();
    let mut messages = Vec::new();
    loop {
        match stream.next_conversation() {
            Ok(Some(conversation)) => collect_history_conversation(&conversation, &mut messages),
            Ok(None) => break,
            Err(_) => break,
        }
    }
    messages
}

pub fn classify_message(message: &wa::Message) -> (MessageKind, Option<String>) {
    let text = inbound_text(message.text_content(), message.get_caption()).map(str::to_owned);
    let kind = if message.image_message.is_set() {
        MessageKind::Image
    } else if message.video_message.is_set() {
        MessageKind::Video
    } else if message.audio_message.is_set() {
        MessageKind::Audio
    } else if message.document_message.is_set() {
        MessageKind::Document
    } else if text.is_some() {
        MessageKind::Text
    } else {
        MessageKind::Other
    };
    (kind, text)
}

fn stored_from_live(ctx: &MessageContext, sender_phone: Option<String>) -> Option<StoredMessage> {
    let chat = &ctx.info.source.chat;
    if chat.is_status_broadcast() || chat.is_newsletter() {
        return None;
    }
    let (kind, text) = classify_message(&ctx.message);
    let is_group = ctx.info.source.is_group;
    let chat_name = if is_group || ctx.info.source.is_from_me {
        String::new()
    } else {
        ctx.info.push_name.clone()
    };
    Some(StoredMessage {
        chat_id: chat.to_string(),
        message_id: ctx.info.id.clone(),
        timestamp: ctx.info.timestamp,
        from_me: ctx.info.source.is_from_me,
        is_group,
        chat_name,
        sender_id: ctx.info.source.sender.to_string(),
        sender_name: ctx.info.push_name.clone(),
        sender_phone,
        text,
        kind,
    })
}

fn collect_history_conversation(conversation: &wa::Conversation, out: &mut Vec<StoredMessage>) {
    let Ok(chat) = conversation.id.parse::<Jid>() else {
        return;
    };
    if chat.is_status_broadcast() || chat.is_newsletter() {
        return;
    }
    let is_group = chat.is_group();
    let chat_name = conversation
        .name
        .clone()
        .or(conversation.display_name.clone())
        .unwrap_or_default();
    for history_message in &conversation.messages {
        let Some(info) = history_message.message.as_option() else {
            continue;
        };
        let Some(key) = info.key.as_option() else {
            continue;
        };
        let Some(body) = info.message.as_option() else {
            continue;
        };
        let Some(message_id) = key.id.clone().filter(|id| !id.is_empty()) else {
            continue;
        };
        let timestamp = info
            .message_timestamp
            .and_then(|seconds| i64::try_from(seconds).ok())
            .and_then(|seconds| Utc.timestamp_opt(seconds, 0).single())
            .unwrap_or_else(Utc::now);
        let from_me = key.from_me.unwrap_or(false);
        let sender_id = if is_group {
            info.participant
                .clone()
                .or(key.participant.clone())
                .unwrap_or_else(|| conversation.id.clone())
        } else if from_me {
            "me".to_owned()
        } else {
            conversation.id.clone()
        };
        let sender_name = info.push_name.clone().unwrap_or_default();
        let sender_phone = sender_id
            .parse::<Jid>()
            .ok()
            .filter(|jid| jid.is_pn())
            .map(|jid| jid.user.to_string());
        let (kind, text) = classify_message(body);
        let mut name = chat_name.clone();
        if name.is_empty() && !from_me {
            name = sender_name.clone();
        }
        out.push(StoredMessage {
            chat_id: conversation.id.clone(),
            message_id,
            timestamp,
            from_me,
            is_group,
            chat_name: name,
            sender_id,
            sender_name,
            sender_phone,
            text,
            kind,
        });
    }
}

fn prune(inner: &mut Inner, now: DateTime<Utc>) {
    let cutoff = now - MESSAGE_TTL;
    inner.messages.retain(|message| message.timestamp >= cutoff);
    inner.seen = inner
        .messages
        .iter()
        .map(|message| (message.chat_id.clone(), message.message_id.clone()))
        .collect();
    while inner.messages.len() > MAX_STORED_MESSAGES {
        let oldest = inner
            .messages
            .iter()
            .enumerate()
            .min_by_key(|(_, message)| message.timestamp)
            .map(|(index, _)| index);
        let Some(index) = oldest else {
            break;
        };
        inner.messages.swap_remove(index);
    }
    inner.seen = inner
        .messages
        .iter()
        .map(|message| (message.chat_id.clone(), message.message_id.clone()))
        .collect();
}

fn chat_matches(chat: &ChatSummary, query: &str) -> bool {
    chat.name.to_lowercase().contains(query)
        || chat.chat_id.to_lowercase().contains(query)
        || chat
            .chat_id
            .split('@')
            .next()
            .is_some_and(|user| user.contains(query))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(
        chat_id: &str,
        message_id: &str,
        minutes_ago: i64,
        from_me: bool,
        is_group: bool,
        name: &str,
        text: &str,
    ) -> StoredMessage {
        StoredMessage {
            chat_id: chat_id.to_owned(),
            message_id: message_id.to_owned(),
            timestamp: Utc::now() - Duration::minutes(minutes_ago),
            from_me,
            is_group,
            chat_name: name.to_owned(),
            sender_id: if from_me {
                "me".to_owned()
            } else {
                chat_id.to_owned()
            },
            sender_name: name.to_owned(),
            sender_phone: None,
            text: Some(text.to_owned()),
            kind: MessageKind::Text,
        }
    }

    #[tokio::test]
    async fn unanswered_chats_are_dms_whose_last_message_is_inbound() {
        let index = ConversationIndex::new();
        index
            .insert(message(
                "5551999999999@s.whatsapp.net",
                "1",
                20,
                true,
                false,
                "Ana",
                "oi",
            ))
            .await;
        index
            .insert(message(
                "5551999999999@s.whatsapp.net",
                "2",
                5,
                false,
                false,
                "Ana",
                "pode confirmar?",
            ))
            .await;
        index
            .insert(message(
                "5551888888888@s.whatsapp.net",
                "3",
                3,
                true,
                false,
                "Beto",
                "ok",
            ))
            .await;
        index
            .insert(message(
                "120363021033254949@g.us",
                "4",
                1,
                false,
                true,
                "Equipe",
                "alguém?",
            ))
            .await;

        let unanswered = index
            .unanswered_chats(Utc::now() - Duration::hours(1), false)
            .await;
        assert_eq!(unanswered.len(), 1);
        assert_eq!(unanswered[0].chat_id, "5551999999999@s.whatsapp.net");
        assert_eq!(unanswered[0].last_text.as_deref(), Some("pode confirmar?"));
    }

    #[tokio::test]
    async fn find_chats_matches_name_or_phone_fragment() {
        let index = ConversationIndex::new();
        index
            .insert(message(
                "5551999999999@s.whatsapp.net",
                "1",
                1,
                false,
                false,
                "Ana Silva",
                "oi",
            ))
            .await;
        let by_name = index.find_chats("ana").await;
        assert_eq!(by_name.len(), 1);
        let by_phone = index.find_chats("99999999").await;
        assert_eq!(by_phone.len(), 1);
        assert!(index.find_chats("xyz").await.is_empty());
    }

    #[tokio::test]
    async fn get_chat_messages_respects_limit_and_since() {
        let index = ConversationIndex::new();
        index
            .insert(message("chat", "old", 120, false, false, "Ana", "ontem"))
            .await;
        index
            .insert(message("chat", "a", 20, false, false, "Ana", "um"))
            .await;
        index
            .insert(message("chat", "b", 10, true, false, "Ana", "dois"))
            .await;
        index
            .insert(message("chat", "c", 1, false, false, "Ana", "tres"))
            .await;

        let recent = index
            .messages("chat", Some(Utc::now() - Duration::minutes(30)), 10)
            .await;
        assert_eq!(
            recent
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        let last_two = index.messages("chat", None, 2).await;
        assert_eq!(
            last_two
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<Vec<_>>(),
            ["b", "c"]
        );
    }

    #[tokio::test]
    async fn duplicate_message_ids_are_ignored() {
        let index = ConversationIndex::new();
        index
            .insert(message("chat", "1", 2, false, false, "Ana", "oi"))
            .await;
        index
            .insert(message("chat", "1", 1, false, false, "Ana", "oi de novo"))
            .await;
        assert_eq!(index.messages("chat", None, 10).await.len(), 1);
    }

    #[test]
    fn parse_since_accepts_date_and_rfc3339() {
        let date = parse_since(Some("2026-09-03")).expect("date");
        assert_eq!(
            date.with_timezone(&Sao_Paulo)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-09-03 00:00"
        );
        let rfc = parse_since(Some("2026-09-03T15:00:00-03:00")).expect("rfc");
        assert_eq!(
            rfc,
            DateTime::parse_from_rfc3339("2026-09-03T18:00:00Z").unwrap()
        );
        assert!(parse_since(Some("nope")).is_err());
    }
}
