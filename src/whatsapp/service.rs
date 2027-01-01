use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::{Mutex, RwLock};
use tracing::{error, info, warn};
use whatsapp_rust::prelude::*;
use whatsapp_rust::proto_helpers::build_quote_context_with_info;
use whatsapp_rust::wacore::store::DevicePropsOverride;
use whatsapp_rust::waproto::whatsapp::device_props::PlatformType;

use crate::{
    config::InboundWebhook,
    error::AppError,
    history::{Account, MessageHistory, NewMessage, discard_if_non_conversational, record_seen},
    observer::{
        Observer, ObserverStore, SharedObserverStore, dispatch_if_watched, dispatch_inbound,
        matches_group_query, message_text, observer_store_path, parse_group_id,
        resolve_sender_phone, validate_bearer_token, validate_webhook_url, webhook_http_client,
    },
    takeover::TakeoverGate,
    transcribe::Transcriber,
    whatsapp::client::{Client, Jid},
    whatsapp::phone::{ClientLookup, SharedPhoneResolver, without_brazil_ninth_digit},
};
use whatsapp_rust::wacore_binary::JidExt;

/// A long-lived WhatsApp client shared by every HTTP request.
pub struct WhatsAppService {
    client: Arc<Client>,
    current_qr: Arc<RwLock<Option<String>>>,
    tracked_messages: TrackedMessages,
    observers: SharedObserverStore,
    cues: ConversationCues,
    history: Arc<MessageHistory>,
    phones: SharedPhoneResolver,
    takeover: TakeoverGate,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
    pub size: Option<u32>,
}

/// Maps participating-group metadata to the public summary, keeps groups whose
/// subject matches `query`, and sorts by name then id.
pub(crate) fn summarize_participating_groups(
    groups: impl IntoIterator<Item = (String, String, Option<u32>)>,
    query: Option<&str>,
    name_matches: impl Fn(&str, Option<&str>) -> bool,
) -> Vec<GroupSummary> {
    let mut groups: Vec<_> = groups
        .into_iter()
        .map(|(id, name, size)| GroupSummary { id, name, size })
        .filter(|group| name_matches(&group.name, query))
        .collect();
    groups.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    groups
}

type TrackedMessages = Arc<RwLock<HashMap<String, TrackedMessage>>>;

/// How far a tracked outgoing message has gotten.
///
/// Progress is `sent` → `server_ack` → `delivered` → `read`, and a later
/// event never moves that backwards: `read` stays `read` when a delivery
/// receipt shows up after it. `failed` is a server nack, a `ReceiptType::Sent`
/// receipt (sent but not delivered: the peer is feature-incapable), or
/// `ReceiptType::ServerError`. It replaces `sent` and `server_ack` and then
/// sticks, unless a later `delivered` or `read` arrives — those mean a device
/// did get the message. `played` is stored as `read`. Other receipt types are
/// ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Sent,
    ServerAck,
    Delivered,
    Read,
    Failed,
}

#[derive(Clone)]
struct TrackedMessage {
    masked_phone: String,
    created_at: Instant,
    status: DeliveryStatus,
}

const TRACKED_MESSAGE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_TRACKED_MESSAGES: usize = 10_000;
const TYPING_REFRESH: Duration = Duration::from_secs(20);
const TYPING_LIMIT: Duration = Duration::from_secs(2 * 60);
const MAX_QUOTES: usize = 2_000;

#[derive(Clone)]
struct ConversationCues {
    quotes: Arc<RwLock<HashMap<String, StoredQuote>>>,
    typing: Arc<Mutex<HashMap<String, TypingSession>>>,
    typing_generation: Arc<AtomicU64>,
}

#[derive(Clone)]
pub(crate) struct StoredQuote {
    pub(crate) message_id: String,
    pub(crate) sender_jid: String,
    pub(crate) chat_jid: String,
    pub(crate) quoted_message: wa::Message,
    pub(crate) created_at: Instant,
}

