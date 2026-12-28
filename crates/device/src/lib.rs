//! `dji-device`: detección de volúmenes, montaje/expulsión vía UDisks2/udev e
//! identidad de volumen. No decide qué archivos se borran.
//!
//! Usa `lsblk -J` para enumerar y `udisksctl` para montar/desmontar/expulsar.
//! No usa zbus ni requiere privilegios directos: la autorización la maneja
//! polkit a través de UDisks.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

const LSBLK_COLUMNS: &str = "NAME,PATH,SIZE,FSTYPE,LABEL,UUID,TRAN,RM,MOUNTPOINTS,PKNAME";

#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("dispositivo inválido: {0}")]
    InvalidDevice(String),
    #[error("falló {program}: {message}")]
    Command {
        program: &'static str,
        message: String,
    },
    #[error("no se pudo interpretar la salida de {program}: {message}")]
    Parse {
        program: &'static str,
        message: String,
    },
    #[error("no se encontró el volumen {0}")]
    NotFound(String),
    #[error("el volumen {0} no está montado")]
    NotMounted(String),
    #[error(
        "el volumen {device} no coincide con la identidad esperada {expected} (encontrada: {found:?})"
    )]
    IdentityMismatch {
        device: String,
        expected: String,
        found: Option<String>,
    },
    #[error("el volumen {0} no quedó montado en modo escritura")]
    NotWritable(String),
    #[error("error de E/S: {0}")]
    Io(#[from] io::Error),
}

pub type Result<T> = std::result::Result<T, DeviceError>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemovableVolume {
    pub device: String,
    pub name: String,
    pub parent_device: Option<String>,
    pub size_bytes: u64,
    pub fs_type: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub mount_points: Vec<String>,
    pub is_usb: bool,
    pub is_removable: bool,
}

impl RemovableVolume {
    /// Identidad estable para el catálogo: `uuid:<UUID>` si existe.
    pub fn identity(&self) -> Option<String> {
        self.uuid
            .as_deref()
            .map(|uuid| uuid.trim())
            .filter(|uuid| !uuid.is_empty())
            .map(|uuid| format!("uuid:{uuid}"))
    }

