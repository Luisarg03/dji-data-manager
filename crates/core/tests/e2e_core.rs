//! Pruebas E2E del núcleo con fixtures sintéticos en directorios temporales.
//! Nada de esto toca la cámara real ni datos del usuario.

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use dji_core::{Catalog, Error, ScanResult, ScannedFile};
use rusqlite::{Connection, OptionalExtension};

const JPG1: &str = "DCIM/DJI_001/DJI_20261126092503_0001_D.JPG";
const DNG1: &str = "DCIM/DJI_001/DJI_20261126092503_0001_D.DNG";
const MP4_1: &str = "DCIM/DJI_001/DJI_20261126092504_0002_D.MP4";
const LRF1: &str = "DCIM/DJI_001/DJI_20261126092504_0002_D.LRF";
const ORPHAN_LRF: &str = "DCIM/DJI_001/DJI_20261126092505_0003_D.LRF";
const EXTRA_JPG: &str = "DCIM/DJI_001/DJI_20261126092506_0004_D.JPG";
const PANO_A: &str = "DCIM/PANORAMA/001_0010/PANO_0001.JPG";
const PANO_B: &str = "DCIM/PANORAMA/001_0011/PANO_0001.JPG";

struct Fixture {
    tmp: tempfile::TempDir,
    db_path: PathBuf,
    camera: PathBuf,
    library: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("catalog.sqlite3");
        let camera = tmp.path().join("camera");
        let library = tmp.path().join("library");
        fs::create_dir_all(&camera).unwrap();
        fs::create_dir_all(&library).unwrap();
        Self {
            tmp,
            db_path,
            camera,
            library,
        }
    }

    fn catalog(&self) -> Catalog {
        Catalog::open(&self.db_path).unwrap()
    }

    fn library_canon(&self) -> PathBuf {
        fs::canonicalize(&self.library).unwrap()
    }

    fn write_camera(&self, rel: &str, data: &[u8]) -> PathBuf {
        write_camera_at(&self.camera, rel, data)
    }
}

fn write_camera_at(root: &Path, rel: &str, data: &[u8]) -> PathBuf {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, data).unwrap();
    path
}

fn scan(cat: &mut Catalog, root: &Path, identity: Option<&str>) -> ScanResult {
    cat.scan_source(root, identity, Some("CámaraTest"), Some("exfat"))
        .unwrap()
}

fn find<'a>(scan: &'a ScanResult, rel: &str) -> &'a ScannedFile {
    scan.captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .find(|file| file.rel_path == rel)
        .unwrap_or_else(|| panic!("no se encontró {rel} en el escaneo"))
}

fn copyable_ids(scan: &ScanResult) -> Vec<i64> {
    scan.captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .filter(|file| file.copyable && file.state == "present" && file.blocked.is_none())
        .map(|file| file.object_id)
        .collect()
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

fn no_cancel() -> AtomicBool {
    AtomicBool::new(false)
}

fn set_mtime(path: &Path, secs: i64) {
    set_modified(
        path,
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64),
    );
}

fn set_modified(path: &Path, modified: SystemTime) {
    let times = fs::FileTimes::new().set_modified(modified);
    File::open(path).unwrap().set_times(times).unwrap();
}

