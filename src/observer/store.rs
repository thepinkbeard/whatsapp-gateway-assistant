use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::error::AppError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observer {
    pub group_id: String,
    pub url: String,
    pub bearer_token: String,
}

#[derive(Default, Serialize, Deserialize)]
struct ObserverFile {
    observers: Vec<Observer>,
}

pub struct ObserverStore {
    path: PathBuf,
    observers: RwLock<HashMap<String, Observer>>,
}

pub fn observer_store_path(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("group_observers.json")
}

impl ObserverStore {
    pub fn load(path: PathBuf) -> io::Result<Self> {
        let observers = match std::fs::read_to_string(&path) {
            Ok(contents) if contents.trim().is_empty() => HashMap::new(),
            Ok(contents) => {
                let file: ObserverFile = serde_json::from_str(&contents)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                file.observers
                    .into_iter()
                    .map(|observer| (observer.group_id.clone(), observer))
                    .collect()
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error),
        };

        Ok(Self {
            path,
            observers: RwLock::new(observers),
        })
    }

    pub async fn get(&self, group_id: &str) -> Option<Observer> {
        self.observers.read().await.get(group_id).cloned()
    }

    pub async fn list(&self) -> Vec<Observer> {
        let mut observers: Vec<_> = self.observers.read().await.values().cloned().collect();
        observers.sort_by(|left, right| left.group_id.cmp(&right.group_id));
        observers
    }

    pub async fn upsert(&self, observer: Observer) -> Result<Observer, AppError> {
        let mut observers = self.observers.write().await;
        observers.insert(observer.group_id.clone(), observer.clone());
        persist(&self.path, &observers)?;
        Ok(observer)
    }

    pub async fn remove(&self, group_id: &str) -> Result<Observer, AppError> {
        let mut observers = self.observers.write().await;
        let observer = observers
            .remove(group_id)
            .ok_or(AppError::ObserverNotFound)?;
        persist(&self.path, &observers)?;
        Ok(observer)
    }
}

fn persist(path: &Path, observers: &HashMap<String, Observer>) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            tracing::error!(error = %error, path = %path.display(), "Failed to create observer store directory");
            AppError::StorageFailed
        })?;
    }

    let file = ObserverFile {
        observers: observers.values().cloned().collect(),
    };
    let json = serde_json::to_vec_pretty(&file).map_err(|error| {
        tracing::error!(error = %error, "Failed to serialize observer store");
        AppError::StorageFailed
    })?;
    let temp_path = path.with_extension("json.tmp");
    std::fs::write(&temp_path, json).map_err(|error| {
        tracing::error!(error = %error, path = %temp_path.display(), "Failed to write observer store");
        AppError::StorageFailed
    })?;
    std::fs::rename(&temp_path, path).map_err(|error| {
        tracing::error!(error = %error, path = %path.display(), "Failed to replace observer store");
        let _ = std::fs::remove_file(&temp_path);
        AppError::StorageFailed
    })?;
    Ok(())
}

pub fn mask_bearer_token(token: &str) -> String {
    if token.len() <= 4 {
        return "*".repeat(token.len());
    }
    format!(
        "{}{}",
        "*".repeat(token.len().saturating_sub(4)),
        &token[token.len() - 4..]
    )
}

#[cfg(test)]
mod tests {
    use super::{Observer, ObserverStore, mask_bearer_token};

    fn temp_store_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "whatsapp-gateway-{name}-{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ))
    }

    #[test]
    fn observer_store_path_sits_beside_the_session_database() {
        assert_eq!(
            super::observer_store_path(std::path::Path::new("./data/whatsapp.db")),
            std::path::PathBuf::from("./data/group_observers.json")
        );
    }

    #[test]
    fn masks_bearer_token_keeping_last_four_characters() {
        assert_eq!(mask_bearer_token("abcd"), "****");
        assert_eq!(mask_bearer_token("secret-token"), "********oken");
        assert_eq!(mask_bearer_token("ab"), "**");
    }

    #[tokio::test]
    async fn persists_upserts_and_removals() {
        let path = temp_store_path("observers");
        let store = ObserverStore::load(path.clone()).expect("load empty");
        let observer = Observer {
            group_id: "120363021033254949@g.us".to_owned(),
            url: "https://example.com/hooks/whatsapp".to_owned(),
            bearer_token: "secret-token".to_owned(),
        };

        store.upsert(observer.clone()).await.expect("upsert");
        let listed = store.list().await;
        assert_eq!(listed, vec![observer.clone()]);

        let reloaded = ObserverStore::load(path.clone()).expect("reload");
        assert_eq!(reloaded.list().await, vec![observer.clone()]);

        store.remove(&observer.group_id).await.expect("remove");
        assert!(store.list().await.is_empty());
        let _ = std::fs::remove_file(path);
    }
}
