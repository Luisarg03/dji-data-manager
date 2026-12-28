//! Catálogo SQLite: esquema, migraciones, settings, volúmenes y consultas.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};

use crate::fsutil::now_iso;
use crate::model::{EventView, JobItemView, JobView, LibraryItem, StatsView, TagView, VolumeView};
use crate::{Error, Result};

pub const SCHEMA_VERSION: i64 = 2;

const MIGRATION_V2: &str = r#"
ALTER TABLE jobs ADD COLUMN metrics TEXT;
ALTER TABLE job_items ADD COLUMN started_at TEXT;
ALTER TABLE job_items ADD COLUMN finished_at TEXT;
ALTER TABLE job_items ADD COLUMN metrics TEXT;
PRAGMA user_version = 2;
"#;

const SCHEMA_V1: &str = r#"
CREATE TABLE volumes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('camera', 'local')),
    identity TEXT NOT NULL,
    label TEXT,
    fs_type TEXT,
    last_mount_path TEXT NOT NULL,
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL,
    UNIQUE (kind, identity)
);

CREATE TABLE media (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    blake3 TEXT NOT NULL,
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    kind TEXT NOT NULL CHECK (kind IN ('jpeg', 'dng', 'mp4')),
    original_name TEXT NOT NULL,
    captured_at TEXT,
    created_at TEXT NOT NULL,
    UNIQUE (blake3, size_bytes)
);

CREATE TABLE captures (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('photo', 'video', 'panorama')),
    captured_at TEXT,
    group_key TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL
);

CREATE TABLE capture_media (
    capture_id INTEGER NOT NULL REFERENCES captures(id),
    media_id INTEGER NOT NULL REFERENCES media(id),
    PRIMARY KEY (capture_id, media_id)
);

CREATE TABLE objects (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    media_id INTEGER REFERENCES media(id),
    kind TEXT NOT NULL CHECK (kind IN ('jpeg', 'dng', 'mp4', 'lrf')),
    location TEXT NOT NULL CHECK (location IN ('camera', 'local')),
    volume_id INTEGER NOT NULL REFERENCES volumes(id),
    rel_path TEXT NOT NULL,
    size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
    mtime_ns INTEGER NOT NULL,
    blake3 TEXT,
    state TEXT NOT NULL DEFAULT 'present' CHECK (state IN ('present', 'missing', 'deleted')),
    verified_at TEXT,
    parent_object_id INTEGER REFERENCES objects(id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    deleted_at TEXT,
    UNIQUE (location, volume_id, rel_path),
    CHECK (location <> 'local' OR (media_id IS NOT NULL AND verified_at IS NOT NULL AND kind <> 'lrf')),
    CHECK (kind <> 'lrf' OR media_id IS NULL)
);

CREATE TABLE object_tags (
    object_id INTEGER NOT NULL REFERENCES objects(id),
    tag TEXT NOT NULL CHECK (tag = 'secure-delete'),
    assigned_by TEXT NOT NULL CHECK (assigned_by = 'system'),
    reason TEXT NOT NULL,
    assigned_at TEXT NOT NULL,
    PRIMARY KEY (object_id, tag)
);

CREATE TRIGGER object_tags_camera_only BEFORE INSERT ON object_tags
WHEN (SELECT location FROM objects WHERE id = NEW.object_id) <> 'camera'
BEGIN
    SELECT RAISE(ABORT, 'secure-delete solo aplica a copias de cámara en MVP1');
END;

CREATE TRIGGER object_tags_no_update BEFORE UPDATE ON object_tags
BEGIN
    SELECT RAISE(ABORT, 'object_tags es append-only');
END;

CREATE TRIGGER object_tags_no_delete BEFORE DELETE ON object_tags
BEGIN
    SELECT RAISE(ABORT, 'object_tags es append-only');
END;

CREATE TABLE jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    type TEXT NOT NULL CHECK (type IN ('copy', 'cleanup', 'backup')),
    state TEXT NOT NULL CHECK (state IN ('queued', 'running', 'paused', 'done', 'failed', 'cancelled')),
    payload TEXT NOT NULL,
    result TEXT,
    error TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    started_at TEXT,
    finished_at TEXT
);

