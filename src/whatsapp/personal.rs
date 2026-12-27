use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::RwLock;
use tracing::{error, info, warn};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::waproto::whatsapp::device_props::PlatformType;

use crate::{
    assistant::{AssistantStore, PersonalMessage, is_personal_dm, to_chrono},
    error::AppError,
    history::{
        Account, MessageHistory, counterpart_phone, discard_if_non_conversational,
        name_matches_query, record_seen,
    },
    observer::{message_text, parse_group_id},
    transcribe::Transcriber,
    whatsapp::client::Jid,
    whatsapp::phone::{ClientLookup, SharedPhoneResolver},
    whatsapp::service::{
        GroupSummary, StoredQuote, mask_phone, message_replying_to, summarize_participating_groups,
    },
};

const MAX_QUOTES: usize = 2_000;

/// Personal WhatsApp session. Inbound stays listen-only except for the
/// dedicated MCP send path, which does not arm the assistant or check-in.
pub struct PersonalSession {
    client: Arc<Client>,
    current_qr: Arc<RwLock<Option<String>>>,
    quotes: Arc<RwLock<HashMap<String, StoredQuote>>>,
    phones: SharedPhoneResolver,
}

impl PersonalSession {
    pub async fn start(
        database_path: &Path,
        store: Arc<AssistantStore>,
        history: Duration,
        silence: Duration,
        messages: Arc<MessageHistory>,
        transcriber: Arc<Transcriber>,
        phones: SharedPhoneResolver,
    ) -> whatsapp_rust::anyhow::Result<(Self, BotHandle)> {
        if let Some(parent) = database_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let backend = SqliteStore::new(database_path.to_string_lossy().as_ref()).await?;
        let current_qr = Arc::new(RwLock::new(None));
        let qr_for_callback = Arc::clone(&current_qr);
        let qr_after_connect = Arc::clone(&current_qr);
        let had_connected = Arc::new(AtomicBool::new(false));
        let had_connected_callback = Arc::clone(&had_connected);
        let quotes: Arc<RwLock<HashMap<String, StoredQuote>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let quotes_for_messages = Arc::clone(&quotes);

        let bot = Bot::builder()
            .with_backend(backend)
            .with_device_props(
                DevicePropsOverride::new()
                    .with_os("macOS")
                    .with_platform_type(PlatformType::CHROME),
            )
            .keep_phone_notifications()
            .on_qr_code(move |code, _timeout| {
                let current_qr = Arc::clone(&qr_for_callback);
                async move {
                    *current_qr.write().await = Some(code);
                    info!("Personal WhatsApp pairing QR code received");
                }
            })
            .on_connected(move |_client| {
                let current_qr = Arc::clone(&qr_after_connect);
                let was_connected = had_connected_callback.swap(true, Ordering::AcqRel);
                async move {
                    *current_qr.write().await = None;
                    if was_connected {
                        info!(
                            "Personal WhatsApp reconnected; staying unavailable so the phone keeps notifications"
                        );
                    } else {
                        info!(
                            "Personal WhatsApp connected; staying unavailable so the phone keeps notifications"
                        );
                    }
                }
            })
            .on_event_for(&[EventKind::Disconnected], |_event, _client| async move {
                warn!("Personal WhatsApp disconnected; the library will manage reconnection");
            })
            .on_logged_out(|_event| async move {
                warn!("Personal WhatsApp device was logged out");
            })
            .on_message(move |ctx| {
                let store = Arc::clone(&store);
                let messages = Arc::clone(&messages);
                let transcriber = Arc::clone(&transcriber);
                let quotes = Arc::clone(&quotes_for_messages);
                async move {
                    if discard_if_non_conversational(Account::Personal, &ctx) {
                        return;
                    }
                    let body = transcriber.display_text_for(&ctx).await;
                    if is_personal_dm(ctx.info.source.is_group, &ctx.info.source.chat) {
                        record_seen(&messages, Account::Personal, &ctx, body.as_deref()).await;
                    }
                    remember_quote(&quotes, &ctx).await;
                    record_personal_message(&store, &ctx, history, silence, body).await;
                }
            })
            .build()
            .await?;

        let handle = bot.spawn();
        let session = Self {
            client: handle.client(),
            current_qr,
            quotes,
            phones,
        };
        Ok((session, handle))
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    pub async fn current_qr(&self) -> Option<String> {
        self.current_qr.read().await.clone()
    }

    /// Sends plain text on the personal session. Does not record history:
    /// the caller persists `account = personal` and the assistant store.
    pub async fn send_text(
        &self,
        phone: String,
        message: String,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let masked_phone = mask_phone(&phone);
        if !self.client.is_connected() {
            warn!(phone = %masked_phone, "Personal WhatsApp send rejected because it is disconnected");
            return Err(AppError::PersonalNotConnected);
        }

        info!(phone = %masked_phone, "Personal WhatsApp message send requested");
        let resolved = self
            .phones
            .resolve(&ClientLookup::new(&self.client), &phone)
            .await
            .inspect_err(|error| {
                if matches!(
                    error,
                    AppError::InvalidRequest("Phone number is not registered on WhatsApp")
                ) {
                    warn!(phone = %masked_phone, "Personal WhatsApp send rejected because recipient is not registered");
                } else {
                    error!(phone = %masked_phone, error = %error, "Personal WhatsApp contact verification failed");
                }
            })?;
        let recipient = Jid::pn(resolved);

        let payload = self.quoted_or_plain(message, reply_to.as_deref()).await;
        let message_id = self.client.generate_message_id();
        let send_options = SendOptions::default().with_message_id(message_id.clone());
        match self
            .client
            .send_message_with_options(recipient, payload, send_options)
            .await
        {
            Ok(result) => {
                info!(
                    message_id = %result.message_id,
                    phone = %masked_phone,
                    "Personal WhatsApp message submitted to WhatsApp"
                );
                Ok(result.message_id)
            }
            Err(error) => {
                error!(phone = %masked_phone, error = %error, "Personal WhatsApp message send failed");
                if !self.client.is_connected() {
                    Err(AppError::PersonalNotConnected)
                } else {
                    Err(AppError::WhatsAppSendFailed)
                }
            }
        }
    }

    /// Sends plain text to a group JID (`...@g.us`) on the personal session.
    /// The session must already participate in that group.
    pub async fn send_group_text(
        &self,
        group_id: String,
        message: String,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let group_id = parse_group_id(&group_id)?;
        if !self.client.is_connected() {
            warn!(group_id = %group_id, "Personal WhatsApp group send rejected because it is disconnected");
            return Err(AppError::PersonalNotConnected);
        }
        self.ensure_participating_group(&group_id).await?;
        let payload = self.quoted_or_plain(message, reply_to.as_deref()).await;
        let recipient: Jid = group_id
            .parse()
            .map_err(|_| AppError::InvalidRequest("Invalid group id"))?;
        info!(group_id = %group_id, "Personal WhatsApp group message send requested");
        let message_id = self.client.generate_message_id();
        let send_options = SendOptions::default().with_message_id(message_id.clone());
        match self
            .client
            .send_message_with_options(recipient, payload, send_options)
            .await
        {
            Ok(result) => {
                info!(
                    message_id = %result.message_id,
                    group_id = %group_id,
                    "Personal WhatsApp group message submitted to WhatsApp"
                );
                Ok(result.message_id)
            }
            Err(error) => {
                error!(group_id = %group_id, error = %error, "Personal WhatsApp group message send failed");
                if !self.client.is_connected() {
                    Err(AppError::PersonalNotConnected)
                } else {
                    Err(AppError::WhatsAppSendFailed)
                }
            }
        }
    }

    /// Groups this personal session already participates in, from
    /// `get_participating`. Independent of the 24-hour message history.
    pub async fn list_groups(&self, query: Option<&str>) -> Result<Vec<GroupSummary>, AppError> {
        Ok(summarize_participating_groups(
            self.participating_groups()
                .await?
                .into_iter()
                .map(|(jid, metadata)| {
                    (
                        jid.to_string(),
                        metadata.subject,
                        metadata.size.or(Some(metadata.participants.len() as u32)),
                    )
                }),
            query,
            name_matches_query,
        ))
    }

    async fn participating_groups(
        &self,
    ) -> Result<HashMap<Jid, whatsapp_rust::GroupMetadata>, AppError> {
        if !self.client.is_connected() {
            return Err(AppError::PersonalNotConnected);
        }
        self.client
            .groups()
            .get_participating()
            .await
            .map_err(|error| {
                error!(error = %error, "Failed to list participating personal WhatsApp groups");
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

    async fn quoted_or_plain(&self, message: String, reply_to: Option<&str>) -> wa::Message {
        let Some(reply_to) = reply_to.map(str::trim).filter(|id| !id.is_empty()) else {
            return wa::Message::text(message);
        };
        let quote = self.quotes.read().await.get(reply_to).cloned();
        match quote.and_then(|quote| message_replying_to(message.clone(), &quote)) {
            Some(quoted) => quoted,
            None => {
                warn!(
                    reply_to,
                    "Personal reply target was not available; sending without quote"
                );
                wa::Message::text(message)
            }
        }
    }
}

async fn remember_quote(quotes: &RwLock<HashMap<String, StoredQuote>>, ctx: &MessageContext) {
    if ctx.info.source.is_from_me {
        return;
    }
    if !ctx.info.source.is_group && !is_personal_dm(ctx.info.source.is_group, &ctx.info.source.chat)
    {
        return;
    }
    if message_text(&ctx.message).is_none() {
        return;
    }
    let quote = StoredQuote {
        message_id: ctx.info.id.clone(),
        sender_jid: ctx.info.source.sender.to_non_ad().to_string(),
        chat_jid: ctx.info.source.chat.to_non_ad().to_string(),
        quoted_message: ctx.message.get_base_message().clone(),
        created_at: Instant::now(),
    };
    let mut stored = quotes.write().await;
    stored.insert(quote.message_id.clone(), quote);
    if stored.len() <= MAX_QUOTES {
        return;
    }
    let oldest = stored
        .iter()
        .min_by_key(|(_, quote)| quote.created_at)
        .map(|(id, _)| id.clone());
    if let Some(id) = oldest {
        stored.remove(&id);
    }
}

async fn record_personal_message(
    store: &AssistantStore,
    ctx: &MessageContext,
    history: Duration,
    silence: Duration,
    text: Option<String>,
) {
    if !is_personal_dm(ctx.info.source.is_group, &ctx.info.source.chat) {
        return;
    }
    let Some(text) = text.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    let phone = counterpart_phone(ctx).await;
    if let Err(error) = store
        .record(
            PersonalMessage {
                chat_id: ctx.info.source.chat.to_string(),
                phone,
                sender_name: ctx.info.push_name.clone(),
                message_id: ctx.info.id.clone(),
                from_me: ctx.info.source.is_from_me,
                text,
                at: ctx.info.timestamp,
            },
            chrono::Utc::now(),
            to_chrono(history),
            to_chrono(silence),
        )
        .await
    {
        warn!(error = %error, "Personal message was not stored");
    }
}

#[cfg(test)]
mod tests {
    use super::Jid;
    use crate::{
        history::name_matches_query,
        whatsapp::service::{GroupSummary, summarize_participating_groups},
    };

    fn participating_fixture() -> Vec<(String, String, Option<u32>)> {
        vec![
            (
                "120363021033254949@g.us".to_owned(),
                "Equipe PnB".to_owned(),
                Some(8),
            ),
            (
                "120363199999999999@g.us".to_owned(),
                "Grande Família".to_owned(),
                Some(21),
            ),
            (
                "120363188888888888@g.us".to_owned(),
                "Outro grupo".to_owned(),
                Some(3),
            ),
        ]
    }

    #[test]
    fn participating_group_jid_maps_to_g_us_chat_id_and_subject() {
        let jid: Jid = "120363021033254949@g.us".parse().expect("group jid");
        assert!(jid.to_string().ends_with("@g.us"));

        let groups = summarize_participating_groups(
            [(jid.to_string(), "Equipe PnB".to_owned(), Some(8))],
            None,
            name_matches_query,
        );
        assert_eq!(
            groups,
            vec![GroupSummary {
                id: "120363021033254949@g.us".to_owned(),
                name: "Equipe PnB".to_owned(),
                size: Some(8),
            }]
        );
        assert!(groups[0].id.ends_with("@g.us"));
    }

    #[test]
    fn personal_group_list_filters_by_name_ignoring_case_and_accents() {
        let by_case = summarize_participating_groups(
            participating_fixture(),
            Some("equipe pnb"),
            name_matches_query,
        );
        assert_eq!(by_case.len(), 1);
        assert_eq!(by_case[0].id, "120363021033254949@g.us");
        assert_eq!(by_case[0].name, "Equipe PnB");

        let by_accent = summarize_participating_groups(
            participating_fixture(),
            Some("familia"),
            name_matches_query,
        );
        assert_eq!(by_accent.len(), 1);
        assert_eq!(by_accent[0].id, "120363199999999999@g.us");
        assert_eq!(by_accent[0].name, "Grande Família");

        let none = summarize_participating_groups(
            participating_fixture(),
            Some("vendas"),
            name_matches_query,
        );
        assert!(none.is_empty());

        let all = summarize_participating_groups(participating_fixture(), None, name_matches_query);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "Equipe PnB");
        assert_eq!(all[1].name, "Grande Família");
        assert_eq!(all[2].name, "Outro grupo");
        assert!(all.iter().all(|group| group.id.ends_with("@g.us")));
    }
}