struct TypingSession {
    generation: u64,
    chat_jid: String,
    stop: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl WhatsAppService {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        database_path: &Path,
        inbound_webhook: Option<InboundWebhook>,
        assistant: Option<crate::assistant::AssistantGate>,
        checkin: Option<crate::checkin::CheckinGate>,
        history: Arc<MessageHistory>,
        transcriber: Arc<Transcriber>,
        phones: SharedPhoneResolver,
        takeover: TakeoverGate,
    ) -> whatsapp_rust::anyhow::Result<(Self, BotHandle)> {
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
        let cues = ConversationCues::new();
        let cues_for_messages = cues.clone();
        let history_for_messages = Arc::clone(&history);
        let takeover_for_messages = takeover.clone();
        let takeover_for_sends = takeover.clone();

        let bot = Bot::builder()
            .with_backend(store)
            .with_device_props(
                DevicePropsOverride::new()
                    .with_os("macOS")
                    .with_platform_type(PlatformType::CHROME),
            )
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
                    let next = match error_code {
                        Some(_) => DeliveryStatus::Failed,
                        None => DeliveryStatus::ServerAck,
                    };
                    let Some(tracked_message) =
                        note_delivery_status(&tracked_messages, &message_id, next).await
                    else {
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
                    let next = status_from_receipt(&receipt.r#type);
                    let receipt_type = format!("{:?}", receipt.r#type);
                    for message_id in message_ids {
                        if let Some(next) = next {
                            note_delivery_status(&tracked_messages, &message_id, next).await;
                        }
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
            .on_logged_out(|_event| async move {
                warn!("WhatsApp device was logged out");
            })
            .on_message(move |ctx| {
                let observers = Arc::clone(&observers_for_messages);
                let http = webhook_http.clone();
                let inbound_webhook = inbound_webhook.clone();
                let assistant = assistant.clone();
                let checkin = checkin.clone();
                let cues = cues_for_messages.clone();
                let history = Arc::clone(&history_for_messages);
                let transcriber = Arc::clone(&transcriber);
                let takeover = takeover_for_messages.clone();
                async move {
                    if discard_if_non_conversational(Account::Primary, &ctx) {
                        return;
                    }
                    let body = transcriber
                        .display_text_for(&ctx)
                        .await
                        .or_else(|| crate::inbound_media::media_placeholder(&ctx.message));
                    record_seen(&history, Account::Primary, &ctx, body.as_deref()).await;
                    takeover.observe_outgoing(&ctx).await;
                    note_direct_message(&cues, &ctx).await;
                    dispatch_if_watched(&observers, &http, &ctx, body.clone()).await;
                    dispatch_inbound(
                        &http,
                        inbound_webhook.as_ref(),
                        &ctx,
                        assistant.as_ref(),
                        checkin.as_ref(),
                        &history,
                        Some(&takeover),
                        body,
                    )
                    .await;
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
            cues,
            history,
            phones,
            takeover: takeover_for_sends,
        };
        Ok((service, handle))
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    /// Downloads and decrypts inbound media from WhatsApp's CDN using stored keys.
    pub async fn download_inbound_media(
        &self,
        params: &whatsapp_rust::download::DownloadParams,
    ) -> Result<Vec<u8>, AppError> {
        if !self.is_connected() {
            return Err(AppError::WhatsAppNotConnected);
        }
        self.client
            .download_from_params(params)
            .await
            .map_err(|error| {
                tracing::warn!(
                    error = %crate::media::redact_urls_in_text(&error.to_string()),
                    "Inbound WhatsApp media download failed"
                );
                AppError::MediaDownloadFailed
            })
    }

    pub async fn current_qr(&self) -> Option<String> {
        self.current_qr.read().await.clone()
    }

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
            matches_group_query,
        ))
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

    pub async fn send_text(
        &self,
        phone: String,
        message: String,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let payload = self
            .quoted_or_plain(message.clone(), reply_to.as_deref())
            .await;
        self.send_message(phone, payload, Sent::new("text", message))
            .await
    }

    /// Sends plain text to a group JID (`...@g.us`). The session must already
    /// participate in that group. `reply_to` quotes a remembered inbound
    /// message from that chat when the id is still in memory.
    pub async fn send_group_text(
        &self,
        group_id: String,
        message: String,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let group_id = parse_group_id(&group_id)?;
        self.ensure_participating_group(&group_id).await?;
        let payload = self
            .quoted_or_plain(message.clone(), reply_to.as_deref())
            .await;
        self.send_group_message(group_id, payload, Sent::new("text", message))
            .await
    }

    /// Sends a native interactive message with quick-reply buttons.
    pub async fn send_buttons(
        &self,
        phone: String,
        message: String,
        buttons: Vec<(String, String)>,
    ) -> Result<String, AppError> {
        let sent = Sent::new("buttons", message.clone());
        self.send_message(phone, quick_reply_message(message, buttons), sent)
            .await
    }

    /// Sends `contact_phone` to `to` as a WhatsApp contact card.
    ///
    /// `contact_phone` is already normalized. The card's `waid` is the phone
    /// WhatsApp registered, including the ninth digit when that is the live JID.
    pub async fn send_contact(
        &self,
        to: String,
        name: String,
        contact_phone: String,
    ) -> Result<String, AppError> {
        let wa_user = self.contact_wa_user(&contact_phone).await;
        let vcard = contact_vcard(&name, &wa_user);
        let message = contact_card_message(name.clone(), vcard);
        let sent = Sent::new("contact", format!("[contato: {name}]"));
        self.send_message(to, message, sent).await
    }

    /// Delivery state for a message this process submitted, if it is still tracked.
    pub async fn message_delivery_status(&self, message_id: &str) -> Option<DeliveryStatus> {
        delivery_status(&self.tracked_messages, message_id).await
    }

    async fn contact_wa_user(&self, phone: &str) -> String {
        self.phones
            .resolve_or_fallback(&ClientLookup::new(&self.client), phone)
            .await
    }

    pub async fn save_contact(
        &self,
        phone: String,
        full_name: String,
        first_name: String,
    ) -> Result<(), AppError> {
        let masked_phone = mask_phone(&phone);
        if !self.client.is_connected() {
            warn!(phone = %masked_phone, "WhatsApp contact rejected because it is disconnected");
            return Err(AppError::WhatsAppNotConnected);
        }
        let recipient = Jid::pn(phone);
        info!(phone = %masked_phone, "WhatsApp contact save requested");
        self.client
            .chat_actions()
            .save_contact(&recipient, Some(full_name), Some(first_name), true)
            .await
            .map_err(|error| {
                error!(phone = %masked_phone, error = %error, "WhatsApp contact save failed");
                AppError::WhatsAppSendFailed
            })
    }

    /// Sends plain text with `copy_code` in bold.
    pub async fn send_copy_code(
        &self,
        phone: String,
        message: String,
        copy_code: String,
    ) -> Result<String, AppError> {
        let message = bold_copy_code(message, &copy_code);
        let sent = Sent::new("code", message.clone());
        self.send_message(phone, wa::Message::text(message), sent)
            .await
    }

    /// Encrypts and uploads an MP4 to WhatsApp's CDN, then sends it as a video
    /// message with an optional caption.
    pub async fn send_video(
        &self,
        phone: String,
        video: Vec<u8>,
        caption: Option<String>,
    ) -> Result<String, AppError> {
        let masked_phone = mask_phone(&phone);
        if !self.client.is_connected() {
            warn!(phone = %masked_phone, "WhatsApp video rejected because it is disconnected");
            return Err(AppError::WhatsAppNotConnected);
        }
        let size = video.len();
        let upload = self
            .client
            .upload(
                video,
                whatsapp_rust::wacore::download::MediaType::Video,
                whatsapp_rust::upload::UploadOptions::default(),
            )
            .await
            .map_err(|error| {
                error!(phone = %masked_phone, size, error = %error, "WhatsApp video upload failed");
                AppError::WhatsAppSendFailed
            })?;
        info!(phone = %masked_phone, size, "WhatsApp video uploaded");
        let sent = Sent::new(
            "video",
            caption.clone().unwrap_or_else(|| "[vídeo]".to_owned()),
        );
        let message = whatsapp_rust::media::video_message(
            upload,
            whatsapp_rust::media::VideoOptions {
                caption,
                ..Default::default()
            },
        );
        self.send_message(phone, message, sent).await
    }

    /// Encrypts and uploads an image to WhatsApp's CDN, then sends it with an
    /// optional caption. When `reply_to` matches a remembered inbound DM, the
    /// image quotes that message; otherwise it is sent without a quote.
    pub async fn send_image(
        &self,
        phone: String,
        image: Vec<u8>,
        caption: Option<String>,
        mimetype: Option<String>,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let masked_phone = mask_phone(&phone);
        let (message, sent) = self
            .uploaded_image_message(
                image,
                caption,
                mimetype,
                reply_to,
                ImageUploadTarget::Phone(&masked_phone),
            )
            .await?;
        self.send_message(phone, message, sent).await
    }

    /// Encrypts and uploads a document to WhatsApp's CDN, then sends it with
    /// optional caption, filename and mimetype. When `reply_to` matches a
    /// remembered inbound DM, the document quotes that message.
    pub async fn send_document(
        &self,
        phone: String,
        document: Vec<u8>,
        caption: Option<String>,
        mimetype: String,
        filename: String,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let masked_phone = mask_phone(&phone);
        let (message, sent) = self
            .uploaded_document_message(
                document,
                caption,
                mimetype,
                filename,
                reply_to,
                ImageUploadTarget::Phone(&masked_phone),
            )
            .await?;
        self.send_message(phone, message, sent).await
    }

    /// Encrypts and uploads a document, then sends it to a group JID (`...@g.us`).
    /// The session must already participate in that group. `caption` and
    /// `reply_to` are optional; a group quote uses the original author without
    /// the device suffix, same as [`Self::send_group_image`].
    pub async fn send_group_document(
        &self,
        group_id: String,
        document: Vec<u8>,
        caption: Option<String>,
        mimetype: String,
        filename: String,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let group_id = parse_group_id(&group_id)?;
        self.ensure_participating_group(&group_id).await?;
        let (message, sent) = self
            .uploaded_document_message(
                document,
                caption,
                mimetype,
                filename,
                reply_to,
                ImageUploadTarget::Group(&group_id),
            )
            .await?;
        self.send_group_message(group_id, message, sent).await
    }

    async fn uploaded_document_message(
        &self,
        document: Vec<u8>,
        caption: Option<String>,
        mimetype: String,
        filename: String,
        reply_to: Option<String>,
        target: ImageUploadTarget<'_>,
    ) -> Result<(wa::Message, Sent), AppError> {
        if !self.client.is_connected() {
            match target {
                ImageUploadTarget::Phone(phone) => {
                    warn!(phone = %phone, "WhatsApp document rejected because it is disconnected");
                }
                ImageUploadTarget::Group(group_id) => {
                    warn!(group_id = %group_id, "WhatsApp document rejected because it is disconnected");
                }
            }
            return Err(AppError::WhatsAppNotConnected);
        }
        let size = document.len();
        let upload = self
            .client
            .upload(
                document,
                whatsapp_rust::wacore::download::MediaType::Document,
                whatsapp_rust::upload::UploadOptions::default(),
            )
            .await
            .map_err(|error| {
                match target {
                    ImageUploadTarget::Phone(phone) => {
                        error!(phone = %phone, size, error = %error, "WhatsApp document upload failed");
                    }
                    ImageUploadTarget::Group(group_id) => {
                        error!(group_id = %group_id, size, error = %error, "WhatsApp document upload failed");
                    }
                }
                AppError::WhatsAppSendFailed
            })?;
        match target {
            ImageUploadTarget::Phone(phone) => {
                info!(phone = %phone, size, "WhatsApp document uploaded");
            }
            ImageUploadTarget::Group(group_id) => {
                info!(group_id = %group_id, size, "WhatsApp document uploaded");
            }
        }
        let context_info = self.quote_context(reply_to.as_deref()).await;
        let sent = Sent::new(
            "document",
            caption
                .clone()
                .unwrap_or_else(|| format!("[documento: {filename}]")),
        );
        let message = whatsapp_rust::media::document_message(
            upload,
            whatsapp_rust::media::DocumentOptions {
                caption,
                mimetype: Some(mimetype),
                file_name: Some(filename),
                title: None,
                context_info,
                ..Default::default()
            },
        );
        Ok((message, sent))
    }

    /// Encrypts and uploads an image, then sends it to a group JID (`...@g.us`).
    /// The session must already participate in that group. `caption` and
    /// `reply_to` are optional; a group quote uses the original author without
    /// the device suffix, same as [`Self::send_group_text`].
    pub async fn send_group_image(
        &self,
        group_id: String,
        image: Vec<u8>,
        caption: Option<String>,
        mimetype: Option<String>,
        reply_to: Option<String>,
    ) -> Result<String, AppError> {
        let group_id = parse_group_id(&group_id)?;
        self.ensure_participating_group(&group_id).await?;
        let (message, sent) = self
            .uploaded_image_message(
                image,
                caption,
                mimetype,
                reply_to,
                ImageUploadTarget::Group(&group_id),
            )
            .await?;
        self.send_group_message(group_id, message, sent).await
    }

    async fn uploaded_image_message(
        &self,
        image: Vec<u8>,
        caption: Option<String>,
        mimetype: Option<String>,
        reply_to: Option<String>,
        target: ImageUploadTarget<'_>,
    ) -> Result<(wa::Message, Sent), AppError> {
        if !self.client.is_connected() {
            match target {
                ImageUploadTarget::Phone(phone) => {
                    warn!(phone = %phone, "WhatsApp image rejected because it is disconnected");
                }
                ImageUploadTarget::Group(group_id) => {
                    warn!(group_id = %group_id, "WhatsApp image rejected because it is disconnected");
                }
            }
            return Err(AppError::WhatsAppNotConnected);
        }
        let size = image.len();
        let upload = self
            .client
            .upload(
                image,
                whatsapp_rust::wacore::download::MediaType::Image,
                whatsapp_rust::upload::UploadOptions::default(),
            )
            .await
            .map_err(|error| {
                match target {
                    ImageUploadTarget::Phone(phone) => {
                        error!(phone = %phone, size, error = %error, "WhatsApp image upload failed");
                    }
                    ImageUploadTarget::Group(group_id) => {
                        error!(group_id = %group_id, size, error = %error, "WhatsApp image upload failed");
                    }
                }
                AppError::WhatsAppSendFailed
            })?;
        match target {
            ImageUploadTarget::Phone(phone) => {
                info!(phone = %phone, size, "WhatsApp image uploaded");
            }
            ImageUploadTarget::Group(group_id) => {
                info!(group_id = %group_id, size, "WhatsApp image uploaded");
            }
        }
        let context_info = self.quote_context(reply_to.as_deref()).await;
        let sent = Sent::new(
            "image",
            caption.clone().unwrap_or_else(|| "[imagem]".to_owned()),
        );
        let message = whatsapp_rust::media::image_message(
            upload,
            whatsapp_rust::media::ImageOptions {
                caption,
                mimetype,
                context_info,
                ..Default::default()
            },
        );
        Ok((message, sent))
    }

    async fn send_message(
        &self,
        phone: String,
        message: wa::Message,
        sent: Sent,
    ) -> Result<String, AppError> {
        let masked_phone = mask_phone(&phone);
        self.cues.stop_typing(&self.client, &phone).await;
        if !self.client.is_connected() {
            warn!(phone = %masked_phone, "WhatsApp send rejected because it is disconnected");
            return Err(AppError::WhatsAppNotConnected);
        }

        info!(phone = %masked_phone, "WhatsApp message send requested");
        let resolved = self
            .phones
            .resolve(&ClientLookup::new(&self.client), &phone)
            .await
            .inspect_err(|error| {
                if matches!(
                    error,
                    AppError::InvalidRequest("Phone number is not registered on WhatsApp")
                ) {
                    warn!(phone = %masked_phone, "WhatsApp send rejected because recipient is not registered");
                } else {
                    error!(phone = %masked_phone, error = %error, "WhatsApp contact verification failed");
                }
            })?;
        let recipient = Jid::pn(resolved);
        info!(phone = %masked_phone, "WhatsApp recipient verified");

        let message_id = self.client.generate_message_id();
        track_message(&self.tracked_messages, &message_id, &masked_phone).await;
        if let Err(error) = self
            .takeover
            .store
            .remember_gateway_send(&message_id, chrono::Utc::now())
            .await
        {
            warn!(message_id = %message_id, error = %error, "Gateway send id was not stored for human takeover");
        }
        let send_options = SendOptions::default().with_message_id(message_id.clone());
        match self
            .client
            .send_message_with_options(recipient, message, send_options)
            .await
        {
            Ok(result) => {
                info!(
                    message_id = %result.message_id,
                    phone = %masked_phone,
                    "WhatsApp message submitted to WhatsApp"
                );
                self.remember_sent(&result.message_id, &phone, sent).await;
                if let Err(error) = self.takeover.store.note_outgoing(&phone).await {
                    warn!(phone = %masked_phone, error = %error, "Human takeover did not record the API reply");
                }
                Ok(result.message_id)
            }
            Err(error) => {
                self.tracked_messages.write().await.remove(&message_id);
                error!(phone = %masked_phone, error = %error, "WhatsApp message send failed");
                if !self.client.is_connected() {
                    Err(AppError::WhatsAppNotConnected)
                } else {
                    Err(AppError::WhatsAppSendFailed)
                }
            }
        }
    }

    async fn send_group_message(
        &self,
        group_id: String,
        message: wa::Message,
        sent: Sent,
    ) -> Result<String, AppError> {
        if !self.client.is_connected() {
            warn!(group_id = %group_id, "WhatsApp group send rejected because it is disconnected");
            return Err(AppError::WhatsAppNotConnected);
        }
        let recipient: Jid = group_id
            .parse()
            .map_err(|_| AppError::InvalidRequest("Invalid group id"))?;
        info!(group_id = %group_id, "WhatsApp group message send requested");

        let message_id = self.client.generate_message_id();
        track_message(&self.tracked_messages, &message_id, &group_id).await;
        if let Err(error) = self
            .takeover
            .store
            .remember_gateway_send(&message_id, chrono::Utc::now())
            .await
        {
            warn!(message_id = %message_id, error = %error, "Gateway group send id was not stored for human takeover");
        }
        let send_options = SendOptions::default().with_message_id(message_id.clone());
        match self
            .client
            .send_message_with_options(recipient, message, send_options)
            .await
        {
            Ok(result) => {
                info!(
                    message_id = %result.message_id,
                    group_id = %group_id,
                    "WhatsApp group message submitted to WhatsApp"
                );
                self.remember_group_sent(&result.message_id, &group_id, sent)
                    .await;
                Ok(result.message_id)
            }
            Err(error) => {
                self.tracked_messages.write().await.remove(&message_id);
                error!(group_id = %group_id, error = %error, "WhatsApp group message send failed");
                if !self.client.is_connected() {
                    Err(AppError::WhatsAppNotConnected)
                } else {
                    Err(AppError::WhatsAppSendFailed)
                }
            }
        }
    }

    /// Keeps what this process sent, so the bot sees its own side of the chat.
    async fn remember_sent(&self, message_id: &str, phone: &str, sent: Sent) {
        let record = NewMessage {
            account: Account::Primary,
            message_id: message_id.to_owned(),
            chat_id: Jid::pn(phone.to_owned()).to_string(),
            phone: Some(phone.to_owned()),
            is_group: false,
            from_me: true,
            sender_name: None,
            // Outbound API sends do not carry the contact name; an earlier
            // inbound message may already have filled the chats row.
            chat_name: None,
            kind: sent.kind,
            text: sent.text,
            at: chrono::Utc::now(),
        };
        if let Err(error) = self.history.record(record, chrono::Utc::now()).await {
            warn!(message_id, error = %error, "Sent message was not stored in history");
        }
    }

    async fn remember_group_sent(&self, message_id: &str, group_id: &str, sent: Sent) {
        let record = NewMessage {
            account: Account::Primary,
            message_id: message_id.to_owned(),
            chat_id: group_id.to_owned(),
            phone: None,
            is_group: true,
            from_me: true,
            sender_name: None,
            chat_name: None,
            kind: sent.kind,
            text: sent.text,
            at: chrono::Utc::now(),
        };
        if let Err(error) = self.history.record(record, chrono::Utc::now()).await {
            warn!(message_id, error = %error, "Sent group message was not stored in history");
        }
    }

    async fn quoted_or_plain(&self, message: String, reply_to: Option<&str>) -> wa::Message {
        let Some(reply_to) = reply_to.map(str::trim).filter(|id| !id.is_empty()) else {
            return wa::Message::text(message);
        };
        let quote = self.cues.quotes.read().await.get(reply_to).cloned();
        match quote.and_then(|quote| message_replying_to(message.clone(), &quote)) {
            Some(quoted) => quoted,
            None => {
                warn!(
                    reply_to,
                    "Reply target was not available; sending without quote"
                );
                wa::Message::text(message)
            }
        }
    }

    async fn quote_context(&self, reply_to: Option<&str>) -> Option<Box<wa::ContextInfo>> {
        let reply_to = reply_to.map(str::trim).filter(|id| !id.is_empty())?;
        let quote = self.cues.quotes.read().await.get(reply_to).cloned();
        match quote.and_then(|quote| quote_context_info(&quote)) {
            Some(context) => Some(Box::new(context)),
            None => {
                warn!(
                    reply_to,
                    "Reply target was not available; sending without quote"
                );
                None
            }
        }
    }
}

/// Where an image upload is going, for logs only.
#[derive(Clone, Copy)]
enum ImageUploadTarget<'a> {
    Phone(&'a str),
    Group(&'a str),
}

/// What a sent message looks like in the history.
struct Sent {
    kind: &'static str,
    text: String,
}

impl Sent {
    fn new(kind: &'static str, text: String) -> Self {
        Self { kind, text }
    }
}

impl ConversationCues {
    fn new() -> Self {
        Self {
            quotes: Arc::new(RwLock::new(HashMap::new())),
            typing: Arc::new(Mutex::new(HashMap::new())),
            typing_generation: Arc::new(AtomicU64::new(0)),
        }
    }

    async fn remember_quote(&self, quote: StoredQuote) {
        let mut quotes = self.quotes.write().await;
        quotes.insert(quote.message_id.clone(), quote);
        if quotes.len() <= MAX_QUOTES {
            return;
        }
        let oldest = quotes
            .iter()
            .min_by_key(|(_, quote)| quote.created_at)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            quotes.remove(&id);
        }
    }

    async fn begin_typing(&self, client: Arc<Client>, phone: String, chat: Jid) {
        let generation = self.typing_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_task = Arc::clone(&stop);
        let typing = Arc::clone(&self.typing);
        let phone_for_task = phone.clone();
        let chat_jid = chat.to_string();
        let handle = tokio::spawn(async move {
            let deadline = Instant::now() + TYPING_LIMIT;
            loop {
                if stop_for_task.load(Ordering::Acquire) || Instant::now() >= deadline {
                    break;
                }
                if client.chatstate().send_composing(&chat).await.is_err() {
                    break;
                }
                tokio::time::sleep(TYPING_REFRESH).await;
            }
            if !stop_for_task.load(Ordering::Acquire) {
                let _ = client.chatstate().send_paused(&chat).await;
            }
            let mut sessions = typing.lock().await;
            if sessions
                .get(&phone_for_task)
                .is_some_and(|session| session.generation == generation)
            {
                sessions.remove(&phone_for_task);
            }
        });
        let mut sessions = self.typing.lock().await;
        if let Some(previous) = sessions.insert(
            phone,
            TypingSession {
                generation,
                chat_jid,
                stop,
                handle,
            },
        ) {
            previous.stop.store(true, Ordering::Release);
            previous.handle.abort();
        }
    }

    async fn stop_typing(&self, client: &Client, phone: &str) {
        let session = self.typing.lock().await.remove(phone);
        let Some(session) = session else {
            return;
        };
        session.stop.store(true, Ordering::Release);
        session.handle.abort();
        let Ok(chat) = session.chat_jid.parse::<Jid>() else {
            return;
        };
        if let Err(error) = client.chatstate().send_paused(&chat).await {
            warn!(error = %error, "WhatsApp typing indicator was not cleared");
        }
    }
}

async fn note_direct_message(cues: &ConversationCues, ctx: &MessageContext) {
    if ctx.info.source.is_from_me {
        return;
    }
    if message_text(&ctx.message).is_some() {
        cues.remember_quote(StoredQuote {
            message_id: ctx.info.id.clone(),
            // Group participant JIDs arrive with a device suffix (`:12@lid`).
            // Quote context needs the bare user JID so clients can resolve the
            // author instead of falling back to "Você".
            sender_jid: ctx.info.source.sender.to_non_ad().to_string(),
            chat_jid: ctx.info.source.chat.to_non_ad().to_string(),
            quoted_message: ctx.message.get_base_message().clone(),
            created_at: Instant::now(),
        })
        .await;
    }
    if ctx.info.source.is_group {
        return;
    }
    let Some(phone) = resolve_sender_phone(ctx).await else {
        return;
    };
    let Ok(phone) = normalize_phone(&phone) else {
        return;
    };
    cues.begin_typing(Arc::clone(&ctx.client), phone, ctx.info.source.chat.clone())
        .await;
}

pub(crate) fn message_replying_to(text: String, quote: &StoredQuote) -> Option<wa::Message> {
    let context = quote_context_info(quote)?;
    Some(wa::Message::text_with_context(text, context))
}

fn quote_context_info(quote: &StoredQuote) -> Option<wa::ContextInfo> {
    let sender = quote.sender_jid.parse::<Jid>().ok()?.to_non_ad();
    let chat = quote.chat_jid.parse::<Jid>().ok()?;
    // Same-chat reply: quoted chat and target chat are both this conversation,
    // so `remote_jid` stays omitted (WA Web parity). `participant` is the
    // original author, never the group JID.
    let mut context = build_quote_context_with_info(
        quote.message_id.clone(),
        &sender,
        &chat,
        &chat,
        &quote.quoted_message,
    );
    restore_quoted_mentions(&mut context, &quote.quoted_message);
    Some(context)
}

/// `prepare_for_quote` strips `mentioned_jid` so a reply does not re-notify.
/// The quoted preview still needs those JIDs to render `@Nome` instead of the
/// raw `@<lid>` token stored in the message text.
fn restore_quoted_mentions(context: &mut wa::ContextInfo, original: &wa::Message) {
    let mentioned = original
        .get_base_message()
        .extended_text_message
        .as_option()
        .and_then(|ext| ext.context_info.as_option())
        .map(|ctx| ctx.mentioned_jid.clone())
        .filter(|jids| !jids.is_empty());
    let Some(mentioned) = mentioned else {
        return;
    };
    let Some(quoted) = context.quoted_message.as_option_mut() else {
        return;
    };
    if let Some(ext) = quoted.extended_text_message.as_option_mut() {
        ext.context_info.get_or_insert_default().mentioned_jid = mentioned;
    }
}

fn quick_reply_message(message: String, buttons: Vec<(String, String)>) -> wa::Message {
    use wa::message::interactive_message::{
        self, NativeFlowMessage, native_flow_message::NativeFlowButton,
    };

    let buttons = buttons
        .into_iter()
        .map(|(id, title)| {
            let button_params = serde_json::json!({
                "display_text": title,
                "id": id,
            })
            .to_string();
            NativeFlowButton {
                name: Some("quick_reply".to_owned()),
                button_params_json: Some(button_params),
            }
        })
        .collect();

    wa::Message {
        interactive_message: MessageField::some(wa::message::InteractiveMessage {
            body: MessageField::some(interactive_message::Body {
                text: Some(message),
            }),
            interactive_message: Some(interactive_message::InteractiveMessage::NativeFlowMessage(
                Box::new(NativeFlowMessage {
                    buttons,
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
            status: DeliveryStatus::Sent,
        },
    );
}

fn is_fresh(message: &TrackedMessage, now: Instant) -> bool {
    now.duration_since(message.created_at) < TRACKED_MESSAGE_TTL
}

async fn delivery_status(
    tracked_messages: &TrackedMessages,
    message_id: &str,
) -> Option<DeliveryStatus> {
    let tracked_messages = tracked_messages.read().await;
    let message = tracked_messages.get(message_id)?;
    is_fresh(message, Instant::now()).then_some(message.status)
}

async fn note_delivery_status(
    tracked_messages: &TrackedMessages,
    message_id: &str,
    next: DeliveryStatus,
) -> Option<TrackedMessage> {
    let current = {
        let tracked_messages = tracked_messages.read().await;
        let message = tracked_messages.get(message_id)?;
        if !is_fresh(message, Instant::now()) {
            return None;
        }
        message.clone()
    };
    let updated = advance_status(current.status, next);
    if updated == current.status {
        return Some(current);
    }
    let mut tracked_messages = tracked_messages.write().await;
    let message = tracked_messages.get_mut(message_id)?;
    if !is_fresh(message, Instant::now()) {
        return None;
    }
    message.status = advance_status(message.status, next);
    Some(message.clone())
}

fn advance_status(current: DeliveryStatus, next: DeliveryStatus) -> DeliveryStatus {
    match current {
        DeliveryStatus::Read => DeliveryStatus::Read,
        DeliveryStatus::Failed => match next {
            DeliveryStatus::Delivered | DeliveryStatus::Read => next,
            DeliveryStatus::Sent | DeliveryStatus::ServerAck | DeliveryStatus::Failed => {
                DeliveryStatus::Failed
            }
        },
        DeliveryStatus::Delivered => match next {
            DeliveryStatus::Read => DeliveryStatus::Read,
            DeliveryStatus::Sent
            | DeliveryStatus::ServerAck
            | DeliveryStatus::Delivered
            | DeliveryStatus::Failed => DeliveryStatus::Delivered,
        },
        DeliveryStatus::ServerAck => match next {
            DeliveryStatus::Delivered | DeliveryStatus::Read | DeliveryStatus::Failed => next,
            DeliveryStatus::Sent | DeliveryStatus::ServerAck => DeliveryStatus::ServerAck,
        },
        DeliveryStatus::Sent => next,
    }
}

fn status_from_receipt(
    receipt_type: &whatsapp_rust::wacore::types::presence::ReceiptType,
) -> Option<DeliveryStatus> {
    use whatsapp_rust::wacore::types::presence::ReceiptType;
    match receipt_type {
        ReceiptType::Delivered => Some(DeliveryStatus::Delivered),
        ReceiptType::Read | ReceiptType::Played => Some(DeliveryStatus::Read),
        ReceiptType::Sent | ReceiptType::ServerError => Some(DeliveryStatus::Failed),
        _ => None,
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
    Ok(without_brazil_ninth_digit(normalized))
}

/// vCard 3.0 for a WhatsApp contact card.
///
/// `wa_user` is the user part of the JID WhatsApp registered (digits). A
/// Brazilian mobile stored as `55` + DDD + 8 digits gets the ninth digit back
/// on the displayed number: `555126361529` is shown as `+55 51 92636-1529`.
/// When WhatsApp registered the 13-digit form, `waid` keeps that ninth digit.
fn contact_vcard(name: &str, wa_user: &str) -> String {
    let display = format_contact_number(wa_user);
    format!(
        "BEGIN:VCARD\nVERSION:3.0\nFN:{}\nTEL;type=CELL;type=VOICE;waid={wa_user}:{display}\nEND:VCARD",
        escape_vcard_text(name),
    )
}

fn format_contact_number(digits: &str) -> String {
    let Some(display) = brazilian_mobile_display(digits) else {
        return format!("+{digits}");
    };
    display
}

/// Display form of a Brazilian number. A 13-digit mobile already has the 9
/// (`5511992654321` → `+55 11 99265-4321`). A 12-digit `55` number puts the 9
/// back (`555126361529` → `+55 51 92636-1529`), including samples whose
/// subscriber starts with 2.
fn brazilian_mobile_display(digits: &str) -> Option<String> {
    if digits.len() == 13 && digits.starts_with("55") && digits.as_bytes()[4] == b'9' {
        let ddd = &digits[2..4];
        let rest = &digits[4..];
        return Some(format!("+55 {ddd} {}-{}", &rest[..5], &rest[5..]));
    }
    if digits.len() != 12 || !digits.starts_with("55") {
        return None;
    }
    let ddd = &digits[2..4];
    let subscriber = &digits[4..];
    Some(format!(
        "+55 {ddd} 9{}-{}",
        &subscriber[..4],
        &subscriber[4..]
    ))
}

fn escape_vcard_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            ',' => escaped.push_str("\\,"),
            ';' => escaped.push_str("\\;"),
            '\n' | '\r' => escaped.push_str("\\n"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn contact_card_message(name: String, vcard: String) -> wa::Message {
    wa::Message {
        contact_message: MessageField::some(wa::message::ContactMessage {
            display_name: Some(name),
            vcard: Some(vcard),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(crate) fn mask_phone(phone: &str) -> String {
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
    use std::{
        collections::HashMap,
        sync::Arc,
        time::{Duration, Instant},
    };

    use tokio::sync::RwLock;

    use super::{
        DeliveryStatus, StoredQuote, TRACKED_MESSAGE_TTL, TrackedMessage, TrackedMessages,
        advance_status, bold_copy_code, contact_card_message, contact_vcard, delivery_status,
        message_replying_to, normalize_phone, note_delivery_status, quick_reply_message,
        quote_context_info, status_from_receipt, track_message,
    };
    use crate::whatsapp::client::Jid;
    use whatsapp_rust::prelude::*;
    use whatsapp_rust::wacore::types::presence::ReceiptType;

    fn stored_quote(sender_jid: &str, chat_jid: &str, quoted_message: wa::Message) -> StoredQuote {
        StoredQuote {
            message_id: "ABC".to_owned(),
            sender_jid: sender_jid.to_owned(),
            chat_jid: chat_jid.to_owned(),
            quoted_message,
            created_at: std::time::Instant::now(),
        }
    }

    fn quote_context_of(reply: &wa::Message) -> &wa::ContextInfo {
        reply
            .extended_text_message
            .as_option()
            .expect("extended text")
            .context_info
            .as_option()
            .expect("context")
    }

    #[test]
    fn quotes_the_stored_message() {
        let jid = Jid::pn("5551999999999");
        let quoted = message_replying_to(
            "Entendido".to_owned(),
            &stored_quote(
                &jid.to_string(),
                &jid.to_string(),
                wa::Message::text("que hrs tu chega?"),
            ),
        )
        .expect("quote");
        let extended = quoted
            .extended_text_message
            .as_option()
            .expect("extended text");
        assert_eq!(extended.text.as_deref(), Some("Entendido"));
        let context = quote_context_of(&quoted);
        assert_eq!(context.stanza_id.as_deref(), Some("ABC"));
        assert_eq!(
            context.participant.as_deref(),
            Some(jid.to_string().as_str())
        );
        let preview = context
            .quoted_message
            .as_option()
            .and_then(|message| message.text_content());
        assert_eq!(preview, Some("que hrs tu chega?"));
    }

    #[test]
    fn drops_a_quote_when_the_sender_jid_is_invalid() {
        let quoted = message_replying_to(
            "oi".to_owned(),
            &stored_quote(
                "not a jid",
                &Jid::pn("5551999999999").to_string(),
                wa::Message::text("oi"),
            ),
        );
        assert!(quoted.is_none());
    }

    #[test]
    fn group_quote_uses_lid_sender_without_device() {
        let group = "120363045092521730@g.us";
        let quoted = message_replying_to(
            "Recebido".to_owned(),
            &stored_quote(
                "256706739212426:12@lid",
                group,
                wa::Message::text("o servidor caiu"),
            ),
        )
        .expect("quote");
        let context = quote_context_of(&quoted);
        assert_eq!(context.participant.as_deref(), Some("256706739212426@lid"));
        assert_ne!(context.participant.as_deref(), Some(group));
        assert_eq!(context.remote_jid, None);
        let preview = context
            .quoted_message
            .as_option()
            .and_then(|message| message.text_content());
        assert_eq!(preview, Some("o servidor caiu"));
    }

    #[test]
    fn group_quote_uses_pn_sender_without_device() {
        let group = "120363045092521730@g.us";
        let quoted = message_replying_to(
            "Recebido".to_owned(),
            &stored_quote(
                "5551999999999:28@s.whatsapp.net",
                group,
                wa::Message::text("o servidor caiu"),
            ),
        )
        .expect("quote");
        let context = quote_context_of(&quoted);
        assert_eq!(
            context.participant.as_deref(),
            Some("5551999999999@s.whatsapp.net")
        );
        assert_ne!(context.participant.as_deref(), Some(group));
        assert_eq!(context.remote_jid, None);
    }

    #[test]
    fn group_quote_keeps_mentioned_jid_on_quoted_preview() {
        let mentioned = "256706739212426@lid";
        let original = wa::Message {
            extended_text_message: whatsapp_rust::prelude::MessageField::some(
                wa::message::ExtendedTextMessage {
                    text: Some("@256706739212426 o servidor caiu".to_owned()),
                    context_info: whatsapp_rust::prelude::MessageField::some(wa::ContextInfo {
                        mentioned_jid: vec![mentioned.to_owned()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ),
            ..Default::default()
        };
        let quoted = message_replying_to(
            "Recebido".to_owned(),
            &stored_quote(
                "5551999999999:28@s.whatsapp.net",
                "120363045092521730@g.us",
                original,
            ),
        )
        .expect("quote");
        let context = quote_context_of(&quoted);
        let preview = context.quoted_message.as_option().expect("quoted message");
        assert_eq!(
            preview.text_content(),
            Some("@256706739212426 o servidor caiu")
        );
        let preview_mentions = preview
            .extended_text_message
            .as_option()
            .and_then(|ext| ext.context_info.as_option())
            .map(|ctx| ctx.mentioned_jid.as_slice())
            .unwrap_or(&[]);
        assert_eq!(preview_mentions, [mentioned]);
        assert!(
            context.mentioned_jid.is_empty(),
            "the reply itself must not re-mention the quoted JIDs"
        );
    }

    fn image_quoting(quote: &StoredQuote, caption: &str) -> wa::Message {
        let context = quote_context_info(quote).expect("quote");
        wa::Message {
            image_message: whatsapp_rust::prelude::MessageField::some(wa::message::ImageMessage {
                caption: Some(caption.to_owned()),
                context_info: whatsapp_rust::prelude::MessageField::some(context),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn image_quote_context_of(message: &wa::Message) -> &wa::ContextInfo {
        message
            .image_message
            .as_option()
            .expect("image")
            .context_info
            .as_option()
            .expect("context")
    }

    #[test]
    fn group_image_quote_uses_lid_sender_without_device() {
        let group = "120363045092521730@g.us";
        let quoted = image_quoting(
            &stored_quote(
                "256706739212426:12@lid",
                group,
                wa::Message::text("o servidor caiu"),
            ),
            "Recebido",
        );
        let context = image_quote_context_of(&quoted);
        assert_eq!(context.participant.as_deref(), Some("256706739212426@lid"));
        assert_ne!(context.participant.as_deref(), Some(group));
        assert_eq!(context.remote_jid, None);
        let preview = context
            .quoted_message
            .as_option()
            .and_then(|message| message.text_content());
        assert_eq!(preview, Some("o servidor caiu"));
        assert_eq!(
            quoted
                .image_message
                .as_option()
                .and_then(|image| image.caption.as_deref()),
            Some("Recebido")
        );
    }

    #[test]
    fn group_image_quote_uses_pn_sender_without_device() {
        let group = "120363045092521730@g.us";
        let quoted = image_quoting(
            &stored_quote(
                "5551999999999:28@s.whatsapp.net",
                group,
                wa::Message::text("o servidor caiu"),
            ),
            "Recebido",
        );
        let context = image_quote_context_of(&quoted);
        assert_eq!(
            context.participant.as_deref(),
            Some("5551999999999@s.whatsapp.net")
        );
        assert_ne!(context.participant.as_deref(), Some(group));
        assert_eq!(context.remote_jid, None);
    }

    #[test]
    fn normalizes_international_phone_formatting() {
        let phone = normalize_phone("+55 (51) 99999-9999");
        assert!(matches!(phone.as_deref(), Ok("555199999999")));
        assert!(matches!(
            normalize_phone("555194645229").as_deref(),
            Ok("555194645229")
        ));
    }

    #[test]
    fn normalization_keeps_storage_keys_without_the_ninth_digit() {
        // History, whitelist, check-in and assistant still key on the 12-digit
        // form. Delivery later asks WhatsApp which JID is registered.
        assert!(matches!(
            normalize_phone("+55 (11) 93300-1448").as_deref(),
            Ok("551133001448")
        ));
        assert!(matches!(
            normalize_phone("5511933001448").as_deref(),
            Ok("551133001448")
        ));
        assert!(matches!(
            normalize_phone("5519997018499").as_deref(),
            Ok("551997018499")
        ));
        assert!(matches!(
            normalize_phone("5592995063692").as_deref(),
            Ok("559295063692")
        ));
        assert!(matches!(
            normalize_phone("14155552671").as_deref(),
            Ok("14155552671")
        ));
        assert_eq!(
            normalize_phone("551133001448").ok(),
            normalize_phone("5511933001448").ok()
        );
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
        assert_eq!(
            tracked_message.as_ref().map(|message| message.status),
            Some(DeliveryStatus::Sent)
        );
    }

    #[test]
    fn delivery_status_does_not_move_backwards() {
        use DeliveryStatus::{Delivered, Failed, Read, Sent, ServerAck};
        assert_eq!(advance_status(Sent, ServerAck), ServerAck);
        assert_eq!(advance_status(ServerAck, Delivered), Delivered);
        assert_eq!(advance_status(Delivered, Read), Read);
        assert_eq!(advance_status(Sent, Read), Read);
        assert_eq!(advance_status(Read, Delivered), Read);
        assert_eq!(advance_status(Read, Failed), Read);
        assert_eq!(advance_status(Delivered, Failed), Delivered);
        assert_eq!(advance_status(Delivered, ServerAck), Delivered);
        assert_eq!(advance_status(ServerAck, Failed), Failed);
        assert_eq!(advance_status(Sent, Failed), Failed);
        assert_eq!(advance_status(Failed, ServerAck), Failed);
        assert_eq!(advance_status(Failed, Sent), Failed);
        assert_eq!(advance_status(Failed, Delivered), Delivered);
        assert_eq!(advance_status(Failed, Read), Read);
    }

    #[test]
    fn receipt_types_map_through_the_enum() {
        assert_eq!(
            status_from_receipt(&ReceiptType::Delivered),
            Some(DeliveryStatus::Delivered)
        );
        assert_eq!(
            status_from_receipt(&ReceiptType::Read),
            Some(DeliveryStatus::Read)
        );
        assert_eq!(
            status_from_receipt(&ReceiptType::Played),
            Some(DeliveryStatus::Read)
        );
        assert_eq!(
            status_from_receipt(&ReceiptType::Sent),
            Some(DeliveryStatus::Failed)
        );
        assert_eq!(
            status_from_receipt(&ReceiptType::ServerError),
            Some(DeliveryStatus::Failed)
        );
        assert_eq!(status_from_receipt(&ReceiptType::ReadSelf), None);
        assert_eq!(status_from_receipt(&ReceiptType::PlayedSelf), None);
        assert_eq!(status_from_receipt(&ReceiptType::Retry), None);
        assert_eq!(status_from_receipt(&ReceiptType::Sender), None);
    }

    #[tokio::test]
    async fn tracked_status_advances_until_read_and_unknown_ids_are_missing() {
        let tracked_messages: TrackedMessages = Arc::new(RwLock::new(HashMap::new()));
        track_message(&tracked_messages, "3EB0", "55519*****565").await;
        assert_eq!(
            delivery_status(&tracked_messages, "3EB0").await,
            Some(DeliveryStatus::Sent)
        );
        note_delivery_status(&tracked_messages, "3EB0", DeliveryStatus::ServerAck).await;
        note_delivery_status(&tracked_messages, "3EB0", DeliveryStatus::Delivered).await;
        note_delivery_status(&tracked_messages, "3EB0", DeliveryStatus::Read).await;
        note_delivery_status(&tracked_messages, "3EB0", DeliveryStatus::Delivered).await;
        assert_eq!(
            delivery_status(&tracked_messages, "3EB0").await,
            Some(DeliveryStatus::Read)
        );
        assert_eq!(delivery_status(&tracked_messages, "missing").await, None);
    }

    #[tokio::test]
    async fn expired_tracked_message_has_no_status() {
        let tracked_messages: TrackedMessages = Arc::new(RwLock::new(HashMap::new()));
        let created_at = Instant::now()
            .checked_sub(TRACKED_MESSAGE_TTL + Duration::from_secs(1))
            .expect("instant in the past");
        tracked_messages.write().await.insert(
            "old".to_owned(),
            TrackedMessage {
                masked_phone: "55519*****565".to_owned(),
                created_at,
                status: DeliveryStatus::Delivered,
            },
        );
        assert_eq!(delivery_status(&tracked_messages, "old").await, None);
        assert!(
            note_delivery_status(&tracked_messages, "old", DeliveryStatus::Read)
                .await
                .is_none()
        );
    }

    #[test]
    fn contact_vcard_restores_the_brazilian_ninth_digit() {
        let without_nine = contact_vcard("Ana Silva", "555126361529");
        assert_eq!(
            without_nine,
            "\
BEGIN:VCARD
VERSION:3.0
FN:Ana Silva
TEL;type=CELL;type=VOICE;waid=555126361529:+55 51 92636-1529
END:VCARD"
        );

        let with_nine = contact_vcard("Ana Silva", "5551926361529");
        assert_eq!(
            with_nine,
            "\
BEGIN:VCARD
VERSION:3.0
FN:Ana Silva
TEL;type=CELL;type=VOICE;waid=5551926361529:+55 51 92636-1529
END:VCARD"
        );

        let mobile = contact_vcard("Ana", "555187654321");
        assert_eq!(
            mobile,
            "\
BEGIN:VCARD
VERSION:3.0
FN:Ana
TEL;type=CELL;type=VOICE;waid=555187654321:+55 51 98765-4321
END:VCARD"
        );
    }

    #[test]
    fn contact_vcard_leaves_non_brazilian_numbers_unspaced() {
        let vcard = contact_vcard("Ann", "14155552671");
        assert!(vcard.contains("TEL;type=CELL;type=VOICE;waid=14155552671:+14155552671"));
    }

    #[test]
    fn contact_vcard_escapes_fn_special_characters() {
        let vcard = contact_vcard("A\\B, C;\nD", "14155552671");
        assert!(vcard.contains("FN:A\\\\B\\, C\\;\\nD\n"));
    }

    #[test]
    fn contact_card_message_carries_display_name_and_vcard() {
        let vcard = contact_vcard("Ana", "555126361529");
        let message = contact_card_message("Ana".to_owned(), vcard.clone());
        let contact = message
            .contact_message
            .as_option()
            .expect("contact message");
        assert_eq!(contact.display_name.as_deref(), Some("Ana"));
        assert_eq!(contact.vcard.as_deref(), Some(vcard.as_str()));
    }

    #[test]
    fn quick_reply_message_contains_two_reply_buttons() {
        let message = quick_reply_message(
            "o servidor caiu".to_owned(),
            vec![
                ("accept".to_owned(), "Vou atender".to_owned()),
                ("handoff".to_owned(), "Chamar outro".to_owned()),
            ],
        );
        let interactive = message
            .interactive_message
            .as_option()
            .expect("interactive message must be present");
        let Some(whatsapp_rust::prelude::wa::message::interactive_message::InteractiveMessage::NativeFlowMessage(native_flow)) = interactive.interactive_message.as_ref() else {
            panic!("native flow must be present");
        };
        assert_eq!(native_flow.buttons.len(), 2);
        assert_eq!(native_flow.buttons[0].name.as_deref(), Some("quick_reply"));
        assert_eq!(
            native_flow.buttons[0].button_params_json.as_deref(),
            Some(r#"{"display_text":"Vou atender","id":"accept"}"#)
        );
        assert_eq!(
            native_flow.buttons[1].button_params_json.as_deref(),
            Some(r#"{"display_text":"Chamar outro","id":"handoff"}"#)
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
