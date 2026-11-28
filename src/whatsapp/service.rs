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
    history::{Account, MessageHistory, NewMessage, record_seen},
    observer::{
        Observer, ObserverStore, SharedObserverStore, dispatch_if_watched, dispatch_inbound,
        matches_group_query, message_text, observer_store_path, parse_group_id,
        resolve_sender_phone, validate_bearer_token, validate_webhook_url, webhook_http_client,
    },
    transcribe::Transcriber,
    whatsapp::client::{Client, Jid},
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
struct StoredQuote {
    message_id: String,
    sender_jid: String,
    chat_jid: String,
    text: String,
    created_at: Instant,
}

struct TypingSession {
    generation: u64,
    chat_jid: String,
    stop: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl WhatsAppService {
    pub async fn start(
        database_path: &Path,
        inbound_webhook: Option<InboundWebhook>,
        assistant: Option<crate::assistant::AssistantGate>,
        history: Arc<MessageHistory>,
        transcriber: Arc<Transcriber>,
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
            .on_logged_out(|_event| async move {
                warn!("WhatsApp device was logged out");
            })
            .on_message(move |ctx| {
                let observers = Arc::clone(&observers_for_messages);
                let http = webhook_http.clone();
                let inbound_webhook = inbound_webhook.clone();
                let assistant = assistant.clone();
                let cues = cues_for_messages.clone();
                let history = Arc::clone(&history_for_messages);
                let transcriber = Arc::clone(&transcriber);
                async move {
                    let body = transcriber.display_text_for(&ctx).await;
                    record_seen(&history, Account::Primary, &ctx, body.as_deref()).await;
                    note_direct_message(&cues, &ctx).await;
                    dispatch_if_watched(&observers, &http, &ctx, body.clone()).await;
                    dispatch_inbound(
                        &http,
                        inbound_webhook.as_ref(),
                        &ctx,
                        assistant.as_ref(),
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

    /// Sends a native interactive message whose button copies `copy_code` to
    /// the recipient's clipboard. This is not a Meta Authentication template.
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

    pub async fn send_copy_code(
        &self,
        phone: String,
        message: String,
        copy_code: String,
    ) -> Result<String, AppError> {
        let message = bold_copy_code(message, &copy_code);
        let sent = Sent::new("code", message.clone());
        self.send_message(phone, copy_code_message(message, copy_code), sent)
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
        if !self.client.is_connected() {
            warn!(phone = %masked_phone, "WhatsApp image rejected because it is disconnected");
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
                error!(phone = %masked_phone, size, error = %error, "WhatsApp image upload failed");
                AppError::WhatsAppSendFailed
            })?;
        info!(phone = %masked_phone, size, "WhatsApp image uploaded");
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
        self.send_message(phone, message, sent).await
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
        let recipient = Jid::pn(phone.clone());
        let contact_results = self
            .client
            .contacts()
            .is_on_whatsapp(std::slice::from_ref(&recipient))
            .await
            .map_err(|error| {
                error!(phone = %masked_phone, error = %error, "WhatsApp contact verification failed");
                AppError::WhatsAppSendFailed
            })?;
        if !contact_results.iter().any(|result| result.is_registered) {
            warn!(phone = %masked_phone, "WhatsApp send rejected because recipient is not registered");
            return Err(AppError::InvalidRequest(
                "Phone number is not registered on WhatsApp",
            ));
        }
        info!(phone = %masked_phone, "WhatsApp recipient verified");

        let message_id = self.client.generate_message_id();
        track_message(&self.tracked_messages, &message_id, &masked_phone).await;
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
                    "Reply target was not available; sending image without quote"
                );
                None
            }
        }
    }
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
    if ctx.info.source.is_from_me || ctx.info.source.is_group {
        return;
    }
    let Some(phone) = resolve_sender_phone(ctx).await else {
        return;
    };
    let Ok(phone) = normalize_phone(&phone) else {
        return;
    };
    if let Some(text) = message_text(&ctx.message) {
        cues.remember_quote(StoredQuote {
            message_id: ctx.info.id.clone(),
            sender_jid: ctx.info.source.sender.to_string(),
            chat_jid: ctx.info.source.chat.to_string(),
            text,
            created_at: Instant::now(),
        })
        .await;
    }
    cues.begin_typing(Arc::clone(&ctx.client), phone, ctx.info.source.chat.clone())
        .await;
}

fn message_replying_to(text: String, quote: &StoredQuote) -> Option<wa::Message> {
    let context = quote_context_info(quote)?;
    Some(wa::Message::text_with_context(text, context))
}

fn quote_context_info(quote: &StoredQuote) -> Option<wa::ContextInfo> {
    let sender = quote.sender_jid.parse::<Jid>().ok()?;
    let chat = quote.chat_jid.parse::<Jid>().ok()?;
    Some(build_quote_context_with_info(
        quote.message_id.clone(),
        &sender,
        &chat,
        &chat,
        &wa::Message::text(quote.text.clone()),
    ))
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

/// Celular brasileiro fica com um 9 a mais depois do DDD. O WhatsApp entrega na forma sem esse 9.
fn without_brazil_ninth_digit(digits: String) -> String {
    let bytes = digits.as_bytes();
    if bytes.len() == 13 && digits.starts_with("55") && bytes[4] == b'9' {
        let mut key = String::with_capacity(12);
        key.push_str(&digits[..4]);
        key.push_str(&digits[5..]);
        return key;
    }
    digits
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
    use std::{collections::HashMap, sync::Arc};

    use tokio::sync::RwLock;

    use super::{
        StoredQuote, TrackedMessages, bold_copy_code, copy_code_message, message_replying_to,
        normalize_phone, quick_reply_message, track_message,
    };
    use crate::whatsapp::client::Jid;
    use whatsapp_rust::prelude::MessageExt;

    #[test]
    fn quotes_the_stored_message() {
        let jid = Jid::pn("5551999999999");
        let quoted = message_replying_to(
            "Entendido".to_owned(),
            &StoredQuote {
                message_id: "ABC".to_owned(),
                sender_jid: jid.to_string(),
                chat_jid: jid.to_string(),
                text: "que hrs tu chega?".to_owned(),
                created_at: std::time::Instant::now(),
            },
        )
        .expect("quote");
        let extended = quoted
            .extended_text_message
            .as_option()
            .expect("extended text");
        assert_eq!(extended.text.as_deref(), Some("Entendido"));
        let context = extended.context_info.as_option().expect("context");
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
            &StoredQuote {
                message_id: "ABC".to_owned(),
                sender_jid: "not a jid".to_owned(),
                chat_jid: Jid::pn("5551999999999").to_string(),
                text: "oi".to_owned(),
                created_at: std::time::Instant::now(),
            },
        );
        assert!(quoted.is_none());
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
