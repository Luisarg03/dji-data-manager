//! Reglas puras de medios de la DJI Osmo Pocket 4: clasificación, fechas y
//! agrupación de capturas. No toca SQLite, ni el filesystem, ni decide borrados.

use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone, Utc};

/// Tipo de archivo reconocido dentro de `DCIM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Jpeg,
    Dng,
    Mp4,
    Lrf,
}

impl MediaKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Dng => "dng",
            Self::Mp4 => "mp4",
            Self::Lrf => "lrf",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "jpeg" => Some(Self::Jpeg),
            "dng" => Some(Self::Dng),
            "mp4" => Some(Self::Mp4),
            "lrf" => Some(Self::Lrf),
            _ => None,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
        match ext.as_str() {
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "dng" => Some(Self::Dng),
            "mp4" => Some(Self::Mp4),
            "lrf" => Some(Self::Lrf),
            _ => None,
        }
    }

    /// Originales que se copian y respaldan. El LRF es solo un proxy.
    pub const fn is_copyable(self) -> bool {
        !matches!(self, Self::Lrf)
    }

    pub const fn is_proxy(self) -> bool {
        matches!(self, Self::Lrf)
    }

    /// Orden de presentación dentro de una captura.
    pub const fn sort_order(self) -> u8 {
        match self {
            Self::Jpeg => 0,
            Self::Dng => 1,
            Self::Mp4 => 2,
            Self::Lrf => 3,
        }
    }
}

/// Captura lógica: foto (JPG/DNG), video (MP4/LRF) o panorama (carpeta).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupInfo {
    pub group_key: String,
    pub capture_kind: &'static str,
}

/// Parsea `DJI_YYYYMMDDHHMMSS_...` y devuelve la fecha/hora local naive.
pub fn parse_dji_timestamp(name: &str) -> Option<NaiveDateTime> {
    let rest = name.strip_prefix("DJI_")?;
    let digits = rest.get(..14)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i32 = digits[0..4].parse().ok()?;
    let month: u32 = digits[4..6].parse().ok()?;
    let day: u32 = digits[6..8].parse().ok()?;
    let hour: u32 = digits[8..10].parse().ok()?;
    let minute: u32 = digits[10..12].parse().ok()?;
    let second: u32 = digits[12..14].parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, second)
}

/// Fecha de captura (`YYYY-MM-DDTHH:MM:SS`): primero el nombre, si no el mtime.
/// No se asume zona horaria: el timestamp del nombre se usa tal cual y el mtime
/// se interpreta en la zona local del equipo.
pub fn captured_at_from(name: &str, mtime_secs: i64) -> String {
    if let Some(dt) = parse_dji_timestamp(name) {
        return dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    }
    match Local.timestamp_opt(mtime_secs, 0).single() {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%S").to_string(),
        None => Utc
            .timestamp_opt(mtime_secs, 0)
            .single()
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S").to_string())
            .unwrap_or_else(|| "1970-01-01T00:00:00".to_string()),
    }
}

/// Primeros 10 caracteres de una fecha de captura (`YYYY-MM-DD`).
pub fn date_part(captured_at: &str) -> &str {
    captured_at.get(..10).unwrap_or(captured_at)
}

pub fn year_part(captured_at: &str) -> &str {
    captured_at.get(..4).unwrap_or("0000")
}

/// Calcula la clave de captura a partir de la ruta relativa a `DCIM/`.
///
/// - `DJI_001/DJI_..._0001_D.JPG` y su `.DNG` comparten `dji:DJI_001/DJI_..._0001_D`.
/// - `DJI_001/DJI_..._0002_D.MP4` y su `.LRF` comparten la misma clave.
/// - `PANORAMA/001_0010/PANO_0001.JPG` usa `pano:PANORAMA/001_0010` para no
///   mezclar carpetas de panorama con nombres repetidos.
pub fn group_for_rel_path(rel_path: &str) -> Option<GroupInfo> {
    let parts: Vec<&str> = rel_path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 3 || parts[0] != "DCIM" {
        return None;
    }
    let subdir = parts[1];
    let file_name = *parts.last()?;
    if subdir == "PANORAMA" {
        if parts.len() != 4 {
            return None;
        }
        return Some(GroupInfo {
            group_key: format!("pano:PANORAMA/{}", parts[2]),
            capture_kind: "panorama",
        });
    }
    if parts.len() != 3 || !subdir.starts_with("DJI_") {
        return None;
    }
    let kind = MediaKind::from_name(file_name)?;
    let stem = file_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(file_name);
    let capture_kind = if kind.is_proxy() || matches!(kind, MediaKind::Mp4) {
        "video"
    } else {
        "photo"
    };
    Some(GroupInfo {
        group_key: format!("dji:{subdir}/{stem}"),
        capture_kind,
    })
}

