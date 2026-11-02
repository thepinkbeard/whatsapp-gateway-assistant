use axum::{Json, extract::State, extract::rejection::JsonRejection};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    api::messages::MessageResponse,
    assistant::{deliver, to_chrono},
    error::AppError,
    observer::synthetic_oncall_message,
    whatsapp::service::normalize_phone,
};

#[derive(Debug, Deserialize)]
pub struct AssistantMessageRequest {
    pub to: String,
    pub message: String,
    #[serde(default)]
    pub reply_to: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EscalateRequest {
    pub to: String,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct CloseRequest {
    pub to: String,
}

#[derive(Serialize)]
pub struct CloseResponse {
    pub closed: bool,
}

pub async fn send_message(
    State(state): State<AppState>,
    request: Result<Json<AssistantMessageRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let message_id = perform_send(
        &state,
        &request.to,
        &request.message,
        request.reply_to.as_deref(),
    )
    .await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

pub async fn escalate(
    State(state): State<AppState>,
    request: Result<Json<EscalateRequest>, JsonRejection>,
) -> Result<Json<MessageResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let message_id = perform_escalate(&state, &request.to, &request.text).await?;
    Ok(Json(MessageResponse {
        success: true,
        message_id,
    }))
}

pub async fn close(
    State(state): State<AppState>,
    request: Result<Json<CloseRequest>, JsonRejection>,
) -> Result<Json<CloseResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let closed = perform_close(&state, &request.to).await?;
    Ok(Json(CloseResponse { closed }))
}

pub async fn perform_send(
    state: &AppState,
    to: &str,
    message: &str,
    reply_to: Option<&str>,
) -> Result<String, AppError> {
    let (store, settings) = require_personal(state)?;
    let phone = normalize_phone(to)?;
    if message.trim().is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }
    let message_id = state
        .whatsapp
        .send_text(
            phone.clone(),
            message.to_owned(),
            reply_to.map(str::to_owned),
        )
        .await?;
    store
        .arm(phone, Utc::now(), to_chrono(settings.assistant_ttl))
        .await?;
    Ok(message_id)
}

pub async fn perform_escalate(state: &AppState, to: &str, text: &str) -> Result<String, AppError> {
    let (store, settings) = require_personal(state)?;
    let phone = normalize_phone(to)?;
    let text = text.trim();
    if text.is_empty() {
        return Err(AppError::InvalidRequest("Message must not be empty"));
    }
    let contact = store
        .pending_contact(&phone, Utc::now())
        .await?
        .ok_or(AppError::NotPending)?;
    let webhook = state
        .inbound_webhook
        .clone()
        .ok_or(AppError::InboundWebhookMissing)?;
    let now = Utc::now();
    let payload = synthetic_oncall_message(&phone, &contact.name, text, now);
    let message_id = payload.message_id.clone();
    store.clear_pending(&phone).await?;
    if let Err(error) = deliver(&state.http, &webhook, &payload).await {
        let _ = store
            .arm(phone, now, to_chrono(settings.assistant_ttl))
            .await;
        return Err(error);
    }
    Ok(message_id)
}

pub async fn perform_close(state: &AppState, to: &str) -> Result<bool, AppError> {
    let (store, _) = require_personal(state)?;
    let phone = normalize_phone(to)?;
    store.clear_pending(&phone).await
}

fn require_personal(
    state: &AppState,
) -> Result<
    (
        &crate::assistant::AssistantStore,
        &crate::config::PersonalSettings,
    ),
    AppError,
> {
    match (&state.assistant, &state.personal_settings) {
        (Some(store), Some(settings)) => Ok((store, settings)),
        _ => Err(AppError::PersonalDisabled),
    }
}
