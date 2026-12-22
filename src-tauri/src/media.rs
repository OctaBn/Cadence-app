//! The `media://` protocol the player's <audio> element reads from.
//!
//! - `yt/<videoId>`  streams YouTube audio, fetched in ranges from YouTube's
//!   CDN, or from disk when the song is downloaded
//! - `file/<id>`     streams a file from the local library
//! - `cover/<id>`    returns the artwork embedded in a local file
//! - `img/<url>`     returns a YouTube Music cover through an on-disk cache
//! - `pcover/<file>` returns a photo picked as a playlist's cover
//! - `pod/<id>`      streams a podcast episode, fetched in ranges from the
//!   publisher, or from disk when it is downloaded
//! - `pcast/<id>`    returns a podcast's artwork through the cover cache
//!
//! Every response allows any origin so the Web Audio equalizer can process
//! audio and the accent color can be read from artwork.

use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tauri::http::{header, Request, Response, StatusCode};
use tauri::{AppHandle, Manager, UriSchemeResponder};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::OnceCell;

use crate::ytdlp::{Quality, Resolved, YtDlp};
use crate::{db, library, podcasts, AppState};

/// YouTube throttles large single requests, so stream in modest ranges.
const YT_CHUNK: u64 = 2 * 1024 * 1024;
/// A song's first range: about 15 seconds of audio, which mobile networks
/// bring in a fraction of the time 2 MB takes, so it starts sooner.
const YT_FIRST_CHUNK: u64 = 256 * 1024;
const FILE_CHUNK: u64 = 4 * 1024 * 1024;
/// Stream URLs expire after about six hours; refresh well before that.
const STREAM_TTL: Duration = Duration::from_secs(3 * 60 * 60);
/// YouTube's CDN may reject a freshly issued stream URL with 403 until its
/// server-side `available_at` pre-roll delay elapses (often 3-6 seconds when
/// yt-dlp resolves quickly). Try immediately so ready URLs start right away,
/// and ride out temporary 403s within `URL_FRESH` (or `available_at`, capped
/// at `MAX_AVAILABLE_WAIT`) before assuming the signature failed.
const URL_FRESH: Duration = Duration::from_secs(7);
const MAX_AVAILABLE_WAIT: Duration = Duration::from_secs(12);
const FRESH_RETRY: Duration = Duration::from_millis(400);
const MAX_FRESH_RETRIES: u32 = 25;
/// URLs older than this are treated as expired and replaced at once on 403/410.
const URL_DEAD: Duration = Duration::from_secs(15);
const MAX_FORK_RERESOLVES: u32 = 1;
const MAX_BACKOFF_ATTEMPTS: u32 = 2;

type Fail = (StatusCode, String);

const MAX_STREAMS: usize = 64;

/// Signed file URLs carry a query parameter, HLS manifests a path segment.
fn url_expiry(url: &str) -> Option<u64> {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    query.split('&').find_map(|p| p.strip_prefix("expire=")?.parse().ok())
        .or_else(|| path.split_once("/expire/")?.1.split('/').next()?.parse().ok())
}

struct Cached {
    stream: Arc<Resolved>,
    expiry: Option<u64>,
    fetched_at: u64,
}

impl Cached {
    fn new(stream: Resolved) -> Self {
        Self::fetched_at(stream, now_secs())
    }

    /// A link already expired when yt-dlp handed it out means the phone's
    /// clock is off: go by the cache's own timer instead of refetching every
    /// time. One about to expire keeps its time, so `fresh` turns it down.
    fn fetched_at(stream: Resolved, now: u64) -> Self {
        let expiry = url_expiry(&stream.url).filter(|&t| t > now);
        Self { stream: Arc::new(stream), expiry, fetched_at: now }
    }

    fn fresh(&self, now: u64) -> bool {
        let stream = &self.stream;
        let ttl = STREAM_TTL;
        stream.resolved_at.elapsed() < ttl
            && now.saturating_sub(self.fetched_at) < ttl.as_secs()
            && self.expiry.is_none_or(|t| t > now.saturating_add(60))
    }
}

struct Entry {
    used: Instant,
    cell: Arc<OnceCell<Cached>>,
}

