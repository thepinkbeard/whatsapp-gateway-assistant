use chrono::Utc;

use crate::{AppState, checkin::to_chrono, error::AppError, whatsapp::service::normalize_phone};

pub async fn perform_send(
    state: &AppState,
    to: &str,
    message: &str,
    reply_to: Option<&str>,
) -> Result<String, AppError> {
    let gate = require_checkin(state)?;
    if gate.webhook.is_none() {
        return Err(AppError::CheckinDisabled);
    }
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
    gate.store
        .arm(phone, Utc::now(), to_chrono(gate.ttl))
        .await?;
    Ok(message_id)
}

pub async fn perform_close(state: &AppState, to: &str) -> Result<bool, AppError> {
    let gate = require_checkin(state)?;
    let phone = normalize_phone(to)?;
    gate.store.clear_pending(&phone).await
}

fn require_checkin(state: &AppState) -> Result<&crate::checkin::CheckinGate, AppError> {
    state.checkin.as_ref().ok_or(AppError::CheckinDisabled)
}
