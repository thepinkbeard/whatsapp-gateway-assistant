use axum::{Json, extract::State};
use serde::Serialize;

use crate::AppState;

#[derive(Serialize)]
pub struct WhatsAppStatusResponse {
    pub connected: bool,
}

#[derive(Serialize)]
pub struct QrCodeResponse {
    pub available: bool,
    pub qr: Option<String>,
}

pub async fn status(State(state): State<AppState>) -> Json<WhatsAppStatusResponse> {
    Json(WhatsAppStatusResponse {
        connected: state.whatsapp.is_connected(),
    })
}

pub async fn qr_code(State(state): State<AppState>) -> Json<QrCodeResponse> {
    let qr = state.whatsapp.current_qr().await;
    Json(QrCodeResponse {
        available: qr.is_some(),
        qr,
    })
}

pub async fn personal_status(
    State(state): State<AppState>,
) -> Result<Json<WhatsAppStatusResponse>, crate::error::AppError> {
    let personal = state
        .personal
        .as_ref()
        .ok_or(crate::error::AppError::PersonalDisabled)?;
    Ok(Json(WhatsAppStatusResponse {
        connected: personal.is_connected(),
    }))
}

pub async fn personal_qr(
    State(state): State<AppState>,
) -> Result<Json<QrCodeResponse>, crate::error::AppError> {
    let personal = state
        .personal
        .as_ref()
        .ok_or(crate::error::AppError::PersonalDisabled)?;
    let qr = personal.current_qr().await;
    Ok(Json(QrCodeResponse {
        available: qr.is_some(),
        qr,
    }))
}
