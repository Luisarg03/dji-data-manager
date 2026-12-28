//! Limpieza de copias de cámara: solo objetos con tag `secure-delete`, con
//! revalidación completa antes de cada `unlink`. Cualquier duda bloquea.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rusqlite::{OptionalExtension, params};
use serde_json::json;

use crate::catalog::{Catalog, insert_event, verified_local_backings};
use crate::fsutil::{
    COPY_BUFFER_BYTES, PathCheck, check_camera_rel_path, check_local_rel_path, fsync_dir,
    hash_file_cancellable_with_buf, mtime_ns, now_iso,
};
use crate::model::CleanupOutcome;
use crate::telemetry::{CleanupItemMetrics, CleanupJobAcc, JsonlLog, RunOptions};
use crate::{Error, Result};

struct Candidate {
    object_id: i64,
    rel_path: String,
    size_bytes: i64,
}

enum CleanupOne {
    Deleted { bytes: u64 },
    AlreadyAbsent,
    Blocked(String),
    Failed(String),
    Cancelled,
}

enum BackingError {
    Cancelled,
    Problem(String),
}

impl Catalog {
    /// Procesa los objetos de cámara con tag `secure-delete` de un volumen.
    ///
    /// Revalida volumen/ruta/tamaño/mtime/tag y copia local verificada
    /// (relectura BLAKE3 cancelable) antes de cada borrado. No existe forma de
    /// invocar esta limpieza sobre objetos sin tag.
    pub fn cleanup_volume(
        &mut self,
        volume_id: i64,
        cancel: &AtomicBool,
    ) -> Result<CleanupOutcome> {
        self.cleanup_volume_with_options(volume_id, cancel, &RunOptions::default())
    }

