// Cadence runs on Android. The computer builds it only for its tests and
// checks, and there the code only the phone calls looks unused.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

mod backup;
mod commands;
mod db;
mod downloads;
mod importer;
mod library;
mod lyrics;
mod media;
mod podcasts;
mod share;
mod updater;
mod ytdlp;
mod ytmusic;
mod yours;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::Manager;

/// A playable item, either a YouTube video or a file in the local library.
/// `id` is prefixed with its source: `yt:<videoId>` or `local:<rowid>`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    /// YouTube Music ids for the album (`MPREb_…`) and first artist (`UC…`)
    /// pages. Missing for local files and songs saved before they existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<String>,
    /// Every artist of a song that has several, in the order `artist` names
    /// them. Empty for one artist (`artist` and `artist_id` say it all), for
    /// local files and for songs saved before this existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<TrackArtist>,
    /// Total play count label from YouTube Music (e.g. "12M plays"), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plays: Option<String>,
}

/// One of a song's artists; `id` is their YouTube Music page (`UC…`), if
/// they have one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackArtist {
    pub name: String,
    pub id: Option<String>,
}

pub struct AppState {
    pub db: Mutex<rusqlite::Connection>,
    pub db_path: PathBuf,
    pub http: reqwest::Client,
    pub ytdlp: ytdlp::YtDlp,
    pub streams: media::StreamCache,
    /// Caps background yt-dlp runs started by hovering or queue look-ahead.
    pub prefetch_slots: tokio::sync::Semaphore,
    pub image_cache: media::ImageCache,
    pub downloads: downloads::Downloads,
    /// Where podcast episodes' links lead (podcasts.rs).
    pub episode_links: podcasts::Redirects,
}

impl AppState {
    /// Photos picked as playlist covers, next to the database.
    pub fn playlist_covers(&self) -> PathBuf {
        self.db_path.with_file_name("playlist-covers")
    }

    /// A picked cover's file, if it's there (backups don't carry the photos).
    pub fn playlist_cover(&self, name: &str) -> Option<PathBuf> {
        // Only plain names; never a path out of the folder.
        let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') && !name.starts_with('.');
        let path = self.playlist_covers().join(name);
        (plain && path.is_file()).then_some(path)
    }
}

pub type CmdResult<T> = Result<T, String>;

/// What the computer's build of a phone-only command answers. Cadence runs
/// on Android; the computer builds it only for its tests and checks.
pub const PHONE_ONLY: &str = "Only on phones.";

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(target_os = "android")]
    let builder = builder.plugin(tauri_plugin_cadence_android::init());
    builder
        .register_asynchronous_uri_scheme_protocol("media", |ctx, request, responder| {
            media::handle(ctx.app_handle().clone(), request, responder);
        })
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            let db_path = data_dir.join("cadence.db");
            let conn = db::open(&db_path)?;
            let (downloads, missing) = downloads::Downloads::new(data_dir.join("downloads"), db::downloads(&conn)?, db::queued_downloads(&conn)?);
            for id in missing {
                db::remove_download(&conn, &id)?;
            }
            let http = reqwest::Client::builder()
                .user_agent(ytmusic::BROWSER_UA)
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(20))
                .build()?;
            app.manage(AppState {
                db: Mutex::new(conn),
                db_path,
                http,
                ytdlp: ytdlp::YtDlp::new(app.handle().clone(), data_dir.join("bin")),
                streams: media::StreamCache::default(),
                prefetch_slots: tokio::sync::Semaphore::new(2),
                image_cache: media::ImageCache::new(app.path().app_cache_dir()?.join("covers")),
                downloads,
                episode_links: podcasts::Redirects::default(),
            });
            let handle = app.handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                let state = handle.state::<AppState>();
                // Downloaded songs need their covers offline.
                let keep = state.downloads.covers().iter().map(|url| state.image_cache.path_for(url)).collect();
                state.image_cache.trim(&keep);
            });
            tauri::async_runtime::spawn(downloads::Downloads::run(app.handle().clone()));
            #[cfg(target_os = "android")]
            tauri::async_runtime::spawn(downloads::notify(app.handle().clone()));

            // Warm the bundled fork off the UI thread, without resolving a URL.
            #[cfg(target_os = "android")]
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let _ = handle.state::<AppState>().ytdlp.status().await;
                });
                // Keep the official yt-dlp current as the fallback, once the
                // first song has had the connection to itself.
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let state = handle.state::<AppState>();
                    state.ytdlp.keep_official_current(&state.http).await;
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::search,
            commands::search_pages,
            commands::youtube_playlist,
            commands::prefetch,
            commands::ytdlp_status,
            commands::library_tracks,
            commands::library_songs_by,
            commands::library_count,
            commands::music_import,
            commands::music_remove,
            commands::liked_list,
            commands::liked_set,
            commands::liked_set_many,
            commands::play_start,
            commands::play_time,
            commands::listening_stats,
            commands::played_ids,
            commands::lyrics,
            commands::media_state,
            commands::nav_bar_height,
            commands::app_update_check,
            commands::app_update_install,
            commands::downloads_list,
            commands::download_add,
            commands::download_remove,
            commands::downloads_waiting,
            commands::downloads_auto_data,
            commands::album,
            commands::songs,
            commands::share,
            commands::shared_link,
            commands::unmetered_network,
            commands::audio_output,
            commands::audio_output_pick,
            commands::share_image,
            commands::open_link,
            commands::artist,
            commands::explore,
            commands::mood,
            commands::recommendations,
            commands::playlists_list,
            commands::playlist_get,
            commands::playlist_create,
            commands::playlist_rename,
            commands::playlist_delete,
            commands::playlist_cover_pick,
            commands::playlist_cover_clear,
            commands::playlist_add,
            commands::playlist_set_tracks,
            commands::playlist_import,
            commands::backup_to_folder,
            commands::backup_pick,
            commands::releases_watch,
            commands::notifications_allow,
            commands::backup_peek,
            commands::backup_restore,
            commands::podcast_search,
            commands::podcast_show,
            commands::podcast_follow,
            commands::podcasts_followed,
            commands::podcast_new_episodes,
            commands::podcast_progress,
            commands::podcast_spot,
            commands::your_songs,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Cadence");
}
