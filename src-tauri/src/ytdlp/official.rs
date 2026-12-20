//! The official yt-dlp, kept beside the faster fork Cadence bundles (see
//! `android.rs`). The fork always goes first. A song it can't read because
//! YouTube changed something is tried once more with the official copy,
//! which is checked for updates once a day. All of this builds on the
//! computer too, for the tests; only running yt-dlp needs the phone.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The release file that runs wherever Python does (a zip of the sources).
const ASSET: &str = "yt-dlp";
/// The release's list of SHA-256 checksums.
const SUMS: &str = "SHA2-256SUMS";
/// Files are only ever downloaded from yt-dlp's own releases.
const DOWNLOADS: &str = "https://github.com/yt-dlp/yt-dlp/releases/download/";
/// How often to look for a new release while the app is in use.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// The zip is about 3 MB; anything far bigger isn't it.
const MAX_SIZE: usize = 64 * 1024 * 1024;
/// Checksum files are a few kilobytes.
const MAX_SUMS: usize = 1024 * 1024;

/// Why an official copy couldn't be installed. Permanent failures wait for the
/// next release; transient ones (network corruption, disk/timeout) can retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallError {
    Transient(String),
    Permanent(String),
}

impl InstallError {
    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::Permanent(_))
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Transient(s) | Self::Permanent(s) => s,
        }
    }
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// Which copy of yt-dlp answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Fork,
    Official,
}

/// Whether a failed lookup could come from YouTube changing in a way the
/// official yt-dlp may already handle. The network, a sign-in or bot check,
/// a video that's private or gone, or a cancelled run would fail the same
/// way with any copy, so those aren't tried again.
pub fn retryable(err: &str) -> bool {
    const SAME_FOR_ANY_COPY: &[&str] = &[
        // Sign-in, bot checks and restricted videos.
        "sign in", "login required", "log in", "--cookies", "confirm your age", "age-restricted",
        "inappropriate for some users", "private video", "members-only", "join this channel",
        // Gone or not here.
        "video unavailable", "is unavailable", "not available in your country", "has been removed",
        "account associated with this video has been terminated", "copyright", "premieres in",
        "live event will begin", "this live stream recording is not available",
        // The network.
        "urlopen error", "timed out", "connection reset", "connection refused",
        "connection aborted", "network is unreachable", "name resolution", "failed to resolve",
        "getaddrinfo", "no address associated", "certificate verify failed",
        "http error 429", "too many requests",
        // Stopped on purpose.
        "cancelled", "canceled", "interrupted",
    ];
    const YOUTUBE_CHANGED: &[&str] = &[
        "unable to extract", "failed to extract", "signature", "nsig", "n challenge", "challenge solv",
        "player response", "requested format is not available", "no video formats found",
        "no stream url",
        "only images are available", "report this issue", "yt-dlp -u", "traceback", "keyerror",
        "typeerror", "attributeerror", "indexerror", "bad yt-dlp output",
        // A YouTube client yt-dlp used was retired.
        "http error 400", "precondition check failed", "not available on this app",
    ];
    let err = err.to_lowercase();
    !SAME_FOR_ANY_COPY.iter().any(|w| err.contains(w)) && YOUTUBE_CHANGED.iter().any(|w| err.contains(w))
}

/// Runs `fork`. If it fails in a way the official copy might not, runs
/// `official` once, when there is one. Also says which copy answered.
pub async fn with_fallback<T, F, O, Fut>(fork: F, official: Option<O>) -> (Result<T, String>, Engine)
where
    F: Future<Output = Result<T, String>>,
    O: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let err = match fork.await {
        Ok(found) => return (Ok(found), Engine::Fork),
        Err(e) => e,
    };
    match official {
        Some(run) if retryable(&err) => match run().await {
            Ok(found) => (Ok(found), Engine::Official),
            Err(e) => (Err(format!("{err} (the official yt-dlp failed too: {e})")), Engine::Official),
        },
        _ => (Err(err), Engine::Fork),
    }
}

