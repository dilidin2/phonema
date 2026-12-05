//! Audio playback through the PulseAudio/PipeWire simple API.
//!
//! Same rationale as phonema's pasimple output: talk to the audio server, not
//! raw ALSA hardware, so the stream shows up in pavucontrol and can be routed
//! to a named sink (e.g. a virtual sink feeding OBS) with fallback to default.

use libpulse_binding as pulse;
use libpulse_binding::error::PAErr;
use libpulse_simple_binding::Simple as PaSimple;
use tracing::{error, info, warn};

fn open(sink: Option<&str>, rate: u32) -> Result<PaSimple, PAErr> {
    let spec = pulse::sample::Spec {
        format: pulse::sample::Format::F32le,
        channels: 1,
        rate,
    };
    PaSimple::new(
        None,
        "phonema-rust",
        pulse::stream::Direction::Playback,
        sink,
        "phonema TTS",
        &spec,
        None,
        None,
    )
}

/// Spawn the dedicated audio thread. Consumes float32 mono chunks from the
/// channel; `pa_simple_write` blocking provides natural back-pressure.
pub fn spawn(mut rx: tokio::sync::mpsc::Receiver<Vec<f32>>, sink: Option<String>, rate: u32) {
    std::thread::Builder::new()
        .name("audio-out".into())
        .spawn(move || {
            let label = sink.as_deref().unwrap_or("default sink");
            let mut stream = open(sink.as_deref(), rate);
            match &stream {
                Ok(_) => info!("audio stream open on '{label}' ({rate} Hz, mono f32)"),
                Err(e) => error!("cannot open audio stream on '{label}': {e:?}"),
            }

            while let Some(chunk) = rx.blocking_recv() {
                let bytes: Vec<u8> = chunk.iter().flat_map(|f| f.to_le_bytes()).collect();
                if bytes.is_empty() {
                    continue;
                }
                let mut try_reopen = false;
                if let Ok(s) = &mut stream {
                    if let Err(e) = s.write(&bytes) {
                        warn!("audio write failed ({e:?}, {} bytes), reopening stream", bytes.len());
                        try_reopen = true;
                    }
                } else {
                    try_reopen = true;
                }
                if try_reopen {
                    stream = open(sink.as_deref(), rate);
                    if stream.is_err() {
                        error!("audio reopen failed, dropping chunk");
                    }
                }
            }

            if let Ok(s) = &stream {
                let _ = s.drain();
            }
            info!("audio thread stopped");
        })
        .expect("spawn audio thread");
}