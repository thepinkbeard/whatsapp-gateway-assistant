//! Recent WhatsApp messages, kept so a bot can read a whole conversation
//! instead of one isolated message. The window is `HISTORY_RETENTION_HOURS`
//! (default 24). Older rows are deleted.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration as StdDuration,
};

use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use whatsapp_rust::prelude::{Jid, MessageContext, wa};
use whatsapp_rust::wacore_binary::JidExt;

use crate::{
    error::AppError,
    inbound_media::{MediaMeta, StoredMedia, extract_media},
    observer::{
        message_text, phone_from_jids, quoted_stanza_id, resolve_sender_phone,
        unwrap_inbound_message,
    },
    whatsapp::service::normalize_phone,
};

/// Default retention when `HISTORY_RETENTION_HOURS` is unset. Matches
/// [`crate::config::DEFAULT_HISTORY_RETENTION_HOURS`].
#[cfg(test)]
pub const DEFAULT_RETENTION: Duration = Duration::hours(24);
pub const DEFAULT_LIMIT: usize = 30;
pub const MAX_LIMIT: usize = 200;
const PRUNE_EVERY: StdDuration = StdDuration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Account {
    /// The Preto no Branco session, which sends and receives.
    Primary,
    /// The personal WhatsApp session of the account owner.
    Personal,
}

impl Account {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Personal => "personal",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "primary" => Some(Self::Primary),
            "personal" => Some(Self::Personal),
            _ => None,
        }
    }
}

/// Which session a lookup reads. `None` reads both.
pub fn parse_account(value: Option<&str>) -> Result<Option<Account>, AppError> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some("all") => Ok(None),
        Some(value) => Account::parse(value)
            .map(Some)
            .ok_or(AppError::InvalidRequest(
                "account must be primary, personal or all",
            )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMessage {
    pub account: Account,
    pub message_id: String,
    pub chat_id: String,
    /// Direct chat: the other person's phone when known. For outbound (`from_me`)
    /// DMs on `@lid` chats this may be `None` until a LID↔PN mapping resolves —
    /// never the account owner's number. Group: the sender's phone.
    pub phone: Option<String>,
    pub is_group: bool,
    pub from_me: bool,
    pub sender_name: Option<String>,
    /// Group subject or contact push name when known. Kept on the chats table
    /// so `list_recent_chats` can filter by name without re-querying WhatsApp.
    pub chat_name: Option<String>,
    pub kind: &'static str,
    pub text: String,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredMessage {
    pub account: Account,
    pub message_id: String,
    pub chat_id: String,
    pub phone: Option<String>,
    pub is_group: bool,
    pub from_me: bool,
    pub sender_name: Option<String>,
    pub kind: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
    pub has_media: bool,
    pub media_type: Option<String>,
    pub filename: Option<String>,
    pub mimetype: Option<String>,
    pub size: Option<u64>,
}

impl StoredMessage {
    fn apply_media(&mut self, meta: MediaMeta) {
        self.has_media = meta.has_media;
        self.media_type = meta.media_type;
        self.filename = meta.filename;
        self.mimetype = meta.mimetype;
        self.size = meta.size;
    }
}

/// One conversation that had traffic inside the retention window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredChat {
    pub account: Account,
    /// Direct chat: normalized peer phone when known (same form
    /// `get_recent_messages` accepts). An `@lid` DM whose peer phone could not
    /// be derived from inbound traffic is identified by its `@lid` chat id.
    /// Group: the `@g.us` chat id.
    pub id: String,
    /// Group subject or contact push name when the gateway has seen one.
    /// `null` when only outbound traffic was stored, or a group subject lookup
    /// has not succeeded yet — the chat still appears, just without a title.
    /// For DMs, a fallback title never comes from a `from_me` sender name.
    pub name: Option<String>,
    pub is_group: bool,
    pub timestamp: DateTime<Utc>,
}

/// A conversation to read: a direct chat by peer phone, or any chat by its JID.
///
/// [`ChatFilter::Phone`] matches PN-addressed DM rows with that stored phone,
/// and every row of `@lid` DM chats whose effective peer phone (latest inbound
/// non-empty phone) equals it — including outbound rows in that chat.
/// Unresolved `@lid` chats are only reachable via [`ChatFilter::ChatId`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatFilter {
    Phone(String),
    ChatId(String),
}

impl ChatFilter {
    /// Accepts a phone (`+55 51 99999-9999`), a phone JID
    /// (`5551999999999@s.whatsapp.net`), a group or a LID JID.
    pub fn parse(value: &str) -> Result<Self, AppError> {
        let value = value.trim();
        if value.is_empty() {
            return Err(AppError::InvalidRequest("chat must not be empty"));
        }
        let Some((user, server)) = value.split_once('@') else {
            return normalize_phone(value).map(Self::Phone);
        };
        if server == "s.whatsapp.net" || server == "c.us" {
            let user = user.split([':', '.']).next().unwrap_or(user);
            return normalize_phone(user).map(Self::Phone);
        }
        let jid: Jid = value
            .parse()
            .map_err(|_| AppError::InvalidRequest("chat is not a valid phone or chat id"))?;
        Ok(Self::ChatId(jid.to_string()))
    }
}

pub struct MessageHistory {
    connection: Arc<Mutex<Connection>>,
    retention: Duration,
}

pub fn history_path(database_path: &Path) -> PathBuf {
    database_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("message_history.db")
}

