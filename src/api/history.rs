use axum::{
    Json,
    extract::{Query, State},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    error::AppError,
    history::{ChatFilter, DEFAULT_LIMIT, StoredMessage, parse_account},
};

#[derive(Debug, Deserialize)]
pub struct RecentQuery {
    pub chat: String,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Serialize)]
pub struct RecentResponse {
    pub messages: Vec<StoredMessage>,
}

pub async fn recent_messages(
    State(state): State<AppState>,
    Query(query): Query<RecentQuery>,
) -> Result<Json<RecentResponse>, AppError> {
    let messages =
        perform_recent(&state, &query.chat, query.account.as_deref(), query.limit).await?;
    Ok(Json(RecentResponse { messages }))
}

/// Last messages of one conversation in the 24-hour window, oldest first.
pub async fn perform_recent(
    state: &AppState,
    chat: &str,
    account: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<StoredMessage>, AppError> {
    let chat = ChatFilter::parse(chat)?;
    let account = parse_account(account)?;
    state
        .history
        .recent(chat, account, limit.unwrap_or(DEFAULT_LIMIT), Utc::now())
        .await
}
