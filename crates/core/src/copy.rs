//! Motor de copia verificada y asignación del tag `secure-delete` de cámara.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dji_media::{MediaKind, captured_at_from, date_part, group_for_rel_path, year_part};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use crate::catalog::{
    Catalog, has_verified_local, insert_event, tag_for_object, verified_local_backings,
};
use crate::fsutil::{
    COPY_BUFFER_BYTES, PathCheck, check_camera_rel_path, check_local_rel_path, clean_stale_temps,
    fsync_dir, hash_file_cancellable_with_buf, mtime_ns, now_iso, rename_noreplace, temp_file_name,
};
use crate::model::{CopyOutcome, JobView};
use crate::telemetry::{CopyItemMetrics, CopyJobAcc, JsonlLog, RunOptions};
use crate::{Error, Result};

const PROGRESS_FLUSH_BYTES: u64 = 64 * 1024 * 1024;
const PROGRESS_FLUSH_INTERVAL: Duration = Duration::from_millis(250);

/// Agrupa las actualizaciones de progreso en SQLite (no son datos críticos):
/// como máximo una escritura cada 64 MiB o 250 ms, en vez de una por chunk.
struct ProgressThrottle {
    last_flush: Instant,
    bytes_since_flush: u64,
}

impl ProgressThrottle {
    fn new() -> Self {
        Self {
            last_flush: Instant::now(),
            bytes_since_flush: 0,
        }
    }

    fn note(&mut self, bytes: u64) -> bool {
        self.bytes_since_flush += bytes;
        if self.bytes_since_flush >= PROGRESS_FLUSH_BYTES
            || self.last_flush.elapsed() >= PROGRESS_FLUSH_INTERVAL
        {
            self.bytes_since_flush = 0;
            self.last_flush = Instant::now();
            true
        } else {
            false
        }
    }
}

struct CopyInput {
    object_id: i64,
    rel_path: String,
    kind: MediaKind,
    size_bytes: i64,
    mtime_ns: i64,
    media_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemResultKind {
    Copied,
    Reused,
    Skipped,
}

impl ItemResultKind {
    fn as_str(self) -> &'static str {
        match self {
            ItemResultKind::Copied => "copied",
            ItemResultKind::Reused => "reused",
            ItemResultKind::Skipped => "skipped",
        }
    }
}

struct ItemSuccess {
    kind: ItemResultKind,
    bytes_copied: u64,
    tags_assigned: usize,
    local_object_id: i64,
    /// true si la transacción de publicación ya dejó `job_items` en done.
    job_item_recorded: bool,
}

impl Catalog {
    /// Copia una selección de objetos de cámara originales (JPG/DNG/MP4) a la
    /// biblioteca local, verifica releyendo el destino y solo entonces asigna
    /// `secure-delete` a la copia de cámara (y a su LRF compañero si es MP4).
    ///
    /// No borra archivos de la cámara: eso lo hace `cleanup_volume` tras
    /// revalidar todo. `cancel` se revisa entre chunks, durante la relectura,
    /// durante colisiones y antes de publicar.
    pub fn copy_objects(
        &mut self,
        camera_object_ids: &[i64],
        library_root: &Path,
        cancel: &AtomicBool,
    ) -> Result<CopyOutcome> {
        self.copy_objects_with_options(
            camera_object_ids,
            library_root,
            cancel,
            &RunOptions::default(),
        )
    }

