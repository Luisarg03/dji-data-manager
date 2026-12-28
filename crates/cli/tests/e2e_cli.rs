//! Pruebas E2E del binario real `dji` sobre fixtures sintéticos temporales.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_dji");

fn run(args: &[&str]) -> Output {
    // Los logs JSONL de la CLI nunca deben ensuciar el estado real del usuario.
    let state_home = std::env::temp_dir().join(format!("dji-cli-e2e-state-{}", std::process::id()));
    Command::new(BIN)
        .args(args)
        .env("XDG_STATE_HOME", state_home)
        .output()
        .expect("no se pudo ejecutar dji")
}

fn run_ok(args: &[&str]) -> Value {
    let output = run(args);
    assert!(
        output.status.success(),
        "dji {:?} falló:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "salida no JSON de dji {:?}: {err}\n{}",
            args,
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn write_file(root: &Path, rel: &str, data: &[u8]) -> PathBuf {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    path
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

#[test]
fn flujo_cli_scan_copy_cleanup_dry_run_apply_state() {
    let tmp = tempfile::tempdir().unwrap();
    let camera = tmp.path().join("camera");
    let library = tmp.path().join("library");
    let db = tmp.path().join("catalog.sqlite3");
    fs::create_dir_all(&camera).unwrap();
    fs::create_dir_all(&library).unwrap();
    let db_str = db.to_string_lossy().to_string();
    let cam_str = camera.to_string_lossy().to_string();
    let lib_str = library.to_string_lossy().to_string();

    let jpg = "DCIM/DJI_001/DJI_20261126092503_0001_D.JPG";
    let dng = "DCIM/DJI_001/DJI_20261126092503_0001_D.DNG";
    let mp4 = "DCIM/DJI_001/DJI_20261126092504_0002_D.MP4";
    let lrf = "DCIM/DJI_001/DJI_20261126092504_0002_D.LRF";
    let pano_a = "DCIM/PANORAMA/001_0010/PANO_0001.JPG";
    let pano_b = "DCIM/PANORAMA/001_0011/PANO_0001.JPG";
    let extra = "DCIM/DJI_001/DJI_20261126092506_0004_D.JPG";
    for (rel, data) in [
        (jpg, b"jpeg-main".as_slice()),
        (dng, b"dng-main-data".as_slice()),
        (mp4, b"mp4-main-video".as_slice()),
        (lrf, b"lrf-proxy".as_slice()),
        (pano_a, b"pano-a-data".as_slice()),
        (pano_b, b"pano-b-data".as_slice()),
        (extra, b"extra-unselected".as_slice()),
        ("MISC/THM/thumb.THM", b"thm".as_slice()),
        ("rclone_log_packages", b"root-log".as_slice()),
    ] {
        write_file(&camera, rel, data);
    }

    // 1. scan
    let scan = run_ok(&["scan", "--source", &cam_str, "--db", &db_str]);
    assert_eq!(scan["captures"].as_array().unwrap().len(), 5);
    assert!(
        scan["volume"]["mountRoot"]
            .as_str()
            .unwrap()
            .ends_with("/camera")
    );
    let mut ids = Vec::new();
    let mut lrf_id = None;
    for capture in scan["captures"].as_array().unwrap() {
        for file in capture["files"].as_array().unwrap() {
            let rel = file["relPath"].as_str().unwrap();
            if rel == lrf {
                lrf_id = Some(file["objectId"].as_i64().unwrap());
            }
            if file["copyable"].as_bool().unwrap()
                && file["state"].as_str().unwrap() == "present"
                && rel != extra
            {
                ids.push(file["objectId"].as_i64().unwrap());
            }
        }
    }
    assert_eq!(ids.len(), 5);
    assert!(lrf_id.is_some());

    // Un LRF no se puede copiar y un argumento inválido falla.
    let lrf_arg = lrf_id.unwrap().to_string();
    let bad = run(&[
        "copy",
        "--source",
        &cam_str,
        "--library",
        &lib_str,
        "--objects",
        &lrf_arg,
        "--db",
        &db_str,
    ]);
    assert!(!bad.status.success());
    assert!(regular_files(&library).is_empty());

    // 2. copy solo los IDs elegidos
    let ids_arg = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let copy = run_ok(&[
        "copy",
        "--source",
        &cam_str,
        "--library",
        &lib_str,
        "--objects",
        &ids_arg,
        "--db",
        &db_str,
    ]);
    assert_eq!(copy["copied"].as_u64(), Some(5));
    assert_eq!(copy["failed"].as_u64(), Some(0));
    assert_eq!(copy["tagsAssigned"].as_u64(), Some(6));
    assert!(
        camera.join(jpg).exists(),
        "copy no debe borrar de la cámara"
    );
    assert!(camera.join(lrf).exists());
    assert_eq!(regular_files(&library).len(), 5);

    // 3. cleanup sin --apply: simulación, no borra nada
    let dry = run_ok(&["cleanup", "--source", &cam_str, "--db", &db_str]);
    assert_eq!(dry["applied"].as_bool(), Some(false));
    assert!(dry["outcome"].is_null());
    assert_eq!(dry["candidates"].as_array().unwrap().len(), 6);
    for rel in [jpg, dng, mp4, lrf, pano_a, pano_b, extra] {
        assert!(camera.join(rel).exists(), "dry-run no debe borrar {rel}");
    }

    // 4. cleanup --apply: borra solo lo taggeado
    let cleaned = run_ok(&["cleanup", "--source", &cam_str, "--apply", "--db", &db_str]);
    assert_eq!(cleaned["applied"].as_bool(), Some(true));
    assert_eq!(cleaned["outcome"]["deleted"].as_u64(), Some(6));
    assert_eq!(cleaned["outcome"]["blocked"].as_u64(), Some(0));
    assert_eq!(cleaned["outcome"]["failed"].as_u64(), Some(0));
    assert_eq!(
        cleaned["outcome"]["freedBytes"].as_u64(),
        Some(9 + 13 + 14 + 9 + 11 + 11)
    );
    for rel in [jpg, dng, mp4, lrf, pano_a, pano_b] {
        assert!(!camera.join(rel).exists(), "{rel} debía borrarse");
    }
    for rel in [extra, "MISC/THM/thumb.THM", "rclone_log_packages"] {
        assert!(camera.join(rel).exists(), "{rel} no debía tocarse");
    }
    assert_eq!(regular_files(&library).len(), 5);

    // 5. Segunda limpieza: idempotente, no hay job nuevo
    let again = run_ok(&["cleanup", "--source", &cam_str, "--apply", "--db", &db_str]);
    assert_eq!(again["outcome"]["deleted"].as_u64(), Some(0));
    assert!(again["outcome"]["jobId"].is_null());

    // 5b. report devuelve métricas de job e ítems; state liviano no trae métricas por ítem.
    let report = run_ok(&[
        "report",
        "--job",
        &copy["jobId"].as_i64().unwrap().to_string(),
        "--db",
        &db_str,
    ]);
    let reported = &report["jobs"][0];
    assert_eq!(reported["type"], "copy");
    let metrics = &reported["metrics"];
    assert!(metrics["elapsedMs"].is_u64());
    assert_eq!(metrics["itemCounts"]["copied"], 5);
    assert_eq!(metrics["bytesVerified"], 58);
    assert!(metrics["phasesMs"]["verify"].is_u64());
    assert!(!metrics["slowestItems"].as_array().unwrap().is_empty());
    assert!(reported["items"][0]["metrics"]["copyMs"].is_u64());
    let all = run_ok(&["report", "--db", &db_str]);
    assert!(all["jobs"].as_array().unwrap().len() >= 2);
    let bad_job = run(&["report", "--job", "999999", "--db", &db_str]);
    assert!(!bad_job.status.success());

    // 6. state refleja catálogo, espacio liberado y jobs/eventos
    let state = run_ok(&["state", "--library", &lib_str, "--db", &db_str]);
    assert_eq!(state["stats"]["libraryObjects"].as_i64(), Some(5));
    assert_eq!(state["stats"]["taggedPending"].as_i64(), Some(0));
    assert_eq!(state["stats"]["taggedTotal"].as_i64(), Some(6));
    assert_eq!(state["stats"]["freedBytes"].as_i64(), Some(67));
    assert_eq!(state["library"].as_array().unwrap().len(), 5);
    assert!(
        state["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|job| job["type"] == "cleanup")
    );
    assert!(
        state["jobs"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["metrics"].is_null()),
        "state liviano no debe incluir métricas por ítem"
    );
    let events = state["events"].as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["kind"] == "cleanup_deleted")
            .count(),
        6
    );
}

#[test]
fn cli_errores_son_no_cero_y_no_escriben() {
    let tmp = tempfile::tempdir().unwrap();
    let camera = tmp.path().join("vacia");
    fs::create_dir_all(&camera).unwrap();
    fs::write(camera.join("foto.JPG"), b"x").unwrap();
    let db = tmp.path().join("db.sqlite3");
    let lib = tmp.path().join("lib");

    let no_dcim = run(&[
        "scan",
        "--source",
        &camera.to_string_lossy(),
        "--db",
        &db.to_string_lossy(),
    ]);
    assert!(!no_dcim.status.success());

    let missing = run(&["copy", "--source", &camera.to_string_lossy()]);
    assert!(!missing.status.success());

    let unknown = run(&["tag", "--help"]);
    assert!(!unknown.status.success());

    let no_selector = run(&[
        "copy",
        "--source",
        &camera.to_string_lossy(),
        "--library",
        &lib.to_string_lossy(),
    ]);
    assert!(!no_selector.status.success());
    assert!(!lib.exists());
}

#[test]
fn cli_volumes_devuelve_json_array() {
    let output = run(&["volumes"]);
    assert!(
        output.status.success(),
        "dji volumes falló: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(parsed.is_array());
    for volume in parsed.as_array().unwrap() {
        assert!(volume["device"].as_str().unwrap().starts_with("/dev/"));
        assert!(volume["isUsb"].as_bool().unwrap());
        assert!(volume["isRemovable"].as_bool().unwrap());
    }
}

#[test]
fn cli_cleanup_sin_apply_requiere_source_existente() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("db.sqlite3");
    let out = run(&[
        "cleanup",
        "--source",
        &tmp.path().join("no-existe").to_string_lossy(),
        "--db",
        &db.to_string_lossy(),
    ]);
    assert!(!out.status.success());
}
