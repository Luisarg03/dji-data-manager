//! Núcleo de `dji-data-manager` (MVP1 local-only).
//!
//! Contiene el catálogo SQLite, el escaneo de `DCIM`, la copia verificada con
//! BLAKE3, la política de tags `secure-delete` y la limpieza de cámara.
//! No depende de Tauri, UI ni red. Es el único lugar que asigna
//! `secure-delete`, siempre con `assigned_by = 'system'`.

mod catalog;
mod cleanup;
mod copy;
mod fsutil;
mod model;
mod paths;
mod scan;
mod telemetry;

pub use catalog::Catalog;
pub use fsutil::now_iso;
pub use model::*;
pub use paths::{data_dir, default_library_root, logs_dir, pictures_dir};
pub use telemetry::{
    CleanupItemMetrics, CopyItemMetrics, JsonlLog, RunOptions, UsbLink, append_log_event,
    prune_logs,
};

/// Error del núcleo.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("error de SQLite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("error de E/S: {0}")]
    Io(#[from] std::io::Error),
    #[error("error de JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("entrada inválida: {0}")]
    InvalidInput(String),
    #[error("no se encontró DCIM en: {0}")]
    NoDcim(String),
    #[error("volumen {0} no encontrado en el catálogo")]
    VolumeNotFound(i64),
    #[error("objeto {0} no encontrado en el catálogo")]
    ObjectNotFound(i64),
    #[error("espacio insuficiente: se necesitan {needed} bytes y hay {available} disponibles")]
    InsufficientSpace { needed: u64, available: u64 },
}

pub type Result<T> = std::result::Result<T, Error>;
