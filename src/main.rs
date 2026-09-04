mod api;
mod config;
mod error;
mod mcp;
mod observer;
mod store;
mod whatsapp;

use std::sync::Arc;

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, Request, StatusCode, header::AUTHORIZATION, header::HeaderName},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use config::Config;
use mcp::WhatsAppMcp;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::whatsapp::service::WhatsAppService;

#[derive(Clone)]
pub struct AppState {
    api_key: Arc<str>,
    whatsapp: Arc<WhatsAppService>,
}

#[derive(Clone)]
struct McpAuthToken(Arc<str>);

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
    let (whatsapp, whatsapp_handle) =
        WhatsAppService::start(&config.whatsapp_database_path).await?;
    let state = AppState {
        api_key: Arc::from(config.api_key),
        whatsapp: Arc::new(whatsapp),
    };
    let protected = Router::new()
        .route("/message", post(api::messages::send_message))
        .route("/message/code", post(api::messages::send_code_message))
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
    let mut app = Router::new()
        .route("/health", get(api::health::health))
        .merge(protected)
        .with_state(state.clone());

    let cancellation = CancellationToken::new();
    if let Some(mcp_token) = config.mcp_auth_token.clone() {
        let mcp_whatsapp = Arc::clone(&state.whatsapp);
        let mcp_service = StreamableHttpService::new(
            move || Ok(WhatsAppMcp::new(Arc::clone(&mcp_whatsapp))),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default()
                .with_cancellation_token(cancellation.child_token())
                .with_allowed_hosts(config.mcp_allowed_hosts.clone()),
        );
        let mcp_router =
            Router::new()
                .nest_service("/mcp", mcp_service)
                .layer(middleware::from_fn_with_state(
                    McpAuthToken(Arc::from(mcp_token)),
                    require_bearer,
                ));
        app = mcp_router.merge(app);
        info!(
            allowed_hosts = ?config.mcp_allowed_hosts,
            "MCP HTTP ready at /mcp"
        );
    } else {
        info!("MCP disabled because MCP_AUTH_TOKEN is empty");
    }

    let listener = TcpListener::bind(address).await?;
    info!(host = %address.0, port = address.1, "HTTP API started");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            cancellation.cancel();
        })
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

async fn require_bearer(
    State(expected): State<McpAuthToken>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let header = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let expected = format!("Bearer {}", expected.0);
    if header != expected {
        warn!("Unauthorized MCP request rejected");
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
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
        http::{Request, StatusCode, header::AUTHORIZATION},
        middleware,
        routing::get,
    };
    use tower::ServiceExt;

    use super::{McpAuthToken, require_api_key, require_bearer};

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
    async fn bearer_middleware_rejects_missing_or_invalid_tokens() {
        let app = Router::new()
            .route("/mcp", get(|| async { StatusCode::NO_CONTENT }))
            .layer(middleware::from_fn_with_state(
                McpAuthToken(Arc::from("mcp-secret")),
                require_bearer,
            ));

        let unauthorized = app
            .clone()
            .oneshot(Request::builder().uri("/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let wrong_scheme = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/mcp")
                    .header("x-api-key", "mcp-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_scheme.status(), StatusCode::UNAUTHORIZED);

        let authorized = app
            .oneshot(
                Request::builder()
                    .uri("/mcp")
                    .header(AUTHORIZATION, "Bearer mcp-secret")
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
