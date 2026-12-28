//! `dji`: CLI headless para probes y validación del motor sin abrir la UI.
//! No expone comandos para asignar o quitar tags.

use std::collections::{HashMap, HashSet};
use std::env;
use std::error::Error as StdError;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use dji_core::{Catalog, Error as CoreError, RunOptions, ScanResult};
use serde_json::{Value, json};

const USAGE: &str = "\
dji — validación headless de dji-data-manager (MVP1 local-only)

Uso:
  dji volumes
  dji scan    --source PATH [--identity ID] [--label LABEL] [--fs-type TYPE] [--db PATH]
  dji copy    --source PATH --library DIR (--all | --objects ID,ID,...)
              [--identity ID] [--label LABEL] [--db PATH]
  dji cleanup --source PATH [--apply] [--identity ID] [--label LABEL] [--db PATH]
  dji state   [--library DIR] [--db PATH]
  dji report  [--job ID] [--db PATH]
  dji help

Notas:
  - copy nunca borra de la cámara; solo copia, verifica y taggea en SQLite.
  - cleanup sin --apply es simulación (dry-run) y no borra nada.
  - cleanup --apply solo borra objetos de cámara con tag secure-delete que
    revaliden volumen, ruta, tamaño/mtime y copia local verificada (BLAKE3).
  - No existe comando para agregar, quitar o forzar tags.
";

#[derive(Debug)]
struct CliError(String);

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for CliError {}

type CliResult<T> = Result<T, Box<dyn StdError>>;

struct Parsed {
    values: HashMap<String, String>,
    switches: HashSet<String>,
}

impl Parsed {
    fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    fn required(&self, name: &str) -> CliResult<String> {
        self.value(name)
            .map(str::to_string)
            .ok_or_else(|| CliError(format!("falta --{name}")).into())
    }

    fn flag(&self, name: &str) -> bool {
        self.switches.contains(name)
    }
}

fn parse_args(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> CliResult<Parsed> {
    let mut values = HashMap::new();
    let mut switches = HashSet::new();
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if !arg.starts_with("--") {
            return Err(CliError(format!("argumento inesperado: {arg}")).into());
        }
        let body = &arg[2..];
        let (name, inline) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (body, None),
        };
        if value_flags.contains(&name) {
            let value = match inline {
                Some(value) => value,
                None => {
                    index += 1;
                    args.get(index)
                        .cloned()
                        .ok_or_else(|| CliError(format!("--{name} requiere un valor")))?
                }
            };
            if value.is_empty() {
                return Err(CliError(format!("--{name} no puede estar vacío")).into());
            }
            if values.insert(name.to_string(), value).is_some() {
                return Err(CliError(format!("--{name} está repetido")).into());
            }
        } else if bool_flags.contains(&name) {
            if inline.is_some() {
                return Err(CliError(format!("--{name} no lleva valor")).into());
            }
            switches.insert(name.to_string());
        } else {
            return Err(CliError(format!("opción desconocida: --{name}")).into());
        }
        index += 1;
    }
    Ok(Parsed { values, switches })
}

fn print_json<T: serde::Serialize>(value: &T) -> CliResult<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn db_path(parsed: &Parsed) -> PathBuf {
    parsed
        .value("db")
        .map(PathBuf::from)
        .unwrap_or_else(|| dji_core::data_dir().join("catalog.sqlite3"))
}

fn scan_with_args(cat: &mut Catalog, parsed: &Parsed, source: &str) -> CliResult<ScanResult> {
    Ok(cat.scan_source(
        Path::new(source),
        parsed.value("identity"),
        parsed.value("label"),
        parsed.value("fs-type"),
    )?)
}

fn cmd_volumes(args: &[String]) -> CliResult<()> {
    parse_args(args, &[], &[])?;
    let volumes = dji_device::list_removable_volumes()?;
    print_json(&volumes)
}

fn cmd_scan(args: &[String]) -> CliResult<()> {
    let parsed = parse_args(args, &["source", "identity", "label", "fs-type", "db"], &[])?;
    let source = parsed.required("source")?;
    let mut cat = Catalog::open(&db_path(&parsed))?;
    let result = scan_with_args(&mut cat, &parsed, &source)?;
    print_json(&result)
}

fn parse_object_ids(raw: &str) -> CliResult<Vec<i64>> {
    let mut ids = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(CliError("--objects contiene un ID vacío".to_string()).into());
        }
        let id: i64 = part
            .parse()
            .map_err(|_| CliError(format!("ID inválido en --objects: {part}")))?;
        ids.push(id);
    }
    if ids.is_empty() {
        return Err(CliError("--objects requiere al menos un ID".to_string()).into());
    }
    Ok(ids)
}

