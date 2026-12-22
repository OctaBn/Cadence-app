//! Saving YouTube songs to disk for offline listening. Songs download one at
//! a time through the same ranged fetch that playback uses, into
//! `<app data>/downloads/<videoId>.<ext>`. Once a song is saved, `media.rs`
//! plays it from there, so every list in the app works offline. Podcast
//! episodes (`pod:<id>`) download the same way, from the publisher, into
//! `pod-<id>.<ext>`.
//!
//! The waiting list is kept in the database and a half-saved song in its
//! `.part` file, so closing the app or losing the connection only pauses
//! them. One that YouTube or the network keeps refusing stays on the list too
//! and gets another go when the app next starts. On Android a notification
//! (DownloadService) keeps the app running meanwhile.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{watch, Notify};

use crate::media::{self, Chunk};
use crate::ytdlp::{official, Quality};
use crate::{db, lyrics, podcasts, AppState, Track};

/// How long to wait before each new try at a song the network failed. They
/// start over whenever a try gets further than the one before.
const RETRIES: [Duration; 5] =
    [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(15), Duration::from_secs(30), Duration::from_secs(60)];
/// How long to leave YouTube alone when it asks to slow down (a bot check, or
/// too many requests). Doubles each time until a song works again.
const REFUSED_WAIT: Duration = Duration::from_secs(30);
const REFUSED_WAIT_MAX: Duration = Duration::from_secs(30 * 60);
/// How often to look whether the connection is back.
const CHECK: Duration = Duration::from_secs(5);
/// Android can be wrong about there being no connection (it can't check every
/// network), so a song is tried this often anyway.
const OFFLINE_TRY: Duration = Duration::from_secs(60);
/// How long the notification keeps the app running while nothing can download.
const PATIENCE: Duration = Duration::from_secs(30 * 60);
/// Songs left from last time wait for the app to have started.
const START_DELAY: Duration = Duration::from_secs(5);
/// How often one download may start over because its file changed.
const MAX_RESTARTS: u32 = 2;

/// A download's state, as sent to the page in `download` events.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub track: Track,
    /// queued, downloading, done, failed or removed.
    pub state: &'static str,
    /// Bytes saved so far; the file size once done.
    pub done: u64,
    pub total: Option<u64>,
    /// Why it failed, or for a queued one why it was put off (`Job::put_off`).
    pub error: Option<String>,
}

impl Item {
    fn new(track: Track, state: &'static str) -> Self {
        Self { track, state, done: 0, total: None, error: None }
    }

    fn queued(job: &Job) -> Self {
        Self {
            done: job.done,
            total: job.part.as_ref().map(|p| p.total),
            error: job.put_off.clone(),
            ..Self::new(job.track.clone(), "queued")
        }
    }
}

/// What the file half saved will be. A later piece has to be of the same file.
#[derive(Debug, Clone, PartialEq)]
struct Part {
    total: u64,
    mime: &'static str,
}

/// A song waiting, or being downloaded.
#[derive(Clone)]
struct Job {
    track: Track,
    quality: Quality,
    /// Queued by automatic downloads, which keep to Wi-Fi unless told otherwise.
    auto: bool,
    part: Option<Part>,
    /// Bytes saved so far.
    done: u64,
    /// Tries the network failed since it last got further, and how far that was.
    tries: usize,
    reached: u64,
    /// Why it isn't tried any more until the app starts again, or until it's
    /// asked for by hand.
    put_off: Option<String>,
}

impl Job {
    fn new(track: Track, quality: Quality, auto: bool) -> Self {
        Self { track, quality, auto, part: None, done: 0, tries: 0, reached: 0, put_off: None }
    }

    /// How long to wait before trying again after `error`, or `None` when the
    /// song has failed. Without a connection it isn't the song's fault: those
    /// tries don't count, and `run` waits for the connection. An answer from
    /// the server means there is one, whatever Android says.
    fn again(&mut self, error: &str, online: bool) -> Option<Duration> {
        const ANSWERED: &[&str] = &["youtube returned", "http error", "http status", "keeps expiring", "empty response"];
        if self.done > self.reached {
            self.tries = 0;
        }
        self.reached = self.done;
        let network = is_network(error);
        let answered = ANSWERED.iter().any(|w| error.to_lowercase().contains(w));
        if network && !online && !answered {
            return Some(Duration::ZERO);
        }
        if !network && online {
            return None;
        }
        self.tries += 1;
        RETRIES.get(self.tries - 1).copied()
    }
}

/// Whether the network (or a server having a bad moment) caused `error`, so
/// the same song may work later.
fn is_network(error: &str) -> bool {
    const HTTP: &[&str] = &[
        "error sending request", "response body", "connection closed", "remote end closed", "incompleteread",
        "unexpected_eof", "http error 5", "server error", "youtube returned 5", "youtube returned 429",
        "keeps expiring", "empty response",
    ];
    let error = error.to_lowercase();
    official::NETWORK.iter().chain(HTTP).any(|w| error.contains(w))
}

/// Whether YouTube refuses for now, whichever song is asked for. Going on with
/// the next ones would only fail them all, and annoy it more.
fn is_refusal(error: &str) -> bool {
    let error = error.to_lowercase();
    ["not a bot", "rate-limited", "captcha challenge", "too many requests", "http error 429", "youtube returned 429"].iter().any(|w| error.contains(w))
}

/// How long to leave YouTube alone after its `count`th refusal in a row.
fn refused_wait(count: u32) -> Duration {
    REFUSED_WAIT.saturating_mul(1 << count.saturating_sub(1).min(16)).min(REFUSED_WAIT_MAX)
}

/// Why a download stopped.
#[derive(Debug, PartialEq)]
enum Stop {
    Cancelled,
    /// An automatic one, and Wi-Fi is gone.
    Metered,
    /// The song couldn't be fetched, perhaps only for now.
    Fetch(String),
    /// Trying again wouldn't help.
    Failed(String),
}

fn io(e: std::io::Error) -> Stop {
    Stop::Failed(format!("Couldn't save the file: {e}"))
}

/// What the waiting songs are waiting for, when it isn't their turn.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Waiting {
    Connection,
    Wifi,
    /// Until YouTube answers again.
    Youtube,
}

/// How the downloads are going, for Android's notification; no title when
/// nothing is.
#[derive(Debug, Clone, Default, PartialEq)]
struct Report {
    title: Option<String>,
    /// -1 while it isn't known yet.
    percent: i32,
    waiting: usize,
    /// Nothing can download right now.
    paused: bool,
    /// Finished and failed since the notification last said so.
    finished: u32,
    failed: u32,
}

struct Saved {
    track: Track,
    path: PathBuf,
    size: u64,
}

