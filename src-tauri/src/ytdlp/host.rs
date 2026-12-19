//! The computer builds Cadence only for its tests and checks; yt-dlp runs on
//! the phone (`android`). This stand-in lets the rest of the code build there.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use tauri::AppHandle;

use super::Status;

pub struct YtDlp;

impl YtDlp {
    pub fn new(_app: AppHandle, _bin_dir: PathBuf) -> Self {
        YtDlp
    }

    pub async fn status(&self) -> Status {
        Status { installed: false, managed: true, version: None, path: None, js_runtime: None }
    }

    pub fn update_due(&self) -> bool {
        false
    }

    pub fn quiet_for(&self) -> Duration {
        Duration::MAX
    }

    pub async fn update(&self, _http: &reqwest::Client) -> Result<Option<String>, String> {
        Ok(None)
    }

    pub async fn install(&self, _http: &reqwest::Client, _progress: impl FnMut(u64, Option<u64>)) -> Result<String, String> {
        Err(crate::PHONE_ONLY.into())
    }

    pub(super) async fn run_json(&self, _args: &[&str]) -> Result<Value, String> {
        Err(crate::PHONE_ONLY.into())
    }
}