    pub fn first_mount_point(&self) -> Option<&str> {
        self.mount_points.first().map(String::as_str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MountedVolume {
    pub device: String,
    pub parent_device: Option<String>,
    pub mount_point: String,
    pub read_only: bool,
    pub fs_type: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
}

impl MountedVolume {
    /// Identidad que debe coincidir con la registrada en el catálogo.
    pub fn identity(&self) -> Option<String> {
        self.uuid
            .as_deref()
            .map(|uuid| uuid.trim())
            .filter(|uuid| !uuid.is_empty())
            .map(|uuid| format!("uuid:{uuid}"))
    }
}

#[derive(Debug, Deserialize)]
struct LsblkOutput {
    #[serde(default)]
    blockdevices: Vec<LsblkNode>,
}

#[derive(Debug, Deserialize)]
struct LsblkNode {
    name: Option<String>,
    path: Option<String>,
    size: Option<u64>,
    fstype: Option<String>,
    label: Option<String>,
    uuid: Option<String>,
    tran: Option<String>,
    rm: Option<bool>,
    #[serde(default)]
    mountpoints: Vec<Option<String>>,
    pkname: Option<String>,
    #[serde(default)]
    children: Vec<LsblkNode>,
}

struct VolumeInfo {
    device: String,
    name: String,
    parent_device: Option<String>,
    size_bytes: u64,
    fs_type: Option<String>,
    label: Option<String>,
    uuid: Option<String>,
    mount_points: Vec<String>,
    is_usb: bool,
    is_removable: bool,
}

impl VolumeInfo {
    fn to_removable(&self) -> RemovableVolume {
        RemovableVolume {
            device: self.device.clone(),
            name: self.name.clone(),
            parent_device: self.parent_device.clone(),
            size_bytes: self.size_bytes,
            fs_type: self.fs_type.clone(),
            label: self.label.clone(),
            uuid: self.uuid.clone(),
            mount_points: self.mount_points.clone(),
            is_usb: self.is_usb,
            is_removable: self.is_removable,
        }
    }

    fn to_mounted(&self, mount_point: String, read_only: bool) -> MountedVolume {
        MountedVolume {
            device: self.device.clone(),
            parent_device: self.parent_device.clone(),
            mount_point,
            read_only,
            fs_type: self.fs_type.clone(),
            label: self.label.clone(),
            uuid: self.uuid.clone(),
        }
    }
}

/// Valida que el dispositivo sea una ruta de bloque simple en `/dev/`.
pub fn validate_device(device: &str) -> Result<()> {
    if !device.starts_with("/dev/") || device.len() <= "/dev/".len() {
        return Err(DeviceError::InvalidDevice(device.to_string()));
    }
    let rest = &device["/dev/".len()..];
    if rest.contains('/')
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(DeviceError::InvalidDevice(device.to_string()));
    }
    Ok(())
}

fn clean_mountpoints(raw: &[Option<String>]) -> Vec<String> {
    raw.iter()
        .flatten()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty() && !value.starts_with('['))
        .map(str::to_string)
        .collect()
}

fn walk_nodes(
    nodes: &[LsblkNode],
    inherited_usb: bool,
    inherited_rm: bool,
    parent_device: Option<&str>,
    out: &mut Vec<VolumeInfo>,
) {
    for node in nodes {
        let is_usb = inherited_usb || node.tran.as_deref() == Some("usb");
        let is_removable = node.rm.unwrap_or(false) || inherited_rm;
        let Some(device) = node.path.clone() else {
            continue;
        };
        let parent = parent_device
            .map(str::to_string)
            .or_else(|| node.pkname.as_ref().map(|name| format!("/dev/{name}")));
        let fs_type = node
            .fstype
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let size_bytes = node.size.unwrap_or(0);
        if size_bytes > 0 && fs_type.is_some() {
            out.push(VolumeInfo {
                device: device.clone(),
                name: node
                    .name
                    .clone()
                    .unwrap_or_else(|| device.trim_start_matches("/dev/").to_string()),
                parent_device: parent.clone(),
                size_bytes,
                fs_type,
                label: node
                    .label
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
                uuid: node
                    .uuid
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
                mount_points: clean_mountpoints(&node.mountpoints),
                is_usb,
                is_removable,
            });
        }
        if !node.children.is_empty() {
            walk_nodes(&node.children, is_usb, is_removable, Some(&device), out);
        }
    }
}

fn parse_volumes(json: &str) -> Result<Vec<VolumeInfo>> {
    let parsed: LsblkOutput = serde_json::from_str(json).map_err(|err| DeviceError::Parse {
        program: "lsblk",
        message: err.to_string(),
    })?;
    let mut out = Vec::new();
    walk_nodes(&parsed.blockdevices, false, false, None, &mut out);
    Ok(out)
}

/// Extrae solo volúmenes USB removibles con filesystem, tamaño > 0 y punto de
/// montaje si existe. Ignora discos internos, swap y LUN de 0 bytes.
pub fn parse_removable_volumes(json: &str) -> Result<Vec<RemovableVolume>> {
    let mut volumes: Vec<RemovableVolume> = parse_volumes(json)?
        .into_iter()
        .filter(|volume| volume.is_usb && volume.is_removable)
        .map(|volume| volume.to_removable())
        .collect();
    volumes.sort_by(|a, b| a.device.cmp(&b.device));
    Ok(volumes)
}

fn run_lsblk(device: Option<&str>) -> Result<String> {
    let mut command = Command::new("lsblk");
    command.args(["-J", "-b", "-o", LSBLK_COLUMNS]);
    if let Some(device) = device {
        validate_device(device)?;
        command.arg(device);
    }
    let output = command.output().map_err(|err| DeviceError::Command {
        program: "lsblk",
        message: err.to_string(),
    })?;
    if !output.status.success() {
        return Err(DeviceError::Command {
            program: "lsblk",
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    String::from_utf8(output.stdout).map_err(|err| DeviceError::Parse {
        program: "lsblk",
        message: err.to_string(),
    })
}

fn find_volume_info(device: &str) -> Result<Option<VolumeInfo>> {
    validate_device(device)?;
    let json = run_lsblk(Some(device))?;
    let mut volumes = parse_volumes(&json)?;
    Ok(volumes
        .iter()
        .position(|volume| volume.device == device)
        .map(|index| volumes.swap_remove(index)))
}

/// Lista volúmenes USB removibles detectados por el sistema (sin montarlos).
pub fn list_removable_volumes() -> Result<Vec<RemovableVolume>> {
    let json = run_lsblk(None)?;
    parse_removable_volumes(&json)
}

fn run_udisksctl(args: &[&str]) -> Result<String> {
    let output = Command::new("udisksctl")
        .args(args)
        .output()
        .map_err(|err| DeviceError::Command {
            program: "udisksctl",
            message: err.to_string(),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let message = if stderr.is_empty() { stdout } else { stderr };
        return Err(DeviceError::Command {
            program: "udisksctl",
            message,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn parse_mounted_path(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| {
            line.split_once(" at ")
                .map(|(_, path)| path.trim().to_string())
        })
        .filter(|path| !path.is_empty())
}

/// Espera brevemente a que UDisks reporte el punto de montaje en lsblk.
fn wait_for_mount_point(device: &str, command_stdout: &str) -> Result<String> {
    for attempt in 0..20 {
        if let Some(volume) = find_volume_info(device)?
            && let Some(mount_point) = volume.mount_points.first()
        {
            return Ok(mount_point.clone());
        }
        if attempt == 0
            && let Some(from_output) = parse_mounted_path(command_stdout)
        {
            return Ok(from_output);
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(DeviceError::NotMounted(device.to_string()))
}

fn unescape_mountinfo(raw: &str) -> String {
    let mut result = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..index + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let digits = std::str::from_utf8(&bytes[index + 1..index + 4]).unwrap_or("000");
            if let Ok(value) = u8::from_str_radix(digits, 8) {
                result.push(value as char);
                index += 4;
                continue;
            }
        }
        result.push(bytes[index] as char);
        index += 1;
    }
    result
}

struct MountEntry {
    mount_point: String,
    read_only: bool,
    source: String,
}

fn parse_mountinfo(content: &str) -> Vec<MountEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        let Some(separator) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        if separator + 3 >= fields.len() {
            continue;
        }
        let mount_point = unescape_mountinfo(fields[4]);
        let mount_options = fields[5];
        let source = unescape_mountinfo(fields[separator + 2]);
        let super_options = fields[separator + 3];
        let read_only = mount_options.split(',').any(|opt| opt == "ro")
            || super_options.split(',').any(|opt| opt == "ro");
        entries.push(MountEntry {
            mount_point,
            read_only,
            source,
        });
    }
    entries
}

fn read_mount_entries() -> Vec<MountEntry> {
    fs::read_to_string("/proc/self/mountinfo")
        .map(|content| parse_mountinfo(&content))
        .unwrap_or_default()
}

/// `Some(true)` si el punto de montaje está montado read-only, `Some(false)`
/// si está rw, `None` si no aparece en `/proc/self/mountinfo`.
pub fn mount_is_readonly(mount_point: &Path) -> Option<bool> {
    let entries = read_mount_entries();
    let target = mount_point.to_string_lossy();
    let mut found = None;
    for entry in &entries {
        if entry.mount_point == target {
            found = Some(entry.read_only);
        }
    }
    found
}

fn entry_contains_path(entry_mount: &str, target: &str) -> bool {
    if entry_mount == "/" {
        return target.starts_with('/');
    }
    target == entry_mount
        || target
            .strip_prefix(entry_mount)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// `Some(true/false)` según el montaje que contiene a `path` (el de prefijo más
/// largo en `/proc/self/mountinfo`). `None` si no se pudo determinar.
pub fn path_is_readonly(path: &Path) -> Option<bool> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let target = canonical.to_string_lossy();
    let entries = read_mount_entries();
    let mut best: Option<(usize, bool)> = None;
    for entry in &entries {
        if !entry_contains_path(&entry.mount_point, &target) {
            continue;
        }
        let length = if entry.mount_point == "/" {
            1
        } else {
            entry.mount_point.len()
        };
        if best.is_none_or(|(best_len, _)| length >= best_len) {
            best = Some((length, entry.read_only));
        }
    }
    best.map(|(_, read_only)| read_only)
}

fn find_mount_entry_for_device(device: &str, mount_point: &str) -> Option<bool> {
    let entries = read_mount_entries();
    let mut found = None;
    for entry in entries {
        if entry.mount_point == mount_point && entry.source == device {
            found = Some(entry.read_only);
        }
    }
    // Fallback: el mount point puede estar montado vía symlink u otra fuente;
    // alcanza con que el punto figure en mountinfo.
    found.or_else(|| mount_is_readonly(Path::new(mount_point)))
}

/// Monta read-only si el volumen no está montado. Si ya está montado, reutiliza
/// el montaje actual sin desmontarlo (aunque esté rw; escanear/copiar solo lee).
pub fn mount_readonly(device: &str) -> Result<MountedVolume> {
    validate_device(device)?;
    let volume =
        find_volume_info(device)?.ok_or_else(|| DeviceError::NotFound(device.to_string()))?;
    let mount_point = if let Some(existing) = volume.mount_points.first() {
        existing.clone()
    } else {
        let stdout = run_udisksctl(&["mount", "-b", device, "--options", "ro"])?;
        let mount_point = wait_for_mount_point(device, &stdout)?;
        // Releer metadata del volumen tras montar.
        let refreshed =
            find_volume_info(device)?.ok_or_else(|| DeviceError::NotFound(device.to_string()))?;
        return Ok(refreshed.to_mounted(
            mount_point.clone(),
            find_mount_entry_for_device(device, &mount_point).unwrap_or(true),
        ));
    };
    let read_only = find_mount_entry_for_device(device, &mount_point).unwrap_or(false);
    Ok(volume.to_mounted(mount_point, read_only))
}

/// Deja el volumen montado en modo escritura. Solo debe invocarse para la
/// limpieza explícita de objetos ya taggeados. Si estaba montado read-only,
/// desmonta y vuelve a montar rw (puede requerir autorización de polkit).
pub fn ensure_writable(device: &str) -> Result<MountedVolume> {
    validate_device(device)?;
    let volume =
        find_volume_info(device)?.ok_or_else(|| DeviceError::NotFound(device.to_string()))?;
    if let Some(existing) = volume.mount_points.first()
        && find_mount_entry_for_device(device, existing) == Some(false)
    {
        return Ok(volume.to_mounted(existing.clone(), false));
    }
    if !volume.mount_points.is_empty() {
        run_udisksctl(&["unmount", "-b", device])?;
    }
    let stdout = run_udisksctl(&["mount", "-b", device, "--options", "rw"])?;
    let mount_point = wait_for_mount_point(device, &stdout)?;
    let refreshed =
        find_volume_info(device)?.ok_or_else(|| DeviceError::NotFound(device.to_string()))?;
    match find_mount_entry_for_device(device, &mount_point) {
        Some(false) => Ok(refreshed.to_mounted(mount_point, false)),
        _ => Err(DeviceError::NotWritable(device.to_string())),
    }
}

/// Verifica que `device` siga siendo el volumen esperado (UUID) y esté montado.
pub fn verify_mounted(device: &str, expected_uuid: &str) -> Result<MountedVolume> {
    validate_device(device)?;
    let volume =
        find_volume_info(device)?.ok_or_else(|| DeviceError::NotFound(device.to_string()))?;
    let found_uuid = volume.uuid.clone();
    if found_uuid.as_deref() != Some(expected_uuid) {
        return Err(DeviceError::IdentityMismatch {
            device: device.to_string(),
            expected: expected_uuid.to_string(),
            found: found_uuid,
        });
    }
    let mount_point = volume
        .mount_points
        .first()
        .cloned()
        .ok_or_else(|| DeviceError::NotMounted(device.to_string()))?;
    let read_only = find_mount_entry_for_device(device, &mount_point).unwrap_or(true);
    Ok(volume.to_mounted(mount_point, read_only))
}

/// Desmonta el volumen si está montado.
pub fn unmount(device: &str) -> Result<()> {
    validate_device(device)?;
    let volume = find_volume_info(device)?;
    let is_mounted = volume
        .as_ref()
        .is_some_and(|volume| !volume.mount_points.is_empty());
    if is_mounted {
        run_udisksctl(&["unmount", "-b", device])?;
    }
    Ok(())
}

/// Desmonta el volumen y apaga (power-off) el dispositivo USB padre.
pub fn eject(device: &str) -> Result<()> {
    validate_device(device)?;
    let volume = find_volume_info(device)?;
    if let Some(volume) = &volume
        && !volume.mount_points.is_empty()
    {
        run_udisksctl(&["unmount", "-b", device])?;
    }
    let power_target = volume
        .and_then(|volume| volume.parent_device)
        .unwrap_or_else(|| device.to_string());
    validate_device(&power_target)?;
    run_udisksctl(&["power-off", "-b", &power_target])?;
    Ok(())
}

/// Devuelve una ruta montada a partir de un punto de montaje de `lsblk`.
pub fn mount_path(volume: &RemovableVolume) -> Option<PathBuf> {
    volume.first_mount_point().map(PathBuf::from)
}

/// Información del enlace USB obtenida de sysfs (`speed`, `version`, `product`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsbLinkInfo {
    /// Velocidad negociada en Mb/s (p. ej. 480.0 para USB 2.0).
    pub speed_mbps: Option<f64>,
    /// Versión USB del dispositivo (p. ej. "2.10").
    pub version: Option<String>,
    pub product: Option<String>,
}

fn read_sysfs_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Sube por los ancestros de `start` (directorio real de sysfs) buscando
/// `speed`, `version` y `product`. Devuelve `None` si no parece un dispositivo USB.
fn collect_usb_link(start: &Path) -> Option<UsbLinkInfo> {
    let mut speed_mbps: Option<f64> = None;
    let mut version: Option<String> = None;
    let mut product: Option<String> = None;
    for ancestor in start.ancestors() {
        if speed_mbps.is_none() {
            speed_mbps = read_sysfs_trimmed(&ancestor.join("speed"))
                .and_then(|raw| raw.parse::<f64>().ok())
                .filter(|value| *value > 0.0);
        }
        if version.is_none() {
            version = read_sysfs_trimmed(&ancestor.join("version"));
        }
        if product.is_none() {
            product = read_sysfs_trimmed(&ancestor.join("product"));
        }
        if speed_mbps.is_some() && version.is_some() && product.is_some() {
            break;
        }
    }
    if version.is_none() && product.is_none() {
        return None;
    }
    Some(UsbLinkInfo {
        speed_mbps,
        version,
        product,
    })
}

/// Lee la info del enlace USB para un dispositivo de bloque (`/dev/sdc1`).
/// Devuelve `None` para dispositivos no USB, inválidos o si sysfs no existe.
pub fn usb_link_info(device: &str) -> Option<UsbLinkInfo> {
    validate_device(device).ok()?;
    let name = Path::new(device).file_name()?.to_str()?;
    let link = PathBuf::from("/sys/class/block").join(name);
    let start = fs::canonicalize(link).ok()?;
    collect_usb_link(&start)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "blockdevices": [
        {"name":"sda","path":"/dev/sda","size":240057409536,"fstype":null,"label":null,"uuid":null,"tran":"sata","rm":false,"mountpoints":[],"pkname":null,
         "children":[
           {"name":"sda1","path":"/dev/sda1","size":240055746560,"fstype":"ext4","label":"BACKUP","uuid":"aaa","tran":null,"rm":false,"mountpoints":["/mnt/backup"],"pkname":"sda"}
         ]},
        {"name":"sdc","path":"/dev/sdc","size":128000000000,"fstype":null,"label":null,"uuid":null,"tran":"usb","rm":true,"mountpoints":[],"pkname":null,
         "children":[
           {"name":"sdc1","path":"/dev/sdc1","size":127999999999,"fstype":"exfat","label":"Pocket4","uuid":"A1B2-C3D4","tran":null,"rm":true,"mountpoints":[],"pkname":"sdc"}
         ]},
        {"name":"sdd","path":"/dev/sdd","size":0,"fstype":null,"label":null,"uuid":null,"tran":"usb","rm":true,"mountpoints":[],"pkname":null,"children":[]},
        {"name":"sde","path":"/dev/sde","size":64000000000,"fstype":"exfat","label":"SD","uuid":"ABCD-1234","tran":"usb","rm":true,"mountpoints":["/run/media/x/SD"],"pkname":null,"children":[]}
      ]
    }"#;

    #[test]
    fn parsea_solo_usb_removibles_con_fs_y_tamano() {
        let volumes = parse_removable_volumes(SAMPLE).unwrap();
        assert_eq!(volumes.len(), 2);
        assert_eq!(volumes[0].device, "/dev/sdc1");
        assert_eq!(volumes[0].label.as_deref(), Some("Pocket4"));
        assert_eq!(volumes[0].uuid.as_deref(), Some("A1B2-C3D4"));
        assert_eq!(volumes[0].parent_device.as_deref(), Some("/dev/sdc"));
        assert_eq!(volumes[0].identity().as_deref(), Some("uuid:A1B2-C3D4"));
        assert!(volumes[0].is_usb && volumes[0].is_removable);
        assert!(volumes[0].mount_points.is_empty());
        assert_eq!(volumes[1].device, "/dev/sde");
        assert_eq!(volumes[1].first_mount_point(), Some("/run/media/x/SD"));
        // SATA interno, LUN 0B y swap quedan fuera.
        assert!(!volumes.iter().any(|v| v.device == "/dev/sda1"));
        assert!(!volumes.iter().any(|v| v.device == "/dev/sdd"));
    }

    #[test]
    fn valida_dispositivos_y_rechaza_inyeccion() {
        assert!(validate_device("/dev/sdc1").is_ok());
        assert!(validate_device("/dev/disk/by-uuid/A1B2-C3D4").is_err());
        assert!(validate_device("/dev/sdc1; rm -rf /").is_err());
        assert!(validate_device("sdc1").is_err());
        assert!(validate_device("/dev/").is_err());
        assert!(validate_device("/dev/../etc/passwd").is_err());
    }

    #[test]
    fn parsea_mountinfo_ro_rw_y_escapes() {
        let content = "\
36 35 0:32 / /run/media/x/Pocket4\\040card rw,nosuid,nodev shared:1 - exfat /dev/sdc1 rw,noatime
37 35 0:33 / /mnt/ro ro,relatime - ext4 /dev/sdb1 ro
";
        let entries = parse_mountinfo(content);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].mount_point, "/run/media/x/Pocket4 card");
        assert!(!entries[0].read_only);
        assert_eq!(entries[0].source, "/dev/sdc1");
        assert!(entries[1].read_only);
        assert_eq!(entries[1].source, "/dev/sdb1");
    }

    #[test]
    fn parsea_mensaje_de_udisksctl() {
        assert_eq!(
            parse_mounted_path("Mounted /dev/sdc1 at /run/media/x/Pocket4\n").as_deref(),
            Some("/run/media/x/Pocket4")
        );
        assert_eq!(parse_mounted_path("sin montaje"), None);
    }

    #[test]
    fn collect_usb_link_encuentra_speed_version_product_en_ancestros() {
        let dir = tempfile::tempdir().unwrap();
        let usb_dev = dir.path().join("pci/usb2/2-3");
        let block = usb_dev.join("host/block/sdc/sdc1");
        fs::create_dir_all(&block).unwrap();
        fs::write(usb_dev.join("speed"), "480\n").unwrap();
        fs::write(usb_dev.join("version"), "2.10\n").unwrap();
        fs::write(usb_dev.join("product"), "OsmoPocket4-TESTSERIAL\n").unwrap();
        let info = collect_usb_link(&block).unwrap();
        assert_eq!(info.speed_mbps, Some(480.0));
        assert_eq!(info.version.as_deref(), Some("2.10"));
        assert_eq!(info.product.as_deref(), Some("OsmoPocket4-TESTSERIAL"));
    }

    #[test]
    fn collect_usb_link_ignora_directorios_sin_marca_usb() {
        let dir = tempfile::tempdir().unwrap();
        let block = dir.path().join("sda/sda1");
        fs::create_dir_all(&block).unwrap();
        assert!(collect_usb_link(&block).is_none());
        // Un `speed` suelto sin version/product no alcanza para considerarlo USB.
        fs::write(dir.path().join("sda/speed"), "600\n").unwrap();
        assert!(collect_usb_link(&block).is_none());
    }

    #[test]
    fn usb_link_info_rechaza_dispositivo_invalido() {
        assert!(usb_link_info("sdc1").is_none());
        assert!(usb_link_info("/dev/../etc/passwd").is_none());
        assert!(usb_link_info("/dev/no-existe-xyz").is_none());
    }

    #[test]
    fn mount_is_readonly_lee_mountinfo_real() {
        // `/` está montado; no debe devolver None.
        assert!(fs::metadata("/").is_ok());
        assert!(mount_is_readonly(Path::new("/")).is_some());
        assert_eq!(
            mount_is_readonly(Path::new("/ruta/que/no/existe/montada")),
            None
        );
    }
}
