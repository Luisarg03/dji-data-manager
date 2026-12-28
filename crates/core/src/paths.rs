//! Rutas XDG del catálogo y de la biblioteca local por defecto.
//!
//! El catálogo vive en XDG data (`<data>/dji-data-manager`), pero la
//! biblioteca por defecto se ubica dentro del directorio de imágenes del
//! usuario (XDG user dir `PICTURES`, por ejemplo `~/Imágenes`), en una carpeta
//! propia de la app para no mezclarse con otros contenidos:
//! `<PICTURES>/dji-data-manager/OsmoPocket4/<YYYY>/<YYYY-MM>/...` (panoramas
//! en `<YYYY-MM>-PANORAMA/<id>/`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

fn home_dir() -> Option<PathBuf> {
    non_empty_env("HOME").map(PathBuf::from)
}

/// Directorio de datos de la app (catálogo SQLite, caché de WebKit, etc.).
pub fn data_dir() -> PathBuf {
    let base = non_empty_env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("dji-data-manager")
}

fn parse_user_dirs_pictures(content: &str, home: &Path) -> Option<PathBuf> {
    let mut found: Option<PathBuf> = None;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("XDG_PICTURES_DIR=") else {
            continue;
        };
        let mut value = rest.trim();
        if let Some(stripped) = value.strip_prefix('"') {
            value = stripped.strip_suffix('"').unwrap_or(stripped);
        }
        let expanded = if let Some(rest) = value.strip_prefix("$HOME/") {
            Some(home.join(rest))
        } else if let Some(rest) = value.strip_prefix("${HOME}/") {
            Some(home.join(rest))
        } else {
            let path = PathBuf::from(value);
            if path == home {
                // XDG recomienda "$HOME" para deshabilitar el directorio.
                None
            } else if path.is_absolute() {
                Some(path)
            } else {
                None
            }
        };
        found = expanded;
    }
    found
}

/// Directorio de imágenes del usuario (XDG user dir `PICTURES`).
///
/// Orden: `XDG_PICTURES_DIR` (si es absoluto), `user-dirs.dirs` en
/// `$XDG_CONFIG_HOME`/`~/.config`, y fallback a `~/Imágenes` o `~/Pictures`.
pub fn pictures_dir() -> PathBuf {
    if let Some(value) = non_empty_env("XDG_PICTURES_DIR") {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            return path;
        }
    }
    if let Some(home) = home_dir() {
        let config_home = non_empty_env("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        if let Ok(content) = fs::read_to_string(config_home.join("user-dirs.dirs"))
            && let Some(path) = parse_user_dirs_pictures(&content, &home)
        {
            return path;
        }
        for name in ["Imágenes", "Pictures"] {
            let candidate = home.join(name);
            if candidate.is_dir() {
                return candidate;
            }
        }
        return home.join("Pictures");
    }
    data_dir().join("Pictures")
}

/// Directorio de logs JSONL diarios:
/// `$XDG_STATE_HOME/dji-data-manager/logs`, o `~/.local/state/dji-data-manager/logs`.
pub fn logs_dir() -> PathBuf {
    if let Some(state) = non_empty_env("XDG_STATE_HOME") {
        return PathBuf::from(state).join("dji-data-manager/logs");
    }
    if let Some(home) = home_dir() {
        return home.join(".local/state/dji-data-manager/logs");
    }
    data_dir().join("logs")
}

/// Raíz de biblioteca local por defecto: `<PICTURES>/dji-data-manager`.
/// Las copias se ubican en `<raíz>/OsmoPocket4/<YYYY>/<YYYY-MM>/...` y los
/// panoramas en `<raíz>/OsmoPocket4/<YYYY>/<YYYY-MM>-PANORAMA/<id>/...`.
pub fn default_library_root() -> PathBuf {
    pictures_dir().join("dji-data-manager")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_user_dirs_con_home_y_rutas_absolutas() {
        let home = Path::new("/home/ana");
        let content = r#"
# comentario
XDG_DESKTOP_DIR="$HOME/Escritorio"
XDG_PICTURES_DIR="$HOME/Imágenes"
XDG_DOWNLOAD_DIR="$HOME/Descargas"
"#;
        assert_eq!(
            parse_user_dirs_pictures(content, home),
            Some(PathBuf::from("/home/ana/Imágenes"))
        );
        assert_eq!(
            parse_user_dirs_pictures("XDG_PICTURES_DIR=\"/mnt/fotos\"\n", home),
            Some(PathBuf::from("/mnt/fotos"))
        );
        assert_eq!(
            parse_user_dirs_pictures("XDG_PICTURES_DIR=\"${HOME}/Fotos\"\n", home),
            Some(PathBuf::from("/home/ana/Fotos"))
        );
    }

    #[test]
    fn ignora_pictures_deshabilitado_o_invalido() {
        let home = Path::new("/home/ana");
        assert_eq!(
            parse_user_dirs_pictures("XDG_PICTURES_DIR=\"$HOME\"\n", home),
            None
        );
        assert_eq!(
            parse_user_dirs_pictures("XDG_PICTURES_DIR=\"relativo/Fotos\"\n", home),
            None
        );
        assert_eq!(
            parse_user_dirs_pictures("XDG_VIDEOS_DIR=\"$HOME/Vídeos\"\n", home),
            None
        );
        assert_eq!(parse_user_dirs_pictures("", home), None);
    }

    #[test]
    fn default_library_root_es_absoluto() {
        assert!(default_library_root().is_absolute());
        assert!(data_dir().is_absolute());
    }
}
