//! Escaneo read-only de `DCIM/`: clasificación, fechas, agrupación y registro
//! de objetos de cámara en el catálogo. No hashea contenidos ni modifica archivos.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use dji_media::{MediaKind, captured_at_from, date_part, group_for_rel_path};
use rusqlite::{OptionalExtension, params};

use crate::catalog::{Catalog, VolumeRow, has_verified_local, tag_for_object};
use crate::fsutil::{mtime_ns, now_iso};
use crate::model::{ScanResult, ScannedCapture, ScannedFile};
use crate::{Error, Result};

#[derive(Debug, Clone)]
struct Entry {
    rel_path: String,
    name: String,
    kind: MediaKind,
    size_bytes: i64,
    mtime_ns: i64,
    captured_at: String,
    capture_key: String,
    capture_kind: String,
    capture_name: String,
}

#[derive(Debug, Clone)]
struct ObjectSnapshot {
    id: i64,
    size_bytes: i64,
    mtime_ns: i64,
    state: String,
    media_id: Option<i64>,
    parent_object_id: Option<i64>,
}

impl Catalog {
    /// Escanea una fuente de cámara (raíz del volumen o la carpeta `DCIM`).
    ///
    /// `identity` debe ser estable para el volumen (por ejemplo `uuid:...`).
    /// Si se omite se usa `path:<raíz canónica>` (fallback de carpeta).
    pub fn scan_source(
        &mut self,
        source_root: &Path,
        identity: Option<&str>,
        label: Option<&str>,
        fs_type: Option<&str>,
    ) -> Result<ScanResult> {
        let source_canon = fs::canonicalize(source_root)?;
        let (mount_root, dcim_dir) = locate_dcim(&source_canon)?;
        let mount_root_str = mount_root.to_string_lossy().to_string();
        let auto_identity;
        let identity = match identity {
            Some(value) if !value.trim().is_empty() => value,
            _ => {
                auto_identity = format!("path:{mount_root_str}");
                &auto_identity
            }
        };
        let default_label = mount_root
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "Cámara".to_string());
        let label = label.unwrap_or(&default_label);

        let volume_id =
            self.ensure_volume("camera", identity, Some(label), fs_type, &mount_root_str)?;

