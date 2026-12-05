//! Twitch integration: Device Code Flow auth, token persistence, and the
//! EventSub websocket listener for channel point custom reward redemptions.
//!
//! Protocol notes (verified against twitchAPI v4 behavior):
//! - The EventSub websocket connection is anonymous; subscriptions are created
//!   over REST (POST /helix/eventsub/subscriptions) with the user access token.
//! - The client does not need to answer session_keepalive; it only must not
//!   stay silent beyond 2x the keepalive timeout.
//! - channel.channel_points_custom_reward_redemption.add v1 carries the reward
//!   object (title included) and supports a reward_id condition filter.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Mutex};
use tracing::{error, info, warn};

use crate::worker::{submit, Request};

const WS_URL: &str = "wss://eventsub.wss.twitch.tv/ws?keepalive_timeout_seconds=30";
const HELIX: &str = "https://api.twitch.tv/helix";
const SUB_TYPE: &str = "channel.channel_points_custom_reward_redemption.add";
const SUB_VERSION: &str = "1";

#[derive(Clone)]
pub struct Service {
    shared: Arc<Shared>,
    inner: Arc<Mutex<Inner>>,
}

struct Shared {
    http: reqwest::Client,
    client_id: String,
    tx: mpsc::Sender<Request>,
    depth: Arc<std::sync::atomic::AtomicUsize>,
    queue_timeout: Duration,
    blacklist: Vec<String>,
    redemption_name: Option<String>,
}

struct Inner {
    broadcaster: Option<String>,
    auth_status: String, // idle | pending | success | expired | denied
    running: bool,
    shutdown: Option<watch::Sender<bool>>,
}

impl Service {
    pub fn new(
        client_id: String,
        redemption_name: Option<String>,
        blacklist: Vec<String>,
        tx: mpsc::Sender<Request>,
        depth: Arc<std::sync::atomic::AtomicUsize>,
        queue_timeout: Duration,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                http: reqwest::Client::new(),
                client_id,
                tx,
                depth,
                queue_timeout,
                blacklist,
                redemption_name,
            }),
            inner: Arc::new(Mutex::new(Inner {
                broadcaster: None,
                auth_status: "idle".into(),
                running: false,
                shutdown: None,
            })),
        }
    }

    /// Valid access token from the shared twitch-auth store. On first run
    /// this bootstraps with a Device Code Flow (printed to the log), so a
    /// standalone phonema binary works with no hub and no CLI installed.
    async fn valid_token(&self) -> Result<String> {
        twitch_auth::ensure_login_async(twitch_auth::Account::Broadcaster).await
    }

    async fn helix_get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let token = self.valid_token().await?;
        let v: Value = self
            .shared
            .http
            .get(format!("{HELIX}{path}"))
            .header("Client-Id", &self.shared.client_id)
            .header("Authorization", format!("Bearer {token}"))
            .query(query)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(v)
    }

    /// Connect with stored tokens: resolve broadcaster, subscribe, listen.
    pub async fn connect(&self) -> Result<()> {
        self.valid_token().await?;
        let v = self.helix_get("/users", &[]).await?;
        let id = v["data"][0]["id"].as_str().context("no user id")?.to_string();
        let login = v["data"][0]["login"].as_str().context("no user login")?.to_string();
        info!("broadcaster: {login} ({id})");

        let reward_id = self.resolve_reward_id(&id).await?;

        let mut inner = self.inner.lock().await;
        if inner.running {
            return Ok(());
        }
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let svc = self.clone();
        tokio::spawn(eventsub_loop(svc, shutdown_rx, id.clone(), reward_id));
        inner.broadcaster = Some(id);
        inner.auth_status = "success".into();
        inner.running = true;
        inner.shutdown = Some(shutdown_tx);
        info!("Twitch EventSub listening for redemptions");
        Ok(())
    }

    /// Resolve redemption_name to a reward id for the subscription condition.
    async fn resolve_reward_id(&self, broadcaster_id: &str) -> Result<Option<String>> {
        let Some(name) = self.shared.redemption_name.clone() else {
            return Ok(None);
        };
        let v = self
            .helix_get(
                "/channel_points/custom_rewards",
                &[("broadcaster_id", broadcaster_id), ("first", "100")],
            )
            .await?;
        let found = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["title"].as_str() == Some(name.as_str()))
            .and_then(|r| r["id"].as_str().map(String::from));
        match &found {
            Some(id) => info!("reward '{name}' -> id {id}"),
            None => warn!("reward '{name}' not found on the channel, listening to ALL custom redemptions"),
        }
        Ok(found)
    }

    pub async fn disconnect(&self) {
        let inner = self.inner.lock().await;
        if let Some(tx) = inner.shutdown.as_ref() {
            let _ = tx.send(true);
        }
        info!("Twitch EventSub disconnect requested");
    }

    /// (running, broadcaster_id, auth_status, token_in_shared_store)
    pub async fn status(&self) -> (bool, Option<String>, String, bool) {
        let inner = self.inner.lock().await;
        (
            inner.running,
            inner.broadcaster.clone(),
            inner.auth_status.clone(),
            twitch_auth::store::load(twitch_auth::Account::Broadcaster).is_some(),
        )
    }

    /// Create the EventSub subscription over REST for the live session.
    async fn subscribe_rest(&self, session_id: &str, broadcaster_id: &str, reward_id: Option<&str>) -> Result<()> {
        let token = self.valid_token().await?;
        let mut condition = json!({ "broadcaster_user_id": broadcaster_id });
        if let Some(rid) = reward_id {
            condition["reward_id"] = json!(rid);
        }
        let body = json!({
            "type": SUB_TYPE,
            "version": SUB_VERSION,
            "condition": condition,
            "transport": { "method": "websocket", "session_id": session_id },
        });
        let resp = self
            .shared
            .http
            .post(format!("{HELIX}/eventsub/subscriptions"))
            .header("Client-Id", &self.shared.client_id)
            .header("Authorization", format!("Bearer {token}"))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        if status.as_u16() == 409 {
            info!("subscription already active (conflict), continuing");
            return Ok(());
        }
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            anyhow::bail!("subscribe failed ({status}): {v}");
        }
        Ok(())
    }

    async fn handle_redemption(&self, payload: &Value) {
        let user_name = payload["event"]["user_name"].as_str().unwrap_or("Someone");
        let user_input = payload["event"]["user_input"].as_str().unwrap_or("");
        let reward_title = payload["event"]["reward"]["title"].as_str();

        if user_input.is_empty() {
            return;
        }
        if self.shared.blacklist.iter().any(|b| b == &user_name.to_lowercase()) {
            info!("redemption ignored: {user_name} is blacklisted");
            return;
        }
        if let (Some(required), Some(title)) = (&self.shared.redemption_name, reward_title) {
            if required != title {
                return;
            }
        }
        let text = format!("{user_name} says: {user_input}");
        info!("redemption from {user_name}: '{text}'");
        let req = Request { text, voice: None };
        if !submit(&self.shared.tx, &self.shared.depth, self.shared.queue_timeout, req).await {
            warn!("queue full or closed, redemption dropped");
        }
    }
}

