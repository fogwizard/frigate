use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Detection {
    pub label: String,
    pub score: f32,
    /// Normalized xyxy in [0, 1]: [x1, y1, x2, y2]
    pub xyxy: [f32; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: Uuid,
    pub camera: String,
    pub label: String,
    pub score: f32,
    pub start_time: DateTime<Utc>,
    pub end_time: Option<DateTime<Utc>>,
    pub snapshot_path: Option<String>,
    pub clip_path: Option<String>,
    /// Operator note, used by feed events (`成功` or a `失败：…` reason).
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segment {
    pub id: i64,
    pub camera: String,
    pub path: String,
    pub start_time: DateTime<Utc>,
    pub end_time: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthStatus {
    pub ok: bool,
    pub version: String,
    pub cameras: usize,
    pub infer_connected: bool,
    pub uptime_secs: u64,
    /// Current size of `paths.data_dir`, in bytes.
    #[serde(default)]
    pub data_bytes: u64,
    /// `record.max_gb`. The page shows `data_bytes` against this cap.
    #[serde(default)]
    pub max_gb: u64,
    /// `unspecified`, `open_failed`, or `connected`.
    #[serde(default = "default_feed_serial")]
    pub feed_serial: String,
    /// Seconds until the next local 07:00 feed.
    #[serde(default)]
    pub feed_in_secs: u64,
    /// 07:00–08:00 and at least one feeder still has no 成功 note.
    #[serde(default)]
    pub feed_trying: bool,
    /// Failed open writes since local midnight. Shown while `feed_trying` is set.
    #[serde(default)]
    pub feed_retries: u32,
    /// NAS backup is configured.
    #[serde(default)]
    pub backup_enabled: bool,
    /// A date directory is being written to the NAS.
    #[serde(default)]
    pub backup_running: bool,
    /// Seconds until the next backup pass. Unused while `backup_running` is set.
    #[serde(default)]
    pub backup_in_secs: u64,
}

fn default_feed_serial() -> String {
    "unspecified".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraStatus {
    pub name: String,
    pub recording: bool,
    pub detecting: bool,
    pub last_detection: Option<DateTime<Utc>>,
    /// Latest boxes for this camera, normalized xyxy. Empty when nothing is in frame.
    #[serde(default)]
    pub objects: Vec<Detection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub health: HealthStatus,
    pub cameras: Vec<CameraStatus>,
}