#[derive(Default)]
struct Inner {
    /// Finished downloads, newest first.
    saved: Vec<Saved>,
    queue: VecDeque<Job>,
    active: Option<Item>,
    /// Whether the active one is automatic; asked for by hand meanwhile, not any more.
    active_auto: bool,
    cancelled: HashSet<String>,
    waiting: Option<Waiting>,
    /// Whether automatic downloads may use mobile data (the page says).
    auto_on_data: bool,
    /// One that was put off was asked for by hand: don't leave YouTube alone any longer.
    try_now: bool,
}

impl Inner {
    /// Queues the songs and episodes that aren't saved, queued or downloading
    /// yet, in order, and returns them as the page should list them. Asked for
    /// by hand, songs automatic downloads queued needn't wait for Wi-Fi, and
    /// ones that were put off are tried again.
    fn queue_new(&mut self, tracks: Vec<Track>, quality: Quality, auto: bool) -> Vec<Item> {
        // Built once, so queueing a long playlist doesn't search for each song.
        let mut known: HashSet<String> = self
            .saved
            .iter()
            .map(|s| s.track.id.clone())
            .chain(self.queue.iter().map(|j| j.track.id.clone()))
            .chain(self.active.iter().map(|a| a.track.id.clone()))
            .collect();
        let mut queued = Vec::new();
        if !auto && (self.active_auto || self.queue.iter().any(|j| j.auto || j.put_off.is_some())) {
            let asked: HashSet<&str> = tracks.iter().map(|t| t.id.as_str()).collect();
            let active = self.active.iter().find(|a| asked.contains(a.track.id.as_str()) && !self.cancelled.contains(&a.track.id));
            if let Some(active) = active.filter(|_| self.active_auto) {
                queued.push(active.clone());
                self.active_auto = false;
            }
            for job in self.queue.iter_mut().filter(|j| (j.auto || j.put_off.is_some()) && asked.contains(j.track.id.as_str())) {
                job.auto = false;
                if job.put_off.take().is_some() {
                    job.tries = 0;
                    self.try_now = true;
                }
                queued.push(Item::queued(job));
            }
        }
        for track in tracks {
            if file_name(&track).is_none() || !known.insert(track.id.clone()) {
                continue;
            }
            self.cancelled.remove(&track.id);
            queued.push(Item::new(track.clone(), "queued"));
            self.queue.push_back(Job::new(track, quality, auto));
        }
        queued
    }

    /// Takes the first song that may download on this connection; only
    /// episodes while YouTube is left alone.
    fn take_next(&mut self, unmetered: bool, youtube: bool) -> Option<Job> {
        let allowed = |j: &Job| {
            j.put_off.is_none() && (!j.auto || unmetered || self.auto_on_data) && (youtube || video_id(&j.track).is_none())
        };
        let i = self.queue.iter().position(allowed)?;
        let job = self.queue.remove(i)?;
        self.active = Some(Item { state: "downloading", ..Item::queued(&job) });
        self.active_auto = job.auto;
        Some(job)
    }

    /// How many are still to be tried.
    fn left(&self) -> usize {
        self.queue.iter().filter(|j| j.put_off.is_none()).count()
    }
}

/// Where both are needed, the database is locked before `inner`.
pub struct Downloads {
    dir: PathBuf,
    inner: Mutex<Inner>,
    wake: Notify,
    report: watch::Sender<Report>,
}

fn video_id(track: &Track) -> Option<&str> {
    track.id.strip_prefix("yt:").filter(|id| media::valid_video_id(id))
}

fn episode_id(track: &Track) -> Option<&str> {
    track.id.strip_prefix("pod:").filter(|id| podcasts::valid_id(id))
}

/// The name of a track's file, without its extension; `None` when it can't be downloaded.
fn file_name(track: &Track) -> Option<String> {
    episode_id(track).map(|id| format!("pod-{id}")).or_else(|| video_id(track).map(str::to_string))
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "audio/webm" => "webm",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        _ => "m4a",
    }
}

impl Downloads {
    /// Picks up finished downloads from the database, and the ones still
    /// waiting. Rows whose file has gone missing are returned so the caller
    /// can drop them.
    pub fn new(dir: PathBuf, rows: Vec<db::Download>, waiting: Vec<db::QueuedDownload>) -> (Self, Vec<String>) {
        let _ = std::fs::create_dir_all(&dir);
        let (saved, missing) = Self::load(&dir, rows);
        let mut inner = Inner { saved, ..Default::default() };
        let mut parts = HashSet::new();
        for q in waiting {
            if inner.queue_new(vec![q.track], q.quality, q.auto).is_empty() {
                continue;
            }
            let job = inner.queue.back_mut().unwrap();
            let Some((total, mime)) = q.part.and_then(|(total, mime)| Some((total, media::audio_mime(&mime)?))) else { continue };
            let part = part_file(&dir, &job.track);
            if let Ok(meta) = std::fs::metadata(&part) {
                job.part = Some(Part { total, mime });
                job.done = meta.len().min(total);
                parts.insert(part);
            }
        }
        // Leftovers of downloads that aren't waiting any more.
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.path().extension().is_some_and(|x| x == "part") && !parts.contains(&e.path()) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        (Self { dir, inner: Mutex::new(inner), wake: Notify::new(), report: watch::Sender::new(Report::default()) }, missing)
    }

    fn load(dir: &Path, rows: Vec<db::Download>) -> (Vec<Saved>, Vec<String>) {
        let mut missing = Vec::new();
        let mut saved = Vec::new();
        for row in rows {
            let path = dir.join(&row.file);
            if path.is_file() {
                saved.push(Saved { track: row.track, path, size: row.size });
            } else {
                missing.push(row.track.id);
            }
        }
        (saved, missing)
    }

    /// Takes over the finished downloads of a restored database. Like at
    /// startup, rows whose file isn't on this PC are returned for removal.
    pub fn reload(&self, rows: Vec<db::Download>) -> Vec<String> {
        let (saved, missing) = Self::load(&self.dir, rows);
        let mut inner = self.inner.lock().unwrap();
        let there: HashSet<&str> = saved.iter().map(|s| s.track.id.as_str()).collect();
        inner.queue.retain(|j| !there.contains(j.track.id.as_str()));
        inner.saved = saved;
        missing
    }

    /// Where a downloaded YouTube video is on disk.
    pub fn path(&self, video_id: &str) -> Option<PathBuf> {
        let inner = self.inner.lock().unwrap();
        inner
            .saved
            .iter()
            .find(|s| s.track.id.strip_prefix("yt:") == Some(video_id))
            .map(|s| s.path.clone())
    }

    /// Where a downloaded song or episode is on disk, by its track id.
    pub fn path_of(&self, id: &str) -> Option<PathBuf> {
        let inner = self.inner.lock().unwrap();
        inner.saved.iter().find(|s| s.track.id == id).map(|s| s.path.clone())
    }