enum SessionEnd {
    Reconnect(String),
    Fresh,
    Stopped,
}

async fn eventsub_loop(svc: Service, mut shutdown: watch::Receiver<bool>, broadcaster_id: String, reward_id: Option<String>) {
    let mut url = WS_URL.to_string();
    loop {
        if *shutdown.borrow() {
            break;
        }
        let end = run_session(&svc, &url, &broadcaster_id, reward_id.as_deref(), &mut shutdown).await;
        match end {
            SessionEnd::Reconnect(u) => url = u,
            SessionEnd::Fresh => url = WS_URL.to_string(),
            SessionEnd::Stopped => break,
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    // mark not running so /twitch/status and connect() are truthful
    let mut inner = svc.inner.lock().await;
    inner.running = false;
    inner.shutdown = None;
    info!("eventsub loop stopped");
}

async fn run_session(
    svc: &Service,
    url: &str,
    broadcaster_id: &str,
    reward_id: Option<&str>,
    shutdown: &mut watch::Receiver<bool>,
) -> SessionEnd {
    use tokio_tungstenite::tungstenite::Message;

    let ws = match tokio_tungstenite::connect_async(url).await {
        Ok((ws, _)) => ws,
        Err(e) => {
            warn!("eventsub connect failed: {e}");
            return SessionEnd::Fresh;
        }
    };
    let (mut sink, mut stream) = ws.split();

    // First message must be session_welcome; control frames (ping/pong) may
    // arrive first, so skip them and answer pings. Then subscribe over REST.
    let session_id = loop {
        match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                if v["metadata"]["message_type"].as_str() != Some("session_welcome") {
                    warn!("eventsub first message was not session_welcome");
                    return SessionEnd::Fresh;
                }
                match v["payload"]["session"]["id"].as_str() {
                    Some(id) => break id.to_string(),
                    None => return SessionEnd::Fresh,
                }
            }
            Ok(Some(Ok(Message::Ping(p)))) => {
                if sink.send(Message::Pong(p)).await.is_err() {
                    return SessionEnd::Fresh;
                }
            }
            Ok(Some(Ok(Message::Pong(_)))) => {}
            _ => {
                warn!("eventsub: no session_welcome");
                return SessionEnd::Fresh;
            }
        }
    };

    if let Err(e) = svc.subscribe_rest(&session_id, broadcaster_id, reward_id).await {
        error!("{e:#}");
        return SessionEnd::Fresh;
    }
    info!("eventsub session ready");

    let mut seen: VecDeque<String> = VecDeque::new();

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = sink.close().await;
                    return SessionEnd::Stopped;
                }
            }
            msg = stream.next() => {
                let t = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    // answer pings, ignore pongs; anything else ends the session
                    Some(Ok(Message::Ping(p))) => {
                        if sink.send(Message::Pong(p)).await.is_err() {
                            return SessionEnd::Fresh;
                        }
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) => continue,
                    _ => return SessionEnd::Fresh, // closed or error
                };
                let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                match v["metadata"]["message_type"].as_str().unwrap_or("") {
                    "session_welcome" | "session_keepalive" => {}
                    "session_reconnect" => {
                        return match v["payload"]["session"]["reconnect_url"].as_str() {
                            Some(u) => SessionEnd::Reconnect(u.to_string()),
                            None => SessionEnd::Fresh,
                        };
                    }
                    "revocation" => {
                        let status = v["payload"]["subscription"]["status"].as_str().unwrap_or("?");
                        warn!("subscription revoked: {status}");
                        return SessionEnd::Fresh;
                    }
                    "notification" => {
                        // NB: Twitch sends notifications with only metadata + payload
                        // (no subscription field); the server-side condition already
                        // filters by reward id, and handle_redemption re-checks the title.
                        // dedup by message_id (resumed sessions can redeliver)
                        let msg_id = v["metadata"]["message_id"].as_str().unwrap_or("");
                        if !msg_id.is_empty() {
                            if seen.iter().any(|m| m == msg_id) {
                                continue;
                            }
                            seen.push_back(msg_id.to_string());
                            if seen.len() > 50 {
                                seen.pop_front();
                            }
                        }
                        svc.handle_redemption(&v["payload"]).await;
                    }
                    other => warn!("unknown eventsub message type: {other}"),
                }
            }
        }
    }
}

