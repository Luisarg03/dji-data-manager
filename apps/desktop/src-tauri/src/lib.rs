//! Glue delgado de Tauri: comandos tipados, estado de la ventana y eventos.
//! Toda la política de copia, tags y limpieza vive en `dji-core`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dji_core::{
    Catalog, CleanupOutcome, CopyOutcome, EventView, JobView, LibraryItem, RunOptions, ScanResult,
    StatsView, UsbLink, append_log_event, logs_dir, now_iso,
};
use dji_device::{RemovableVolume, UsbLinkInfo};
use serde::Serialize;
use serde_json::json;
use tauri::{Manager, State};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ActiveSourceInfo {
    volume_id: i64,
    identity: String,
    mount_root: String,
    label: Option<String>,
    device: Option<String>,
    expected_uuid: Option<String>,
    read_only: bool,
    is_folder: bool,
    usb: Option<UsbLinkInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OperationReport {
    kind: String,
    message: String,
    copy: Option<CopyOutcome>,
    cleanup: Option<CleanupOutcome>,
    cleanup_error: Option<String>,
}

impl OperationReport {
    fn simple(kind: &str, message: String) -> Self {
        Self {
            kind: kind.to_string(),
            message,
            copy: None,
            cleanup: None,
            cleanup_error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppSnapshot {
    db_path: String,
    logs_dir: String,
    library_root: Option<String>,
    suggested_library_root: String,
    active_source: Option<ActiveSourceInfo>,
    scan: Option<ScanResult>,
    volumes: Vec<RemovableVolume>,
    stats: StatsView,
    library: Vec<LibraryItem>,
    jobs: Vec<JobView>,
    events: Vec<EventView>,
    report: Option<OperationReport>,
    busy: bool,
    current_operation: Option<CurrentOperationView>,
    volumes_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CurrentOperationView {
    token: u64,
    kind: String,
    cancelable: bool,
    cancel_requested: bool,
    started_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressView {
    busy: bool,
    operation: Option<CurrentOperationView>,
    job_id: Option<i64>,
    job_type: Option<String>,
    job_state: Option<String>,
    bytes_done: u64,
    bytes_total: u64,
    elapsed_ms: u64,
    speed_bps: Option<f64>,
    avg_bps: Option<f64>,
    eta_ms: Option<u64>,
    usb: Option<UsbLinkInfo>,
    cancel_requested: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CancelResponse {
    accepted: bool,
    already_requested: bool,
    message: String,
}

#[derive(Debug, Clone)]
struct ActiveOperation {
    token: u64,
    kind: &'static str,
    cancelable: bool,
    cancel: Arc<AtomicBool>,
    started_at: String,
}

impl ActiveOperation {
    fn view(&self, cancel_requested: bool) -> CurrentOperationView {
        CurrentOperationView {
            token: self.token,
            kind: self.kind.to_string(),
            cancelable: self.cancelable,
            cancel_requested,
            started_at: self.started_at.clone(),
        }
    }
}

enum OpPhase {
    Idle,
    Running(ActiveOperation),
    CancelRequested(ActiveOperation),
}

enum CancelDecision {
    Accepted {
        op: ActiveOperation,
        already_requested: bool,
    },
    Rejected(&'static str),
}

struct OpMachine {
    next_token: u64,
    phase: OpPhase,
}

impl OpMachine {
    fn new() -> Self {
        Self {
            next_token: 0,
            phase: OpPhase::Idle,
        }
    }

    fn is_busy(&self) -> bool {
        !matches!(self.phase, OpPhase::Idle)
    }

    fn current_view(&self) -> Option<CurrentOperationView> {
        match &self.phase {
            OpPhase::Idle => None,
            OpPhase::Running(op) => Some(op.view(false)),
            OpPhase::CancelRequested(op) => Some(op.view(true)),
        }
    }

    fn begin(&mut self, kind: &'static str, started_at: String) -> Result<ActiveOperation, String> {
        if self.is_busy() {
            return Err("ya hay una operación en curso".to_string());
        }
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let op = ActiveOperation {
            token: self.next_token,
            kind,
            cancelable: matches!(kind, "copy" | "cleanup"),
            cancel: Arc::new(AtomicBool::new(false)),
            started_at,
        };
        self.phase = OpPhase::Running(op.clone());
        Ok(op)
    }

    /// Solo acepta el token de la operación cancelable en curso.
    /// Un token viejo, ocioso o de una operación no cancelable no toca nada.
    fn request_cancel(&mut self, token: u64) -> CancelDecision {
        match &self.phase {
            OpPhase::Running(op) if op.token == token => {
                if !op.cancelable {
                    return CancelDecision::Rejected(
                        "Montar, escanear y expulsar no se pueden cancelar; esperá a que terminen.",
                    );
                }
                let op = op.clone();
                op.cancel.store(true, Ordering::SeqCst);
                self.phase = OpPhase::CancelRequested(op.clone());
                CancelDecision::Accepted {
                    op,
                    already_requested: false,
                }
            }
            OpPhase::CancelRequested(op) if op.token == token => CancelDecision::Accepted {
                op: op.clone(),
                already_requested: true,
            },
            _ => CancelDecision::Rejected("La operación ya terminó; no hace falta cancelar."),
        }
    }

    fn finish(&mut self, token: u64) {
        let matches_token = match &self.phase {
            OpPhase::Running(op) | OpPhase::CancelRequested(op) => op.token == token,
            OpPhase::Idle => false,
        };
        if matches_token {
            self.phase = OpPhase::Idle;
        }
    }
}

const PROGRESS_IDLE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct ProgressTracker {
    job_id: Option<i64>,
    observed_at: Option<Instant>,
    /// Último instante en que cambió `bytes_done` (no cada poll).
    last_at: Option<Instant>,
    last_bytes: u64,
    /// Último instante con progreso real, para no parpadear entre escrituras agrupadas.
    last_progress_at: Option<Instant>,
    ewma_bps: Option<f64>,
}

/// Calcula velocidad instantánea solo cuando hay bytes nuevos. Si un poll no ve
/// cambios, mantiene la velocidad anterior; recién la limpia tras 1 s sin progreso.
fn update_speed_tracker(
    tracker: &mut ProgressTracker,
    now: Instant,
    bytes_done: u64,
) -> Option<f64> {
    let last_at = tracker.last_at?;
    let last_progress_at = tracker.last_progress_at?;
    let delta = bytes_done.saturating_sub(tracker.last_bytes);
    if delta > 0 {
        let elapsed = now.saturating_duration_since(last_at);
        if !elapsed.is_zero() {
            let instantaneous = delta as f64 / elapsed.as_secs_f64();
            let next = match tracker.ewma_bps {
                Some(previous) if previous > 0.0 => 0.35 * previous + 0.65 * instantaneous,
                _ => instantaneous,
            };
            tracker.ewma_bps = Some(next);
            tracker.last_at = Some(now);
            tracker.last_bytes = bytes_done;
            tracker.last_progress_at = Some(now);
        }
    } else if now.saturating_duration_since(last_progress_at) >= PROGRESS_IDLE_TIMEOUT {
        tracker.ewma_bps = None;
    }
    tracker.ewma_bps.filter(|speed| *speed > 0.0)
}

struct AppState {
    db_path: PathBuf,
    suggested_library_root: PathBuf,
    active: Mutex<Option<ActiveSourceInfo>>,
    scan: Mutex<Option<ScanResult>>,
    report: Mutex<Option<OperationReport>>,
    op: Mutex<OpMachine>,
    progress: Mutex<ProgressTracker>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl AppState {
    fn new() -> Result<Self, String> {
        let dir = dji_core::data_dir();
        fs::create_dir_all(&dir)
            .map_err(|err| format!("no se pudo crear {}: {err}", dir.display()))?;
        let db_path = dir.join("catalog.sqlite3");
        // Biblioteca por defecto: dentro del directorio de imágenes del usuario
        // (XDG PICTURES, p. ej. ~/Imágenes), en una carpeta propia de la app.
        // Los archivos quedan en
        // <Pictures>/dji-data-manager/OsmoPocket4/YYYY/YYYY-MM/... (panoramas en YYYY-MM-PANORAMA/<id>/)
        let suggested_library_root = dji_core::default_library_root();
        {
            let mut catalog = Catalog::open(&db_path)
                .map_err(|err| format!("no se pudo abrir el catálogo: {err}"))?;
            if catalog
                .library_root()
                .map_err(|err| format!("no se pudo leer la biblioteca configurada: {err}"))?
                .is_none()
            {
                catalog
                    .set_library_root(&suggested_library_root)
                    .map_err(|err| format!("no se pudo preparar la biblioteca: {err}"))?;
            }
        }
        Ok(Self {
            db_path,
            suggested_library_root,
            active: Mutex::new(None),
            scan: Mutex::new(None),
            report: Mutex::new(Some(OperationReport::simple(
                "info",
                "Listo. Montá la cámara o elegí una carpeta para escanear.".to_string(),
            ))),
            op: Mutex::new(OpMachine::new()),
            progress: Mutex::new(ProgressTracker::default()),
        })
    }

    fn set_report(&self, report: OperationReport) {
        *lock(&self.report) = Some(report);
    }
}

struct OperationGuard {
    state: Arc<AppState>,
    token: u64,
    cancel: Arc<AtomicBool>,
}

impl OperationGuard {
    fn acquire(state: &Arc<AppState>, kind: &'static str) -> Result<Self, String> {
        let mut machine = lock(&state.op);
        let op = machine.begin(kind, now_iso())?;
        Ok(Self {
            state: Arc::clone(state),
            token: op.token,
            cancel: op.cancel,
        })
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        lock(&self.state.op).finish(self.token);
    }
}

fn core_usb(info: Option<&UsbLinkInfo>) -> Option<UsbLink> {
    info.map(|usb| UsbLink {
        speed_mbps: usb.speed_mbps,
        version: usb.version.clone(),
        product: usb.product.clone(),
    })
}

fn run_options_for(active: &ActiveSourceInfo, trigger: &str) -> RunOptions {
    RunOptions::manual()
        .with_trigger(trigger)
        .with_device(active.device.as_deref())
        .with_usb(core_usb(active.usb.as_ref()))
        .with_log_dir(Some(logs_dir()))
}

fn build_snapshot(state: &AppState) -> Result<AppSnapshot, String> {
    let catalog = Catalog::open(&state.db_path)
        .map_err(|err| format!("no se pudo abrir el catálogo: {err}"))?;
    let library_root = catalog
        .library_root()
        .map_err(|err| format!("no se pudo leer la biblioteca configurada: {err}"))?;
    let library = match &library_root {
        Some(root) => catalog
            .library_items(root)
            .map_err(|err| format!("no se pudo listar la biblioteca: {err}"))?,
        None => Vec::new(),
    };
    let stats = catalog
        .stats()
        .map_err(|err| format!("no se pudieron leer las estadísticas: {err}"))?;
    let jobs = catalog
        .jobs(30)
        .map_err(|err| format!("no se pudieron leer los jobs: {err}"))?;
    let events = catalog
        .events(80)
        .map_err(|err| format!("no se pudieron leer los eventos: {err}"))?;
    let (volumes, volumes_error) = match dji_device::list_removable_volumes() {
        Ok(volumes) => (volumes, None),
        Err(err) => (Vec::new(), Some(err.to_string())),
    };
    let (busy, current_operation) = {
        let machine = lock(&state.op);
        (machine.is_busy(), machine.current_view())
    };
    Ok(AppSnapshot {
        db_path: state.db_path.to_string_lossy().to_string(),
        logs_dir: logs_dir().to_string_lossy().to_string(),
        library_root: library_root.map(|root| root.to_string_lossy().to_string()),
        suggested_library_root: state.suggested_library_root.to_string_lossy().to_string(),
        active_source: lock(&state.active).clone(),
        scan: lock(&state.scan).clone(),
        volumes,
        stats,
        library,
        jobs,
        events,
        report: lock(&state.report).clone(),
        busy,
        current_operation,
        volumes_error,
    })
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn copy_state_label(state: &str) -> &str {
    match state {
        "done" => "terminada",
        "cancelled" => "cancelada",
        "failed" => "terminada con errores",
        other => other,
    }
}

fn cleanup_state_label(state: &str) -> &str {
    match state {
        "done" => "terminada",
        "cancelled" => "cancelada",
        other => other,
    }
}

fn scan_metrics(scan: &ScanResult) -> serde_json::Value {
    let total_files: usize = scan
        .captures
        .iter()
        .map(|capture| capture.files.len())
        .sum();
    json!({
        "volumeId": scan.volume.id,
        "volumeLabel": scan.volume.label,
        "captures": scan.captures.len(),
        "files": total_files,
        "ignoredFiles": scan.ignored_files,
    })
}

fn do_mount_and_scan(state: &Arc<AppState>, device: &str) -> Result<(), String> {
    let mount_started = Instant::now();
    let mounted = match dji_device::mount_readonly(device) {
        Ok(mounted) => mounted,
        Err(err) => {
            append_log_event(
                &logs_dir(),
                "mount",
                json!({"device": device, "ok": false, "error": err.to_string()}),
            );
            return Err(format!("no se pudo montar {device} en solo lectura: {err}"));
        }
    };
    append_log_event(
        &logs_dir(),
        "mount",
        json!({
            "device": device,
            "ok": true,
            "mountPoint": mounted.mount_point,
            "readOnly": mounted.read_only,
            "elapsedMs": mount_started.elapsed().as_millis() as u64,
        }),
    );
    let canonical_mount = fs::canonicalize(&mounted.mount_point)
        .map_err(|err| format!("no se pudo resolver {}: {err}", mounted.mount_point))?;
    let identity = mounted
        .identity()
        .unwrap_or_else(|| format!("path:{}", canonical_mount.to_string_lossy()));
    let mut catalog = Catalog::open(&state.db_path)
        .map_err(|err| format!("no se pudo abrir el catálogo: {err}"))?;
    let scan_started = Instant::now();
    let scan = catalog
        .scan_source(
            &canonical_mount,
            Some(&identity),
            mounted.label.as_deref(),
            mounted.fs_type.as_deref(),
        )
        .map_err(|err| format!("no se pudo escanear la cámara: {err}"))?;
    let scan_elapsed_ms = scan_started.elapsed().as_millis() as u64;
    let read_only = dji_device::path_is_readonly(Path::new(&scan.volume.mount_root))
        .unwrap_or(mounted.read_only);
    let usb = dji_device::usb_link_info(device);
    let summary = scan_metrics(&scan);
    let _ = catalog.record_event(
        "scan_finished",
        Some(&json!({
            "volumeId": scan.volume.id,
            "captures": summary["captures"],
            "files": summary["files"],
            "ignoredFiles": summary["ignoredFiles"],
            "elapsedMs": scan_elapsed_ms,
            "source": "camera",
        })),
    );
    append_log_event(
        &logs_dir(),
        "scan_finished",
        json!({
            "device": device,
            "source": "camera",
            "identity": identity,
            "captures": summary["captures"],
            "files": summary["files"],
            "ignoredFiles": summary["ignoredFiles"],
            "elapsedMs": scan_elapsed_ms,
            "readOnly": read_only,
            "usb": usb,
        }),
    );
    let active = ActiveSourceInfo {
        volume_id: scan.volume.id,
        identity: scan.volume.identity.clone(),
        mount_root: scan.volume.mount_root.clone(),
        label: scan.volume.label.clone(),
        device: Some(device.to_string()),
        expected_uuid: mounted.uuid.clone(),
        read_only,
        is_folder: false,
        usb,
    };
    let total_files: usize = scan
        .captures
        .iter()
        .map(|capture| capture.files.len())
        .sum();
    state.set_report(OperationReport::simple(
        "mount",
        format!(
            "Cámara escaneada: {} capturas, {} archivos reconocidos en DCIM{}.",
            scan.captures.len(),
            total_files,
            if read_only {
                " (montaje en solo lectura)"
            } else {
                " (volumen con escritura)"
            }
        ),
    ));
    *lock(&state.active) = Some(active);
    *lock(&state.scan) = Some(scan);
    Ok(())
}

fn do_scan_folder(state: &Arc<AppState>, path: &str) -> Result<(), String> {
    let canonical = fs::canonicalize(path)
        .map_err(|err| format!("no se pudo abrir la carpeta {path}: {err}"))?;
    if !canonical.is_dir() {
        return Err(format!("{} no es una carpeta", canonical.display()));
    }
    let mut catalog = Catalog::open(&state.db_path)
        .map_err(|err| format!("no se pudo abrir el catálogo: {err}"))?;
    let scan_started = Instant::now();
    let scan = catalog.scan_source(&canonical, None, None, None).map_err(|err| match err {
        dji_core::Error::NoDcim(_) => format!(
            "La carpeta {} no contiene una estructura DCIM reconocida (o la carpeta elegida no es la raíz del volumen).",
            canonical.display()
        ),
        other => format!("no se pudo escanear la carpeta: {other}"),
    })?;
    let scan_elapsed_ms = scan_started.elapsed().as_millis() as u64;
    let read_only =
        dji_device::path_is_readonly(Path::new(&scan.volume.mount_root)).unwrap_or(true);
    let summary = scan_metrics(&scan);
    let _ = catalog.record_event(
        "scan_finished",
        Some(&json!({
            "volumeId": scan.volume.id,
            "captures": summary["captures"],
            "files": summary["files"],
            "ignoredFiles": summary["ignoredFiles"],
            "elapsedMs": scan_elapsed_ms,
            "source": "folder",
        })),
    );
    append_log_event(
        &logs_dir(),
        "scan_finished",
        json!({
            "source": "folder",
            "path": canonical.to_string_lossy(),
            "identity": scan.volume.identity,
            "captures": summary["captures"],
            "files": summary["files"],
            "ignoredFiles": summary["ignoredFiles"],
            "elapsedMs": scan_elapsed_ms,
            "readOnly": read_only,
        }),
    );
    let active = ActiveSourceInfo {
        volume_id: scan.volume.id,
        identity: scan.volume.identity.clone(),
        mount_root: scan.volume.mount_root.clone(),
        label: scan.volume.label.clone(),
        device: None,
        expected_uuid: None,
        read_only,
        is_folder: true,
        usb: None,
    };
    state.set_report(OperationReport::simple(
        "scan",
        format!(
            "Carpeta escaneada: {} capturas en DCIM{}.",
            scan.captures.len(),
            if read_only {
                " (montaje en solo lectura)"
            } else {
                ""
            }
        ),
    ));
    *lock(&state.active) = Some(active);
    *lock(&state.scan) = Some(scan);
    Ok(())
}

fn rescan_current(
    catalog: &mut Catalog,
    mount_root: &Path,
    active: &ActiveSourceInfo,
) -> Result<ScanResult, String> {
    let scan = catalog
        .scan_source(
            mount_root,
            Some(&active.identity),
            active.label.as_deref(),
            None,
        )
        .map_err(|err| format!("no se pudo reescanear la fuente: {err}"))?;
    if scan.volume.id != active.volume_id {
        return Err("la identidad de la fuente cambió; volvé a escanearla".to_string());
    }
    Ok(scan)
}

fn do_copy(
    state: &Arc<AppState>,
    object_ids: &[i64],
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let active = lock(&state.active)
        .clone()
        .ok_or_else(|| "no hay una cámara o carpeta escaneada".to_string())?;
    let mut catalog = Catalog::open(&state.db_path)
        .map_err(|err| format!("no se pudo abrir el catálogo: {err}"))?;
    let library_root = catalog
        .library_root()
        .map_err(|err| format!("no se pudo leer la biblioteca configurada: {err}"))?
        .ok_or_else(|| "elegí una carpeta de biblioteca antes de copiar".to_string())?;

    // Revalidar la fuente antes de copiar. La cámara puede estar en solo
    // lectura: copiar no modifica el volumen.
    let mount_root: PathBuf = if let Some(device) = active.device.as_deref() {
        if let Some(uuid) = active.expected_uuid.as_deref() {
            let verified = dji_device::verify_mounted(device, uuid).map_err(|err| {
                format!("la cámara no está disponible o cambió de identidad: {err}")
            })?;
            let expected_identity = format!("uuid:{uuid}");
            if verified.identity().as_deref() != Some(expected_identity.as_str())
                || active.identity != expected_identity
            {
                return Err("la identidad del volumen no coincide con la registrada".to_string());
            }
            PathBuf::from(verified.mount_point)
        } else {
            let mounted = dji_device::mount_readonly(device)
                .map_err(|err| format!("la cámara no está disponible: {err}"))?;
            let canonical = fs::canonicalize(&mounted.mount_point)
                .map_err(|err| format!("no se pudo resolver el montaje: {err}"))?;
            if format!("path:{}", canonical.to_string_lossy()) != active.identity {
                return Err("el punto de montaje cambió; volvé a escanear la cámara".to_string());
            }
            canonical
        }
    } else {
        let root = PathBuf::from(&active.mount_root);
        let canonical = fs::canonicalize(&root)
            .map_err(|err| format!("la carpeta de origen no está disponible: {err}"))?;
        if canonical != root {
            return Err("la carpeta de origen cambió; volvé a escanearla".to_string());
        }
        canonical
    };

    let fresh = rescan_current(&mut catalog, &mount_root, &active)?;

    let copy_options = run_options_for(&active, "manual");
    let copy_outcome = match catalog.copy_objects_with_options(
        object_ids,
        &library_root,
        &cancel,
        &copy_options,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            let message = format!("La copia no se pudo iniciar: {err}");
            state.set_report(OperationReport::simple("copy", message.clone()));
            return Err(message);
        }
    };

    let mut message = format!(
        "Copia {}: {} copiados, {} reutilizados, {} omitidos, {} fallidos; {} tags secure-delete asignados.",
        copy_state_label(&copy_outcome.state),
        copy_outcome.copied,
        copy_outcome.reused,
        copy_outcome.skipped,
        copy_outcome.failed,
        copy_outcome.tags_assigned
    );
    if !copy_outcome.errors.is_empty() {
        message.push_str(" Revisá el detalle de los errores en Actividad.");
    }

    let mut cleanup_outcome: Option<CleanupOutcome> = None;
    let mut cleanup_error: Option<String> = None;
    let cancelled_before_cleanup = cancel.load(Ordering::SeqCst);
    if !active.read_only && copy_outcome.state != "cancelled" && !cancelled_before_cleanup {
        let cleanup_options = run_options_for(&active, "auto");
        match catalog.cleanup_volume_with_options(fresh.volume.id, &cancel, &cleanup_options) {
            Ok(outcome) => {
                message.push_str(&format!(
                    " Limpieza de cámara {}: {} borrados ({} liberados), {} ya ausentes, {} bloqueados, {} fallidos.",
                    cleanup_state_label(&outcome.state),
                    outcome.deleted,
                    format_bytes(outcome.freed_bytes),
                    outcome.already_absent,
                    outcome.blocked,
                    outcome.failed
                ));
                if !outcome.errors.is_empty() {
                    message.push_str(" Revisá los avisos de limpieza en Actividad.");
                }
                cleanup_outcome = Some(outcome);
            }
            Err(err) => {
                cleanup_error = Some(err.to_string());
                message.push_str(&format!(
                    " No se pudo limpiar automáticamente la cámara ({err}); los tags quedan pendientes."
                ));
            }
        }
    } else if active.read_only && copy_outcome.tags_assigned > 0 {
        message.push_str(
            " La cámara está en solo lectura: la limpieza queda pendiente hasta \"Limpiar cámara\".",
        );
    } else if (copy_outcome.state == "cancelled" || cancelled_before_cleanup)
        && copy_outcome.tags_assigned > 0
    {
        message.push_str(
            " Copia cancelada: no se ejecutó la limpieza; lo ya verificado quedó taggeado y pendiente.",
        );
    } else if copy_outcome.state == "cancelled" || cancelled_before_cleanup {
        message.push_str(" Copia cancelada: no se ejecutó la limpieza automática.");
    }

    let mut updated_active = active.clone();
    match rescan_current(&mut catalog, &mount_root, &active) {
        Ok(scan) => {
            updated_active.mount_root = scan.volume.mount_root.clone();
            *lock(&state.scan) = Some(scan);
        }
        Err(err) => {
            message.push_str(&format!(" No se pudo reescanear la fuente: {err}."));
            *lock(&state.scan) = None;
        }
    }
    *lock(&state.active) = Some(updated_active);
    state.set_report(OperationReport {
        kind: "copy".to_string(),
        message,
        copy: Some(copy_outcome),
        cleanup: cleanup_outcome,
        cleanup_error,
    });
    Ok(())
}

fn do_run_cleanup(state: &Arc<AppState>, cancel: Arc<AtomicBool>) -> Result<(), String> {
    let active = lock(&state.active)
        .clone()
        .ok_or_else(|| "no hay una cámara o carpeta escaneada".to_string())?;
    let mut catalog = Catalog::open(&state.db_path)
        .map_err(|err| format!("no se pudo abrir el catálogo: {err}"))?;

    let mut updated_active = active.clone();
    let mount_root: PathBuf = if let Some(device) = active.device.as_deref() {
        if let Some(uuid) = active.expected_uuid.as_deref() {
            // Revalidar identidad ANTES de pedir escritura.
            let before = dji_device::verify_mounted(device, uuid)
                .map_err(|err| format!("la cámara no está disponible o cambió: {err}"))?;
            let expected_identity = format!("uuid:{uuid}");
            if before.identity().as_deref() != Some(expected_identity.as_str())
                || active.identity != expected_identity
            {
                return Err("la identidad del volumen no coincide con la registrada".to_string());
            }
            let mounted = dji_device::ensure_writable(device).map_err(|err| {
                format!(
                    "no se pudo montar la cámara con escritura (puede requerir autorización del sistema): {err}"
                )
            })?;
            let verified = dji_device::verify_mounted(device, uuid)
                .map_err(|err| format!("no se pudo revalidar la cámara tras montar: {err}"))?;
            if verified.uuid.as_deref() != Some(uuid) || verified.read_only || mounted.read_only {
                return Err("la cámara no quedó montada en modo escritura".to_string());
            }
            updated_active.read_only = false;
            PathBuf::from(verified.mount_point)
        } else {
            let mounted = dji_device::ensure_writable(device).map_err(|err| {
                format!(
                    "no se pudo montar la cámara con escritura (puede requerir autorización del sistema): {err}"
                )
            })?;
            if mounted.read_only {
                return Err("la cámara no quedó montada en modo escritura".to_string());
            }
            let canonical = fs::canonicalize(&mounted.mount_point)
                .map_err(|err| format!("no se pudo resolver el montaje: {err}"))?;
            if format!("path:{}", canonical.to_string_lossy()) != active.identity {
                return Err("el punto de montaje cambió; volvé a escanear la cámara".to_string());
            }
            updated_active.read_only = false;
            canonical
        }
    } else {
        let root = PathBuf::from(&active.mount_root);
        let canonical = fs::canonicalize(&root)
            .map_err(|err| format!("la carpeta de origen no está disponible: {err}"))?;
        if canonical != root {
            return Err("la carpeta de origen cambió; volvé a escanearla".to_string());
        }
        canonical
    };

    let fresh = rescan_current(&mut catalog, &mount_root, &active)?;
    let cleanup_options = run_options_for(&active, "manual");
    let outcome =
        match catalog.cleanup_volume_with_options(fresh.volume.id, &cancel, &cleanup_options) {
            Ok(outcome) => outcome,
            Err(err) => {
                let message = format!("La limpieza no se pudo ejecutar: {err}");
                state.set_report(OperationReport::simple("cleanup", message.clone()));
                return Err(message);
            }
        };

    let mut message = format!(
        "Limpieza {}: {} borrados de la cámara ({} liberados), {} ya ausentes, {} bloqueados, {} fallidos.",
        cleanup_state_label(&outcome.state),
        outcome.deleted,
        format_bytes(outcome.freed_bytes),
        outcome.already_absent,
        outcome.blocked,
        outcome.failed
    );
    if outcome.state == "cancelled" {
        message.push_str(" La limpieza se detuvo; lo que quedó con tag sigue pendiente.");
    }
    if !outcome.errors.is_empty() {
        message.push_str(" Revisá los avisos en Actividad.");
    }

    match rescan_current(&mut catalog, &mount_root, &active) {
        Ok(scan) => {
            updated_active.mount_root = scan.volume.mount_root.clone();
            *lock(&state.scan) = Some(scan);
        }
        Err(err) => {
            message.push_str(&format!(" No se pudo reescanear la fuente: {err}."));
            *lock(&state.scan) = None;
        }
    }
    *lock(&state.active) = Some(updated_active);
    state.set_report(OperationReport {
        kind: "cleanup".to_string(),
        message,
        copy: None,
        cleanup: Some(outcome),
        cleanup_error: None,
    });
    Ok(())
}

fn do_eject(state: &Arc<AppState>) -> Result<(), String> {
    let active = lock(&state.active)
        .clone()
        .ok_or_else(|| "no hay una fuente activa para expulsar".to_string())?;
    if let Some(device) = active.device.as_deref() {
        dji_device::eject(device).map_err(|err| format!("no se pudo expulsar {device}: {err}"))?;
    }
    *lock(&state.active) = None;
    *lock(&state.scan) = None;
    state.set_report(OperationReport::simple(
        "eject",
        if active.is_folder {
            "Fuente de carpeta cerrada.".to_string()
        } else {
            "Volumen expulsado de forma segura.".to_string()
        },
    ));
    Ok(())
}

fn do_set_library_root(state: &Arc<AppState>, path: &str) -> Result<(), String> {
    let mut catalog = Catalog::open(&state.db_path)
        .map_err(|err| format!("no se pudo abrir el catálogo: {err}"))?;
    let canonical = catalog
        .set_library_root(Path::new(path))
        .map_err(|err| format!("no se pudo usar la carpeta como biblioteca: {err}"))?;
    state.set_report(OperationReport::simple(
        "library",
        format!("Biblioteca local: {}", canonical.display()),
    ));
    Ok(())
}

async fn run_operation<F>(
    state: Arc<AppState>,
    kind: &'static str,
    operation: F,
) -> Result<AppSnapshot, String>
where
    F: FnOnce(&Arc<AppState>, Arc<AtomicBool>) -> Result<(), String> + Send + 'static,
{
    let handle = tauri::async_runtime::spawn_blocking(move || -> Result<AppSnapshot, String> {
        let guard = OperationGuard::acquire(&state, kind)?;
        let cancel = Arc::clone(&guard.cancel);
        let result = operation(&state, cancel);
        drop(guard);
        result?;
        build_snapshot(&state)
    });
    handle
        .await
        .map_err(|err| format!("la operación falló en segundo plano: {err}"))?
}

/// Estado liviano para polling frecuente durante operaciones.
fn build_progress(state: &Arc<AppState>) -> ProgressView {
    let (busy, operation) = {
        let machine = lock(&state.op);
        (machine.is_busy(), machine.current_view())
    };
    let mut view = ProgressView {
        busy,
        operation: operation.clone(),
        job_id: None,
        job_type: None,
        job_state: None,
        bytes_done: 0,
        bytes_total: 0,
        elapsed_ms: 0,
        speed_bps: None,
        avg_bps: None,
        eta_ms: None,
        usb: lock(&state.active)
            .as_ref()
            .and_then(|active| active.usb.clone()),
        cancel_requested: operation.as_ref().is_some_and(|op| op.cancel_requested),
    };
    let allow_job = matches!(
        operation.as_ref().map(|op| op.kind.as_str()),
        Some("copy") | Some("cleanup")
    );
    let mut saw_running_job = false;
    if allow_job && let Ok(catalog) = Catalog::open(&state.db_path) {
        let jobs = catalog.jobs(3).unwrap_or_default();
        let job = jobs
            .iter()
            .find(|job| job.state == "running" || job.state == "queued")
            .or_else(|| jobs.first());
        if let Some(job) = job
            && (job.job_type == "copy" || job.job_type == "cleanup")
        {
            let bytes_done: u64 = job
                .items
                .iter()
                .map(|item| item.bytes_done.max(0) as u64)
                .sum();
            let bytes_total: u64 = job
                .items
                .iter()
                .map(|item| item.total_bytes.max(0) as u64)
                .sum();
            view.job_id = Some(job.id);
            view.job_type = Some(job.job_type.clone());
            view.job_state = Some(job.state.clone());
            view.bytes_done = bytes_done;
            view.bytes_total = bytes_total;
            saw_running_job = job.state == "running" || job.state == "queued";
            let mut tracker = lock(&state.progress);
            let now = Instant::now();
            if tracker.job_id != Some(job.id) {
                tracker.job_id = Some(job.id);
                tracker.observed_at = Some(now);
                tracker.last_at = Some(now);
                tracker.last_bytes = bytes_done;
                tracker.last_progress_at = Some(now);
                tracker.ewma_bps = None;
            }
            let observed = tracker.observed_at.unwrap_or(now);
            view.elapsed_ms = now
                .duration_since(observed)
                .as_millis()
                .min(u64::MAX as u128) as u64;
            if saw_running_job {
                view.speed_bps = update_speed_tracker(&mut tracker, now, bytes_done);
                if let Some(speed) = view.speed_bps {
                    let remaining = bytes_total.saturating_sub(bytes_done) as f64;
                    view.eta_ms = Some((remaining / speed * 1000.0).min(u64::MAX as f64) as u64);
                }
                if view.elapsed_ms > 0 {
                    view.avg_bps = Some(bytes_done as f64 / (view.elapsed_ms as f64 / 1000.0));
                }
            }
        }
    }
    if !saw_running_job {
        let mut tracker = lock(&state.progress);
        *tracker = ProgressTracker::default();
    }
    view
}

#[tauri::command]
async fn get_state(state: State<'_, Arc<AppState>>) -> Result<AppSnapshot, String> {
    let state = state.inner().clone();
    let handle = tauri::async_runtime::spawn_blocking(move || build_snapshot(&state));
    handle
        .await
        .map_err(|err| format!("no se pudo leer el estado: {err}"))?
}

/// Lista liviana de volúmenes USB removibles para detectar conexiones tardías.
#[tauri::command]
async fn list_volumes() -> Result<Vec<RemovableVolume>, String> {
    let handle = tauri::async_runtime::spawn_blocking(|| {
        dji_device::list_removable_volumes().map_err(|err| err.to_string())
    });
    handle
        .await
        .map_err(|err| format!("no se pudieron listar los volúmenes: {err}"))?
}

#[tauri::command]
async fn get_progress(state: State<'_, Arc<AppState>>) -> Result<ProgressView, String> {
    let state = state.inner().clone();
    let handle = tauri::async_runtime::spawn_blocking(move || build_progress(&state));
    handle
        .await
        .map_err(|err| format!("no se pudo leer el progreso: {err}"))
}

#[tauri::command]
async fn mount_and_scan(
    state: State<'_, Arc<AppState>>,
    device: String,
) -> Result<AppSnapshot, String> {
    let state = state.inner().clone();
    run_operation(state, "mount", move |state, _cancel| {
        do_mount_and_scan(state, &device).inspect_err(|message| {
            state.set_report(OperationReport::simple("mount", message.clone()));
        })
    })
    .await
}

#[tauri::command]
async fn scan_folder(state: State<'_, Arc<AppState>>, path: String) -> Result<AppSnapshot, String> {
    let state = state.inner().clone();
    run_operation(state, "scan", move |state, _cancel| {
        do_scan_folder(state, &path).inspect_err(|message| {
            state.set_report(OperationReport::simple("scan", message.clone()));
        })
    })
    .await
}

#[tauri::command]
async fn copy_selected(
    state: State<'_, Arc<AppState>>,
    object_ids: Vec<i64>,
) -> Result<AppSnapshot, String> {
    let state = state.inner().clone();
    run_operation(state, "copy", move |state, cancel| {
        do_copy(state, &object_ids, cancel)
    })
    .await
}

#[tauri::command]
async fn run_cleanup(state: State<'_, Arc<AppState>>) -> Result<AppSnapshot, String> {
    let state = state.inner().clone();
    run_operation(state, "cleanup", move |state, cancel| {
        do_run_cleanup(state, cancel)
    })
    .await
}

#[tauri::command]
async fn eject_volume(state: State<'_, Arc<AppState>>) -> Result<AppSnapshot, String> {
    let state = state.inner().clone();
    run_operation(state, "eject", move |state, _cancel| do_eject(state)).await
}

#[tauri::command]
async fn set_library_root(
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<AppSnapshot, String> {
    let state = state.inner().clone();
    run_operation(state, "library", move |state, _cancel| {
        do_set_library_root(state, &path)
    })
    .await
}

/// Cancela solo la operación cancelable identificada por `token`.
/// Un token viejo o una operación no cancelable nunca tocan la siguiente.
#[tauri::command]
fn cancel_operation(state: State<'_, Arc<AppState>>, token: u64) -> Result<CancelResponse, String> {
    let state = state.inner().clone();
    let (op, already_requested) = {
        let mut machine = lock(&state.op);
        match machine.request_cancel(token) {
            CancelDecision::Accepted {
                op,
                already_requested,
            } => (op, already_requested),
            CancelDecision::Rejected(message) => {
                return Ok(CancelResponse {
                    accepted: false,
                    already_requested: false,
                    message: message.to_string(),
                });
            }
        }
    };
    if already_requested {
        return Ok(CancelResponse {
            accepted: true,
            already_requested: true,
            message: "La cancelación ya estaba solicitada.".to_string(),
        });
    }
    if let Ok(catalog) = Catalog::open(&state.db_path) {
        let _ = catalog.record_event(
            "cancel_requested",
            Some(&json!({"token": token, "kind": op.kind})),
        );
    }
    append_log_event(
        &logs_dir(),
        "cancel_requested",
        json!({"token": token, "kind": op.kind}),
    );
    Ok(CancelResponse {
        accepted: true,
        already_requested: false,
        message: "Cancelación solicitada; se detendrá al cerrar el bloque actual.".to_string(),
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let state = AppState::new().map_err(|err| -> Box<dyn std::error::Error> {
                Box::new(std::io::Error::other(err))
            })?;
            app.manage(Arc::new(state));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            list_volumes,
            get_progress,
            mount_and_scan,
            scan_folder,
            copy_selected,
            run_cleanup,
            eject_volume,
            set_library_root,
            cancel_operation
        ])
        .run(tauri::generate_context!())
        .expect("error al iniciar DJI Data Manager");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(machine: &mut OpMachine, kind: &'static str) -> ActiveOperation {
        machine
            .begin(kind, "2026-12-27T00:00:00.000-03:00".to_string())
            .unwrap()
    }

    #[test]
    fn cancelar_dos_veces_es_idempotente_y_fin_vuelve_a_idle() {
        let mut machine = OpMachine::new();
        let op = start(&mut machine, "copy");
        assert!(machine.is_busy());
        assert!(machine.begin("cleanup", "x".to_string()).is_err());
        let first = machine.request_cancel(op.token);
        assert!(matches!(
            first,
            CancelDecision::Accepted {
                already_requested: false,
                ..
            }
        ));
        assert!(op.cancel.load(Ordering::SeqCst));
        let second = machine.request_cancel(op.token);
        assert!(matches!(
            second,
            CancelDecision::Accepted {
                already_requested: true,
                ..
            }
        ));
        let view = machine.current_view().unwrap();
        assert!(view.cancel_requested && view.cancelable);
        machine.finish(op.token);
        assert!(!machine.is_busy());
        assert!(machine.current_view().is_none());
    }

    #[test]
    fn token_viejo_o_ocioso_no_contamina_la_operacion_siguiente() {
        let mut machine = OpMachine::new();
        // Ocioso: rechazado.
        assert!(matches!(
            machine.request_cancel(1),
            CancelDecision::Rejected(_)
        ));
        let first = start(&mut machine, "copy");
        machine.finish(first.token);
        // Token viejo con la máquina ociosa: rechazado.
        assert!(matches!(
            machine.request_cancel(first.token),
            CancelDecision::Rejected(_)
        ));
        // Nueva operación: token distinto y flag limpio.
        let second = start(&mut machine, "cleanup");
        assert_ne!(first.token, second.token);
        assert!(!second.cancel.load(Ordering::SeqCst));
        // El token viejo no toca la operación nueva ni la pasa a CancelRequested.
        assert!(matches!(
            machine.request_cancel(first.token),
            CancelDecision::Rejected(_)
        ));
        assert!(!second.cancel.load(Ordering::SeqCst));
        assert!(!machine.current_view().unwrap().cancel_requested);
        // El token correcto sí la cancela.
        assert!(matches!(
            machine.request_cancel(second.token),
            CancelDecision::Accepted {
                already_requested: false,
                ..
            }
        ));
        assert!(second.cancel.load(Ordering::SeqCst));
        machine.finish(second.token);
        // Un finish con token viejo no cierra la operación siguiente.
        let third = start(&mut machine, "copy");
        machine.finish(second.token);
        assert!(machine.is_busy());
        machine.finish(third.token);
        assert!(!machine.is_busy());
    }

    #[test]
    fn velocidad_sostenida_entre_polls_sin_progreso_y_limpia_tras_1s() {
        let start = Instant::now();
        let mut tracker = ProgressTracker {
            job_id: Some(1),
            observed_at: Some(start),
            last_at: Some(start),
            last_bytes: 0,
            last_progress_at: Some(start),
            ewma_bps: None,
        };
        let mib = 1024.0 * 1024.0;
        let first =
            update_speed_tracker(&mut tracker, start + Duration::from_millis(200), 64 << 20)
                .expect("primera velocidad");
        let expected_first = 64.0 * mib / 0.2;
        assert!(
            (first - expected_first).abs() < 1.0,
            "{first} vs {expected_first}"
        );
        // Poll sin bytes nuevos: mantiene la velocidad anterior.
        assert_eq!(
            update_speed_tracker(&mut tracker, start + Duration::from_millis(400), 64 << 20),
            Some(first)
        );
        // A los 950 ms del último progreso todavía la mantiene.
        assert_eq!(
            update_speed_tracker(&mut tracker, start + Duration::from_millis(1150), 64 << 20),
            Some(first)
        );
        // Pasado 1 s sin progreso, se limpia (no queda en 0).
        assert_eq!(
            update_speed_tracker(&mut tracker, start + Duration::from_millis(1250), 64 << 20),
            None
        );
        // Al volver el progreso, el delta se mide desde el último cambio real (1,25 s).
        let resumed =
            update_speed_tracker(&mut tracker, start + Duration::from_millis(1450), 128 << 20)
                .expect("velocidad al reanudar");
        let expected = 64.0 * mib / 1.25;
        assert!((resumed - expected).abs() < 1.0, "{resumed} vs {expected}");
    }

    #[test]
    fn montar_y_escanear_no_son_cancelables_y_no_cambian_de_estado() {
        let mut machine = OpMachine::new();
        for kind in ["mount", "scan", "eject", "library"] {
            let op = start(&mut machine, kind);
            assert!(!op.cancelable);
            assert!(matches!(
                machine.request_cancel(op.token),
                CancelDecision::Rejected(_)
            ));
            assert!(!op.cancel.load(Ordering::SeqCst));
            let view = machine.current_view().unwrap();
            assert!(!view.cancelable && !view.cancel_requested);
            machine.finish(op.token);
            assert!(!machine.is_busy());
        }
    }
}