impl Entry {
    fn reusable(&self, now: u64) -> bool {
        // An empty cell with no other owner is a failed or cancelled lookup.
        self.cell.get().map_or_else(|| Arc::strong_count(&self.cell) > 1, |c| c.fresh(now))
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// `mime` as one of the types downloads are saved as.
pub fn audio_mime(mime: &str) -> Option<&'static str> {
    ["audio/mp4", "audio/webm", "audio/ogg", "audio/mpeg"].into_iter().find(|m| *m == mime)
}

/// Share one lookup across prefetch, playback and downloads. Keep URLs in memory only.
#[derive(Default)]
pub struct StreamCache {
    map: Mutex<HashMap<(String, Quality), Entry>>,
}

impl StreamCache {
    fn lookup(&self, key: (String, Quality)) -> Arc<OnceCell<Cached>> {
        self.lookup_or_replace(key, None)
    }

    fn lookup_or_replace(&self, key: (String, Quality), rejected: Option<&Arc<Resolved>>) -> Arc<OnceCell<Cached>> {
        let mut map = self.map.lock().unwrap();
        let now = now_secs();
        map.retain(|_, entry| entry.reusable(now));
        if let Some(rejected) = rejected {
            // Evict the rejected stream and reserve the replacement cell in one lock.
            if map.get(&key).and_then(|e| e.cell.get()).is_some_and(|c| Arc::ptr_eq(&c.stream, rejected)) {
                map.remove(&key);
            }
        }
        if let Some(entry) = map.get_mut(&key) {
            entry.used = Instant::now();
            return entry.cell.clone();
        }
        // Never evict an in-flight lookup, even during a burst of requests.
        while map.len() >= MAX_STREAMS {
            let Some(oldest) = map.iter().filter(|(_, e)| e.cell.initialized())
                .min_by_key(|(_, e)| e.used).map(|(key, _)| key.clone()) else { break };
            map.remove(&oldest);
        }
        let cell = Arc::new(OnceCell::new());
        map.insert(key, Entry { used: Instant::now(), cell: cell.clone() });
        cell
    }

    pub async fn get(&self, ytdlp: &YtDlp, id: &str, quality: Quality) -> Result<Arc<Resolved>, String> {
        self.get_from(ytdlp, id, quality, true).await
    }

    /// `fast_client` as in `YtDlp::resolve`; it only matters when nothing is cached.
    async fn get_from(&self, ytdlp: &YtDlp, id: &str, quality: Quality, fast_client: bool) -> Result<Arc<Resolved>, String> {
        let cell = self.lookup((id.to_string(), quality));
        let cached = cell.get_or_try_init(|| async { ytdlp.resolve(id, quality, fast_client).await.map(Cached::new) }).await?;
        Ok(cached.stream.clone())
    }

    /// Atomically replaces `rejected` and resolves `id` via the official
    /// fallback copy once (if installed). Returns `Ok(None)` when no official copy exists.
    pub async fn get_official(
        &self,
        ytdlp: &YtDlp,
        id: &str,
        quality: Quality,
        rejected: &Arc<Resolved>,
    ) -> Result<Option<Arc<Resolved>>, String> {
        // Evict the failed stream and reserve the fallback cell in one lock.
        let cell = self.lookup_or_replace((id.to_string(), quality), Some(rejected));
        match cell.get_or_try_init(|| async {
            ytdlp.resolve_official(id, quality).await.map_err(Some)?.map(Cached::new).ok_or(None)
        }).await {
            Ok(cached) => Ok(Some(cached.stream.clone())),
            Err(None) => Ok(None),
            Err(Some(e)) => Err(e),
        }
    }

    pub fn contains(&self, id: &str, quality: Quality) -> bool {
        self.map.lock().unwrap().get(&(id.to_string(), quality)).is_some_and(|e| e.reusable(now_secs()))
    }

