//! First-run bootstrap of the managed zonos3-server.
//!
//! Everything lives under the XDG data dir:
//!
//! ```text
//! ~/.local/share/phonema/zonos3/
//!   src/      ZONOS3 checkout + cmake build tree (zonos3-server binary)
//!   models/   GGUF weights (backbone, decoder, speaker encoder)
//! ```
//!
//! On first run phonema clones and builds the server, downloads the weights
//! (~1.16 GB), then launches `zonos3-server` as a managed child process.
//! On later runs it only spawns the process if nothing is listening.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tracing::info;

const REPO_URL: &str = "https://github.com/Zyphra/ZONOS3.git";
const HF_BASE: &str = "https://huggingface.co/Zyphra/ZONOS3-Mini/resolve/main/gguf";

/// (filename, minimum accepted size in bytes)
const MODELS: &[(&str, u64)] = &[
    ("backbone-ptq.gguf", 600_000_000),
    ("zac-keep2.gguf", 400_000_000),
    ("spk-encoder.gguf", 40_000_000),
];

/// Bundled Italian reference voices served as default speakers.
const VOICES: &[&str] = &[
    "Ginevra_it_F_1.mp3",
    "Ginevra_it_F_1.codes.npy",
    "Ginevra_it_F_1.embedding.npy",
    "Lorenzo_it_M_1.mp3",
    "Lorenzo_it_M_1.codes.npy",
    "Lorenzo_it_M_1.embedding.npy",
];

/// Root of the managed install: ~/.local/share/phonema/zonos3
pub fn root() -> PathBuf {
    crate::config::data_dir().join("zonos3")
}

fn server_bin() -> PathBuf {
    root().join("src/servers/ggml/build/zonos3-server")
}

fn models_dir() -> PathBuf {
    root().join("models")
}

fn backbone() -> PathBuf {
    models_dir().join("backbone-ptq.gguf")
}

/// True for 127.0.0.1/localhost URLs, i.e. a server phonema can manage itself.
pub fn is_local(url: &str) -> bool {
    url.starts_with("http://127.0.0.1") || url.starts_with("http://localhost")
}

fn port_of(url: &str) -> u16 {
    url.rsplit(':').next().and_then(|p| p.trim_end_matches('/').parse().ok()).unwrap_or(1919)
}

/// Make sure a zonos3-server is reachable at `url`.
///
/// Returns the spawned child process when phonema started it itself
/// (kill the whole process group with `kill_tree` on shutdown), or None
/// when an already-running server answered.
pub async fn ensure(url: &str) -> Result<Option<tokio::process::Child>> {
    if engine_health(url).await {
        info!("zonos3-server already running at {url}");
        return Ok(None);
    }
    ensure_built()?;
    ensure_models().await?;
    let mut child = spawn_server(url)?;
    info!("waiting for zonos3-server at {url} (model load can take a while)");
    for _ in 0..90 {
        if engine_health(url).await {
            info!("zonos3-server ready");
            return Ok(Some(child));
        }
        if !child_ok(&mut child) {
            bail!("zonos3-server exited during startup, check logs above");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    bail!("zonos3-server did not become healthy within 180 s");
}

fn child_ok(child: &mut tokio::process::Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

/// Kill a managed zonos3-server and all its worker children (whole process group).
pub async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        // negative pid = whole process group (spawned with process_group(0))
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(format!("-{pid}"))
            .status();
    }
    let _ = child.wait().await;
    info!("zonos3-server stopped");
}

fn engine_health(url: &str) -> impl std::future::Future<Output = bool> + '_ {
    async {
        matches!(
            reqwest::Client::new()
                .get(format!("{}/v2/health", url.trim_end_matches('/')))
                .timeout(Duration::from_secs(2))
                .send()
                .await,
            Ok(r) if r.status().is_success()
        )
    }
}

