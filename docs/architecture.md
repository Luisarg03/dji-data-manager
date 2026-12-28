# Arquitectura

## Mapa visual

- [Arquitectura del sistema](diagrams/architecture.html)
- [Copia, verificación y tag](diagrams/copy-verification.html)
- [Ciclo de borrado seguro](diagrams/delete-gate.html)
- [Biblioteca local y Google Photos](diagrams/library-google.html)

## Componentes

| Componente | Responsabilidad |
|---|---|
| `crates/core` (`dji-core`) | Dominio, catálogo SQLite, jobs persistentes, política de tags, copia verificada, verificación y limpieza. Único lugar que asigna `secure-delete`. |
| `crates/device` (`dji-device`) | Detección de volúmenes USB removibles con `lsblk -J`, montaje/desmontaje/expulsión con `udisksctl`, lectura de `/proc/self/mountinfo` e identidad de volumen. |
| `crates/media` (`dji-media`) | Clasificación de archivos de cámara, fecha de captura, parejas (JPG+DNG, MP4+LRF, panoramas). Thumbnails con ffmpeg: pendiente, no bloquea MVP1. |
| `crates/cli` (`dji-cli`) | Composición headless `dji` para probes y validación del motor sin UI. No expone tags manuales. |
| `apps/desktop/src-tauri` | Glue Tauri: comandos tipados, validación de entrada, estado de fuente activa, máquina de estados de operación/cancelación con token, `get_progress` liviano y trabajo pesado en `spawn_blocking`. |
| `apps/desktop/src` | Svelte 5 + TypeScript, UI "DJI Data Manager": dock sticky de transferencia, selección, progreso, errores, biblioteca, actividad/rendimiento y estado de solo lectura. No toca filesystem, SQLite ni tags. |

Dirección de dependencias: `src-tauri` y `dji-cli` componen `dji-core`,
`dji-device` y `dji-media`. `dji-core` no depende de Tauri, UI ni red. Ni
`dji-device` ni `dji-media` deciden borrados.

## Stack

- **Rust** para todo el trabajo pesado. Tauri usa `spawn_blocking` para I/O de
  archivos y catálogo; un buffer de copia/hash de 16 MiB reutilizado por job.
  Las actualizaciones de progreso en SQLite se agrupan cada 64 MiB o 250 ms (no
  son datos críticos); el estado final del ítem y su tag comparten transacción.
  Durante una
  operación la UI sondea `get_progress` (liviano: job actual, bytes, velocidad
  viva, ETA, USB y estado de cancelación) y solo pide `get_state` completo al
  iniciar/terminar o tras una acción.
- **SQLite** con `rusqlite` bundled, WAL, `foreign_keys=ON`, `synchronous=FULL`,
  migraciones por `PRAGMA user_version` (v2 actual: métricas de jobs/ítems). Cada
  operación abre su conexión y una máquina de estados `Idle | Running(token) |
  CancelRequested(token)` en el backend serializa las operaciones y valida la
  cancelación. Solo copia y limpieza son cancelables; un token viejo, ocioso o
  de una operación no cancelable nunca afecta a la siguiente.
- **Telemetría y logs:** cada job guarda tiempos por fase, velocidad promedio,
  muestras, ítems lentos, enlace USB y tiempos de cancelación. Además se escribe
  un JSONL diario best-effort en XDG state con retención de 14 días; si falla
  el log, la copia continúa. `dji report` expone las métricas; `dji state` es
  liviano y omite métricas por ítem.
- **BLAKE3** para identidad de contenido y verificación de copias.
- **UDisks2 vía `lsblk`/`udisksctl`** (sin zbus ni sudo directo) para detectar,
  montar y expulsar. `mount_readonly` monta con `--options ro` si está
  desmontado y reutiliza un montaje existente. `ensure_writable` solo se invoca
  desde la limpieza explícita: si está en `ro`, desmonta y monta con
  `--options rw` (polkit puede pedir autorización). Fallback: selector de
  carpeta para volumen ya montado o lector SD.