#[test]
fn scan_agrupa_por_captura_y_ignora_lo_ajeno() {
    let fx = Fixture::new();
    let jpg = fx.write_camera(JPG1, b"jpeg-main");
    // El mtime no coincide con el nombre: debe ganar el timestamp del nombre.
    set_mtime(&jpg, 1_600_000_000);
    fx.write_camera(DNG1, b"dng-main-data");
    fx.write_camera(MP4_1, b"mp4-main-video");
    fx.write_camera(LRF1, b"lrf-proxy");
    fx.write_camera(ORPHAN_LRF, b"orphan-lrf");
    let pano_a = fx.write_camera(PANO_A, b"pano-a-data");
    let pano_b = fx.write_camera(PANO_B, b"pano-b-data");
    let pano_epoch = 1_795_000_000;
    set_mtime(&pano_a, pano_epoch);
    set_mtime(&pano_b, pano_epoch);

    // Ruido que nunca se debe registrar ni tocar.
    fx.write_camera("DCIM/OTRA/ignorado.JPG", b"otra");
    fx.write_camera("DCIM/DJI_001/nota.txt", b"nota");
    fx.write_camera("DCIM/PANORAMA/suelto.txt", b"suelto");
    fx.write_camera("MISC/THM/thumb.THM", b"thm");
    fx.write_camera("rclone_log_packages", b"log-root");
    let misc_target = fx.camera.join("MISC/THM/thumb.THM");
    symlink(&misc_target, fx.camera.join("DCIM/DJI_001/enlace.JPG")).unwrap();

    let mut cat = fx.catalog();
    let result = scan(&mut cat, &fx.camera, None);
    assert!(result.volume.identity.starts_with("path:"));
    assert_eq!(
        PathBuf::from(&result.volume.mount_root),
        fs::canonicalize(&fx.camera).unwrap()
    );
    // nota.txt + enlace.JPG (DJI_001) + suelto.txt (PANORAMA). MISC y raíz no cuentan.
    assert_eq!(result.ignored_files, 3);

    // foto JPG+DNG, video MP4+LRF, LRF huérfano y dos panoramas = 5 capturas.
    assert_eq!(result.captures.len(), 5);

    let photo_key = "dji:DJI_001/DJI_20261126092503_0001_D";
    let photo = result
        .captures
        .iter()
        .find(|c| c.capture_key == photo_key)
        .unwrap();
    assert_eq!(photo.capture_kind, "photo");
    assert_eq!(photo.captured_at, "2026-11-26T09:25:03");
    assert_eq!(photo.date, "2026-11-26");
    assert_eq!(photo.files.len(), 2);
    assert_eq!(photo.files[0].kind, "jpeg");
    assert_eq!(photo.files[1].kind, "dng");
    assert!(photo.selectable);

    let video_key = "dji:DJI_001/DJI_20261126092504_0002_D";
    let video = result
        .captures
        .iter()
        .find(|c| c.capture_key == video_key)
        .unwrap();
    assert_eq!(video.capture_kind, "video");
    assert_eq!(video.files.len(), 2);
    let mp4 = find(&result, MP4_1);
    let lrf = find(&result, LRF1);
    assert!(mp4.copyable && !mp4.is_proxy);
    assert!(!lrf.copyable && lrf.is_proxy);
    assert!(lrf.tag.is_none());
    assert!(!lrf.backed_up);

    let orphan = find(&result, ORPHAN_LRF);
    assert!(!orphan.copyable && orphan.is_proxy);
    let orphan_capture = result
        .captures
        .iter()
        .find(|c| c.files.len() == 1 && c.files[0].rel_path == ORPHAN_LRF)
        .unwrap();
    assert!(!orphan_capture.selectable);

    let pano_capture_a = result
        .captures
        .iter()
        .find(|c| c.capture_key == "pano:PANORAMA/001_0010")
        .unwrap();
    let pano_capture_b = result
        .captures
        .iter()
        .find(|c| c.capture_key == "pano:PANORAMA/001_0011")
        .unwrap();
    assert_eq!(pano_capture_a.capture_kind, "panorama");
    assert_eq!(pano_capture_b.capture_kind, "panorama");
    assert_eq!(
        pano_capture_a.captured_at,
        dji_media::captured_at_from("PANO_0001.JPG", pano_epoch)
    );
    assert_ne!(pano_capture_a.capture_key, pano_capture_b.capture_key);

    // Reescaneo idempotente: mismos IDs, sin duplicar objetos ni capturas.
    let second = scan(&mut cat, &fx.camera, None);
    assert_eq!(second.volume.id, result.volume.id);
    assert_eq!(second.captures.len(), result.captures.len());
    assert_eq!(find(&second, JPG1).object_id, find(&result, JPG1).object_id);
    assert_eq!(
        find(&second, PANO_A).object_id,
        find(&result, PANO_A).object_id
    );
}

