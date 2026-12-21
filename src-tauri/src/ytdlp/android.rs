//! yt-dlp on Android: the copy bundled in the app (with its own Python and
//! QuickJS), run through Cadence's Kotlin plugin, and the official copy kept
//! beside it for songs the bundled one can't read (`official`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tauri::AppHandle;
use tauri_plugin_cadence_android::CadenceAndroidExt;
use tokio::sync::OnceCell;

use super::official::{self, Engine};
use super::{Resolved, Status};

pub struct YtDlp {
    app: AppHandle,
    /// yt-dlp's cache. It finds no home folder on Android and would cache
    /// nothing, fetching YouTube's player (3 MB) and working out its
    /// signature code again for every song.
    cache_dir: PathBuf,
    /// Holds `player_cache.py`, which lets yt-dlp keep YouTube's prepared
    /// player script; `None` if it couldn't be written.
    plugin_dir: Option<String>,
    /// `worker.py`, which the plugin keeps running so songs don't wait for
    /// Python to start; `None` if it couldn't be written (runs then start
    /// their own Python, as before).
    worker: Option<String>,
    /// The official yt-dlp, updated daily (`keep_official_current`).
    official: official::Store,
    /// Its own cache, so the two copies never share prepared files.
    official_cache: PathBuf,
    /// Which copy answered the last lookup that worked.
    last_used: Mutex<Option<String>>,
    /// The bundled copy's version, once it has answered.
    version: OnceCell<String>,
    /// Last time `challenge-solver` was cleared on a fork solving error.
    last_cache_wipe: Mutex<Option<Instant>>,
    cache_users: Arc<RwLock<()>>,
}

/// YouTube replaces its player every week or two; prepared copies of old
/// ones (4 MB each) are deleted after this long.
const PLAYER_CACHE_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Don't wipe and rebuild the prepared player on every single broken song.
const CACHE_WIPE_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// Writes Cadence's yt-dlp plugin where `--plugin-dirs` finds it.
fn install_plugin(bin_dir: &Path) -> Option<String> {
    let root = bin_dir.join("ytdlp-plugins");
    // yt-dlp looks for plugin packages inside the folder it's given.
    let dir = root.join("cadence").join("yt_dlp_plugins").join("extractor");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::write(dir.join("cadence_player_cache.py"), include_str!("player_cache.py")).ok()?;
    Some(root.to_string_lossy().into_owned())
}

/// Writes the worker script the plugin runs (see `YtdlpWorker.kt`).
fn install_worker(bin_dir: &Path) -> Option<String> {
    let path = bin_dir.join("ytdlp-worker.py");
    std::fs::create_dir_all(bin_dir).ok()?;
    std::fs::write(&path, include_str!("worker.py")).ok()?;
    Some(path.to_string_lossy().into_owned())
}

impl YtDlp {
    pub fn new(app: AppHandle, bin_dir: PathBuf) -> Self {
        Self {
            app,
            cache_dir: bin_dir.join("ytdlp-cache"),
            plugin_dir: install_plugin(&bin_dir),
            worker: install_worker(&bin_dir),
            official: official::Store::new(bin_dir.join("ytdlp-official")),
            official_cache: bin_dir.join("ytdlp-official-cache"),
            last_used: Mutex::new(None),
            version: OnceCell::new(),
            last_cache_wipe: Mutex::new(None),
            cache_users: Arc::default(),
        }
        .trim_player_cache()
    }

    /// Where yt-dlp keeps prepared players (and its solver's own scripts).
    fn player_cache(&self) -> PathBuf {
        self.cache_dir.join("challenge-solver")
    }