    /// Igual que `copy_objects`, con opciones de telemetría/log y contexto USB.
    pub fn copy_objects_with_options(
        &mut self,
        camera_object_ids: &[i64],
        library_root: &Path,
        cancel: &AtomicBool,
        options: &RunOptions,
    ) -> Result<CopyOutcome> {
        let mut unique_ids = Vec::new();
        let mut seen = HashSet::new();
        for id in camera_object_ids {
            if seen.insert(*id) {
                unique_ids.push(*id);
            }
        }
        if unique_ids.is_empty() {
            return Err(Error::InvalidInput(
                "no hay objetos seleccionados para copiar".to_string(),
            ));
        }

        let mut inputs: Vec<CopyInput> = Vec::new();
        let mut volume_id: Option<i64> = None;
        for object_id in &unique_ids {
            let row = self
                .conn
                .query_row(
                    "SELECT o.kind, o.location, o.volume_id, o.rel_path, o.size_bytes, o.mtime_ns,
                            o.state, o.media_id, v.kind, v.last_mount_path
                     FROM objects o JOIN volumes v ON v.id = o.volume_id WHERE o.id = ?1",
                    params![object_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, Option<i64>>(7)?,
                            row.get::<_, String>(8)?,
                            row.get::<_, String>(9)?,
                        ))
                    },
                )
                .optional()?
                .ok_or(Error::ObjectNotFound(*object_id))?;
            let (
                kind_str,
                location,
                vol_id,
                rel_path,
                size_bytes,
                mtime,
                state,
                media_id,
                vol_kind,
                _mount,
            ) = row;
            if location != "camera" || vol_kind != "camera" {
                return Err(Error::InvalidInput(format!(
                    "el objeto {object_id} no es una copia de cámara"
                )));
            }
            let Some(kind) = MediaKind::from_db(&kind_str) else {
                return Err(Error::InvalidInput(format!("tipo desconocido: {kind_str}")));
            };
            if kind.is_proxy() {
                return Err(Error::InvalidInput(format!(
                    "el objeto {object_id} es un LRF proxy y no se copia"
                )));
            }
            if state != "present" {
                return Err(Error::InvalidInput(format!(
                    "el objeto {object_id} no está presente en la cámara (estado {state})"
                )));
            }
            if let Some(prev) = volume_id {
                if prev != vol_id {
                    return Err(Error::InvalidInput(
                        "todos los objetos deben pertenecer al mismo volumen de cámara".to_string(),
                    ));
                }
            } else {
                volume_id = Some(vol_id);
            }
            inputs.push(CopyInput {
                object_id: *object_id,
                rel_path,
                kind,
                size_bytes,
                mtime_ns: mtime,
                media_id,
            });
        }
        let volume_id = volume_id.expect("hay al menos un objeto");

        let volume = self.volume_by_id(volume_id)?;
        if volume.kind != "camera" {
            return Err(Error::InvalidInput(
                "el volumen no es de cámara".to_string(),
            ));
        }
        let mount_root = fs::canonicalize(&volume.last_mount_path).map_err(|err| {
            Error::InvalidInput(format!(
                "la fuente de cámara no está disponible en {}: {err}",
                volume.last_mount_path
            ))
        })?;
        if let Some(path_identity) = volume.identity.strip_prefix("path:")
            && fs::canonicalize(path_identity).ok().as_deref() != Some(mount_root.as_path())
        {
            return Err(Error::InvalidInput(
                "la identidad del volumen no coincide con la ruta montada".to_string(),
            ));
        }
        if !mount_root.join("DCIM").is_dir() {
            return Err(Error::NoDcim(mount_root.to_string_lossy().to_string()));
        }

        // Biblioteca: crear/canonicalizar, registrar volumen local y limpiar
        // temporales abandonados por procesos muertos.
        fs::create_dir_all(library_root)?;
        let library_canon = fs::canonicalize(library_root)?;
        self.set_setting("library_root", &library_canon.to_string_lossy())?;
        let local_volume_id = self.ensure_local_volume(&library_canon)?;
        let _ = clean_stale_temps(&library_canon);

        let logger = options.log_dir.as_deref().map(JsonlLog::new);
        let log = |event: &str, fields: serde_json::Value| {
            if let Some(logger) = &logger {
                logger.log(event, fields);
            }
        };

        // Job persistente + items.
        let total_bytes: u64 = inputs.iter().map(|i| i.size_bytes.max(0) as u64).sum();
        let payload = json!({
            "volumeId": volume_id,
            "sourceRoot": mount_root.to_string_lossy(),
            "objectIds": inputs.iter().map(|i| i.object_id).collect::<Vec<_>>(),
        });
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO jobs(type, state, payload, created_at) VALUES ('copy', 'queued', ?1, ?2)",
            params![payload.to_string(), now],
        )?;
        let job_id = self.conn.last_insert_rowid();
        for input in &inputs {
            self.conn.execute(
                "INSERT INTO job_items(job_id, object_id, state, bytes_done, total_bytes)
                 VALUES (?1, ?2, 'queued', 0, ?3)",
                params![job_id, input.object_id, input.size_bytes],
            )?;
        }
        self.conn.execute(
            "UPDATE jobs SET state = 'running', started_at = ?1, attempts = attempts + 1 WHERE id = ?2",
            params![now_iso(), job_id],
        )?;
        let item_ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM job_items WHERE job_id = ?1 ORDER BY id")?;
            let rows = stmt.query_map(params![job_id], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<i64>>>()?
        };

        let trigger = options.trigger_name();
        log(
            "job_started",
            json!({
                "jobId": job_id,
                "kind": "copy",
                "trigger": trigger,
                "itemCount": inputs.len(),
                "bytesTotal": total_bytes,
                "sourceRoot": mount_root.to_string_lossy(),
                "libraryRoot": library_canon.to_string_lossy(),
                "device": options.device,
                "usb": options.usb,
            }),
        );

        // Preflight de espacio.
        let needed = total_bytes;
        match free_space_for_library(&library_canon) {
            Ok(available) => {
                let margin: u64 = 16 * 1024 * 1024;
                if available < needed.saturating_add(margin) {
                    let message = format!(
                        "espacio insuficiente: se necesitan {needed} bytes (+16 MiB de margen) y hay {available} disponibles"
                    );
                    self.fail_job(job_id, &message, Some(&json!({"error": message})))?;
                    log(
                        "job_finished",
                        json!({"jobId": job_id, "kind": "copy", "state": "failed", "error": message}),
                    );
                    return Err(Error::InsufficientSpace { needed, available });
                }
            }
            Err(err) => {
                let message = format!("no se pudo consultar espacio libre: {err}");
                self.fail_job(job_id, &message, None)?;
                log(
                    "job_finished",
                    json!({"jobId": job_id, "kind": "copy", "state": "failed", "error": message}),
                );
                return Err(err);
            }
        }

        let mut outcome = CopyOutcome {
            job_id,
            state: "done".to_string(),
            copied: 0,
            reused: 0,
            skipped: 0,
            failed: 0,
            tags_assigned: 0,
            bytes_copied: 0,
            errors: Vec::new(),
        };
        let mut cancelled = false;
        let mut acc = CopyJobAcc::new(total_bytes, options);
        let mut progress = ProgressThrottle::new();
        // Un solo buffer de 16 MiB por job en vez de uno por archivo/fase.
        let mut io_buffer = vec![0u8; COPY_BUFFER_BYTES];
        // Métricas finales por ítem: se persisten en un único commit al cerrar el job.
        let mut final_item_metrics: Vec<(i64, String)> = Vec::new();

        for (index, input) in inputs.iter().enumerate() {
            let item_id = item_ids[index];
            let kind_name = input.kind.as_str();
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                acc.mark_cancel_detected();
                acc.record_cancelled();
                self.finish_item(
                    item_id,
                    "cancelled",
                    Some("cancelado por el usuario"),
                    None,
                    None,
                    None,
                )?;
                log(
                    "item_finished",
                    json!({
                        "jobId": job_id, "itemId": item_id, "objectId": input.object_id,
                        "relPath": input.rel_path, "kind": kind_name, "state": "cancelled",
                    }),
                );
                continue;
            }
            let started_at = now_iso();
            let mut metrics = CopyItemMetrics::default();
            let started = Instant::now();
            let result = self.copy_one(
                job_id,
                item_id,
                input,
                volume_id,
                &mount_root,
                local_volume_id,
                &library_canon,
                cancel,
                &mut metrics,
                &mut acc,
                &mut progress,
                &started_at,
                &mut io_buffer,
            );
            metrics.wall_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            metrics.finish_bps();
            let metrics_json = serde_json::to_string(&metrics).ok();
            if let Some(json) = metrics_json.as_deref() {
                final_item_metrics.push((item_id, json.to_string()));
            }
            match result {
                Ok(success) => {
                    match success.kind {
                        ItemResultKind::Copied => {
                            outcome.copied += 1;
                            outcome.bytes_copied += success.bytes_copied;
                        }
                        ItemResultKind::Reused => {
                            outcome.reused += 1;
                            outcome.bytes_copied += success.bytes_copied;
                        }
                        ItemResultKind::Skipped => outcome.skipped += 1,
                    }
                    outcome.tags_assigned += success.tags_assigned;
                    acc.record_item(
                        success.kind.as_str(),
                        input.object_id,
                        &input.rel_path,
                        kind_name,
                        &metrics,
                    );
                    if !success.job_item_recorded {
                        self.finish_item(
                            item_id,
                            "done",
                            None,
                            metrics_json.as_deref(),
                            Some(input.size_bytes),
                            Some(&started_at),
                        )?;
                    }
                    log(
                        "item_finished",
                        json!({
                            "jobId": job_id, "itemId": item_id, "objectId": input.object_id,
                            "relPath": input.rel_path, "kind": kind_name,
                            "state": success.kind.as_str(), "bytes": metrics.bytes,
                            "metrics": metrics,
                        }),
                    );
                    let _ = success.local_object_id;
                }
                Err(CopyError::Cancelled) => {
                    cancelled = true;
                    acc.mark_cancel_detected();
                    acc.record_item(
                        "cancelled",
                        input.object_id,
                        &input.rel_path,
                        kind_name,
                        &metrics,
                    );
                    self.finish_item(
                        item_id,
                        "cancelled",
                        Some("cancelado por el usuario"),
                        metrics_json.as_deref(),
                        None,
                        Some(&started_at),
                    )?;
                    log(
                        "item_finished",
                        json!({
                            "jobId": job_id, "itemId": item_id, "objectId": input.object_id,
                            "relPath": input.rel_path, "kind": kind_name,
                            "state": "cancelled", "metrics": metrics,
                        }),
                    );
                }
                Err(CopyError::Fatal(message)) => {
                    outcome.failed += 1;
                    outcome
                        .errors
                        .push(format!("{}: {message}", input.rel_path));
                    acc.record_item(
                        "failed",
                        input.object_id,
                        &input.rel_path,
                        kind_name,
                        &metrics,
                    );
                    self.finish_item(
                        item_id,
                        "failed",
                        Some(&message),
                        metrics_json.as_deref(),
                        None,
                        Some(&started_at),
                    )?;
                    let _ = insert_event(
                        &self.conn,
                        "copy_failed",
                        Some(input.object_id),
                        None,
                        None,
                        Some(&json!({"relPath": input.rel_path, "error": message})),
                    );
                    log(
                        "item_finished",
                        json!({
                            "jobId": job_id, "itemId": item_id, "objectId": input.object_id,
                            "relPath": input.rel_path, "kind": kind_name,
                            "state": "failed", "error": message, "metrics": metrics,
                        }),
                    );
                }
            }
        }

        // Las métricas por ítem incluyen el commit real de cada tag/evento; se
        // actualizan en un solo commit extra por job (no por ítem).
        let _ = self.finalize_item_metrics(&final_item_metrics);
        if cancelled {
            acc.mark_cancel_detected();
        }
        outcome.state = if cancelled {
            "cancelled".to_string()
        } else if outcome.failed > 0 {
            "failed".to_string()
        } else {
            "done".to_string()
        };
        let error_text = if outcome.errors.is_empty() {
            None
        } else {
            Some(outcome.errors.join("; "))
        };
        let (bytes_copied_acc, bytes_verified_acc) = acc.copied_and_verified_bytes();
        let metrics_value = acc.finish();
        if let Some(ack_ms) = metrics_value.get("cancelAckMs").and_then(|v| v.as_u64()) {
            let _ = insert_event(
                &self.conn,
                "cancel_acknowledged",
                None,
                None,
                None,
                Some(&json!({"jobId": job_id, "kind": "copy", "latencyMs": ack_ms})),
            );
        }
        let result_json = serde_json::to_value(&outcome)?;
        self.conn.execute(
            "UPDATE jobs SET state = ?1, error = ?2, result = ?3, finished_at = ?4, metrics = ?5 WHERE id = ?6",
            params![
                outcome.state,
                error_text,
                result_json.to_string(),
                now_iso(),
                metrics_value.to_string(),
                job_id
            ],
        )?;
        let _ = insert_event(
            &self.conn,
            "copy_job_finished",
            None,
            None,
            None,
            Some(&result_json),
        );
        log(
            "job_finished",
            json!({
                "jobId": job_id,
                "kind": "copy",
                "state": outcome.state,
                "elapsedMs": metrics_value.get("elapsedMs"),
                "copied": outcome.copied,
                "reused": outcome.reused,
                "skipped": outcome.skipped,
                "failed": outcome.failed,
                "tagsAssigned": outcome.tags_assigned,
                "bytesCopied": bytes_copied_acc,
                "bytesVerified": bytes_verified_acc,
                "errors": outcome.errors,
                "metrics": metrics_value,
            }),
        );
        Ok(outcome)
    }

    /// Persiste las métricas finales de todos los ítems del job en un solo commit.
    /// Es telemetría best-effort: un fallo no cambia el resultado de la copia/limpieza.
    pub(crate) fn finalize_item_metrics(&mut self, updates: &[(i64, String)]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE job_items SET metrics = ?1 WHERE id = ?2")?;
            for (item_id, json) in updates {
                stmt.execute(params![json, item_id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_item(
        &self,
        item_id: i64,
        state: &str,
        error: Option<&str>,
        metrics_json: Option<&str>,
        bytes_done: Option<i64>,
        started_at: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE job_items SET state = ?1, error = ?2, metrics = ?3,
                    finished_at = ?4,
                    started_at = COALESCE(?5, started_at),
                    bytes_done = CASE WHEN ?6 IS NOT NULL THEN ?6 ELSE bytes_done END
             WHERE id = ?7",
            params![
                state,
                error,
                metrics_json,
                now_iso(),
                started_at,
                bytes_done,
                item_id
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_one(
        &mut self,
        job_id: i64,
        item_id: i64,
        input: &CopyInput,
        volume_id: i64,
        mount_root: &Path,
        local_volume_id: i64,
        library_canon: &Path,
        cancel: &AtomicBool,
        metrics: &mut CopyItemMetrics,
        acc: &mut CopyJobAcc,
        progress: &mut ProgressThrottle,
        item_started_at: &str,
        buffer: &mut [u8],
    ) -> std::result::Result<ItemSuccess, CopyError> {
        // 1. Revalidar la fuente contra la firma registrada.
        let checked = check_camera_rel_path(mount_root, &input.rel_path);
        let (source_path, source_metadata) = match checked {
            PathCheck::Present { path, metadata } => {
                if metadata.len() != input.size_bytes.max(0) as u64
                    || mtime_ns(&metadata) != input.mtime_ns
                {
                    return Err(CopyError::Fatal(
                        "la fuente cambió desde el escaneo; reescaneá la cámara".to_string(),
                    ));
                }
                (path, metadata)
            }
            PathCheck::Absent => {
                return Err(CopyError::Fatal(
                    "el archivo ya no existe en la cámara".to_string(),
                ));
            }
            PathCheck::Unsafe(reason) => return Err(CopyError::Fatal(reason)),
        };

        // 2. Si ya existe copia local verificada y el objeto de cámara ya tiene tag,
        //    no recopiar (idempotencia). Se revalida que el archivo local exista.
        let existing_tag = tag_for_object(&self.conn, input.object_id)
            .map_err(|err| CopyError::Fatal(format!("SQLite: {err}")))?;
        if existing_tag.is_some()
            && let Some(media_id) = input.media_id
            && has_verified_local(&self.conn, Some(media_id))
                .map_err(|err| CopyError::Fatal(format!("SQLite: {err}")))?
        {
            let expected = self
                .conn
                .query_row(
                    "SELECT blake3, size_bytes FROM media WHERE id = ?1",
                    params![media_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(|err| CopyError::Fatal(format!("SQLite: {err}")))?;
            let backings = verified_local_backings(&self.conn, media_id)
                .map_err(|err| CopyError::Fatal(format!("SQLite: {err}")))?;
            if let Some((expected_hash, expected_size)) = expected {
                for backing in backings {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(CopyError::Cancelled);
                    }
                    if let Ok(local_vol) = self.volume_by_id(backing.volume_id)
                        && let Ok(local_root) = fs::canonicalize(&local_vol.last_mount_path)
                        && let PathCheck::Present { path, metadata } =
                            check_local_rel_path(&local_root, &backing.rel_path)
                        && metadata.len() == expected_size.max(0) as u64
                    {
                        let verify_start = Instant::now();
                        let hashed = hash_file_cancellable_with_buf(&path, cancel, buffer);
                        metrics.verify_ms +=
                            verify_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
                        match hashed {
                            Ok(Some((actual_hash, actual_size)))
                                if actual_size == expected_size.max(0) as u64
                                    && actual_hash == expected_hash =>
                            {
                                return Ok(ItemSuccess {
                                    kind: ItemResultKind::Skipped,
                                    bytes_copied: 0,
                                    tags_assigned: 0,
                                    local_object_id: backing.object_id,
                                    job_item_recorded: false,
                                });
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => return Err(CopyError::Cancelled),
                            Err(_) => {}
                        }
                    }
                }
            }
        }

        // 3. Fecha de captura y rutas destino.
        let file_name = input.rel_path.rsplit('/').next().unwrap_or("archivo");
        let parent_rel = input
            .rel_path
            .strip_prefix("DCIM/")
            .and_then(|rest| rest.rsplit_once('/').map(|(dir, _)| dir.to_string()))
            .unwrap_or_default();
        let source_mtime_secs = source_metadata.mtime();
        let captured_at = captured_at_from(file_name, source_mtime_secs);
        let dest_dir = destination_dir_for(library_canon, &parent_rel, &captured_at);
        fs::create_dir_all(&dest_dir).map_err(|err| {
            CopyError::Fatal(format!("no se pudo crear {}: {err}", dest_dir.display()))
        })?;
        let dest_dir = fs::canonicalize(&dest_dir).map_err(|err| {
            CopyError::Fatal(format!("no se pudo resolver {}: {err}", dest_dir.display()))
        })?;
        if !dest_dir.starts_with(library_canon) {
            return Err(CopyError::Fatal(
                "el directorio destino escapó de la biblioteca".to_string(),
            ));
        }

        // 4. Copiar a temporal en la misma carpeta, con BLAKE3 incremental, fsync
        //    y progreso por chunk (16 MiB).
        if cancel.load(Ordering::SeqCst) {
            return Err(CopyError::Cancelled);
        }
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let temp_name = temp_file_name(std::process::id(), job_id, input.object_id, nonce);
        let temp_path = dest_dir.join(&temp_name);
        let mut temp_cleanup = TempGuard::new(temp_path.clone());
        let (blake3_hex, bytes_copied) = copy_to_temp(
            &source_path,
            &temp_path,
            &self.conn,
            item_id,
            cancel,
            metrics,
            acc,
            progress,
            buffer,
        )?;

        // 5. Releer el temporal completo y comparar tamaño + hash (cancelable).
        if cancel.load(Ordering::SeqCst) {
            return Err(CopyError::Cancelled);
        }
        let verify_start = Instant::now();
        let verified = hash_file_cancellable_with_buf(&temp_path, cancel, buffer);
        metrics.verify_ms += verify_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let (verify_hash, verify_size) = match verified {
            Ok(Some(value)) => value,
            Ok(None) => return Err(CopyError::Cancelled),
            Err(err) => return Err(CopyError::Fatal(format!("relectura falló: {err}"))),
        };
        if verify_size != bytes_copied || verify_hash != blake3_hex {
            return Err(CopyError::Fatal(
                "la relectura del temporal no coincide en tamaño/hash".to_string(),
            ));
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(CopyError::Cancelled);
        }

        // 6. Publicación atómica sin sobrescritura; colisiones por hash.
        let publish_start = Instant::now();
        let published = publish_no_clobber(
            &temp_path,
            &dest_dir,
            file_name,
            bytes_copied,
            &blake3_hex,
            cancel,
            buffer,
        );
        metrics.publish_ms += publish_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let (final_path, _candidate_name, final_meta, reused_existing) = match published {
            Ok(value) => value,
            Err(PublishError::Cancelled) => return Err(CopyError::Cancelled),
            Err(PublishError::Fatal(message)) => return Err(CopyError::Fatal(message)),
        };
        temp_cleanup.disarm();
        let _ = fsync_dir(&dest_dir);
        if final_meta.len() != bytes_copied {
            return Err(CopyError::Fatal(
                "el archivo publicado no tiene el tamaño esperado".to_string(),
            ));
        }
        let final_rel_str = relative_to_library(library_canon, &final_path)
            .ok_or_else(|| CopyError::Fatal("ruta destino fuera de la biblioteca".to_string()))?;
        metrics.bytes = bytes_copied;

        // 7. Transacción: media + captura + copia local verificada + tag de cámara.
        //    Frontera atómica: una vez publicado el archivo, se completa el
        //    registro y el tag aunque la cancelación llegue en este instante.
        let db_start = Instant::now();
        let tx = self
            .conn
            .transaction()
            .map_err(|err| CopyError::Fatal(format!("SQLite: {err}")))?;
        let tx_body = (|| -> std::result::Result<(i64, usize), String> {
            let now = now_iso();
            // Consistencia: si la cámara ya tenía un media_id, debe ser el mismo contenido.
            if let Some(prev_media_id) = input.media_id {
                let prev: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT blake3, size_bytes FROM media WHERE id = ?1",
                        params![prev_media_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|err| format!("SQLite: {err}"))?;
                if prev.as_ref() != Some(&(blake3_hex.clone(), bytes_copied as i64)) {
                    return Err(
                        "el contenido actual no coincide con la verificación previa de la cámara"
                            .to_string(),
                    );
                }
            }
            let media_kind = match input.kind {
                MediaKind::Jpeg => "jpeg",
                MediaKind::Dng => "dng",
                MediaKind::Mp4 => "mp4",
                MediaKind::Lrf => return Err("LRF no se copia".to_string()),
            };
            tx.execute(
                "INSERT INTO media(blake3, size_bytes, kind, original_name, captured_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(blake3, size_bytes) DO NOTHING",
                params![
                    blake3_hex,
                    bytes_copied as i64,
                    media_kind,
                    file_name,
                    captured_at,
                    now
                ],
            )
            .map_err(|err| format!("SQLite: {err}"))?;
            let media_id: i64 = tx
                .query_row(
                    "SELECT id FROM media WHERE blake3 = ?1 AND size_bytes = ?2",
                    params![blake3_hex, bytes_copied as i64],
                    |row| row.get(0),
                )
                .map_err(|err| format!("SQLite: {err}"))?;

            if let Some(group) = group_for_rel_path(&input.rel_path) {
                tx.execute(
                    "INSERT INTO captures(kind, captured_at, group_key, created_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(group_key) DO NOTHING",
                    params![group.capture_kind, captured_at, group.group_key, now],
                )
                .map_err(|err| format!("SQLite: {err}"))?;
                let capture_id: i64 = tx
                    .query_row(
                        "SELECT id FROM captures WHERE group_key = ?1",
                        params![group.group_key],
                        |row| row.get(0),
                    )
                    .map_err(|err| format!("SQLite: {err}"))?;
                tx.execute(
                    "INSERT OR IGNORE INTO capture_media(capture_id, media_id) VALUES (?1, ?2)",
                    params![capture_id, media_id],
                )
                .map_err(|err| format!("SQLite: {err}"))?;
            }

            let local_mtime_ns = fs::symlink_metadata(&final_path)
                .map(|meta| mtime_ns(&meta))
                .map_err(|err| format!("stat destino: {err}"))?;
            tx.execute(
                "INSERT INTO objects(media_id, kind, location, volume_id, rel_path, size_bytes, mtime_ns,
                        blake3, state, verified_at, parent_object_id, created_at, updated_at)
                 VALUES (?1, ?2, 'local', ?3, ?4, ?5, ?6, ?7, 'present', ?8, NULL, ?9, ?9)
                 ON CONFLICT(location, volume_id, rel_path) DO UPDATE SET
                    media_id = excluded.media_id,
                    kind = excluded.kind,
                    size_bytes = excluded.size_bytes,
                    mtime_ns = excluded.mtime_ns,
                    blake3 = excluded.blake3,
                    state = 'present',
                    verified_at = excluded.verified_at,
                    deleted_at = NULL,
                    updated_at = excluded.updated_at
                 WHERE objects.location = 'local'",
                params![
                    media_id,
                    media_kind,
                    local_volume_id,
                    final_rel_str,
                    bytes_copied as i64,
                    local_mtime_ns,
                    blake3_hex,
                    now,
                    now
                ],
            )
            .map_err(|err| format!("SQLite: {err}"))?;
            let local_object_id: i64 = tx
                .query_row(
                    "SELECT id FROM objects WHERE location = 'local' AND volume_id = ?1 AND rel_path = ?2",
                    params![local_volume_id, final_rel_str],
                    |row| row.get(0),
                )
                .map_err(|err| format!("SQLite: {err}"))?;

            tx.execute(
                "UPDATE objects SET media_id = ?1, updated_at = ?2 WHERE id = ?3 AND location = 'camera'",
                params![media_id, now, input.object_id],
            )
            .map_err(|err| format!("SQLite: {err}"))?;

            // Asignación de tag: SOLO acá, dentro de la transacción que registra una
            // copia local ya publicada y verificada (tamaño + BLAKE3 releídos).
            let mut tags_assigned = 0usize;
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO object_tags(object_id, tag, assigned_by, reason, assigned_at)
                     VALUES (?1, 'secure-delete', 'system', 'verified_local_copy', ?2)",
                    params![input.object_id, now],
                )
                .map_err(|err| format!("SQLite: {err}"))?;
            if inserted > 0 {
                tags_assigned += 1;
                insert_event(
                    &tx,
                    "tag_assigned",
                    Some(input.object_id),
                    Some(media_id),
                    None,
                    Some(&json!({
                        "tag": "secure-delete",
                        "assignedBy": "system",
                        "reason": "verified_local_copy",
                        "relPath": input.rel_path,
                    })),
                )
                .map_err(|err| format!("SQLite: {err}"))?;
            }

            // LRF compañero: recibe tag cuando el MP4 tiene copia verificada.
            if input.kind == MediaKind::Mp4 {
                let mut stmt = tx
                    .prepare(
                        "SELECT id, rel_path FROM objects
                         WHERE location = 'camera' AND volume_id = ?1 AND kind = 'lrf'
                           AND parent_object_id = ?2 AND state = 'present'",
                    )
                    .map_err(|err| format!("SQLite: {err}"))?;
                let lrfs: Vec<(i64, String)> = stmt
                    .query_map(params![volume_id, input.object_id], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .map_err(|err| format!("SQLite: {err}"))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|err| format!("SQLite: {err}"))?;
                drop(stmt);
                for (lrf_id, lrf_path) in lrfs {
                    let inserted = tx
                        .execute(
                            "INSERT OR IGNORE INTO object_tags(object_id, tag, assigned_by, reason, assigned_at)
                             VALUES (?1, 'secure-delete', 'system', 'companion_mp4_verified', ?2)",
                            params![lrf_id, now],
                        )
                        .map_err(|err| format!("SQLite: {err}"))?;
                    if inserted > 0 {
                        tags_assigned += 1;
                        insert_event(
                            &tx,
                            "tag_assigned",
                            Some(lrf_id),
                            None,
                            None,
                            Some(&json!({
                                "tag": "secure-delete",
                                "assignedBy": "system",
                                "reason": "companion_mp4_verified",
                                "relPath": lrf_path,
                            })),
                        )
                        .map_err(|err| format!("SQLite: {err}"))?;
                    }
                }
            }

            insert_event(
                &tx,
                "copy_verified",
                Some(local_object_id),
                Some(media_id),
                Some(bytes_copied as i64),
                Some(&json!({
                    "cameraObjectId": input.object_id,
                    "localObjectId": local_object_id,
                    "relPath": input.rel_path,
                    "localRelPath": final_rel_str,
                    "blake3": blake3_hex,
                    "reusedExisting": reused_existing,
                })),
            )
            .map_err(|err| format!("SQLite: {err}"))?;

            // Mismo commit que el tag: el ítem queda done con su métrica.
            let db_before_commit =
                metrics.db_ms + db_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
            let mut persisted = metrics.clone();
            persisted.db_ms = db_before_commit;
            persisted.wall_ms = persisted
                .copy_ms
                .saturating_add(persisted.fsync_ms)
                .saturating_add(persisted.verify_ms)
                .saturating_add(persisted.publish_ms)
                .saturating_add(persisted.db_ms);
            persisted.finish_bps();
            let persisted_json = serde_json::to_string(&persisted).ok();
            let changed = tx
                .execute(
                    "UPDATE job_items SET state = 'done', error = NULL, bytes_done = ?1,
                            started_at = COALESCE(started_at, ?2), finished_at = ?3, metrics = ?4
                     WHERE id = ?5",
                    params![
                        bytes_copied as i64,
                        item_started_at,
                        now,
                        persisted_json,
                        item_id
                    ],
                )
                .map_err(|err| format!("SQLite: {err}"))?;
            if changed != 1 {
                return Err("no se encontró el job_item para marcarlo done".to_string());
            }
            Ok((media_id, tags_assigned))
        })();
        let (media_id, tags_assigned) = match tx_body {
            Ok(value) => value,
            Err(message) => {
                metrics.db_ms += db_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
                return Err(CopyError::Fatal(message));
            }
        };
        if let Err(err) = tx.commit() {
            metrics.db_ms += db_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
            return Err(CopyError::Fatal(format!("commit falló: {err}")));
        }
        let _ = media_id;
        metrics.db_ms += db_start.elapsed().as_millis().min(u64::MAX as u128) as u64;

        Ok(ItemSuccess {
            kind: if reused_existing {
                ItemResultKind::Reused
            } else {
                ItemResultKind::Copied
            },
            bytes_copied,
            tags_assigned,
            local_object_id: 0,
            job_item_recorded: true,
        })
    }

    fn fail_job(
        &self,
        job_id: i64,
        message: &str,
        result: Option<&serde_json::Value>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET state = 'failed', error = ?1, result = ?2, finished_at = ?3 WHERE id = ?4",
            params![
                message,
                result.map(|value| value.to_string()),
                now_iso(),
                job_id
            ],
        )?;
        self.conn.execute(
            "UPDATE job_items SET state = 'failed', error = ?1 WHERE job_id = ?2 AND state = 'queued'",
            params![message, job_id],
        )?;
        Ok(())
    }

    /// Devuelve un job puntual (para tests/CLI).
    pub fn job(&self, job_id: i64) -> Result<Option<JobView>> {
        Ok(self.jobs(200)?.into_iter().find(|job| job.id == job_id))
    }
}

enum CopyError {
    Cancelled,
    Fatal(String),
}

struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_to_temp(
    source_path: &Path,
    temp_path: &Path,
    conn: &Connection,
    item_id: i64,
    cancel: &AtomicBool,
    metrics: &mut CopyItemMetrics,
    acc: &mut CopyJobAcc,
    progress: &mut ProgressThrottle,
    buffer: &mut [u8],
) -> std::result::Result<(String, u64), CopyError> {
    let mut source = File::open(source_path)
        .map_err(|err| CopyError::Fatal(format!("no se pudo abrir la fuente: {err}")))?;
    let mut temp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)
        .map_err(|err| CopyError::Fatal(format!("no se pudo crear el temporal: {err}")))?;
    let mut hasher = blake3::Hasher::new();
    let buf = &mut *buffer;
    let mut total: u64 = 0;
    let copy_start = Instant::now();
    let loop_result: std::result::Result<(), CopyError> = (|| {
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(CopyError::Cancelled);
            }
            let n = source
                .read(buf)
                .map_err(|err| CopyError::Fatal(format!("error leyendo la fuente: {err}")))?;
            if n == 0 {
                break;
            }
            temp.write_all(&buf[..n])
                .map_err(|err| CopyError::Fatal(format!("error escribiendo el temporal: {err}")))?;
            hasher.update(&buf[..n]);
            total += n as u64;
            if progress.note(n as u64) {
                let _ = conn.execute(
                    "UPDATE job_items SET bytes_done = ?1,
                            started_at = COALESCE(started_at, ?2),
                            state = CASE WHEN state = 'queued' THEN 'running' ELSE state END
                     WHERE id = ?3",
                    params![total as i64, now_iso(), item_id],
                );
            }
            acc.sample_progress(total);
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(CopyError::Cancelled);
        }
        Ok(())
    })();
    metrics.copy_ms += copy_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
    if let Err(err) = loop_result {
        drop(temp);
        let _ = fs::remove_file(temp_path);
        return Err(err);
    }
    let fsync_start = Instant::now();
    let fsync_result = temp.sync_all();
    metrics.fsync_ms += fsync_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
    drop(temp);
    if let Err(err) = fsync_result {
        let _ = fs::remove_file(temp_path);
        return Err(CopyError::Fatal(format!("fsync del temporal falló: {err}")));
    }
    if cancel.load(Ordering::SeqCst) {
        let _ = fs::remove_file(temp_path);
        return Err(CopyError::Cancelled);
    }
    Ok((hasher.finalize().to_hex().to_string(), total))
}

/// Destino mensual: `<root>/OsmoPocket4/<YYYY>/<YYYY-MM>/<subcarpeta>/<archivo>`
/// para fotos/videos normales, y `<YYYY-MM>-PANORAMA/<id>/...` para panoramas.
fn destination_dir_for(library_canon: &Path, parent_rel: &str, captured_at: &str) -> PathBuf {
    let date = date_part(captured_at);
    let year = year_part(captured_at);
    let month = date.get(..7).unwrap_or(date);
    let base = library_canon.join("OsmoPocket4").join(year);
    if let Some(pano_id) = parent_rel.strip_prefix("PANORAMA/") {
        base.join(format!("{month}-PANORAMA")).join(pano_id)
    } else if parent_rel.is_empty() {
        base.join(month)
    } else {
        base.join(month).join(parent_rel)
    }
}

fn free_space_for_library(library_canon: &Path) -> Result<u64> {
    fs2::available_space(library_canon).map_err(Error::from)
}

enum PublishError {
    Cancelled,
    Fatal(String),
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn publish_no_clobber(
    temp_path: &Path,
    dest_dir: &Path,
    file_name: &str,
    source_size: u64,
    source_hash: &str,
    cancel: &AtomicBool,
    buffer: &mut [u8],
) -> std::result::Result<(PathBuf, String, fs::Metadata, bool), PublishError> {
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((stem, ext)) => (stem, Some(ext)),
        None => (file_name, None),
    };
    for attempt in 1..=10_000u32 {
        if cancel.load(Ordering::SeqCst) {
            return Err(PublishError::Cancelled);
        }
        let candidate_name = if attempt == 1 {
            file_name.to_string()
        } else {
            match ext {
                Some(ext) => format!("{stem} ({attempt}).{ext}"),
                None => format!("{stem} ({attempt})"),
            }
        };
        let candidate = dest_dir.join(&candidate_name);
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if cancel.load(Ordering::SeqCst) {
                    return Err(PublishError::Cancelled);
                }
                match rename_noreplace(temp_path, &candidate) {
                    Ok(()) => {
                        let meta = fs::symlink_metadata(&candidate).map_err(|err| {
                            PublishError::Fatal(format!("stat del destino: {err}"))
                        })?;
                        return Ok((candidate, candidate_name, meta, false));
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => {
                        return Err(PublishError::Fatal(format!(
                            "no se pudo publicar el archivo: {err}"
                        )));
                    }
                }
            }
            Ok(meta) => {
                if meta.file_type().is_file() && meta.len() == source_size {
                    // Colisión: hash idéntico ⇒ se reutiliza; distinto ⇒ sufijo.
                    match hash_file_cancellable_with_buf(&candidate, cancel, buffer) {
                        Ok(Some((existing_hash, _))) if existing_hash == source_hash => {
                            let _ = fs::remove_file(temp_path);
                            return Ok((candidate, candidate_name, meta, true));
                        }
                        Ok(_) => {}
                        Err(_) => {}
                    }
                }
                continue;
            }
            Err(err) => {
                return Err(PublishError::Fatal(format!(
                    "no se pudo inspeccionar el destino: {err}"
                )));
            }
        }
    }
    Err(PublishError::Fatal(
        "demasiadas colisiones para el nombre destino".to_string(),
    ))
}