/// `true` si la ruta relativa tiene una forma reconocida y por lo tanto es
/// elegible para registro/limpieza. Nunca acepta `..`, rutas absolutas ni `MISC`.
pub fn is_recognized_rel_path(rel_path: &str) -> bool {
    if rel_path.starts_with('/') || rel_path.contains('\\') {
        return false;
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return false;
    }
    if parts.len() < 3 || parts[0] != "DCIM" {
        return false;
    }
    let file_name = *parts.last().unwrap_or(&"");
    if MediaKind::from_name(file_name).is_none() {
        return false;
    }
    let subdir = parts[1];
    if subdir == "PANORAMA" {
        parts.len() == 4
    } else {
        parts.len() == 3 && subdir.starts_with("DJI_")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clasifica_extensiones_sin_distinguir_mayusculas() {
        assert_eq!(MediaKind::from_name("A.JPG"), Some(MediaKind::Jpeg));
        assert_eq!(MediaKind::from_name("A.jpeg"), Some(MediaKind::Jpeg));
        assert_eq!(MediaKind::from_name("A.DNG"), Some(MediaKind::Dng));
        assert_eq!(MediaKind::from_name("A.MP4"), Some(MediaKind::Mp4));
        assert_eq!(MediaKind::from_name("A.LRF"), Some(MediaKind::Lrf));
        assert_eq!(MediaKind::from_name("A.THM"), None);
        assert!(!MediaKind::Lrf.is_copyable());
        assert!(MediaKind::Mp4.is_copyable());
    }

    #[test]
    fn timestamp_del_nombre_tiene_prioridad_sobre_mtime() {
        assert_eq!(
            captured_at_from("DJI_20261126092503_0001_D.JPG", 0),
            "2026-11-26T09:25:03"
        );
        assert_eq!(
            date_part(&captured_at_from("DJI_20261126092503_0001_D.MP4", 0)),
            "2026-11-26"
        );
        assert_eq!(parse_dji_timestamp("DJI_20261399999999_0001_D.JPG"), None);
    }

    #[test]
    fn fallback_a_mtime_para_panoramas() {
        let value = captured_at_from("PANO_0001.JPG", 1_700_000_000);
        assert_eq!(value.len(), 19);
        assert!(value.starts_with("2023-11-1"));
    }

    #[test]
    fn agrupa_por_captura_y_preserva_panoramas() {
        let jpg = group_for_rel_path("DCIM/DJI_001/DJI_20261126092503_0001_D.JPG").unwrap();
        let dng = group_for_rel_path("DCIM/DJI_001/DJI_20261126092503_0001_D.DNG").unwrap();
        assert_eq!(jpg, dng);
        assert_eq!(jpg.capture_kind, "photo");

        let mp4 = group_for_rel_path("DCIM/DJI_001/DJI_20261126092504_0002_D.MP4").unwrap();
        let lrf = group_for_rel_path("DCIM/DJI_001/DJI_20261126092504_0002_D.LRF").unwrap();
        assert_eq!(mp4, lrf);
        assert_eq!(mp4.capture_kind, "video");

        let p1 = group_for_rel_path("DCIM/PANORAMA/001_0010/PANO_0001.JPG").unwrap();
        let p2 = group_for_rel_path("DCIM/PANORAMA/001_0011/PANO_0001.JPG").unwrap();
        assert_ne!(p1.group_key, p2.group_key);
        assert_eq!(p1.capture_kind, "panorama");
    }

    #[test]
    fn reconoce_solo_rutas_dcim_validas() {
        assert!(is_recognized_rel_path(
            "DCIM/DJI_001/DJI_20261126092503_0001_D.JPG"
        ));
        assert!(is_recognized_rel_path(
            "DCIM/PANORAMA/001_0010/PANO_0001.JPG"
        ));
        assert!(!is_recognized_rel_path("DCIM/../MISC/a.THM"));
        assert!(!is_recognized_rel_path(
            "DCIM/DJI_001/../../rclone_log_packages"
        ));
        assert!(!is_recognized_rel_path("MISC/THM/a.THM"));
        assert!(!is_recognized_rel_path("/DCIM/DJI_001/a.JPG"));
        assert!(!is_recognized_rel_path("DCIM/OTRA/a.JPG"));
        assert!(!is_recognized_rel_path("DCIM/DJI_001/a.THM"));
        assert!(!is_recognized_rel_path(
            "DCIM/PANORAMA/001_0010/sub/PANO_0001.JPG"
        ));
    }
}