impl MessageHistory {
    pub fn open(path: &Path, retention: StdDuration) -> Result<Self, AppError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                tracing::error!(error = %error, path = %path.display(), "Message history directory could not be created");
                AppError::StorageFailed
            })?;
        }
        let connection = Connection::open(path).map_err(|error| {
            tracing::error!(error = %error, path = %path.display(), "Message history could not be opened");
            AppError::StorageFailed
        })?;
        Self::with_connection(connection, chrono_retention(retention)?)
    }

    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self::in_memory_with_retention(DEFAULT_RETENTION)
    }

    #[cfg(test)]
    pub fn in_memory_with_retention(retention: Duration) -> Self {
        Self::with_connection(Connection::open_in_memory().unwrap(), retention).unwrap()
    }

    fn with_connection(connection: Connection, retention: Duration) -> Result<Self, AppError> {
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 CREATE TABLE IF NOT EXISTS messages (
                     account TEXT NOT NULL,
                     message_id TEXT NOT NULL,
                     chat_id TEXT NOT NULL,
                     phone TEXT,
                     is_group INTEGER NOT NULL,
                     from_me INTEGER NOT NULL,
                     sender_name TEXT,
                     kind TEXT NOT NULL,
                     text TEXT NOT NULL,
                     at_ms INTEGER NOT NULL,
                     PRIMARY KEY (account, message_id)
                 );
                 CREATE INDEX IF NOT EXISTS messages_by_phone ON messages (phone, at_ms);
                 CREATE INDEX IF NOT EXISTS messages_by_chat ON messages (chat_id, at_ms);
                 CREATE INDEX IF NOT EXISTS messages_by_time ON messages (at_ms);
                 CREATE TABLE IF NOT EXISTS chats (
                     account TEXT NOT NULL,
                     chat_id TEXT NOT NULL,
                     phone TEXT,
                     is_group INTEGER NOT NULL,
                     name TEXT,
                     last_at_ms INTEGER NOT NULL,
                     PRIMARY KEY (account, chat_id)
                 );
                 CREATE INDEX IF NOT EXISTS chats_by_time ON chats (last_at_ms);
                 CREATE TABLE IF NOT EXISTS media (
                     account TEXT NOT NULL,
                     message_id TEXT NOT NULL,
                     chat_id TEXT NOT NULL,
                     media_type TEXT NOT NULL,
                     filename TEXT,
                     mimetype TEXT,
                     size INTEGER,
                     direct_path TEXT,
                     media_key BLOB,
                     file_sha256 BLOB,
                     file_enc_sha256 BLOB,
                     file_length INTEGER,
                     at_ms INTEGER NOT NULL,
                     PRIMARY KEY (account, message_id)
                 );
                 CREATE INDEX IF NOT EXISTS media_by_time ON media (at_ms);",
            )
            .map_err(storage_error)?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            retention,
        })
    }

    fn cutoff(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        now - self.retention
    }

    fn cutoff_millis(&self, now: DateTime<Utc>) -> i64 {
        self.cutoff(now).timestamp_millis()
    }

    fn outside_retention(&self, at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        at < self.cutoff(now)
    }

    /// Stores a message and refreshes the conversation row. Ids already stored,
    /// and anything older than the retention window (history sync, clock skew),
    /// are ignored. A new `chat_name` fills a blank title; it never overwrites
    /// a title already kept for that chat.
    pub async fn record(&self, message: NewMessage, now: DateTime<Utc>) -> Result<(), AppError> {
        if message.message_id.trim().is_empty() || self.outside_retention(message.at, now) {
            return Ok(());
        }
        self.blocking(move |connection| {
            connection.execute(
                "INSERT OR IGNORE INTO messages
                     (account, message_id, chat_id, phone, is_group, from_me, sender_name, kind, text, at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    message.account.as_str(),
                    message.message_id,
                    message.chat_id,
                    message.phone,
                    message.is_group,
                    message.from_me,
                    message.sender_name,
                    message.kind,
                    message.text,
                    message.at.timestamp_millis(),
                ],
            )?;
            upsert_chat(connection, &message)?;
            Ok(())
        })
        .await
    }

    /// Test helper: writes the message row without touching `chats`, as in a
    /// database that already had traffic before that table existed.
    #[cfg(test)]
    async fn record_message_only(&self, message: NewMessage) -> Result<(), AppError> {
        self.blocking(move |connection| {
            connection.execute(
                "INSERT OR IGNORE INTO messages
                     (account, message_id, chat_id, phone, is_group, from_me, sender_name, kind, text, at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    message.account.as_str(),
                    message.message_id,
                    message.chat_id,
                    message.phone,
                    message.is_group,
                    message.from_me,
                    message.sender_name,
                    message.kind,
                    message.text,
                    message.at.timestamp_millis(),
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// One stored message by id, if it is still inside the retention window.
    pub async fn message_by_id(
        &self,
        account: Account,
        message_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<StoredMessage>, AppError> {
        let message_id = message_id.to_owned();
        let cutoff = self.cutoff_millis(now);
        self.blocking(move |connection| {
            let row = connection
                .query_row(
                    "SELECT account, message_id, chat_id, phone, is_group, from_me,
                            sender_name, kind, text, at_ms
                     FROM messages
                     WHERE account = ?1 AND message_id = ?2 AND at_ms >= ?3",
                    params![account.as_str(), message_id, cutoff],
                    stored_message_from_row,
                )
                .optional()?;
            let Some(mut message) = row else {
                return Ok(None);
            };
            attach_media_row(connection, &mut message)?;
            Ok(Some(message))
        })
        .await
    }

    /// CDN keys for a stored inbound attachment, if the row is still in the
    /// retention window. Bytes themselves are not kept.
    pub async fn media_by_id(
        &self,
        account: Account,
        message_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<StoredMedia>, AppError> {
        let message_id = message_id.to_owned();
        let cutoff = self.cutoff_millis(now);
        self.blocking(move |connection| load_media(connection, account, &message_id, cutoff))
            .await
    }

    /// Keeps download keys for a received attachment. Older-than-window rows
    /// are ignored, same as [`Self::record`].
    pub async fn record_media(
        &self,
        account: Account,
        message_id: &str,
        chat_id: &str,
        media: StoredMedia,
        at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), AppError> {
        if message_id.trim().is_empty() || self.outside_retention(at, now) {
            return Ok(());
        }
        let message_id = message_id.to_owned();
        let chat_id = chat_id.to_owned();
        self.blocking(move |connection| {
            connection.execute(
                "INSERT OR IGNORE INTO media
                     (account, message_id, chat_id, media_type, filename, mimetype, size,
                      direct_path, media_key, file_sha256, file_enc_sha256, file_length, at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    account.as_str(),
                    message_id,
                    chat_id,
                    media.media_type,
                    media.filename,
                    media.mimetype,
                    media.size.map(|value| value as i64),
                    media.direct_path,
                    media.media_key,
                    media.file_sha256,
                    media.file_enc_sha256,
                    media.file_length.map(|value| value as i64),
                    at.timestamp_millis(),
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Phone stored on a direct message this account sent, looked up by id.
    /// Group rows, inbound rows, and rows without a phone are not a match.
    async fn phone_of_sent_direct_message(
        &self,
        account: Account,
        message_id: &str,
    ) -> Result<Option<String>, AppError> {
        let message_id = message_id.to_owned();
        self.blocking(move |connection| {
            let phone = connection
                .query_row(
                    "SELECT phone FROM messages
                     WHERE account = ?1
                       AND message_id = ?2
                       AND from_me = 1
                       AND is_group = 0",
                    params![account.as_str(), message_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?;
            Ok(phone.flatten().and_then(non_empty_phone))
        })
        .await
    }

    /// Title already stored for this conversation, if any. Used to skip a
    /// WhatsApp group-metadata round trip when the subject is known.
    pub async fn known_chat_name(
        &self,
        account: Account,
        chat_id: &str,
    ) -> Result<Option<String>, AppError> {
        let chat_id = chat_id.to_owned();
        self.blocking(move |connection| {
            connection
                .query_row(
                    "SELECT name FROM chats WHERE account = ?1 AND chat_id = ?2",
                    params![account.as_str(), chat_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
                .map(|row| row.flatten())
        })
        .await
    }

    /// Conversations that have at least one message inside the retention
    /// window, most recent last-message first. Titles come from the `chats`
    /// table when one was stored, otherwise from the latest non-empty inbound
    /// (`from_me = 0`) sender name on a direct chat. `query` is a case- and
    /// accent-insensitive substring on that name; chats with no name only match
    /// an empty query. LID and PN rows that resolve to the same peer phone are
    /// merged before `limit` is applied.
    pub async fn recent_chats(
        &self,
        account: Option<Account>,
        query: Option<&str>,
        limit: usize,
        now: DateTime<Utc>,
    ) -> Result<Vec<StoredChat>, AppError> {
        let limit = limit.clamp(1, MAX_LIMIT);
        let cutoff = self.cutoff_millis(now);
        let account = account.map(Account::as_str);
        let query = query.map(str::trim).filter(|value| !value.is_empty());
        let folded_query = query.map(fold_key);
        self.blocking(move |connection| {
            // `chats` can lag behind `messages` (the table was added later, and
            // a row is only upserted when a new message is stored). The source
            // of truth for "had traffic in the window" is therefore `messages`.
            //
            // For `@lid` DMs the peer phone is taken only from inbound rows:
            // historic `from_me` rows often stored the account owner's number.
            let mut statement = connection.prepare_cached(
                "SELECT m.account,
                        m.chat_id,
                        CASE
                            WHEN m.is_group = 0 AND m.chat_id LIKE '%@lid' THEN
                                (SELECT m2.phone
                                 FROM messages m2
                                 WHERE m2.account = m.account
                                   AND m2.chat_id = m.chat_id
                                   AND m2.from_me = 0
                                   AND m2.phone IS NOT NULL
                                   AND m2.phone != ''
                                 ORDER BY m2.at_ms DESC, m2.rowid DESC
                                 LIMIT 1)
                            ELSE COALESCE(
                                m.phone,
                                (SELECT m2.phone
                                 FROM messages m2
                                 WHERE m2.account = m.account
                                   AND m2.chat_id = m.chat_id
                                   AND m2.phone IS NOT NULL
                                   AND m2.phone != ''
                                 ORDER BY m2.at_ms DESC, m2.rowid DESC
                                 LIMIT 1)
                            )
                        END AS phone,
                        m.is_group,
                        COALESCE(
                            c.name,
                            CASE WHEN m.is_group = 0 THEN
                                (SELECT m3.sender_name
                                 FROM messages m3
                                 WHERE m3.account = m.account
                                   AND m3.chat_id = m.chat_id
                                   AND m3.from_me = 0
                                   AND m3.sender_name IS NOT NULL
                                   AND trim(m3.sender_name) != ''
                                 ORDER BY m3.at_ms DESC, m3.rowid DESC
                                 LIMIT 1)
                            END
                        ) AS name,
                        m.at_ms AS last_at_ms
                 FROM messages m
                 LEFT JOIN chats c
                   ON c.account = m.account AND c.chat_id = m.chat_id
                 WHERE m.at_ms >= ?1 AND (?2 IS NULL OR m.account = ?2)
                   AND m.rowid = (
                       SELECT m4.rowid
                       FROM messages m4
                       WHERE m4.account = m.account
                         AND m4.chat_id = m.chat_id
                         AND m4.at_ms >= ?1
                       ORDER BY m4.at_ms DESC, m4.rowid DESC
                       LIMIT 1
                   )
                 ORDER BY last_at_ms DESC, m.chat_id ASC",
            )?;
            let rows = statement.query_map(params![cutoff, account], |row| {
                let account: String = row.get(0)?;
                let chat_id: String = row.get(1)?;
                let phone: Option<String> = row.get(2)?;
                let is_group: bool = row.get(3)?;
                let name: Option<String> = row.get(4)?;
                let last_at_ms: i64 = row.get(5)?;
                let id = if is_group {
                    chat_id
                } else {
                    phone.unwrap_or(chat_id)
                };
                Ok(StoredChat {
                    account: Account::parse(&account).unwrap_or(Account::Primary),
                    id,
                    name,
                    is_group,
                    timestamp: Utc
                        .timestamp_millis_opt(last_at_ms)
                        .single()
                        .unwrap_or_default(),
                })
            })?;
            let mut chats = Vec::new();
            for row in rows {
                chats.push(row?);
            }
            let chats = dedupe_recent_chats(chats);
            let mut filtered = Vec::new();
            for chat in chats {
                if let Some(query) = folded_query.as_deref() {
                    let Some(name) = chat.name.as_deref() else {
                        continue;
                    };
                    if !fold_key(name).contains(query) {
                        continue;
                    }
                }
                filtered.push(chat);
                if filtered.len() >= limit {
                    break;
                }
            }
            Ok(filtered)
        })
        .await
    }

    /// The last `limit` messages of one conversation inside the retention
    /// window, oldest first. A phone lookup only reads direct chats; for `@lid`
    /// DMs it uses the conversation's effective peer phone (latest inbound
    /// non-empty phone), not the per-row stored value.
    pub async fn recent(
        &self,
        chat: ChatFilter,
        account: Option<Account>,
        limit: usize,
        now: DateTime<Utc>,
    ) -> Result<Vec<StoredMessage>, AppError> {
        let limit = limit.clamp(1, MAX_LIMIT) as i64;
        let cutoff = self.cutoff_millis(now);
        let account = account.map(Account::as_str);
        self.blocking(move |connection| {
            let (filter, key) = match &chat {
                ChatFilter::Phone(phone) => (
                    "(
                        (chat_id NOT LIKE '%@lid' AND phone = ?1)
                        OR (
                            chat_id LIKE '%@lid'
                            AND (
                                SELECT m2.phone
                                FROM messages m2
                                WHERE m2.account = messages.account
                                  AND m2.chat_id = messages.chat_id
                                  AND m2.from_me = 0
                                  AND m2.phone IS NOT NULL
                                  AND m2.phone != ''
                                ORDER BY m2.at_ms DESC, m2.rowid DESC
                                LIMIT 1
                            ) = ?1
                        )
                     ) AND is_group = 0",
                    phone.as_str(),
                ),
                ChatFilter::ChatId(chat_id) => ("chat_id = ?1", chat_id.as_str()),
            };
            let sql = format!(
                "SELECT account, message_id, chat_id,
                        CASE
                            WHEN is_group = 0 AND chat_id LIKE '%@lid' THEN
                                (SELECT m2.phone
                                 FROM messages m2
                                 WHERE m2.account = messages.account
                                   AND m2.chat_id = messages.chat_id
                                   AND m2.from_me = 0
                                   AND m2.phone IS NOT NULL
                                   AND m2.phone != ''
                                 ORDER BY m2.at_ms DESC, m2.rowid DESC
                                 LIMIT 1)
                            ELSE phone
                        END AS phone,
                        is_group, from_me, sender_name, kind, text, at_ms
                 FROM messages
                 WHERE {filter} AND at_ms >= ?2 AND (?3 IS NULL OR account = ?3)
                 ORDER BY at_ms DESC, rowid DESC
                 LIMIT ?4"
            );
            let mut statement = connection.prepare_cached(&sql)?;
            let rows = statement.query_map(
                params![key, cutoff, account, limit],
                stored_message_from_row,
            )?;
            let mut messages = rows.collect::<Result<Vec<_>, _>>()?;
            messages.reverse();
            for message in &mut messages {
                attach_media_row(connection, message)?;
            }
            Ok(messages)
        })
        .await
    }

    /// Deletes everything older than the retention window.
    pub async fn prune(&self, now: DateTime<Utc>) -> Result<usize, AppError> {
        let cutoff = self.cutoff_millis(now);
        self.blocking(move |connection| {
            let messages =
                connection.execute("DELETE FROM messages WHERE at_ms < ?1", params![cutoff])?;
            let chats =
                connection.execute("DELETE FROM chats WHERE last_at_ms < ?1", params![cutoff])?;
            let media =
                connection.execute("DELETE FROM media WHERE at_ms < ?1", params![cutoff])?;
            Ok(messages + chats + media)
        })
        .await
    }

    async fn blocking<T, F>(&self, work: F) -> Result<T, AppError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let connection = Arc::clone(&self.connection);
        tokio::task::spawn_blocking(move || {
            let connection = connection.lock().map_err(|_| AppError::StorageFailed)?;
            work(&connection).map_err(storage_error)
        })
        .await
        .map_err(|_| AppError::StorageFailed)?
    }
}

fn chrono_retention(retention: StdDuration) -> Result<Duration, AppError> {
    Duration::from_std(retention).map_err(|error| {
        tracing::error!(error = %error, "Message history retention is out of range");
        AppError::StorageFailed
    })
}

fn storage_error(error: rusqlite::Error) -> AppError {
    tracing::error!(error = %error, "Message history query failed");
    AppError::StorageFailed
}

/// Merges chats that share `(account, id)` after peer-phone resolution (a LID
/// chat and a PN chat of the same person). Keeps the newest timestamp; if that
/// row has no name, borrows the other's.
fn dedupe_recent_chats(chats: Vec<StoredChat>) -> Vec<StoredChat> {
    use std::collections::HashMap;

    let mut best: HashMap<(Account, String), StoredChat> = HashMap::new();
    for chat in chats {
        let key = (chat.account, chat.id.clone());
        match best.get_mut(&key) {
            Some(existing) => {
                if chat.timestamp > existing.timestamp {
                    let previous_name = existing.name.take();
                    let mut newer = chat;
                    if newer.name.is_none() {
                        newer.name = previous_name;
                    }
                    *existing = newer;
                } else if existing.name.is_none() {
                    existing.name = chat.name;
                }
            }
            None => {
                best.insert(key, chat);
            }
        }
    }
    let mut chats: Vec<_> = best.into_values().collect();
    chats.sort_by(|left, right| {
        right
            .timestamp
            .cmp(&left.timestamp)
            .then_with(|| left.id.cmp(&right.id))
    });
    chats
}

fn upsert_chat(connection: &Connection, message: &NewMessage) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO chats (account, chat_id, phone, is_group, name, last_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(account, chat_id) DO UPDATE SET
             phone = COALESCE(excluded.phone, chats.phone),
             name = COALESCE(excluded.name, chats.name),
             last_at_ms = CASE
                 WHEN excluded.last_at_ms > chats.last_at_ms THEN excluded.last_at_ms
                 ELSE chats.last_at_ms
             END",
        params![
            message.account.as_str(),
            message.chat_id,
            message.phone,
            message.is_group,
            message.chat_name,
            message.at.timestamp_millis(),
        ],
    )?;
    Ok(())
}

/// Case- and accent-insensitive substring on a chat or group name. An empty
/// query matches every name.
pub(crate) fn name_matches_query(name: &str, query: Option<&str>) -> bool {
    let Some(query) = query.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    fold_key(name).contains(&fold_key(query))
}

/// Lowercase Latin letters with common Portuguese diacritics folded away, so
/// a query like "branco" matches "Branco" and "São" matches "sao".
fn fold_key(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            'Á' | 'À' | 'Â' | 'Ã' | 'Ä' | 'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'É' | 'È' | 'Ê' | 'Ë' | 'é' | 'è' | 'ê' | 'ë' => 'e',
            'Í' | 'Ì' | 'Î' | 'Ï' | 'í' | 'ì' | 'î' | 'ï' => 'i',
            'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' | 'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'Ú' | 'Ù' | 'Û' | 'Ü' | 'ú' | 'ù' | 'û' | 'ü' => 'u',
            'Ç' | 'ç' => 'c',
            'Ñ' | 'ñ' => 'n',
            other => other.to_ascii_lowercase(),
        })
        .collect()
}

fn non_empty_name(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn non_empty_phone(phone: String) -> Option<String> {
    let phone = phone.trim();
    if phone.is_empty() {
        None
    } else {
        Some(phone.to_owned())
    }
}

/// Peer phone for an inbound direct chat whose sender is only an unresolved
/// `@lid`: the quoted message, when it is one we sent in a direct chat, still
/// has the recipient's number.
///
/// Groups, our own echoes, and a missing or non-direct quote return `None`.
/// `announce` logs the inbound message id when a phone is actually used.
pub(crate) async fn quoted_sender_phone(
    history: &MessageHistory,
    account: Account,
    ctx: &MessageContext,
    announce: bool,
) -> Option<String> {
    let source = &ctx.info.source;
    if source.is_group || source.is_from_me || !is_conversation(&source.chat) {
        return None;
    }
    let stanza_id = quoted_stanza_id(&ctx.message)?;
    let phone = match history
        .phone_of_sent_direct_message(account, &stanza_id)
        .await
    {
        Ok(Some(phone)) => phone,
        Ok(None) => return None,
        Err(error) => {
            warn!(
                message_id = %ctx.info.id,
                quoted_message_id = %stanza_id,
                error = %error,
                "Quoted message phone lookup failed"
            );
            return None;
        }
    };
    let Ok(phone) = normalize_phone(&phone) else {
        return None;
    };
    if announce {
        info!(
            message_id = %ctx.info.id,
            quoted_message_id = %stanza_id,
            reason = "quoted_message",
            "Sender phone resolved from quoted message"
        );
    }
    Some(phone)
}

pub async fn run_prune_loop(history: Arc<MessageHistory>) {
    let mut ticker = tokio::time::interval(PRUNE_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        match history.prune(Utc::now()).await {
            Ok(0) => {}
            Ok(removed) => info!(removed, "Old messages removed from history"),
            Err(error) => warn!(error = %error, "Message history prune failed"),
        }
    }
}

/// Text kept for a message, with its kind. Media without caption becomes a
/// short placeholder so the bot knows something was sent. Reactions, edits
/// and other protocol messages return `None`.
///
/// Kind detection peels the same FutureProof envelopes as inbound dispatch,
/// so audio wrapped in `associatedChildMessage` (etc.) is not missed.
pub fn describe(message: &wa::Message) -> Option<(&'static str, String)> {
    let base = unwrap_inbound_message(message);
    let kind = if base.image_message.is_set() {
        "image"
    } else if base.video_message.is_set() || base.ptv_message.is_set() {
        "video"
    } else if base.audio_message.is_set() {
        "audio"
    } else if base.document_message.is_set() {
        "document"
    } else if base.sticker_message.is_set() {
        "sticker"
    } else if base.location_message.is_set() || base.live_location_message.is_set() {
        "location"
    } else if base.contact_message.is_set() || base.contacts_array_message.is_set() {
        "contact"
    } else {
        "text"
    };
    if let Some(text) = message_text(message) {
        return Some((kind, text));
    }
    let placeholder = match kind {
        "image" => "[imagem]".to_owned(),
        "video" => "[vídeo]".to_owned(),
        "audio" => "[áudio]".to_owned(),
        "document" => match base
            .document_message
            .as_option()
            .and_then(|document| document.file_name.clone())
        {
            Some(name) => format!("[documento: {name}]"),
            None => "[documento]".to_owned(),
        },
        "sticker" => "[figurinha]".to_owned(),
        "location" => "[localização]".to_owned(),
        "contact" => match base
            .contact_message
            .as_option()
            .and_then(|contact| contact.display_name.clone())
        {
            Some(name) => format!("[contato: {name}]"),
            None => "[contato]".to_owned(),
        },
        _ => return None,
    };
    Some((kind, placeholder))
}

/// Status, newsletters and broadcast lists are not conversations.
pub fn is_conversation(chat: &Jid) -> bool {
    if chat_id_is_broadcast_or_newsletter(chat) {
        return false;
    }
    !chat.is_newsletter()
        && !chat.is_broadcast_list()
        && !chat.is_status_broadcast()
        && !chat.is_psa()
}

/// Catch-all for `status@broadcast`, any `@broadcast` list, and `@newsletter`.
/// The typed JID checks above stay in place; this covers a chat id whose
/// server is broadcast or newsletter even if a helper misses the variant.
fn chat_id_is_broadcast_or_newsletter(chat: &Jid) -> bool {
    let id = chat.to_string();
    id.ends_with("@broadcast") || id.ends_with("@newsletter")
}

/// Drops status, broadcast lists and newsletters before history or webhooks.
/// Returns `true` when the event was discarded.
pub fn discard_if_non_conversational(account: Account, ctx: &MessageContext) -> bool {
    if is_conversation(&ctx.info.source.chat) {
        return false;
    }
    info!(
        account = account.as_str(),
        message_id = %ctx.info.id,
        chat_id = %ctx.info.source.chat,
        sender_id = %ctx.info.source.sender,
        reason = "non_conversational",
        "Inbound event discarded"
    );
    true
}

/// Phone of the DM peer from chat/recipient JIDs alone (no LID cache).
/// `None` means only a LID is present — callers must try `get_lid_pn_entry`
/// and must not fall back to the sender (the account owner).
fn peer_phone_from_outbound_jids(
    chat: &Jid,
    recipient: Option<&Jid>,
    recipient_alt: Option<&Jid>,
) -> Option<String> {
    phone_from_jids(chat, recipient_alt)
        .or_else(|| recipient.and_then(|recipient| phone_from_jids(recipient, recipient_alt)))
}

async fn phone_from_lid_mapping(ctx: &MessageContext, jid: &Jid) -> Option<String> {
    match ctx.client.get_lid_pn_entry(jid).await {
        Ok(Some(entry)) => Some(entry.phone_number.to_string()),
        Ok(None) => None,
        Err(error) => {
            warn!(error = %error, "Failed to resolve peer phone from LID mapping");
            None
        }
    }
}

/// The phone of the other person in a direct chat, or of the sender in a group.
///
/// For outbound DMs the sender is the account owner, so this never falls through
/// to the sender branch: it tries chat/recipient JIDs, then the LID↔PN mapping,
/// and returns `None` if the peer stays unresolved.
pub async fn counterpart_phone(ctx: &MessageContext) -> Option<String> {
    let source = &ctx.info.source;
    if source.is_from_me && !source.is_group {
        if let Some(phone) = peer_phone_from_outbound_jids(
            &source.chat,
            source.recipient.as_ref(),
            source.recipient_alt.as_ref(),
        ) {
            return Some(phone);
        }
        if let Some(phone) = phone_from_lid_mapping(ctx, &source.chat).await {
            return Some(phone);
        }
        if let Some(recipient) = source.recipient.as_ref()
            && let Some(phone) = phone_from_lid_mapping(ctx, recipient).await
        {
            return Some(phone);
        }
        return None;
    }
    if let Some(phone) = phone_from_jids(&source.sender, source.sender_alt.as_ref()) {
        return Some(phone);
    }
    resolve_sender_phone(ctx)
        .await
        .or_else(|| phone_from_jids(&source.chat, source.sender_alt.as_ref()))
}

/// Stores a message seen by a session. Failures are logged, never raised:
/// history is context, not delivery.
///
/// `body` overrides the text from [`describe`] when the caller already resolved
/// a display string (for example a transcribed voice note). Kind still comes
/// from the message shape.
pub async fn record_seen(
    history: &MessageHistory,
    account: Account,
    ctx: &MessageContext,
    body: Option<&str>,
) {
    let source = &ctx.info.source;
    if !is_conversation(&source.chat) {
        return;
    }
    let Some((kind, described)) = describe(&ctx.message) else {
        return;
    };
    let text = body
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or(described);
    let phone = match counterpart_phone(ctx).await {
        Some(phone) => Some(phone),
        None => quoted_sender_phone(history, account, ctx, false).await,
    }
    .and_then(|phone| normalize_phone(&phone).ok());
    let sender_name = non_empty_name(&ctx.info.push_name);
    let chat_name = resolve_chat_name(history, account, ctx).await;
    let message = NewMessage {
        account,
        message_id: ctx.info.id.clone(),
        chat_id: source.chat.to_string(),
        phone,
        is_group: source.is_group,
        from_me: source.is_from_me,
        sender_name,
        chat_name,
        kind,
        text,
        at: ctx.info.timestamp,
    };
    if let Err(error) = history.record(message, Utc::now()).await {
        warn!(error = %error, "Message was not stored in history");
        return;
    }
    if source.is_from_me {
        return;
    }
    let Some(media) = extract_media(&ctx.message) else {
        return;
    };
    if let Err(error) = history
        .record_media(
            account,
            &ctx.info.id,
            &source.chat.to_string(),
            media,
            ctx.info.timestamp,
            Utc::now(),
        )
        .await
    {
        warn!(error = %error, "Inbound media keys were not stored");
    }
}

fn stored_message_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    let account: String = row.get(0)?;
    let at_ms: i64 = row.get(9)?;
    Ok(StoredMessage {
        account: Account::parse(&account).unwrap_or(Account::Primary),
        message_id: row.get(1)?,
        chat_id: row.get(2)?,
        phone: row.get(3)?,
        is_group: row.get(4)?,
        from_me: row.get(5)?,
        sender_name: row.get(6)?,
        kind: row.get(7)?,
        text: row.get(8)?,
        timestamp: Utc.timestamp_millis_opt(at_ms).single().unwrap_or_default(),
        has_media: false,
        media_type: None,
        filename: None,
        mimetype: None,
        size: None,
    })
}

fn attach_media_row(connection: &Connection, message: &mut StoredMessage) -> rusqlite::Result<()> {
    if let Some(media) = load_media(connection, message.account, &message.message_id, 0)? {
        message.apply_media(media.meta());
    }
    Ok(())
}

fn load_media(
    connection: &Connection,
    account: Account,
    message_id: &str,
    cutoff: i64,
) -> rusqlite::Result<Option<StoredMedia>> {
    connection
        .query_row(
            "SELECT media_type, filename, mimetype, size, direct_path, media_key,
                    file_sha256, file_enc_sha256, file_length
             FROM media
             WHERE account = ?1 AND message_id = ?2 AND at_ms >= ?3",
            params![account.as_str(), message_id, cutoff],
            |row| {
                let size: Option<i64> = row.get(3)?;
                let file_length: Option<i64> = row.get(8)?;
                Ok(StoredMedia {
                    media_type: row.get(0)?,
                    filename: row.get(1)?,
                    mimetype: row.get(2)?,
                    size: size.map(|value| value as u64),
                    direct_path: row.get(4)?,
                    media_key: row.get(5)?,
                    file_sha256: row.get(6)?,
                    file_enc_sha256: row.get(7)?,
                    file_length: file_length.map(|value| value as u64),
                })
            },
        )
        .optional()
}

/// Contact push name for direct chats; group subject from WhatsApp when the
/// chats table does not already have one. Lookup failures leave the name blank
/// rather than blocking history storage.
async fn resolve_chat_name(
    history: &MessageHistory,
    account: Account,
    ctx: &MessageContext,
) -> Option<String> {
    let source = &ctx.info.source;
    if source.is_group {
        let chat_id = source.chat.to_string();
        match history.known_chat_name(account, &chat_id).await {
            Ok(Some(name)) if !name.trim().is_empty() => return Some(name),
            Ok(_) => {}
            Err(error) => warn!(error = %error, "Could not read stored group title"),
        }
        return match ctx.client.groups().get_metadata(&source.chat).await {
            Ok(metadata) => non_empty_name(&metadata.subject),
            Err(error) => {
                warn!(
                    chat_id = %chat_id,
                    error = %error,
                    "Group subject was not available for history"
                );
                None
            }
        };
    }
    if source.is_from_me {
        None
    } else {
        non_empty_name(&ctx.info.push_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::prelude::*;

    fn message(id: &str, phone: &str, at: DateTime<Utc>) -> NewMessage {
        NewMessage {
            account: Account::Primary,
            message_id: id.to_owned(),
            chat_id: format!("{phone}@s.whatsapp.net"),
            phone: Some(phone.to_owned()),
            is_group: false,
            from_me: false,
            sender_name: Some("Ana".to_owned()),
            chat_name: Some("Ana".to_owned()),
            kind: "text",
            text: format!("texto {id}"),
            at,
        }
    }

    fn group_message(id: &str, chat_id: &str, name: Option<&str>, at: DateTime<Utc>) -> NewMessage {
        NewMessage {
            account: Account::Primary,
            message_id: id.to_owned(),
            chat_id: chat_id.to_owned(),
            phone: Some("555199999999".to_owned()),
            is_group: true,
            from_me: false,
            sender_name: Some("João".to_owned()),
            chat_name: name.map(ToOwned::to_owned),
            kind: "text",
            text: format!("texto {id}"),
            at,
        }
    }

    fn now() -> DateTime<Utc> {
        "2026-11-28T12:00:00Z".parse().unwrap()
    }

    #[tokio::test]
    async fn returns_the_latest_messages_oldest_first() {
        let history = MessageHistory::in_memory();
        for minute in 0..5 {
            history
                .record(
                    message(
                        &format!("M{minute}"),
                        "555199999999",
                        now() - Duration::minutes(10 - minute),
                    ),
                    now(),
                )
                .await
                .unwrap();
        }
        let messages = history
            .recent(ChatFilter::Phone("555199999999".into()), None, 3, now())
            .await
            .unwrap();
        let ids: Vec<_> = messages.iter().map(|m| m.message_id.as_str()).collect();
        assert_eq!(ids, ["M2", "M3", "M4"]);
    }

    #[tokio::test]
    async fn ignores_and_prunes_messages_older_than_a_day() {
        let history = MessageHistory::in_memory();
        history
            .record(
                message("OLD", "555199999999", now() - Duration::hours(25)),
                now(),
            )
            .await
            .unwrap();
        history
            .record(
                message("EDGE", "555199999999", now() - Duration::hours(23)),
                now(),
            )
            .await
            .unwrap();
        let later = now() + Duration::hours(2);
        // One message row plus its chats row.
        assert_eq!(history.prune(later).await.unwrap(), 2);
        let messages = history
            .recent(ChatFilter::Phone("555199999999".into()), None, 10, later)
            .await
            .unwrap();
        assert!(messages.is_empty());
    }

    #[tokio::test]
    async fn default_retention_hides_a_forty_eight_hour_message() {
        let history = MessageHistory::in_memory();
        history
            .record(
                message("H48", "555199999999", now() - Duration::hours(48)),
                now(),
            )
            .await
            .unwrap();
        let messages = history
            .recent(ChatFilter::Phone("555199999999".into()), None, 10, now())
            .await
            .unwrap();
        assert!(messages.is_empty());
        assert!(
            history
                .message_by_id(Account::Primary, "H48", now())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn custom_retention_keeps_a_forty_eight_hour_message() {
        let history = MessageHistory::in_memory_with_retention(Duration::hours(72));
        history
            .record(
                message("H48", "555199999999", now() - Duration::hours(48)),
                now(),
            )
            .await
            .unwrap();
        let messages = history
            .recent(ChatFilter::Phone("555199999999".into()), None, 10, now())
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_id, "H48");
        let stored = history
            .message_by_id(Account::Primary, "H48", now())
            .await
            .unwrap()
            .expect("still inside 72 hours");
        assert_eq!(stored.message_id, "H48");
        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        assert_eq!(chats.len(), 1);
    }

    #[tokio::test]
    async fn twenty_four_hour_prune_removes_a_message_kept_by_seventy_two_hours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("message_history.db");
        let long = MessageHistory::open(&path, StdDuration::from_secs(72 * 60 * 60)).unwrap();
        long.record(
            message("H48", "555199999999", now() - Duration::hours(48)),
            now(),
        )
        .await
        .unwrap();
        long.record_media(
            Account::Primary,
            "H48",
            "555199999999@s.whatsapp.net",
            StoredMedia {
                media_type: "document".to_owned(),
                filename: Some("contrato.pdf".to_owned()),
                mimetype: Some("application/pdf".to_owned()),
                size: Some(2048),
                direct_path: Some("/v/t62/contrato".to_owned()),
                media_key: Some(vec![1; 32]),
                file_sha256: Some(vec![2; 32]),
                file_enc_sha256: Some(vec![3; 32]),
                file_length: Some(2048),
            },
            now() - Duration::hours(48),
            now(),
        )
        .await
        .unwrap();
        assert!(
            long.media_by_id(Account::Primary, "H48", now())
                .await
                .unwrap()
                .is_some()
        );

        let short = MessageHistory::open(&path, StdDuration::from_secs(24 * 60 * 60)).unwrap();
        assert!(short.prune(now()).await.unwrap() > 0);
        assert!(
            long.recent(ChatFilter::Phone("555199999999".into()), None, 10, now())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            long.media_by_id(Account::Primary, "H48", now())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn phone_lookup_skips_groups_and_filters_by_account() {
        let history = MessageHistory::in_memory();
        history
            .record(message("DM", "555199999999", now()), now())
            .await
            .unwrap();
        let mut group = message("G", "555199999999", now());
        group.is_group = true;
        group.chat_id = "120363021033254949@g.us".into();
        history.record(group, now()).await.unwrap();
        let mut personal = message("P", "555199999999", now());
        personal.account = Account::Personal;
        history.record(personal, now()).await.unwrap();

        let all = history
            .recent(ChatFilter::Phone("555199999999".into()), None, 10, now())
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        let primary = history
            .recent(
                ChatFilter::Phone("555199999999".into()),
                Some(Account::Primary),
                10,
                now(),
            )
            .await
            .unwrap();
        assert_eq!(primary.len(), 1);
        assert_eq!(primary[0].message_id, "DM");
        let group = history
            .recent(
                ChatFilter::ChatId("120363021033254949@g.us".into()),
                None,
                10,
                now(),
            )
            .await
            .unwrap();
        assert_eq!(group.len(), 1);
    }

    #[tokio::test]
    async fn a_repeated_id_is_stored_once() {
        let history = MessageHistory::in_memory();
        history
            .record(message("A", "555199999999", now()), now())
            .await
            .unwrap();
        history
            .record(message("A", "555199999999", now()), now())
            .await
            .unwrap();
        let messages = history
            .recent(ChatFilter::Phone("555199999999".into()), None, 10, now())
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn chat_filter_accepts_phones_and_jids() {
        assert_eq!(
            ChatFilter::parse("+55 (51) 99999-9999").unwrap(),
            ChatFilter::Phone("555199999999".into())
        );
        assert_eq!(
            ChatFilter::parse("5551999999999@s.whatsapp.net").unwrap(),
            ChatFilter::Phone("555199999999".into())
        );
        assert_eq!(
            ChatFilter::parse("120363021033254949@g.us").unwrap(),
            ChatFilter::ChatId("120363021033254949@g.us".into())
        );
        assert!(ChatFilter::parse("").is_err());
        assert!(ChatFilter::parse("abc").is_err());
    }

    #[test]
    fn account_filter_defaults_to_all() {
        assert_eq!(parse_account(None).unwrap(), None);
        assert_eq!(parse_account(Some("all")).unwrap(), None);
        assert_eq!(
            parse_account(Some("personal")).unwrap(),
            Some(Account::Personal)
        );
        assert!(parse_account(Some("other")).is_err());
    }

    #[test]
    fn media_without_caption_becomes_a_placeholder() {
        let audio = wa::Message {
            audio_message: whatsapp_rust::prelude::MessageField::some(
                wa::message::AudioMessage::default(),
            ),
            ..Default::default()
        };
        assert_eq!(describe(&audio), Some(("audio", "[áudio]".to_owned())));
        assert_eq!(
            describe(&wa::Message::text("oi".to_owned())),
            Some(("text", "oi".to_owned()))
        );
        assert_eq!(describe(&wa::Message::default()), None);
    }

    #[test]
    fn describe_finds_audio_inside_future_proof_envelope() {
        let audio = wa::Message {
            audio_message: whatsapp_rust::prelude::MessageField::some(wa::message::AudioMessage {
                seconds: Some(4),
                ptt: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let enveloped = wa::Message {
            associated_child_message: whatsapp_rust::prelude::MessageField::some(
                wa::message::FutureProofMessage {
                    message: whatsapp_rust::prelude::MessageField::some(audio),
                },
            ),
            ..Default::default()
        };
        assert_eq!(describe(&enveloped), Some(("audio", "[áudio]".to_owned())));
    }

    #[test]
    fn transcribed_audio_overrides_history_placeholder() {
        let audio = wa::Message {
            audio_message: whatsapp_rust::prelude::MessageField::some(
                wa::message::AudioMessage::default(),
            ),
            ..Default::default()
        };
        let (kind, described) = describe(&audio).expect("audio");
        let body = "[áudio] preciso de ajuda";
        let text = Some(str::trim(body))
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or(described);
        assert_eq!(kind, "audio");
        assert_eq!(text, "[áudio] preciso de ajuda");
    }

    #[tokio::test]
    async fn recent_chats_orders_by_last_message_and_formats_ids() {
        let history = MessageHistory::in_memory();
        history
            .record(
                message("DM1", "555188888888", now() - Duration::minutes(10)),
                now(),
            )
            .await
            .unwrap();
        history
            .record(
                group_message(
                    "G1",
                    "120363021033254949@g.us",
                    Some("Preto no Branco"),
                    now() - Duration::minutes(5),
                ),
                now(),
            )
            .await
            .unwrap();
        history
            .record(
                message("DM2", "555177777777", now() - Duration::minutes(1)),
                now(),
            )
            .await
            .unwrap();

        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        let ids: Vec<_> = chats.iter().map(|chat| chat.id.as_str()).collect();
        assert_eq!(
            ids,
            ["555177777777", "120363021033254949@g.us", "555188888888",]
        );
        assert!(!chats[0].is_group);
        assert!(chats[1].is_group);
        assert_eq!(chats[1].name.as_deref(), Some("Preto no Branco"));
    }

    #[tokio::test]
    async fn recent_chats_filters_by_account_and_query() {
        let history = MessageHistory::in_memory();
        history
            .record(
                group_message(
                    "G1",
                    "120363021033254949@g.us",
                    Some("Preto no Branco"),
                    now(),
                ),
                now(),
            )
            .await
            .unwrap();
        let mut personal = message("P1", "555166666666", now());
        personal.account = Account::Personal;
        personal.chat_name = Some("Carlos".to_owned());
        history.record(personal, now()).await.unwrap();
        history
            .record(
                group_message(
                    "G2",
                    "120363099999999999@g.us",
                    Some("Equipe Fiscal"),
                    now() - Duration::minutes(1),
                ),
                now(),
            )
            .await
            .unwrap();

        let primary = history
            .recent_chats(Some(Account::Primary), Some("BRANCO"), 10, now())
            .await
            .unwrap();
        assert_eq!(primary.len(), 1);
        assert_eq!(primary[0].id, "120363021033254949@g.us");
        assert_eq!(primary[0].account, Account::Primary);

        let accent = history
            .recent_chats(None, Some("sao"), 10, now())
            .await
            .unwrap();
        assert!(accent.is_empty());
        history
            .record(
                group_message("G3", "120363011111111111@g.us", Some("São Paulo"), now()),
                now(),
            )
            .await
            .unwrap();
        let accent = history
            .recent_chats(None, Some("sao"), 10, now())
            .await
            .unwrap();
        assert_eq!(accent.len(), 1);
        assert_eq!(accent[0].name.as_deref(), Some("São Paulo"));

        let personal = history
            .recent_chats(Some(Account::Personal), None, 10, now())
            .await
            .unwrap();
        assert_eq!(personal.len(), 1);
        assert_eq!(personal[0].id, "555166666666");
    }

    #[tokio::test]
    async fn chat_name_is_kept_once_known() {
        let history = MessageHistory::in_memory();
        let chat_id = "120363021033254949@g.us";
        history
            .record(
                group_message("G1", chat_id, Some("Preto no Branco"), now()),
                now(),
            )
            .await
            .unwrap();
        history
            .record(group_message("G2", chat_id, None, now()), now())
            .await
            .unwrap();
        assert_eq!(
            history
                .known_chat_name(Account::Primary, chat_id)
                .await
                .unwrap()
                .as_deref(),
            Some("Preto no Branco")
        );
        let chats = history
            .recent_chats(None, Some("preto"), 10, now())
            .await
            .unwrap();
        assert_eq!(chats.len(), 1);
    }

    #[tokio::test]
    async fn recent_chats_lists_primary_lid_dm_even_without_a_chats_row() {
        let history = MessageHistory::in_memory();
        let mut lid = message(
            "3A4E71953912D8786DE5",
            "555194645229",
            now() - Duration::minutes(30),
        );
        lid.chat_id = "140535792717872@lid".into();
        lid.sender_name = Some("Leonardo".to_owned());
        lid.chat_name = Some("Leonardo".to_owned());
        history.record_message_only(lid).await.unwrap();

        let chats = history.recent_chats(None, None, 50, now()).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].account, Account::Primary);
        assert!(!chats[0].is_group);
        assert_eq!(chats[0].id, "555194645229");
        assert_eq!(chats[0].name.as_deref(), Some("Leonardo"));

        let by_listed_id = ChatFilter::parse(&chats[0].id).unwrap();
        let messages = history
            .recent(by_listed_id, Some(Account::Primary), 50, now())
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_id, "3A4E71953912D8786DE5");
        assert_eq!(messages[0].chat_id, "140535792717872@lid");
        assert_eq!(messages[0].phone.as_deref(), Some("555194645229"));

        // get_recent_messages also accepts the form with the Brazil ninth digit.
        let by_ninth = ChatFilter::parse("5551994645229").unwrap();
        let messages = history
            .recent(by_ninth, Some(Account::Primary), 50, now())
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message_id, "3A4E71953912D8786DE5");
    }

    fn lid_dm(
        id: &str,
        chat_id: &str,
        phone: Option<&str>,
        from_me: bool,
        sender_name: Option<&str>,
        at: DateTime<Utc>,
    ) -> NewMessage {
        NewMessage {
            account: Account::Personal,
            message_id: id.to_owned(),
            chat_id: chat_id.to_owned(),
            phone: phone.map(ToOwned::to_owned),
            is_group: false,
            from_me,
            sender_name: sender_name.map(ToOwned::to_owned),
            chat_name: None,
            kind: "text",
            text: format!("texto {id}"),
            at,
        }
    }

    #[tokio::test]
    async fn lid_from_me_with_owner_phone_uses_inbound_peer_in_recent_chats() {
        let history = MessageHistory::in_memory();
        let chat_id = "111111111111111@lid";
        let owner = "555194645229";
        let peer = "555188888888";
        history
            .record(
                lid_dm(
                    "OUT",
                    chat_id,
                    Some(owner),
                    true,
                    Some("Leonardo"),
                    now() - Duration::minutes(1),
                ),
                now(),
            )
            .await
            .unwrap();
        history
            .record(
                lid_dm(
                    "IN",
                    chat_id,
                    Some(peer),
                    false,
                    Some("Ana"),
                    now() - Duration::minutes(2),
                ),
                now(),
            )
            .await
            .unwrap();

        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, peer);
        assert_ne!(chats[0].id, owner);
        assert_eq!(chats[0].name.as_deref(), Some("Ana"));
    }

    #[tokio::test]
    async fn distinct_lid_chats_with_same_owner_phone_stay_separate() {
        let history = MessageHistory::in_memory();
        let owner = "555194645229";
        let peers = [
            ("222222222222222@lid", "555111111111", "A"),
            ("333333333333333@lid", "555122222222", "B"),
            ("444444444444444@lid", "555133333333", "C"),
        ];
        for (index, (chat_id, peer, name)) in peers.iter().enumerate() {
            let base = Duration::minutes((index * 3) as i64);
            history
                .record(
                    lid_dm(
                        &format!("OUT{index}"),
                        chat_id,
                        Some(owner),
                        true,
                        Some("Leonardo"),
                        now() - base,
                    ),
                    now(),
                )
                .await
                .unwrap();
            history
                .record(
                    lid_dm(
                        &format!("IN{index}"),
                        chat_id,
                        Some(peer),
                        false,
                        Some(name),
                        now() - base - Duration::minutes(1),
                    ),
                    now(),
                )
                .await
                .unwrap();
        }

        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        let mut ids: Vec<_> = chats.iter().map(|chat| chat.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["555111111111", "555122222222", "555133333333"]);

        let owner_msgs = history
            .recent(ChatFilter::Phone(owner.into()), None, 50, now())
            .await
            .unwrap();
        assert!(owner_msgs.is_empty());

        let peer_msgs = history
            .recent(ChatFilter::Phone("555122222222".into()), None, 50, now())
            .await
            .unwrap();
        assert_eq!(peer_msgs.len(), 2);
        assert!(peer_msgs.iter().all(|m| m.chat_id == "333333333333333@lid"));
        assert!(peer_msgs.iter().any(|m| m.from_me));
        assert!(
            peer_msgs
                .iter()
                .all(|m| m.phone.as_deref() == Some("555122222222"))
        );
    }

    #[tokio::test]
    async fn unresolved_lid_from_me_only_chat_keeps_lid_id() {
        let history = MessageHistory::in_memory();
        let chat_id = "555555555555555@lid";
        history
            .record(
                lid_dm(
                    "OUT1",
                    chat_id,
                    Some("555194645229"),
                    true,
                    Some("Leonardo"),
                    now(),
                ),
                now(),
            )
            .await
            .unwrap();

        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, chat_id);
        assert!(chats[0].name.is_none());

        let messages = history
            .recent(ChatFilter::ChatId(chat_id.into()), None, 10, now())
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].phone.is_none());
        assert_eq!(messages[0].chat_id, chat_id);
    }

    #[tokio::test]
    async fn dm_chat_name_never_comes_from_from_me_sender_name() {
        let history = MessageHistory::in_memory();
        let chat_id = "666666666666666@lid";
        history
            .record(
                lid_dm(
                    "OUT",
                    chat_id,
                    Some("555194645229"),
                    true,
                    Some("Leonardo"),
                    now(),
                ),
                now(),
            )
            .await
            .unwrap();
        history
            .record(
                lid_dm(
                    "IN",
                    chat_id,
                    Some("555177777777"),
                    false,
                    None,
                    now() - Duration::minutes(1),
                ),
                now(),
            )
            .await
            .unwrap();

        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, "555177777777");
        assert!(chats[0].name.is_none());
    }

    #[tokio::test]
    async fn lid_and_pn_chats_of_same_peer_dedupe_in_recent_chats() {
        let history = MessageHistory::in_memory();
        let peer = "555166666666";
        history
            .record(
                lid_dm(
                    "LID_IN",
                    "777777777777777@lid",
                    Some(peer),
                    false,
                    Some("Carla"),
                    now() - Duration::minutes(5),
                ),
                now(),
            )
            .await
            .unwrap();
        let mut pn = message("PN_IN", peer, now() - Duration::minutes(1));
        pn.account = Account::Personal;
        pn.sender_name = None;
        pn.chat_name = None;
        history.record(pn, now()).await.unwrap();

        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, peer);
        assert_eq!(chats[0].name.as_deref(), Some("Carla"));
        assert_eq!(chats[0].timestamp, now() - Duration::minutes(1));
    }

    #[tokio::test]
    async fn recent_chats_applies_limit_after_dedupe() {
        let history = MessageHistory::in_memory();
        let peer = "555155555555";
        history
            .record(
                lid_dm(
                    "LID",
                    "888888888888888@lid",
                    Some(peer),
                    false,
                    Some("Duda"),
                    now() - Duration::minutes(2),
                ),
                now(),
            )
            .await
            .unwrap();
        let mut pn = message("PN", peer, now() - Duration::minutes(1));
        pn.account = Account::Personal;
        history.record(pn, now()).await.unwrap();
        history
            .record(
                lid_dm(
                    "OTHER",
                    "999999999999999@lid",
                    Some("555144444444"),
                    false,
                    Some("Eva"),
                    now(),
                ),
                now(),
            )
            .await
            .unwrap();

        let chats = history.recent_chats(None, None, 1, now()).await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].id, "555144444444");
    }

    #[tokio::test]
    async fn from_me_dm_with_none_phone_does_not_overwrite_chats_phone() {
        let history = MessageHistory::in_memory();
        let chat_id = "101010101010101@lid";
        let peer = "555133333333";
        history
            .record(
                lid_dm(
                    "IN",
                    chat_id,
                    Some(peer),
                    false,
                    Some("Ana"),
                    now() - Duration::minutes(2),
                ),
                now(),
            )
            .await
            .unwrap();
        history
            .record(
                lid_dm("OUT", chat_id, None, true, Some("Leonardo"), now()),
                now(),
            )
            .await
            .unwrap();

        let stored = history
            .known_chat_name(Account::Personal, chat_id)
            .await
            .unwrap();
        assert!(stored.is_none() || stored.as_deref() != Some("Leonardo"));
        let chats = history.recent_chats(None, None, 10, now()).await.unwrap();
        assert_eq!(chats[0].id, peer);
    }

    #[tokio::test]
    async fn sent_direct_message_phone_is_found_only_for_our_direct_chat() {
        let history = MessageHistory::in_memory();
        let phone = "555188888888";
        let mut sent = message("3EB0DC9A85CF71F551DC2B", phone, now());
        sent.from_me = true;
        sent.kind = "buttons";
        history.record(sent, now()).await.unwrap();
        assert_eq!(
            history
                .phone_of_sent_direct_message(Account::Primary, "3EB0DC9A85CF71F551DC2B")
                .await
                .unwrap()
                .as_deref(),
            Some(phone)
        );

        history
            .record(message("3EB0INBOUND", phone, now()), now())
            .await
            .unwrap();
        assert_eq!(
            history
                .phone_of_sent_direct_message(Account::Primary, "3EB0INBOUND")
                .await
                .unwrap(),
            None
        );

        let mut group = group_message("3EB0GROUP", "120363021033254949@g.us", None, now());
        group.from_me = true;
        history.record(group, now()).await.unwrap();
        assert_eq!(
            history
                .phone_of_sent_direct_message(Account::Primary, "3EB0GROUP")
                .await
                .unwrap(),
            None
        );
        let stored = history
            .message_by_id(Account::Primary, "3EB0GROUP", now())
            .await
            .unwrap()
            .expect("group row");
        assert_eq!(stored.chat_id, "120363021033254949@g.us");
        assert!(stored.is_group);
        assert!(!stored.has_media);
        assert_eq!(
            history
                .phone_of_sent_direct_message(Account::Primary, "3EB0MISSING")
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn peer_phone_from_outbound_jids_never_needs_sender() {
        let pn = Jid::pn("555188888888");
        let lid = Jid::lid("140535792717872");
        assert_eq!(
            peer_phone_from_outbound_jids(&pn, None, None).as_deref(),
            Some("555188888888")
        );
        assert_eq!(
            peer_phone_from_outbound_jids(&lid, Some(&pn), None).as_deref(),
            Some("555188888888")
        );
        assert_eq!(
            peer_phone_from_outbound_jids(&lid, None, Some(&pn)).as_deref(),
            Some("555188888888")
        );
        assert_eq!(peer_phone_from_outbound_jids(&lid, None, None), None);
        assert_eq!(peer_phone_from_outbound_jids(&lid, Some(&lid), None), None);
    }

    #[tokio::test]
    async fn recent_messages_include_stored_document_metadata() {
        let history = MessageHistory::in_memory();
        let mut document = group_message("3EB0DOC", "120363021033254949@g.us", Some("Ops"), now());
        document.kind = "document";
        document.text = "[documento: contrato.pdf]".to_owned();
        history.record(document, now()).await.unwrap();
        history
            .record_media(
                Account::Primary,
                "3EB0DOC",
                "120363021033254949@g.us",
                StoredMedia {
                    media_type: "document".to_owned(),
                    filename: Some("contrato.pdf".to_owned()),
                    mimetype: Some("application/pdf".to_owned()),
                    size: Some(2048),
                    direct_path: Some("/v/t62/contrato".to_owned()),
                    media_key: Some(vec![1; 32]),
                    file_sha256: Some(vec![2; 32]),
                    file_enc_sha256: Some(vec![3; 32]),
                    file_length: Some(2048),
                },
                now(),
                now(),
            )
            .await
            .unwrap();

        let messages = history
            .recent(
                ChatFilter::ChatId("120363021033254949@g.us".into()),
                Some(Account::Primary),
                10,
                now(),
            )
            .await
            .unwrap();
        assert_eq!(messages.len(), 1);
        assert!(messages[0].has_media);
        assert_eq!(messages[0].media_type.as_deref(), Some("document"));
        assert_eq!(messages[0].filename.as_deref(), Some("contrato.pdf"));
        assert_eq!(messages[0].mimetype.as_deref(), Some("application/pdf"));
        assert_eq!(messages[0].size, Some(2048));

        let json = serde_json::to_value(&messages[0]).unwrap();
        assert_eq!(json["has_media"], true);
        assert_eq!(json["media_type"], "document");
        assert_eq!(json["filename"], "contrato.pdf");
        assert_eq!(json["kind"], "document");
        assert_eq!(json["text"], "[documento: contrato.pdf]");
    }

    #[test]
    fn fold_key_is_case_and_accent_insensitive() {
        assert!(fold_key("Preto no Branco").contains(&fold_key("branco")));
        assert!(fold_key("São Paulo").contains(&fold_key("sao")));
        assert!(!fold_key("Equipe Fiscal").contains(&fold_key("vendas")));
    }

    #[test]
    fn name_matches_query_is_case_and_accent_insensitive() {
        assert!(super::name_matches_query("Grande Família", None));
        assert!(super::name_matches_query("Grande Família", Some("")));
        assert!(super::name_matches_query("Grande Família", Some("FAMILIA")));
        assert!(super::name_matches_query("Equipe PnB", Some("equipe")));
        assert!(!super::name_matches_query("Equipe PnB", Some("vendas")));
    }

    fn chat_jid(value: &str) -> Jid {
        value.parse().expect("jid")
    }

    #[test]
    fn status_broadcast_is_not_a_conversation() {
        let chat = chat_jid("status@broadcast");
        assert!(chat.is_status_broadcast());
        assert!(!is_conversation(&chat));
    }

    #[test]
    fn generic_broadcast_is_not_a_conversation() {
        let chat = chat_jid("123456789@broadcast");
        assert!(chat.is_broadcast_list());
        assert!(!chat.is_status_broadcast());
        assert!(!is_conversation(&chat));
    }

    #[test]
    fn newsletter_is_not_a_conversation() {
        let chat = chat_jid("120363298765432100@newsletter");
        assert!(chat.is_newsletter());
        assert!(!is_conversation(&chat));
    }

    #[test]
    fn direct_and_group_chats_stay_conversations() {
        assert!(is_conversation(&chat_jid("5551888888888@s.whatsapp.net")));
        assert!(is_conversation(&chat_jid("120363021033254949@g.us")));
    }
}
