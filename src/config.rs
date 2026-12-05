use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Full application config, loaded from a single TOML file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: ServerCfg,
    pub twitch: TwitchCfg,
    #[serde(default)]
    pub queue: QueueCfg,
    pub tts: TtsCfg,
    #[serde(default)]
    pub audio: AudioCfg,
    #[serde(default)]
    pub voice: VoiceCfg,
    /// Usernames (lowercase compared) whose redemptions are ignored.
    #[serde(default)]
    pub blacklist: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerCfg {
    pub host: String,
    pub port: u16,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self { host: "127.0.0.1".into(), port: 8100 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TwitchCfg {
    pub client_id: String,
    /// Only redemptions of the custom reward with this exact title are spoken.
    /// None = every custom redemption is spoken.
    pub redemption_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueCfg {
    pub max_size: usize,
    pub timeout_secs: u64,
}

impl Default for QueueCfg {
    fn default() -> Self {
        Self { max_size: 10, timeout_secs: 5 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TtsCfg {
    /// Base URL of the zonos3-server (ggml) instance.
    pub url: String,
    /// Text-normalization language code, see /v2/capabilities text_norm_languages.
    pub language: String,
}

impl Default for TtsCfg {
    fn default() -> Self {
        Self { url: "http://127.0.0.1:1919".into(), language: "it_it".into() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioCfg {
    /// Pulse/PipeWire sink name (e.g. a virtual sink for OBS). None = default sink.
    pub sink_name: Option<String>,
    pub sample_rate: u32,
}

impl Default for AudioCfg {
    fn default() -> Self {
        Self { sink_name: None, sample_rate: 44_100 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VoiceCfg {
    /// "random" (avoid immediate repeats) or "sequential".
    pub mode: String,
    /// Server speaker ids and/or reference-audio clip paths (registered at startup).
    pub voices: Vec<String>,
    /// Directory that relative clip paths resolve against.
    pub voices_dir: String,
}

impl Default for VoiceCfg {
    fn default() -> Self {
        Self {
            mode: "random".into(),
            voices: Vec::new(),
            voices_dir: "voices".into(),
        }
    }
}

impl Config {
    /// Load config from: explicit path, $PHONEMA_CONFIG, ./config.toml, XDG config dir.
    pub fn load(explicit: Option<&Path>) -> Result<Config> {
        let candidates: Vec<PathBuf> = match explicit {
            Some(p) => vec![p.to_path_buf()],
            None => {
                let mut v = Vec::new();
                if let Ok(env) = std::env::var("PHONEMA_CONFIG") {
                    v.push(PathBuf::from(env));
                }
                v.push(PathBuf::from("config.toml"));
                v.push(config_dir().join("config.toml"));
                v
            }
        };
        for path in &candidates {
            if path.is_file() {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let cfg: Config = toml::from_str(&text)
                    .with_context(|| format!("parsing {}", path.display()))?;
                return Ok(cfg);
            }
        }
        bail!(
            "no config.toml found (looked in: {})",
            candidates
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    pub fn blacklist_lower(&self) -> Vec<String> {
        self.blacklist.iter().map(|s| s.to_lowercase()).collect()
    }
}

fn xdg_home(var: &str, fallback: &str) -> PathBuf {
    match std::env::var(var) {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            Path::new(&home).join(fallback)
        }
    }
}

/// XDG config dir for this app: ~/.config/phonema-rust
pub fn config_dir() -> PathBuf {
    xdg_home("XDG_CONFIG_HOME", ".config").join("phonema-rust")
}

/// XDG state dir for this app: ~/.local/state/phonema-rust (tokens live here)
pub fn state_dir() -> PathBuf {
    xdg_home("XDG_STATE_HOME", ".local/state").join("phonema-rust")
}