/// A release number such as `2026.12.12` or `2026.12.12.1`.
pub fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= 32 && v.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn newer(candidate: &str, current: &str) -> bool {
    let parts = |v: &str| v.split('.').map_while(|p| p.parse::<u64>().ok()).collect::<Vec<_>>();
    parts(candidate) > parts(current)
}

/// Where the official copy lives: one file per version, `current` naming the
/// one in use and `checked` holding when releases were last looked at (Unix
/// seconds). Python reads a running copy's zip until the run ends, so a new
/// version gets a file of its own, and the one before stays until the next.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self, version: &str) -> PathBuf {
        self.dir.join(format!("yt-dlp-{version}"))
    }

    /// The copy in use and its version, once one has been installed.
    pub fn current(&self) -> Option<(String, PathBuf)> {
        let version = std::fs::read_to_string(self.dir.join("current")).ok()?.trim().to_string();
        let path = self.file(&version);
        let ok = valid_version(&version) && path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0);
        ok.then_some((version, path))
    }

    /// Seconds until the next check is due (0 if due now or clock moved back).
    pub fn next_due_secs(&self, now: u64) -> u64 {
        let Some(last) = std::fs::read_to_string(self.dir.join("checked"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        else {
            return 0;
        };
        if last > now {
            return 0;
        }
        CHECK_EVERY.as_secs().saturating_sub(now - last)
    }

    /// Whether a day has passed since the last check (or the clock was moved
    /// back past it).
    #[cfg(test)]
    pub fn due(&self, now: u64) -> bool {
        self.next_due_secs(now) == 0
    }

    fn write_atomic(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir)?;
        let part = self.dir.join(format!("{name}.part"));
        let mut file = std::fs::File::create(&part)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&part, self.dir.join(name))
    }

    pub fn mark_checked(&self, now: u64) {
        let _ = self.write_atomic("checked", now.to_string().as_bytes());
    }

    /// Whether `version` is worth downloading: one that failed its checks
    /// before would only fail again, so it waits for the next release.
    pub fn worth_trying(&self, version: &str) -> bool {
        std::fs::read_to_string(self.dir.join("failed")).map_or(true, |v| v.trim() != version)
    }

    pub fn mark_failed(&self, version: &str) {
        let _ = self.write_atomic("failed", version.as_bytes());
    }

    /// Checks `bytes` against `sha256` and puts them where `install` takes them from.
    fn stage(&self, version: &str, bytes: &[u8], sha256: &str) -> Result<PathBuf, InstallError> {
        use std::io::Write;
        if !valid_version(version) {
            return Err(InstallError::Permanent(format!("unexpected yt-dlp version {version:?}")));
        }
        if format!("{:x}", Sha256::digest(bytes)) != sha256.to_ascii_lowercase() {
            return Err(InstallError::Transient("the yt-dlp download was damaged".into()));
        }
        let io = |e: std::io::Error| InstallError::Transient(format!("couldn't save yt-dlp: {e}"));
        std::fs::create_dir_all(&self.dir).map_err(io)?;
        let part = self.dir.join(format!("yt-dlp-{version}.part"));
        let mut file = std::fs::File::create(&part).map_err(io)?;
        file.write_all(bytes).map_err(io)?;
        file.sync_all().map_err(io)?;
        Ok(part)
    }

    /// Makes a staged copy the one in use. Older copies go, except the one
    /// just replaced, which a run may still be reading.
    fn commit(&self, version: &str, part: &Path) -> Result<(), InstallError> {
        let io = |e: std::io::Error| InstallError::Transient(format!("couldn't install yt-dlp: {e}"));
        let previous = self.current().map(|(v, _)| self.file(&v));
        let path = self.file(version);
        std::fs::rename(part, &path).map_err(io)?;
        self.write_atomic("current", version.as_bytes()).map_err(io)?;
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let old = entry.path();
            let copy = entry.file_name().to_string_lossy().starts_with("yt-dlp-");
            if copy && old != path && Some(&old) != previous.as_ref() {
                let _ = std::fs::remove_file(old);
            }
        }
        Ok(())
    }

    /// Installs `bytes` as `version` once they match `sha256` and `check`
    /// confirms this phone runs them (it gets the staged file and answers
    /// with the version the copy reports). On any failure the copy in use stays.
    pub async fn install<C, Fut>(&self, version: &str, bytes: &[u8], sha256: &str, check: C) -> Result<(), InstallError>
    where
        C: FnOnce(PathBuf) -> Fut,
        Fut: Future<Output = Result<String, String>>,
    {
        let part = self.stage(version, bytes, sha256)?;
        let reported = check(part.clone()).await;
        let installed = match reported {
            Ok(v) if v.trim() == version => self.commit(version, &part),
            Ok(v) => Err(InstallError::Permanent(format!("the new yt-dlp reported version {:?}", v.trim()))),
            Err(e) => {
                let lower = e.to_lowercase();
                let msg = format!("the new yt-dlp doesn't run here: {e}");
                if lower.contains("timed out") || lower.contains("didn't start") {
                    Err(InstallError::Transient(msg))
                } else {
                    Err(InstallError::Permanent(msg))
                }
            }
        };
        if installed.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        installed
    }
}