fn relative_to_library(library_canon: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(library_canon)
        .ok()
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destino_mensual_normal_y_panorama() {
        let root = Path::new("/lib");
        assert_eq!(
            destination_dir_for(root, "DJI_001", "2026-11-26T09:25:03"),
            root.join("OsmoPocket4/2026/2026-11/DJI_001")
        );
        assert_eq!(
            destination_dir_for(root, "PANORAMA/001_0010", "2026-11-26T09:30:00"),
            root.join("OsmoPocket4/2026/2026-11-PANORAMA/001_0010")
        );
        assert_eq!(
            destination_dir_for(root, "DJI_002", "2026-12-01T00:00:00"),
            root.join("OsmoPocket4/2026/2026-12/DJI_002")
        );
    }

    #[test]
    fn progress_throttle_agrupa_por_bytes_y_tiempo() {
        let mut throttle = ProgressThrottle::new();
        let chunk = 16 * 1024 * 1024u64;
        assert!(!throttle.note(chunk));
        assert!(!throttle.note(chunk));
        assert!(!throttle.note(chunk));
        assert!(
            throttle.note(chunk),
            "al acumular 64 MiB debe escribir progreso"
        );
        assert!(!throttle.note(chunk));
        // Si pasó el intervalo, el siguiente chunk escribe aunque no llegue a 64 MiB.
        let mut expired = ProgressThrottle {
            last_flush: Instant::now() - Duration::from_millis(300),
            bytes_since_flush: 0,
        };
        assert!(expired.note(1));
        assert!(!expired.note(1));
    }
}
