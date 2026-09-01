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
