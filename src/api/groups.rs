use axum::{
    Json,
    extract::{Query, State},
};
use serde::{Deserialize, Serialize};

use crate::{AppState, error::AppError, whatsapp::service::GroupSummary};

#[derive(Debug, Deserialize)]
pub struct ListGroupsQuery {
    pub q: Option<String>,
}

#[derive(Serialize)]
pub struct GroupsResponse {
    pub groups: Vec<GroupSummary>,
}

pub async fn list_groups(
    State(state): State<AppState>,
    Query(query): Query<ListGroupsQuery>,
) -> Result<Json<GroupsResponse>, AppError> {
    let groups = state.whatsapp.list_groups(query.q.as_deref()).await?;
    Ok(Json(GroupsResponse { groups }))
}

pub async fn list_personal_groups(
    State(state): State<AppState>,
    Query(query): Query<ListGroupsQuery>,
) -> Result<Json<GroupsResponse>, AppError> {
    let groups = crate::api::personal::perform_list_groups(&state, query.q.as_deref()).await?;
    Ok(Json(GroupsResponse { groups }))
}
