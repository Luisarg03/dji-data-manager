//! Utilidades de filesystem con foco en seguridad de rutas y publicación atómica.

use std::ffi::CString;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::Error;

/// Buffer acotado para copia/hash (regla: 8–16 MiB).
pub const COPY_BUFFER_BYTES: usize = 16 * 1024 * 1024;
pub const TEMP_PREFIX: &str = ".dji-tmp-";
pub const TEMP_SUFFIX: &str = ".part";

pub fn now_iso() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%.3f%:z")
        .to_string()
}

pub fn mtime_ns(meta: &Metadata) -> i64 {
    let nanos = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
    nanos.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// BLAKE3 + tamaño cancelable usando un buffer provisto (máx. 16 MiB).
/// Devuelve `Ok(None)` si se canceló.
pub fn hash_file_cancellable_with_buf(
    path: &Path,
    cancel: &AtomicBool,
    buf: &mut [u8],
) -> Result<Option<(String, u64)>, Error> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut total: u64 = 0;
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let n = file.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    if cancel.load(Ordering::SeqCst) {
        return Ok(None);
    }
    Ok(Some((hasher.finalize().to_hex().to_string(), total)))
}

pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Rename atómico que falla con `AlreadyExists` si el destino existe.
/// Usa `renameat2(RENAME_NOREPLACE)` y cae a `hard_link` + `unlink` si el
/// filesystem no soporta el flag. Nunca sobrescribe.
pub fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "ruta con NUL"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "ruta con NUL"))?;
    // SAFETY: punteros C válidos durante la llamada.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            c_src.as_ptr(),
            libc::AT_FDCWD,
            c_dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP) => {
            // Fallback sin sobrescritura: hard_link es atómico y falla si existe.
            match fs::hard_link(src, dst) {
                Ok(()) => fs::remove_file(src),
                Err(link_err) if link_err.kind() == io::ErrorKind::AlreadyExists => Err(link_err),
                Err(link_err) => Err(link_err),
            }
        }
        _ => Err(err),
    }
}

/// Resultado de validar una ruta relativa antes de leer o borrar.
#[derive(Debug)]
pub enum PathCheck {
    Present { path: PathBuf, metadata: Metadata },
    Absent,
    Unsafe(String),
}

fn components_if_safe(rel_path: &str) -> Option<Vec<&str>> {
    if rel_path.is_empty() || rel_path.starts_with('/') || rel_path.contains('\\') {
        return None;
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return None;
    }
    Some(parts)
}

/// Valida una ruta relativa a `DCIM/` (estructura reconocida) sin seguir
/// symlinks y devuelve el metadata del archivo final si existe.
pub fn check_camera_rel_path(mount_root: &Path, rel_path: &str) -> PathCheck {
    if !dji_media::is_recognized_rel_path(rel_path) {
        return PathCheck::Unsafe(format!(
            "ruta fuera de la estructura DCIM reconocida: {rel_path}"
        ));
    }
    let Some(parts) = components_if_safe(rel_path) else {
        return PathCheck::Unsafe(format!("ruta con componentes no permitidos: {rel_path}"));
    };
    walk_no_symlinks(mount_root, &parts)
}

/// Valida una ruta relativa a la raíz de la biblioteca local, sin seguir symlinks.
pub fn check_local_rel_path(library_root: &Path, rel_path: &str) -> PathCheck {
    let Some(parts) = components_if_safe(rel_path) else {
        return PathCheck::Unsafe(format!("ruta local no permitida: {rel_path}"));
    };
    walk_no_symlinks(library_root, &parts)
}

fn walk_no_symlinks(root: &Path, parts: &[&str]) -> PathCheck {
    let mut current = root.to_path_buf();
    let last_index = parts.len().saturating_sub(1);
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return PathCheck::Absent,
            Err(err) => {
                return PathCheck::Unsafe(format!("no se pudo leer {}: {err}", current.display()));
            }
        };
        if metadata.file_type().is_symlink() {
            return PathCheck::Unsafe(format!("symlink no permitido: {}", current.display()));
        }
        if index == last_index {
            if !metadata.file_type().is_file() {
                return PathCheck::Unsafe(format!("no es archivo regular: {}", current.display()));
            }
            return PathCheck::Present {
                path: current,
                metadata,
            };
        }
        if !metadata.file_type().is_dir() {
            return PathCheck::Unsafe(format!(
                "componente no es directorio: {}",
                current.display()
            ));
        }
    }
    PathCheck::Unsafe("ruta vacía".to_string())
}

pub fn temp_file_name(pid: u32, job_id: i64, object_id: i64, nonce: u64) -> String {
    format!("{TEMP_PREFIX}{pid}-{job_id}-{object_id}-{nonce}{TEMP_SUFFIX}")
}

