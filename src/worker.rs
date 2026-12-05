//! TTS worker: single consumer, one inference at a time, streaming PCM to the
//! audio thread with back-pressure (bounded channel).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use tokio::sync::{mpsc, Mutex};
use tracing::{error, info, warn};

use crate::engine::Engine;
use crate::voice::Rotator;

/// Enqueue a request with a bounded wait (back-pressure to producers).
/// Returns false when the deadline passes or the worker is gone.
pub async fn submit(
    tx: &mpsc::Sender<Request>,
    depth: &std::sync::atomic::AtomicUsize,
    timeout: Duration,
    req: Request,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tx.try_send(req.clone()) {
            Ok(()) => {
                depth.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return true;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    pub text: String,
    /// Speaker id override; None = next from the rotator.
    pub voice: Option<String>,
}

pub struct Worker {
    engine: Arc<Engine>,
    rx: mpsc::Receiver<Request>,
    audio_tx: mpsc::Sender<Vec<f32>>,
    rotator: Mutex<Rotator>,
    language: String,
    depth: Arc<std::sync::atomic::AtomicUsize>,
}

impl Worker {
    pub fn new(
        engine: Arc<Engine>,
        rx: mpsc::Receiver<Request>,
        audio_tx: mpsc::Sender<Vec<f32>>,
        rotator: Rotator,
        language: String,
        depth: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self { engine, rx, audio_tx, rotator: Mutex::new(rotator), language, depth }
    }

    pub async fn run(mut self) {
        while let Some(req) = self.rx.recv().await {
            self.depth.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            if req.text.trim().is_empty() {
                continue;
            }
            let voice = match &req.voice {
                Some(v) => v.clone(),
                None => match self.rotator.lock().await.next() {
                    Some(e) => {
                        info!("voice: {}", e.name);
                        e.id.clone()
                    }
                    None => {
                        warn!("no voices available, request dropped");
                        continue;
                    }
                },
            };
            info!("generating ({} chars)", req.text.chars().count());
            if let Err(e) = self.speak(&req.text, &voice).await {
                error!("generation failed: {e:#}");
            }
        }
        info!("tts worker stopped");
    }

    /// Stream one utterance: HTTP chunked f32 LE PCM -> bounded audio channel.
    async fn speak(&self, text: &str, voice: &str) -> Result<()> {
        let mut stream = self.engine.generate(text, voice, &self.language).await?;
        let mut buf: Vec<u8> = Vec::with_capacity(16 * 1024);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buf.extend_from_slice(&chunk);
            let usable = buf.len() - buf.len() % 4;
            if usable > 0 {
                let tail = buf[usable..].to_vec();
                buf.clear();
                let mut samples = Vec::with_capacity(usable / 4);
                for w in buf.as_chunks::<4>().0 {
                    samples.push(f32::from_le_bytes(*w));
                }
                buf.extend_from_slice(&tail);
                if self.audio_tx.send(samples).await.is_err() {
                    warn!("audio thread gone, aborting generation");
                    break;
                }
            }
        }
        Ok(())
    }
}