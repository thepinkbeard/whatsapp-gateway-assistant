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
    #[error("message not found")]
    MessageNotFound,
    #[error("message has no media")]
    MessageHasNoMedia,
    #[error("media is too large")]
    MediaTooLarge,
    #[error("media download is only available on the primary session")]
    MediaPrimaryOnly,
    #[error("observer not found")]
    ObserverNotFound,
    #[error("failed to persist observer configuration")]
    StorageFailed,
    #[error("personal WhatsApp session is not enabled")]
    PersonalDisabled,
    #[error("personal WhatsApp is not connected")]
    PersonalNotConnected,
    #[error("check-in webhook is not configured")]
    CheckinDisabled,
    #[error("phone is not waiting on the assistant")]
    NotPending,
    #[error("inbound webhook is not configured")]
    InboundWebhookMissing,
    #[error("webhook was rejected")]
    WebhookRejected,
    #[error("media download failed")]
    MediaDownloadFailed,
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
            Self::WhatsAppSendFailed | Self::WhatsAppQueryFailed | Self::StorageFailed => {
                (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", None)
            }
            Self::GroupNotFound => (
                StatusCode::NOT_FOUND,
                "GROUP_NOT_FOUND",
                Some("Group is not in this WhatsApp session"),
            ),
            Self::MessageNotFound => (
                StatusCode::NOT_FOUND,
                "MESSAGE_NOT_FOUND",
                Some("Message is unknown or its delivery status has expired"),
            ),
            Self::MessageHasNoMedia => (
                StatusCode::BAD_REQUEST,
                "MESSAGE_HAS_NO_MEDIA",
                Some("Message has no downloadable media"),
            ),
            Self::MediaTooLarge => (
                StatusCode::BAD_REQUEST,
                "MEDIA_TOO_LARGE",
                Some("Media is larger than 20 MB"),
            ),
            Self::MediaPrimaryOnly => (
                StatusCode::BAD_REQUEST,
                "MEDIA_PRIMARY_ONLY",
                Some("Media download is only available on the primary session"),
            ),
            Self::ObserverNotFound => (StatusCode::NOT_FOUND, "OBSERVER_NOT_FOUND", None),
            Self::PersonalDisabled => (StatusCode::NOT_FOUND, "PERSONAL_DISABLED", None),
            Self::PersonalNotConnected => (
                StatusCode::SERVICE_UNAVAILABLE,
                "PERSONAL_NOT_CONNECTED",
                None,
            ),
            Self::CheckinDisabled => (StatusCode::NOT_FOUND, "CHECKIN_DISABLED", None),
            Self::NotPending => (
                StatusCode::CONFLICT,
                "NOT_PENDING",
                Some("This phone is not waiting on the assistant"),
            ),
            Self::InboundWebhookMissing => (
                StatusCode::SERVICE_UNAVAILABLE,
                "INBOUND_WEBHOOK_MISSING",
                None,
            ),
            Self::WebhookRejected => (StatusCode::BAD_GATEWAY, "WEBHOOK_REJECTED", None),
            Self::MediaDownloadFailed => (
                StatusCode::BAD_GATEWAY,
                "MEDIA_DOWNLOAD_FAILED",
                Some("Could not download the media"),
            ),
        };
        (status, Json(ErrorBody { error, message })).into_response()
    }
}
