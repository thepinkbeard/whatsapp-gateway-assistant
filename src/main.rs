mod api;
mod assistant;
mod checkin;
mod config;
mod error;
mod history;
mod inbound_media;
mod mcp;
mod media;
mod observer;
mod takeover;
mod transcribe;
mod whatsapp;

use std::sync::Arc;

use axum::{
    Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Request, StatusCode, header::HeaderName},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use config::Config;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::{
    assistant::{AssistantGate, AssistantStore, store_path},
    checkin::{CheckinGate, CheckinStore, store_path as checkin_store_path},
    config::{InboundWebhook, McpSettings, MediaSettings, PersonalSettings},
    history::{MessageHistory, history_path},
    observer::webhook_http_client,
    takeover::{TakeoverGate, TakeoverStore, store_path as takeover_store_path},
    transcribe::Transcriber,
    whatsapp::{personal::PersonalSession, phone::PhoneResolver, service::WhatsAppService},
};

#[derive(Clone)]
pub struct AppState {
    api_key: Arc<str>,
    whatsapp: Arc<WhatsAppService>,
    http: reqwest::Client,
    personal: Option<Arc<PersonalSession>>,
    assistant: Option<Arc<AssistantStore>>,
    personal_settings: Option<PersonalSettings>,
    checkin: Option<CheckinGate>,
    inbound_webhook: Option<InboundWebhook>,
    media: MediaSettings,
    history: Arc<MessageHistory>,
    takeover: TakeoverGate,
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
    let http = webhook_http_client()?;
    let personal_settings = config.personal.clone();
    let history = Arc::new(MessageHistory::open(
        &history_path(&config.whatsapp_database_path),
        config.history_retention,
    )?);
    info!(
        hours = config.history_retention.as_secs() / 3600,
        "Message history retention configured"
    );
    let prune = tokio::spawn(history::run_prune_loop(Arc::clone(&history)));
    let mcp_settings = config.mcp.clone();
    let assistant = match &personal_settings {
        Some(settings) => Some(Arc::new(AssistantStore::load(store_path(
            &settings.database_path,
        ))?)),
        None => None,
    };
    let assistant_gate = assistant.as_ref().map(|store| AssistantGate {
        store: Arc::clone(store),
        webhook: personal_settings
            .as_ref()
            .and_then(|settings| settings.webhook.clone()),
        history: personal_settings
            .as_ref()
            .map(|settings| settings.history)
            .unwrap_or_default(),
    });
    let checkin_store = Arc::new(CheckinStore::load(checkin_store_path(
        &config.whatsapp_database_path,
    ))?);
    let checkin_gate = CheckinGate {
        store: checkin_store,
        webhook: config.checkin.webhook.clone(),
        ttl: config.checkin.ttl,
    };
    if checkin_gate.webhook.is_none() {
        info!("Check-in webhook is unset; send_checkin_message stays disabled");
    }
    let transcriber = Arc::new(Transcriber::new(config.transcribe.clone()));
    let phones = Arc::new(PhoneResolver::new(config.br_ninth_digit_keep_ddds.clone()));
    let takeover_store = Arc::new(TakeoverStore::load(takeover_store_path(
        &config.whatsapp_database_path,
    ))?);
    let takeover = TakeoverGate {
        store: takeover_store,
        settings: config.takeover.clone(),
    };
    if !transcriber.settings().enabled {
        info!("Inbound audio transcription is disabled");
    } else if !transcriber.settings().model_path.is_file() {
        warn!(
            model = %transcriber.settings().model_path.display(),
            "Whisper model not found; inbound audio will stay as [áudio]"
        );
    }
    let (whatsapp, whatsapp_handle) = WhatsAppService::start(
        &config.whatsapp_database_path,
        config.inbound_webhook.clone(),
        assistant_gate,
        Some(checkin_gate.clone()),
        Arc::clone(&history),
        Arc::clone(&transcriber),
        Arc::clone(&phones),
        takeover.clone(),
    )
    .await?;
    let personal = match personal_settings.clone() {
        Some(settings) => {
            let store = Arc::clone(
                assistant
                    .as_ref()
                    .expect("personal session has an assistant store"),
            );
            match PersonalSession::start(
                &settings.database_path,
                store,
                settings.history,
                settings.silence,
                Arc::clone(&history),
                Arc::clone(&transcriber),
                Arc::clone(&phones),
            )
            .await
            {
                Ok((session, handle)) => Some((Arc::new(session), handle)),
                Err(error) => {
                    whatsapp_handle.shutdown().await;
                    return Err(error.into());
                }
            }
        }
        None => None,
    };
    if personal_settings
        .as_ref()
        .is_some_and(|settings| settings.webhook.is_none())
    {
        info!("Personal WhatsApp session has no webhook; unanswered chats will not be sent");
    }
    let takeover_timeout = match config.inbound_webhook.clone() {
        Some(webhook) => {
            let gate = takeover.clone();
            let http = http.clone();
            Some(tokio::spawn(async move {
                takeover::run_timeout_loop(gate, http, webhook).await;
            }))
        }
        None => {
            info!(
                "Inbound webhook is unset; human takeover timeout will not forward held messages"
            );
            None
        }
    };
    let silence = match (
        assistant.clone(),
        personal_settings
            .as_ref()
            .and_then(|settings| settings.webhook.clone()),
        personal_settings.as_ref(),
    ) {
        (Some(store), Some(webhook), Some(settings)) => {
            let http = http.clone();
            let history = settings.history;
            let silence_minutes = settings.silence_minutes;
            Some(tokio::spawn(async move {
                assistant::run_silence_loop(store, http, webhook, history, silence_minutes).await;
            }))
        }
        _ => None,
    };
    let (personal_session, personal_handle) = match personal {
        Some((session, handle)) => (Some(session), Some(handle)),
        None => (None, None),
    };
    let state = AppState {
        api_key: Arc::from(config.api_key),
        whatsapp: Arc::new(whatsapp),
        http,
        personal: personal_session,
        assistant,
        personal_settings: personal_settings.clone(),
        checkin: Some(checkin_gate),
        inbound_webhook: config.inbound_webhook.clone(),
        media: config.media.clone(),
        history,
        takeover,
    };
    let protected = protected_router(personal_settings.is_some(), state.api_key.clone());
    let mut app = Router::new()
        .route("/health", get(api::health::health))
        .merge(protected)
        .with_state(state.clone());
    app = mount_mcp(app, state, mcp_settings);
    let listener = TcpListener::bind(address).await?;
    info!(host = %address.0, port = address.1, "HTTP API started");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    info!("HTTP server stopped; shutting down WhatsApp client");
    if let Some(task) = silence {
        task.abort();
    }
    if let Some(task) = takeover_timeout {
        task.abort();
    }
    prune.abort();
    whatsapp_handle.shutdown().await;
    if let Some(handle) = personal_handle {
        info!("Shutting down personal WhatsApp client");
        handle.shutdown().await;
    }
    info!("WhatsApp client stopped");
    Ok(())
}