    /// Covers of downloaded songs, which the cover cache must keep.
    pub fn covers(&self) -> Vec<String> {
        let inner = self.inner.lock().unwrap();
        inner
            .saved
            .iter()
            .filter_map(|s| s.track.thumbnail.clone())
            .filter(|t| t.starts_with("https://"))
            .collect()
    }

    /// Everything, for the Downloads page: the active one, the queue, then
    /// finished downloads.
    pub fn list(&self) -> Vec<Item> {
        let inner = self.inner.lock().unwrap();
        let queued = inner.queue.iter().map(Item::queued);
        let saved = inner.saved.iter().map(|s| Item {
            done: s.size,
            total: Some(s.size),
            ..Item::new(s.track.clone(), "done")
        });
        inner.active.clone().into_iter().chain(queued).chain(saved).collect()
    }

    /// What the waiting songs are waiting for, besides their turn.
    pub fn waiting(&self) -> Option<Waiting> {
        self.inner.lock().unwrap().waiting
    }

    /// Whether automatic downloads may use mobile data.
    pub fn set_auto_on_data(&self, on: bool) {
        self.inner.lock().unwrap().auto_on_data = on;
        self.wake.notify_one();
    }

    /// Queues YouTube songs and podcast episodes that aren't saved or queued
    /// yet. Returns how many.
    pub fn add(&self, app: &AppHandle, tracks: Vec<Track>, quality: Quality, auto: bool) -> usize {
        let state = app.state::<AppState>();
        let conn = state.db.lock().unwrap();
        let mut inner = self.inner.lock().unwrap();
        let queued = inner.queue_new(tracks, quality, auto);
        let added = queued.len();
        // One event for the lot (Download all can queue hundreds), sent before
        // the worker can take the first, so the page sees them in order.
        if added > 0 {
            // The active one may just have ended, so it's never put back in.
            let (active, waiting): (Vec<&Item>, Vec<&Item>) = queued.iter().partition(|i| i.state == "downloading");
            let saved = db::queue_downloads(&conn, waiting.iter().map(|i| &i.track), quality, auto)
                .and_then(|()| active.iter().try_for_each(|i| db::download_by_hand(&conn, &i.track.id)));
            if let Err(e) = saved {
                // They still download, unless the app closes first.
                eprintln!("couldn't save the download queue: {e}");
            }
            let _ = app.emit("downloads-changed", &queued);
        }
        drop(inner);
        drop(conn);
        if added > 0 {
            self.wake.notify_one();
        }
        added
    }

    /// Cancels a queued or running download, or deletes a finished one.
    pub fn remove(&self, app: &AppHandle, id: &str) -> Result<(), String> {
        let state = app.state::<AppState>();
        let conn = state.db.lock().unwrap();
        let mut inner = self.inner.lock().unwrap();
        if let Some(i) = inner.queue.iter().position(|j| j.track.id == id) {
            let job = inner.queue.remove(i).unwrap();
            self.forget(&conn, &job.track);
            let _ = app.emit("download", Item::new(job.track, "removed"));
            self.wake.notify_one();
        } else if inner.active.as_ref().is_some_and(|a| a.track.id == id) {
            // The worker notices between chunks and cleans up.
            inner.cancelled.insert(id.to_string());
        } else if let Some(i) = inner.saved.iter().position(|s| s.track.id == id) {
            let saved = inner.saved.remove(i);
            drop(inner);
            db::remove_download(&conn, id).map_err(|e| e.to_string())?;
            // If it is playing right now, playback carries on from YouTube.
            let _ = std::fs::remove_file(&saved.path);
            let _ = app.emit("download", Item::new(saved.track, "removed"));
        }
        Ok(())
    }