CREATE TABLE job_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    object_id INTEGER REFERENCES objects(id),
    state TEXT NOT NULL,
    bytes_done INTEGER NOT NULL DEFAULT 0,
    total_bytes INTEGER NOT NULL DEFAULT 0,
    error TEXT
);

CREATE TABLE events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at TEXT NOT NULL,
    kind TEXT NOT NULL,
    object_id INTEGER REFERENCES objects(id),
    media_id INTEGER REFERENCES media(id),
    bytes INTEGER,
    detail TEXT
);

CREATE TABLE backups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    media_id INTEGER NOT NULL REFERENCES media(id),
    provider TEXT NOT NULL CHECK (provider IN ('google_photos')),
    remote_id TEXT NOT NULL,
    album_id TEXT,
    description_marker TEXT,
    status TEXT NOT NULL CHECK (status IN ('pending', 'uploading', 'created', 'verified', 'failed')),
    verified_at TEXT,
    error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (provider, remote_id)
);

CREATE TABLE settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE INDEX idx_objects_volume_state ON objects(volume_id, state);
CREATE INDEX idx_objects_media ON objects(media_id);
CREATE INDEX idx_objects_parent ON objects(parent_object_id);
CREATE INDEX idx_job_items_job ON job_items(job_id);
CREATE INDEX idx_events_kind ON events(kind);

PRAGMA user_version = 1;
"#;

#[derive(Debug, Clone)]
pub(crate) struct VolumeRow {
    pub id: i64,
    pub kind: String,
    pub identity: String,
    pub label: Option<String>,
    pub fs_type: Option<String>,
    pub last_mount_path: String,
    pub last_seen_at: String,
}