#[test]
fn ciclo_completo_copia_verifica_tag_limpia_y_preserva_lo_no_autorizado() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    fx.write_camera(DNG1, b"dng-main-data");
    fx.write_camera(MP4_1, b"mp4-main-video");
    fx.write_camera(LRF1, b"lrf-proxy");
    fx.write_camera(ORPHAN_LRF, b"orphan-lrf");
    fx.write_camera(EXTRA_JPG, b"extra-unselected");
    let pano_a = fx.write_camera(PANO_A, b"pano-a-data");
    let pano_b = fx.write_camera(PANO_B, b"pano-b-data");
    let pano_epoch = 1_795_000_000;
    set_mtime(&pano_a, pano_epoch);
    set_mtime(&pano_b, pano_epoch);
    fx.write_camera("MISC/THM/thumb.THM", b"thm");
    fx.write_camera("rclone_log_packages", b"log-root");
    fx.write_camera("DCIM/OTRA/ajeno.JPG", b"ajeno");

    let mut cat = fx.catalog();
    let first = scan(&mut cat, &fx.camera, None);
    let pano_date = dji_media::captured_at_from("PANO_0001.JPG", pano_epoch);
    let (pano_year, pano_month) = (&pano_date[..4], &pano_date[..7]);

    let mut ids = copyable_ids(&first);
    assert_eq!(ids.len(), 6);
    let extra_id = find(&first, EXTRA_JPG).object_id;
    ids.retain(|id| *id != extra_id);
    assert_eq!(ids.len(), 5);

    let outcome = cat.copy_objects(&ids, &fx.library, &no_cancel()).unwrap();
    assert_eq!(outcome.state, "done");
    assert_eq!(outcome.copied, 5);
    assert_eq!(outcome.reused, 0);
    assert_eq!(outcome.skipped, 0);
    assert_eq!(outcome.failed, 0);
    // JPG, DNG, MP4, LRF compañero y los dos panoramas.
    assert_eq!(outcome.tags_assigned, 6);
    assert_eq!(outcome.bytes_copied, 9 + 13 + 14 + 11 + 11);

    // Todo sigue en la cámara: copiar no borra.
    for rel in [
        JPG1, DNG1, MP4_1, LRF1, ORPHAN_LRF, EXTRA_JPG, PANO_A, PANO_B,
    ] {
        assert!(fx.camera.join(rel).exists(), "copiar no debe borrar {rel}");
    }

    let root = fx.library_canon();
    let lib_jpg = root.join("OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092503_0001_D.JPG");
    let lib_dng = root.join("OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092503_0001_D.DNG");
    let lib_mp4 = root.join("OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092504_0002_D.MP4");
    let lib_pano_a = root.join(format!(
        "OsmoPocket4/{pano_year}/{pano_month}-PANORAMA/001_0010/PANO_0001.JPG"
    ));
    let lib_pano_b = root.join(format!(
        "OsmoPocket4/{pano_year}/{pano_month}-PANORAMA/001_0011/PANO_0001.JPG"
    ));
    assert_eq!(fs::read(&lib_jpg).unwrap(), b"jpeg-main");
    assert_eq!(fs::read(&lib_dng).unwrap(), b"dng-main-data");
    assert_eq!(fs::read(&lib_mp4).unwrap(), b"mp4-main-video");
    assert_eq!(fs::read(&lib_pano_a).unwrap(), b"pano-a-data");
    assert_eq!(fs::read(&lib_pano_b).unwrap(), b"pano-b-data");
    assert!(
        !regular_files(&fx.library)
            .iter()
            .any(|p| p.to_string_lossy().ends_with(".LRF"))
    );
    assert!(
        !lib_jpg
            .with_file_name("DJI_20261126092506_0004_D.JPG")
            .exists()
    );
    assert!(no_temp_files(&fx.library));

    let items = cat.library_items(&root).unwrap();
    assert_eq!(items.len(), 5);
    for item in &items {
        assert!(Path::new(&item.absolute_path).exists());
        assert!(!item.blake3.is_empty());
    }
    let stats = cat.stats().unwrap();
    assert_eq!(stats.library_objects, 5);
    assert_eq!(stats.library_bytes, 9 + 13 + 14 + 11 + 11);
    assert_eq!(stats.tagged_total, 6);
    assert_eq!(stats.tagged_pending, 6);
    assert_eq!(stats.freed_bytes, 0);

    // Reescaneo: tags y respaldos reflejados, sin tocar archivos.
    let after_copy = scan(&mut cat, &fx.camera, None);
    assert_eq!(after_copy.volume.id, first.volume.id);
    for rel in [JPG1, DNG1, MP4_1, PANO_A, PANO_B] {
        let file = find(&after_copy, rel);
        let tag = file.tag.as_ref().unwrap_or_else(|| panic!("{rel} sin tag"));
        assert_eq!(tag.tag, "secure-delete");
        assert_eq!(tag.assigned_by, "system");
        assert_eq!(tag.reason, "verified_local_copy");
        assert!(file.backed_up);
        assert!(file.blocked.is_none());
    }
    let lrf_after = find(&after_copy, LRF1);
    assert_eq!(
        lrf_after.tag.as_ref().unwrap().reason,
        "companion_mp4_verified"
    );
    assert!(lrf_after.backed_up);
    let orphan_after = find(&after_copy, ORPHAN_LRF);
    assert!(orphan_after.tag.is_none());
    assert!(!orphan_after.backed_up);
    let extra_after = find(&after_copy, EXTRA_JPG);
    assert!(extra_after.tag.is_none());
    assert!(!extra_after.backed_up);

    let freed = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(freed.state, "done");
    assert_eq!(freed.deleted, 6);
    assert_eq!(freed.already_absent, 0);
    assert_eq!(freed.blocked, 0);
    assert_eq!(freed.failed, 0);
    assert_eq!(freed.freed_bytes, 9 + 13 + 14 + 9 + 11 + 11);

    for rel in [JPG1, DNG1, MP4_1, LRF1, PANO_A, PANO_B] {
        assert!(
            !fx.camera.join(rel).exists(),
            "{rel} tenía tag y debía borrarse"
        );
    }
    for rel in [
        ORPHAN_LRF,
        EXTRA_JPG,
        "MISC/THM/thumb.THM",
        "rclone_log_packages",
        "DCIM/OTRA/ajeno.JPG",
    ] {
        assert!(fx.camera.join(rel).exists(), "{rel} no debía tocarse");
    }
    for path in [&lib_jpg, &lib_dng, &lib_mp4, &lib_pano_a, &lib_pano_b] {
        assert!(path.exists(), "la copia local debe quedar en MVP1");
    }

    let stats = cat.stats().unwrap();
    assert_eq!(stats.freed_bytes, 9 + 13 + 14 + 9 + 11 + 11);
    assert_eq!(stats.tagged_pending, 0);
    assert_eq!(stats.tagged_total, 6);

    let events = cat.events(200).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "cleanup_deleted")
            .count(),
        6
    );
    assert_eq!(
        events.iter().filter(|e| e.kind == "tag_assigned").count(),
        6
    );

    // Idempotente: segunda limpieza no tiene candidatos ni crea job.
    let again = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert!(again.job_id.is_none());
    assert_eq!(again.deleted, 0);
    assert_eq!(again.freed_bytes, 0);

    // Reescaneo final: solo queda lo no taggeado.
    let final_scan = scan(&mut cat, &fx.camera, None);
    let remaining: Vec<&str> = final_scan
        .captures
        .iter()
        .flat_map(|c| c.files.iter().map(|f| f.rel_path.as_str()))
        .collect();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.contains(&EXTRA_JPG));
    assert!(remaining.contains(&ORPHAN_LRF));
}

