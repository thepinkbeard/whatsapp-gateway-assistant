use std::{
    io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::{error::AppError, observer::InboundMessagePayload};

const GATEWAY_ID_TTL: Duration = Duration::hours(48);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GatewaySend {
    id: String,
    at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HeldMessage {
    payload: InboundMessagePayload,
    held_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HumanChat {
    phone: String,
    human_since: DateTime<Utc>,
    #[serde(default)]
    held: Vec<HeldMessage>,
}

#[derive(Default, Serialize, Deserialize)]
struct TakeoverFile {
    #[serde(default)]
    chats: Vec<HumanChat>,
    #[serde(default)]
    gateway_sends: Vec<GatewaySend>,
}

pub struct TakeoverStore {
    path: PathBuf,
    inner: RwLock<TakeoverFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HumanModeChat {
    pub phone: String,
    pub human_since: DateTime<Utc>,
    pub held_count: usize,
    pub oldest_held_at: Option<DateTime<Utc>>,
}

pub fn store_path(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("human_takeover.json")
}

impl TakeoverStore {
    pub fn load(path: PathBuf) -> Result<Self, AppError> {
        let file = match std::fs::read_to_string(&path) {
            Ok(contents) if contents.trim().is_empty() => TakeoverFile::default(),
            Ok(contents) => serde_json::from_str(&contents).map_err(|error| {
                tracing::error!(error = %error, path = %path.display(), "Human takeover store is invalid");
                AppError::StorageFailed
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => TakeoverFile::default(),
            Err(error) => {
                tracing::error!(error = %error, path = %path.display(), "Human takeover store could not be read");
                return Err(AppError::StorageFailed);
            }
        };
        Ok(Self {
            path,
            inner: RwLock::new(file),
        })
    }

    pub async fn remember_gateway_send(
        &self,
        message_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), AppError> {
        let message_id = message_id.trim();
        if message_id.is_empty() {
            return Ok(());
        }
        let mut file = self.inner.write().await;
        prune_gateway_sends(&mut file, now);
        if file.gateway_sends.iter().any(|sent| sent.id == message_id) {
            return Ok(());
        }
        file.gateway_sends.push(GatewaySend {
            id: message_id.to_owned(),
            at: now,
        });
        persist(&self.path, &file)
    }

    pub async fn is_gateway_send(&self, message_id: &str, now: DateTime<Utc>) -> bool {
        let mut file = self.inner.write().await;
        let before = file.gateway_sends.len();
        prune_gateway_sends(&mut file, now);
        let found = file.gateway_sends.iter().any(|sent| sent.id == message_id);
        if file.gateway_sends.len() != before {
            let _ = persist(&self.path, &file);
        }
        found
    }

    pub async fn enter_human_mode(&self, phone: &str, now: DateTime<Utc>) -> Result<(), AppError> {
        let mut file = self.inner.write().await;
        if let Some(chat) = file.chats.iter_mut().find(|chat| chat.phone == phone) {
            chat.human_since = now;
            chat.held.clear();
        } else {
            file.chats.push(HumanChat {
                phone: phone.to_owned(),
                human_since: now,
                held: Vec::new(),
            });
        }
        persist(&self.path, &file)
    }

    /// Any outgoing message answers the pending patient turn. Human mode stays.
    pub async fn note_outgoing(&self, phone: &str) -> Result<(), AppError> {
        let mut file = self.inner.write().await;
        let Some(chat) = file.chats.iter_mut().find(|chat| chat.phone == phone) else {
            return Ok(());
        };
        if chat.held.is_empty() {
            return Ok(());
        }
        chat.held.clear();
        persist(&self.path, &file)
    }

    pub async fn is_human_mode(&self, phone: &str) -> bool {
        self.inner
            .read()
            .await
            .chats
            .iter()
            .any(|chat| chat.phone == phone)
    }

    pub async fn hold_inbound(
        &self,
        phone: &str,
        payload: InboundMessagePayload,
        now: DateTime<Utc>,
    ) -> Result<(), AppError> {
        let mut file = self.inner.write().await;
        let Some(chat) = file.chats.iter_mut().find(|chat| chat.phone == phone) else {
            return Ok(());
        };
        if chat
            .held
            .iter()
            .any(|held| held.payload.message_id == payload.message_id)
        {
            return Ok(());
        }
        chat.held.push(HeldMessage {
            payload,
            held_at: now,
        });
        persist(&self.path, &file)
    }

    pub async fn clear_human_mode(
        &self,
        phone: &str,
    ) -> Result<Vec<InboundMessagePayload>, AppError> {
        let mut file = self.inner.write().await;
        let Some(index) = file.chats.iter().position(|chat| chat.phone == phone) else {
            return Ok(Vec::new());
        };
        let chat = file.chats.remove(index);
        persist(&self.path, &file)?;
        Ok(chat.held.into_iter().map(|held| held.payload).collect())
    }

    pub async fn take_timed_out(
        &self,
        now: DateTime<Utc>,
        timeout: Duration,
    ) -> Result<Vec<(String, Vec<InboundMessagePayload>)>, AppError> {
        let mut file = self.inner.write().await;
        let mut due = Vec::new();
        file.chats.retain(|chat| {
            let Some(oldest) = chat.held.iter().map(|held| held.held_at).min() else {
                return true;
            };
            if now.signed_duration_since(oldest) > timeout {
                due.push((
                    chat.phone.clone(),
                    chat.held
                        .iter()
                        .map(|held| held.payload.clone().with_human_timeout_marker())
                        .collect(),
                ));
                false
            } else {
                true
            }
        });
        if !due.is_empty() {
            persist(&self.path, &file)?;
        }
        Ok(due)
    }

    pub async fn list_human_mode(&self) -> Vec<HumanModeChat> {
        let mut chats: Vec<_> = self
            .inner
            .read()
            .await
            .chats
            .iter()
            .map(|chat| HumanModeChat {
                phone: chat.phone.clone(),
                human_since: chat.human_since,
                held_count: chat.held.len(),
                oldest_held_at: chat.held.iter().map(|held| held.held_at).min(),
            })
            .collect();
        chats.sort_by(|left, right| left.phone.cmp(&right.phone));
        chats
    }
}

fn prune_gateway_sends(file: &mut TakeoverFile, now: DateTime<Utc>) {
    file.gateway_sends
        .retain(|sent| now.signed_duration_since(sent.at) <= GATEWAY_ID_TTL);
}

fn persist(path: &Path, file: &TakeoverFile) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            tracing::error!(error = %error, path = %path.display(), "Failed to create human takeover directory");
            AppError::StorageFailed
        })?;
    }
    let json = serde_json::to_vec_pretty(file).map_err(|error| {
        tracing::error!(error = %error, "Failed to serialize human takeover store");
        AppError::StorageFailed
    })?;
    let temp_path = path.with_extension("json.tmp");
    std::fs::write(&temp_path, json).map_err(|error| {
        tracing::error!(error = %error, path = %temp_path.display(), "Failed to write human takeover store");
        AppError::StorageFailed
    })?;
    std::fs::rename(&temp_path, path).map_err(|error| {
        tracing::error!(error = %error, path = %path.display(), "Failed to replace human takeover store");
        let _ = std::fs::remove_file(&temp_path);
        AppError::StorageFailed
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::build_inbound_payload;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn clock() -> DateTime<Utc> {
        DateTime::from_timestamp(1_767_225_600, 0).expect("timestamp")
    }

    fn temp_path() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "whatsapp-gateway-takeover-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn payload(id: &str, phone: &str) -> InboundMessagePayload {
        build_inbound_payload(
            id.to_owned(),
            false,
            format!("{phone}@s.whatsapp.net"),
            format!("{phone}@s.whatsapp.net"),
            Some(phone.to_owned()),
            "Paciente".to_owned(),
            "oi".to_owned(),
            clock().to_rfc3339(),
        )
    }

    #[tokio::test]
    async fn persists_human_mode_held_messages_and_gateway_ids() {
        let path = temp_path();
        let store = TakeoverStore::load(path.clone()).expect("load");
        let now = clock();
        store
            .remember_gateway_send("API1", now)
            .await
            .expect("remember");
        store
            .enter_human_mode("5551999999999", now)
            .await
            .expect("human");
        store
            .hold_inbound("5551999999999", payload("IN1", "5551999999999"), now)
            .await
            .expect("hold");

        let reloaded = TakeoverStore::load(path.clone()).expect("reload");
        assert!(reloaded.is_gateway_send("API1", now).await);
        assert!(reloaded.is_human_mode("5551999999999").await);
        let listed = reloaded.list_human_mode().await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].held_count, 1);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn human_send_after_timeout_reenters_human_mode() {
        let path = temp_path();
        let store = TakeoverStore::load(path.clone()).expect("load");
        let now = clock();
        store
            .enter_human_mode("5551999999999", now)
            .await
            .expect("human");
        store
            .hold_inbound("5551999999999", payload("IN1", "5551999999999"), now)
            .await
            .expect("hold");
        let due = store
            .take_timed_out(now + Duration::minutes(31), Duration::minutes(30))
            .await
            .expect("timeout");
        assert_eq!(due.len(), 1);
        assert!(!store.is_human_mode("5551999999999").await);

        store
            .enter_human_mode("5551999999999", now + Duration::minutes(32))
            .await
            .expect("reenter");
        assert!(store.is_human_mode("5551999999999").await);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn timeout_releases_held_messages_with_resume_marker() {
        let path = temp_path();
        let store = TakeoverStore::load(path.clone()).expect("load");
        let now = clock();
        store
            .enter_human_mode("5551999999999", now)
            .await
            .expect("human");
        store
            .hold_inbound("5551999999999", payload("IN1", "5551999999999"), now)
            .await
            .expect("hold");
        store
            .hold_inbound(
                "5551999999999",
                payload("IN2", "5551999999999"),
                now + Duration::minutes(5),
            )
            .await
            .expect("hold 2");

        let still_waiting = store
            .take_timed_out(now + Duration::minutes(30), Duration::minutes(30))
            .await
            .expect("exact 30");
        assert!(still_waiting.is_empty());

        let due = store
            .take_timed_out(
                now + Duration::minutes(30) + Duration::seconds(1),
                Duration::minutes(30),
            )
            .await
            .expect("timeout");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, "5551999999999");
        assert_eq!(due[0].1.len(), 2);
        assert!(
            due[0]
                .1
                .iter()
                .all(|payload| payload.resumed_after_human_timeout)
        );
        assert!(!store.is_human_mode("5551999999999").await);
        let _ = std::fs::remove_file(path);
    }
}
