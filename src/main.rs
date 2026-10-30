mod api;
mod config;
mod error;
mod observer;
mod whatsapp;

use std::sync::Arc;

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, Request, StatusCode, header::HeaderName},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use config::Config;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::whatsapp::service::WhatsAppService;

#[derive(Clone)]
pub struct AppState {
    api_key: Arc<str>,
    whatsapp: Arc<WhatsAppService>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env()?;
    let address = (config.host, config.port);
    let (whatsapp, whatsapp_handle) = WhatsAppService::start(
        &config.whatsapp_database_path,
        config.inbound_webhook.clone(),
    )
    .await?;
    let state = AppState {
        api_key: Arc::from(config.api_key),
        whatsapp: Arc::new(whatsapp),
    };
    let protected = Router::new()
        .route("/message", post(api::messages::send_message))
        .route(
            "/message/buttons",
            post(api::messages::send_buttons_message),
        )
        .route("/message/code", post(api::messages::send_code_message))
        .route("/contacts", post(api::messages::save_contact))
        .route("/whatsapp/status", get(api::whatsapp::status))
        .route("/whatsapp/qr", get(api::whatsapp::qr_code))
        .route("/groups", get(api::groups::list_groups))
        .route(
            "/group-observers",
            put(api::observers::upsert_observer)
                .get(api::observers::list_observers)
                .delete(api::observers::delete_observer),
        )
        .route_layer(middleware::from_fn_with_state(
            state.api_key.clone(),
            require_api_key,
        ));
    let app = Router::new()
        .route("/health", get(api::health::health))
        .merge(protected)
        .with_state(state);
    let listener = TcpListener::bind(address).await?;
    info!(host = %address.0, port = address.1, "HTTP API started");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    info!("HTTP server stopped; shutting down WhatsApp client");
    whatsapp_handle.shutdown().await;
    info!("WhatsApp client stopped");
    Ok(())
}

async fn require_api_key(
    State(api_key): State<Arc<str>>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if has_valid_api_key(request.headers(), &api_key) {
        return next.run(request).await;
    }
    warn!("Unauthorized API request rejected");
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({ "error": "UNAUTHORIZED" })),
    )
        .into_response()
}

fn has_valid_api_key(headers: &HeaderMap, api_key: &str) -> bool {
    headers
        .get(HeaderName::from_static("x-api-key"))
        .is_some_and(|value| value.as_bytes() == api_key.as_bytes())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            warn!(error = %error, "Unable to listen for Ctrl+C");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => warn!(error = %error, "Unable to listen for SIGTERM"),
        }
    };

    #[cfg(unix)]
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    #[cfg(not(unix))]
    ctrl_c.await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
        middleware,
        routing::get,
    };
    use tower::ServiceExt;

    use super::require_api_key;

    #[tokio::test]
    async fn api_key_middleware_rejects_missing_or_invalid_keys() {
        let app = Router::new()
            .route("/protected", get(|| async { StatusCode::NO_CONTENT }))
            .route_layer(middleware::from_fn_with_state(
                Arc::<str>::from("correct-key"),
                require_api_key,
            ));

        let unauthorized = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        let unauthorized_body = axum::body::to_bytes(unauthorized.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(unauthorized_body.as_ref(), br#"{"error":"UNAUTHORIZED"}"#);

        let authorized = app
            .oneshot(
                Request::builder()
                    .uri("/protected")
                    .header("x-api-key", "correct-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authorized.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn health_endpoint_is_public_and_returns_ok() {
        let app = Router::new().route("/health", get(crate::api::health::health));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), br#"{"status":"ok"}"#);
    }
}