#[test]
fn jpg_y_dng_se_taggean_y_limpian_de_forma_independiente() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    fx.write_camera(DNG1, b"dng-main-data");
    let mut cat = fx.catalog();
    let first = scan(&mut cat, &fx.camera, None);
    let jpg_id = find(&first, JPG1).object_id;
    let dng_id = find(&first, DNG1).object_id;

    let out = cat
        .copy_objects(&[jpg_id], &fx.library, &no_cancel())
        .unwrap();
    assert_eq!(out.copied, 1);
    assert_eq!(out.tags_assigned, 1);

    let after_jpg = scan(&mut cat, &fx.camera, None);
    assert!(find(&after_jpg, JPG1).tag.is_some());
    assert!(find(&after_jpg, DNG1).tag.is_none());
    assert!(!find(&after_jpg, DNG1).backed_up);

    let cleaned = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(cleaned.deleted, 1);
    assert!(!fx.camera.join(JPG1).exists());
    assert!(fx.camera.join(DNG1).exists());

    let after_clean = scan(&mut cat, &fx.camera, None);
    let dng_file = find(&after_clean, DNG1);
    assert!(dng_file.tag.is_none());
    assert!(!dng_file.backed_up);

    let out2 = cat
        .copy_objects(&[dng_id], &fx.library, &no_cancel())
        .unwrap();
    assert_eq!(out2.copied, 1);
    assert_eq!(out2.tags_assigned, 1);
    let after_dng = scan(&mut cat, &fx.camera, None);
    assert!(find(&after_dng, DNG1).tag.is_some());

    let cleaned2 = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(cleaned2.deleted, 1);
    assert!(!fx.camera.join(DNG1).exists());
    assert_eq!(cat.library_items(&fx.library_canon()).unwrap().len(), 2);
}

#[test]
fn colisiones_reutilizan_identico_y_sufijan_distinto_sin_pisar() {
    let fx = Fixture::new();
    let mut cat = fx.catalog();
    let rel = JPG1;

    let root_a = fx.tmp.path().join("cam-a");
    write_camera_at(&root_a, rel, b"contenido-A");

    // Copia A normal.
    let scan_a = scan(&mut cat, &root_a, Some("uuid:CAM-A"));
    let a_id = find(&scan_a, rel).object_id;
    let out_a = cat
        .copy_objects(&[a_id], &fx.library, &no_cancel())
        .unwrap();
    assert_eq!(out_a.copied, 1);
    let lib_root = fx.library_canon();
    let target = lib_root.join("OsmoPocket4/2026/2026-11/DJI_001/DJI_20261126092503_0001_D.JPG");
    assert_eq!(fs::read(&target).unwrap(), b"contenido-A");

    // B: mismo nombre, contenido distinto ⇒ sufijo (2), A intacto.
    let root_b = fx.tmp.path().join("cam-b");
    write_camera_at(&root_b, rel, b"contenido-B");
    let scan_b = scan(&mut cat, &root_b, Some("uuid:CAM-B"));
    let b_id = find(&scan_b, rel).object_id;
    let out_b = cat
        .copy_objects(&[b_id], &fx.library, &no_cancel())
        .unwrap();
    assert_eq!(out_b.copied, 1);
    assert_eq!(out_b.reused, 0);
    let suffixed = target.with_file_name("DJI_20261126092503_0001_D (2).JPG");
    assert_eq!(fs::read(&target).unwrap(), b"contenido-A");
    assert_eq!(fs::read(&suffixed).unwrap(), b"contenido-B");
    assert_eq!(cat.library_items(&lib_root).unwrap().len(), 2);

    // C: mismo nombre y mismo contenido que A ⇒ reutiliza sin escribir otro archivo.
    let root_c = fx.tmp.path().join("cam-c");
    write_camera_at(&root_c, rel, b"contenido-A");
    let scan_c = scan(&mut cat, &root_c, Some("uuid:CAM-C"));
    let c_id = find(&scan_c, rel).object_id;
    let out_c = cat
        .copy_objects(&[c_id], &fx.library, &no_cancel())
        .unwrap();
    assert_eq!(out_c.copied, 0);
    assert_eq!(out_c.reused, 1);
    assert_eq!(out_c.tags_assigned, 1);
    let files = regular_files(&fx.library);
    assert_eq!(files.len(), 2);
    assert!(
        !target
            .with_file_name("DJI_20261126092503_0001_D (3).JPG")
            .exists()
    );
    assert!(no_temp_files(&fx.library));

    // Reintento sobre C ya taggeado: skip verificado, sin sumar tags.
    let scan_c2 = scan(&mut cat, &root_c, Some("uuid:CAM-C"));
    assert!(find(&scan_c2, rel).tag.is_some());
    let c_id = find(&scan_c2, rel).object_id;
    let out_c2 = cat
        .copy_objects(&[c_id], &fx.library, &no_cancel())
        .unwrap();
    assert_eq!(out_c2.skipped, 1);
    assert_eq!(out_c2.copied, 0);
    assert_eq!(out_c2.tags_assigned, 0);
}

