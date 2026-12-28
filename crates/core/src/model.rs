//! DTOs de dominio/serialización para CLI, Tauri y tests.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TagView {
    pub tag: String,
    pub assigned_by: String,
    pub reason: String,
    pub assigned_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VolumeView {
    pub id: i64,
    pub kind: String,
    pub identity: String,
    pub label: Option<String>,
    pub fs_type: Option<String>,
    pub mount_root: String,
    pub last_seen_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScannedFile {
    pub object_id: i64,
    pub rel_path: String,
    pub name: String,
    pub kind: String,
    pub is_proxy: bool,
    pub copyable: bool,
    pub size_bytes: i64,
    pub mtime_ns: i64,
    pub captured_at: String,
    pub state: String,
    /// Tag `secure-delete` de la copia de cámara (solo lectura).
    pub tag: Option<TagView>,
    /// Existe una copia local verificada registrada para este contenido.
    pub backed_up: bool,
    /// Motivo por el cual la limpieza no tocaría este objeto, si aplica.
    pub blocked: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScannedCapture {
    pub capture_key: String,
    pub capture_kind: String,
    pub captured_at: String,
    pub date: String,
    pub name: String,
    pub selectable: bool,
    pub files: Vec<ScannedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScanResult {
    pub volume: VolumeView,
    pub captures: Vec<ScannedCapture>,
    pub ignored_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LibraryItem {
    pub object_id: i64,
    pub media_id: i64,
    pub kind: String,
    pub original_name: String,
    pub rel_path: String,
    pub absolute_path: String,
    pub size_bytes: i64,
    pub blake3: String,
    pub captured_at: Option<String>,
    pub verified_at: String,
    pub capture_key: Option<String>,
    pub capture_kind: Option<String>,
    pub capture_date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JobItemView {
    pub id: i64,
    pub object_id: Option<i64>,
    pub kind: Option<String>,
    pub rel_path: Option<String>,
    pub state: String,
    pub bytes_done: i64,
    pub total_bytes: i64,
    pub error: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub metrics: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JobView {
    pub id: i64,
    #[serde(rename = "type")]
    pub job_type: String,
    pub state: String,
    pub payload: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub attempts: i64,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub metrics: Option<Value>,
    pub items: Vec<JobItemView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EventView {
    pub id: i64,
    pub at: String,
    pub kind: String,
    pub object_id: Option<i64>,
    pub media_id: Option<i64>,
    pub bytes: Option<i64>,
    pub detail: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StatsView {
    pub freed_bytes: i64,
    pub library_objects: i64,
    pub library_bytes: i64,
    pub library_media: i64,
    pub tagged_pending: i64,
    pub tagged_total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CopyOutcome {
    pub job_id: i64,
    pub state: String,
    pub copied: usize,
    pub reused: usize,
    pub skipped: usize,
    pub failed: usize,
    pub tags_assigned: usize,
    pub bytes_copied: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CleanupOutcome {
    pub job_id: Option<i64>,
    pub state: String,
    pub deleted: usize,
    pub already_absent: usize,
    pub blocked: usize,
    pub failed: usize,
    pub freed_bytes: u64,
    pub errors: Vec<String>,
}