    /// Cancels every download that hasn't finished: the notification's Cancel.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn cancel_all(&self, app: &AppHandle) {
        let state = app.state::<AppState>();
        let conn = state.db.lock().unwrap();
        let mut inner = self.inner.lock().unwrap();
        if let Some(id) = inner.active.as_ref().map(|a| a.track.id.clone()) {
            inner.cancelled.insert(id);
        }
        let removed: Vec<Item> = inner.queue.drain(..).map(|j| Item::new(j.track, "removed")).collect();
        let _ = db::clear_download_queue(&conn);
        for item in &removed {
            let _ = std::fs::remove_file(part_file(&self.dir, &item.track));
        }
        let _ = app.emit("downloads-changed", &removed);
        self.wake.notify_one();
    }

    /// Drops what is kept of a download that won't be finished.
    fn forget(&self, conn: &rusqlite::Connection, track: &Track) {
        let _ = db::unqueue_download(conn, &track.id);
        let _ = std::fs::remove_file(part_file(&self.dir, track));
    }

    fn is_cancelled(&self, id: &str) -> bool {
        self.inner.lock().unwrap().cancelled.contains(id)
    }

    fn progress(&self, app: &AppHandle, done: u64, total: u64) {
        let mut inner = self.inner.lock().unwrap();
        let waiting = inner.left();
        if let Some(active) = inner.active.as_mut() {
            active.done = done;
            active.total = Some(total);
            let _ = app.emit("download", active.clone());
        }
        drop(inner);
        self.report.send_modify(|r| {
            r.percent = (done * 100).checked_div(total).map_or(-1, |p| p.min(100) as i32);
            r.waiting = waiting;
        });
    }

    /// Tells the page what the waiting songs are waiting for, when it changes.
    fn hold(&self, app: &AppHandle, waiting: Option<Waiting>) {
        let mut inner = self.inner.lock().unwrap();
        if inner.waiting != waiting {
            inner.waiting = waiting;
            let _ = app.emit("downloads-waiting", waiting);
        }
    }

    /// Puts a download that was interrupted back in line, first or `last`.
    /// False when it was cancelled meanwhile.
    fn requeue(&self, app: &AppHandle, mut job: Job, last: bool) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.cancelled.contains(&job.track.id) {
            return false;
        }
        inner.active = None;
        job.auto = inner.active_auto;
        let _ = app.emit("download", Item::queued(&job));
        if last {
            inner.queue.push_back(job);
        } else {
            inner.queue.push_front(job);
        }
        true
    }

    /// Keeps a download that won't work for now, for when the app next starts.
    /// False when it was cancelled meanwhile.
    fn put_off(&self, app: &AppHandle, mut job: Job, error: String) -> bool {
        eprintln!("download of {} put off: {error}", job.track.id);
        job.put_off = Some(error);
        self.requeue(app, job, true)
    }

    /// Waits before the next try at `id`, or until it's no longer the next.
    async fn back_off(&self, id: &str, wait: Duration) {
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let next = self.inner.lock().unwrap().queue.front().is_some_and(|j| j.track.id == id);
            if left.is_zero() || !next {
                return;
            }
            let _ = tokio::time::timeout(left, self.wake.notified()).await;
        }
    }

    /// Ends the active download with `item` as its final state. Returns `true`
    /// if a completed download was kept (not cancelled while being committed).
    fn finish(&self, app: &AppHandle, item: Item, saved: Option<Saved>) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.active = None;
        let cancelled = inner.cancelled.remove(&item.track.id);
        if cancelled {
            if let Some(saved) = saved {
                drop(inner);
                let state = app.state::<AppState>();
                let _ = db::remove_download(&state.db.lock().unwrap(), &saved.track.id);
                let _ = std::fs::remove_file(&saved.path);
                let _ = app.emit("download", Item::new(saved.track, "removed"));
                return false;
            }
        }
        let kept = saved.is_some();
        if let Some(saved) = saved {
            // A backup restored meanwhile may have listed it already.
            inner.saved.retain(|s| s.track.id != saved.track.id);
            inner.saved.insert(0, saved);
        }
        let _ = app.emit("download", item);
        kept
    }

    /// The worker: runs for the life of the app, one download at a time.
    pub async fn run(app: AppHandle) {
        let state = app.state::<AppState>();
        let this = &state.downloads;
        if !this.inner.lock().unwrap().queue.is_empty() {
            tokio::time::sleep(START_DELAY).await;
        }
        let (mut finished, mut failed) = (0, 0);
        // When a song was last tried though Android says there's no connection,
        // and whether that worked: then Android is wrong about this one.
        let mut tried: Option<Instant> = None;
        let mut works = false;
        // YouTube's refusals in a row, and until when to leave it alone.
        let mut refused = 0;
        let mut quiet_until: Option<Instant> = None;
        // Since when nothing could download.
        let mut stuck: Option<Instant> = None;
        loop {
            let left = this.inner.lock().unwrap().left();
            if left == 0 {
                this.hold(&app, None);
                this.report.send_replace(Report { finished, failed, ..Default::default() });
                (finished, failed) = (0, 0);
                (stuck, tried) = (None, None);
                while this.inner.lock().unwrap().left() == 0 {
                    this.wake.notified().await;
                }
                continue;
            }
            let net = network(&app).await;
            let may_try = if net.online || works {
                tried = None;
                true
            } else {
                let due = tried.get_or_insert_with(Instant::now).elapsed() >= OFFLINE_TRY;
                if due {
                    tried = Some(Instant::now());
                }
                due
            };
            if std::mem::take(&mut this.inner.lock().unwrap().try_now) {
                (refused, quiet_until) = (0, None);
            }
            let youtube = quiet_until.is_none_or(|t| Instant::now() >= t);
            let next = if may_try { this.inner.lock().unwrap().take_next(net.unmetered, youtube) } else { None };
            let Some(mut job) = next else {
                // Not `may_try`: the odd try without a connection doesn't make one.
                let why = match (net.online || works, youtube) {
                    (false, _) => Waiting::Connection,
                    (true, false) => Waiting::Youtube,
                    (true, true) => Waiting::Wifi,
                };
                this.hold(&app, Some(why));
                let title = match why {
                    Waiting::Connection => Some("Waiting for a connection"),
                    Waiting::Youtube => Some("Waiting for YouTube"),
                    // It can take days, so it doesn't keep the app running.
                    Waiting::Wifi => None,
                };
                let title = title.filter(|_| stuck.get_or_insert_with(Instant::now).elapsed() < PATIENCE);
                if let Some(title) = title {
                    this.report.send_replace(Report { title: Some(title.into()), percent: -1, waiting: left, paused: true, finished, failed });
                } else if this.report.borrow().title.is_some() {
                    // Done for now: the notification says how it went, once.
                    this.report.send_replace(Report { finished, failed, ..Default::default() });
                    (finished, failed) = (0, 0);
                }
                let _ = tokio::time::timeout(CHECK, this.wake.notified()).await;
                continue;
            };
            this.hold(&app, None);
            let track = job.track.clone();
            let percent = job.part.as_ref().and_then(|p| (job.done * 100).checked_div(p.total)).map_or(-1, |p| p as i32);
            this.report.send_replace(Report { title: Some(track.title.clone()), percent, waiting: left - 1, paused: false, finished, failed });
            let before = job.done;
            let result = this.save(&app, &state, &mut job).await;
            if job.done > before {
                stuck = None;
            }
            let stop = match result {
                Ok(saved) => {
                    works = !net.online;
                    stuck = None;
                    if video_id(&track).is_some() {
                        (refused, quiet_until) = (0, None);
                    }
                    let size = saved.size;
                    let item = Item { done: size, total: Some(size), ..Item::new(track.clone(), "done") };
                    if this.finish(&app, item, Some(saved)) {
                        finished += 1;
                        tauri::async_runtime::spawn(save_extras(app.clone(), track));
                    }
                    continue;
                }
                Err(_) if this.is_cancelled(&track.id) => Stop::Cancelled,
                Err(stop) => stop,
            };
            let mut error = None;
            match stop {
                Stop::Cancelled => {}
                Stop::Failed(e) => error = Some(e),
                Stop::Metered => {
                    // What worked was the Wi-Fi that's gone.
                    works = false;
                    if this.requeue(&app, job, false) {
                        continue;
                    }
                }
                Stop::Fetch(e) if video_id(&track).is_some() && is_refusal(&e) => {
                    refused += 1;
                    quiet_until = Some(Instant::now() + refused_wait(refused));
                    job.tries += 1;
                    if job.tries > RETRIES.len() {
                        if this.put_off(&app, job, "YouTube requires verification.".into()) {
                            failed += 1;
                            continue;
                        }
                    } else {
                        eprintln!("download of {} refused: {e}", track.id);
                        // Some songs work when others don't, so those go first.
                        if this.requeue(&app, job, true) {
                            continue;
                        }
                    }
                }
                Stop::Fetch(e) => {
                    works = false;
                    let online = network(&app).await.online;
                    match job.again(&e, online) {
                        Some(wait) => {
                            eprintln!("download of {} interrupted: {e}", track.id);
                            if this.requeue(&app, job, false) {
                                this.back_off(&track.id, wait).await;
                                continue;
                            }
                        }
                        None if is_network(&e) => {
                            if this.put_off(&app, job, e) {
                                failed += 1;
                                continue;
                            }
                        }
                        None => error = Some(e),
                    }
                }
            }
            this.forget(&state.db.lock().unwrap(), &track);
            if let Some(error) = error {
                eprintln!("download of {} failed: {error}", track.id);
                failed += 1;
                this.finish(&app, Item { error: Some(error), ..Item::new(track, "failed") }, None);
            } else {
                this.finish(&app, Item::new(track, "removed"), None);
            }
        }
    }

    /// Stops an automatic download when Wi-Fi is gone and it may not use mobile
    /// data. Android calls a new connection offline until it has checked it, so
    /// that doesn't mean nothing would be spent.
    async fn check_data(&self, app: &AppHandle) -> Result<(), Stop> {
        let keeps_to_wifi = || {
            let inner = self.inner.lock().unwrap();
            inner.active_auto && !inner.auto_on_data
        };
        if keeps_to_wifi() && !network(app).await.unmetered && keeps_to_wifi() { Err(Stop::Metered) } else { Ok(()) }
    }

    /// Downloads one song, carrying on with what is there of it.
    async fn save(&self, app: &AppHandle, state: &AppState, job: &mut Job) -> Result<Saved, Stop> {
        let track = job.track.clone();
        let name = file_name(&track).ok_or_else(|| Stop::Failed("Only YouTube songs can be downloaded.".into()))?;
        let part = part_file(&self.dir, &track);
        let quality = job.quality;
        let known = job.part.clone();
        let cancelled = || self.is_cancelled(&track.id);
        let on_piece = |done: u64, now: &Part| {
            if job.part.as_ref() != Some(now) {
                job.part = Some(now.clone());
                let _ = db::set_download_part(&state.db.lock().unwrap(), &track.id, now.total, now.mime);
            }
            job.done = done;
            self.progress(app, done, now.total);
        };
        let (size, mime) = match episode_id(&track) {
            Some(id) => {
                let episode = podcasts::episode(&state.db.lock().unwrap(), id)
                    .ok()
                    .flatten()
                    .ok_or_else(|| Stop::Failed("This episode is no longer in its podcast.".into()))?;
                let mime = media::audio_mime(&episode.mime).unwrap_or("audio/mpeg");
                let url = episode.url.as_str();
                let fetch = |pos| async move {
                    self.check_data(app).await?;
                    episode_piece(state, url, mime, pos).await.map_err(Stop::Fetch)
                };
                fill(&part, known, fetch, cancelled, on_piece).await?
            }
            None => {
                let id = name.as_str();
                let fetch = |pos| async move {
                    self.check_data(app).await?;
                    media::fetch_youtube(state, id, quality, pos, None).await.map_err(|(_, e)| Stop::Fetch(e))
                };
                fill(&part, known, fetch, cancelled, on_piece).await?
            }
        };
        let file = format!("{name}.{}", extension(mime));
        let path = self.dir.join(&file);
        place(&part, &path, || db::add_download(&state.db.lock().unwrap(), &track, &file, size).map_err(|e| e.to_string()))
            .await
            .map_err(Stop::Failed)?;
        Ok(Saved { track, path, size })
    }
}

