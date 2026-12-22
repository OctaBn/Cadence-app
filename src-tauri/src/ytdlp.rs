//! Running yt-dlp, which resolves YouTube video ids into direct audio stream
//! URLs. It runs on the phone (`android`); reading its output is here.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Track;

#[cfg(target_os = "android")]
mod android;
// The computer only builds it for the tests.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub mod official;
#[cfg(not(target_os = "android"))]
mod host;

#[cfg(target_os = "android")]
pub use android::YtDlp;
#[cfg(not(target_os = "android"))]
pub use host::YtDlp;

/// Passed on every run, before the run's own arguments.
const BASE_ARGS: &[&str] = &["--no-warnings", "--ignore-config"];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub installed: bool,
    pub managed: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    /// The JavaScript runtime yt-dlp will use for YouTube, if any.
    pub js_runtime: Option<&'static str>,
    /// The official yt-dlp kept for songs the bundled copy can't read.
    pub fallback: Option<String>,
    /// Which copy answered the last lookup that worked.
    pub last_used: Option<String>,
}

/// A direct audio stream plus the request headers yt-dlp says it needs.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub mime: &'static str,
    pub size: Option<u64>,
    /// Unix timestamp (seconds) after which YouTube's CDN stops pre-roll 403s.
    pub available_at: Option<u64>,
    pub resolved_at: std::time::Instant,
    /// True when the official fallback copy answered instead of the bundled fork.
    pub from_official: bool,
}

/// Which of YouTube's audio streams to take. Playback always uses `Normal`;
/// downloads use the quality picked in Settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    /// Opus at about 160 kbps where YouTube has it.
    High,
    /// m4a/AAC at about 128 kbps, which plays in every webview Tauri uses;
    /// Opus/WebM is the fallback.
    #[default]
    Normal,
    /// About 50 to 70 kbps, to save space.
    Low,
}

impl Quality {
    fn format(self) -> &'static str {
        match self {
            Quality::High => "bestaudio",
            Quality::Normal => "bestaudio[ext=m4a]/bestaudio",
            Quality::Low => "bestaudio[abr<=80]/worstaudio",
        }
    }
}

/// The JSON a run printed, or the most useful line of its error output.
fn parse_output(success: bool, stdout: &[u8], stderr: &str) -> Result<Value, String> {
    if !success {
        let line = stderr
            .lines()
            .rev()
            .find(|l| l.contains("ERROR"))
            .unwrap_or(stderr.trim());
        return Err(line.trim().to_string());
    }
    serde_json::from_slice(stdout).map_err(|e| format!("bad yt-dlp output: {e}"))
}

impl YtDlp {
    /// `fast_client` asks YouTube's quickest player first. Without it both are
    /// asked, for when YouTube refuses the stream that one gave (Android).
    pub async fn resolve(&self, video_id: &str, quality: Quality, fast_client: bool) -> Result<Resolved, String> {
        let url = format!("https://www.youtube.com/watch?v={video_id}");
        // Only the selected audio stream has to cross the Android bridge.
        let fields = "%(.{url,http_headers,ext,filesize,available_at})j";
        let args = ["--print", fields, "--no-playlist", "-f", quality.format(), &url];
        #[cfg(target_os = "android")]
        {
            self.resolve_with_fallback(&args, fast_client).await
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = fast_client;
            let info = self.run_json(&args).await?;
            Self::parse_stream(&info)
        }
    }

    /// Tries the official copy directly once (Android only, after a fresh fork
    /// stream URL hits CDN 403). Returns `Ok(None)` when unavailable.
    pub async fn resolve_official(&self, video_id: &str, quality: Quality) -> Result<Option<Resolved>, String> {
        #[cfg(target_os = "android")]
        {
            let url = format!("https://www.youtube.com/watch?v={video_id}");
            let fields = "%(.{url,http_headers,ext,filesize,available_at})j";
            let args = ["--print", fields, "--no-playlist", "-f", quality.format(), &url];
            self.resolve_official_only(&args).await
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (video_id, quality);
            Ok(None)
        }
    }