        let (mut entries, ignored_files) = enumerate_dcim(&dcim_dir)?;
        entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        // Upsert de objetos de cámara en una transacción.
        let tx = self.conn.transaction()?;
        let mut object_ids: HashMap<String, i64> = HashMap::new();
        for entry in &entries {
            let existing: Option<(i64, String)> = tx
                .query_row(
                    "SELECT id, state FROM objects
                     WHERE location = 'camera' AND volume_id = ?1 AND rel_path = ?2",
                    params![volume_id, entry.rel_path],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let now = now_iso();
            let object_id = match existing {
                Some((id, state)) => {
                    let tagged = tag_for_object(&tx, id)?.is_some();
                    // Si el objeto ya tiene tag (o fue borrado), su firma registrada
                    // no se actualiza nunca: una limpieza posterior debe fallar cerrada.
                    if state == "present" && !tagged {
                        tx.execute(
                            "UPDATE objects SET kind = ?1, size_bytes = ?2, mtime_ns = ?3, updated_at = ?4
                             WHERE id = ?5",
                            params![
                                entry.kind.as_str(),
                                entry.size_bytes,
                                entry.mtime_ns,
                                now,
                                id
                            ],
                        )?;
                    }
                    id
                }
                None => {
                    tx.execute(
                        "INSERT INTO objects(media_id, kind, location, volume_id, rel_path, size_bytes,
                                mtime_ns, blake3, state, verified_at, parent_object_id, created_at, updated_at)
                         VALUES (NULL, ?1, 'camera', ?2, ?3, ?4, ?5, NULL, 'present', NULL, NULL, ?6, ?6)",
                        params![
                            entry.kind.as_str(),
                            volume_id,
                            entry.rel_path,
                            entry.size_bytes,
                            entry.mtime_ns,
                            now
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            object_ids.insert(entry.rel_path.clone(), object_id);
        }

        // Enlaza cada LRF con su MP4 compañero (mismo directorio y mismo stem).
        let mut mp4_by_stem: HashMap<(String, String), i64> = HashMap::new();
        for entry in &entries {
            if entry.kind == MediaKind::Mp4
                && let Some(id) = object_ids.get(&entry.rel_path)
            {
                let (dir, stem) = split_rel(&entry.rel_path);
                mp4_by_stem.insert((dir, stem), *id);
            }
        }
        for entry in &entries {
            if entry.kind != MediaKind::Lrf {
                continue;
            }
            let Some(lrf_id) = object_ids.get(&entry.rel_path) else {
                continue;
            };
            let (dir, stem) = split_rel(&entry.rel_path);
            let parent = mp4_by_stem.get(&(dir, stem)).copied();
            let now = now_iso();
            match parent {
                Some(parent_id) => {
                    tx.execute(
                        "UPDATE objects SET parent_object_id = ?1, updated_at = ?2
                         WHERE id = ?3 AND state = 'present'",
                        params![parent_id, now, lrf_id],
                    )?;
                }
                None => {
                    // Sin MP4 no hay padre; no tocar objetos ya taggeados.
                    tx.execute(
                        "UPDATE objects SET parent_object_id = NULL, updated_at = ?1
                         WHERE id = ?2 AND state = 'present'
                           AND NOT EXISTS (SELECT 1 FROM object_tags WHERE object_id = ?2)",
                        params![now, lrf_id],
                    )?;
                }
            }
        }
        tx.commit()?;

        // Releer estado real del catálogo para construir el DTO.
        let mut snapshots: HashMap<String, ObjectSnapshot> = HashMap::new();
        for entry in &entries {
            let Some(object_id) = object_ids.get(&entry.rel_path) else {
                continue;
            };
            let snap = self.conn.query_row(
                "SELECT id, size_bytes, mtime_ns, state, media_id, parent_object_id FROM objects WHERE id = ?1",
                params![object_id],
                |row| {
                    Ok(ObjectSnapshot {
                        id: row.get(0)?,
                        size_bytes: row.get(1)?,
                        mtime_ns: row.get(2)?,
                        state: row.get(3)?,
                        media_id: row.get(4)?,
                        parent_object_id: row.get(5)?,
                    })
                },
            )?;
            snapshots.insert(entry.rel_path.clone(), snap);
        }

        let mut groups: BTreeMap<String, ScannedCapture> = BTreeMap::new();
        for entry in &entries {
            let Some(snap) = snapshots.get(&entry.rel_path) else {
                continue;
            };
            let tag = tag_for_object(&self.conn, snap.id)?;
            let backed_up = if entry.kind == MediaKind::Lrf {
                let parent_media = match snap.parent_object_id {
                    Some(parent_id) => self
                        .conn
                        .query_row(
                            "SELECT media_id FROM objects WHERE id = ?1",
                            params![parent_id],
                            |row| row.get::<_, Option<i64>>(0),
                        )
                        .optional()?
                        .flatten(),
                    None => None,
                };
                has_verified_local(&self.conn, parent_media)?
            } else {
                has_verified_local(&self.conn, snap.media_id)?
            };

            let blocked = if snap.state == "deleted" {
                Some("archivo nuevo en la ruta de un objeto ya borrado; no se toca".to_string())
            } else if snap.state != "present" {
                Some("objeto no presente en el catálogo".to_string())
            } else if tag.is_some()
                && (snap.size_bytes != entry.size_bytes || snap.mtime_ns != entry.mtime_ns)
            {
                Some("el archivo cambió desde la verificación; limpieza bloqueada".to_string())
            } else {
                None
            };

            let scanned = ScannedFile {
                object_id: snap.id,
                rel_path: entry.rel_path.clone(),
                name: entry.name.clone(),
                kind: entry.kind.as_str().to_string(),
                is_proxy: entry.kind.is_proxy(),
                copyable: entry.kind.is_copyable(),
                size_bytes: entry.size_bytes,
                mtime_ns: entry.mtime_ns,
                captured_at: entry.captured_at.clone(),
                state: snap.state.clone(),
                tag,
                backed_up,
                blocked,
            };

            groups
                .entry(entry.capture_key.clone())
                .and_modify(|capture| {
                    capture.files.push(scanned.clone());
                    if entry.captured_at < capture.captured_at {
                        capture.captured_at = entry.captured_at.clone();
                        capture.date = date_part(&entry.captured_at).to_string();
                    }
                })
                .or_insert_with(|| ScannedCapture {
                    capture_key: entry.capture_key.clone(),
                    capture_kind: entry.capture_kind.clone(),
                    captured_at: entry.captured_at.clone(),
                    date: date_part(&entry.captured_at).to_string(),
                    name: entry.capture_name.clone(),
                    selectable: false,
                    files: vec![scanned],
                });
        }

        let mut captures: Vec<ScannedCapture> = groups.into_values().collect();
        for capture in &mut captures {
            capture.files.sort_by_key(|file| {
                MediaKind::from_name(&file.name).map_or(9, MediaKind::sort_order)
            });
            capture.selectable = capture
                .files
                .iter()
                .any(|file| file.copyable && file.state == "present" && file.blocked.is_none());
        }
        captures.sort_by(|a, b| {
            b.captured_at
                .cmp(&a.captured_at)
                .then_with(|| a.capture_key.cmp(&b.capture_key))
        });

        let volume_row: VolumeRow = self.volume_by_id(volume_id)?;
        Ok(ScanResult {
            volume: volume_row.view(&mount_root_str),
            captures,
            ignored_files,
        })
    }
}

fn split_rel(rel_path: &str) -> (String, String) {
    let dir = rel_path
        .rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default();
    let file = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
    (dir, stem.to_string())
}

fn locate_dcim(source_canon: &Path) -> Result<(PathBuf, PathBuf)> {
    let direct_dcim = source_canon.join("DCIM");
    let mount_root = if fs::symlink_metadata(&direct_dcim)
        .map(|meta| meta.file_type().is_dir())
        .unwrap_or(false)
    {
        source_canon.to_path_buf()
    } else if source_canon
        .file_name()
        .map(|name| name == "DCIM")
        .unwrap_or(false)
        && let Some(parent) = source_canon.parent()
    {
        parent.to_path_buf()
    } else {
        return Err(Error::NoDcim(source_canon.to_string_lossy().to_string()));
    };
    let dcim = mount_root.join("DCIM");
    let meta = fs::symlink_metadata(&dcim)?;
    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
        return Err(Error::NoDcim(dcim.to_string_lossy().to_string()));
    }
    Ok((mount_root, dcim))
}

fn dji_subdir_entries(dir: &Path, subdir_name: &str, ignored: &mut usize) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut children: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let file_type = child.file_type()?;
        if !file_type.is_file() {
            if file_type.is_dir() {
                // Subdirectorios inesperados dentro de DJI_*: se ignoran completos.
            } else {
                *ignored += 1;
            }
            continue;
        }
        let name = child.file_name().to_string_lossy().to_string();
        let Some(kind) = MediaKind::from_name(&name) else {
            *ignored += 1;
            continue;
        };
        let meta = fs::symlink_metadata(child.path())?;
        let rel_path = format!("DCIM/{subdir_name}/{name}");
        let Some(group) = group_for_rel_path(&rel_path) else {
            *ignored += 1;
            continue;
        };
        let mtime = mtime_ns(&meta);
        let captured_at = captured_at_from(&name, meta.mtime());
        let capture_name = group
            .group_key
            .split_once(':')
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_else(|| group.group_key.clone());
        entries.push(Entry {
            rel_path,
            name,
            kind,
            size_bytes: meta.len().min(i64::MAX as u64) as i64,
            mtime_ns: mtime,
            captured_at,
            capture_key: group.group_key,
            capture_kind: group.capture_kind.to_string(),
            capture_name,
        });
    }
    Ok(entries)
}

