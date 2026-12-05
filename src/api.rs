//! HTTP API (axum), route parity with the Python original.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::config::Config;
use crate::engine::Engine;
use crate::twitch::Service;
use crate::worker::{submit, Request};

pub struct AppState {
    pub cfg: Config,
    pub engine: Arc<Engine>,
    pub tx: tokio::sync::mpsc::Sender<Request>,
    pub depth: Arc<AtomicUsize>,
    pub twitch: Service,
}

pub async fn run(state: Arc<AppState>) -> anyhow::Result<()> {
    let app = Router::new()
        .route("/health", get(health))
        .route("/tts/speak", post(speak))
        .route("/tts/status", get(tts_status))
        .route("/twitch/connect", post(twitch_connect))
        .route("/twitch/disconnect", post(twitch_disconnect))
        .route("/twitch/reconnect", post(twitch_connect))
        .route("/twitch/status", get(twitch_status))
        .route("/twitch/auth/start", post(auth_start))
        .route("/twitch/auth/status", get(auth_status))
        .with_state(state.clone());

    let addr = format!("{}:{}", state.cfg.server.host, state.cfg.server.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!("HTTP API on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutdown signal received");
            drop(state);
        })
        .await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct SpeakBody {
    pub text: String,
    #[serde(default)]
    pub voice_id: Option<String>,
}

#[derive(Serialize)]
struct OkMsg {
    success: bool,
    message: String,
}

async fn health(State(s): State<Arc<AppState>>) -> impl IntoResponse {
    let engine_ok = s.engine.health().await;
    Json(serde_json::json!({
        "status": if engine_ok { "ok" } else { "degraded" },
        "engine": if engine_ok { "zonos3" } else { "zonos3-unreachable" },
        "queue_size": s.depth.load(Ordering::Relaxed),
    }))
}

async fn speak(State(s): State<Arc<AppState>>, Json(body): Json<SpeakBody>) -> impl IntoResponse {
    let len = body.text.trim().chars().count();
    if len == 0 || len > 500 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(OkMsg { success: false, message: "text must be 1..=500 chars".into() }),
        );
    }
    let req = Request { text: body.text, voice: body.voice_id };
    let ok = submit(&s.tx, &s.depth, Duration::from_secs(s.cfg.queue.timeout_secs), req).await;
    if ok {
        (StatusCode::OK, Json(OkMsg { success: true, message: "queued".into() }))
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(OkMsg { success: false, message: "queue full".into() }))
    }
}

async fn tts_status(State(s): State<Arc<AppState>>) -> impl IntoResponse {
    Json(serde_json::json!({
        "queue_size": s.depth.load(Ordering::Relaxed),
        "max_size": s.cfg.queue.max_size,
    }))
}

async fn twitch_connect(State(s): State<Arc<AppState>>) -> impl IntoResponse {
    match s.twitch.connect().await {
        Ok(()) => {
            let (_, bid, _, _) = s.twitch.status().await;
            (StatusCode::OK, Json(serde_json::json!({ "status": "connected", "broadcaster_id": bid })))
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "status": "error", "message": format!("{e:#}") })),
        ),
    }
}

async fn twitch_disconnect(State(s): State<Arc<AppState>>) -> impl IntoResponse {
    s.twitch.disconnect().await;
    (StatusCode::OK, Json(serde_json::json!({ "status": "disconnected" })))
}

async fn twitch_status(State(s): State<Arc<AppState>>) -> impl IntoResponse {
    let (connected, broadcaster_id, auth_status, tokens_exist) = s.twitch.status().await;
    Json(serde_json::json!({
        "connected": connected,
        "broadcaster_id": broadcaster_id,
        "auth_status": auth_status,
        "tokens_exist": tokens_exist,
    }))
}

async fn auth_start(State(s): State<Arc<AppState>>) -> impl IntoResponse {
    match s.twitch.dcf_start().await {
        Ok(info) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "pending",
                "verification_uri": info.verification_uri,
                "user_code": info.user_code,
                "expires_in": info.expires_in,
            })),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "status": "error", "message": format!("{e:#}") })),
        ),
    }
}

async fn auth_status(State(s): State<Arc<AppState>>) -> impl IntoResponse {
    let (_, _, auth_status, tokens_exist) = s.twitch.status().await;
    Json(serde_json::json!({ "auth_status": auth_status, "tokens_exist": tokens_exist }))
}