//! E2E de telemetría, log JSONL y cancelación con guardrails en `dji-core`.
//! Todo corre sobre fixtures sintéticos temporales; nunca toca la cámara real.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use dji_core::{Catalog, RunOptions, ScanResult, UsbLink};
use rusqlite::Connection;
use serde_json::Value;

const JPG1: &str = "DCIM/DJI_001/DJI_20261126092503_0001_D.JPG";
const DNG1: &str = "DCIM/DJI_001/DJI_20261126092503_0001_D.DNG";
const MP4_1: &str = "DCIM/DJI_001/DJI_20261126092504_0002_D.MP4";
const LRF1: &str = "DCIM/DJI_001/DJI_20261126092504_0002_D.LRF";

struct Fixture {
    tmp: tempfile::TempDir,
    db_path: PathBuf,
    camera: PathBuf,
    library: PathBuf,
    logs: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("catalog.sqlite3");
        let camera = tmp.path().join("camera");
        let library = tmp.path().join("library");
        let logs = tmp.path().join("logs");
        fs::create_dir_all(&camera).unwrap();
        fs::create_dir_all(&library).unwrap();
        Self {
            tmp,
            db_path,
            camera,
            library,
            logs,
        }
    }

    fn catalog(&self) -> Catalog {
        Catalog::open(&self.db_path).unwrap()
    }

    fn write_camera(&self, rel: &str, data: &[u8]) -> PathBuf {
        let path = self.camera.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }

    fn write_camera_sparse(&self, rel: &str, len: u64) -> PathBuf {
        let path = self.camera.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = File::create(&path).unwrap();
        file.set_len(len).unwrap();
        path
    }

    fn options(&self, trigger: &str) -> RunOptions {
        RunOptions::manual()
            .with_trigger(trigger)
            .with_device(Some("/dev/sdc1"))
            .with_usb(Some(UsbLink {
                speed_mbps: Some(480.0),
                version: Some("2.10".to_string()),
                product: Some("OsmoPocket4-TEST".to_string()),
            }))
            .with_log_dir(Some(self.logs.clone()))
    }
}

fn scan(cat: &mut Catalog, root: &Path) -> ScanResult {
    cat.scan_source(root, None, Some("CámaraTest"), Some("exfat"))
        .unwrap()
}

fn object_id(scanned: &ScanResult, rel: &str) -> i64 {
    scanned
        .captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .find(|file| file.rel_path == rel)
        .unwrap_or_else(|| panic!("no se encontró {rel}"))
        .object_id
}

fn tag_count(db_path: &Path) -> i64 {
    let conn = Connection::open(db_path).unwrap();
    conn.query_row("SELECT COUNT(*) FROM object_tags", [], |row| row.get(0))
        .unwrap()
}

fn regular_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                walk(&entry.path(), out);
            } else {
                out.push(entry.path());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

fn no_temp_files(root: &Path) -> bool {
    regular_files(root).iter().all(|path| {
        !path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".dji-tmp-")
    })
}

fn read_log_events(logs: &Path) -> Vec<Value> {
    let mut events = Vec::new();
    let Ok(entries) = fs::read_dir(logs) else {
        return events;
    };
    for entry in entries.flatten() {
        if entry.path().extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let content = fs::read_to_string(entry.path()).unwrap();
        for line in content.lines() {
            events.push(serde_json::from_str::<Value>(line).unwrap());
        }
    }
    events
}

fn wait_for_copy_job_done_items(db_path: &Path, minimum: i64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(conn) = Connection::open(db_path) {
            let _ = conn.busy_timeout(Duration::from_millis(200));
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM job_items WHERE state = 'done'
                     AND job_id = (SELECT MAX(id) FROM jobs WHERE type = 'copy')",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            if count >= minimum {
                return true;
            }
        }
        thread::sleep(Duration::from_millis(1));
    }
    false
}