fn panorama_entries(dir: &Path, ignored: &mut usize) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut subdirs: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    subdirs.sort_by_key(|entry| entry.file_name());
    for subdir in subdirs {
        let sub_type = subdir.file_type()?;
        if !sub_type.is_dir() {
            if sub_type.is_file() {
                *ignored += 1;
            }
            continue;
        }
        let subdir_name = subdir.file_name().to_string_lossy().to_string();
        // Solo se reconocen carpetas de panorama con estructura <id>/<archivos>.
        if subdir_name.is_empty() || subdir_name.starts_with('.') {
            continue;
        }
        let pano_dir = subdir.path();
        let mut files: Vec<_> = fs::read_dir(&pano_dir)?.collect::<std::io::Result<Vec<_>>>()?;
        files.sort_by_key(|entry| entry.file_name());
        for file in files {
            let file_type = file.file_type()?;
            if !file_type.is_file() {
                *ignored += 1;
                continue;
            }
            let name = file.file_name().to_string_lossy().to_string();
            let Some(kind) = MediaKind::from_name(&name) else {
                *ignored += 1;
                continue;
            };
            let meta = fs::symlink_metadata(file.path())?;
            let rel_path = format!("DCIM/PANORAMA/{subdir_name}/{name}");
            let Some(group) = group_for_rel_path(&rel_path) else {
                *ignored += 1;
                continue;
            };
            let mtime = mtime_ns(&meta);
            let captured_at = captured_at_from(&name, meta.mtime());
            entries.push(Entry {
                rel_path,
                name,
                kind,
                size_bytes: meta.len().min(i64::MAX as u64) as i64,
                mtime_ns: mtime,
                captured_at,
                capture_key: group.group_key,
                capture_kind: group.capture_kind.to_string(),
                capture_name: format!("PANORAMA/{subdir_name}"),
            });
        }
    }
    Ok(entries)
}

fn enumerate_dcim(dcim_dir: &Path) -> Result<(Vec<Entry>, usize)> {
    let mut entries = Vec::new();
    let mut ignored = 0usize;
    let mut children: Vec<_> = fs::read_dir(dcim_dir)?.collect::<std::io::Result<Vec<_>>>()?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let file_type = child.file_type()?;
        let name = child.file_name().to_string_lossy().to_string();
        if file_type.is_dir() {
            if name.starts_with("DJI_") {
                entries.extend(dji_subdir_entries(&child.path(), &name, &mut ignored)?);
            } else if name == "PANORAMA" {
                entries.extend(panorama_entries(&child.path(), &mut ignored)?);
            }
            // Otros directorios dentro de DCIM se ignoran por completo.
        } else {
            ignored += 1;
        }
    }
    Ok((entries, ignored))
}
