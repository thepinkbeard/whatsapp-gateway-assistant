use std::time::Duration;

use axum::{Json, extract::State, extract::rejection::JsonRejection};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{AppState, config::MediaSettings, error::AppError, whatsapp::service::normalize_phone};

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

const VIDEO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CAPTION_CHARS: usize = 1024;

#[derive(Serialize)]
pub struct MessageResponse {
    pub success: bool,
    pub message_id: String,
}

pub async fn send_message(
    State(state): State<AppState>,
    request: Result<Json<MessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let phone = normalize_phone(&request.to)?;
    if request.message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }

    let message_id = state
        .whatsapp
        .send_text(phone, request.message, request.reply_to)
        .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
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
    let caption = validate_caption(request.caption)?;
    let url = validate_media_url(&request.url, &state.media)?;
    let video = download_video(&state.http, url, &state.media).await?;

    let message_id = state.whatsapp.send_video(phone, video, caption).await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

fn validate_caption(caption: Option<String>) -> Result<Option<String>, AppError> {
    let Some(caption) = caption.map(|value| value.trim().to_owned()) else {
        return Ok(None);
    };
    if caption.is_empty() {
        return Ok(None);
    }
    if caption.chars().count() > MAX_CAPTION_CHARS {
        return Err(AppError::InvalidRequest("Caption is too long"));
    }
    Ok(Some(caption))
}

fn host_allowed(url: &reqwest::Url, media: &MediaSettings) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            media
                .allowed_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(host))
        })
}

fn validate_media_url(value: &str, media: &MediaSettings) -> Result<reqwest::Url, AppError> {
    if media.allowed_hosts.is_empty() {
        return Err(AppError::InvalidRequest("Video sending is not configured"));
    }
    let url = reqwest::Url::parse(value.trim())
        .map_err(|_| AppError::InvalidRequest("Invalid video URL"))?;
    if !host_allowed(&url, media) {
        return Err(AppError::InvalidRequest("Video URL host is not allowed"));
    }
    Ok(url)
}

async fn download_video(
    http: &reqwest::Client,
    url: reqwest::Url,
    media: &MediaSettings,
) -> Result<Vec<u8>, AppError> {
    let mut response = http
        .get(url)
        .timeout(VIDEO_DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            warn!(error = %error, "video download failed");
            AppError::MediaDownloadFailed
        })?;
    // A redirect may leave the allowed hosts: check where we ended up before
    // reading anything.
    if !host_allowed(response.url(), media) {
        return Err(AppError::InvalidRequest("Video URL host is not allowed"));
    }
    if !response.status().is_success() {
        warn!(status = %response.status(), "video download returned an error");
        return Err(AppError::MediaDownloadFailed);
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !content_type.starts_with("video/mp4")
        && !content_type.starts_with("application/octet-stream")
    {
        return Err(AppError::InvalidRequest("URL is not an MP4 video"));
    }
    if response
        .content_length()
        .is_some_and(|length| length as usize > media.max_bytes)
    {
        return Err(AppError::InvalidRequest("Video is too large"));
    }
    let mut video = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        warn!(error = %error, "video download interrupted");
        AppError::MediaDownloadFailed
    })? {
        if video.len() + chunk.len() > media.max_bytes {
            return Err(AppError::InvalidRequest("Video is too large"));
        }
        video.extend_from_slice(&chunk);
    }
    if video.is_empty() {
        return Err(AppError::MediaDownloadFailed);
    }
    Ok(video)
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
    use super::{
        ButtonRequest, MessageRequest, validate_buttons, validate_caption, validate_contact_name,
        validate_copy_code, validate_media_url,
    };
    use crate::{config::MediaSettings, whatsapp::service::normalize_phone};

    fn media() -> MediaSettings {
        MediaSettings {
            allowed_hosts: vec!["ha.example.com".to_owned()],
            max_bytes: 1024,
        }
    }

    #[test]
    fn video_url_must_be_https_on_an_allowed_host() {
        assert!(validate_media_url("https://ha.example.com/local/alarme/a.mp4", &media()).is_ok());
        assert!(validate_media_url("https://HA.example.com/a.mp4", &media()).is_ok());
        assert!(validate_media_url("http://ha.example.com/a.mp4", &media()).is_err());
        assert!(validate_media_url("https://evil.example/a.mp4", &media()).is_err());
        assert!(validate_media_url("https://ha.example.com.evil.io/a.mp4", &media()).is_err());
        assert!(validate_media_url("not a url", &media()).is_err());
        assert!(
            validate_media_url("https://ha.example.com/a.mp4", &MediaSettings::default()).is_err()
        );
    }

    #[test]
    fn caption_is_optional_and_bounded() {
        assert_eq!(validate_caption(None).unwrap(), None);
        assert_eq!(validate_caption(Some("  ".to_owned())).unwrap(), None);
        assert_eq!(
            validate_caption(Some(" Garagem ".to_owned()))
                .unwrap()
                .as_deref(),
            Some("Garagem")
        );
        assert!(validate_caption(Some("a".repeat(1025))).is_err());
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
        assert!(matches!(phone.as_deref(), Ok("5551999999999")));
    }
}