fn pid_is_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn clean_stale_temps_in(dir: &Path) -> usize {
    let mut removed = 0;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            removed += clean_stale_temps_in(&entry.path());
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(TEMP_PREFIX) || !name.ends_with(TEMP_SUFFIX) {
            continue;
        }
        let pid = name[TEMP_PREFIX.len()..]
            .split('-')
            .next()
            .and_then(|s| s.parse::<u32>().ok());
        match pid {
            Some(pid) if pid_is_alive(pid) => {}
            Some(_) if fs::remove_file(entry.path()).is_ok() => removed += 1,
            _ => {}
        }
    }
    removed
}

/// Limpia temporales de copia abandonados por procesos muertos dentro de la
/// biblioteca (`<root>/OsmoPocket4`). Nunca toca archivos finales.
pub fn clean_stale_temps(library_root: &Path) -> usize {
    let app_dir = library_root.join("OsmoPocket4");
    if !app_dir.is_dir() {
        return 0;
    }
    clean_stale_temps_in(&app_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rename_noreplace_no_pisa() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, b"nuevo").unwrap();
        fs::write(&b, b"viejo").unwrap();
        let err = rename_noreplace(&a, &b).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&b).unwrap(), b"viejo");
        assert!(a.exists());
    }

    #[test]
    fn rename_noreplace_publica_si_no_existe() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, b"nuevo").unwrap();
        rename_noreplace(&a, &b).unwrap();
        assert!(!a.exists());
        assert_eq!(fs::read(&b).unwrap(), b"nuevo");
    }

    #[test]
    fn hash_file_lee_con_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let mut f = File::create(&path).unwrap();
        let data = vec![7u8; COPY_BUFFER_BYTES + 123];
        f.write_all(&data).unwrap();
        let cancel = AtomicBool::new(false);
        let mut buf = vec![0u8; COPY_BUFFER_BYTES];
        let (hash, size) = hash_file_cancellable_with_buf(&path, &cancel, &mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(size as usize, data.len());
        assert_eq!(hash, blake3::hash(&data).to_hex().to_string());
    }

    #[test]
    fn hash_cancelable_devuelve_none_si_esta_cancelado_y_hash_si_no() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        let data = vec![9u8; COPY_BUFFER_BYTES + 17];
        fs::write(&path, &data).unwrap();
        let cancel = AtomicBool::new(false);
        let mut buf = vec![0u8; COPY_BUFFER_BYTES];
        let (hash, size) = hash_file_cancellable_with_buf(&path, &cancel, &mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(size as usize, data.len());
        assert_eq!(hash, blake3::hash(&data).to_hex().to_string());
        cancel.store(true, Ordering::SeqCst);
        assert!(
            hash_file_cancellable_with_buf(&path, &cancel, &mut buf)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn check_camera_rechaza_traversal_symlink_y_misc() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("DCIM/DJI_001")).unwrap();
        fs::create_dir_all(root.join("MISC")).unwrap();
        fs::write(root.join("DCIM/DJI_001/a.JPG"), b"x").unwrap();
        fs::write(root.join("MISC/a.JPG"), b"x").unwrap();
        assert!(matches!(
            check_camera_rel_path(root, "DCIM/DJI_001/a.JPG"),
            PathCheck::Present { .. }
        ));
        assert!(matches!(
            check_camera_rel_path(root, "DCIM/../MISC/a.JPG"),
            PathCheck::Unsafe(_)
        ));
        assert!(matches!(
            check_camera_rel_path(root, "MISC/a.JPG"),
            PathCheck::Unsafe(_)
        ));
        let target = dir.path().join("afuera.JPG");
        fs::write(&target, b"afuera").unwrap();
        std::os::unix::fs::symlink(&target, root.join("DCIM/DJI_001/link.JPG")).unwrap();
        assert!(matches!(
            check_camera_rel_path(root, "DCIM/DJI_001/link.JPG"),
            PathCheck::Unsafe(_)
        ));
    }

    #[test]
    fn limpia_temporales_de_pid_muerto_y_conserva_los_vivos() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("OsmoPocket4/2026/2026-11/DJI_001");
        fs::create_dir_all(&dest).unwrap();
        let dead = dest.join(temp_file_name(u32::MAX - 1, 1, 1, 0));
        let alive = dest.join(temp_file_name(std::process::id(), 1, 1, 0));
        let final_file = dest.join("DJI_real.JPG");
        fs::write(&dead, b"x").unwrap();
        fs::write(&alive, b"x").unwrap();
        fs::write(&final_file, b"x").unwrap();
        assert_eq!(clean_stale_temps(dir.path()), 1);
        assert!(!dead.exists());
        assert!(alive.exists());
        assert!(final_file.exists());
    }
}
