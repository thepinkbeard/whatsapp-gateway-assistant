use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::error::AppError;

use super::HistoryMessage;

#[derive(Clone, Debug)]
pub struct PersonalMessage {
    pub chat_id: String,
    pub phone: Option<String>,
    pub sender_name: String,
    pub message_id: String,
    pub from_me: bool,
    pub text: String,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueChat {
    pub chat_id: String,
    pub sender_phone: Option<String>,
    pub sender_name: String,
    pub messages: Vec<HistoryMessage>,
}

#[derive(Clone, Debug)]
pub struct PendingContact {
    pub name: String,
}

#[derive(Default, Serialize, Deserialize)]
struct AssistantFile {
    chats: Vec<ChatRecord>,
    pending: Vec<PendingPhone>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ChatRecord {
    chat_id: String,
    phone: Option<String>,
    sender_name: String,
    messages: Vec<HistoryMessage>,
    #[serde(default)]
    fire_at: Option<DateTime<Utc>>,
    #[serde(default)]
    waiting_message_id: Option<String>,
    #[serde(default)]
    notified_message_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingPhone {
    phone: String,
    expires_at: DateTime<Utc>,
}

pub struct AssistantStore {
    path: PathBuf,
    inner: RwLock<AssistantFile>,
}

pub fn store_path(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("personal_assistant.json")
}

impl AssistantStore {
    pub fn load(path: PathBuf) -> Result<Self, AppError> {
        let file = match std::fs::read_to_string(&path) {
            Ok(contents) if contents.trim().is_empty() => AssistantFile::default(),
            Ok(contents) => serde_json::from_str(&contents).map_err(|error| {
                tracing::error!(error = %error, path = %path.display(), "Personal assistant store is invalid");
                AppError::StorageFailed
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => AssistantFile::default(),
            Err(error) => {
                tracing::error!(error = %error, path = %path.display(), "Personal assistant store could not be read");
                return Err(AppError::StorageFailed);
            }
        };
        Ok(Self {
            path,
            inner: RwLock::new(file),
        })
    }

    pub async fn record(
        &self,
        message: PersonalMessage,
        now: DateTime<Utc>,
        history: Duration,
        silence: Duration,
    ) -> Result<(), AppError> {
        let text = message.text.trim();
        if text.is_empty() || message.message_id.trim().is_empty() {
            return Ok(());
        }
        let mut file = self.inner.write().await;
        let changed = apply_message(&mut file.chats, &message, text, now, history, silence);
        if changed {
            persist(&self.path, &file)?;
        }
        Ok(())
    }

    pub async fn take_due(
        &self,
        now: DateTime<Utc>,
        history: Duration,
    ) -> Result<Vec<DueChat>, AppError> {
        let mut file = self.inner.write().await;
        let mut due = Vec::new();
        let mut changed = false;
        file.chats.retain_mut(|chat| {
            let before = chat.messages.len();
            prune(chat, now, history);
            if chat.messages.len() != before {
                changed = true;
            }
            if chat.messages.is_empty() {
                changed = true;
                return false;
            }
            let Some(fire_at) = chat.fire_at else {
                return true;
            };
            if fire_at > now {
                return true;
            }
            let waiting = chat.waiting_message_id.clone();
            if waiting.is_some() && waiting == chat.notified_message_id {
                chat.fire_at = None;
                changed = true;
                return true;
            }
            due.push(DueChat {
                chat_id: chat.chat_id.clone(),
                sender_phone: chat.phone.clone(),
                sender_name: chat.sender_name.clone(),
                messages: chat.messages.clone(),
            });
            chat.notified_message_id = waiting;
            chat.fire_at = None;
            changed = true;
            true
        });
        if changed {
            persist(&self.path, &file)?;
        }
        Ok(due)
    }

    pub async fn history_for_phone(
        &self,
        phone: &str,
        now: DateTime<Utc>,
        history: Duration,
    ) -> Result<Vec<HistoryMessage>, AppError> {
        let mut file = self.inner.write().await;
        let mut changed = false;
        let mut found = Vec::new();
        file.chats.retain_mut(|chat| {
            let before = chat.messages.len();
            prune(chat, now, history);
            if chat.messages.len() != before {
                changed = true;
            }
            if chat.messages.is_empty() {
                changed = true;
                return false;
            }
            if chat.phone.as_deref() == Some(phone) {
                found = chat.messages.clone();
            }
            true
        });
        if changed {
            persist(&self.path, &file)?;
        }
        Ok(found)
    }

    pub async fn arm(
        &self,
        phone: String,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Result<(), AppError> {
        let Some(expires_at) = now.checked_add_signed(ttl) else {
            return Err(AppError::InvalidRequest("Assistant wait is too long"));
        };
        let mut file = self.inner.write().await;
        file.pending
            .retain(|pending| pending.phone != phone && pending.expires_at > now);
        file.pending.push(PendingPhone { phone, expires_at });
        persist(&self.path, &file)
    }

    pub async fn is_pending(&self, phone: &str, now: DateTime<Utc>) -> Result<bool, AppError> {
        Ok(self.pending_contact(phone, now).await?.is_some())
    }

    pub async fn pending_contact(
        &self,
        phone: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<PendingContact>, AppError> {
        let mut file = self.inner.write().await;
        let before = file.pending.len();
        file.pending.retain(|pending| pending.expires_at > now);
        let pending = file.pending.iter().any(|pending| pending.phone == phone);
        if file.pending.len() != before {
            persist(&self.path, &file)?;
        }
        if !pending {
            return Ok(None);
        }
        let name = file
            .chats
            .iter()
            .find(|chat| chat.phone.as_deref() == Some(phone))
            .map(|chat| chat.sender_name.clone())
            .unwrap_or_default();
        Ok(Some(PendingContact { name }))
    }

    pub async fn clear_pending(&self, phone: &str) -> Result<bool, AppError> {
        let mut file = self.inner.write().await;
        let before = file.pending.len();
        file.pending.retain(|pending| pending.phone != phone);
        let removed = file.pending.len() != before;
        if removed {
            persist(&self.path, &file)?;
        }
        Ok(removed)
    }
}

fn apply_message(
    chats: &mut Vec<ChatRecord>,
    message: &PersonalMessage,
    text: &str,
    now: DateTime<Utc>,
    history: Duration,
    silence: Duration,
) -> bool {
    let (mut matched, mut rest): (Vec<ChatRecord>, Vec<ChatRecord>) =
        std::mem::take(chats).into_iter().partition(|chat| {
            chat.chat_id == message.chat_id
                || message
                    .phone
                    .as_ref()
                    .is_some_and(|phone| chat.phone.as_ref() == Some(phone))
        });
    if matched.iter().any(|chat| {
        chat.messages
            .iter()
            .any(|stored| stored.message_id == message.message_id)
    }) {
        rest.append(&mut matched);
        *chats = rest;
        return false;
    }

    let mut chat = matched.pop().unwrap_or_else(|| ChatRecord {
        chat_id: message.chat_id.clone(),
        phone: message.phone.clone(),
        sender_name: String::new(),
        messages: Vec::new(),
        fire_at: None,
        waiting_message_id: None,
        notified_message_id: None,
    });
    for other in matched {
        chat.messages.extend(other.messages);
        if chat.phone.is_none() {
            chat.phone = other.phone;
        }
        if chat.sender_name.is_empty() {
            chat.sender_name = other.sender_name;
        }
    }
    chat.chat_id = message.chat_id.clone();
    if message.phone.is_some() {
        chat.phone = message.phone.clone();
    }
    if !message.from_me && !message.sender_name.trim().is_empty() {
        chat.sender_name = message.sender_name.trim().to_owned();
    }
    chat.messages.push(HistoryMessage {
        message_id: message.message_id.clone(),
        from_me: message.from_me,
        sender_name: message.sender_name.trim().to_owned(),
        text: text.to_owned(),
        timestamp: message.at,
    });
    prune(&mut chat, now, history);
    schedule(&mut chat, silence);
    let keep = !chat.messages.is_empty();
    if keep {
        rest.push(chat);
    }
    *chats = rest;
    true
}

fn prune(chat: &mut ChatRecord, now: DateTime<Utc>, history: Duration) {
    let cutoff = now
        .checked_sub_signed(history)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    chat.messages.retain(|message| message.timestamp >= cutoff);
    let mut seen = HashSet::new();
    chat.messages
        .retain(|message| seen.insert(message.message_id.clone()));
    chat.messages.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.message_id.cmp(&right.message_id))
    });
    if chat.waiting_message_id.as_ref().is_some_and(|id| {
        !chat
            .messages
            .iter()
            .any(|message| &message.message_id == id)
    }) {
        chat.waiting_message_id = None;
        chat.fire_at = None;
    }
}

fn schedule(chat: &mut ChatRecord, silence: Duration) {
    let last_theirs = chat.messages.iter().rev().find(|message| !message.from_me);
    let last_mine = chat.messages.iter().rev().find(|message| message.from_me);
    let Some(theirs) = last_theirs else {
        chat.fire_at = None;
        chat.waiting_message_id = None;
        return;
    };
    if last_mine.is_some_and(|mine| mine.timestamp >= theirs.timestamp) {
        chat.fire_at = None;
        chat.waiting_message_id = None;
        return;
    }
    if chat.notified_message_id.as_deref() == Some(theirs.message_id.as_str()) {
        chat.fire_at = None;
        chat.waiting_message_id = Some(theirs.message_id.clone());
        return;
    }
    chat.fire_at = Some(
        theirs
            .timestamp
            .checked_add_signed(silence)
            .unwrap_or(theirs.timestamp),
    );
    chat.waiting_message_id = Some(theirs.message_id.clone());
}

fn persist(path: &Path, file: &AssistantFile) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            tracing::error!(error = %error, path = %path.display(), "Failed to create personal assistant directory");
            AppError::StorageFailed
        })?;
    }
    let json = serde_json::to_vec_pretty(file).map_err(|error| {
        tracing::error!(error = %error, "Failed to serialize personal assistant store");
        AppError::StorageFailed
    })?;
    let temp_path = path.with_extension("json.tmp");
    std::fs::write(&temp_path, json).map_err(|error| {
        tracing::error!(error = %error, path = %temp_path.display(), "Failed to write personal assistant store");
        AppError::StorageFailed
    })?;
    std::fs::rename(&temp_path, path).map_err(|error| {
        tracing::error!(error = %error, path = %path.display(), "Failed to replace personal assistant store");
        let _ = std::fs::remove_file(&temp_path);
        AppError::StorageFailed
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn clock() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("timestamp")
    }

    fn temp_path() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "whatsapp-personal-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn message(
        id: &str,
        from_me: bool,
        name: &str,
        text: &str,
        at: DateTime<Utc>,
    ) -> PersonalMessage {
        PersonalMessage {
            chat_id: "5551888888888@s.whatsapp.net".to_owned(),
            phone: Some("5551888888888".to_owned()),
            sender_name: name.to_owned(),
            message_id: id.to_owned(),
            from_me,
            text: text.to_owned(),
            at,
        }
    }

