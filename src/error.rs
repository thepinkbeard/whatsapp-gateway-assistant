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
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, error, message) = match self {
            Self::InvalidRequest(message) => {
                (StatusCode::BAD_REQUEST, "INVALID_REQUEST", Some(message))
            }
            Self::WhatsAppNotConnected => (
                StatusCode::SERVICE_UNAVAILABLE,
                "WHATSAPP_NOT_CONNECTED",
                None,
            ),
            Self::WhatsAppSendFailed => (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", None),
        };
        (status, Json(ErrorBody { error, message })).into_response()
    }
}