    /// Deletes prepared players nothing has written for a while.
    fn trim_player_cache(self) -> Self {
        let old = |e: &std::fs::DirEntry| {
            e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age > PLAYER_CACHE_AGE)
        };
        for dir in [self.player_cache(), self.official_cache.join("challenge-solver")] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten().filter(old) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        self
    }

    /// The plugin blocks until yt-dlp is done, so call it off the async runtime.
    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&AppHandle) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let app = self.app.clone();
        tauri::async_runtime::spawn_blocking(move || f(&app))
            .await
            .map_err(|e| e.to_string())?
    }

    pub async fn status(&self) -> Status {
        // The first ask also starts the persistent worker and imports YouTube
        // offline. Later ones (Settings) don't wake a worker that went idle:
        // the bundled copy's version can't change while the app runs.
        let version = self
            .version
            .get_or_try_init(|| async {
                let worker = self.worker.clone();
                let out = self
                    .call(move |app| app.cadence_android().ytdlp(&["--version".into()], worker.as_deref()))
                    .await?;
                if out.exit_code == 0 && !out.out.trim().is_empty() {
                    Ok(format!("{} (OctaBn)", out.out.trim()))
                } else {
                    Err(out.err)
                }
            })
            .await
            .ok()
            .cloned();
        Status {
            installed: version.is_some(),
            managed: true,
            version,
            path: None,
            js_runtime: Some("quickjs"),
            fallback: self.official.current().map(|(v, _)| format!("{v} (official)")),
            last_used: self.last_used.lock().unwrap().clone(),
        }
    }

    /// Looks for a new official yt-dlp once a day while the app runs on an
    /// unmetered connection, and installs it once it runs on this phone.
    /// Lookups go on meanwhile: a new copy gets a file of its own, so a run
    /// still reading the old one isn't disturbed.
    pub async fn keep_official_current(&self, http: &reqwest::Client) {
        let mut backoff_hours: u64 = 1;
        loop {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            let due_in = self.official.next_due_secs(now);
            if due_in > 0 {
                tokio::time::sleep(Duration::from_secs(due_in)).await;
                continue;
            }
            let unmetered = self.call(|app| app.cadence_android().network()).await.is_ok_and(|n| n.unmetered);
            if !unmetered {
                tokio::time::sleep(Duration::from_secs(60 * 60)).await;
                continue;
            }
            match self.update_official(http).await {
                Ok(()) => {
                    self.official.mark_checked(now);
                    backoff_hours = 1;
                    tokio::time::sleep(official::CHECK_EVERY).await;
                }
                Err(e) => {
                    eprintln!("official yt-dlp update failed: {e}");
                    tokio::time::sleep(Duration::from_secs(backoff_hours * 60 * 60)).await;
                    backoff_hours = (backoff_hours * 2).min(6);
                }
            }
        }
    }

    async fn update_official(&self, http: &reqwest::Client) -> Result<(), String> {
        let installed = self.official.current().map(|(v, _)| v);
        let Some(release) = official::latest(http, installed.as_deref()).await? else {
            return Ok(());
        };
        if !self.official.worth_trying(&release.version) {
            return Ok(());
        }
        let (sha256, bytes) = official::download(http, &release).await?;
        let check = |part: PathBuf| async move {
            let archive = part.to_string_lossy().into_owned();
            let out = self.call(move |app| app.cadence_android().ytdlp_once(&["--version".into()], &archive)).await?;
            if out.exit_code == 0 { Ok(out.out) } else { Err(out.err) }
        };
        match self.official.install(&release.version, &bytes, &sha256, check).await {
            Ok(()) => Ok(()),
            Err(e) if e.is_permanent() => {
                // Downloading it again would fail the same way; wait for the next release.
                eprintln!("official yt-dlp {} skipped: {e}", release.version);
                self.official.mark_failed(&release.version);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Runs the bundled copy, parses its audio stream, and retries once with
    /// the official copy if YouTube changed in a way the bundled copy can't
    /// handle yet. Each lookup starts with the bundled copy again.
    pub(super) async fn resolve_with_fallback(&self, args: &[&str]) -> Result<Resolved, String> {
        let official = self.official.current();
        let version = official.as_ref().map(|(v, _)| v.clone());
        let fork = async {
            let info = self.run_fork(args).await?;
            super::YtDlp::parse_stream(&info)
        };
        let retry = official.map(|(_, path)| {
            move || async move {
                let info = self.run_official(args, path).await?;
                let mut resolved = super::YtDlp::parse_stream(&info)?;
                resolved.from_official = true;
                Ok(resolved)
            }
        });
        let (found, engine) = official::with_fallback(fork, retry).await;
        if found.is_ok() {
            let used = match (engine, version) {
                (Engine::Official, Some(v)) => format!("official {v}"),
                _ => "bundled".to_string(),
            };
            *self.last_used.lock().unwrap() = Some(used);
        }
        found
    }

    /// Runs the official copy directly once (used when a freshly issued fork
    /// stream URL fails CDN playback with 403). Returns `Ok(None)` if no
    /// official copy is installed yet.
    pub(super) async fn resolve_official_only(&self, args: &[&str]) -> Result<Option<Resolved>, String> {
        let Some((version, path)) = self.official.current() else {
            return Ok(None);
        };
        let info = self.run_official(args, path).await?;
        let mut resolved = super::YtDlp::parse_stream(&info)?;
        resolved.from_official = true;
        *self.last_used.lock().unwrap() = Some(format!("official {version}"));
        Ok(Some(resolved))
    }

    /// Runs the bundled copy, and the official one if YouTube changed in a
    /// way the bundled copy can't handle yet. Each lookup starts with the
    /// bundled copy again.
    pub(super) async fn run_json(&self, args: &[&str]) -> Result<Value, String> {
        let official = self.official.current();
        let version = official.as_ref().map(|(v, _)| v.clone());
        let retry = official.map(|(_, path)| move || self.run_official(args, path));
        let (found, engine) = official::with_fallback(self.run_fork(args), retry).await;
        if found.is_ok() {
            let used = match (engine, version) {
                (Engine::Official, Some(v)) => format!("official {v}"),
                _ => "bundled".to_string(),
            };
            *self.last_used.lock().unwrap() = Some(used);
        }
        found
    }

    /// The official copy, once, in a Python of its own (so the two copies'
    /// modules never mix), without Cadence's player plugin, which is written
    /// for the bundled copy.
    async fn run_official(&self, args: &[&str], archive: PathBuf) -> Result<Value, String> {
        let cache_dir = self.official_cache.to_string_lossy();
        let args: Vec<String> = super::BASE_ARGS
            .iter()
            .chain(&["--cache-dir", &cache_dir])
            .chain(&["--extractor-args", "youtube:skip=hls,dash,translated_subs"])
            .chain(args)
            .map(|s| s.to_string())
            .collect();
        let archive = archive.to_string_lossy().into_owned();
        let out = self.call(move |app| app.cadence_android().ytdlp_once(&args, &archive)).await?;
        super::parse_output(out.exit_code == 0, out.out.as_bytes(), &out.err)
    }

    async fn run_fork(&self, args: &[&str]) -> Result<Value, String> {
        let cache_dir = self.cache_dir.to_string_lossy();
        let plugins = self.plugin_dir.as_deref().map(|d| ["--plugin-dirs", d]);
        let args: Vec<String> = super::BASE_ARGS
            .iter()
            .chain(&["--cache-dir", &cache_dir])
            .chain(plugins.iter().flatten())
            // Cadence only plays YouTube's plain audio streams; not fetching the
            // HLS and DASH lists saves a request (about half a second) per song.
            .chain(&["--extractor-args", "youtube:skip=hls,dash,translated_subs"])
            .chain(args)
            .map(|s| s.to_string())
            .collect();
        let run = |args: Vec<String>| {
            let worker = self.worker.clone();
            let users = self.cache_users.clone();
            self.call(move |app| {
                // Hold this inside the blocking call even if the async caller goes away.
                let _reader = users.read().unwrap();
                app.cadence_android().ytdlp(&args, worker.as_deref())
            })
        };
        let mut out = run(args.clone()).await?;
        // A prepared player that went bad would fail every song: drop it once
        // and try again without. Don't wipe on every broken song in a row.
        let err = out.err.to_lowercase();
        let solving = ["challenge", "signature", "requested format", "quickjs"].iter().any(|w| err.contains(w));
        if out.exit_code != 0
            && solving
            && self.try_wipe_player_cache()
        {
            out = run(args).await?;
        }
        super::parse_output(out.exit_code == 0, out.out.as_bytes(), &out.err)
    }

    fn try_wipe_player_cache(&self) -> bool {
        let Ok(_writer) = self.cache_users.try_write() else { return false };
        let mut last = self.last_cache_wipe.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < CACHE_WIPE_COOLDOWN) {
            return false;
        }
        if std::fs::remove_dir_all(self.player_cache()).is_err() { return false; }
        *last = Some(Instant::now());
        true
    }
}
