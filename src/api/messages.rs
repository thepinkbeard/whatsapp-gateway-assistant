use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    error::AppError,
    history::{Account, ChatFilter, parse_account},
    inbound_media::{DownloadedInboundMedia, declared_size, encode_download, ensure_within_limit},
    media::{self, MediaKind},
    observer::parse_group_id,
    whatsapp::service::{DeliveryStatus, normalize_phone},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageDestination {
    Phone(String),
    Group(String),
}

/// Phone numbers keep the current normalization. A `@g.us` JID is a group send.
pub fn parse_message_destination(to: &str) -> Result<MessageDestination, AppError> {
    let to = to.trim();
    if to.contains('@') {
        parse_group_id(to).map(MessageDestination::Group)
    } else {
        normalize_phone(to).map(MessageDestination::Phone)
    }
}

#[derive(Debug, Deserialize)]
pub struct MessageRequest {
    pub to: String,
    pub message: String,
    #[serde(default)]
    pub reply_to: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ButtonRequest {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Deserialize)]
pub struct ButtonsMessageRequest {
    pub to: String,
    pub message: String,
    pub buttons: Vec<ButtonRequest>,
}

#[derive(Debug, Deserialize)]
pub struct ContactRequest {
    pub phone: String,
    pub full_name: String,
    pub first_name: String,
}

#[derive(Debug, Deserialize)]
pub struct ContactCardRequest {
    pub to: String,
    pub name: String,
    pub phone: String,
}

#[derive(Debug, Deserialize)]
pub struct CodeMessageRequest {
    pub to: String,
    pub message: String,
    pub copy_code: String,
}

#[derive(Debug, Deserialize)]
pub struct VideoMessageRequest {
    pub to: String,
    /// HTTPS URL of an MP4 on a host listed in `MEDIA_ALLOWED_HOSTS`.
    pub url: String,
    #[serde(default)]
    pub caption: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ImageMessageRequest {
    pub to: String,
    /// HTTPS URL of an image on a host listed in `MEDIA_ALLOWED_HOSTS`.
    pub url: String,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DocumentMessageRequest {
    pub to: String,
    /// Document bytes as standard base64, optionally prefixed with a data URL.
    #[serde(default)]
    pub data_base64: Option<String>,
    /// HTTPS URL of a document on a host listed in `MEDIA_ALLOWED_HOSTS`.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub mimetype: Option<String>,
}

#[derive(Serialize)]
pub struct MessageResponse {
    pub success: bool,
    pub message_id: String,
}

#[derive(Serialize)]
pub struct MessageStatusResponse {
    pub message_id: String,
    pub status: DeliveryStatus,
}

pub async fn send_message(
    State(state): State<AppState>,
    request: Result<Json<MessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    if request.message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }

    let message_id = match parse_message_destination(&request.to)? {
        MessageDestination::Phone(phone) => {
            state
                .whatsapp
                .send_text(phone, request.message, request.reply_to)
                .await?
        }
        MessageDestination::Group(group_id) => {
            state
                .whatsapp
                .send_group_text(group_id, request.message, request.reply_to)
                .await?
        }
    };
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

/// Shared by MCP `send_message`. Sends 1:1 text on the primary WhatsApp
/// session. Does not arm assistant, check-in, or on-call wait state.
pub async fn perform_send_text(
    state: &AppState,
    to: &str,
    message: &str,
    reply_to: Option<&str>,
) -> Result<String, AppError> {
    let phone = send_text_args(to, message)?;
    state
        .whatsapp
        .send_text(phone, message.to_owned(), reply_to.map(str::to_owned))
        .await
}

/// Phone and message checks for [`perform_send_text`]. They run before
/// `WhatsAppService::send_text`, so a bad 1:1 send never reaches the client.
fn send_text_args(to: &str, message: &str) -> Result<String, AppError> {
    let phone = normalize_phone(to)?;
    if message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }
    Ok(phone)
}

/// Shared by MCP `send_group_message`.
pub async fn perform_send_group(
    state: &AppState,
    chat_id: &str,
    message: &str,
    reply_to: Option<&str>,
) -> Result<String, AppError> {
    let group_id = parse_group_id(chat_id)?;
    if message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }
    state
        .whatsapp
        .send_group_text(group_id, message.to_owned(), reply_to.map(str::to_owned))
        .await
}