impl VolumeRow {
    pub fn view(&self, mount_root: &str) -> VolumeView {
        VolumeView {
            id: self.id,
            kind: self.kind.clone(),
            identity: self.identity.clone(),
            label: self.label.clone(),
            fs_type: self.fs_type.clone(),
            mount_root: mount_root.to_string(),
            last_seen_at: self.last_seen_at.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LocalBackingRow {
    pub object_id: i64,
    pub volume_id: i64,
    pub rel_path: String,
    pub size_bytes: i64,
    pub blake3: Option<String>,
}

pub struct Catalog {
    pub(crate) conn: Connection,
}

impl Catalog {
    /// Abre/crea el catálogo, configura WAL y aplica migraciones versionadas.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(10))?;
        let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        let mut catalog = Self { conn };
        catalog.migrate()?;
        Ok(catalog)
    }

    fn migrate(&mut self) -> Result<()> {
        let mut version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(Error::InvalidInput(format!(
                "catálogo con versión {version} más nueva que la soportada ({SCHEMA_VERSION})"
            )));
        }
        if version == 0 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(SCHEMA_V1)?;
            tx.commit()?;
            version = 1;
        }
        if version == 1 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(MIGRATION_V2)?;
            tx.commit()?;
        }
        Ok(())
    }

    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }

    // ---------- settings ----------

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Valida/crea la raíz de biblioteca, la canonicaliza y la guarda.
    pub fn set_library_root(&mut self, root: &Path) -> Result<PathBuf> {
        fs::create_dir_all(root)?;
        let canonical = fs::canonicalize(root)?;
        if !canonical.is_dir() {
            return Err(Error::InvalidInput(format!(
                "la raíz de biblioteca no es un directorio: {}",
                canonical.display()
            )));
        }
        self.set_setting("library_root", &canonical.to_string_lossy())?;
        self.ensure_local_volume(&canonical)?;
        Ok(canonical)
    }

    pub fn library_root(&self) -> Result<Option<PathBuf>> {
        Ok(self.get_setting("library_root")?.map(PathBuf::from))
    }

    // ---------- volúmenes ----------

    pub(crate) fn ensure_volume(
        &self,
        kind: &str,
        identity: &str,
        label: Option<&str>,
        fs_type: Option<&str>,
        mount_path: &str,
    ) -> Result<i64> {
        let now = now_iso();
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM volumes WHERE kind = ?1 AND identity = ?2",
                params![kind, identity],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            self.conn.execute(
                "UPDATE volumes SET label = COALESCE(?1, label),
                    fs_type = COALESCE(?2, fs_type),
                    last_mount_path = ?3, last_seen_at = ?4
                 WHERE id = ?5",
                params![label, fs_type, mount_path, now, id],
            )?;
            Ok(id)
        } else {
            self.conn.execute(
                "INSERT INTO volumes(kind, identity, label, fs_type, last_mount_path, first_seen_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![kind, identity, label, fs_type, mount_path, now],
            )?;
            Ok(self.conn.last_insert_rowid())
        }
    }

    pub(crate) fn ensure_local_volume(&self, canonical_root: &Path) -> Result<i64> {
        let identity = format!("library:{}", canonical_root.to_string_lossy());
        self.ensure_volume(
            "local",
            &identity,
            Some("Biblioteca local"),
            None,
            &canonical_root.to_string_lossy(),
        )
    }

    pub(crate) fn volume_by_id(&self, volume_id: i64) -> Result<VolumeRow> {
        self.conn
            .query_row(
                "SELECT id, kind, identity, label, fs_type, last_mount_path, last_seen_at
                 FROM volumes WHERE id = ?1",
                params![volume_id],
                |row| {
                    Ok(VolumeRow {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        identity: row.get(2)?,
                        label: row.get(3)?,
                        fs_type: row.get(4)?,
                        last_mount_path: row.get(5)?,
                        last_seen_at: row.get(6)?,
                    })
                },
            )
            .optional()?
            .ok_or(Error::VolumeNotFound(volume_id))
    }

    // ---------- consultas de dominio ----------

    pub fn library_items(&self, library_root: &Path) -> Result<Vec<LibraryItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT o.id, o.media_id, o.kind, m.original_name, o.rel_path, o.size_bytes, m.blake3,
                    m.captured_at, o.verified_at, c.group_key, c.kind, c.captured_at
             FROM objects o
             JOIN media m ON m.id = o.media_id
             LEFT JOIN capture_media cm ON cm.media_id = m.id
                 AND cm.capture_id = (SELECT MIN(cm2.capture_id) FROM capture_media cm2 WHERE cm2.media_id = m.id)
             LEFT JOIN captures c ON c.id = cm.capture_id
             WHERE o.location = 'local' AND o.state = 'present' AND o.verified_at IS NOT NULL
             ORDER BY COALESCE(c.captured_at, m.captured_at) DESC, o.rel_path ASC",
        )?;
        let root = library_root.to_string_lossy();
        let rows = stmt.query_map([], |row| {
            let rel_path: String = row.get(4)?;
            let captured_at: Option<String> = row.get(11)?;
            let absolute_path = Path::new(&root as &str)
                .join(&rel_path)
                .to_string_lossy()
                .to_string();
            let capture_date = captured_at
                .as_deref()
                .map(dji_media::date_part)
                .map(str::to_string);
            Ok(LibraryItem {
                object_id: row.get(0)?,
                media_id: row.get(1)?,
                kind: row.get(2)?,
                original_name: row.get(3)?,
                rel_path,
                absolute_path,
                size_bytes: row.get(5)?,
                blake3: row.get(6)?,
                captured_at: row.get(7)?,
                verified_at: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
                capture_key: row.get(9)?,
                capture_kind: row.get(10)?,
                capture_date,
            })
        })?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    pub fn jobs(&self, limit: i64) -> Result<Vec<JobView>> {
        self.jobs_internal(limit, true)
    }

    /// Lista de jobs sin métricas por ítem (para `dji state` liviano).
    pub fn jobs_light(&self, limit: i64) -> Result<Vec<JobView>> {
        self.jobs_internal(limit, false)
    }

    fn jobs_internal(&self, limit: i64, include_item_metrics: bool) -> Result<Vec<JobView>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, type, state, payload, result, error, attempts, created_at, started_at, finished_at, metrics
             FROM jobs ORDER BY id DESC LIMIT ?1",
        )?;
        let job_rows = stmt.query_map(params![limit], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })?;
        let mut jobs = Vec::new();
        for row in job_rows {
            let (
                id,
                job_type,
                state,
                payload,
                result,
                error,
                attempts,
                created_at,
                started_at,
                finished_at,
                metrics,
            ) = row?;
            let items = self.job_items(id, include_item_metrics)?;
            jobs.push(JobView {
                id,
                job_type,
                state,
                payload: parse_json_or_null(&payload),
                result: result.as_deref().map(parse_json_or_null),
                error,
                attempts,
                created_at,
                started_at,
                finished_at,
                metrics: metrics.as_deref().map(parse_json_or_null),
                items,
            });
        }
        Ok(jobs)
    }

    fn job_items(&self, job_id: i64, include_metrics: bool) -> Result<Vec<JobItemView>> {
        let sql = if include_metrics {
            "SELECT ji.id, ji.object_id, o.kind, o.rel_path, ji.state, ji.bytes_done, ji.total_bytes, ji.error,
                    ji.started_at, ji.finished_at, ji.metrics
             FROM job_items ji LEFT JOIN objects o ON o.id = ji.object_id
             WHERE ji.job_id = ?1 ORDER BY ji.id"
        } else {
            "SELECT ji.id, ji.object_id, o.kind, o.rel_path, ji.state, ji.bytes_done, ji.total_bytes, ji.error,
                    ji.started_at, ji.finished_at, NULL
             FROM job_items ji LEFT JOIN objects o ON o.id = ji.object_id
             WHERE ji.job_id = ?1 ORDER BY ji.id"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![job_id], |row| {
            let metrics: Option<String> = row.get(10)?;
            Ok(JobItemView {
                id: row.get(0)?,
                object_id: row.get(1)?,
                kind: row.get(2)?,
                rel_path: row.get(3)?,
                state: row.get(4)?,
                bytes_done: row.get(5)?,
                total_bytes: row.get(6)?,
                error: row.get(7)?,
                started_at: row.get(8)?,
                finished_at: row.get(9)?,
                metrics: metrics.as_deref().map(parse_json_or_null),
            })
        })?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    pub fn events(&self, limit: i64) -> Result<Vec<EventView>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at, kind, object_id, media_id, bytes, detail
             FROM events ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            let detail: Option<String> = row.get(6)?;
            Ok(EventView {
                id: row.get(0)?,
                at: row.get(1)?,
                kind: row.get(2)?,
                object_id: row.get(3)?,
                media_id: row.get(4)?,
                bytes: row.get(5)?,
                detail: detail.as_deref().map(parse_json_or_null),
            })
        })?;
        let mut events = Vec::new();
        for row in rows {
            events.push(row?);
        }
        Ok(events)
    }

    /// Reporte JSON con métricas de jobs e ítems. Sin `job_id` devuelve los
    /// últimos 20 jobs.
    pub fn report(&self, job_id: Option<i64>) -> Result<serde_json::Value> {
        let mut jobs = self.jobs(200)?;
        if let Some(id) = job_id {
            let found = jobs.iter().any(|job| job.id == id);
            if !found {
                return Err(Error::InvalidInput(format!("job {id} no encontrado")));
            }
            jobs.retain(|job| job.id == id);
        } else {
            jobs.truncate(20);
        }
        Ok(serde_json::json!({
            "generatedAt": now_iso(),
            "jobs": jobs,
        }))
    }

    /// Registra un evento de auditoría sin objeto (p. ej. cancel_requested).
    pub fn record_event(&self, kind: &str, detail: Option<&serde_json::Value>) -> Result<()> {
        insert_event(&self.conn, kind, None, None, None, detail)?;
        Ok(())
    }

    pub fn stats(&self) -> Result<StatsView> {
        let freed_bytes: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM events WHERE kind = 'cleanup_deleted'",
            [],
            |row| row.get(0),
        )?;
        let (library_objects, library_bytes): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0) FROM objects
             WHERE location = 'local' AND state = 'present' AND verified_at IS NOT NULL",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let library_media: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT media_id) FROM objects
             WHERE location = 'local' AND state = 'present' AND verified_at IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        let tagged_total: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM object_tags t JOIN objects o ON o.id = t.object_id WHERE o.location = 'camera'",
            [],
            |row| row.get(0),
        )?;
        let tagged_pending: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM object_tags t JOIN objects o ON o.id = t.object_id
             WHERE o.location = 'camera' AND o.state = 'present'",
            [],
            |row| row.get(0),
        )?;
        Ok(StatsView {
            freed_bytes,
            library_objects,
            library_bytes,
            library_media,
            tagged_pending,
            tagged_total,
        })
    }
}

