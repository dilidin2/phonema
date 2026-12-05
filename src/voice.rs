//! Voice resolution and rotation, ported from phonema's VoiceRotator.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::config::VoiceCfg;
use crate::engine::Engine;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Random,
    Sequential,
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// Speaker id known to the zonos3 server (default voice or cached clip).
    pub id: String,
    /// Display name for logs.
    pub name: String,
}

pub struct Rotator {
    entries: Vec<Entry>,
    mode: Mode,
    index: usize,
    last: Option<usize>,
}

impl Rotator {
    pub fn new(entries: Vec<Entry>, mode: Mode) -> Self {
        Self { entries, mode, index: 0, last: None }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Next voice. Random mode never repeats the previous voice back to back.
    pub fn next(&mut self) -> Option<&Entry> {
        let n = self.entries.len();
        if n == 0 {
            return None;
        }
        if n == 1 {
            return Some(&self.entries[0]);
        }
        let idx = match self.mode {
            Mode::Sequential => {
                let i = self.index;
                self.index = (self.index + 1) % n;
                i
            }
            Mode::Random => {
                // rejection sampling: never the same voice twice in a row
                let skip = self.last;
                let candidate = loop {
                    let c = rand_index(n);
                    if Some(c) != skip {
                        break c;
                    }
                };
                self.last = Some(candidate);
                candidate
            }
        };
        Some(&self.entries[idx])
    }
}

fn rand_index(n: usize) -> usize {
    // UUID v4 has 122 random bits; use two bytes, good enough for rotation.
    let u = uuid::Uuid::new_v4().as_u128();
    ((u & 0xFFFF) as usize) % n.max(1)
}

fn is_clip(entry: &str) -> bool {
    let lower = entry.to_lowercase();
    Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e, "wav" | "mp3" | "flac" | "ogg" | "m4a" | "aac"))
        .unwrap_or(false)
        || entry.contains('/')
}

/// Resolve configured voices: clip files are registered on the server, plain
/// names are matched against the server's default speakers.
pub async fn resolve(engine: &Engine, cfg: &VoiceCfg) -> Result<Rotator> {
    let mode = match cfg.mode.as_str() {
        "sequential" => Mode::Sequential,
        _ => Mode::Random,
    };
    let default_speakers = engine.list_speakers().await.unwrap_or_else(|e| {
        warn!("could not list default speakers: {e}");
        Vec::new()
    });

    let mut entries = Vec::new();
    for raw in &cfg.voices {
        if is_clip(raw) {
            let path: PathBuf = {
                let p = Path::new(raw);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    Path::new(&cfg.voices_dir).join(p)
                }
            };
            let audio = std::fs::read(&path)
                .with_context(|| format!("reading voice clip {}", path.display()))?;
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(raw)
                .to_string();
            let id = engine.register_clip(&name, &audio, &path.to_string_lossy()).await?;
            info!("voice '{name}' registered as speaker {id}");
            entries.push(Entry { id, name });
        } else {
            match default_speakers.iter().find(|s| s.id == *raw) {
                Some(s) => {
                    let name = s.label.clone().unwrap_or_else(|| s.id.clone());
                    entries.push(Entry { id: s.id.clone(), name });
                }
                None => warn!("voice '{raw}' is not a known server speaker, skipped"),
            }
        }
    }

    if entries.is_empty() {
        // No explicit config: fall back to every default speaker the server serves.
        for s in &default_speakers {
            let name = s.label.clone().unwrap_or_else(|| s.id.clone());
            info!("using default server speaker '{name}'");
            entries.push(Entry { id: s.id.clone(), name });
        }
    }
    if entries.is_empty() {
        anyhow::bail!("no usable voices: configure [voice] voices or check the server default voices dir");
    }
    Ok(Rotator::new(entries, mode))
}