#[test]
fn copy_y_cleanup_persisten_metricas_por_job_y_por_item_y_log_jsonl() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    fx.write_camera(DNG1, b"dng-main-data");
    fx.write_camera(MP4_1, b"mp4-main-video");
    fx.write_camera(LRF1, b"lrf-proxy");

    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera);
    let ids: Vec<i64> = [JPG1, DNG1, MP4_1]
        .iter()
        .map(|rel| object_id(&scanned, rel))
        .collect();
    let copy = cat
        .copy_objects_with_options(
            &ids,
            &fx.library,
            &AtomicBool::new(false),
            &fx.options("manual"),
        )
        .unwrap();
    assert_eq!(copy.state, "done");
    assert_eq!(copy.copied, 3);

    let job = cat.job(copy.job_id).unwrap().unwrap();
    let metrics = job.metrics.as_ref().expect("jobs.metrics de copia");
    assert_eq!(metrics["trigger"], "manual");
    assert_eq!(metrics["usb"]["speedMbps"], 480.0);
    assert_eq!(metrics["usb"]["product"], "OsmoPocket4-TEST");
    assert_eq!(metrics["itemCounts"]["copied"], 3);
    assert_eq!(metrics["bytesTotal"], 36);
    assert_eq!(metrics["bytesVerified"], 36);
    assert!(metrics["elapsedMs"].is_u64());
    for phase in ["copy", "fsync", "verify", "publish", "db"] {
        assert!(metrics["phasesMs"][phase].is_u64(), "falta fase {phase}");
    }
    assert!(metrics["avgBps"].is_u64());
    let slowest = metrics["slowestItems"].as_array().unwrap();
    assert!(!slowest.is_empty() && slowest.len() <= 5);
    assert!(slowest[0]["relPath"].is_string());
    assert!(slowest[0]["wallMs"].is_u64());
    assert!(!metrics["samples"].as_array().unwrap().is_empty());
    assert!(metrics["cancelAckMs"].is_null());
    assert_eq!(job.items.len(), 3);
    for item in &job.items {
        assert!(item.started_at.is_some());
        assert!(item.finished_at.is_some());
        let item_metrics = item.metrics.as_ref().expect("metrics por ítem");
        for field in [
            "wallMs",
            "copyMs",
            "fsyncMs",
            "verifyMs",
            "publishMs",
            "dbMs",
            "bytes",
            "bps",
        ] {
            assert!(item_metrics[field].is_u64(), "falta {field} en item");
        }
        assert!(item_metrics["bytes"].as_u64().unwrap() > 0);
    }

    // Cleanup con opciones y log.
    let cleanup = cat
        .cleanup_volume_with_options(
            scanned.volume.id,
            &AtomicBool::new(false),
            &fx.options("auto"),
        )
        .unwrap();
    assert_eq!(cleanup.state, "done");
    assert_eq!(cleanup.deleted, 4, "JPG, DNG, MP4 y LRF");
    let cleanup_job = cat.job(cleanup.job_id.unwrap()).unwrap().unwrap();
    let cmetrics = cleanup_job
        .metrics
        .as_ref()
        .expect("jobs.metrics de limpieza");
    assert_eq!(cmetrics["trigger"], "auto");
    assert_eq!(cmetrics["itemCounts"]["deleted"], 4);
    assert_eq!(cmetrics["bytesVerified"], cleanup.freed_bytes);
    for phase in ["validate", "backingVerify", "unlink", "db"] {
        assert!(cmetrics["phasesMs"][phase].is_u64(), "falta fase {phase}");
    }
    assert!(!cmetrics["slowestItems"].as_array().unwrap().is_empty());
    for item in &cleanup_job.items {
        let m = item.metrics.as_ref().expect("metrics por ítem de limpieza");
        for field in [
            "wallMs",
            "validateMs",
            "backingVerifyMs",
            "unlinkMs",
            "dbMs",
            "bytes",
            "bps",
        ] {
            assert!(m[field].is_u64(), "falta {field}");
        }
    }

    // Log JSONL: eventos de job e ítems, nunca por chunk.
    let events = read_log_events(&fx.logs);
    let names: Vec<&str> = events.iter().filter_map(|e| e["event"].as_str()).collect();
    assert!(names.contains(&"job_started"));
    assert!(names.contains(&"item_finished"));
    assert!(names.contains(&"job_finished"));
    assert_eq!(
        names.iter().filter(|name| **name == "job_started").count(),
        2,
        "un job_started por copia y limpieza"
    );
    let finished: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "job_finished")
        .collect();
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[0]["kind"], "copy");
    assert_eq!(finished[1]["kind"], "cleanup");
    assert!(finished[0]["metrics"]["elapsedMs"].is_u64());

    // Las métricas finales por ítem en DB coinciden con las del log (incluyen el commit real).
    for (job_id, items) in [(&job, &job.items), (&cleanup_job, &cleanup_job.items)] {
        for item in items.iter() {
            let rel = item.rel_path.as_deref().unwrap();
            let state = if job_id.job_type == "cleanup" {
                "deleted"
            } else {
                "copied"
            };
            let logged = events
                .iter()
                .find(|e| {
                    e["event"] == "item_finished"
                        && e["jobId"] == job_id.id
                        && e["relPath"] == rel
                        && e["state"] == state
                })
                .unwrap_or_else(|| panic!("falta item_finished de {rel}"));
            let db_metrics = item.metrics.as_ref().expect("métricas por ítem en DB");
            assert_eq!(db_metrics["wallMs"], logged["metrics"]["wallMs"], "{rel}");
            assert_eq!(db_metrics["dbMs"], logged["metrics"]["dbMs"], "{rel}");
            assert_eq!(db_metrics["bps"], logged["metrics"]["bps"], "{rel}");
        }
    }
}

