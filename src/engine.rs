//! Client for the zonos3-server (ZONOS3-Mini ggml runtime) HTTP API.
//!
//! Endpoints used: /v2/health, /v2/capabilities, /v2/speakers, /v2/generate.
//! Streamed audio is raw float32 LE PCM, 44.1 kHz, mono.

use std::pin::Pin;

use anyhow::{Context, Result};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};

const SESSION_HEADER: &str = "X-TTS-Session-ID";

pub struct Engine {
    http: Client,
    base: String,
    session: String,
}

#[derive(Debug, Deserialize)]
pub struct Speaker {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
}

pub type PcmStream = Pin<Box<dyn Stream<Item = Result<Bytes, EngineError>> + Send>>;

#[derive(Debug)]
pub struct EngineError(reqwest::Error);

impl From<reqwest::Error> for EngineError {
    fn from(e: reqwest::Error) -> Self {
        EngineError(e)
    }
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for EngineError {}

impl Engine {
    pub fn new(base: &str) -> Self {
        let http = Client::builder()
            // generation streams run long; no global timeout
            .build()
            .expect("reqwest client");
        Self {
            http,
            base: base.trim_end_matches('/').to_string(),
            session: uuid::Uuid::new_v4().to_string(),
        }
    }

    pub async fn health(&self) -> bool {
        matches!(
            self.http.get(format!("{}/v2/health", self.base)).send().await,
            Ok(r) if r.status().is_success()
        )
    }

    pub async fn capabilities(&self) -> Result<Value> {
        let v: Value = self
            .http
            .get(format!("{}/v2/capabilities", self.base))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(v)
    }

    pub async fn list_speakers(&self) -> Result<Vec<Speaker>> {
        #[derive(Deserialize)]
        struct Wrapper {
            speakers: Vec<Speaker>,
        }
        let w: Wrapper = self
            .http
            .get(format!("{}/v2/speakers", self.base))
            .header(SESSION_HEADER, &self.session)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(w.speakers)
    }

    /// Register a reference clip and return the cached speaker id.
    pub async fn register_clip(&self, label: &str, audio: &[u8], filename: &str) -> Result<String> {
        let body = json!({
            "label": label,
            "speaker_audio_base64": base64::engine::general_purpose::STANDARD.encode(audio),
            "speaker_audio_name": filename,
        });
        let resp = self
            .http
            .post(format!("{}/v2/speakers", self.base))
            .header(SESSION_HEADER, &self.session)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            anyhow::bail!("register clip '{label}' failed ({status}): {v}");
        }
        v.get("id")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| anyhow::anyhow!("register clip: no id in response: {v}"))
    }

    /// Start a streamed generation. Yields raw f32 LE PCM bytes (arbitrary chunking).
    pub async fn generate(&self, text: &str, speaker_id: &str, language: &str) -> Result<PcmStream> {
        let body = json!({
            "text": text,
            "language": language,
            "speaker_embedding_id": speaker_id,
            "stream": true,
        });
        let resp = self
            .http
            .post(format!("{}/v2/generate", self.base))
            .json(&body)
            .send()
            .await
            .context("generate request failed")?;
        let status = resp.status();
        if !status.is_success() {
            let text_err = resp.text().await.unwrap_or_default();
            anyhow::bail!("generate failed ({status}): {text_err}");
        }
        Ok(Box::pin(resp.bytes_stream().map(|r| r.map_err(EngineError::from))))
    }
}