    pub(super) fn parse_stream(info: &Value) -> Result<Resolved, String> {
        let stream_url = info["url"].as_str().filter(|url| !url.trim().is_empty()).ok_or("no stream URL in yt-dlp output")?;
        let headers = info["http_headers"]
            .as_object()
            .map(|h| {
                h.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let mime = match info["ext"].as_str() {
            Some("webm") => "audio/webm",
            Some("mp3") => "audio/mpeg",
            Some("ogg" | "opus") => "audio/ogg",
            _ => "audio/mp4",
        };
        Ok(Resolved {
            url: stream_url.to_string(),
            headers,
            mime,
            size: info["filesize"].as_u64(),
            available_at: info["available_at"]
                .as_f64()
                .filter(|t| t.is_finite() && *t > 0.0)
                .map(|t| t.ceil() as u64),
            resolved_at: std::time::Instant::now(),
            from_official: false,
        })
    }

    /// Plain YouTube search, used when the YouTube Music API is unavailable.
    pub async fn search(&self, query: &str) -> Result<Vec<Track>, String> {
        let target = format!("ytsearch25:{query}");
        let info = self.run_json(&["-J", "--flat-playlist", &target]).await?;
        let entries = info["entries"].as_array().cloned().unwrap_or_default();
        Ok(entries
            .iter()
            .filter_map(|e| {
                let id = e["id"].as_str()?;
                Some(Track {
                    id: format!("yt:{id}"),
                    title: e["title"].as_str()?.to_string(),
                    artist: e["channel"]
                        .as_str()
                        .or(e["uploader"].as_str())
                        .unwrap_or("")
                        .to_string(),
                    album: None,
                    duration: e["duration"].as_f64(),
                    thumbnail: Some(format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")),
                    ..Default::default()
                })
            })
            .collect())
    }

    /// The title and songs of a YouTube (or YouTube Music) playlist. Very long
    /// lists, like endless mixes, are cut at 500 songs.
    pub async fn playlist(&self, list_id: &str) -> Result<(String, Vec<Track>), String> {
        let url = format!("https://www.youtube.com/playlist?list={list_id}");
        let info = self
            .run_json(&["-J", "--flat-playlist", "--playlist-end", "500", &url])
            .await?;
        let title = info["title"].as_str().unwrap_or("Imported playlist").to_string();
        let tracks = info["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                let id = e["id"].as_str().filter(|id| id.len() == 11)?;
                let channel = e["channel"].as_str().or(e["uploader"].as_str()).unwrap_or("");
                Some(Track {
                    id: format!("yt:{id}"),
                    // Upload noise like "(Official Video)" helps nobody in a playlist.
                    title: crate::lyrics::clean_title(e["title"].as_str()?),
                    artist: channel.trim_end_matches(" - Topic").trim_end_matches("VEVO").to_string(),
                    duration: e["duration"].as_f64(),
                    thumbnail: Some(format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")),
                    ..Default::default()
                })
            })
            .collect();
        Ok((title, tracks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_url_triggers_fallback() {
        let err = YtDlp::parse_stream(&serde_json::json!({"url": " "})).err().unwrap();
        assert!(official::retryable(&err));
    }

    #[test]
    fn reads_selected_audio() {
        let info = serde_json::json!({
            "url": "audio", "ext": "webm", "filesize": 123,
            "http_headers": { "User-Agent": "UA" }
        });
        let audio = YtDlp::parse_stream(&info).unwrap();
        assert_eq!(audio.url, "audio");
        assert_eq!(audio.mime, "audio/webm");
        assert_eq!(audio.size, Some(123));
        assert_eq!(audio.headers, vec![("User-Agent".into(), "UA".into())]);
        let audio = YtDlp::parse_stream(&serde_json::json!({"url": "a", "ext": "m4a"})).unwrap();
        assert_eq!(audio.mime, "audio/mp4");
        assert!(audio.headers.is_empty() && audio.size.is_none());
        assert!(YtDlp::parse_stream(&serde_json::json!({})).is_err());
    }

    #[test]
    fn reads_output() {
        assert_eq!(parse_output(true, br#"{"a":1}"#, "").unwrap()["a"], 1);
        let err = "WARNING: slow\nERROR: [youtube] abc: Video unavailable\n";
        assert_eq!(parse_output(false, b"", err).unwrap_err(), "ERROR: [youtube] abc: Video unavailable");
        assert_eq!(parse_output(false, b"", "  boom \n").unwrap_err(), "boom");
        assert!(parse_output(true, b"not json", "").is_err());
    }
}
