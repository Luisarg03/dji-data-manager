# Modelo de datos (MVP1 implementado, con extensión MVP2)

SQLite único, WAL, `foreign_keys=ON`, `synchronous=FULL`, un writer serializado
y migraciones por `PRAGMA user_version` (versión actual: 2; v1→v2 es aditiva y
conserva datos). Esquema y migraciones en `crates/core/src/catalog.rs`.

## Tablas

### `volumes`

Volúmenes conocidos.

- `id`, `kind` (`camera` | `local`), `identity`, `label`, `fs_type`,
  `last_mount_path`, `first_seen_at`, `last_seen_at`.
- `UNIQUE(kind, identity)`.
- Identidades usadas:
  - cámara vía UDisks: `uuid:<UUID>` (por ejemplo `uuid:A1B2-C3D4`).
  - cámara por carpeta (fallback): `path:<raíz canónica>`.
  - biblioteca local: `library:<raíz canónica>`.
- Antes de limpiar se revalida la identidad. En `dji-device`/Tauri, un volumen
  `uuid:` se revalida contra `lsblk` (`UUID` actual) antes de remontar o borrar.

### `media`

Identidad de contenido de originales (JPG, DNG, MP4). No incluye LRF.

- `id`, `blake3`, `size_bytes`, `kind` (`jpeg` | `dng` | `mp4`),
  `original_name`, `captured_at`, `created_at`.
- `UNIQUE(blake3, size_bytes)`. Dos originales con bytes idénticos comparten
  `media`; sus copias físicas siguen siendo objetos distintos.
- Se inserta recién al verificar una copia local (no durante el escaneo).

### `captures` y `capture_media`

Agrupación para UI y reglas de pareja.

- `captures`: `id`, `kind` (`photo` | `video` | `panorama`), `captured_at`,
  `group_key` (`UNIQUE`), `created_at`.
- `capture_media`: `capture_id`, `media_id`, PK compuesta.
- `group_key`: `dji:<subdir>/<stem>` o `pano:PANORAMA/<id>`. JPG + DNG con
  mismo basename comparten capture `photo`; MP4 + LRF comparten capture
  `video` (el LRF no es `media`); panoramas se agrupan por carpeta para no
  mezclar `PANO_0001.JPG` repetidos.
- El escaneo agrupa en memoria para la UI; `captures`/`capture_media` se
  pueblan al registrar la primera copia verificada de cada `media`.

### `objects`

Cada copia física de un archivo (cámara o local). El tag va acá.

- `id`, `media_id` (nullable en objetos de cámara hasta copiar; siempre NULL
  para LRF), `kind` (`jpeg` | `dng` | `mp4` | `lrf`), `location` (`camera` |
  `local`), `volume_id`, `rel_path` (relativo a la raíz de `DCIM`/volumen de
  cámara o a la raíz de biblioteca), `size_bytes`, `mtime_ns`,
  `blake3` (conocido tras verificar/copiar), `state` (`present` | `missing` |
  `deleted`), `verified_at`, `parent_object_id` (LRF → objeto MP4 de cámara),
  `created_at`, `updated_at`, `deleted_at`.
- `UNIQUE(location, volume_id, rel_path)`.
- `CHECK`: una copia local siempre tiene `media_id`, `verified_at` no nulo y no
  es LRF; un LRF nunca tiene `media_id`.
- La firma de un objeto de cámara (`size_bytes`, `mtime_ns`) se actualiza al
  reescanear solo si sigue `present` y sin tag. Una vez taggeado o `deleted`
  no se actualiza nunca: un archivo distinto en la misma ruta no se copia ni
  se borra.
- `deleted_at` solo se setea tras confirmar que el archivo ya no existe.

### `object_tags`

- `object_id`, `tag` (`CHECK tag = 'secure-delete'`), `assigned_by`
  (`CHECK assigned_by = 'system'`), `reason`, `assigned_at`.
- PK `(object_id, tag)`. Sin API pública para insertar/borrar filas de tag:
  solo la lógica interna de `dji-core` la escribe.
- Triggers: `UPDATE`/`DELETE` abortan (append-only) e `INSERT` aborta si el
  objeto no es de cámara (MVP1; en MVP2 se migra para permitir copias locales
  verificadas en nube).
- El tag pertenece al objeto, nunca a `media` ni a `captures`. Sobrevive a la
  eliminación del objeto como registro de auditoría.

### `jobs` y `job_items`

- `jobs`: `id`, `type` (`copy` | `cleanup` | `backup`), `state` (`queued` |
  `running` | `paused` | `done` | `failed` | `cancelled`), `payload` JSON,
  `result` JSON, `error`, `attempts`, `created_at`, `started_at`,
  `finished_at`, `metrics` JSON (nullable).
- `job_items`: `id`, `job_id`, `object_id`, `state` (`queued` | `running` |
  `done` | `failed` | `blocked` | `cancelled`), `bytes_done`, `total_bytes`,
  `error`, `started_at`, `finished_at`, `metrics` JSON (nullable).
- Los jobs sobreviven reinicios. `copy` y `cleanup` son idempotentes y
  reintentables. En limpieza, `total_bytes` guarda el tamaño del objeto.
- Progreso en copia: `bytes_done` es solo para UI y se agrupa (máximo una
  escritura SQLite cada 64 MiB o 250 ms; el buffer de copia/hash de 16 MiB se
  reutiliza por job). El estado `done` del ítem, su `bytes_done` final y el tag
  se registran en la misma transacción de verificación; en limpieza, el `done`
  del ítem borrado se registra en la misma transacción que el estado `deleted`
  y el evento de auditoría. Las métricas finales por ítem (que incluyen el
  commit real) se actualizan en un único commit extra al cerrar el job, para
  que coincidan con el log JSONL sin agregar un commit por ítem.