#[test]
fn fallo_de_log_no_rompe_copia_ni_tags() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    // log_dir apunta a un archivo: no se puede crear el directorio de logs.
    let not_a_dir = fx.tmp.path().join("soy-archivo");
    fs::write(&not_a_dir, b"x").unwrap();
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera);
    let id = object_id(&scanned, JPG1);
    let options = fx.options("manual").with_log_dir(Some(not_a_dir));
    let outcome = cat
        .copy_objects_with_options(&[id], &fx.library, &AtomicBool::new(false), &options)
        .unwrap();
    assert_eq!(outcome.state, "done");
    assert_eq!(outcome.copied, 1);
    assert_eq!(outcome.tags_assigned, 1);
    assert_eq!(tag_count(&fx.db_path), 1);
    assert_eq!(regular_files(&fx.library).len(), 1);
    assert!(no_temp_files(&fx.library));
    assert!(cat.job(outcome.job_id).unwrap().unwrap().metrics.is_some());
}

#[test]
fn cancel_preset_en_copy_no_deja_tags_archivos_ni_temporales() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    fx.write_camera(DNG1, b"dng-main-data");
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera);
    let ids = vec![object_id(&scanned, JPG1), object_id(&scanned, DNG1)];
    let cancel = AtomicBool::new(true);
    let outcome = cat
        .copy_objects_with_options(&ids, &fx.library, &cancel, &fx.options("manual"))
        .unwrap();
    assert_eq!(outcome.state, "cancelled");
    assert_eq!(outcome.copied, 0);
    assert_eq!(outcome.tags_assigned, 0);
    assert_eq!(tag_count(&fx.db_path), 0);
    assert!(regular_files(&fx.library).is_empty());
    assert!(no_temp_files(&fx.library));
    let job = cat.job(outcome.job_id).unwrap().unwrap();
    assert_eq!(job.state, "cancelled");
    assert_eq!(job.metrics.as_ref().unwrap()["itemCounts"]["cancelled"], 2);
    assert!(job.metrics.as_ref().unwrap()["cancelRequestedAt"].is_string());
    assert!(job.metrics.as_ref().unwrap()["cancelAckMs"].is_u64());
    for item in &job.items {
        assert_eq!(item.state, "cancelled");
        assert!(
            item.metrics.is_none(),
            "ítem nunca iniciado no tiene métricas"
        );
    }
    // Evento de auditoría de cancelación reconocida.
    let events = cat.events(100).unwrap();
    assert!(events.iter().any(|event| {
        event.kind == "cancel_acknowledged"
            && event.detail.as_ref().unwrap()["jobId"] == outcome.job_id
    }));
    // No se creó copia local ni tag; un reintento sin cancelar funciona.
    let retry = cat
        .copy_objects_with_options(
            &ids,
            &fx.library,
            &AtomicBool::new(false),
            &fx.options("manual"),
        )
        .unwrap();
    assert_eq!(retry.state, "done");
    assert_eq!(retry.copied, 2);
}

