use axum::{
    Json,
    response::{IntoResponse, Response},
};
use http::StatusCode;
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("invalid request: {0}")]
    InvalidRequest(&'static str),
    #[error("WhatsApp is not connected")]
    WhatsAppNotConnected,
    #[error("message delivery failed")]
    WhatsAppSendFailed,
    #[error("WhatsApp query failed")]
    WhatsAppQueryFailed,
    #[error("group not found")]
    GroupNotFound,
    #[error("observer not found")]
    ObserverNotFound,
    #[error("failed to persist observer configuration")]
    StorageFailed,
    #[error("{0}")]
    Unprocessable(String),
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, error, message) = match self {
            Self::InvalidRequest(message) => (
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                Some(message.to_owned()),
            ),
            Self::WhatsAppNotConnected => (
                StatusCode::SERVICE_UNAVAILABLE,
                "WHATSAPP_NOT_CONNECTED",
                None,
            ),
            Self::WhatsAppSendFailed | Self::WhatsAppQueryFailed | Self::StorageFailed => {
                (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", None)
            }
            Self::GroupNotFound => (
                StatusCode::NOT_FOUND,
                "GROUP_NOT_FOUND",
                Some("Group is not in this WhatsApp session".to_owned()),
            ),
            Self::ObserverNotFound => (StatusCode::NOT_FOUND, "OBSERVER_NOT_FOUND", None),
            Self::Unprocessable(message) => {
                (StatusCode::BAD_REQUEST, "INVALID_REQUEST", Some(message))
            }
        };
        (status, Json(ErrorBody { error, message })).into_response()
    }
}