pub async fn send_buttons_message(
    State(state): State<AppState>,
    request: Result<Json<ButtonsMessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let phone = normalize_phone(&request.to)?;
    if request.message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }
    validate_buttons(&request.buttons)?;

    let message_id = state
        .whatsapp
        .send_buttons(
            phone,
            request.message,
            request
                .buttons
                .into_iter()
                .map(|button| (button.id, button.title))
                .collect(),
        )
        .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

pub async fn send_contact_message(
    State(state): State<AppState>,
    request: Result<Json<ContactCardRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let message_id =
        perform_send_contact(&state, &request.to, &request.name, &request.phone).await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

/// Shared by HTTP `POST /message/contact` and the MCP `send_contact` tool.
pub async fn perform_send_contact(
    state: &AppState,
    to: &str,
    name: &str,
    phone: &str,
) -> Result<String, AppError> {
    let (to, name, phone) = contact_card_args(to, name, phone)?;
    state.whatsapp.send_contact(to, name, phone).await
}

/// Phone and name checks for [`perform_send_contact`]. They run before
/// `WhatsAppService::send_contact`, so a bad card never reaches the client.
fn contact_card_args(
    to: &str,
    name: &str,
    phone: &str,
) -> Result<(String, String, String), AppError> {
    let to = normalize_phone(to)?;
    let phone = normalize_phone(phone)?;
    let name = validate_contact_name(name, 80)?;
    Ok((to, name, phone))
}

pub async fn message_status(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
) -> Result<Json<MessageStatusResponse>, AppError> {
    let status = state.whatsapp.message_delivery_status(&message_id).await;
    delivery_status_response(message_id, status)
}

#[derive(Debug, Deserialize)]
pub struct MediaQuery {
    #[serde(default)]
    pub chat: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
}

pub async fn message_media(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
    Query(query): Query<MediaQuery>,
) -> Result<Json<DownloadedInboundMedia>, AppError> {
    let media = perform_download_media(
        &state,
        &message_id,
        query.chat.as_deref(),
        query.account.as_deref(),
    )
    .await?;
    Ok(Json(media))
}

/// Shared by HTTP `GET /message/{id}/media` and the MCP `download_media` tool.
/// Only the primary session is supported. Keys live in the 24-hour history.
pub async fn perform_download_media(
    state: &AppState,
    message_id: &str,
    chat: Option<&str>,
    account: Option<&str>,
) -> Result<DownloadedInboundMedia, AppError> {
    let message_id = message_id.trim();
    if message_id.is_empty() {
        return Err(AppError::InvalidRequest("message_id must not be empty"));
    }
    let media =
        resolve_media_for_download(&state.history, message_id, chat, account, Utc::now()).await?;
    if let Some(size) = declared_size(&media) {
        ensure_within_limit(size)?;
    }
    let params = media.download_params()?;
    let bytes = state.whatsapp.download_inbound_media(&params).await?;
    encode_download(message_id.to_owned(), &media, bytes)
}

/// Finds stored CDN keys for a received primary-session message.
pub async fn resolve_media_for_download(
    history: &crate::history::MessageHistory,
    message_id: &str,
    chat: Option<&str>,
    account: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> Result<crate::inbound_media::StoredMedia, AppError> {
    let account = match parse_account(account)? {
        None | Some(Account::Primary) => Account::Primary,
        Some(Account::Personal) => return Err(AppError::MediaPrimaryOnly),
    };
    let stored = history
        .message_by_id(account, message_id, now)
        .await?
        .ok_or(AppError::MessageNotFound)?;
    if let Some(chat) = chat.map(str::trim).filter(|value| !value.is_empty())
        && !message_matches_chat(&stored, chat)?
    {
        return Err(AppError::MessageNotFound);
    }
    if stored.from_me {
        return Err(AppError::MessageHasNoMedia);
    }
    history
        .media_by_id(account, message_id, now)
        .await?
        .ok_or(AppError::MessageHasNoMedia)
}

fn message_matches_chat(
    stored: &crate::history::StoredMessage,
    chat: &str,
) -> Result<bool, AppError> {
    match ChatFilter::parse(chat)? {
        ChatFilter::Phone(phone) => Ok(!stored.is_group
            && (stored.phone.as_deref() == Some(phone.as_str())
                || stored.chat_id.starts_with(&phone))),
        ChatFilter::ChatId(chat_id) => Ok(stored.chat_id == chat_id),
    }
}

fn delivery_status_response(
    message_id: String,
    status: Option<DeliveryStatus>,
) -> Result<Json<MessageStatusResponse>, AppError> {
    let status = status.ok_or(AppError::MessageNotFound)?;
    Ok(Json(MessageStatusResponse { message_id, status }))
}

pub async fn save_contact(
    State(state): State<AppState>,
    request: Result<Json<ContactRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let phone = normalize_phone(&request.phone)?;
    let full_name = validate_contact_name(&request.full_name, 80)?;
    let first_name = validate_contact_name(&request.first_name, 40)?;
    state
        .whatsapp
        .save_contact(phone, full_name, first_name)
        .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id: String::new(),
    }))
}

