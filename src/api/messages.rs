use axum::{Json, extract::State, extract::rejection::JsonRejection};
use serde::{Deserialize, Serialize};

use crate::{AppState, error::AppError, whatsapp::service::normalize_phone};

#[derive(Debug, Deserialize)]
pub struct MessageRequest {
    pub to: String,
    pub message: String,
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

    let message_id = state.whatsapp.send_text(phone, request.message).await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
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
    use super::{MessageRequest, validate_copy_code};
    use crate::whatsapp::service::normalize_phone;

    #[test]
    fn request_requires_a_non_empty_message() {
        let request = MessageRequest {
            to: "5551999999999".to_owned(),
            message: "   ".to_owned(),
        };
        assert!(request.message.trim().is_empty());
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
