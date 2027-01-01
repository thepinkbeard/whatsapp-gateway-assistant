use axum::{Json, extract::State};
use serde::Serialize;

use crate::{AppState, takeover::HumanModeChat};

pub async fn list_human_mode_chats(state: &AppState) -> Vec<HumanModeChat> {
    state.takeover.store.list_human_mode().await
}

#[derive(Serialize)]
pub struct HumanTakeoverResponse {
    pub chats: Vec<HumanModeChat>,
}

pub async fn list_human_mode(State(state): State<AppState>) -> Json<HumanTakeoverResponse> {
    Json(HumanTakeoverResponse {
        chats: list_human_mode_chats(&state).await,
    })
}
