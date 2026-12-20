//! The computer builds Cadence only for its tests and checks; yt-dlp runs on
//! the phone (`android`). This stand-in lets the rest of the code build there.

use std::path::PathBuf;

use serde_json::Value;
use tauri::AppHandle;

use super::Status;

pub struct YtDlp;

impl YtDlp {
    pub fn new(_app: AppHandle, _bin_dir: PathBuf) -> Self {
        YtDlp
    }

    pub async fn status(&self) -> Status {
        Status { installed: false, managed: true, version: None, path: None, js_runtime: None, fallback: None, last_used: None }
    }

    pub(super) async fn run_json(&self, _args: &[&str]) -> Result<Value, String> {
        Err(crate::PHONE_ONLY.into())
    }
}