#[test]
fn cancelar_a_mitad_de_copia_no_deja_tag_ni_temporal_y_reintento_funciona() {
    let fx = Fixture::new();
    let huge = 160 * 1024 * 1024u64;
    let src = fx.camera.join(MP4_1);
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    let f = File::create(&src).unwrap();
    f.set_len(huge).unwrap();
    drop(f);
    fx.write_camera(LRF1, b"lrf-proxy");

    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera, None);
    let object_id = find(&scanned, MP4_1).object_id;
    let volume_id = scanned.volume.id;

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let db_path = fx.db_path.clone();
    let watcher = thread::spawn(move || {
        let conn = Connection::open(&db_path).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let done: Option<i64> = conn
                .query_row(
                    "SELECT COALESCE(MAX(bytes_done), 0) FROM job_items
                     WHERE job_id = (SELECT MAX(id) FROM jobs WHERE type = 'copy')",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .unwrap_or(None);
            if done.unwrap_or(0) > 0 {
                cancel_thread.store(true, Ordering::SeqCst);
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
    });

    let outcome = cat
        .copy_objects(&[object_id], &fx.library, &cancel)
        .unwrap();
    watcher.join().unwrap();
    assert!(
        cancel.load(Ordering::SeqCst),
        "la copia terminó antes de que el test pudiera cancelar"
    );
    assert_eq!(outcome.state, "cancelled");
    assert_eq!(outcome.copied, 0);
    assert_eq!(outcome.tags_assigned, 0);
    assert_eq!(outcome.bytes_copied, 0);

    let after_cancel = scan(&mut cat, &fx.camera, None);
    assert!(find(&after_cancel, MP4_1).tag.is_none());
    assert!(!find(&after_cancel, MP4_1).backed_up);
    assert!(cat.library_items(&fx.library_canon()).unwrap().is_empty());
    assert!(regular_files(&fx.library).is_empty());
    assert!(no_temp_files(&fx.library));
    let job = cat.job(outcome.job_id).unwrap().unwrap();
    assert_eq!(job.state, "cancelled");
    assert_eq!(job.items[0].state, "cancelled");

    // Reintento normal: copia, verifica, taggea y luego limpia.
    let retry = cat
        .copy_objects(&[object_id], &fx.library, &no_cancel())
        .unwrap();
    assert_eq!(retry.state, "done");
    assert_eq!(retry.copied, 1);
    assert_eq!(retry.tags_assigned, 2, "MP4 + LRF compañero");
    let after_retry = scan(&mut cat, &fx.camera, None);
    assert!(find(&after_retry, MP4_1).tag.is_some());
    assert!(find(&after_retry, LRF1).tag.is_some());

    let cleaned = cat.cleanup_volume(volume_id, &no_cancel()).unwrap();
    assert_eq!(cleaned.deleted, 2, "MP4 + LRF compañero");
    assert!(!fx.camera.join(MP4_1).exists());
    assert!(!fx.camera.join(LRF1).exists());
    let libs = regular_files(&fx.library);
    assert_eq!(libs.len(), 1);
    assert_eq!(fs::metadata(&libs[0]).unwrap().len(), huge);
}

#[test]
fn sin_espacio_preflight_falla_sin_tag_ni_archivos() {
    let fx = Fixture::new();
    let available = fs2::available_space(&fx.library).unwrap();
    let needed = available.saturating_add(32 * 1024 * 1024);
    let src = fx.camera.join(MP4_1);
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    let f = File::create(&src).unwrap();
    f.set_len(needed).unwrap();
    drop(f);

    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera, None);
    let id = find(&scanned, MP4_1).object_id;
    let err = cat
        .copy_objects(&[id], &fx.library, &no_cancel())
        .unwrap_err();
    match err {
        Error::InsufficientSpace {
            needed: n,
            available: a,
        } => {
            assert_eq!(n, needed);
            assert!(a < needed);
        }
        other => panic!("error inesperado: {other:?}"),
    }
    assert!(regular_files(&fx.library).is_empty());
    let after = scan(&mut cat, &fx.camera, None);
    assert!(find(&after, MP4_1).tag.is_none());
    let job = cat.jobs(5).unwrap().into_iter().next().unwrap();
    assert_eq!(job.job_type, "copy");
    assert_eq!(job.state, "failed");
    assert!(job.finished_at.is_some());
    assert!(job.items.iter().all(|i| i.state == "failed"));
}

#[test]
fn fallo_de_escritura_no_deja_tag() {
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("se omite: root ignora permisos de escritura");
        return;
    }
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    let lib_intermediate = fx.library.join("OsmoPocket4");
    fs::create_dir_all(&lib_intermediate).unwrap();
    fs::set_permissions(&lib_intermediate, fs::Permissions::from_mode(0o555)).unwrap();

    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera, None);
    let id = find(&scanned, JPG1).object_id;
    let outcome = cat.copy_objects(&[id], &fx.library, &no_cancel()).unwrap();
    // Restaurar permisos para que el tempdir se pueda borrar y para seguir.
    fs::set_permissions(&lib_intermediate, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(outcome.state, "failed");
    assert_eq!(outcome.failed, 1);
    assert_eq!(outcome.copied, 0);
    assert_eq!(outcome.tags_assigned, 0);
    assert_eq!(outcome.errors.len(), 1);
    assert!(regular_files(&fx.library).is_empty());
    let after = scan(&mut cat, &fx.camera, None);
    assert!(find(&after, JPG1).tag.is_none());
    let job = cat.job(outcome.job_id).unwrap().unwrap();
    assert_eq!(job.state, "failed");
    assert_eq!(job.items[0].state, "failed");
}

