//! Telemetría de jobs, log JSONL diario best-effort y opciones de ejecución.
//!
//! Nada de esto decide tags ni borrados: solo mide y registra. Un fallo al
//! escribir el log nunca interrumpe una copia o limpieza.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fsutil::now_iso;

pub const LOG_RETENTION_DAYS: i64 = 14;
pub const MAX_SAMPLES: usize = 300;
pub const MAX_SLOWEST: usize = 5;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const SAMPLE_BYTES: u64 = 64 * 1024 * 1024;

/// Info del enlace USB obtenida por `dji-device` (sysfs); `None` si no aplica.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsbLink {
    pub speed_mbps: Option<f64>,
    pub version: Option<String>,
    pub product: Option<String>,
}

/// Opciones de ejecución de copia/limpieza. Default: sin log persistente ni USB.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub trigger: String,
    pub device: Option<String>,
    pub usb: Option<UsbLink>,
    pub log_dir: Option<PathBuf>,
}

impl RunOptions {
    pub fn manual() -> Self {
        Self {
            trigger: "manual".to_string(),
            ..Self::default()
        }
    }

    pub fn with_trigger(mut self, trigger: &str) -> Self {
        self.trigger = trigger.to_string();
        self
    }

    pub fn with_device(mut self, device: Option<&str>) -> Self {
        self.device = device.map(str::to_string);
        self
    }

    pub fn with_usb(mut self, usb: Option<UsbLink>) -> Self {
        self.usb = usb;
        self
    }

    pub fn with_log_dir(mut self, log_dir: Option<PathBuf>) -> Self {
        self.log_dir = log_dir;
        self
    }

    pub(crate) fn trigger_name(&self) -> &str {
        if self.trigger.is_empty() {
            "manual"
        } else {
            &self.trigger
        }
    }
}

/// Log JSONL diario best-effort: `<dir>/YYYY-MM-DD.jsonl`.
pub struct JsonlLog {
    dir: PathBuf,
}

impl JsonlLog {
    pub fn new(dir: &Path) -> Self {
        let logger = Self {
            dir: dir.to_path_buf(),
        };
        logger.prune(LOG_RETENTION_DAYS);
        logger
    }

    pub fn path_for_today(&self) -> PathBuf {
        self.dir
            .join(format!("{}.jsonl", Local::now().format("%Y-%m-%d")))
    }

    /// Escribe una línea JSON. Cualquier error se ignora a propósito.
    pub fn log(&self, event: &str, fields: Value) {
        let mut object = match fields {
            Value::Object(map) => map,
            other => {
                let mut map = serde_json::Map::new();
                map.insert("detail".to_string(), other);
                map
            }
        };
        object.insert("ts".to_string(), Value::String(now_iso()));
        object.insert("event".to_string(), Value::String(event.to_string()));
        let line = Value::Object(object).to_string();
        let _ = self.write_line(&line);
    }

    fn write_line(&self, line: &str) -> std::io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path_for_today())?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        Ok(())
    }

    fn prune(&self, days: i64) {
        prune_logs(&self.dir, Local::now().date_naive(), days);
    }
}