    async fn store() -> (AssistantStore, PathBuf) {
        let path = temp_path();
        let store = AssistantStore::load(path.clone()).expect("load");
        (store, path)
    }

    #[test]
    fn store_path_sits_beside_the_personal_database() {
        assert_eq!(
            store_path(Path::new("./data/whatsapp-personal.db")),
            PathBuf::from("./data/personal_assistant.json")
        );
    }

    #[tokio::test]
    async fn a_message_from_me_does_not_schedule_a_nudge() {
        let (store, path) = store().await;
        let now = clock();
        store
            .record(
                message("mine", true, "Leonardo", "já te respondo", now),
                now,
                Duration::hours(24),
                Duration::minutes(15),
            )
            .await
            .expect("record");
        assert!(
            store
                .take_due(now + Duration::hours(1), Duration::hours(24))
                .await
                .expect("due")
                .is_empty()
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn silence_fires_once_with_only_the_last_24_hours() {
        let (store, path) = store().await;
        let now = clock();
        let history = Duration::hours(24);
        let silence = Duration::minutes(15);
        store
            .record(
                message(
                    "old",
                    false,
                    "Ana",
                    "mensagem de ontem",
                    now - Duration::hours(25),
                ),
                now,
                history,
                silence,
            )
            .await
            .expect("old");
        store
            .record(
                message("mine", true, "Leonardo", "te retorno já", now),
                now,
                history,
                silence,
            )
            .await
            .expect("mine");
        store
            .record(
                message(
                    "new",
                    false,
                    "Ana",
                    "consegue falar agora?",
                    now + Duration::minutes(10),
                ),
                now + Duration::minutes(10),
                history,
                silence,
            )
            .await
            .expect("new");

        assert!(
            store
                .take_due(now + Duration::minutes(20), history)
                .await
                .expect("early")
                .is_empty()
        );
        let due = store
            .take_due(now + Duration::minutes(25), history)
            .await
            .expect("due");
        assert_eq!(due.len(), 1);
        let texts: Vec<_> = due[0]
            .messages
            .iter()
            .map(|message| message.text.as_str())
            .collect();
        assert_eq!(texts, vec!["te retorno já", "consegue falar agora?"]);
        assert!(
            !due[0]
                .messages
                .iter()
                .any(|message| message.message_id == "old")
        );
        assert!(
            store
                .take_due(now + Duration::minutes(30), history)
                .await
                .expect("again")
                .is_empty()
        );

        let reloaded = AssistantStore::load(path.clone()).expect("reload");
        let saved = reloaded
            .history_for_phone("5551888888888", now + Duration::minutes(30), history)
            .await
            .expect("history");
        assert!(saved.iter().all(|message| message.message_id != "old"));
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn an_owner_reply_cancels_the_timer() {
        let (store, path) = store().await;
        let now = clock();
        store
            .record(
                message("theirs", false, "Ana", "oi", now),
                now,
                Duration::hours(24),
                Duration::minutes(15),
            )
            .await
            .expect("theirs");
        store
            .record(
                message("mine", true, "Leonardo", "oi", now + Duration::minutes(1)),
                now + Duration::minutes(1),
                Duration::hours(24),
                Duration::minutes(15),
            )
            .await
            .expect("mine");
        assert!(
            store
                .take_due(now + Duration::minutes(20), Duration::hours(24))
                .await
                .expect("due")
                .is_empty()
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_new_inbound_restarts_the_silence() {
        let (store, path) = store().await;
        let now = clock();
        let history = Duration::hours(24);
        let silence = Duration::minutes(15);
        store
            .record(
                message("a", false, "Ana", "primeiro", now),
                now,
                history,
                silence,
            )
            .await
            .expect("first");
        store
            .record(
                message("b", false, "Ana", "segundo", now + Duration::minutes(10)),
                now + Duration::minutes(10),
                history,
                silence,
            )
            .await
            .expect("second");
        assert!(
            store
                .take_due(now + Duration::minutes(15), history)
                .await
                .expect("not yet")
                .is_empty()
        );
        let due = store
            .take_due(now + Duration::minutes(25), history)
            .await
            .expect("due");
        assert_eq!(due.len(), 1);
        assert_eq!(
            due[0]
                .messages
                .last()
                .map(|message| message.message_id.as_str()),
            Some("b")
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn recording_a_personal_message_does_not_arm_a_divert() {
        let (store, path) = store().await;
        let now = clock();
        store
            .record(
                message("a", false, "Ana", "oi", now),
                now,
                Duration::hours(24),
                Duration::minutes(15),
            )
            .await
            .expect("record");
        assert!(
            !store
                .is_pending("5551888888888", now)
                .await
                .expect("pending")
        );
        store
            .arm("5551888888888".to_owned(), now, Duration::hours(24))
            .await
            .expect("arm");
        assert!(store.is_pending("5551888888888", now).await.expect("armed"));
        assert!(store.clear_pending("5551888888888").await.expect("clear"));
        assert!(
            !store
                .is_pending("5551888888888", now + Duration::minutes(1))
                .await
                .expect("cleared")
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn a_pending_phone_expires() {
        let (store, path) = store().await;
        let now = clock();
        store
            .arm("5551888888888".to_owned(), now, Duration::hours(24))
            .await
            .expect("arm");
        assert!(
            !store
                .is_pending("5551888888888", now + Duration::hours(24))
                .await
                .expect("expired")
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn the_timer_survives_a_restart() {
        let (store, path) = store().await;
        let now = clock();
        store
            .record(
                message("a", false, "Ana", "preciso falar", now),
                now,
                Duration::hours(24),
                Duration::minutes(15),
            )
            .await
            .expect("record");
        drop(store);
        let reloaded = AssistantStore::load(path.clone()).expect("reload");
        let due = reloaded
            .take_due(now + Duration::minutes(15), Duration::hours(24))
            .await
            .expect("due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].sender_phone.as_deref(), Some("5551888888888"));
        assert_eq!(due[0].messages[0].text, "preciso falar");
        let _ = std::fs::remove_file(path);
    }
}