#[test]
fn respaldo_local_alterado_o_ausente_bloquea_hasta_restaurarlo() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    fx.write_camera(DNG1, b"dng-main-data");
    let mut cat = fx.catalog();
    let first = scan(&mut cat, &fx.camera, None);
    let ids = copyable_ids(&first);
    assert_eq!(ids.len(), 2);
    let out = cat.copy_objects(&ids, &fx.library, &no_cancel()).unwrap();
    assert_eq!(out.copied, 2);

    let lib_root = fx.library_canon();
    let items = cat.library_items(&lib_root).unwrap();
    let jpg_item = items.iter().find(|i| i.kind == "jpeg").unwrap();
    let dng_item = items.iter().find(|i| i.kind == "dng").unwrap();
    let jpg_path = PathBuf::from(&jpg_item.absolute_path);
    let dng_path = PathBuf::from(&dng_item.absolute_path);

    // Corromper JPG (mismo tamaño no importa) y borrar DNG.
    fs::write(&jpg_path, b"jpeg-XXXX").unwrap();
    fs::remove_file(&dng_path).unwrap();

    let blocked = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(blocked.deleted, 0);
    assert_eq!(blocked.blocked, 2);
    assert_eq!(blocked.failed, 0);
    assert!(fx.camera.join(JPG1).exists());
    assert!(fx.camera.join(DNG1).exists());

    let rescan = scan(&mut cat, &fx.camera, None);
    assert!(find(&rescan, JPG1).tag.is_some());
    assert!(find(&rescan, DNG1).tag.is_some());
    let events = cat.events(100).unwrap();
    assert!(
        events
            .iter()
            .filter(|e| e.kind == "cleanup_blocked")
            .count()
            >= 2
    );

    // Restaurar contenido original y reintentar: ahora sí limpia.
    fs::write(&jpg_path, b"jpeg-main").unwrap();
    fs::write(&dng_path, b"dng-main-data").unwrap();
    let cleaned = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(cleaned.deleted, 2);
    assert_eq!(cleaned.blocked, 0);
    assert!(!fx.camera.join(JPG1).exists());
    assert!(!fx.camera.join(DNG1).exists());
}

#[test]
fn fuente_modificada_o_symlink_bloquea_sin_tocar_victimas() {
    let fx = Fixture::new();
    let jpg1 = fx.write_camera(JPG1, b"jpeg-main");
    let jpg2 = fx.write_camera(EXTRA_JPG, b"jpeg-extra");
    let original_meta1 = fs::metadata(&jpg1).unwrap();
    let original_meta2 = fs::metadata(&jpg2).unwrap();
    let mtime1 = original_meta1.modified().unwrap();
    let mtime2 = original_meta2.modified().unwrap();

    let mut cat = fx.catalog();
    let first = scan(&mut cat, &fx.camera, None);
    let ids = copyable_ids(&first);
    assert_eq!(ids.len(), 2);
    cat.copy_objects(&ids, &fx.library, &no_cancel()).unwrap();

    // JPG1: cambia el tamaño en la cámara.
    fs::write(&jpg1, b"jpeg-main-modificado").unwrap();
    // JPG2: se reemplaza por un symlink a una víctima en MISC.
    let victim = fx.camera.join("MISC/victima.JPG");
    fs::create_dir_all(victim.parent().unwrap()).unwrap();
    fs::write(&victim, b"jpeg-extra").unwrap();
    fs::remove_file(&jpg2).unwrap();
    symlink(&victim, &jpg2).unwrap();

    let blocked = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(blocked.deleted, 0);
    assert_eq!(blocked.blocked, 2);
    assert_eq!(fs::read(&victim).unwrap(), b"jpeg-extra");
    assert!(
        fs::symlink_metadata(&jpg2)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(jpg1.exists());

    // Restaurar JPG1 (contenido y mtime registrados) y JPG2 como archivo regular.
    fs::write(&jpg1, b"jpeg-main").unwrap();
    set_modified(&jpg1, mtime1);
    fs::remove_file(&jpg2).unwrap();
    fs::write(&jpg2, b"jpeg-extra").unwrap();
    set_modified(&jpg2, mtime2);

    let cleaned = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(cleaned.deleted, 2);
    assert!(!jpg1.exists());
    assert!(!jpg2.exists());
    assert_eq!(fs::read(&victim).unwrap(), b"jpeg-extra");
}

#[test]
fn directorio_padre_reemplazado_por_symlink_bloquea_limpieza() {
    let fx = Fixture::new();
    let rel = "DCIM/DJI_002/DJI_20261126092507_0005_D.JPG";
    fx.write_camera(rel, b"jpeg-dir");
    let mut cat = fx.catalog();
    let first = scan(&mut cat, &fx.camera, None);
    let id = find(&first, rel).object_id;
    cat.copy_objects(&[id], &fx.library, &no_cancel()).unwrap();

    let dir = fx.camera.join("DCIM/DJI_002");
    let moved = fx.camera.join("moved_DJI_002");
    fs::rename(&dir, &moved).unwrap();
    symlink(&moved, &dir).unwrap();

    let blocked = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(blocked.deleted, 0);
    assert_eq!(blocked.blocked, 1);
    assert!(moved.join("DJI_20261126092507_0005_D.JPG").exists());
    assert!(fs::symlink_metadata(&dir).unwrap().file_type().is_symlink());

    fs::remove_file(&dir).unwrap();
    fs::rename(&moved, &dir).unwrap();
    let cleaned = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(cleaned.deleted, 1);
    assert!(!fx.camera.join(rel).exists());
}

#[test]
fn desconexion_deja_pendiente_y_reconexion_con_misma_identidad_limpia() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    let mut cat = fx.catalog();
    let first = scan(&mut cat, &fx.camera, Some("uuid:VOL-POCKET-1"));
    let id = find(&first, JPG1).object_id;
    cat.copy_objects(&[id], &fx.library, &no_cancel()).unwrap();
    assert!(
        find(&scan(&mut cat, &fx.camera, Some("uuid:VOL-POCKET-1")), JPG1)
            .tag
            .is_some()
    );

    // Simular desconexión: el punto de montaje desaparece.
    let offline = fx.tmp.path().join("offline");
    fs::rename(&fx.camera, &offline).unwrap();
    let err = cat
        .cleanup_volume(first.volume.id, &no_cancel())
        .unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_) | Error::Io(_)));
    assert!(offline.join(JPG1).exists());

    // Reconectar en OTRA ruta con el mismo UUID: conserva id, tag y pendiente.
    let reconnected = fx.tmp.path().join("reconnected");
    fs::rename(&offline, &reconnected).unwrap();
    let rescanned = scan(&mut cat, &reconnected, Some("uuid:VOL-POCKET-1"));
    assert_eq!(rescanned.volume.id, first.volume.id);
    assert_eq!(rescanned.volume.identity, "uuid:VOL-POCKET-1");
    assert!(find(&rescanned, JPG1).tag.is_some());

    let cleaned = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(cleaned.deleted, 1);
    assert!(!reconnected.join(JPG1).exists());
}

