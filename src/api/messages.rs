use axum::{Json, extract::State, extract::rejection::JsonRejection};
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    error::AppError,
    media::{self, MediaKind},
    whatsapp::service::normalize_phone,
};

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
    let phone = normalize_phone(to)?;
    let caption = media::validate_caption(caption)?;
    let url = media::validate_media_url(url, &state.media)?;
    let image = media::download_media(&state.http, url, &state.media, MediaKind::Image).await?;
    state
        .whatsapp
        .send_image(
            phone,
            image.bytes,
            caption,
            Some(image.content_type),
            reply_to.map(str::to_owned),
        )
        .await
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
        ButtonRequest, ImageMessageRequest, MessageRequest, validate_buttons,
        validate_contact_name, validate_copy_code,
    };
    use crate::{media, whatsapp::service::normalize_phone};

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
        assert!(matches!(phone.as_deref(), Ok("555199999999")));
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
}
