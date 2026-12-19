use std::{
    io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::error::AppError;

#[derive(Default, Serialize, Deserialize)]
struct CheckinFile {
    pending: Vec<PendingPhone>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PendingPhone {
    phone: String,
    expires_at: DateTime<Utc>,
}

pub struct CheckinStore {
    path: PathBuf,
    inner: RwLock<CheckinFile>,
}

pub fn store_path(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("checkin.json")
}

impl CheckinStore {
    pub fn load(path: PathBuf) -> Result<Self, AppError> {
        let file = match std::fs::read_to_string(&path) {
            Ok(contents) if contents.trim().is_empty() => CheckinFile::default(),
            Ok(contents) => serde_json::from_str(&contents).map_err(|error| {
                tracing::error!(error = %error, path = %path.display(), "Check-in store is invalid");
                AppError::StorageFailed
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => CheckinFile::default(),
            Err(error) => {
                tracing::error!(error = %error, path = %path.display(), "Check-in store could not be read");
                return Err(AppError::StorageFailed);
            }
        };
        Ok(Self {
            path,
            inner: RwLock::new(file),
        })
    }

    pub async fn arm(
        &self,
        phone: String,
        now: DateTime<Utc>,
        ttl: Duration,
    ) -> Result<(), AppError> {
        let Some(expires_at) = now.checked_add_signed(ttl) else {
            return Err(AppError::InvalidRequest("Check-in wait is too long"));
        };
        let mut file = self.inner.write().await;
        file.pending
            .retain(|pending| pending.phone != phone && pending.expires_at > now);
        file.pending.push(PendingPhone { phone, expires_at });
        persist(&self.path, &file)
    }

    pub async fn is_pending(&self, phone: &str, now: DateTime<Utc>) -> Result<bool, AppError> {
        let mut file = self.inner.write().await;
        let before = file.pending.len();
        file.pending.retain(|pending| pending.expires_at > now);
        let pending = file.pending.iter().any(|pending| pending.phone == phone);
        if file.pending.len() != before {
            persist(&self.path, &file)?;
        }
        Ok(pending)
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

fn persist(path: &Path, file: &CheckinFile) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            tracing::error!(error = %error, path = %path.display(), "Failed to create check-in directory");
            AppError::StorageFailed
        })?;
    }
    let json = serde_json::to_vec_pretty(file).map_err(|error| {
        tracing::error!(error = %error, "Failed to serialize check-in store");
        AppError::StorageFailed
    })?;
    let temp_path = path.with_extension("json.tmp");
    std::fs::write(&temp_path, json).map_err(|error| {
        tracing::error!(error = %error, path = %temp_path.display(), "Failed to write check-in store");
        AppError::StorageFailed
    })?;
    std::fs::rename(&temp_path, path).map_err(|error| {
        tracing::error!(error = %error, path = %path.display(), "Failed to replace check-in store");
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
            "whatsapp-checkin-{}-{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn store_path_sits_beside_the_primary_database() {
        assert_eq!(
            store_path(Path::new("./data/whatsapp.db")),
            PathBuf::from("./data/checkin.json")
        );
    }

    #[tokio::test]
    async fn several_replies_stay_armed_until_ttl_or_close() {
        let path = temp_path();
        let store = CheckinStore::load(path.clone()).expect("load");
        let now = clock();
        store
            .arm("5551888888888".to_owned(), now, Duration::hours(24))
            .await
            .expect("arm");
        assert!(store.is_pending("5551888888888", now).await.expect("armed"));
        assert!(
            store
                .is_pending("5551888888888", now + Duration::hours(1))
                .await
                .expect("still armed")
        );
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
        let path = temp_path();
        let store = CheckinStore::load(path.clone()).expect("load");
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
}