#[test]
fn archivo_de_camara_ya_ausente_se_registra_sin_romper_limpieza() {
    let fx = Fixture::new();
    let jpg = fx.write_camera(JPG1, b"jpeg-main");
    let mut cat = fx.catalog();
    let first = scan(&mut cat, &fx.camera, None);
    let id = find(&first, JPG1).object_id;
    cat.copy_objects(&[id], &fx.library, &no_cancel()).unwrap();

    fs::remove_file(&jpg).unwrap();
    let out = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert_eq!(out.deleted, 0);
    assert_eq!(out.already_absent, 1);
    assert_eq!(out.blocked, 0);
    assert_eq!(out.failed, 0);
    assert_eq!(out.freed_bytes, 0);
    let events = cat.events(50).unwrap();
    assert!(events.iter().any(|e| e.kind == "cleanup_already_absent"));

    let again = cat.cleanup_volume(first.volume.id, &no_cancel()).unwrap();
    assert!(again.job_id.is_none());
}

#[test]
fn temporales_viejos_y_finales_huerfanos_se_manejan_sin_pisar() {
    let fx = Fixture::new();
    let root = fx.library_canon();
    let dest_dir = root.join("OsmoPocket4/2026/2026-11/DJI_001");
    fs::create_dir_all(&dest_dir).unwrap();
    let dead_temp = dest_dir.join(format!(".dji-tmp-{}-1-1-0.part", u32::MAX - 1));
    let live_temp = dest_dir.join(format!(".dji-tmp-{}-1-1-0.part", std::process::id()));
    fs::write(&dead_temp, b"temporal muerto").unwrap();
    fs::write(&live_temp, b"temporal vivo").unwrap();

    // JPG1: no existe final ⇒ copia normal.
    fx.write_camera(JPG1, b"jpeg-main");
    // EXTRA_JPG: final huérfano con OTRO contenido ⇒ sufijo, no se pisa.
    fx.write_camera(EXTRA_JPG, b"contenido-nuevo");
    let orphan_diff = dest_dir.join("DJI_20261126092506_0004_D.JPG");
    fs::write(&orphan_diff, b"contenido-viejo-desconocido").unwrap();
    // MP4_1 + LRF: final huérfano con MISMO contenido (crash tras rename) ⇒ se reutiliza.
    fx.write_camera(MP4_1, b"video-identico");
    fx.write_camera(LRF1, b"lrf-proxy");
    let orphan_same = dest_dir.join("DJI_20261126092504_0002_D.MP4");
    fs::write(&orphan_same, b"video-identico").unwrap();

    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera, None);
    let ids = copyable_ids(&scanned);
    assert_eq!(ids.len(), 3);
    let out = cat.copy_objects(&ids, &fx.library, &no_cancel()).unwrap();
    assert_eq!(out.state, "done");
    assert_eq!(out.copied, 2, "JPG1 y EXTRA_JPG con sufijo");
    assert_eq!(out.reused, 1, "MP4_1 reutiliza el final idéntico");

    assert!(!dead_temp.exists(), "temporal de pid muerto debe limpiarse");
    assert!(live_temp.exists(), "temporal de pid vivo no se toca");
    assert_eq!(
        fs::read(&orphan_diff).unwrap(),
        b"contenido-viejo-desconocido"
    );
    let suffixed = dest_dir.join("DJI_20261126092506_0004_D (2).JPG");
    assert_eq!(fs::read(&suffixed).unwrap(), b"contenido-nuevo");
    assert_eq!(fs::read(&orphan_same).unwrap(), b"video-identico");
    assert!(!dest_dir.join("DJI_20261126092504_0002_D (2).MP4").exists());
    assert_eq!(
        fs::read(dest_dir.join("DJI_20261126092503_0001_D.JPG")).unwrap(),
        b"jpeg-main"
    );

    let after = scan(&mut cat, &fx.camera, None);
    assert!(find(&after, JPG1).tag.is_some());
    assert!(find(&after, EXTRA_JPG).tag.is_some());
    assert!(find(&after, MP4_1).tag.is_some());
    assert!(find(&after, LRF1).tag.is_some());

    // La limpieza borra solo lo taggeado (JPG1, EXTRA_JPG, MP4_1, LRF1) y
    // deja intactos el temporal vivo y los finales locales.
    let cleaned = cat.cleanup_volume(scanned.volume.id, &no_cancel()).unwrap();
    assert_eq!(cleaned.deleted, 4);
    assert!(live_temp.exists());
    assert_eq!(
        fs::read(&orphan_diff).unwrap(),
        b"contenido-viejo-desconocido"
    );
    assert_eq!(fs::read(&orphan_same).unwrap(), b"video-identico");
    assert_eq!(fs::read(&suffixed).unwrap(), b"contenido-nuevo");
}

