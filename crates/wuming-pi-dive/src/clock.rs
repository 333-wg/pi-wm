//! Six Clocks latency telemetry (local-only JSONL, zero external telemetry).
//!
//! Tracks every action across six stages matching Freefall:
//! 1. observation_ms  — capture & accessibility read
//! 2. transport_ms    — frame encoding & wire delivery
//! 3. inference_ms    — time to first command line from model
//! 4. dispatch_ms     — safety gate + input posting
//! 5. app_response_ms — time until screen/AX reflects change
//! 6. feedback_ms     — total end-to-end user-perceived latency

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionClock {
    pub ts: i64,
    pub task_id: u64,
    pub turn: u32,
    pub cmd_id: String,
    pub verb: String,
    pub mode: String,
    pub ok: bool,
    pub observation_ms: u64,
    pub transport_ms: u64,
    pub inference_ms: u64,
    pub dispatch_ms: u64,
    pub app_response_ms: u64,
    pub feedback_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClockRecorder {
    runs_dir: PathBuf,
    file_path: PathBuf,
}

impl ClockRecorder {
    pub fn new(data_dir: &Path) -> Self {
        let runs_dir = data_dir.join("pi-dive").join("runs");
        let _ = fs::create_dir_all(&runs_dir);
        let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        let file_path = runs_dir.join(format!("run-{stamp}.jsonl"));
        Self { runs_dir, file_path }
    }

    pub fn record(&self, clock: &ActionClock) {
        if let Ok(line) = serde_json::to_string(clock) {
            if let Ok(mut f) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.file_path)
            {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    pub fn runs_dir(&self) -> &Path {
        &self.runs_dir
    }

    /// Read the most recent JSONL run file and format a clean latency replay table.
    pub fn replay_latest(data_dir: &Path) -> Result<(Vec<ActionClock>, String), String> {
        let runs_dir = data_dir.join("pi-dive").join("runs");
        let mut files: Vec<PathBuf> = fs::read_dir(&runs_dir)
            .map_err(|_| "尚未找到任何 pi-dive 运行记录".to_string())?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        files.sort();
        let Some(latest) = files.pop() else {
            return Err("尚未找到任何 pi-dive 运行记录".into());
        };
        let raw = fs::read_to_string(&latest).map_err(|e| e.to_string())?;
        let mut rows = Vec::new();
        for line in raw.lines() {
            if let Ok(c) = serde_json::from_str::<ActionClock>(line) {
                rows.push(c);
            }
        }
        let mut out = String::new();
        out.push_str(&format!(
            "Pi-Dive Replay ({})\n",
            latest.file_name().unwrap_or_default().to_string_lossy()
        ));
        out.push_str("Turn | Verb       | Mode       | OK | Obs(ms) | Inf(ms) | Disp(ms) | Resp(ms) | Total(ms)\n");
        out.push_str("-----+------------+------------+----+---------+---------+----------+----------+----------\n");
        for r in &rows {
            out.push_str(&format!(
                "{:>4} | {:<10} | {:<10} | {:<2} | {:>7} | {:>7} | {:>8} | {:>8} | {:>9}\n",
                r.turn,
                r.verb,
                r.mode,
                if r.ok { "Y" } else { "N" },
                r.observation_ms,
                r.inference_ms,
                r.dispatch_ms,
                r.app_response_ms,
                r.feedback_ms
            ));
        }
        Ok((rows, out))
    }
}