pub(crate) fn parse_json_or_null(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or(serde_json::Value::String(raw.to_string()))
}

pub(crate) fn insert_event(
    conn: &Connection,
    kind: &str,
    object_id: Option<i64>,
    media_id: Option<i64>,
    bytes: Option<i64>,
    detail: Option<&serde_json::Value>,
) -> rusqlite::Result<()> {
    let detail_text = detail.map(|value| value.to_string());
    conn.execute(
        "INSERT INTO events(at, kind, object_id, media_id, bytes, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![now_iso(), kind, object_id, media_id, bytes, detail_text],
    )?;
    Ok(())
}

pub(crate) fn tag_for_object(
    conn: &Connection,
    object_id: i64,
) -> rusqlite::Result<Option<TagView>> {
    conn.query_row(
        "SELECT tag, assigned_by, reason, assigned_at FROM object_tags WHERE object_id = ?1 AND tag = 'secure-delete'",
        params![object_id],
        |row| {
            Ok(TagView {
                tag: row.get(0)?,
                assigned_by: row.get(1)?,
                reason: row.get(2)?,
                assigned_at: row.get(3)?,
            })
        },
    )
    .optional()
}

pub(crate) fn has_verified_local(
    conn: &Connection,
    media_id: Option<i64>,
) -> rusqlite::Result<bool> {
    let Some(media_id) = media_id else {
        return Ok(false);
    };
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM objects
         WHERE location = 'local' AND state = 'present' AND verified_at IS NOT NULL AND media_id = ?1",
        params![media_id],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

pub(crate) fn verified_local_backings(
    conn: &Connection,
    media_id: i64,
) -> rusqlite::Result<Vec<LocalBackingRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, volume_id, rel_path, size_bytes, blake3 FROM objects
         WHERE location = 'local' AND state = 'present' AND verified_at IS NOT NULL AND media_id = ?1
         ORDER BY id",
    )?;
    let rows = stmt.query_map(params![media_id], |row| {
        Ok(LocalBackingRow {
            object_id: row.get(0)?,
            volume_id: row.get(1)?,
            rel_path: row.get(2)?,
            size_bytes: row.get(3)?,
            blake3: row.get(4)?,
        })
    })?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migracion_v1_a_v2_conserva_datos_y_agrega_columnas() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("v1.sqlite3");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute(
                "INSERT INTO jobs(type, state, payload, result, attempts, created_at, started_at, finished_at)
                 VALUES ('copy', 'done', '{}', '{\"copied\":1}', 1, '2026-12-27T00:00:00.000-03:00',
                         '2026-12-27T00:00:00.000-03:00', '2026-12-27T00:00:01.000-03:00')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO job_items(job_id, object_id, state, bytes_done, total_bytes)
                 VALUES (1, NULL, 'done', 10, 10)",
                [],
            )
            .unwrap();
        }
        let catalog = Catalog::open(&db).unwrap();
        assert_eq!(catalog.schema_version().unwrap(), 2);
        let jobs = catalog.jobs(10).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_type, "copy");
        assert_eq!(jobs[0].result.as_ref().unwrap()["copied"], 1);
        assert!(jobs[0].metrics.is_none());
        assert_eq!(jobs[0].items.len(), 1);
        assert_eq!(jobs[0].items[0].bytes_done, 10);
        assert!(jobs[0].items[0].metrics.is_none());
        assert!(jobs[0].items[0].started_at.is_none());
        // Reabrir no vuelve a migrar ni pierde datos.
        drop(catalog);
        let reopened = Catalog::open(&db).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), 2);
        assert_eq!(reopened.jobs(10).unwrap().len(), 1);
    }
}