fn protected_router(personal_enabled: bool, api_key: Arc<str>) -> Router<AppState> {
    let router = Router::new()
        .route("/message", post(api::messages::send_message))
        .route(
            "/message/buttons",
            post(api::messages::send_buttons_message),
        )
        .route("/message/code", post(api::messages::send_code_message))
        .route("/message/video", post(api::messages::send_video_message))
        .route("/message/image", post(api::messages::send_image_message))
        .route(
            "/message/document",
            post(api::messages::send_document_message)
                .layer(DefaultBodyLimit::max(media::DOCUMENT_MAX_BODY_BYTES)),
        )
        .route(
            "/message/contact",
            post(api::messages::send_contact_message),
        )
        .route("/message/{id}/status", get(api::messages::message_status))
        .route("/message/{id}/media", get(api::messages::message_media))
        .route("/contacts", post(api::messages::save_contact))
        .route("/whatsapp/status", get(api::whatsapp::status))
        .route("/whatsapp/qr", get(api::whatsapp::qr_code))
        .route("/groups", get(api::groups::list_groups))
        .route("/messages/recent", get(api::history::recent_messages))
        .route("/messages/chats", get(api::history::recent_chats))
        .route("/human-takeover", get(api::takeover::list_human_mode))
        .route(
            "/group-observers",
            put(api::observers::upsert_observer)
                .get(api::observers::list_observers)
                .delete(api::observers::delete_observer),
        );
    let router = if personal_enabled {
        router
            .route(
                "/whatsapp/personal/status",
                get(api::whatsapp::personal_status),
            )
            .route("/whatsapp/personal/qr", get(api::whatsapp::personal_qr))
            .route(
                "/whatsapp/personal/groups",
                get(api::groups::list_personal_groups),
            )
            .route("/assistant/message", post(api::assistant::send_message))
            .route("/assistant/escalate", post(api::assistant::escalate))
            .route("/assistant/close", post(api::assistant::close))
    } else {
        router
    };
    router.route_layer(middleware::from_fn_with_state(api_key, require_api_key))
}

fn mount_mcp(app: Router, state: AppState, mcp: Option<McpSettings>) -> Router {
    let Some(mcp) = mcp else {
        info!("MCP_TOKEN is unset; MCP tools are disabled");
        return app;
    };
    let token: Arc<str> = Arc::from(mcp.token);
    let mcp_router = Router::new()
        .nest_service("/mcp", mcp::mcp_service(state, mcp.allowed_hosts))
        .layer(middleware::from_fn_with_state(token, require_bearer));
    app.merge(mcp_router)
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
    State(token): State<Arc<str>>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let authorized = request
        .headers()
        .get(HeaderName::from_static("authorization"))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|presented| presented.as_bytes() == token.as_bytes());
    if authorized {
        return next.run(request).await;
    }
    warn!("Unauthorized MCP request rejected");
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
    async fn document_route_accepts_a_json_body_larger_than_two_megabytes() {
        async fn accept(
            axum::Json(_request): axum::Json<crate::api::messages::DocumentMessageRequest>,
        ) -> StatusCode {
            StatusCode::NO_CONTENT
        }

        let default_app = Router::new().route("/message/document", axum::routing::post(accept));
        let raised_app = Router::new().route(
            "/message/document",
            axum::routing::post(accept).layer(axum::extract::DefaultBodyLimit::max(
                crate::media::DOCUMENT_MAX_BODY_BYTES,
            )),
        );
        let payload = "A".repeat(3 * 1024 * 1024);
        let body = serde_json::json!({
            "to": "5551999999999",
            "data_base64": payload
        })
        .to_string();
        assert!(body.len() > 2 * 1024 * 1024);
        assert!(body.len() < crate::media::DOCUMENT_MAX_BODY_BYTES);

        let rejected = default_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/message/document")
                    .header("content-type", "application/json")
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let accepted = raised_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/message/document")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::NO_CONTENT);
        assert_ne!(accepted.status(), StatusCode::PAYLOAD_TOO_LARGE);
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