fn part_file(dir: &Path, track: &Track) -> PathBuf {
    dir.join(format!("{}.part", file_name(track).unwrap_or_default()))
}

/// The connection, as Android sees it.
struct Network {
    online: bool,
    unmetered: bool,
}

async fn network(app: &AppHandle) -> Network {
    #[cfg(target_os = "android")]
    {
        use tauri_plugin_cadence_android::CadenceAndroidExt;
        let handle = app.clone();
        match tauri::async_runtime::spawn_blocking(move || handle.cadence_android().network()).await {
            Ok(Ok(n)) => Network { online: n.online, unmetered: n.unmetered },
            // Not known: try, but don't spend mobile data on automatic downloads.
            _ => Network { online: true, unmetered: false },
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Network { online: true, unmetered: true }
    }
}

/// Keeps Android's download notification up to date, one update at a time
/// (only the latest counts), and acts on its Cancel button.
#[cfg(target_os = "android")]
pub async fn notify(app: AppHandle) {
    use tauri_plugin_cadence_android::{CadenceAndroidExt, DownloadStatus};
    let mut changes = app.state::<AppState>().downloads.report.subscribe();
    // What `run` said before this started counts too.
    changes.mark_changed();
    loop {
        if changes.borrow().title.is_some() {
            // While downloading, check in every second even without news,
            // so a tap on Cancel is noticed soon.
            if let Ok(Err(_)) = tokio::time::timeout(Duration::from_secs(1), changes.changed()).await {
                break;
            }
        } else if changes.changed().await.is_err() {
            break;
        }
        let r = changes.borrow_and_update().clone();
        let status = DownloadStatus {
            title: r.title,
            percent: r.percent,
            waiting: r.waiting,
            paused: r.paused,
            finished: r.finished,
            failed: r.failed,
        };
        let handle = app.clone();
        let cancel = tauri::async_runtime::spawn_blocking(move || handle.cadence_android().download_status(&status)).await;
        match cancel {
            Ok(Ok(true)) => app.state::<AppState>().downloads.cancel_all(&app),
            Ok(Err(e)) => eprintln!("download notification: {e}"),
            _ => {}
        }
    }
}

/// A piece of an episode's file, fetched as playback does.
async fn episode_piece(state: &AppState, url: &str, mime: &'static str, pos: u64) -> Result<Chunk, String> {
    const PIECE: u64 = 4 * 1024 * 1024;
    Ok(match state.episode_links.fetch(&state.http, url, pos, pos + PIECE - 1).await? {
        podcasts::Piece::Partial { body, total } => Chunk::Partial { mime, body, total },
        podcasts::Piece::Whole { body } => Chunk::Whole { mime, body },
        podcasts::Piece::PastEnd { total } => Chunk::PastEnd { total },
    })
}

/// Saves a file at `path`, a piece at a time as `fetch` gets them from a
/// position. Carries on with what is there of `known`; if the file turns out
/// to be another one by now, it starts over. `on_piece` hears how much is
/// saved, and of what. Returns the size and type.
async fn fill<F: Future<Output = Result<Chunk, Stop>>>(
    path: &Path,
    known: Option<Part>,
    fetch: impl Fn(u64) -> F,
    cancelled: impl Fn() -> bool,
    mut on_piece: impl FnMut(u64, &Part),
) -> Result<(u64, &'static str), Stop> {
    let mut file = tokio::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).await.map_err(io)?;
    let there = file.metadata().await.map_err(io)?.len();
    let mut part = known.filter(|p| there > 0 && there <= p.total);
    let mut pos = if part.is_some() { there } else { 0 };
    cut_to(&mut file, pos).await.map_err(io)?;
    let mut restarts = 0;
    loop {
        if let Some(p) = part.as_ref().filter(|p| pos >= p.total) {
            return Ok((pos, p.mime));
        }
        if cancelled() {
            return Err(Stop::Cancelled);
        }
        let chunk = fetch(pos).await?;
        if cancelled() {
            return Err(Stop::Cancelled);
        }
        let (now, body) = match chunk {
            Chunk::Partial { mime, body, total } => (Part { total, mime }, body),
            // The whole file instead of the piece asked for: it replaces what
            // was saved so far rather than following it.
            Chunk::Whole { mime, body } => {
                part = None;
                pos = 0;
                cut_to(&mut file, 0).await.map_err(io)?;
                (Part { total: body.len() as u64, mime }, body)
            }
            // We stop at the size we were told, so this is about another file.
            Chunk::PastEnd { total } => (Part { total, mime: "" }, Vec::new()),
        };
        if part.as_ref().is_some_and(|p| *p != now) {
            restarts += 1;
            if restarts > MAX_RESTARTS {
                return Err(Stop::Failed("The file kept changing while it was downloading.".into()));
            }
            part = None;
            pos = 0;
            cut_to(&mut file, 0).await.map_err(io)?;
            continue;
        }
        if body.is_empty() {
            return Err(Stop::Fetch("The server sent an empty response.".into()));
        }
        file.write_all(&body).await.map_err(io)?;
        file.flush().await.map_err(io)?;
        pos += body.len() as u64;
        on_piece(pos, &now);
        part = Some(now);
    }
}