    fn invalidate(&self, id: &str, quality: Quality, rejected: &Arc<Resolved>) {
        // A late 403 must not evict another request's pending or successful retry.
        let mut map = self.map.lock().unwrap();
        let key = (id.to_string(), quality);
        if map.get(&key).and_then(|e| e.cell.get()).is_some_and(|c| Arc::ptr_eq(&c.stream, rejected)) {
            map.remove(&key);
        }
    }
}

pub fn handle(app: AppHandle, request: Request<Vec<u8>>, responder: UriSchemeResponder) {
    tauri::async_runtime::spawn(async move {
        let response = if request.method() == "OPTIONS" {
            base(StatusCode::NO_CONTENT).body(Vec::new()).unwrap()
        } else {
            serve(&app, &request).await.unwrap_or_else(|(status, msg)| {
                base(status)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(msg.into_bytes())
                    .unwrap()
            })
        };
        responder.respond(response);
    });
}

fn base(status: StatusCode) -> tauri::http::response::Builder {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::ACCESS_CONTROL_ALLOW_HEADERS, "*")
        .header(header::ACCESS_CONTROL_EXPOSE_HEADERS, "Content-Range, Content-Length")
}

fn partial(mime: &str, start: u64, body: Vec<u8>, total: u64) -> Response<Vec<u8>> {
    let end = start + body.len().max(1) as u64 - 1;
    base(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
        .header(header::CONTENT_LENGTH, body.len())
        .body(body)
        .unwrap()
}

fn unsatisfiable(total: u64) -> Response<Vec<u8>> {
    base(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(header::CONTENT_RANGE, format!("bytes */{total}"))
        .body(Vec::new())
        .unwrap()
}

/// Reads `Range: bytes=start-[end]`. Suffix ranges are treated as a full read.
fn parse_range(request: &Request<Vec<u8>>) -> (u64, Option<u64>) {
    let Some(spec) = request
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
    else {
        return (0, None);
    };
    let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
    let start = a.trim().parse().unwrap_or(0);
    let end = b.trim().parse().ok().filter(|&e| e >= start);
    (start, end)
}

async fn serve(app: &AppHandle, request: &Request<Vec<u8>>) -> Result<Response<Vec<u8>>, Fail> {
    let path = request.uri().path().trim_start_matches('/');
    let path = urlencoding::decode(path)
        .map_err(|_| (StatusCode::BAD_REQUEST, "bad path".to_string()))?;
    let (kind, arg) = path
        .split_once('/')
        .ok_or((StatusCode::NOT_FOUND, "not found".to_string()))?;
    let state = app.state::<AppState>();
    let probe = request.headers().contains_key("x-cadence-probe");
    match kind {
        "yt" => serve_youtube(&state, arg, parse_range(request), probe).await,
        "file" => serve_file(&state, local_id(arg)?, parse_range(request)).await,
        "cover" => serve_cover(&state, local_id(arg)?).await,
        "img" => serve_remote_image(&state, arg).await,
        "pcover" => serve_playlist_cover(&state, arg).await,
        "pod" => serve_episode(&state, arg, parse_range(request)).await,
        "pcast" => serve_show_art(&state, arg).await,
        _ => Err((StatusCode::NOT_FOUND, "not found".into())),
    }
}

/// Covers come from Google's image CDN, which answers bursts of requests
/// from the web view with 429. Fetching them here, once, and keeping them on
/// disk avoids that and makes repeat views free.
async fn serve_remote_image(state: &AppState, url: &str) -> Result<Response<Vec<u8>>, Fail> {
    let bytes = cached_image(state, url).await?;
    Ok(base(StatusCode::OK)
        .header(header::CONTENT_TYPE, sniff_image(&bytes))
        .header(header::CACHE_CONTROL, "max-age=604800")
        .body(bytes)
        .unwrap())
}

/// A cover from the disk cache, fetched first if needed. Only Google's and
/// YouTube's image hosts are allowed, and Apple's for podcasts.
pub async fn cached_image(state: &AppState, url: &str) -> Result<Vec<u8>, Fail> {
    let parsed = reqwest::Url::parse(url).map_err(|_| (StatusCode::BAD_REQUEST, "bad url".to_string()))?;
    let host = parsed.host_str().unwrap_or("");
    let allowed = parsed.scheme() == "https"
        && ["googleusercontent.com", "ytimg.com", "ggpht.com", "mzstatic.com"]
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")));
    if !allowed {
        return Err((StatusCode::FORBIDDEN, "host not allowed".into()));
    }
    cached_fetch(state, url).await
}

/// A cover from the disk cache, fetched first if needed, from any host.
async fn cached_fetch(state: &AppState, url: &str) -> Result<Vec<u8>, Fail> {
    state.image_cache.get(url, || fetch_image(&state.http, url)).await
}

async fn fetch_image(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, Fail> {
    let fail = |e: String| (StatusCode::BAD_GATEWAY, e);
    for attempt in 0..3u64 {
        let resp = http.get(url).send().await.map_err(|e| fail(e.to_string()))?;
        if resp.status() == StatusCode::TOO_MANY_REQUESTS && attempt < 2 {
            tokio::time::sleep(Duration::from_millis(800 * (attempt + 1))).await;
            continue;
        }
        let resp = resp.error_for_status().map_err(|e| fail(e.to_string()))?;
        return Ok(resp.bytes().await.map_err(|e| fail(e.to_string()))?.to_vec());
    }
    Err(fail("image server is rate limiting".into()))
}

fn sniff_image(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        [b'G', b'I', b'F', ..] => "image/gif",
        _ => "image/jpeg",
    }
}

/// Covers saved under the app's cache folder, named by a hash of their URL.
pub struct ImageCache {
    dir: std::path::PathBuf,
    fetch_slots: tokio::sync::Semaphore,
    /// Covers being fetched: whoever asks for one meanwhile waits for that
    /// fetch instead of starting another.
    fetching: Mutex<HashMap<std::path::PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

impl ImageCache {
    /// Cache size above which the oldest covers are deleted at startup.
    const MAX_BYTES: u64 = 200 * 1024 * 1024;

    pub fn new(dir: std::path::PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            fetch_slots: tokio::sync::Semaphore::new(6),
            fetching: Mutex::new(HashMap::new()),
        }
    }

    /// The cover at `url` from disk, or from `fetch` (once, however many ask
    /// at the same time), saved whole before anyone reads it. A failed fetch
    /// saves nothing, so the next ask tries again.
    pub async fn get<F, Fut>(&self, url: &str, fetch: F) -> Result<Vec<u8>, Fail>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<u8>, Fail>>,
    {
        let path = self.path_for(url);
        if let Ok(bytes) = tokio::fs::read(&path).await {
            return Ok(bytes);
        }
        let turn = self.fetching.lock().unwrap().entry(path.clone()).or_default().clone();
        let _turn = turn.lock().await;
        // Fetched while this one waited.
        if let Ok(bytes) = tokio::fs::read(&path).await {
            return Ok(bytes);
        }
        let result = async {
            let _slot = self.fetch_slots.acquire().await;
            let bytes = fetch().await?;
            // Named for this fetch alone, should another run alongside.
            static FETCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let part = path.with_extension(format!("{}.part", FETCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            // A half-written or unrenamed copy is no use: don't leave it behind.
            if tokio::fs::write(&part, &bytes).await.is_err() || tokio::fs::rename(&part, &path).await.is_err() {
                let _ = tokio::fs::remove_file(&part).await;
            }
            Ok(bytes)
        }
        .await;
        // Unless a newer fetch of the same cover took the place meanwhile.
        let mut fetching = self.fetching.lock().unwrap();
        if fetching.get(&path).is_some_and(|t| Arc::ptr_eq(t, &turn)) {
            fetching.remove(&path);
        }
        drop(fetching);
        result
    }

    pub fn path_for(&self, url: &str) -> std::path::PathBuf {
        use sha2::{Digest, Sha256};
        self.dir.join(format!("{:x}", Sha256::digest(url.as_bytes())))
    }

    /// Deletes the least recently written covers once the cache is too big.
    /// Covers in `keep` (those of downloaded songs) always stay.
    pub fn trim(&self, keep: &std::collections::HashSet<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let mut files: Vec<_> = entries
            .filter_map(Result::ok)
            .filter(|e| !keep.contains(&e.path()))
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), e.path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if total <= Self::MAX_BYTES {
            return;
        }
        files.sort_by_key(|f| f.0);
        for (_, len, path) in files {
            if total <= Self::MAX_BYTES * 3 / 4 {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= len;
            }
        }
    }
}

fn local_id(arg: &str) -> Result<i64, Fail> {
    arg.parse()
        .map_err(|_| (StatusCode::BAD_REQUEST, "bad id".to_string()))
}

fn library_path(state: &AppState, id: i64) -> Result<String, Fail> {
    let conn = state.db.lock().unwrap();
    db::track_path(&conn, id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "This song is no longer in your library.".into()))
}

pub fn valid_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn serve_youtube(
    state: &AppState,
    id: &str,
    (start, req_end): (u64, Option<u64>),
    probe: bool,
) -> Result<Response<Vec<u8>>, Fail> {
    if !valid_video_id(id) {
        return Err((StatusCode::BAD_REQUEST, "bad video id".into()));
    }
    // A downloaded song plays from disk, so it works offline.
    if let Some(path) = state.downloads.path(id) {
        if let Ok(response) = serve_path(&path, library::mime_for(&path.to_string_lossy()), (start, req_end)).await {
            return Ok(response);
        }
    }
    let req_end = req_end.or((start == 0).then_some(YT_FIRST_CHUNK - 1));
    Ok(match fetch_youtube_inner(state, id, Quality::Normal, start, req_end, probe).await? {
        Chunk::Partial { mime, body, total } => partial(mime, start, body, total),
        Chunk::Whole { mime, body } => base(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CONTENT_LENGTH, body.len())
            .body(body)
            .unwrap(),
        Chunk::PastEnd { total } => unsatisfiable(total),
    })
}

/// One piece of a YouTube audio stream.
pub enum Chunk {
    Partial { mime: &'static str, body: Vec<u8>, total: u64 },
    /// The CDN ignored the range and sent the whole file.
    Whole { mime: &'static str, body: Vec<u8> },
    PastEnd { total: u64 },
}

/// Fetches up to `YT_CHUNK` bytes from `start`, resolving the stream and
/// riding out the CDN's 403s for fresh URLs. Used for playback and downloads.
pub async fn fetch_youtube(
    state: &AppState,
    id: &str,
    quality: Quality,
    start: u64,
    req_end: Option<u64>,
) -> Result<Chunk, Fail> {
    fetch_youtube_inner(state, id, quality, start, req_end, false).await
}

/// Whether a fresh URL receiving 403/410 is still within its warmup window:
/// always at least `URL_FRESH` (7 s), and extended up to `MAX_AVAILABLE_WAIT`
/// (12 s) while YouTube's `available_at` timestamp (plus a 1 s cushion) has
/// not passed yet. Never compares `age` against a shrinking remaining wait.
fn within_fresh_window(stream: &Resolved, age: Duration, now: u64) -> bool {
    if age < URL_FRESH {
        return true;
    }
    if age >= MAX_AVAILABLE_WAIT {
        return false;
    }
    stream
        .available_at
        .is_some_and(|avail| now < avail.saturating_add(1))
}

async fn fetch_youtube_inner(
    state: &AppState,
    id: &str,
    quality: Quality,
    start: u64,
    req_end: Option<u64>,
    probe: bool,
) -> Result<Chunk, Fail> {
    let bad_gateway = |e: String| (StatusCode::BAD_GATEWAY, e);
    let mut fresh_retries = 0u32;
    let mut stale_refreshed = false;
    let mut fork_reresolves = 0u32;
    let mut tried_official = false;
    let mut backoff_attempts = 0u32;
    let mut next_stream: Option<Arc<Resolved>> = None;
    loop {
        let stream = match next_stream.take() {
            Some(s) => s,
            // Once a new URL was refused, don't rely on the same client again.
            None => state.streams.get_from(&state.ytdlp, id, quality, fork_reresolves == 0).await.map_err(bad_gateway)?,
        };
        let mut end = start + YT_CHUNK - 1;
        if let Some(e) = req_end {
            end = end.min(e);
        }
        if let Some(size) = stream.size {
            if start >= size {
                return Ok(Chunk::PastEnd { total: size });
            }
            end = end.min(size - 1);
        }

        let mut req = state.http.get(&stream.url);
        for (k, v) in &stream.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .send()
            .await
            .map_err(|e| bad_gateway(e.to_string()))?;

        let status = resp.status();
        if (status == 403 || status == 410) && !probe {
            let age = stream.resolved_at.elapsed();
            if within_fresh_window(&stream, age, now_secs()) && fresh_retries < MAX_FRESH_RETRIES {
                fresh_retries += 1;
                tokio::time::sleep(FRESH_RETRY).await;
                continue;
            }
            // A stale cached URL gets invalidated right away without waiting.
            if age >= URL_DEAD && !stale_refreshed {
                stale_refreshed = true;
                fresh_retries = 0;
                state.streams.invalidate(id, quality, &stream);
                continue;
            }
            if !stream.from_official && fork_reresolves < MAX_FORK_RERESOLVES {
                fork_reresolves += 1;
                fresh_retries = 0;
                state.streams.invalidate(id, quality, &stream);
                continue;
            }
            // A fresh fork URL still returning 403 may have a broken signature; try official once.
            if !stream.from_official && !tried_official {
                tried_official = true;
                if let Some(official) = state.streams.get_official(&state.ytdlp, id, quality, &stream).await.map_err(bad_gateway)? {
                    fresh_retries = 0;
                    next_stream = Some(official);
                    continue;
                }
            }
            if backoff_attempts < MAX_BACKOFF_ATTEMPTS {
                // With no installed fallback, retry this URL, not a third fork lookup.
                next_stream = Some(stream);
                backoff_attempts += 1;
                tokio::time::sleep(Duration::from_millis(500 * u64::from(backoff_attempts))).await;
                continue;
            }
            return Err(bad_gateway("stream URL keeps expiring".into()));
        }
        if status == 416 {
            return Ok(Chunk::PastEnd { total: stream.size.unwrap_or(0) });
        }
        if !status.is_success() {
            return Err(bad_gateway(format!("YouTube returned {status}")));
        }

        let total = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse::<u64>().ok());
        let body = resp
            .bytes()
            .await
            .map_err(|e| bad_gateway(e.to_string()))?
            .to_vec();
        return Ok(match total {
            Some(total) => Chunk::Partial { mime: stream.mime, body, total },
            None => Chunk::Whole { mime: stream.mime, body },
        });
    }
}

async fn serve_file(
    state: &AppState,
    id: i64,
    range: (u64, Option<u64>),
) -> Result<Response<Vec<u8>>, Fail> {
    let path = library_path(state, id)?;
    serve_path(std::path::Path::new(&path), library::mime_for(&path), range).await
}

/// Serves a byte range of a file on disk.
async fn serve_path(
    path: &std::path::Path,
    mime: &str,
    (start, req_end): (u64, Option<u64>),
) -> Result<Response<Vec<u8>>, Fail> {
    let io = |_: std::io::Error| (StatusCode::NOT_FOUND, "The file is missing or can't be read.".to_string());
    let mut file = tokio::fs::File::open(path).await.map_err(io)?;
    let len = file.metadata().await.map_err(io)?.len();
    if start >= len {
        return Ok(unsatisfiable(len));
    }
    let end = req_end
        .unwrap_or(u64::MAX)
        .min(start + FILE_CHUNK - 1)
        .min(len - 1);
    file.seek(SeekFrom::Start(start)).await.map_err(io)?;
    let mut body = vec![0; (end - start + 1) as usize];
    file.read_exact(&mut body).await.map_err(io)?;
    Ok(partial(mime, start, body, len))
}

/// A podcast's artwork; the URL comes from its feed, as saved (podcasts.rs).
async fn serve_show_art(state: &AppState, id: &str) -> Result<Response<Vec<u8>>, Fail> {
    let not_found = || (StatusCode::NOT_FOUND, "no artwork".to_string());
    if !podcasts::valid_id(id) {
        return Err(not_found());
    }
    let url = podcasts::artwork(&state.db.lock().unwrap(), id)
        .ok()
        .flatten()
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .ok_or_else(not_found)?;
    let bytes = cached_fetch(state, &url).await?;
    Ok(base(StatusCode::OK)
        .header(header::CONTENT_TYPE, sniff_image(&bytes))
        .header(header::CACHE_CONTROL, "max-age=604800")
        .body(bytes)
        .unwrap())
}

/// Podcast episodes come in pieces of this size, the first one smaller so
/// it starts sooner.
const EPISODE_CHUNK: u64 = 1024 * 1024;
const EPISODE_FIRST_CHUNK: u64 = 256 * 1024;

/// A podcast episode: from disk once downloaded, otherwise from the
/// publisher, a range at a time.
async fn serve_episode(state: &AppState, id: &str, (start, req_end): (u64, Option<u64>)) -> Result<Response<Vec<u8>>, Fail> {
    if !podcasts::valid_id(id) {
        return Err((StatusCode::BAD_REQUEST, "bad episode id".into()));
    }
    let episode = podcasts::episode(&state.db.lock().unwrap(), id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "This episode is no longer in its podcast.".to_string()))?;
    if let Some(path) = state.downloads.path_of(&format!("pod:{id}")) {
        if let Ok(response) = serve_path(&path, &episode.mime, (start, req_end)).await {
            return Ok(response);
        }
    }
    let size = if start == 0 { EPISODE_FIRST_CHUNK } else { EPISODE_CHUNK };
    let end = req_end.unwrap_or(u64::MAX).min(start + size - 1);
    let piece = state
        .episode_links
        .fetch(&state.http, &episode.url, start, end)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    Ok(match piece {
        podcasts::Piece::Partial { total, .. } if start >= total => unsatisfiable(total),
        podcasts::Piece::Partial { body, total } => partial(&episode.mime, start, body, total),
        podcasts::Piece::Whole { body } => base(StatusCode::OK)
            .header(header::CONTENT_TYPE, &episode.mime)
            .header(header::CONTENT_LENGTH, body.len())
            .body(body)
            .unwrap(),
        podcasts::Piece::PastEnd { total } => unsatisfiable(total),
    })
}

async fn serve_playlist_cover(state: &AppState, name: &str) -> Result<Response<Vec<u8>>, Fail> {
    let path = state
        .playlist_cover(name)
        .ok_or((StatusCode::NOT_FOUND, "no cover".to_string()))?;
    let body = tokio::fs::read(path)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;
    // Each picked photo gets a new name, so a name never changes content.
    Ok(base(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, "max-age=31536000")
        .body(body)
        .unwrap())
}

async fn serve_cover(state: &AppState, id: i64) -> Result<Response<Vec<u8>>, Fail> {
    let path = library_path(state, id)?;
    let cover = tauri::async_runtime::spawn_blocking(move || library::cover(&path))
        .await
        .ok()
        .flatten()
        .ok_or((StatusCode::NOT_FOUND, "no cover".to_string()))?;
    Ok(base(StatusCode::OK)
        .header(header::CONTENT_TYPE, cover.1)
        .header(header::CACHE_CONTROL, "max-age=86400")
        .body(cover.0)
        .unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cadence-covers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn ten_asks_for_one_new_cover_fetch_it_once() {
        let dir = temp_dir("once");
        let cache = ImageCache::new(dir.clone());
        let fetches = AtomicUsize::new(0);
        let ask = || {
            cache.get("https://i.ytimg.com/a.jpg", || async {
                fetches.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(b"cover".to_vec())
            })
        };
        let all = tauri::async_runtime::block_on(futures_util::future::join_all((0..10).map(|_| ask())));
        assert!(all.iter().all(|r| r.as_deref() == Ok(&b"cover"[..])));
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        // Saved whole, with nothing left over.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_fetch_is_tried_again() {
        let dir = temp_dir("again");
        let cache = ImageCache::new(dir.clone());
        let get = |result: Result<Vec<u8>, Fail>| {
            tauri::async_runtime::block_on(cache.get("https://i.ytimg.com/b.jpg", || async { result }))
        };
        assert!(get(Err((StatusCode::BAD_GATEWAY, "down".to_string()))).is_err());
        let again = get(Ok(b"b".to_vec()));
        assert_eq!(again.as_deref(), Ok(&b"b"[..]));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;

    fn stream(url: &str) -> Resolved {
        Resolved {
            url: url.into(),
            mime: "audio/mp4",
            size: None,
            available_at: None,
            headers: Vec::new(),
            resolved_at: Instant::now(),
            from_official: false,
        }
    }

    #[test]
    fn checks_expiry_with_a_minute_to_spare() {
        let now = 1_800_000_000;
        let link = |expire: u64| stream(&format!("https://cdn/video?id=1&expire={expire}&itag=2"));
        let cached = Cached::fetched_at(link(now + 300), now);
        assert!(cached.fresh(now + 239));
        assert!(!cached.fresh(now + 240));
        // Under a minute left: looked up again at once, not kept for hours.
        assert!(!Cached::fetched_at(link(now + 30), now).fresh(now));
        assert!(!Cached::fetched_at(link(now + 60), now).fresh(now));
        assert!(Cached::fetched_at(link(now + 61), now).fresh(now));
        // A clock far ahead of YouTube's must not expire every link at once.
        assert!(Cached::fetched_at(link(now), now).fresh(now));
        assert!(Cached::fetched_at(link(300), now).fresh(now));
        assert!(Cached::new(link(300)).fresh(now_secs()));
        // Wall-clock TTL catches deep sleep even when `Instant` did not advance.
        assert!(!Cached::fetched_at(stream("https://cdn/video"), now).fresh(now + STREAM_TTL.as_secs()));
        assert_eq!(url_expiry("https://cdn/expire/456/index?foo=1"), Some(456));
        assert_eq!(url_expiry("https://cdn/file?expire=unknown"), None);
        // A computer started less than STREAM_TTL ago can't go back that far.
        if let Some(at) = Instant::now().checked_sub(STREAM_TTL) {
            let mut old = stream("https://cdn/video");
            old.resolved_at = at;
            assert!(!Cached::new(old).fresh(0));
        }
    }

    #[test]
    fn shares_pending_and_completed_lookups_but_retries_after_failure() {
        let cache = StreamCache::default();
        let key = ("video".to_string(), Quality::Normal);
        let pending = cache.lookup(key.clone());
        assert!(Arc::ptr_eq(&pending, &cache.lookup(key.clone())));
        drop(pending);
        assert!(!cache.contains("video", Quality::Normal));
        let ready = cache.lookup(key.clone());
        assert!(ready.set(Cached::new(stream("https://cdn/video"))).is_ok());
        assert!(Arc::ptr_eq(&ready, &cache.lookup(key.clone())));
        assert!(!cache.contains("video", Quality::High));
        let rejected = &ready.get().unwrap().stream;
        cache.invalidate("video", Quality::Normal, rejected);
        assert!(!cache.contains("video", Quality::Normal));
        let retry = cache.lookup(key.clone());
        cache.invalidate("video", Quality::Normal, rejected);
        assert!(Arc::ptr_eq(&retry, &cache.lookup(key.clone())));
        assert!(retry.set(Cached::new(stream("https://cdn/replacement"))).is_ok());
        cache.invalidate("video", Quality::Normal, rejected);
        assert!(Arc::ptr_eq(&retry, &cache.lookup(key.clone())));
        // Atomic replace swaps the matching stream in one lock, without evicting a newer one.
        let replacement = &retry.get().unwrap().stream;
        let swapped = cache.lookup_or_replace(key.clone(), Some(replacement));
        assert!(!Arc::ptr_eq(&retry, &swapped));
        assert!(Arc::ptr_eq(&swapped, &cache.lookup_or_replace(key, Some(rejected))));
    }

    #[test]
    fn caps_the_cache_without_evicting_active_lookups() {
        let cache = StreamCache::default();
        let pending = cache.lookup(("video".to_string(), Quality::Normal));
        for i in 0..MAX_STREAMS + 2 {
            let cell = cache.lookup((i.to_string(), Quality::Normal));
            assert!(cell.set(Cached::new(stream("https://cdn/video"))).is_ok());
        }
        assert_eq!(cache.map.lock().unwrap().len(), MAX_STREAMS);
        assert!(Arc::ptr_eq(&pending, &cache.lookup(("video".to_string(), Quality::Normal))));
    }

    #[test]
    fn within_fresh_window_handles_long_preroll_missing_and_far_future() {
        // Missing available_at: retries up to URL_FRESH (7s), then falls back.
        let mut s = stream("https://cdn/video");
        assert!(within_fresh_window(&s, Duration::from_secs(6), 1006));
        assert!(!within_fresh_window(&s, Duration::from_secs(7), 1007));

        // URL ready at 9s: at 7s and 9s it must still retry (not drop at 7s),
        // and a persistent 403 at 10s (past available_at + 1s) must reach fallback.
        s.available_at = Some(1009);
        assert!(within_fresh_window(&s, Duration::from_secs(7), 1007));
        assert!(within_fresh_window(&s, Duration::from_secs(9), 1009));
        assert!(!within_fresh_window(&s, Duration::from_secs(10), 1010));

        // Far-future timestamps (e.g. clock skew) are bounded at MAX_AVAILABLE_WAIT (12s).
        s.available_at = Some(9999);
        assert!(within_fresh_window(&s, Duration::from_secs(11), 1011));
        assert!(!within_fresh_window(&s, Duration::from_secs(12), 1012));
    }
}