#[test]
fn cancel_en_copia_grande_no_publica_ni_taggea_y_reintento_funciona() {
    let fx = Fixture::new();
    let huge = 192 * 1024 * 1024u64;
    fx.write_camera_sparse(MP4_1, huge);
    fx.write_camera(LRF1, b"lrf-proxy");
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera);
    let id = object_id(&scanned, MP4_1);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let db_path = fx.db_path.clone();
    // Cancela cuando el ítem ya copió todos sus bytes (etapa fsync/verify/pre-publish).
    let watcher = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(conn) = Connection::open(&db_path) {
                let _ = conn.busy_timeout(Duration::from_millis(100));
                let done: i64 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(bytes_done), 0) FROM job_items
                         WHERE job_id = (SELECT MAX(id) FROM jobs WHERE type = 'copy')",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap_or(0);
                if done >= huge as i64 {
                    flag.store(true, Ordering::SeqCst);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
    });
    let outcome = cat
        .copy_objects_with_options(&[id], &fx.library, &cancel, &fx.options("manual"))
        .unwrap();
    watcher.join().unwrap();
    assert!(cancel.load(Ordering::SeqCst), "no llegó a cancelarse");
    assert_eq!(outcome.state, "cancelled");
    assert_eq!(
        outcome.copied, 0,
        "no debe publicar si se canceló antes de publicar"
    );
    assert_eq!(outcome.tags_assigned, 0);
    assert_eq!(tag_count(&fx.db_path), 0);
    assert!(
        regular_files(&fx.library).is_empty(),
        "no debe quedar archivo final ni temporal"
    );
    assert!(no_temp_files(&fx.library));
    let job = cat.job(outcome.job_id).unwrap().unwrap();
    assert_eq!(job.state, "cancelled");
    assert_eq!(job.items[0].state, "cancelled");
    let item_metrics = job.items[0]
        .metrics
        .as_ref()
        .expect("métricas parciales del cancelado");
    assert!(item_metrics["copyMs"].is_u64());
    assert!(job.metrics.as_ref().unwrap()["itemCounts"]["cancelled"] == 1);
    assert!(job.metrics.as_ref().unwrap()["cancelAckMs"].is_u64());

    // Reintento: completa, verifica y taggea MP4 + LRF.
    let retry = cat
        .copy_objects(&[id], &fx.library, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(retry.state, "done");
    assert_eq!(retry.copied, 1);
    assert_eq!(retry.tags_assigned, 2);
    assert_eq!(tag_count(&fx.db_path), 2);
}

#[test]
fn cancel_entre_items_conserva_lo_verificado_y_corta_el_resto() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    let huge = 128 * 1024 * 1024u64;
    fx.write_camera_sparse(DNG1, huge);
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera);
    let ids = vec![object_id(&scanned, JPG1), object_id(&scanned, DNG1)];
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let db_path = fx.db_path.clone();
    let watcher = thread::spawn(move || {
        if wait_for_copy_job_done_items(&db_path, 1, Duration::from_secs(20)) {
            flag.store(true, Ordering::SeqCst);
        }
    });
    let outcome = cat
        .copy_objects_with_options(&ids, &fx.library, &cancel, &fx.options("manual"))
        .unwrap();
    watcher.join().unwrap();
    assert!(cancel.load(Ordering::SeqCst));
    assert_eq!(outcome.state, "cancelled");
    assert!(
        outcome.copied >= 1,
        "el primer ítem ya estaba publicado y debe quedar"
    );
    assert_eq!(outcome.copied + outcome.failed, 1);
    assert_eq!(outcome.tags_assigned, 1);
    let job = cat.job(outcome.job_id).unwrap().unwrap();
    assert_eq!(job.items[0].state, "done");
    assert_eq!(job.items[1].state, "cancelled");
    assert_eq!(job.metrics.as_ref().unwrap()["itemCounts"]["copied"], 1);
    assert_eq!(job.metrics.as_ref().unwrap()["itemCounts"]["cancelled"], 1);
    let after = scan(&mut cat, &fx.camera);
    let jpg_file = after
        .captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .find(|file| file.rel_path == JPG1)
        .unwrap();
    assert!(
        jpg_file.tag.is_some(),
        "lo ya verificado debe quedar taggeado"
    );
    let dng_file = after
        .captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .find(|file| file.rel_path == DNG1)
        .unwrap();
    assert!(dng_file.tag.is_none(), "el ítem cancelado no se taggea");
    assert!(!dng_file.backed_up);
}