- **Tauri 2.13.1 + Svelte 5 + TypeScript 7 + Vite 8** sobre WebKitGTK 4.1.

## Flujo MVP1

1. La app lista volúmenes USB removibles (`dji volumes` / UI) y, a pedido,
   monta en solo lectura y escanea `DCIM/`. Identidad de cámara:
   `uuid:<UUID>` si UDisks lo expone; `path:<raíz canónica>` como fallback.
2. Escaneo solo de `DCIM/`: `stat`, clasificación, fecha del nombre o mtime,
   parejas y panoramas. `MISC/`, raíz del volumen y desconocidos se ignoran. Sin
   hashear ni generar thumbnails en el escaneo. Los objetos se registran en
   SQLite; la firma de un objeto taggeado o borrado no se actualiza.
3. El usuario selecciona archivos (originales JPG/DNG/MP4, nunca LRF) y copia.
   El backend revalida la fuente (UUID/montaje), reescanea y ejecuta:
   preflight de espacio, job persistente, copia a temporal en la carpeta
   destino, BLAKE3 incremental, `fsync`, relectura completa, publicación atómica
   sin sobrescritura (`renameat2(RENAME_NOREPLACE)` con fallback) y `fsync` del
   directorio. Colisión con hash idéntico se reutiliza; distinto usa sufijo.
   Temporales abandonados de PIDs muertos se limpian; finales desconocidos
   nunca se borran.
   Cancelación de copia: se revisa antes de cada ítem, por chunk de 16 MiB,
   durante la relectura BLAKE3 (temporal y colisiones) y antes de publicar.
   Una vez publicado el archivo, el ítem se termina de verificar/registrar/taggear
   como bloque atómico aunque llegue la cancelación; los ítems restantes quedan
   `cancelled`, no se ejecuta limpieza automática y lo ya taggeado queda
   pendiente. Nunca quedan tags de ítems no verificados ni temporales.
4. En la transacción SQLite se registran `media`, `captures`/`capture_media`,
   la copia local verificada y el tag `secure-delete` de la copia de cámara.
   Un LRF recibe el tag en la transacción de su MP4; un JPG o DNG solo con su
   propia copia verificada.
5. Limpieza:
   - Fuente en escritura (carpeta elegida o volumen ya rw): tras copiar, la app
     ejecuta automáticamente la limpieza de los objetos taggeados, salvo que la
     copia se haya cancelado.
   - Cámara montada read-only: la limpieza queda pendiente. La UI muestra el
     botón **Limpiar cámara (N pendientes)** con confirmación explícita; recién
     entonces revalida UUID, pide montaje rw con `ensure_writable` y limpia.
   - `cleanup_volume` revalida volumen, ruta exacta dentro de `DCIM/` sin
     symlinks ni traversal, estado, tag, tamaño/mtime y copia local con hash
     BLAKE3 y tamaño releídos. Hace `unlink` real, confirma ausencia y registra
     evento. Cualquier duda bloquea sin borrar y deja el tag pendiente.
   - Cancelación de limpieza: se revisa antes de cada ítem, durante la relectura
     BLAKE3 del respaldo y antes del `unlink`. Tras un `unlink` confirmado se
     registra SQLite sin atender cancelación; lo ya borrado no se revierte y el
     resto queda presente con tag para el reintento.
6. La UI "DJI Data Manager" tiene un dock sticky global siempre visible con progreso,
   velocidad, ETA, aviso de enlace USB 2.0, botón de cancelación contextual
   (`Cancelar copia` / `Cancelar limpieza`, deshabilitado en montaje/escaneo) y,
   en reposo, espacio liberado, pendientes y biblioteca. Debajo: cámara con
   selección por captura/día y biblioteca/actividad con búsqueda, filtros,
   rendimiento (fases, muestras, ítems lentos, USB), eventos y ruta del log.
   La limpieza explícita usa un modal accesible (foco, Escape, confirmación).
   Los tags se muestran solo como estado de lectura.