/// Keeps the first `len` bytes, and writes on from there.
async fn cut_to(file: &mut tokio::fs::File, len: u64) -> std::io::Result<()> {
    file.set_len(len).await?;
    file.seek(std::io::SeekFrom::Start(len)).await.map(|_| ())
}

/// Moves a finished download from its `.part` file into place, then
/// records it. When either fails the file goes, so a song is never on disk
/// without being listed, nor listed without its file.
async fn place(part: &Path, path: &Path, record: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    if let Err(e) = tokio::fs::rename(part, path).await {
        let _ = tokio::fs::remove_file(part).await;
        return Err(format!("Couldn't save the file: {e}"));
    }
    record().inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// The cover and lyrics, so a downloaded song is complete offline. Runs
/// beside the queue; neither is worth failing a download over.
async fn save_extras(app: AppHandle, track: Track) {
    let state = app.state::<AppState>();
    // Episodes have no lyrics, and their artwork is the show's.
    if episode_id(&track).is_some() {
        return;
    }
    if let Some(url) = track.thumbnail.as_deref().filter(|t| t.starts_with("https://")) {
        let _ = media::cached_image(&state, url).await;
    }
    let cached = db::cached_lyrics(&state.db.lock().unwrap(), &track.id).ok().flatten();
    if cached.is_some() {
        return;
    }
    // LRCLIB is sometimes briefly unavailable; one more try.
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        if let Ok(found) = lyrics::fetch(&state.http, &track).await {
            let _ = db::store_lyrics(&state.db.lock().unwrap(), &track.id, found.as_ref());
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queueing_a_long_playlist_skips_what_is_known() {
        let mut inner = Inner::default();
        inner.saved.push(Saved { track: track("yt:saved00001"), path: PathBuf::from("x"), size: 1 });
        inner.active = Some(Item::new(track("yt:active0001"), "downloading"));
        let mut tracks: Vec<Track> = (0..1000).map(|i| track(&format!("yt:{i:011}"))).collect();
        // Doubles, songs already saved or downloading, and a local file.
        tracks.extend((0..200).map(|i| track(&format!("yt:{i:011}"))));
        tracks.push(track("yt:saved00001"));
        tracks.push(track("yt:active0001"));
        tracks.push(track("local:7"));
        let queued = inner.queue_new(tracks, Quality::Normal, false);
        assert_eq!(queued.len(), 1000);
        assert_eq!(inner.queue.len(), 1000);
        assert_eq!(queued[0].track.id, "yt:00000000000");
        assert_eq!(queued[999].track.id, "yt:00000000999");
        assert!(queued.iter().all(|i| i.state == "queued"));
        // Asking again adds nothing.
        assert!(inner.queue_new(vec![track("yt:00000000005")], Quality::Normal, false).is_empty());
    }

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: "t".into(),
            artist: "a".into(),
            album: None,
            duration: None,
            thumbnail: Some("https://i.ytimg.com/vi/x/mqdefault.jpg".into()),
            ..Default::default()
        }
    }

    #[test]
    fn startup_skips_missing_files_and_cleans_partials() {
        let dir = std::env::temp_dir().join(format!("cadence-dl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aaaaaaaaaaa.m4a"), b"x").unwrap();
        std::fs::write(dir.join("ccccccccccc.part"), b"x").unwrap();
        let rows = vec![
            db::Download { track: track("yt:aaaaaaaaaaa"), file: "aaaaaaaaaaa.m4a".into(), size: 1 },
            db::Download { track: track("yt:bbbbbbbbbbb"), file: "bbbbbbbbbbb.m4a".into(), size: 1 },
        ];
        let (downloads, missing) = Downloads::new(dir.clone(), rows, vec![]);
        assert_eq!(missing, vec!["yt:bbbbbbbbbbb".to_string()]);
        assert!(downloads.path("aaaaaaaaaaa").is_some());
        assert!(downloads.path("bbbbbbbbbbb").is_none());
        assert!(!dir.join("ccccccccccc.part").exists());
        assert_eq!(downloads.list().len(), 1);
        assert_eq!(downloads.covers().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cadence-dl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    type Outcome = Result<(u64, &'static str), Stop>;

    /// Downloads with `answers` as what the server says, one after another.
    /// Returns the outcome, what is on disk then and where each fetch began.
    fn filled(dir: &Path, known: Option<Part>, answers: Vec<Result<Chunk, String>>) -> (Outcome, Vec<u8>, Vec<u64>) {
        let part = dir.join("song.part");
        let answers = std::cell::RefCell::new(VecDeque::from(answers));
        let asked = std::cell::RefCell::new(Vec::new());
        let fetch = |pos| {
            asked.borrow_mut().push(pos);
            let answer = answers.borrow_mut().pop_front().expect("asked too often");
            async move { answer.map_err(Stop::Fetch) }
        };
        let result = tauri::async_runtime::block_on(fill(&part, known, fetch, || false, |_, _| {}));
        assert!(answers.borrow().is_empty(), "stopped too soon");
        (result, std::fs::read(&part).unwrap(), asked.into_inner())
    }

    fn piece(song: &[u8], from: usize, to: usize) -> Result<Chunk, String> {
        Ok(Chunk::Partial { mime: "audio/mp4", body: song[from..to].to_vec(), total: song.len() as u64 })
    }

    fn part(total: u64) -> Option<Part> {
        Some(Part { total, mime: "audio/mp4" })
    }

    #[test]
    fn pieces_add_up_to_the_song() {
        let dir = temp("pieces");
        let song: Vec<u8> = (0..=255).collect();
        let (result, bytes, asked) = filled(&dir, None, vec![piece(&song, 0, 100), piece(&song, 100, 256)]);
        assert_eq!((result, bytes, asked), (Ok((256, "audio/mp4")), song, vec![0, 100]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_interrupted_download_carries_on_where_it_stopped() {
        let dir = temp("resume");
        let song: Vec<u8> = (0..=255).collect();
        let lost = || Err("error sending request".to_string());
        let (result, bytes, _) = filled(&dir, None, vec![piece(&song, 0, 100), lost()]);
        assert_eq!((result, bytes.len()), (Err(Stop::Fetch("error sending request".into())), 100));
        let (result, bytes, asked) = filled(&dir, part(256), vec![piece(&song, 100, 256)]);
        assert_eq!((result, bytes, asked), (Ok((256, "audio/mp4")), song.clone(), vec![100]));
        // All of it was there already: nothing to fetch.
        assert_eq!(filled(&dir, part(256), vec![]).0, Ok((256, "audio/mp4")));
        // A file of unknown size, or longer than it should be, starts over.
        for known in [None, part(200)] {
            let (result, bytes, asked) = filled(&dir, known, vec![piece(&song, 0, 256)]);
            assert_eq!((result, bytes, asked), (Ok((256, "audio/mp4")), song.clone(), vec![0]));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pieces_of_different_files_are_never_mixed() {
        let dir = temp("mixed");
        let other: Vec<u8> = (0..200).rev().collect();
        // Another size, another type, and a shorter file than we have of it.
        let opus = Ok(Chunk::Partial { mime: "audio/webm", body: vec![1; 5], total: 256 });
        for changed in [piece(&other, 100, 200), opus, Ok(Chunk::PastEnd { total: 90 })] {
            std::fs::write(dir.join("song.part"), vec![7; 100]).unwrap();
            let (result, bytes, asked) = filled(&dir, part(256), vec![changed, piece(&other, 0, 200)]);
            assert_eq!((result, bytes, asked), (Ok((200, "audio/mp4")), other.clone(), vec![100, 0]));
        }
        // One that never settles fails instead of going round forever.
        let answers = (0..6).map(|i| Ok(Chunk::Partial { mime: "audio/mp4", body: vec![0; 5], total: 100 + i })).collect();
        std::fs::remove_file(dir.join("song.part")).unwrap();
        assert!(matches!(filled(&dir, None, answers).0, Err(Stop::Failed(_))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_whole_file_after_a_piece_replaces_it() {
        let dir = temp("whole");
        let song: Vec<u8> = (0..=255).collect();
        let whole = Ok(Chunk::Whole { mime: "audio/mp4", body: song.clone() });
        let (result, bytes, _) = filled(&dir, None, vec![piece(&song, 0, 100), whole]);
        assert_eq!(bytes, song, "the piece must not stay in front of the whole file");
        assert_eq!(result, Ok((256, "audio/mp4")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_empty_answer_is_not_a_song() {
        let dir = temp("empty");
        for answer in [Chunk::PastEnd { total: 0 }, Chunk::Whole { mime: "audio/mp4", body: vec![] }] {
            assert!(matches!(filled(&dir, None, vec![Ok(answer)]).0, Err(Stop::Fetch(_))));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_network_gets_more_tries() {
        let net = "error sending request for url (https://x/)";
        let gone = "ERROR: [youtube] abc: Video unavailable";
        let mut job = Job::new(track("yt:aaaaaaaaaaa"), Quality::Normal, false);
        assert_eq!(job.again(gone, true), None);
        for wait in RETRIES {
            assert_eq!(job.again(net, true), Some(wait));
        }
        assert_eq!(job.again(net, true), None);
        // Getting further starts the count over.
        job.done = 10;
        assert_eq!(job.again(net, true), Some(RETRIES[0]));
        // Offline, it can go on for as long as it takes.
        for _ in 0..50 {
            assert_eq!(job.again(net, false), Some(Duration::ZERO));
        }
        assert_eq!(job.again(net, true), Some(RETRIES[1]));
        // But a song that's gone doesn't hold up the rest forever.
        assert!((0..RETRIES.len() + 1).any(|_| job.again(gone, false).is_none()));
        // Once the server answered there is a connection, so those tries count.
        for answer in [
            "YouTube returned 503 Service Unavailable",
            "stream URL keeps expiring",
            "ERROR: [youtube] abc: Unable to download webpage: HTTP Error 502: Bad Gateway",
            "HTTP status server error (503 Service Unavailable) for url (https://x/)",
        ] {
            let mut job = Job::new(track("yt:aaaaaaaaaaa"), Quality::Normal, false);
            for wait in RETRIES {
                assert_eq!(job.again(answer, false), Some(wait), "{answer}");
            }
            assert_eq!(job.again(answer, false), None, "{answer}");
        }
        for error in ["<urlopen error [Errno 7] No address associated with hostname>", "YouTube returned 503 Service Unavailable", "error decoding response body"] {
            assert!(is_network(error), "{error}");
        }
    }

    #[test]
    fn automatic_downloads_wait_for_wifi_and_others_go_ahead() {
        let mut inner = Inner::default();
        inner.queue_new(vec![track("yt:aaaaaaaaaaa")], Quality::Normal, true);
        inner.queue_new(vec![track("yt:bbbbbbbbbbb")], Quality::Normal, false);
        assert_eq!(inner.take_next(false, true).unwrap().track.id, "yt:bbbbbbbbbbb");
        assert!(inner.take_next(false, true).is_none());
        inner.auto_on_data = true;
        assert_eq!(inner.take_next(false, true).unwrap().track.id, "yt:aaaaaaaaaaa");
        inner.auto_on_data = false;
        // Asked for by hand after all, it needn't wait; automatic downloads change nothing.
        inner.queue_new(vec![track("yt:ccccccccccc")], Quality::Normal, true);
        assert!(inner.queue_new(vec![track("yt:ccccccccccc")], Quality::Normal, true).is_empty());
        assert_eq!(inner.queue_new(vec![track("yt:ccccccccccc")], Quality::Normal, false).len(), 1);
        assert_eq!(inner.queue.len(), 1);
        assert_eq!(inner.take_next(false, true).unwrap().track.id, "yt:ccccccccccc");
        // The same goes for one that's downloading already, but not one being cancelled.
        inner.queue_new(vec![track("yt:ddddddddddd")], Quality::Normal, true);
        assert!(inner.take_next(true, true).unwrap().auto && inner.active_auto);
        assert!(inner.queue_new(vec![track("yt:ddddddddddd")], Quality::Normal, true).is_empty());
        inner.cancelled.insert("yt:ddddddddddd".into());
        assert!(inner.queue_new(vec![track("yt:ddddddddddd")], Quality::Normal, false).is_empty() && inner.active_auto);
        inner.cancelled.clear();
        let asked = inner.queue_new(vec![track("yt:ddddddddddd")], Quality::Normal, false);
        assert_eq!((asked.len(), asked[0].state), (1, "downloading"));
        assert!(!inner.active_auto && inner.queue.is_empty());
        assert!(inner.queue_new(vec![track("yt:ddddddddddd")], Quality::Normal, false).is_empty());
    }

    #[test]
    fn a_song_put_off_waits_until_asked_for() {
        let mut inner = Inner::default();
        inner.queue_new(vec![track("yt:aaaaaaaaaaa"), track("yt:bbbbbbbbbbb")], Quality::Normal, true);
        let mut job = inner.take_next(true, true).unwrap();
        (job.tries, job.put_off) = (6, Some("refused".into()));
        inner.active = None;
        inner.queue.push_back(job);
        // Still listed, with the reason, but the others go on without it.
        assert_eq!(Item::queued(&inner.queue[1]).error.as_deref(), Some("refused"));
        assert_eq!((inner.left(), inner.take_next(true, true).unwrap().track.id.as_str()), (1, "yt:bbbbbbbbbbb"));
        inner.active = None;
        assert!(inner.left() == 0 && inner.take_next(true, true).is_none());
        // Automatic downloads leave it at that; by hand it gets all its tries again.
        assert!(inner.queue_new(vec![track("yt:aaaaaaaaaaa")], Quality::Normal, true).is_empty() && inner.left() == 0 && !inner.try_now);
        let asked = inner.queue_new(vec![track("yt:aaaaaaaaaaa")], Quality::Normal, false);
        assert_eq!((asked.len(), asked[0].state, asked[0].error.as_deref()), (1, "queued", None));
        assert!(inner.try_now);
        let job = inner.take_next(false, true).unwrap();
        assert_eq!((job.tries, job.auto, job.put_off), (0, false, None));
    }

    #[test]
    fn youtube_is_left_alone_when_it_refuses() {
        for error in [
            "ERROR: [youtube] x: Sign in to confirm you\u{2019}re not a bot. This helps",
            "ERROR: [youtube] x: This content isn't available, try again later. The current session has been rate-limited by YouTube for up to an hour. It is recommended to use",
            "ERROR: [youtube] x: Video unavailable. YouTube is requiring a captcha challenge before playback",
            "YouTube returned 429 Too Many Requests",
        ] {
            assert!(is_refusal(error), "{error}");
        }
        for error in ["ERROR: [youtube] x: Sign in to confirm your age", "ERROR: [youtube] x: Video unavailable"] {
            assert!(!is_refusal(error), "{error}");
        }
        let waits: Vec<u64> = (1..=8).map(|n| refused_wait(n).as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 960, 1800, 1800]);
        assert_eq!(refused_wait(u32::MAX), REFUSED_WAIT_MAX);
        // Episodes don't come from YouTube, so they go on.
        let mut inner = Inner::default();
        inner.queue_new(vec![track("yt:aaaaaaaaaaa"), track("pod:0123456789abcdef0123")], Quality::Normal, false);
        assert_eq!(inner.take_next(true, false).unwrap().track.id, "pod:0123456789abcdef0123");
        assert!(inner.take_next(true, false).is_none());
    }

    #[test]
    fn a_restored_song_is_no_longer_waiting() {
        let dir = temp("reload");
        std::fs::write(dir.join("aaaaaaaaaaa.m4a"), b"x").unwrap();
        let waiting = ["yt:aaaaaaaaaaa", "yt:bbbbbbbbbbb"].map(|id| db::QueuedDownload { track: track(id), quality: Quality::Normal, auto: true, part: None });
        let (downloads, _) = Downloads::new(dir.clone(), vec![], waiting.into());
        downloads.reload(vec![db::Download { track: track("yt:aaaaaaaaaaa"), file: "aaaaaaaaaaa.m4a".into(), size: 1 }]);
        let states: Vec<_> = downloads.list().iter().map(|i| (i.track.id.clone(), i.state)).collect();
        assert_eq!(states, [("yt:bbbbbbbbbbb".to_string(), "queued"), ("yt:aaaaaaaaaaa".to_string(), "done")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn waiting_songs_are_there_again_after_a_restart() {
        let dir = temp("restart");
        let waiting = |id: &str, part: Option<(u64, String)>| db::QueuedDownload { track: track(id), quality: Quality::High, auto: false, part };
        for name in ["aaaaaaaaaaa.part", "bbbbbbbbbbb.part", "zzzzzzzzzzz.part"] {
            std::fs::write(dir.join(name), b"half").unwrap();
        }
        std::fs::write(dir.join("ccccccccccc.m4a"), b"x").unwrap();
        let rows = vec![db::Download { track: track("yt:ccccccccccc"), file: "ccccccccccc.m4a".into(), size: 1 }];
        let queue = vec![
            waiting("yt:aaaaaaaaaaa", Some((10, "audio/webm".into()))),
            // Half a file nothing is known about is no use.
            waiting("yt:bbbbbbbbbbb", None),
            // Saved already.
            waiting("yt:ccccccccccc", None),
        ];
        let (downloads, _) = Downloads::new(dir.clone(), rows, queue);
        let list = downloads.list();
        let states: Vec<_> = list.iter().map(|i| (i.track.id.as_str(), i.state, i.done, i.total)).collect();
        assert_eq!(states, [("yt:aaaaaaaaaaa", "queued", 4, Some(10)), ("yt:bbbbbbbbbbb", "queued", 0, None), ("yt:ccccccccccc", "done", 1, Some(1))]);
        assert!(dir.join("aaaaaaaaaaa.part").exists());
        assert!(!dir.join("bbbbbbbbbbb.part").exists() && !dir.join("zzzzzzzzzzz.part").exists());
        assert_eq!(downloads.inner.lock().unwrap().queue[0].quality, Quality::High);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_download_that_cant_be_recorded_leaves_no_file() {
        let dir = temp("record");
        let (part, path) = (dir.join("a.part"), dir.join("a.m4a"));
        std::fs::write(&part, b"audio").unwrap();
        let failed = tauri::async_runtime::block_on(place(&part, &path, || Err("database is locked".into())));
        assert!(failed.is_err());
        assert!(!part.exists() && !path.exists());
        // Startup then lists nothing for it, and trying again works.
        let (downloads, _) = Downloads::new(dir.clone(), vec![], vec![]);
        assert!(downloads.list().is_empty());
        std::fs::write(&part, b"audio").unwrap();
        tauri::async_runtime::block_on(place(&part, &path, || Ok(()))).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"audio");
        assert!(!part.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_interrupted_download_is_never_listed() {
        let dir = temp("interrupted");
        // Quit halfway: only the .part file exists, and no database row.
        std::fs::write(dir.join("ddddddddddd.part"), b"half").unwrap();
        let rows = vec![db::Download { track: track("yt:eeeeeeeeeee"), file: "eeeeeeeeeee.m4a".into(), size: 9 }];
        let (downloads, missing) = Downloads::new(dir.clone(), rows, vec![]);
        assert!(downloads.list().is_empty());
        assert_eq!(missing, vec!["yt:eeeeeeeeeee".to_string()]);
        assert!(downloads.path("ddddddddddd").is_none());
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "the half file is gone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_youtube_ids_are_downloadable() {
        assert_eq!(video_id(&track("yt:aaaaaaaaaaa")), Some("aaaaaaaaaaa"));
        assert_eq!(video_id(&track("yt:short")), None);
        assert_eq!(video_id(&track("local:3")), None);
        assert_eq!(extension("audio/webm"), "webm");
        assert_eq!(extension("audio/mp4"), "m4a");
    }
}