#[test]
fn cancel_preset_en_limpieza_no_borra_nada_y_deja_tags_pendientes() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    fx.write_camera(DNG1, b"dng-main-data");
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera);
    let ids = vec![object_id(&scanned, JPG1), object_id(&scanned, DNG1)];
    cat.copy_objects(&ids, &fx.library, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(tag_count(&fx.db_path), 2);
    let cancel = AtomicBool::new(true);
    let outcome = cat
        .cleanup_volume_with_options(scanned.volume.id, &cancel, &fx.options("manual"))
        .unwrap();
    assert_eq!(outcome.state, "cancelled");
    assert_eq!(outcome.deleted, 0);
    assert!(fx.camera.join(JPG1).exists());
    assert!(fx.camera.join(DNG1).exists());
    assert_eq!(tag_count(&fx.db_path), 2);
    let job = cat.job(outcome.job_id.unwrap()).unwrap().unwrap();
    assert_eq!(job.metrics.as_ref().unwrap()["itemCounts"]["cancelled"], 2);
    assert!(job.metrics.as_ref().unwrap()["cancelAckMs"].is_u64());
    for item in &job.items {
        assert_eq!(item.state, "cancelled");
        assert!(item.metrics.is_none());
    }
    let again = cat
        .cleanup_volume_with_options(
            scanned.volume.id,
            &AtomicBool::new(false),
            &fx.options("manual"),
        )
        .unwrap();
    assert_eq!(again.deleted, 2);
    assert!(!fx.camera.join(JPG1).exists());
    assert!(!fx.camera.join(DNG1).exists());
}

#[test]
fn cancel_en_limpieza_con_archivo_largo_deja_el_resto_pendiente_y_reintenta() {
    let fx = Fixture::new();
    // Primer archivo chico (se escanea y copia primero para que su object_id
    // sea menor); segundo grande para que la cancelación llegue mientras se
    // procesa el resto.
    fx.write_camera(JPG1, b"jpeg-main");
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera);
    let jpg_id = object_id(&scanned, JPG1);
    let copy = cat
        .copy_objects(&[jpg_id], &fx.library, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(copy.state, "done");
    let huge = 192 * 1024 * 1024u64;
    fx.write_camera_sparse(DNG1, huge);
    let scanned = scan(&mut cat, &fx.camera);
    let dng_id = object_id(&scanned, DNG1);
    assert!(jpg_id < dng_id, "orden esperado de candidatos por id");
    let copy = cat
        .copy_objects(&[dng_id], &fx.library, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(copy.state, "done");
    assert_eq!(tag_count(&fx.db_path), 2);

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let db_path = fx.db_path.clone();
    let watcher = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(conn) = Connection::open(&db_path) {
                let _ = conn.busy_timeout(Duration::from_millis(100));
                let done: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM job_items WHERE state = 'done'
                         AND job_id = (SELECT MAX(id) FROM jobs WHERE type = 'cleanup')",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap_or(0);
                if done >= 1 {
                    flag.store(true, Ordering::SeqCst);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
    });
    let outcome = cat
        .cleanup_volume_with_options(scanned.volume.id, &cancel, &fx.options("manual"))
        .unwrap();
    watcher.join().unwrap();
    assert!(
        cancel.load(Ordering::SeqCst),
        "no llegó a cancelar la limpieza"
    );
    assert_eq!(outcome.state, "cancelled");
    assert_eq!(
        outcome.deleted, 1,
        "solo el primer archivo (JPG) ya borrado"
    );
    assert!(!fx.camera.join(JPG1).exists());
    assert!(fx.camera.join(DNG1).exists(), "el segundo queda pendiente");
    let job = cat.job(outcome.job_id.unwrap()).unwrap().unwrap();
    assert_eq!(job.items[0].state, "done");
    assert_eq!(job.items[1].state, "cancelled");
    assert_eq!(job.metrics.as_ref().unwrap()["itemCounts"]["deleted"], 1);
    assert_eq!(job.metrics.as_ref().unwrap()["itemCounts"]["cancelled"], 1);
    assert!(job.metrics.as_ref().unwrap()["cancelAckMs"].is_u64());
    if let Some(item2_metrics) = job.items[1].metrics.as_ref() {
        assert!(item2_metrics["validateMs"].is_u64());
        assert!(item2_metrics["backingVerifyMs"].is_u64());
        assert!(job.items[1].started_at.is_some());
        assert!(job.items[1].finished_at.is_some());
    }
    // El tag del pendiente sigue y un reintento lo limpia.
    assert_eq!(tag_count(&fx.db_path), 2);
    let retry = cat
        .cleanup_volume_with_options(
            scanned.volume.id,
            &AtomicBool::new(false),
            &fx.options("manual"),
        )
        .unwrap();
    assert_eq!(retry.state, "done");
    assert_eq!(retry.deleted, 1);
    assert!(!fx.camera.join(DNG1).exists());
}