pub async fn send_code_message(
    State(state): State<AppState>,
    request: Result<Json<CodeMessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let phone = normalize_phone(&request.to)?;
    if request.message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }
    validate_copy_code(&request.copy_code)?;

    let message_id = state
        .whatsapp
        .send_copy_code(phone, request.message, request.copy_code)
        .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

pub async fn send_video_message(
    State(state): State<AppState>,
    request: Result<Json<VideoMessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let phone = normalize_phone(&request.to)?;
    let caption = media::validate_caption(request.caption)?;
    let url = media::validate_media_url(&request.url, &state.media)?;
    let video = media::download_media(&state.http, url, &state.media, MediaKind::Video).await?;

    let message_id = state
        .whatsapp
        .send_video(phone, video.bytes, caption)
        .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

pub async fn send_image_message(
    State(state): State<AppState>,
    request: Result<Json<ImageMessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let message_id = perform_send_image(
        &state,
        &request.to,
        &request.url,
        request.caption,
        request.reply_to.as_deref(),
    )
    .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

/// Shared by HTTP `POST /message/image` and the MCP `send_image` tool.
pub async fn perform_send_image(
    state: &AppState,
    to: &str,
    url: &str,
    caption: Option<String>,
    reply_to: Option<&str>,
) -> Result<String, AppError> {
    let destination = parse_message_destination(to)?;
    let caption = media::validate_caption(caption)?;
    let url = media::validate_media_url(url, &state.media)?;
    let image = media::download_media(&state.http, url, &state.media, MediaKind::Image).await?;
    let reply_to = reply_to.map(str::to_owned);
    match destination {
        MessageDestination::Phone(phone) => {
            state
                .whatsapp
                .send_image(
                    phone,
                    image.bytes,
                    caption,
                    Some(image.content_type),
                    reply_to,
                )
                .await
        }
        MessageDestination::Group(group_id) => {
            state
                .whatsapp
                .send_group_image(
                    group_id,
                    image.bytes,
                    caption,
                    Some(image.content_type),
                    reply_to,
                )
                .await
        }
    }
}

pub async fn send_document_message(
    State(state): State<AppState>,
    request: Result<Json<DocumentMessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let message_id = perform_send_document(
        &state,
        &request.to,
        request.data_base64.as_deref(),
        request.url.as_deref(),
        request.filename,
        request.caption,
        request.reply_to.as_deref(),
        request.mimetype.as_deref(),
    )
    .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

/// Shared by HTTP `POST /message/document` and the MCP `send_document` tool.
#[allow(clippy::too_many_arguments)]
pub async fn perform_send_document(
    state: &AppState,
    to: &str,
    data_base64: Option<&str>,
    url: Option<&str>,
    filename: Option<String>,
    caption: Option<String>,
    reply_to: Option<&str>,
    mimetype: Option<&str>,
) -> Result<String, AppError> {
    let destination = parse_message_destination(to)?;
    let caption = media::validate_caption(caption)?;
    let source = media::document_source(data_base64, url)?;
    let (bytes, hinted_mimetype, hinted_filename) = match source {
        media::DocumentSource::Base64(data) => {
            let (bytes, data_url_mime) =
                media::decode_document_base64(&data, media::DOCUMENT_MAX_BYTES)?;
            (bytes, data_url_mime, None)
        }
        media::DocumentSource::Url(url) => {
            let parsed = media::validate_media_url(&url, &state.media)?;
            let hinted_filename = media::filename_from_url(&parsed);
            let document =
                media::download_media(&state.http, parsed, &state.media, MediaKind::Document)
                    .await?;
            (document.bytes, Some(document.content_type), hinted_filename)
        }
    };
    let prepared = media::prepare_document(
        bytes,
        mimetype,
        filename.as_deref(),
        hinted_mimetype.as_deref(),
        hinted_filename.as_deref(),
        media::DOCUMENT_MAX_BYTES,
    )?;
    let reply_to = reply_to.map(str::to_owned);
    match destination {
        MessageDestination::Phone(phone) => {
            state
                .whatsapp
                .send_document(
                    phone,
                    prepared.bytes,
                    caption,
                    prepared.mimetype,
                    prepared.filename,
                    reply_to,
                )
                .await
        }
        MessageDestination::Group(group_id) => {
            state
                .whatsapp
                .send_group_document(
                    group_id,
                    prepared.bytes,
                    caption,
                    prepared.mimetype,
                    prepared.filename,
                    reply_to,
                )
                .await
        }
    }
}

fn validate_buttons(buttons: &[ButtonRequest]) -> Result<(), AppError> {
    if buttons.is_empty() || buttons.len() > 3 {
        return Err(AppError::InvalidRequest("Send one to three buttons"));
    }
    for button in buttons {
        let id = button.id.trim();
        let title = button.title.trim();
        if id.is_empty()
            || id.len() > 256
            || !id.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
        {
            return Err(AppError::InvalidRequest("Invalid button id"));
        }
        if title.is_empty() || title.chars().count() > 20 {
            return Err(AppError::InvalidRequest("Invalid button title"));
        }
    }
    Ok(())
}

fn validate_contact_name(value: &str, max_chars: usize) -> Result<String, AppError> {
    let name = value.trim();
    let chars = name.chars().count();
    if name.is_empty() || chars > max_chars || name.chars().any(|character| character.is_control())
    {
        return Err(AppError::InvalidRequest("Invalid contact name"));
    }
    Ok(name.to_owned())
}

fn validate_copy_code(value: &str) -> Result<(), AppError> {
    if value.trim().is_empty() {
        return Err(AppError::InvalidRequest("Copy code must not be empty"));
    }
    if value.len() > 128
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(AppError::InvalidRequest("Invalid copy code"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        extract::Path,
        http::{Request, StatusCode},
        routing::get,
    };
    use tower::ServiceExt;

    use super::{
        ButtonRequest, ContactCardRequest, DocumentMessageRequest, ImageMessageRequest,
        MessageDestination, MessageRequest, contact_card_args, delivery_status_response,
        parse_message_destination, resolve_media_for_download, send_text_args, validate_buttons,
        validate_contact_name, validate_copy_code,
    };
    use crate::{
        error::AppError,
        history::{Account, MessageHistory, NewMessage},
        inbound_media::StoredMedia,
        media,
        whatsapp::service::{DeliveryStatus, normalize_phone},
    };
    use chrono::{TimeZone, Utc};

    #[test]
    fn image_request_carries_url_caption_and_optional_reply() {
        let json = r#"{
            "to": "5551999999999",
            "url": "https://ha.example.com/api/image_proxy/cam?token=secret",
            "caption": "Pessoa na garagem",
            "reply_to": "3EB0ABC"
        }"#;
        let request: ImageMessageRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.to, "5551999999999");
        assert!(request.url.contains("token=secret"));
        assert_eq!(request.caption.as_deref(), Some("Pessoa na garagem"));
        assert_eq!(request.reply_to.as_deref(), Some("3EB0ABC"));
    }

    #[test]
    fn image_request_caption_and_reply_are_optional() {
        let request: ImageMessageRequest = serde_json::from_str(
            r#"{ "to": "5551999999999", "url": "https://ha.example.com/snap.jpg" }"#,
        )
        .unwrap();
        assert!(request.caption.is_none());
        assert!(request.reply_to.is_none());
    }

    #[test]
    fn image_request_accepts_group_jid() {
        let request: ImageMessageRequest = serde_json::from_str(
            r#"{
                "to": "120363021033254949@g.us",
                "url": "https://ha.example.com/snap.jpg",
                "caption": "Pessoa na garagem",
                "reply_to": "3EB0ABC"
            }"#,
        )
        .unwrap();
        assert_eq!(request.to, "120363021033254949@g.us");
        assert_eq!(
            parse_message_destination(&request.to).unwrap(),
            MessageDestination::Group("120363021033254949@g.us".to_owned())
        );
        assert_eq!(request.caption.as_deref(), Some("Pessoa na garagem"));
        assert_eq!(request.reply_to.as_deref(), Some("3EB0ABC"));
    }

    #[test]
    fn document_request_carries_base64_and_optional_fields() {
        let json = r#"{
            "to": "5551999999999",
            "data_base64": "JVBERi0xLjQK",
            "filename": "contrato.pdf",
            "caption": "Contrato",
            "reply_to": "3EB0ABC",
            "mimetype": "application/pdf"
        }"#;
        let request: DocumentMessageRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.to, "5551999999999");
        assert_eq!(request.data_base64.as_deref(), Some("JVBERi0xLjQK"));
        assert!(request.url.is_none());
        assert_eq!(request.filename.as_deref(), Some("contrato.pdf"));
        assert_eq!(request.caption.as_deref(), Some("Contrato"));
        assert_eq!(request.reply_to.as_deref(), Some("3EB0ABC"));
        assert_eq!(request.mimetype.as_deref(), Some("application/pdf"));
    }

    #[test]
    fn document_destination_routes_phone_and_group_jid() {
        assert_eq!(
            parse_message_destination("5551999999999").unwrap(),
            MessageDestination::Phone("555199999999".to_owned())
        );
        assert_eq!(
            parse_message_destination("120363021033254949@g.us").unwrap(),
            MessageDestination::Group("120363021033254949@g.us".to_owned())
        );
        let request: DocumentMessageRequest = serde_json::from_str(
            r#"{
                "to": "120363021033254949@g.us",
                "url": "https://ha.example.com/contrato.pdf",
                "reply_to": "3EB0ABC"
            }"#,
        )
        .unwrap();
        assert_eq!(request.to, "120363021033254949@g.us");
        assert_eq!(
            parse_message_destination(&request.to).unwrap(),
            MessageDestination::Group("120363021033254949@g.us".to_owned())
        );
        assert!(parse_message_destination("5551999999999@s.whatsapp.net").is_err());
    }

    #[test]
    fn image_destination_routes_phone_and_group_jid() {
        assert_eq!(
            parse_message_destination("5551999999999").unwrap(),
            MessageDestination::Phone("555199999999".to_owned())
        );
        assert_eq!(
            parse_message_destination("120363021033254949@g.us").unwrap(),
            MessageDestination::Group("120363021033254949@g.us".to_owned())
        );
        assert!(parse_message_destination("5551999999999@s.whatsapp.net").is_err());
    }

    #[test]
    fn request_requires_a_non_empty_message() {
        let request = MessageRequest {
            to: "5551999999999".to_owned(),
            message: "   ".to_owned(),
            reply_to: None,
        };
        assert!(request.message.trim().is_empty());
    }

    #[test]
    fn buttons_require_a_short_title_and_a_stable_id() {
        let ok = vec![
            ButtonRequest {
                id: "accept".to_owned(),
                title: "Vou atender".to_owned(),
            },
            ButtonRequest {
                id: "handoff".to_owned(),
                title: "Chamar outro".to_owned(),
            },
        ];
        assert!(validate_buttons(&ok).is_ok());
        assert!(validate_buttons(&[]).is_err());
        assert!(
            validate_buttons(&[ButtonRequest {
                id: "accept".to_owned(),
                title: "Iniciarei o atendimento".to_owned(),
            }])
            .is_err()
        );
        assert!(
            validate_buttons(&[ButtonRequest {
                id: "bad id".to_owned(),
                title: "Vou atender".to_owned(),
            }])
            .is_err()
        );
    }

    #[test]
    fn contact_card_request_carries_recipient_name_and_phone() {
        let request: ContactCardRequest = serde_json::from_str(
            r#"{"to":"5551999999999","name":"Ana Silva","phone":"+55 51 92636-1529"}"#,
        )
        .unwrap();
        assert_eq!(request.to, "5551999999999");
        assert_eq!(request.name, "Ana Silva");
        assert_eq!(request.phone, "+55 51 92636-1529");
        assert!(validate_contact_name(&request.name, 80).is_ok());
        assert!(validate_contact_name("", 80).is_err());
    }

    #[tokio::test]
    async fn status_endpoint_returns_not_found_for_an_unknown_id() {
        let app = Router::new().route(
            "/message/{id}/status",
            get(|Path(message_id): Path<String>| async move {
                let status = (message_id == "3EB0").then_some(DeliveryStatus::Read);
                delivery_status_response(message_id, status)
            }),
        );

        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/message/missing/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let missing_body = axum::body::to_bytes(missing.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            missing_body.as_ref(),
            br#"{"error":"MESSAGE_NOT_FOUND","message":"Message is unknown or its delivery status has expired"}"#
        );

        let known = app
            .oneshot(
                Request::builder()
                    .uri("/message/3EB0/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(known.status(), StatusCode::OK);
        let known_body = axum::body::to_bytes(known.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            known_body.as_ref(),
            br#"{"message_id":"3EB0","status":"read"}"#
        );
    }

    #[test]
    fn perform_send_text_rejects_invalid_phone_group_jid_and_empty_message() {
        assert!(matches!(
            send_text_args("nope", "Olá"),
            Err(AppError::InvalidRequest("Invalid phone number"))
        ));
        assert!(matches!(
            send_text_args("120363021033254949@g.us", "Olá"),
            Err(AppError::InvalidRequest("Invalid phone number"))
        ));
        assert!(matches!(
            send_text_args("5551999999999", "   "),
            Err(AppError::InvalidRequest("Message must not be empty"))
        ));
        assert_eq!(
            send_text_args("+55 (51) 99999-9999", "Olá").unwrap(),
            "555199999999"
        );
    }

    #[test]
    fn perform_send_contact_rejects_invalid_phone_and_empty_name_before_sending() {
        assert!(matches!(
            contact_card_args("nope", "Ana Silva", "5551999999999"),
            Err(AppError::InvalidRequest("Invalid phone number"))
        ));
        assert!(matches!(
            contact_card_args("5551999999999", "Ana Silva", "12"),
            Err(AppError::InvalidRequest("Invalid phone number"))
        ));
        assert!(matches!(
            contact_card_args("5551999999999", "  ", "5551888888888"),
            Err(AppError::InvalidRequest("Invalid contact name"))
        ));
        let (to, name, phone) =
            contact_card_args("5551999999999", " Ana Silva ", "+55 51 92636-1529").unwrap();
        assert_eq!(to, "555199999999");
        assert_eq!(name, "Ana Silva");
        assert_eq!(phone, "555126361529");
    }

    #[test]
    fn contact_name_rejects_empty_and_control_characters() {
        assert_eq!(
            validate_contact_name(" Ana Silva ", 80).unwrap(),
            "Ana Silva"
        );
        assert!(validate_contact_name("  ", 80).is_err());
        assert!(validate_contact_name("Ana\nSilva", 80).is_err());
        assert!(validate_contact_name("Ana", 2).is_err());
    }

    #[test]
    fn copy_code_requires_non_empty_single_line_value() {
        assert!(validate_copy_code("583921").is_ok());
        assert!(validate_copy_code(" ").is_err());
        assert!(validate_copy_code("583921\n").is_err());
        assert!(validate_copy_code("583*921").is_err());
    }

    #[test]
    fn normalized_phone_is_accepted() {
        let phone = normalize_phone("+55 (51) 99999-9999");
        assert!(matches!(phone.as_deref(), Ok("555199999999")));
    }

    #[test]
    fn send_destination_keeps_phones_and_accepts_group_jids() {
        assert_eq!(
            parse_message_destination("+55 (51) 99999-9999").unwrap(),
            MessageDestination::Phone("555199999999".to_owned())
        );
        assert_eq!(
            parse_message_destination(" 120363021033254949@g.us ").unwrap(),
            MessageDestination::Group("120363021033254949@g.us".to_owned())
        );
        assert!(parse_message_destination("5551999999999@s.whatsapp.net").is_err());
        assert!(parse_message_destination("not-a-jid").is_err());
    }

    #[test]
    fn media_url_validation_is_shared_with_video() {
        let settings = crate::config::MediaSettings {
            allowed_hosts: vec!["ha.example.com".to_owned()],
            max_bytes: 1024,
        };
        assert!(media::validate_media_url("https://ha.example.com/a.jpg", &settings).is_ok());
        assert!(media::validate_media_url("http://ha.example.com/a.jpg", &settings).is_err());
    }

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 28, 12, 0, 0).unwrap()
    }

    fn inbound_document(id: &str) -> NewMessage {
        NewMessage {
            account: Account::Primary,
            message_id: id.to_owned(),
            chat_id: "120363021033254949@g.us".to_owned(),
            phone: Some("555199999999".to_owned()),
            is_group: true,
            from_me: false,
            sender_name: Some("Ana".to_owned()),
            chat_name: Some("Ops".to_owned()),
            kind: "document",
            text: "[documento: contrato.pdf]".to_owned(),
            at: now(),
        }
    }

    fn document_keys(size: u64) -> StoredMedia {
        StoredMedia {
            media_type: "document".to_owned(),
            filename: Some("contrato.pdf".to_owned()),
            mimetype: Some("application/pdf".to_owned()),
            size: Some(size),
            direct_path: Some("/v/t62/contrato".to_owned()),
            media_key: Some(vec![1; 32]),
            file_sha256: Some(vec![2; 32]),
            file_enc_sha256: Some(vec![3; 32]),
            file_length: Some(size),
        }
    }

    #[tokio::test]
    async fn download_lookup_reports_missing_message_and_missing_media() {
        let history = MessageHistory::in_memory();
        assert!(matches!(
            resolve_media_for_download(&history, "MISSING", None, None, now()).await,
            Err(AppError::MessageNotFound)
        ));

        history
            .record(inbound_document("3EB0DOC"), now())
            .await
            .unwrap();
        assert!(matches!(
            resolve_media_for_download(&history, "3EB0DOC", None, None, now()).await,
            Err(AppError::MessageHasNoMedia)
        ));

        history
            .record_media(
                Account::Primary,
                "3EB0DOC",
                "120363021033254949@g.us",
                document_keys(1024),
                now(),
                now(),
            )
            .await
            .unwrap();
        let media = resolve_media_for_download(
            &history,
            "3EB0DOC",
            Some("120363021033254949@g.us"),
            Some("primary"),
            now(),
        )
        .await
        .unwrap();
        assert_eq!(media.filename.as_deref(), Some("contrato.pdf"));

        assert!(matches!(
            resolve_media_for_download(&history, "3EB0DOC", Some("555199999999"), None, now())
                .await,
            Err(AppError::MessageNotFound)
        ));
        assert!(matches!(
            resolve_media_for_download(&history, "3EB0DOC", None, Some("personal"), now()).await,
            Err(AppError::MediaPrimaryOnly)
        ));
    }

    #[tokio::test]
    async fn download_lookup_rejects_declared_size_over_twenty_mb() {
        let history = MessageHistory::in_memory();
        history
            .record(inbound_document("3EB0BIG"), now())
            .await
            .unwrap();
        history
            .record_media(
                Account::Primary,
                "3EB0BIG",
                "120363021033254949@g.us",
                document_keys(crate::inbound_media::INBOUND_MEDIA_MAX_BYTES as u64 + 1),
                now(),
                now(),
            )
            .await
            .unwrap();
        let media = resolve_media_for_download(&history, "3EB0BIG", None, None, now())
            .await
            .unwrap();
        assert!(matches!(
            crate::inbound_media::ensure_within_limit(media.size.unwrap()),
            Err(AppError::MediaTooLarge)
        ));
    }

    #[test]
    fn download_errors_keep_stable_http_codes() {
        use axum::response::IntoResponse;
        let no_media = AppError::MessageHasNoMedia.into_response();
        assert_eq!(no_media.status(), StatusCode::BAD_REQUEST);
        let too_large = AppError::MediaTooLarge.into_response();
        assert_eq!(too_large.status(), StatusCode::BAD_REQUEST);
        let missing = AppError::MessageNotFound.into_response();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let failed = AppError::MediaDownloadFailed.into_response();
        assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    }
}