/// Borra logs `YYYY-MM-DD.jsonl` más viejos que la ventana de retención.
pub fn prune_logs(dir: &Path, today: NaiveDate, days: i64) -> usize {
    if days <= 0 {
        return 0;
    }
    let Some(cutoff) = today.checked_sub_signed(chrono::Duration::days(days - 1)) else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let Ok(date) = NaiveDate::parse_from_str(stem, "%Y-%m-%d") else {
            continue;
        };
        if date < cutoff
            && entry.file_type().is_ok_and(|kind| kind.is_file())
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

/// Helper público para logs de operaciones que no son jobs (montaje, escaneo).
pub fn append_log_event(dir: &Path, event: &str, fields: Value) {
    JsonlLog::new(dir).log(event, fields);
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CopyItemMetrics {
    pub wall_ms: u64,
    pub copy_ms: u64,
    pub fsync_ms: u64,
    pub verify_ms: u64,
    pub publish_ms: u64,
    pub db_ms: u64,
    pub bytes: u64,
    pub bps: u64,
}

impl CopyItemMetrics {
    pub fn finish_bps(&mut self) {
        self.bps = rate(self.bytes, self.wall_ms);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CleanupItemMetrics {
    pub wall_ms: u64,
    pub validate_ms: u64,
    pub backing_verify_ms: u64,
    pub unlink_ms: u64,
    pub db_ms: u64,
    pub bytes: u64,
    pub bps: u64,
}

impl CleanupItemMetrics {
    pub fn finish_bps(&mut self) {
        self.bps = rate(self.bytes, self.wall_ms);
    }
}

pub fn rate(bytes: u64, ms: u64) -> u64 {
    if ms == 0 || bytes == 0 {
        return 0;
    }
    (bytes as u128 * 1000 / ms as u128).min(u64::MAX as u128) as u64
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis().min(u64::MAX as u128) as u64
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    t_ms: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SlowItem {
    object_id: i64,
    rel_path: String,
    kind: String,
    wall_ms: u64,
    bytes: u64,
    bps: u64,
}

fn push_slowest(list: &mut Vec<SlowItem>, item: SlowItem) {
    list.push(item);
    list.sort_by_key(|a| std::cmp::Reverse(a.wall_ms));
    list.truncate(MAX_SLOWEST);
}

#[derive(Debug, Default)]
struct Counts {
    copied: u64,
    reused: u64,
    skipped: u64,
    failed: u64,
    cancelled: u64,
}

impl Counts {
    fn to_json(&self) -> Value {
        json!({
            "copied": self.copied,
            "reused": self.reused,
            "skipped": self.skipped,
            "failed": self.failed,
            "cancelled": self.cancelled,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn base_metrics_json(
    elapsed_ms: u64,
    bytes_total: u64,
    bytes_verified: u64,
    avg_bps: u64,
    phases: Value,
    counts: Value,
    slowest: &[SlowItem],
    samples: &[Sample],
    usb: &Option<UsbLink>,
    trigger: &str,
    cancel_requested_at: &Option<String>,
    cancel_ack_ms: Option<u64>,
) -> Value {
    json!({
        "elapsedMs": elapsed_ms,
        "bytesTotal": bytes_total,
        "bytesVerified": bytes_verified,
        "avgBps": avg_bps,
        "phasesMs": phases,
        "itemCounts": counts,
        "slowestItems": slowest,
        "samples": samples,
        "usb": usb,
        "trigger": trigger,
        "cancelRequestedAt": cancel_requested_at,
        "cancelAckMs": cancel_ack_ms,
    })
}

pub struct CopyJobAcc {
    started: Instant,
    bytes_total: u64,
    bytes_copied: u64,
    bytes_verified: u64,
    copy_ms: u64,
    fsync_ms: u64,
    verify_ms: u64,
    publish_ms: u64,
    db_ms: u64,
    counts: Counts,
    slowest: Vec<SlowItem>,
    samples: Vec<Sample>,
    last_sample_at: Instant,
    last_sample_bytes: u64,
    base_bytes: u64,
    usb: Option<UsbLink>,
    trigger: String,
    cancel_detected_at: Option<Instant>,
    cancel_requested_at: Option<String>,
    cancel_ack_ms: Option<u64>,
}

impl CopyJobAcc {
    pub fn new(bytes_total: u64, options: &RunOptions) -> Self {
        let now = Instant::now();
        Self {
            started: now,
            bytes_total,
            bytes_copied: 0,
            bytes_verified: 0,
            copy_ms: 0,
            fsync_ms: 0,
            verify_ms: 0,
            publish_ms: 0,
            db_ms: 0,
            counts: Counts::default(),
            slowest: Vec::new(),
            samples: Vec::new(),
            last_sample_at: now,
            last_sample_bytes: 0,
            base_bytes: 0,
            usb: options.usb.clone(),
            trigger: options.trigger_name().to_string(),
            cancel_detected_at: None,
            cancel_requested_at: None,
            cancel_ack_ms: None,
        }
    }

    /// Progreso dentro del ítem actual, sumado a los bytes de ítems previos.
    pub fn sample_progress(&mut self, item_done_bytes: u64) {
        self.sample(self.base_bytes.saturating_add(item_done_bytes));
    }

    /// Progreso total del job (bytes ya procesados en ítems previos + chunk actual).
    pub fn sample(&mut self, done_bytes: u64) {
        let now = Instant::now();
        if self.samples.len() >= MAX_SAMPLES {
            return;
        }
        let since = now.duration_since(self.last_sample_at);
        let delta = done_bytes.saturating_sub(self.last_sample_bytes);
        if since >= SAMPLE_INTERVAL || delta >= SAMPLE_BYTES {
            self.samples.push(Sample {
                t_ms: elapsed_ms(self.started),
                bytes: done_bytes,
            });
            self.last_sample_at = now;
            self.last_sample_bytes = done_bytes;
        }
    }

    pub fn mark_cancel_detected(&mut self) {
        if self.cancel_detected_at.is_none() {
            self.cancel_detected_at = Some(Instant::now());
            self.cancel_requested_at = Some(now_iso());
        }
    }

    pub fn record_cancelled(&mut self) {
        self.counts.cancelled += 1;
    }

    pub fn record_item(
        &mut self,
        result: &str,
        object_id: i64,
        rel_path: &str,
        kind: &str,
        metrics: &CopyItemMetrics,
    ) {
        self.copy_ms += metrics.copy_ms;
        self.fsync_ms += metrics.fsync_ms;
        self.verify_ms += metrics.verify_ms;
        self.publish_ms += metrics.publish_ms;
        self.db_ms += metrics.db_ms;
        match result {
            "copied" => {
                self.counts.copied += 1;
                self.bytes_copied += metrics.bytes;
                self.bytes_verified += metrics.bytes;
                self.base_bytes += metrics.bytes;
                self.last_sample_bytes = self.base_bytes;
            }
            "reused" => {
                self.counts.reused += 1;
                self.bytes_verified += metrics.bytes;
                self.base_bytes += metrics.bytes;
                self.last_sample_bytes = self.base_bytes;
            }
            "skipped" => self.counts.skipped += 1,
            "cancelled" => self.counts.cancelled += 1,
            _ => self.counts.failed += 1,
        }
        push_slowest(
            &mut self.slowest,
            SlowItem {
                object_id,
                rel_path: rel_path.to_string(),
                kind: kind.to_string(),
                wall_ms: metrics.wall_ms,
                bytes: metrics.bytes,
                bps: metrics.bps,
            },
        );
    }

    pub fn finish(mut self) -> Value {
        self.sample(self.last_sample_bytes);
        if self.samples.len() < MAX_SAMPLES {
            self.samples.push(Sample {
                t_ms: elapsed_ms(self.started),
                bytes: self.last_sample_bytes,
            });
        }
        let elapsed = elapsed_ms(self.started);
        self.cancel_ack_ms = self.cancel_detected_at.map(elapsed_ms);
        base_metrics_json(
            elapsed,
            self.bytes_total,
            self.bytes_verified,
            rate(self.bytes_verified, elapsed),
            json!({
                "copy": self.copy_ms,
                "fsync": self.fsync_ms,
                "verify": self.verify_ms,
                "publish": self.publish_ms,
                "db": self.db_ms,
            }),
            self.counts.to_json(),
            &self.slowest,
            &self.samples,
            &self.usb,
            &self.trigger,
            &self.cancel_requested_at,
            self.cancel_ack_ms,
        )
    }

    pub fn copied_and_verified_bytes(&self) -> (u64, u64) {
        (self.bytes_copied, self.bytes_verified)
    }
}

#[derive(Debug, Default)]
struct CleanupCounts {
    deleted: u64,
    already_absent: u64,
    blocked: u64,
    failed: u64,
    cancelled: u64,
}

impl CleanupCounts {
    fn to_json(&self) -> Value {
        json!({
            "deleted": self.deleted,
            "alreadyAbsent": self.already_absent,
            "blocked": self.blocked,
            "failed": self.failed,
            "cancelled": self.cancelled,
        })
    }
}

pub struct CleanupJobAcc {
    started: Instant,
    bytes_total: u64,
    bytes_freed: u64,
    validate_ms: u64,
    backing_verify_ms: u64,
    unlink_ms: u64,
    db_ms: u64,
    counts: CleanupCounts,
    slowest: Vec<SlowItem>,
    samples: Vec<Sample>,
    usb: Option<UsbLink>,
    trigger: String,
    cancel_detected_at: Option<Instant>,
    cancel_requested_at: Option<String>,
}

impl CleanupJobAcc {
    pub fn new(bytes_total: u64, options: &RunOptions) -> Self {
        Self {
            started: Instant::now(),
            bytes_total,
            bytes_freed: 0,
            validate_ms: 0,
            backing_verify_ms: 0,
            unlink_ms: 0,
            db_ms: 0,
            counts: CleanupCounts::default(),
            slowest: Vec::new(),
            samples: Vec::new(),
            usb: options.usb.clone(),
            trigger: options.trigger_name().to_string(),
            cancel_detected_at: None,
            cancel_requested_at: None,
        }
    }

    pub fn mark_cancel_detected(&mut self) {
        if self.cancel_detected_at.is_none() {
            self.cancel_detected_at = Some(Instant::now());
            self.cancel_requested_at = Some(now_iso());
            self.samples.push(Sample {
                t_ms: elapsed_ms(self.started),
                bytes: self.bytes_freed,
            });
        }
    }

    pub fn record_item(
        &mut self,
        result: &str,
        object_id: i64,
        rel_path: &str,
        kind: &str,
        metrics: &CleanupItemMetrics,
    ) {
        self.validate_ms += metrics.validate_ms;
        self.backing_verify_ms += metrics.backing_verify_ms;
        self.unlink_ms += metrics.unlink_ms;
        self.db_ms += metrics.db_ms;
        match result {
            "deleted" => {
                self.counts.deleted += 1;
                self.bytes_freed += metrics.bytes;
            }
            "already_absent" => self.counts.already_absent += 1,
            "blocked" => self.counts.blocked += 1,
            "cancelled" => self.counts.cancelled += 1,
            _ => self.counts.failed += 1,
        }
        if self.samples.len() < MAX_SAMPLES {
            self.samples.push(Sample {
                t_ms: elapsed_ms(self.started),
                bytes: self.bytes_freed,
            });
        }
        push_slowest(
            &mut self.slowest,
            SlowItem {
                object_id,
                rel_path: rel_path.to_string(),
                kind: kind.to_string(),
                wall_ms: metrics.wall_ms,
                bytes: metrics.bytes,
                bps: metrics.bps,
            },
        );
    }

    pub fn finish(self) -> Value {
        let elapsed = elapsed_ms(self.started);
        let cancel_ack_ms = self.cancel_detected_at.map(elapsed_ms);
        base_metrics_json(
            elapsed,
            self.bytes_total,
            self.bytes_freed,
            rate(self.bytes_freed, elapsed),
            json!({
                "validate": self.validate_ms,
                "backingVerify": self.backing_verify_ms,
                "unlink": self.unlink_ms,
                "db": self.db_ms,
            }),
            self.counts.to_json(),
            &self.slowest,
            &self.samples,
            &self.usb,
            &self.trigger,
            &self.cancel_requested_at,
            cancel_ack_ms,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "dji-telemetry-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn jsonl_escribe_lineas_validas_y_no_falla_en_directorio_invalido() {
        let dir = temp_dir("jsonl");
        let logger = JsonlLog::new(&dir);
        logger.log("job_started", json!({"jobId": 1, "kind": "copy"}));
        logger.log("item_finished", json!({"jobId": 1, "relPath": "a.JPG"}));
        let content = fs::read_to_string(logger.path_for_today()).unwrap();
        let lines: Vec<Value> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["event"], "job_started");
        assert_eq!(lines[1]["event"], "item_finished");
        assert!(lines[0]["ts"].as_str().unwrap().contains('T'));
        fs::remove_dir_all(&dir).unwrap();

        // Un archivo normal no puede usarse como directorio: no debe entrar en pánico.
        let file = temp_dir("notadir").join("archivo");
        fs::write(&file, b"x").unwrap();
        JsonlLog::new(&file).log("job_started", json!({"jobId": 2}));
    }

    #[test]
    fn retencion_borra_solo_logs_vencidos() {
        let dir = temp_dir("retencion");
        let today = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        for name in [
            "2026-12-27.jsonl",
            "2026-12-14.jsonl",
            "2026-12-13.jsonl",
            "2026-01-01.jsonl",
            "notas.txt",
            "2026-01-02.json",
        ] {
            fs::write(dir.join(name), b"{}\n").unwrap();
        }
        let removed = prune_logs(&dir, today, 14);
        assert_eq!(removed, 2);
        assert!(dir.join("2026-12-27.jsonl").exists());
        assert!(dir.join("2026-12-14.jsonl").exists());
        assert!(!dir.join("2026-12-13.jsonl").exists());
        assert!(!dir.join("2026-01-01.jsonl").exists());
        assert!(dir.join("notas.txt").exists());
        assert!(dir.join("2026-01-02.json").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn acumulador_copy_calcula_fases_y_muestras() {
        let dir = temp_dir("acc");
        let mut opts = RunOptions::manual().with_log_dir(Some(dir.clone()));
        opts.usb = Some(UsbLink {
            speed_mbps: Some(480.0),
            version: Some("2.10".to_string()),
            product: Some("OsmoPocket4".to_string()),
        });
        let mut acc = CopyJobAcc::new(100, &opts);
        acc.sample(70);
        acc.record_item(
            "copied",
            1,
            "DCIM/DJI_001/a.JPG",
            "jpeg",
            &CopyItemMetrics {
                wall_ms: 10,
                copy_ms: 5,
                fsync_ms: 1,
                verify_ms: 2,
                publish_ms: 1,
                db_ms: 1,
                bytes: 100,
                bps: 10_000,
            },
        );
        let metrics = acc.finish();
        assert_eq!(metrics["itemCounts"]["copied"], 1);
        assert_eq!(metrics["phasesMs"]["copy"], 5);
        assert_eq!(metrics["phasesMs"]["verify"], 2);
        assert_eq!(metrics["bytesVerified"], 100);
        assert_eq!(metrics["usb"]["speedMbps"], 480.0);
        assert_eq!(metrics["trigger"], "manual");
        assert!(!metrics["samples"].as_array().unwrap().is_empty());
        assert_eq!(metrics["slowestItems"][0]["relPath"], "DCIM/DJI_001/a.JPG");
        fs::remove_dir_all(&dir).unwrap();
    }
}