    /// Igual que `cleanup_volume`, con opciones de telemetría/log y contexto USB.
    pub fn cleanup_volume_with_options(
        &mut self,
        volume_id: i64,
        cancel: &AtomicBool,
        options: &RunOptions,
    ) -> Result<CleanupOutcome> {
        let volume = self.volume_by_id(volume_id)?;
        if volume.kind != "camera" {
            return Err(Error::InvalidInput(
                "la limpieza solo aplica a volúmenes de cámara".to_string(),
            ));
        }
        let volume_mount = fs::canonicalize(&volume.last_mount_path).map_err(|err| {
            Error::InvalidInput(format!(
                "el volumen de cámara no está disponible en {}: {err}. El borrado queda pendiente.",
                volume.last_mount_path
            ))
        })?;
        if let Some(path_identity) = volume.identity.strip_prefix("path:") {
            let expected = fs::canonicalize(path_identity).map_err(|err| {
                Error::InvalidInput(format!(
                    "no se pudo revalidar la identidad del volumen {path_identity}: {err}"
                ))
            })?;
            if expected != volume_mount {
                return Err(Error::InvalidInput(
                    "la ruta montada no coincide con la identidad registrada del volumen"
                        .to_string(),
                ));
            }
        }
        let dcim_meta = fs::symlink_metadata(volume_mount.join("DCIM")).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                Error::NoDcim(volume_mount.to_string_lossy().to_string())
            } else {
                Error::Io(err)
            }
        })?;
        if !dcim_meta.file_type().is_dir() || dcim_meta.file_type().is_symlink() {
            return Err(Error::NoDcim(volume_mount.to_string_lossy().to_string()));
        }

        // Candidatos: SOLO objetos de cámara con tag secure-delete y estado present.
        let candidates = {
            let mut stmt = self.conn.prepare(
                "SELECT o.id, o.rel_path, o.size_bytes
                 FROM objects o
                 JOIN object_tags t ON t.object_id = o.id AND t.tag = 'secure-delete'
                 WHERE o.location = 'camera' AND o.volume_id = ?1 AND o.state = 'present'
                 ORDER BY o.id",
            )?;
            let rows = stmt.query_map(params![volume_id], |row| {
                Ok(Candidate {
                    object_id: row.get(0)?,
                    rel_path: row.get(1)?,
                    size_bytes: row.get(2)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<Candidate>>>()?
        };

        if candidates.is_empty() {
            return Ok(CleanupOutcome {
                job_id: None,
                state: "done".to_string(),
                deleted: 0,
                already_absent: 0,
                blocked: 0,
                failed: 0,
                freed_bytes: 0,
                errors: Vec::new(),
            });
        }

        let logger = options.log_dir.as_deref().map(JsonlLog::new);
        let log = |event: &str, fields: serde_json::Value| {
            if let Some(logger) = &logger {
                logger.log(event, fields);
            }
        };
        let total_bytes: u64 = candidates.iter().map(|c| c.size_bytes.max(0) as u64).sum();
        let payload = json!({
            "volumeId": volume_id,
            "sourceRoot": volume_mount.to_string_lossy(),
            "objectIds": candidates.iter().map(|c| c.object_id).collect::<Vec<_>>(),
        });
        self.conn.execute(
            "INSERT INTO jobs(type, state, payload, created_at) VALUES ('cleanup', 'queued', ?1, ?2)",
            params![payload.to_string(), now_iso()],
        )?;
        let job_id = self.conn.last_insert_rowid();
        let mut item_ids = Vec::new();
        for candidate in &candidates {
            self.conn.execute(
                "INSERT INTO job_items(job_id, object_id, state, bytes_done, total_bytes)
                 VALUES (?1, ?2, 'queued', 0, ?3)",
                params![job_id, candidate.object_id, candidate.size_bytes],
            )?;
            item_ids.push(self.conn.last_insert_rowid());
        }
        self.conn.execute(
            "UPDATE jobs SET state = 'running', started_at = ?1, attempts = attempts + 1 WHERE id = ?2",
            params![now_iso(), job_id],
        )?;

        let trigger = options.trigger_name();
        log(
            "job_started",
            json!({
                "jobId": job_id, "kind": "cleanup", "trigger": trigger,
                "itemCount": candidates.len(), "bytesTotal": total_bytes,
                "sourceRoot": volume_mount.to_string_lossy(),
                "device": options.device, "usb": options.usb,
            }),
        );

        let mut outcome = CleanupOutcome {
            job_id: Some(job_id),
            state: "done".to_string(),
            deleted: 0,
            already_absent: 0,
            blocked: 0,
            failed: 0,
            freed_bytes: 0,
            errors: Vec::new(),
        };
        let mut cancelled = false;
        let mut acc = CleanupJobAcc::new(total_bytes, options);
        let mut hash_buffer = vec![0u8; COPY_BUFFER_BYTES];
        let mut final_item_metrics: Vec<(i64, String)> = Vec::new();

        for (index, candidate) in candidates.iter().enumerate() {
            let item_id = item_ids[index];
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                acc.mark_cancel_detected();
                acc.record_item(
                    "cancelled",
                    candidate.object_id,
                    &candidate.rel_path,
                    "",
                    &CleanupItemMetrics::default(),
                );
                self.finish_cleanup_item(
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
                        "jobId": job_id, "itemId": item_id, "objectId": candidate.object_id,
                        "relPath": candidate.rel_path, "state": "cancelled",
                    }),
                );
                continue;
            }
            let started_at = now_iso();
            let mut metrics = CleanupItemMetrics::default();
            let started = Instant::now();
            let result = self.cleanup_one(
                candidate,
                volume_id,
                &volume_mount,
                cancel,
                &mut metrics,
                item_id,
                &started_at,
                &mut hash_buffer,
            );
            metrics.wall_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            metrics.finish_bps();
            let metrics_json = serde_json::to_string(&metrics).ok();
            if let Some(json) = metrics_json.as_deref() {
                final_item_metrics.push((item_id, json.to_string()));
            }
            let kind_name = self
                .conn
                .query_row(
                    "SELECT kind FROM objects WHERE id = ?1",
                    params![candidate.object_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or_default();
            match result {
                CleanupOne::Deleted { bytes } => {
                    outcome.deleted += 1;
                    outcome.freed_bytes += bytes;
                    acc.record_item(
                        "deleted",
                        candidate.object_id,
                        &candidate.rel_path,
                        &kind_name,
                        &metrics,
                    );
                    // El estado done del ítem ya se registró en la transacción de cleanup_one.
                    log(
                        "item_finished",
                        json!({
                            "jobId": job_id, "itemId": item_id, "objectId": candidate.object_id,
                            "relPath": candidate.rel_path, "kind": kind_name,
                            "state": "deleted", "bytes": bytes, "metrics": metrics,
                        }),
                    );
                }
                CleanupOne::AlreadyAbsent => {
                    outcome.already_absent += 1;
                    acc.record_item(
                        "already_absent",
                        candidate.object_id,
                        &candidate.rel_path,
                        &kind_name,
                        &metrics,
                    );
                    self.finish_cleanup_item(
                        item_id,
                        "done",
                        Some("el archivo ya no existía"),
                        metrics_json.as_deref(),
                        Some(0),
                        Some(&started_at),
                    )?;
                    log(
                        "item_finished",
                        json!({
                            "jobId": job_id, "itemId": item_id, "objectId": candidate.object_id,
                            "relPath": candidate.rel_path, "kind": kind_name,
                            "state": "already_absent", "metrics": metrics,
                        }),
                    );
                }
                CleanupOne::Blocked(reason) => {
                    outcome.blocked += 1;
                    outcome
                        .errors
                        .push(format!("{}: {reason}", candidate.rel_path));
                    acc.record_item(
                        "blocked",
                        candidate.object_id,
                        &candidate.rel_path,
                        &kind_name,
                        &metrics,
                    );
                    self.finish_cleanup_item(
                        item_id,
                        "blocked",
                        Some(&reason),
                        metrics_json.as_deref(),
                        None,
                        Some(&started_at),
                    )?;
                    log(
                        "item_finished",
                        json!({
                            "jobId": job_id, "itemId": item_id, "objectId": candidate.object_id,
                            "relPath": candidate.rel_path, "kind": kind_name,
                            "state": "blocked", "error": reason, "metrics": metrics,
                        }),
                    );
                }
                CleanupOne::Failed(reason) => {
                    outcome.failed += 1;
                    outcome
                        .errors
                        .push(format!("{}: {reason}", candidate.rel_path));
                    acc.record_item(
                        "failed",
                        candidate.object_id,
                        &candidate.rel_path,
                        &kind_name,
                        &metrics,
                    );
                    self.finish_cleanup_item(
                        item_id,
                        "failed",
                        Some(&reason),
                        metrics_json.as_deref(),
                        None,
                        Some(&started_at),
                    )?;
                    log(
                        "item_finished",
                        json!({
                            "jobId": job_id, "itemId": item_id, "objectId": candidate.object_id,
                            "relPath": candidate.rel_path, "kind": kind_name,
                            "state": "failed", "error": reason, "metrics": metrics,
                        }),
                    );
                }
                CleanupOne::Cancelled => {
                    cancelled = true;
                    acc.mark_cancel_detected();
                    acc.record_item(
                        "cancelled",
                        candidate.object_id,
                        &candidate.rel_path,
                        &kind_name,
                        &metrics,
                    );
                    self.finish_cleanup_item(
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
                            "jobId": job_id, "itemId": item_id, "objectId": candidate.object_id,
                            "relPath": candidate.rel_path, "kind": kind_name,
                            "state": "cancelled", "metrics": metrics,
                        }),
                    );
                }
            }
        }

        let _ = self.finalize_item_metrics(&final_item_metrics);
        if cancelled {
            acc.mark_cancel_detected();
        }
        outcome.state = if cancelled {
            "cancelled".to_string()
        } else {
            "done".to_string()
        };
        let result_json = serde_json::to_value(&outcome)?;
        let error_text = if outcome.errors.is_empty() {
            None
        } else {
            Some(outcome.errors.join("; "))
        };
        let metrics_value = acc.finish();
        if let Some(ack_ms) = metrics_value.get("cancelAckMs").and_then(|v| v.as_u64()) {
            let _ = insert_event(
                &self.conn,
                "cancel_acknowledged",
                None,
                None,
                None,
                Some(&json!({"jobId": job_id, "kind": "cleanup", "latencyMs": ack_ms})),
            );
        }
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
            "cleanup_job_finished",
            None,
            None,
            None,
            Some(&result_json),
        );
        log(
            "job_finished",
            json!({
                "jobId": job_id, "kind": "cleanup", "state": outcome.state,
                "elapsedMs": metrics_value.get("elapsedMs"),
                "deleted": outcome.deleted, "alreadyAbsent": outcome.already_absent,
                "blocked": outcome.blocked, "failed": outcome.failed,
                "freedBytes": outcome.freed_bytes, "errors": outcome.errors,
                "metrics": metrics_value,
            }),
        );
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_cleanup_item(
        &self,
        item_id: i64,
        state: &str,
        error: Option<&str>,
        metrics_json: Option<&str>,
        bytes_done: Option<i64>,
        started_at: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE job_items SET state = ?1, error = ?2, metrics = ?3, finished_at = ?4,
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
    fn cleanup_one(
        &self,
        candidate: &Candidate,
        volume_id: i64,
        volume_mount: &Path,
        cancel: &AtomicBool,
        metrics: &mut CleanupItemMetrics,
        item_id: i64,
        item_started_at: &str,
        hash_buffer: &mut [u8],
    ) -> CleanupOne {
        // Fase 1: revalidación de catálogo, ruta, tamaño/mtime.
        let validate_start = Instant::now();
        let validated = (|| -> std::result::Result<_, CleanupOne> {
            // Releer el objeto y el tag desde SQLite (no confiar en la lista previa).
            let fresh = self
                .conn
                .query_row(
                    "SELECT o.kind, o.rel_path, o.size_bytes, o.mtime_ns, o.media_id, o.parent_object_id,
                            o.state, o.volume_id,
                            EXISTS(SELECT 1 FROM object_tags t WHERE t.object_id = o.id AND t.tag = 'secure-delete')
                     FROM objects o WHERE o.id = ?1",
                    params![candidate.object_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, Option<i64>>(4)?,
                            row.get::<_, Option<i64>>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, bool>(8)?,
                        ))
                    },
                )
                .optional();
            let (
                kind,
                rel_path,
                size_bytes,
                recorded_mtime,
                media_id,
                parent_id,
                state,
                row_volume,
                has_tag,
            ) = match fresh {
                Ok(Some(row)) => row,
                Ok(None) => return Err(CleanupOne::AlreadyAbsent),
                Err(err) => return Err(CleanupOne::Failed(format!("SQLite: {err}"))),
            };
            if row_volume != volume_id {
                return Err(CleanupOne::Blocked(
                    "el objeto pertenece a otro volumen".to_string(),
                ));
            }
            if state == "deleted" {
                return Err(CleanupOne::AlreadyAbsent);
            }
            if state != "present" {
                return Err(CleanupOne::Blocked(format!(
                    "estado inesperado del objeto: {state}"
                )));
            }
            if !has_tag {
                return Err(CleanupOne::Blocked("tag secure-delete ausente".to_string()));
            }
            if rel_path != candidate.rel_path {
                return Err(CleanupOne::Blocked(
                    "la ruta del objeto cambió durante la limpieza".to_string(),
                ));
            }

            // Ruta segura dentro de DCIM, sin symlinks ni traversal.
            let (path, metadata) = match check_camera_rel_path(volume_mount, &rel_path) {
                PathCheck::Present { path, metadata } => (path, metadata),
                PathCheck::Absent => {
                    return Err(self.mark_already_absent(
                        candidate.object_id,
                        &rel_path,
                        media_id,
                        "archivo ausente",
                    ));
                }
                PathCheck::Unsafe(reason) => {
                    return Err(self.block(candidate.object_id, media_id, &rel_path, &reason));
                }
            };

            // Tamaño y mtime sin cambios respecto de lo registrado.
            if metadata.len() != size_bytes.max(0) as u64 || mtime_ns(&metadata) != recorded_mtime {
                return Err(self.block(
                    candidate.object_id,
                    media_id,
                    &rel_path,
                    "tamaño o mtime cambiaron desde la verificación",
                ));
            }
            Ok((
                kind, rel_path, size_bytes, media_id, parent_id, path, metadata,
            ))
        })();
        metrics.validate_ms += validate_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let (kind, rel_path, size_bytes, media_id, parent_id, path, metadata) = match validated {
            Ok(value) => value,
            Err(outcome) => return outcome,
        };

        if cancel.load(Ordering::SeqCst) {
            return CleanupOne::Cancelled;
        }

        // Fase 2: copia de respaldo verificada, con relectura BLAKE3 cancelable.
        let backing_start = Instant::now();
        let backing_result = if kind == "lrf" {
            self.verify_lrf_backing(parent_id, volume_id, cancel, hash_buffer)
        } else {
            match media_id {
                Some(media_id) => self.verify_media_backing(media_id, cancel, hash_buffer),
                None => Err(BackingError::Problem(
                    "el objeto de cámara no tiene contenido verificado asociado".to_string(),
                )),
            }
        };
        metrics.backing_verify_ms +=
            backing_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let backing_local_id = match backing_result {
            Ok(id) => id,
            Err(BackingError::Cancelled) => return CleanupOne::Cancelled,
            Err(BackingError::Problem(reason)) => {
                return self.block(candidate.object_id, media_id, &rel_path, &reason);
            }
        };

        // Fase 3: revalidación final, unlink real y confirmación de ausencia.
        let unlink_start = Instant::now();
        let unlinked = (|| -> std::result::Result<(), CleanupOne> {
            if cancel.load(Ordering::SeqCst) {
                return Err(CleanupOne::Cancelled);
            }
            let latest = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(self.mark_already_absent(
                        candidate.object_id,
                        &rel_path,
                        media_id,
                        "archivo ausente",
                    ));
                }
                Err(err) => {
                    let reason = format!("no se pudo releer el archivo antes de borrar: {err}");
                    self.log_blocked(candidate.object_id, media_id, &rel_path, &reason);
                    return Err(CleanupOne::Failed(reason));
                }
            };
            if latest.file_type().is_symlink()
                || !latest.file_type().is_file()
                || latest.len() != metadata.len()
                || mtime_ns(&latest) != mtime_ns(&metadata)
            {
                return Err(self.block(
                    candidate.object_id,
                    media_id,
                    &rel_path,
                    "el archivo cambió justo antes de borrar",
                ));
            }
            // Último punto de cancelación antes del unlink irreversible.
            if cancel.load(Ordering::SeqCst) {
                return Err(CleanupOne::Cancelled);
            }

            // Borrado real (unlink), no papelera.
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(self.mark_already_absent(
                        candidate.object_id,
                        &rel_path,
                        media_id,
                        "archivo ausente",
                    ));
                }
                Err(err) => {
                    let reason = format!("no se pudo borrar: {err}");
                    self.log_failed(candidate.object_id, media_id, &rel_path, &reason);
                    return Err(CleanupOne::Failed(reason));
                }
            }

            // A partir de acá no se atiende cancelación: se confirma y registra.
            match fs::symlink_metadata(&path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    let reason = "el archivo sigue existiendo después de unlink".to_string();
                    self.log_failed(candidate.object_id, media_id, &rel_path, &reason);
                    return Err(CleanupOne::Failed(reason));
                }
                Err(err) => {
                    let reason = format!("no se pudo confirmar la ausencia del archivo: {err}");
                    self.log_failed(candidate.object_id, media_id, &rel_path, &reason);
                    return Err(CleanupOne::Failed(reason));
                }
            }
            if let Some(parent) = path.parent() {
                let _ = fsync_dir(parent);
            }
            Ok(())
        })();
        metrics.unlink_ms += unlink_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if let Err(outcome) = unlinked {
            return outcome;
        }

        // Fase 4: estado + evento de auditoría en una transacción.
        let db_start = Instant::now();
        let now = now_iso();
        let tx = match self.conn.unchecked_transaction() {
            Ok(tx) => tx,
            Err(err) => {
                metrics.db_ms += db_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let reason = format!("no se pudo abrir la transacción tras borrar: {err}");
                self.log_failed(candidate.object_id, media_id, &rel_path, &reason);
                return CleanupOne::Failed(reason);
            }
        };
        let update = tx.execute(
            "UPDATE objects SET state = 'deleted', deleted_at = ?1, updated_at = ?1
             WHERE id = ?2 AND state = 'present'
               AND EXISTS (SELECT 1 FROM object_tags WHERE object_id = ?2 AND tag = 'secure-delete')",
            params![now, candidate.object_id],
        );
        let bytes = size_bytes.max(0) as u64;
        let db_before_commit =
            metrics.db_ms + db_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let mut persisted = metrics.clone();
        persisted.db_ms = db_before_commit;
        persisted.wall_ms = persisted
            .validate_ms
            .saturating_add(persisted.backing_verify_ms)
            .saturating_add(persisted.unlink_ms)
            .saturating_add(persisted.db_ms);
        persisted.bytes = bytes;
        persisted.finish_bps();
        let persisted_json = serde_json::to_string(&persisted).ok();
        let event = update.and_then(|changed| {
            if changed != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            insert_event(
                &tx,
                "cleanup_deleted",
                Some(candidate.object_id),
                media_id,
                Some(size_bytes),
                Some(&json!({
                    "relPath": rel_path,
                    "kind": kind,
                    "backingLocalObjectId": backing_local_id,
                })),
            )?;
            let changed = tx.execute(
                "UPDATE job_items SET state = 'done', error = NULL, bytes_done = total_bytes,
                        started_at = COALESCE(started_at, ?1), finished_at = ?2, metrics = ?3
                 WHERE id = ?4",
                params![item_started_at, now, persisted_json, item_id],
            )?;
            if changed != 1 {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            Ok(())
        });
        let result = event.and_then(|_| tx.commit());
        metrics.db_ms += db_start.elapsed().as_millis().min(u64::MAX as u128) as u64;
        match result {
            Ok(()) => {
                metrics.bytes = bytes;
                CleanupOne::Deleted { bytes }
            }
            Err(err) => {
                let reason = format!("el archivo se borró pero falló el registro en SQLite: {err}");
                CleanupOne::Failed(reason)
            }
        }
    }

    fn verify_lrf_backing(
        &self,
        parent_id: Option<i64>,
        volume_id: i64,
        cancel: &AtomicBool,
        hash_buffer: &mut [u8],
    ) -> std::result::Result<i64, BackingError> {
        let Some(parent_id) = parent_id else {
            return Err(BackingError::Problem(
                "LRF huérfano: no tiene MP4 compañero".to_string(),
            ));
        };
        let parent = self
            .conn
            .query_row(
                "SELECT location, kind, volume_id, media_id FROM objects WHERE id = ?1",
                params![parent_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| BackingError::Problem(format!("SQLite: {err}")))?;
        let Some((location, kind, parent_volume, media_id)) = parent else {
            return Err(BackingError::Problem(
                "LRF sin MP4 compañero registrado".to_string(),
            ));
        };
        if location != "camera" || kind != "mp4" || parent_volume != volume_id {
            return Err(BackingError::Problem(
                "el padre del LRF no es un MP4 de cámara válido".to_string(),
            ));
        }
        let Some(media_id) = media_id else {
            return Err(BackingError::Problem(
                "el MP4 compañero no tiene copia verificada".to_string(),
            ));
        };
        self.verify_media_backing(media_id, cancel, hash_buffer)
    }

    fn verify_media_backing(
        &self,
        media_id: i64,
        cancel: &AtomicBool,
        hash_buffer: &mut [u8],
    ) -> std::result::Result<i64, BackingError> {
        let media = self
            .conn
            .query_row(
                "SELECT blake3, size_bytes FROM media WHERE id = ?1",
                params![media_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(|err| BackingError::Problem(format!("SQLite: {err}")))?;
        let Some((expected_hash, expected_size)) = media else {
            return Err(BackingError::Problem(
                "no se encontró el contenido verificado en el catálogo".to_string(),
            ));
        };
        let backings = verified_local_backings(&self.conn, media_id)
            .map_err(|err| BackingError::Problem(format!("SQLite: {err}")))?;
        if backings.is_empty() {
            return Err(BackingError::Problem(
                "no hay copia local verificada registrada".to_string(),
            ));
        }
        let mut last_problem = String::from("copia local verificada ausente o corrupta");
        for backing in backings {
            if cancel.load(Ordering::SeqCst) {
                return Err(BackingError::Cancelled);
            }
            let volume = match self.volume_by_id(backing.volume_id) {
                Ok(volume) => volume,
                Err(err) => {
                    last_problem = format!("volumen local inválido: {err}");
                    continue;
                }
            };
            if volume.kind != "local" {
                last_problem = "la copia local apunta a un volumen que no es local".to_string();
                continue;
            }
            let local_root = match fs::canonicalize(&volume.last_mount_path) {
                Ok(root) => root,
                Err(err) => {
                    last_problem = format!("no se pudo resolver la biblioteca local: {err}");
                    continue;
                }
            };
            let (local_path, meta) = match check_local_rel_path(&local_root, &backing.rel_path) {
                PathCheck::Present { path, metadata } => (path, metadata),
                PathCheck::Absent => {
                    last_problem = format!("falta la copia local {}", backing.rel_path);
                    continue;
                }
                PathCheck::Unsafe(reason) => {
                    last_problem = format!("copia local no segura: {reason}");
                    continue;
                }
            };
            if meta.len() != expected_size.max(0) as u64
                || backing.size_bytes != expected_size
                || backing.blake3.as_deref() != Some(expected_hash.as_str())
            {
                last_problem = format!(
                    "la copia local {} no coincide en tamaño/registro",
                    backing.rel_path
                );
                continue;
            }
            match hash_file_cancellable_with_buf(&local_path, cancel, hash_buffer) {
                Ok(Some((actual_hash, actual_size)))
                    if actual_size == expected_size.max(0) as u64
                        && actual_hash == expected_hash =>
                {
                    return Ok(backing.object_id);
                }
                Ok(None) => return Err(BackingError::Cancelled),
                Ok(Some(_)) => {
                    last_problem =
                        format!("el hash de la copia local {} no coincide", backing.rel_path);
                }
                Err(err) => {
                    last_problem = format!(
                        "no se pudo releer la copia local {}: {err}",
                        backing.rel_path
                    );
                }
            }
        }
        Err(BackingError::Problem(last_problem))
    }

    fn mark_already_absent(
        &self,
        object_id: i64,
        rel_path: &str,
        media_id: Option<i64>,
        reason: &str,
    ) -> CleanupOne {
        let now = now_iso();
        let tx = match self.conn.unchecked_transaction() {
            Ok(tx) => tx,
            Err(err) => return CleanupOne::Failed(format!("SQLite: {err}")),
        };
        let result = (|| -> rusqlite::Result<()> {
            tx.execute(
                "UPDATE objects SET state = 'deleted', deleted_at = ?1, updated_at = ?1
                 WHERE id = ?2 AND state = 'present'",
                params![now, object_id],
            )?;
            insert_event(
                &tx,
                "cleanup_already_absent",
                Some(object_id),
                media_id,
                Some(0),
                Some(&json!({"relPath": rel_path, "reason": reason})),
            )?;
            tx.commit()
        })();
        match result {
            Ok(()) => CleanupOne::AlreadyAbsent,
            Err(err) => CleanupOne::Failed(format!("SQLite: {err}")),
        }
    }

    fn block(
        &self,
        object_id: i64,
        media_id: Option<i64>,
        rel_path: &str,
        reason: &str,
    ) -> CleanupOne {
        self.log_blocked(object_id, media_id, rel_path, reason);
        CleanupOne::Blocked(reason.to_string())
    }

    fn log_blocked(&self, object_id: i64, media_id: Option<i64>, rel_path: &str, reason: &str) {
        let _ = insert_event(
            &self.conn,
            "cleanup_blocked",
            Some(object_id),
            media_id,
            None,
            Some(&json!({"relPath": rel_path, "reason": reason})),
        );
    }

    fn log_failed(&self, object_id: i64, media_id: Option<i64>, rel_path: &str, reason: &str) {
        let _ = insert_event(
            &self.conn,
            "cleanup_failed",
            Some(object_id),
            media_id,
            None,
            Some(&json!({"relPath": rel_path, "reason": reason})),
        );
    }
}
