use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::sync::RwLock;
use tracing::{info, warn};
use whatsapp_rust::prelude::*;
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::waproto::whatsapp::device_props::PlatformType;

use crate::{
    assistant::{AssistantStore, PersonalMessage, is_personal_dm, to_chrono},
    observer::{message_text, phone_from_jids, resolve_sender_phone},
};

/// Read-only personal WhatsApp session. It has no send method.
pub struct PersonalSession {
    client: Arc<Client>,
    current_qr: Arc<RwLock<Option<String>>>,
}

impl PersonalSession {
    pub async fn start(
        database_path: &Path,
        store: Arc<AssistantStore>,
        history: Duration,
        silence: Duration,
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
                async move {
                    record_personal_message(&store, &ctx, history, silence).await;
                }
            })
            .build()
            .await?;

        let handle = bot.spawn();
        let session = Self {
            client: handle.client(),
            current_qr,
        };
        Ok((session, handle))
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    pub async fn current_qr(&self) -> Option<String> {
        self.current_qr.read().await.clone()
    }
}

async fn record_personal_message(
    store: &AssistantStore,
    ctx: &MessageContext,
    history: Duration,
    silence: Duration,
) {
    if !is_personal_dm(ctx.info.source.is_group, &ctx.info.source.chat) {
        return;
    }
    let Some(text) = message_text(&ctx.message) else {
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

async fn counterpart_phone(ctx: &MessageContext) -> Option<String> {
    let source = &ctx.info.source;
    if source.is_from_me {
        if let Some(phone) = phone_from_jids(&source.chat, source.recipient_alt.as_ref()) {
            return Some(phone);
        }
        if let Some(recipient) = source.recipient.as_ref()
            && let Some(phone) = phone_from_jids(recipient, source.recipient_alt.as_ref())
        {
            return Some(phone);
        }
    }
    if let Some(phone) = phone_from_jids(&source.sender, source.sender_alt.as_ref()) {
        return Some(phone);
    }
    resolve_sender_phone(ctx)
        .await
        .or_else(|| phone_from_jids(&source.chat, source.sender_alt.as_ref()))
}