fn spawn_server(url: &str) -> Result<tokio::process::Child> {
    let port = port_of(url);
    let mut cmd = tokio::process::Command::new(server_bin());
    cmd.arg(backbone())
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--tts-default-voices-dir")
        .arg(models_dir().join("voices"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Own process group: zonos3-server spawns worker children (posix_spawn),
        // so shutdown must kill the whole group, not just the parent.
        .process_group(0)
        .kill_on_drop(true);
    let child = cmd.spawn().context("spawning zonos3-server")?;
    info!("spawned zonos3-server (pid {}), logs discarded", child.id().unwrap_or(0));
    Ok(child)
}

// ── build ───────────────────────────────────────────────────────────────────

fn tool(name: &str) -> Result<()> {
    let ok = std::process::Command::new(name)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        Ok(())
    } else {
        bail!("missing build tool '{name}' (on openSUSE: sudo zypper install {name})");
    }
}

/// Clone + build the server if the binary is not there yet.
fn ensure_built() -> Result<()> {
    if server_bin().is_file() {
        return Ok(());
    }
    tool("git")?;
    tool("cmake")?;
    tool("cargo")?; // the text normalizer is built with cargo by CMake
    tool("g++")?;

    let src = root().join("src");
    if !src.join(".git").exists() {
        std::fs::create_dir_all(root()).context("creating data dir")?;
        info!("first run: cloning ZONOS3 into {}", src.display());
        run(
            "git",
            &[
                "clone", "--depth", "1", "--recurse-submodules", "--shallow-submodules", REPO_URL,
                src.to_str().context("non-utf8 path")?,
            ],
        )?;
    }

    info!("building zonos3-server (a few minutes on first build)");
    run_in("cmake", &["-S", "servers/ggml", "-B", "servers/ggml/build", "-DCMAKE_BUILD_TYPE=Release"], &src)?;
    run_in("cmake", &["--build", "servers/ggml/build", "-j"], &src)?;
    if !server_bin().is_file() {
        bail!("build finished but {} is missing", server_bin().display());
    }
    Ok(())
}

fn run(program: &str, args: &[&str]) -> Result<()> {
    run_in(program, args, &std::env::current_dir()?)
}

fn run_in(program: &str, args: &[&str], dir: &Path) -> Result<()> {
    let status = std::process::Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("running {program}"))?;
    if !status.success() {
        bail!("{program} {} failed", args.join(" "));
    }
    Ok(())
}

// ── models ──────────────────────────────────────────────────────────────────

async fn ensure_models() -> Result<()> {
    let dir = models_dir();
    std::fs::create_dir_all(&dir).context("creating models dir")?;
    let client = reqwest::Client::new();
    for (name, min_size) in MODELS {
        let path = dir.join(name);
        let ok = std::fs::metadata(&path).map(|m| m.len() >= *min_size).unwrap_or(false);
        if ok {
            continue;
        }
        info!("downloading {name} ...");
        download(&client, &format!("{HF_BASE}/{name}"), &path, *min_size).await?;
        info!("{name} done");
    }
    // bundled Italian voices (small files: existence check only)
    let vdir = dir.join("voices/Italian");
    std::fs::create_dir_all(&vdir).context("creating voices dir")?;
    for name in VOICES {
        if vdir.join(name).is_file() {
            continue;
        }
        info!("downloading voice {name} ...");
        download(&client, &format!("{HF_BASE}/voices/Italian/{name}"), &vdir.join(name), 0).await?;
    }
    Ok(())
}

async fn download(client: &reqwest::Client, url: &str, dest: &Path, min_size: u64) -> Result<()> {
    let resp = client.get(url).send().await.context("download request")?.error_for_status()?;
    let total = resp.content_length().unwrap_or(0);
    let tmp = dest.with_extension("part");
    let mut file = std::fs::File::create(&tmp).context("creating partial file")?;
    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut got: u64 = 0;
    let mut last_log = std::time::Instant::now();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("download stream")?;
        use std::io::Write;
        file.write_all(&chunk).context("writing download")?;
        got += chunk.len() as u64;
        if last_log.elapsed() >= Duration::from_secs(10) {
            last_log = std::time::Instant::now();
            let pct = if total > 0 { got * 100 / total } else { 0 };
            info!("  {} ({pct} %)", human_bytes(got));
        }
    }
    drop(file);
    if got < min_size {
        let _ = std::fs::remove_file(&tmp);
        bail!("downloaded {} is smaller than expected ({})", human_bytes(got), human_bytes(min_size));
    }
    std::fs::rename(&tmp, dest).context("renaming into place")?;
    Ok(())
}

fn human_bytes(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2} GB", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1} MB", n as f64 / 1e6)
    } else {
        format!("{n} B")
    }
}