/// The parts of a release an update needs.
#[derive(Debug, PartialEq)]
pub struct Release {
    pub version: String,
    archive: String,
    sums: String,
    /// GitHub's own SHA-256 of the zip, when it lists one.
    digest: Option<String>,
}

fn parse_release(json: &Value) -> Option<Release> {
    if json["draft"].as_bool() == Some(true) || json["prerelease"].as_bool() == Some(true) {
        return None;
    }
    let version = json["tag_name"].as_str().filter(|v| valid_version(v))?.to_string();
    let assets = json["assets"].as_array()?;
    let asset = |name: &str| assets.iter().find(|a| a["name"].as_str() == Some(name));
    let url = |a: &Value, name: &str| {
        let expected = format!("{DOWNLOADS}{version}/{name}");
        a["browser_download_url"].as_str().filter(|u| *u == expected).map(String::from)
    };
    let archive = asset(ASSET)?;
    let archive_url = url(archive, ASSET)?;
    let sums_url = url(asset(SUMS)?, SUMS)?;
    Some(Release {
        version,
        archive: archive_url,
        sums: sums_url,
        digest: archive["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).map(str::to_ascii_lowercase),
    })
}

/// The SHA-256 a checksum file lists for `name`.
fn sum_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        let hex = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
        (hex && file.trim().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

async fn get(http: &reqwest::Client, url: &str) -> Result<reqwest::Response, String> {
    http.get(url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "Cadence")
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("couldn't reach GitHub: {e}"))
}

/// The latest official release, when it is newer than `installed`.
pub async fn latest(http: &reqwest::Client, installed: Option<&str>) -> Result<Option<Release>, String> {
    let json: Value = get(http, "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")
        .await?
        .json()
        .await
        .map_err(|e| format!("unexpected answer from GitHub: {e}"))?;
    let release = parse_release(&json).ok_or("unexpected yt-dlp release on GitHub")?;
    Ok(installed.is_none_or(|v| newer(&release.version, v)).then_some(release))
}

/// The SHA-256 the zip must have, which the release's checksum file and
/// GitHub's listing (when it has one) agree on.
pub fn expected_sha256(release: &Release, sums: &str) -> Result<String, String> {
    let sha256 = sum_for(sums, ASSET).ok_or("no checksum for yt-dlp in its release")?;
    if release.digest.as_ref().is_some_and(|d| *d != sha256) {
        return Err("yt-dlp's checksums don't agree".into());
    }
    Ok(sha256)
}

/// Downloads `release`'s checksum file and zip. Errors here are the
/// network's, worth trying again later.
pub async fn download(http: &reqwest::Client, release: &Release) -> Result<(String, Vec<u8>), String> {
    let failed = |e: reqwest::Error| format!("yt-dlp download failed: {e}");
    let mut sums_bytes = Vec::new();
    let mut sums_body = get(http, &release.sums).await?.bytes_stream();
    while let Some(chunk) = sums_body.next().await {
        sums_bytes.extend_from_slice(&chunk.map_err(failed)?);
        if sums_bytes.len() > MAX_SUMS {
            return Err("yt-dlp's checksums file is far too big".into());
        }
    }
    let sums = String::from_utf8(sums_bytes).map_err(|_| "yt-dlp's checksums weren't readable".to_string())?;
    let mut bytes = Vec::new();
    let mut body = get(http, &release.archive).await?.bytes_stream();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.map_err(failed)?);
        if bytes.len() > MAX_SIZE {
            return Err("the yt-dlp download is far too big".into());
        }
    }
    Ok((sums, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    fn block_on<T>(f: impl Future<Output = T>) -> T {
        tauri::async_runtime::block_on(f)
    }

    fn store() -> (tempfile_dir::Dir, Store) {
        let dir = tempfile_dir::Dir::new();
        let store = Store::new(dir.0.join("official"));
        (dir, store)
    }

    /// A folder of its own under the system's temp folder, removed afterwards.
    mod tempfile_dir {
        pub struct Dir(pub std::path::PathBuf);
        impl Dir {
            pub fn new() -> Self {
                static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let dir = std::env::temp_dir().join(format!("cadence-official-{}-{n}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    const CHANGED: &str = "ERROR: [youtube] abc: Unable to extract player response; please report this issue";

    #[test]
    fn tells_youtube_changes_from_failures_any_copy_would_have() {
        assert!(retryable(CHANGED));
        assert!(retryable("ERROR: [youtube] abc: Requested format is not available. Use --list-formats"));
        assert!(retryable("ERROR: [youtube] abc: Signature extraction failed: Some formats may be missing"));
        assert!(retryable("ERROR: [youtube] abc: Unable to download API page: HTTP Error 400: Bad Request"));
        assert!(retryable("ERROR: [youtube] abc: Precondition check failed"));
        assert!(retryable("ERROR: [youtube] abc: The following content is not available on this app."));
        assert!(retryable("ERROR: 'NoneType' object has no attribute 'get'; please report this issue on  https://github.com/yt-dlp/yt-dlp/issues"));
        assert!(retryable("bad yt-dlp output: expected value at line 1 column 1"));
        assert!(retryable("no stream URL in yt-dlp output"));
        assert!(retryable("ERROR: [youtube] abc: Unable to extract player response: HTTP Error 403: Forbidden"));
        for same in [
            "ERROR: [youtube] abc: Sign in to confirm you’re not a bot. Use --cookies-from-browser",
            "ERROR: [youtube] abc: Video unavailable. This video is private",
            "ERROR: [youtube] abc: Private video. Sign in if you've been granted access",
            "ERROR: [youtube] abc: This video is not available in your country",
            "ERROR: [youtube] abc: Unable to download API page: <urlopen error [Errno 7] No address associated with hostname>",
            "ERROR: [youtube] abc: Unable to download webpage: HTTP Error 403: Forbidden",
            "ERROR: [youtube] abc: Unable to download webpage: HTTP Error 429: Too Many Requests",
            "ERROR: [youtube] abc: Join this channel to get access to members-only content",
            "ERROR: Interrupted by user",
            "ERROR: Unsupported URL: https://example.com/playlist",
            "ERROR: [youtube] abc: Unable to download webpage: Remote end closed connection without response",
            "something nobody has seen before",
        ] {
            assert!(!retryable(same), "{same}");
        }
    }

    #[test]
    fn the_fork_answers_when_it_can() {
        let tried = Cell::new(false);
        let official = Some(|| async {
            tried.set(true);
            Ok::<_, String>("official")
        });
        let (found, engine) = block_on(with_fallback(async { Ok("fork") }, official));
        assert_eq!((found, engine), (Ok("fork"), Engine::Fork));
        assert!(!tried.get());
    }

    #[test]
    fn the_official_copy_answers_once_when_youtube_changed() {
        let runs = Cell::new(0);
        let official = || async {
            runs.set(runs.get() + 1);
            Ok::<_, String>("official")
        };
        let (found, engine) = block_on(with_fallback(async { Err(CHANGED.to_string()) }, Some(official)));
        assert_eq!((found, engine), (Ok("official"), Engine::Official));
        assert_eq!(runs.get(), 1);
        // The next lookup starts with the fork again.
        let (found, engine) = block_on(with_fallback(async { Ok("fork") }, Some(official)));
        assert_eq!((found, engine), (Ok("fork"), Engine::Fork));
        assert_eq!(runs.get(), 1);
    }

    #[test]
    fn failures_any_copy_would_have_are_not_tried_again() {
        let tried = Cell::new(false);
        let official = Some(|| async {
            tried.set(true);
            Ok::<_, String>("official")
        });
        let bot = "ERROR: [youtube] abc: Sign in to confirm you’re not a bot";
        let (found, engine) = block_on(with_fallback(async { Err::<&str, _>(bot.to_string()) }, official));
        assert_eq!((found, engine), (Err(bot.to_string()), Engine::Fork));
        assert!(!tried.get());
    }

    #[test]
    fn a_missing_or_broken_official_copy_leaves_a_useful_error() {
        type Run = fn() -> std::future::Ready<Result<&'static str, String>>;
        let none: Option<Run> = None;
        let (found, engine) = block_on(with_fallback(async { Err(CHANGED.to_string()) }, none));
        assert_eq!((found, engine), (Err(CHANGED.to_string()), Engine::Fork));
        let broken = Some(|| async { Err::<&str, _>("ERROR: couldn't start Python".to_string()) });
        let (found, engine) = block_on(with_fallback(async { Err(CHANGED.to_string()) }, broken));
        let err = found.unwrap_err();
        assert!(err.starts_with(CHANGED) && err.contains("official yt-dlp failed too: ERROR: couldn't start Python"));
        assert_eq!(engine, Engine::Official);
    }

    #[test]
    fn installs_a_checked_copy_and_keeps_the_one_before() {
        let (_dir, store) = store();
        assert!(store.current().is_none());
        let v1 = b"first zip".as_slice();
        block_on(store.install("2026.12.12", v1, &sha(v1), |_| async { Ok("2026.12.12\n".to_string()) })).unwrap();
        let (version, path) = store.current().unwrap();
        assert_eq!((version.as_str(), std::fs::read(&path).unwrap()), ("2026.12.12", v1.to_vec()));
        let v2 = b"second zip".as_slice();
        block_on(store.install("2026.12.20", v2, &sha(v2), |_| async { Ok("2026.12.20".to_string()) })).unwrap();
        assert_eq!(store.current().unwrap().0, "2026.12.20");
        // The copy just replaced stays for runs still reading it; older ones go.
        assert!(path.is_file());
        let v3 = b"third zip".as_slice();
        block_on(store.install("2027.01.05", v3, &sha(v3), |_| async { Ok("2027.01.05".to_string()) })).unwrap();
        assert!(!path.is_file());
        assert!(store.file("2026.12.20").is_file());
    }

    #[test]
    fn a_failed_update_keeps_the_working_copy() {
        let (_dir, store) = store();
        let good = b"working zip".as_slice();
        block_on(store.install("2026.12.12", good, &sha(good), |_| async { Ok("2026.12.12".to_string()) })).unwrap();
        let new = b"new zip".as_slice();
        // Damaged download: never run.
        let ran = Cell::new(false);
        let damaged = block_on(store.install("2026.12.20", new, &sha(b"other"), |_| async {
            ran.set(true);
            Ok("2026.12.20".to_string())
        }))
        .unwrap_err();
        assert!(damaged.message().contains("damaged") && !damaged.is_permanent() && !ran.get());
        // A timeout is transient; a wrong version or bad copy is permanent.
        let timed_out = block_on(store.install("2026.12.20", new, &sha(new), |_| async {
            Err("ERROR: the official yt-dlp timed out".to_string())
        }))
        .unwrap_err();
        assert!(!timed_out.is_permanent());
        // Doesn't run on this phone, or isn't the version it claims to be.
        assert!(block_on(store.install("2026.12.20", new, &sha(new), |_| async { Err("exit 1".to_string()) })).unwrap_err().is_permanent());
        assert!(block_on(store.install("2026.12.20", new, &sha(new), |_| async { Ok("2026.11.01".to_string()) })).unwrap_err().is_permanent());
        assert!(block_on(store.install("../evil", new, &sha(new), |_| async { Ok("../evil".to_string()) })).unwrap_err().is_permanent());
        let (version, path) = store.current().unwrap();
        assert_eq!((version.as_str(), std::fs::read(path).unwrap()), ("2026.12.12", good.to_vec()));
        let left: Vec<_> = std::fs::read_dir(&store.dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(!left.iter().any(|n| n.to_string_lossy().ends_with(".part")), "{left:?}");
    }

    #[test]
    fn a_release_that_failed_its_checks_waits_for_the_next() {
        let (_dir, store) = store();
        assert!(store.worth_trying("2026.12.20"));
        store.mark_failed("2026.12.20");
        assert!(!store.worth_trying("2026.12.20"));
        assert!(store.worth_trying("2026.12.21"));
        let release = Release {
            version: "2026.12.20".into(),
            archive: String::new(),
            sums: String::new(),
            digest: Some("a".repeat(64)),
        };
        let sums = |hash: &str| format!("{hash}  yt-dlp\n");
        assert_eq!(expected_sha256(&release, &sums(&"a".repeat(64))), Ok("a".repeat(64)));
        assert!(expected_sha256(&release, &sums(&"b".repeat(64))).unwrap_err().contains("don't agree"));
        assert!(expected_sha256(&release, "").is_err());
    }

    #[test]
    fn a_pointer_to_a_missing_copy_means_none() {
        let (_dir, store) = store();
        std::fs::create_dir_all(&store.dir).unwrap();
        std::fs::write(store.dir.join("current"), "2026.12.12").unwrap();
        assert!(store.current().is_none());
        std::fs::write(store.dir.join("current"), "../../x").unwrap();
        assert!(store.current().is_none());
        // An empty archive left by a crash doesn't count as installed.
        std::fs::write(store.dir.join("current"), "2026.12.12").unwrap();
        std::fs::write(store.file("2026.12.12"), b"").unwrap();
        assert!(store.current().is_none());
    }

    #[test]
    fn checks_for_updates_once_a_day() {
        let (_dir, store) = store();
        let now = 1_800_000_000;
        assert!(store.due(now));
        store.mark_checked(now);
        assert!(!store.due(now));
        assert!(!store.due(now + CHECK_EVERY.as_secs() - 1));
        assert!(store.due(now + CHECK_EVERY.as_secs()));
        // A clock moved back before the last check doesn't wait a day.
        assert!(store.due(now - 10));
    }

    #[test]
    fn reads_releases_and_checksums() {
        let asset = |name: &str| json!({ "name": name, "browser_download_url": format!("{DOWNLOADS}2026.12.20/{name}"), "digest": "sha256:AB" });
        let json = json!({ "tag_name": "2026.12.20", "assets": [asset("yt-dlp.exe"), asset("yt-dlp"), asset("SHA2-256SUMS")] });
        let release = parse_release(&json).unwrap();
        assert_eq!(release.version, "2026.12.20");
        assert_eq!(release.archive, format!("{DOWNLOADS}2026.12.20/yt-dlp"));
        assert_eq!(release.digest.as_deref(), Some("ab"));
        let elsewhere = json!({ "tag_name": "2026.12.20", "assets": [
            { "name": "yt-dlp", "browser_download_url": "https://example.com/yt-dlp" }, asset("SHA2-256SUMS") ] });
        assert_eq!(parse_release(&elsewhere), None);
        let pre = json!({ "tag_name": "2026.12.20", "prerelease": true, "assets": [asset("yt-dlp"), asset("SHA2-256SUMS")] });
        assert_eq!(parse_release(&pre), None);
        let hash = "a".repeat(64);
        let sums = format!("{}  yt-dlp.exe\n{hash}  yt-dlp\n{}  yt-dlp_linux\n", "b".repeat(64), "c".repeat(64));
        assert_eq!(sum_for(&sums, "yt-dlp"), Some(hash));
        assert_eq!(sum_for("short  yt-dlp", "yt-dlp"), None);
        assert!(newer("2026.12.20", "2026.12.12") && newer("2026.12.12.1", "2026.12.12"));
        assert!(!newer("2026.12.12", "2026.12.12") && !newer("2026.11.30", "2026.12.12"));
    }
}
