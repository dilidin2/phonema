//! phonema-rust: real-time TTS for Twitch channel point redemptions.
//! Engine: ZONOS3-Mini via the zonos3-server (ggml) HTTP API.

mod api;
mod audio;
mod bootstrap;
mod config;
mod engine;
mod twitch;
mod voice;
mod worker;

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::engine::Engine;
use crate::twitch::Service;
use crate::worker::Worker;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let explicit = std::env::args().nth(1).map(std::path::PathBuf::from);
    let cfg = config::Config::load(explicit.as_deref())?;

    // TTS engine: manage the local server ourselves, or require an external one.
    let managed: Option<tokio::process::Child> = if bootstrap::is_local(&cfg.tts.url) {
        match bootstrap::ensure(&cfg.tts.url).await {
            Ok(child) => child,
            Err(e) => {
                error!("engine bootstrap failed: {e:#}");
                return Err(e);
            }
        }
    } else {
        let engine_probe = Engine::new(&cfg.tts.url);
        let mut attempts = 0;
        while !engine_probe.health().await {
            attempts += 1;
            if attempts >= 6 {
                anyhow::bail!("external zonos3-server not reachable at {}", cfg.tts.url);
            }
            warn!("zonos3-server not reachable yet, retrying in 5 s");
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        None
    };
    let engine = Arc::new(Engine::new(&cfg.tts.url));
    match engine.capabilities().await {
        Ok(caps) => {
            let langs = caps["text_norm_languages"]
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0);
            info!("zonos3-server up, {} text-norm languages", langs);
            if !cfg.tts.language.is_empty() {
                let ok = caps["text_norm_languages"]
                    .as_array()
                    .map(|a| a.iter().any(|l| l.as_str() == Some(cfg.tts.language.as_str())))
                    .unwrap_or(false);
                if !ok {
                    warn!("language '{}' not in text_norm_languages, check tts.language", cfg.tts.language);
                }
            }
        }
        Err(e) => warn!("cannot read capabilities: {e}"),
    }

    // Voices: register clips / match default speakers.
    let rotator = match voice::resolve(&engine, &cfg.voice).await {
        Ok(r) => {
            info!("voices ready: {} entr(ies), mode '{}'", r.len(), cfg.voice.mode);
            r
        }
        Err(e) => {
            error!("voice setup failed: {e:#}");
            return Err(e);
        }
    };

    // Queue: bounded channel, one worker, one inference at a time.
    let (req_tx, req_rx) = mpsc::channel::<worker::Request>(cfg.queue.max_size);
    let depth = Arc::new(AtomicUsize::new(0));

    // Audio output thread (Pulse/PipeWire).
    let (audio_tx, audio_rx) = mpsc::channel::<Vec<f32>>(64);
    audio::spawn(audio_rx, cfg.audio.sink_name.clone(), cfg.audio.sample_rate);

    let worker = Worker::new(
        engine.clone(),
        req_rx,
        audio_tx,
        rotator,
        cfg.tts.language.clone(),
        depth.clone(),
    );
    tokio::spawn(worker.run());

    // Twitch.
    let twitch = Service::new(
        cfg.twitch.client_id.clone(),
        cfg.twitch.redemption_name.clone(),
        cfg.blacklist_lower(),
        req_tx.clone(),
        depth.clone(),
        Duration::from_secs(cfg.queue.timeout_secs),
    );
    if twitch.status().await.3 {
        info!("saved token found, connecting to Twitch");
        if let Err(e) = twitch.connect().await {
            warn!("auto-connect failed: {e:#} (use POST /twitch/auth/start)");
        }
    } else {
        // No token: start the Device Code Flow ourselves. Polling, saving and
        // auto-connect happen in the background (Service::dcf_start).
        warn!("no token.json in state dir, starting Device Code Flow");
        match twitch.dcf_start().await {
            Ok(i) => {
                eprintln!(
                    "\n==========================================================\n\
                     TWITCH LOGIN REQUIRED\n\
                     -> {}\n\
                     code: {}  (expires in {} s)\n\
                     authorize in the browser; phonema continues automatically\n\
==========================================================\n",
                    i.verification_uri, i.user_code, i.expires_in
                );
                // Best effort: open the browser ourselves (link has the code pre-filled).
                match std::process::Command::new("xdg-open").arg(&i.verification_uri).spawn() {
                    Ok(_) => info!("browser opened for Twitch login"),
                    Err(e) => warn!("xdg-open failed ({e}), open the link manually"),
                }
            }
            Err(e) => {
                error!("device code flow failed: {e:#} (retry: POST /twitch/auth/start)");
            }
        }
    }

    let state = Arc::new(api::AppState {
        cfg,
        engine,
        tx: req_tx,
        depth,
        twitch,
    });

    let result = api::run(state).await;

    // Stop the managed zonos3-server (whole process group: it spawns workers).
    if let Some(mut child) = managed {
        bootstrap::kill_tree(&mut child).await;
    }
    result
}