#[test]
fn validaciones_de_entrada_y_seleccion() {
    let fx = Fixture::new();
    fx.write_camera(LRF1, b"lrf-proxy");
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera, None);
    let lrf_id = find(&scanned, LRF1).object_id;

    assert!(matches!(
        cat.copy_objects(&[], &fx.library, &no_cancel()),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        cat.copy_objects(&[lrf_id], &fx.library, &no_cancel()),
        Err(Error::InvalidInput(_))
    ));
    assert!(regular_files(&fx.library).is_empty());

    // El mismo objeto repetido se deduplica y un ID inexistente falla.
    assert!(matches!(
        cat.copy_objects(&[999_999], &fx.library, &no_cancel()),
        Err(Error::ObjectNotFound(999_999))
    ));
}

#[test]
fn no_existe_dcim_ni_seleccion_de_copia_local() {
    let fx = Fixture::new();
    fs::write(fx.tmp.path().join("vacio.txt"), b"x").unwrap();
    let empty = fx.tmp.path().join("no-es-camara");
    fs::create_dir_all(&empty).unwrap();
    fs::write(empty.join("foto.JPG"), b"x").unwrap();
    let mut cat = fx.catalog();
    assert!(matches!(
        cat.scan_source(&empty, None, None, None),
        Err(Error::NoDcim(_))
    ));

    fx.write_camera(JPG1, b"jpeg-main");
    let scanned = scan(&mut cat, &fx.camera, None);
    let id = find(&scanned, JPG1).object_id;
    cat.copy_objects(&[id], &fx.library, &no_cancel()).unwrap();
    let local = cat.library_items(&fx.library_canon()).unwrap();
    assert_eq!(local.len(), 1);
    assert!(matches!(
        cat.copy_objects(&[local[0].object_id], &fx.library, &no_cancel()),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn invariantes_del_esquema_y_tags_append_only() {
    let fx = Fixture::new();
    fx.write_camera(JPG1, b"jpeg-main");
    fx.write_camera(EXTRA_JPG, b"jpeg-extra");
    let mut cat = fx.catalog();
    let scanned = scan(&mut cat, &fx.camera, None);
    let jpg_id = find(&scanned, JPG1).object_id;
    let extra_id = find(&scanned, EXTRA_JPG).object_id;
    cat.copy_objects(&[jpg_id], &fx.library, &no_cancel())
        .unwrap();
    let local_id = cat.library_items(&fx.library_canon()).unwrap()[0].object_id;
    drop(cat);

    let conn = Connection::open(&fx.db_path).unwrap();
    let update = conn.execute("UPDATE object_tags SET reason = 'hackeado'", []);
    assert!(update.is_err(), "object_tags debe ser append-only (UPDATE)");
    let delete = conn.execute("DELETE FROM object_tags", []);
    assert!(delete.is_err(), "object_tags debe ser append-only (DELETE)");

    let by_user = conn.execute(
        "INSERT INTO object_tags(object_id, tag, assigned_by, reason, assigned_at)
         VALUES (?1, 'secure-delete', 'user', 'manual', '2026-01-01T00:00:00')",
        [extra_id],
    );
    assert!(by_user.is_err(), "assigned_by debe ser system");

    let bad_tag = conn.execute(
        "INSERT INTO object_tags(object_id, tag, assigned_by, reason, assigned_at)
         VALUES (?1, 'otro-tag', 'system', 'x', '2026-01-01T00:00:00')",
        [extra_id],
    );
    assert!(bad_tag.is_err(), "solo se admite el tag secure-delete");

    let on_local = conn.execute(
        "INSERT INTO object_tags(object_id, tag, assigned_by, reason, assigned_at)
         VALUES (?1, 'secure-delete', 'system', 'x', '2026-01-01T00:00:00')",
        [local_id],
    );
    assert!(on_local.is_err(), "MVP1 no taggea copias locales");

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM object_tags", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

fn no_temp_files(root: &Path) -> bool {
    regular_files(root).iter().all(|path| {
        let name = path.file_name().unwrap().to_string_lossy();
        !(name.starts_with(".dji-tmp-") && name.ends_with(".part"))
    })
}
