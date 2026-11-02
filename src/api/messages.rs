use axum::{Json, extract::State, extract::rejection::JsonRejection};
use serde::{Deserialize, Serialize};

use crate::{AppState, error::AppError, whatsapp::service::normalize_phone};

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
        ButtonRequest, MessageRequest, validate_buttons, validate_contact_name, validate_copy_code,
    };
    use crate::whatsapp::service::normalize_phone;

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