- `jobs.metrics` (telemetría agregada): `elapsedMs`, `bytesTotal`,
  `bytesVerified`, `avgBps`, `phasesMs` (`copy`/`fsync`/`verify`/`publish`/`db`
  o `validate`/`backingVerify`/`unlink`/`db`), `itemCounts`, `slowestItems`
  (top 5), `samples` (~1 s o 64 MiB, máx. 300, en memoria hasta el final),
  `usb` (`speedMbps`, `version`, `product`), `trigger` (`manual` | `auto`),
  `cancelRequestedAt` y `cancelAckMs`.
- `job_items.metrics` de copia: `wallMs`, `copyMs`, `fsyncMs`, `verifyMs`,
  `publishMs`, `dbMs`, `bytes`, `bps`. De limpieza: `wallMs`, `validateMs`,
  `backingVerifyMs`, `unlinkMs`, `dbMs`, `bytes`, `bps`. Un ítem cancelado
  antes de arrancar no tiene métricas; uno cancelado a mitad conserva las
  parciales.

### `events`

Log append-only: `id`, `at`, `kind`, `object_id`, `media_id`, `bytes`,
`detail` JSON. Registra verificaciones, tags, borrados, fallos de revalidación,
espacio liberado y expulsiones. Sin secretos.

- `bytes` en eventos `cleanup_deleted` es el espacio liberado; `stats.freed_bytes`
  es la suma de esos eventos.
- Eventos usados: `copy_verified`, `copy_failed`, `copy_job_finished`,
  `tag_assigned`, `cleanup_deleted`, `cleanup_blocked`, `cleanup_failed`,
  `cleanup_already_absent`, `cleanup_job_finished`, `cancel_requested`,
  `cancel_acknowledged`, `scan_finished`.
- `scan_finished` registra capturas/archivos/ignorados y duración; no es un
  job. `cancel_acknowledged.latencyMs` mide desde que la operación detecta la
  cancelación hasta que cierra el job (el bloque atómico en curso se termina).
- Log JSONL diario best-effort fuera de SQLite:
  `$XDG_STATE_HOME/dji-data-manager/logs/YYYY-MM-DD.jsonl` (o
  `~/.local/state/dji-data-manager/logs`), retención 14 días. Registra
  `job_started`, `item_finished`, `job_finished`, `cancel_requested`, `mount`,
  `scan_finished` y errores; nunca por chunk. Un fallo de escritura del log no
  interrumpe copia ni limpieza. Sin secretos.

### `backups` (MVP2)

Tabla creada vacía en MVP1.

- `id`, `media_id`, `provider` (`google_photos`), `remote_id` (mediaItem.id),
  `album_id`, `description_marker` (columna existente; no escribir metadatos
  programáticos en `description` según la guía de Google), `status` (`pending` |
  `uploading` | `created` | `verified` | `failed`), `verified_at`, `error`,
  `created_at`, `updated_at`.
- `UNIQUE(provider, remote_id)`. Una copia local solo se taggea si existe un
  `backup` verificado para su `media` y el hash local no cambió. MVP2 debe
  reconciliar por `mediaItem.id` + listados app-created (filename, fecha, mime,
  álbum) y validar DNG/HEVC antes de habilitar el borrado local.

### `settings`

`key` PK, `value` JSON/texto. Preferencias (por ejemplo `library_root`, que por
defecto apunta a `<PICTURES>/dji-data-manager`, dentro del directorio de
imágenes del usuario), nunca tokens OAuth. Si `library_root` ya existe se
respeta; `suggested_library_root` de la UI se recalcula desde XDG.

## Estados y tag `secure-delete`

- **Objeto de cámara original:** `present` sin tag al escanear. Cuando su copia
  local queda verificada (temporal + `fsync` + relectura BLAKE3 + publicación
  atómica), en la misma transacción se agrega `secure-delete` con motivo
  `verified_local_copy`. Si la cámara no se limpia (montada read-only, error,
  cancelación o desconexión), queda pendiente (derivado: tag + estado
  `present`). El worker lo borra tras revalidar y pasa a `deleted`.
- **LRF de cámara:** recibe el tag en la transacción del MP4 compañero, con
  motivo `companion_mp4_verified`. La revalidación exige que el MP4 compañero
  tenga copia local verificada. Un LRF sin MP4 no se taggea ni se borra.
- **Objeto local (MVP1):** `present` + `verified_at`; nunca se taggea ni se
  borra. **MVP2:** recibe `secure-delete` con motivo `verified_cloud_backup`
  cuando el respaldo está verificado y el hash local no cambió; el worker lo
  borra tras revalidar respaldo, hash y ruta dentro de la biblioteca.
- **Nube:** no tiene fila en `objects` ni tags; el objeto remoto es `backups`.
- **Borrado:** `secure-delete` es condición necesaria, no suficiente. Antes de
  cada `unlink` se revalidan ruta reconocida dentro de `DCIM/` sin symlinks ni
  traversal, volumen/identidad, estado `present`, tag, tamaño/mtime sin cambios
  y copia local con tamaño y BLAKE3 releídos. Si falla cualquier revalidación,
  el objeto y su tag quedan igual, se registra un evento y se reintenta cuando
  corresponda.