Comandos Tauri (`invoke`): `get_state`, `list_volumes` (sondeo liviano cada
2 s para detectar cámaras que aparecen tarde), `get_progress`, `mount_and_scan`,
`scan_folder`, `copy_selected`, `run_cleanup`, `eject_volume`,
`set_library_root`, `cancel_operation(token)`. No existe comando para
asignar/quitar tags.

## Almacenamiento

- **Datos reales fuera del repo.** Catálogo y caché de la app en XDG data
  (`$XDG_DATA_HOME/dji-data-manager` o `~/.local/share/dji-data-manager`).
- **Logs:** `$XDG_STATE_HOME/dji-data-manager/logs/YYYY-MM-DD.jsonl` (o
  `~/.local/state/dji-data-manager/logs`), retención 14 días, best-effort.
- **Biblioteca por defecto:** dentro del directorio de imágenes del usuario
  (XDG user dir `PICTURES`, típicamente `~/Imágenes`, resuelto desde
  `user-dirs.dirs`, override `XDG_PICTURES_DIR`, fallback `~/Imágenes` o
  `~/Pictures`), en una carpeta propia de la app: `<Pictures>/dji-data-manager`.
  Los archivos quedan en
  `<Pictures>/dji-data-manager/OsmoPocket4/<YYYY>/<YYYY-MM>/...`. La
  biblioteca es configurable y se guarda en `settings.library_root`; si ya hay
  una guardada, se respeta.
- **Estructura de copias:** `<root>/OsmoPocket4/<YYYY>/<YYYY-MM>/<subruta
  dentro de DCIM>/<archivo>` para fotos/videos normales, y
  `<root>/OsmoPocket4/<YYYY>/<YYYY-MM>-PANORAMA/<id>/<archivo>` para
  panoramas. Agrupa por mes calendario y separa `PANORAMA` con sufijo
  `-PANORAMA`; preserva `DJI_001` para no colisionar subcarpetas.
- **Temporales de copia:** `.dji-tmp-<pid>-<job>-<object>-<nonce>.part` en la
  carpeta destino; se eliminan al cancelar/fallar y se limpian los de PIDs
  muertos al iniciar una copia.
- **Tags:** fila en SQLite sobre una copia física; nunca xattr. Append-only por
  triggers; queda como auditoría aunque la copia se borre.

## Pruebas

- `crates/core`: 15 unit tests (paths, fsutil, migración v1→v2, telemetría,
  retención JSONL y destinos mensuales) + 16 E2E base (`tests/e2e_core.rs`) + 7
  E2E de telemetría y cancelación (`tests/e2e_telemetry_cancel.rs`).
- `crates/device`: 8 unit tests (lsblk, mountinfo, `usb_link_info`).
- `crates/cli/tests/e2e_cli.rs`: 4 E2E del binario `dji`.
- `crates/media`: 5 unit tests de formatos, fechas, parejas y panoramas.
- `apps/desktop/src-tauri`: 4 unit tests (máquina de operación/cancelación y
  velocidad sostenida entre polls).
- `apps/desktop/tests/volumePoll.test.ts`: 3 tests Node (`pnpm test`) del
  sondeo de volúmenes (aparición tardía, error que conserva la lista, pausa).
- `scripts/ui_e2e.py`: E2E real vía `tauri-driver` + WebKitWebDriver con XDG
  temporales en `.tmp/ui-e2e` (copia, limpieza, modal accesible, cancelación de
  copia/limpieza desde dock, biblioteca, rendimiento, logs JSONL).
- Hardware real: copia de 361 originales (23,32 GiB, 45,98 s, 519 MiB/s) y
  limpieza de 410 archivos de cámara; el detalle y el incidente de corrupción
  del host están en `docs/performance.md`.

## MVP2 (Google Photos)

Se agrega un worker de respaldo manual y un worker de limpieza local, ambos en
`dji-core`, más un cliente HTTP/OAuth en crate separado o módulo aislado. La UI
solo dispara "Subir" y muestra estado. El respaldo se verifica contra la API
antes de taggear la copia local; la nube nunca se borra. Detalle en el plan y
en `docs/roadmap.md`.