fn cmd_copy(args: &[String]) -> CliResult<()> {
    let parsed = parse_args(
        args,
        &["source", "library", "objects", "identity", "label", "db"],
        &["all"],
    )?;
    let source = parsed.required("source")?;
    let all = parsed.flag("all");
    let objects = parsed.value("objects").map(parse_object_ids).transpose()?;
    match (all, objects.is_some()) {
        (true, true) => {
            return Err(CliError("usá --all o --objects, no ambos".to_string()).into());
        }
        (false, false) => {
            return Err(CliError("falta --all o --objects ID,ID,...".to_string()).into());
        }
        _ => {}
    }

    let mut cat = Catalog::open(&db_path(&parsed))?;
    let library = match parsed.value("library") {
        Some(value) => PathBuf::from(value),
        None => cat.library_root()?.ok_or_else(|| {
            CliError("falta --library y no hay biblioteca configurada".to_string())
        })?,
    };
    let scanned = scan_with_args(&mut cat, &parsed, &source)?;
    let eligible: Vec<i64> = scanned
        .captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .filter(|file| file.copyable && file.state == "present" && file.blocked.is_none())
        .map(|file| file.object_id)
        .collect();

    let selected: Vec<i64> = match objects {
        Some(ids) => {
            for id in &ids {
                if !eligible.contains(id) {
                    return Err(CliError(format!(
                        "el objeto {id} no es un original copiable del escaneo actual"
                    ))
                    .into());
                }
            }
            ids
        }
        None => eligible,
    };
    if selected.is_empty() {
        return Err(CliError("no hay originales copiables en la fuente".to_string()).into());
    }

    let options = RunOptions::manual().with_log_dir(Some(dji_core::logs_dir()));
    let outcome =
        cat.copy_objects_with_options(&selected, &library, &AtomicBool::new(false), &options)?;
    print_json(&outcome)
}

fn cmd_cleanup(args: &[String]) -> CliResult<()> {
    let parsed = parse_args(args, &["source", "identity", "label", "db"], &["apply"])?;
    let source = parsed.required("source")?;
    let apply = parsed.flag("apply");
    let mut cat = Catalog::open(&db_path(&parsed))?;
    let scanned = scan_with_args(&mut cat, &parsed, &source)?;
    let candidates: Vec<Value> = scanned
        .captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .filter(|file| {
            file.state == "present"
                && file
                    .tag
                    .as_ref()
                    .is_some_and(|tag| tag.tag == "secure-delete")
        })
        .map(|file| {
            json!({
                "objectId": file.object_id,
                "relPath": file.rel_path,
                "kind": file.kind,
                "sizeBytes": file.size_bytes,
            })
        })
        .collect();
    let total_bytes: i64 = scanned
        .captures
        .iter()
        .flat_map(|capture| capture.files.iter())
        .filter(|file| {
            file.state == "present"
                && file
                    .tag
                    .as_ref()
                    .is_some_and(|tag| tag.tag == "secure-delete")
        })
        .map(|file| file.size_bytes)
        .sum();

    let outcome = if apply {
        let options = RunOptions::manual().with_log_dir(Some(dji_core::logs_dir()));
        Some(cat.cleanup_volume_with_options(
            scanned.volume.id,
            &AtomicBool::new(false),
            &options,
        )?)
    } else {
        None
    };
    print_json(&json!({
        "applied": apply,
        "volume": scanned.volume,
        "candidates": candidates,
        "totalBytes": total_bytes,
        "outcome": outcome,
    }))
}

fn cmd_state(args: &[String]) -> CliResult<()> {
    let parsed = parse_args(args, &["library", "db"], &[])?;
    let db = db_path(&parsed);
    let cat = Catalog::open(&db)?;
    let library_root = match parsed.value("library") {
        Some(value) => PathBuf::from(value),
        None => cat
            .library_root()?
            .unwrap_or_else(dji_core::default_library_root),
    };
    let stats = cat.stats()?;
    let library = cat.library_items(&library_root)?;
    let jobs = cat.jobs_light(20)?;
    let events = cat.events(50)?;
    print_json(&json!({
        "dbPath": db,
        "libraryRoot": library_root,
        "stats": stats,
        "library": library,
        "jobs": jobs,
        "events": events,
    }))
}

fn cmd_report(args: &[String]) -> CliResult<()> {
    let parsed = parse_args(args, &["job", "db"], &[])?;
    let job_id = parsed
        .value("job")
        .map(|raw| {
            raw.parse::<i64>()
                .map_err(|_| CliError(format!("ID de job inválido: {raw}")))
        })
        .transpose()?;
    let cat = Catalog::open(&db_path(&parsed))?;
    let report = cat.report(job_id)?;
    print_json(&report)
}

fn run(args: &[String]) -> CliResult<()> {
    match args.first().map(String::as_str) {
        Some("volumes") => cmd_volumes(&args[1..]),
        Some("scan") => cmd_scan(&args[1..]),
        Some("copy") => cmd_copy(&args[1..]),
        Some("cleanup") => cmd_cleanup(&args[1..]),
        Some("state") => cmd_state(&args[1..]),
        Some("report") => cmd_report(&args[1..]),
        Some("help") | Some("-h") | Some("--help") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(CliError(format!("comando desconocido: {other}")).into()),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            if matches!(
                err.downcast_ref::<CoreError>(),
                Some(CoreError::InvalidInput(_))
            ) {
                eprintln!("pista: revisá `dji help` y los argumentos.");
            }
            ExitCode::FAILURE
        }
    }
}
