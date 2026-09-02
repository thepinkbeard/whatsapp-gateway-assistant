use axum::{Json, extract::State, extract::rejection::JsonRejection};
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    error::AppError,
    observer::{Observer, mask_bearer_token},
};

#[derive(Debug, Deserialize)]
pub struct UpsertObserverRequest {
    pub group_id: String,
    pub url: String,
    pub bearer_token: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteObserverRequest {
    pub group_id: String,
}

#[derive(Serialize)]
pub struct ObserverView {
    pub group_id: String,
    pub url: String,
    pub bearer_token: String,
}

#[derive(Serialize)]
pub struct ObserversResponse {
    pub observers: Vec<ObserverView>,
}

#[derive(Serialize)]
pub struct ObserverMutationResponse {
    pub success: bool,
    pub observer: ObserverView,
}

pub async fn list_observers(State(state): State<AppState>) -> Json<ObserversResponse> {
    let observers = state
        .whatsapp
        .list_observers()
        .await
        .into_iter()
        .map(ObserverView::from)
        .collect();
    Json(ObserversResponse { observers })
}

pub async fn upsert_observer(
    State(state): State<AppState>,
    request: Result<Json<UpsertObserverRequest>, JsonRejection>,
) -> Result<Json<ObserverMutationResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let observer = state
        .whatsapp
        .upsert_observer(request.group_id, request.url, request.bearer_token)
        .await?;
    Ok(Json(ObserverMutationResponse {
        success: true,
        observer: ObserverView::from(observer),
    }))
}

pub async fn delete_observer(
    State(state): State<AppState>,
    request: Result<Json<DeleteObserverRequest>, JsonRejection>,
) -> Result<Json<ObserverMutationResponse>, AppError> {
    let request = request
        .map_err(|_| AppError::InvalidRequest("Invalid JSON body"))?
        .0;
    let observer = state.whatsapp.delete_observer(&request.group_id).await?;
    Ok(Json(ObserverMutationResponse {
        success: true,
        observer: ObserverView::from(observer),
    }))
}

impl From<Observer> for ObserverView {
    fn from(observer: Observer) -> Self {
        Self {
            group_id: observer.group_id,
            url: observer.url,
            bearer_token: mask_bearer_token(&observer.bearer_token),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ObserverView;
    use crate::observer::Observer;

    #[test]
    fn masks_bearer_token_in_observer_view() {
        let view = ObserverView::from(Observer {
            group_id: "120363021033254949@g.us".to_owned(),
            url: "https://example.com/hooks/whatsapp".to_owned(),
            bearer_token: "secret-token".to_owned(),
        });
        assert_eq!(view.bearer_token, "********oken");
        assert_eq!(view.url, "https://example.com/hooks/whatsapp");
    }
}
