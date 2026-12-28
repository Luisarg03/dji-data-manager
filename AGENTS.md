# AGENTS.md — dji-data-manager

Reglas para cualquier agente que trabaje en este workspace. Si un pedido, nota
o plan contradice una regla de datos/borrado de este archivo, parar y preguntar
antes de actuar.

## Proyecto

App de escritorio Linux para gestionar media de la DJI Osmo Pocket 4:

- **MVP1 (local-only):** detectar/montar la cámara, escanear solo `DCIM`, copiar
  al PC con verificación, catalogar en SQLite, agrupar capturas y limpiar de la
  cámara solo copias marcadas `secure-delete`. Sin nube, OAuth ni red.
- **MVP2 (Google Photos):** subida manual desde la app, verificación del
  respaldo y recién entonces tag `secure-delete` en la copia local para limpiar
  el PC. La nube nunca se borra desde la app.
- **Fuera de alcance:** Google Drive, MCP, RPC web no oficial de Google Photos,
  cookies de navegador, subida automática, edición de fotos, control de cámara.

Stack: Rust (core y trabajos pesados), Tauri 2, Svelte + TypeScript,
SQLite (`rusqlite` bundled, WAL), BLAKE3, UDisks2/udev, ffmpeg/ffprobe.

Plan aprobado (fuera del repo):
`~/.opencode/plan/plan-dji-data-manager.md`. Resumen durable en `docs/`.

## Reglas no negociables: datos y borrado

1. **Sin tag no hay borrado.** La app solo borra copias físicas que tengan el
   tag `secure-delete` en SQLite. Tener una copia verificada no autoriza a
   borrar por sí solo.
2. **El tag va por copia física.** `secure-delete` pertenece a un objeto/copia
   concreto (fila de `objects`), nunca a `media`, captura o contenido lógico,
   y nunca es un xattr ni atributo del filesystem. Marcar una copia no marca ni
   borra las demás copias del mismo contenido.
3. **Solo el sistema asigna el tag.** `assigned_by = 'system'`, como parte de la
   lógica que registra una verificación válida. No existe comando Tauri, CLI,
   endpoint, botón ni opción para agregar, quitar o forzar `secure-delete`. El
   tag no se acepta como input de usuario. El registro del tag queda como
   auditoría aunque la copia se borre.
4. **Cámara:** solo se borran objetos de cámara registrados con tag, con ruta
   exacta dentro de `DCIM/`. Nunca `MISC/`, la raíz del volumen (por ejemplo
   `rclone_log_packages`), archivos desconocidos ni directorios no reconocidos.
   Nada de borrados recursivos, globs ni "limpiar duplicados".
5. **Antes de cada borrado se revalida todo:** volumen conectado y con la
   identidad registrada (UUID/label), ruta canónica dentro de `DCIM/` (sin `..`
   ni symlinks), objeto presente, tag presente, tamaño/mtime sin cambios, y
   copia de respaldo verificada presente con hash BLAKE3 y tamaño comprobados
   (para nube: ítem confirmado por API). Cualquier duda, error o desconexión
   deja el borrado pendiente y registra un evento; no se borra nada.
6. **Borrado real, no papelera.** Se usa `unlink` del archivo exacto, se
   confirma que ya no existe y se registra el evento. La papelera no libera
   espacio en la cámara. El worker es idempotente y reintentable.
7. **MVP1:** la copia de cámara recibe `secure-delete` solo cuando existe su
   copia local verificada. La copia local no se taggea ni se borra en MVP1.
   Si la cámara está desconectada, el borrado queda pendiente.
8. **MVP2:** la copia local recibe `secure-delete` solo con respaldo en Google
   Photos verificado y hash local sin cambios; luego se limpia la copia local.
   La copia en la nube nunca se taggea ni se borra. La API de Google Photos
   además no ofrece borrado de media items.
9. **Nunca tocar la cámara fuera de la limpieza autorizada.** Escanear y copiar
   son solo lectura. Preferir montaje read-only para esas fases; montar rw solo
   para ejecutar limpieza con tag. No formatear, no cambiar ajustes, no escribir
   archivos en la cámara salvo el probe rw controlado de la Fase 0.
10. **Datos reales fuera del repo.** La app usa directorios XDG para DB, caché,
    configuración y logs JSONL diarios (`$XDG_STATE_HOME/dji-data-manager/logs`,
    retención 14 días, best-effort, sin secretos). Pruebas y desarrollo usan
    `fixtures/` y `.tmp/`. No copiar media, DB ni tokens reales al workspace
    versionado.

## Invariantes de copia y verificación

- La copia se escribe en un temporal de la misma carpeta destino, con buffer
  acotado (8–16 MiB), BLAKE3 incremental, `fsync`, relectura completa del
  destino, comparación de tamaño + hash, publicación atómica sin sobrescritura
  (`renameat2(RENAME_NOREPLACE)` o equivalente) y `fsync` del directorio.
- Recién después de publicar y verificar se actualiza SQLite en una transacción.
  El tag de la copia de cámara se asigna en esa misma lógica de verificación.
- Nunca se sobrescribe un archivo. Colisión con hash idéntico: se reutiliza la
  copia existente como verificada. Hash distinto: archivo distinto con sufijo,
  sin pisar el anterior.
- Cancelar, error, falta de espacio o desconexión no dejan copia verificada ni
  tag. Los temporales se limpian; la recuperación nunca borra un archivo final
  desconocido.
- Preflight de espacio libre antes de copiar. Jobs persistentes en SQLite.
- Destino: raíz de biblioteca configurable, agrupada por mes calendario:
  `OsmoPocket4/YYYY/YYYY-MM/<subcarpeta>/...` para fotos/videos normales y
  `OsmoPocket4/YYYY/YYYY-MM-PANORAMA/<id>/...` para panoramas. Preservar
  `DJI_001` (evita colisiones entre subcarpetas de cámara) y separar
  `PANORAMA` con sufijo `-PANORAMA`; no aplanar panoramas: `PANO_0001.JPG` se
  repite entre carpetas.
- Fecha de captura: la del nombre `DJI_YYYYMMDDHHMMSS_...` cuando existe; si no,
  mtime. El mtime puede no coincidir con el nombre.

## Reglas de tipos de archivo

- **MP4 + LRF:** un solo capture. El LRF es un proxy: no se copia al PC ni se
  sube a Google Photos. El LRF de cámara recibe `secure-delete` solo cuando su
  MP4 compañero tiene copia verificada. Un LRF huérfano o sin MP4 verificado no
  se toca.
- **JPG + DNG:** dos originales separados, cada uno con su propia copia,
  verificación, tag y (en MVP2) respaldo. Se agrupan en la UI. Que el JPG esté
  respaldado no autoriza a borrar el DNG.
- **Panoramas:** `DCIM/PANORAMA/<id>/PANO_000N.JPG`; preservar `<id>` en el
  destino.
- **Ignorados:** `MISC/` (THM/IDX), archivos en la raíz del volumen y formatos
  no reconocidos. Se muestran o ignoran, pero nunca se copian ni se borran.
- **Google Photos (MVP2):** solo API oficial Library API, OAuth desktop, scopes
  `photoslibrary.appendonly` + `photoslibrary.readonly.appcreateddata` (sin
  scopes amplios, ya eliminados). Subida manual desde la app. Subida resumable +
  `mediaItems.batchCreate`, álbum de la app, hash BLAKE3 como marcador en la
  descripción, guardar `mediaItem.id`, verificar con `mediaItems.get`/`list`.
  No hay clave de idempotencia: reconciliar contra ítems app-created antes de
  reintentar. El respaldo cuenta solo si lo creó y verificó la app; una subida
  manual por navegador no cuenta. DNG y formatos aceptados se validan en el
  spike de MVP2: si la API rechaza un original, se informa y no se taggea ni
  borra. Errores de cuota, límites o auth nunca habilitan borrar.

## Secretos

- MVP1 no usa secretos ni red.
- MVP2: tokens OAuth solo en el llavero del sistema (keyring). Nunca en repo,
  SQLite, logs, `ai-work/`, fixtures ni variables versionadas. No commitear
  `.env`, client secrets, tokens ni cookies.

## Workspace y zonas

```text
crates/core/      dji-core    dominio, SQLite, jobs, tags, copia/verificación, limpieza
crates/device/    dji-device  UDisks2/udev, montar/expulsar, identidad de volumen
crates/media/     dji-media   formatos, fechas, parejas, ffprobe/ffmpeg
crates/cli/       dji-cli     probes y validación headless
apps/desktop/     Tauri + Svelte/TS
fixtures/         DCIM sintético chico y versionable
scripts/          helpers estables
docs/             arquitectura, modelo de datos, roadmap, performance, ADRs y diagramas
ai-work/          zona aislada de agentes; gitignored salvo README
.tmp/             descartable; gitignored; se puede borrar entero
```

- **`ai-work/`**: solo agentes. Notas, spikes, logs, artefactos y scratch. No es
  código de producto ni fuente de verdad; nada de ahí se importa o compila. Lo
  durable se mueve a `docs/`, `fixtures/`, `scripts/`, tests o crates. Sin
  secretos ni media real.
- **`.tmp/`**: DB de desarrollo, biblioteca falsa, logs de pruebas. Seguro de
  borrar en cualquier momento. No guardar nada único ahí.
- **`fixtures/`**: solo datos sintéticos chicos.
- **`docs/`**: decisiones durables. Cambios de arquitectura o de política se
  documentan en `docs/adr/`.
- El scaffold Tauri de `apps/desktop/` se genera en la Fase 0 y se agrega como
  miembro del workspace Rust raíz.

## Límites de arquitectura

- `dji-core` no depende de Tauri ni de la UI. Contiene la política de tags y
  borrado; es el único lugar que puede asignar `secure-delete`.
- `dji-device` solo detecta/monta/expulsa; no decide ni ejecuta borrados de
  archivos de media.
- `dji-media` solo clasifica, extrae fechas/metadatos y genera thumbnails; no
  toca SQLite ni decide borrados.
- `src-tauri` es glue delgado: comandos tipados, validación de entrada, eventos
  y estado. Sin lógica de negocio, sin shell libre para el frontend.
- Svelte/TS es presentación y estado de UI. No toca filesystem ni SQLite, no
  decide tags y no dispara borrados fuera de los comandos del core.
- SQLite: WAL, `foreign_keys=ON`, migraciones versionadas, un solo writer
  serializado, transacciones para estado + tags. Nada de xattrs ni DB paralela.
- Trabajo pesado en Rust. Tokio para jobs/eventos; I/O de archivos bloqueante
  fuera del runtime async; concurrencia y buffers acotados; nunca cargar un
  archivo grande en memoria. Thumbnails con ffmpeg de forma lazy, sin bloquear
  escaneo ni copia.
- Dependencias nuevas solo si resuelven algo real; preferir std y lo ya presente.
- La UI no muestra `secure-delete` como control editable: solo estado de lectura
  y motivo.

## Pruebas y verificación

- Lógica no trivial (tags, copia, verificación, limpieza, paths, colisiones,
  recuperación) lleva tests con fixtures sintéticos e inyección de fallas:
  corte a mitad de copia, cancelación, disco lleno, colisión idéntica/distinta,
  crash entre rename y transacción, fuente modificada, reconexión con borrado
  pendiente, volumen equivocado, path traversal/symlink, LRF huérfano,
  panoramas repetidos.
- Los tests nunca usan la cámara real ni la biblioteca real del usuario. Los
  tests destructivos corren sobre directorios temporales propios.
- Pruebas con hardware real: solo dispositivo y ruta explícitos, sin globs, y
  con confirmación del usuario. El probe rw inicial (crear y borrar un archivo
  temporal en la cámara) es un gate y requiere confirmación explícita. La
  primera limpieza real se hace con un archivo elegido por el usuario.
- Antes de cerrar un cambio:
  `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace -- --test-threads=1`. En `apps/desktop`:
  `pnpm run check`, `pnpm test` y `pnpm run build`.
- No hacer `git init`, commits ni push salvo pedido explícito.

## Limitaciones conocidas (no prometer lo que no está probado)

- **Borrado host-side real:** la limpieza real en la Pocket 4 ya se ejecutó
  (job 2: 410 archivos borrados, 27.232.847.187 bytes liberados) sobre un
  enlace USB 3.1. El probe rw aislado (G0) no quedó registrado como prueba
  controlada. **Riesgo abierto:** el benchmark detectó corrupción intermitente
  del host en copias grandes ajenas a la app (ver `docs/performance.md`);
  revisar NVMe/IOMMU/RAM y no confirmar nuevas limpiezas sin validar copias.
- **Enlaces USB:** con USB 2.0 se midieron ~36 MiB/s (~12 min para 25,4 GiB);
  con USB 3.1 de 10 Gb/s la lectura cruda dio 937 MB/s y el job real de copia
  promedió 519 MiB/s (45,98 s para 23,32 GiB). El software no supera el techo
  del enlace.
- **Montaje:** la cámara no se automonta sola; `udisksctl mount --options ro`
  funcionó sin sudo. La app debe montar/expulsar vía UDisks2, reutilizar un
  montaje existente y ofrecer selector de carpeta como fallback. Polkit puede
  pedir autorización para montar rw.
- **Segundo LUN de 0 B:** ignorar.
- **Estructura validada:** `DCIM/DJI_001/DJI_YYYYMMDDHHMMSS_NNNN_D.{JPG,DNG,LRF,MP4}`
  y `DCIM/PANORAMA/<id>/PANO_000N.JPG`. Cualquier estructura distinta se
  ignora o se informa; no se borra.
- **Timestamps:** el mtime puede no coincidir con el nombre; usar nombre primero,
  mtime como fallback. No asumir zona horaria.
- **exFAT:** sin permisos POSIX reales; nombres case-insensitive; resolver rutas
  con cuidado.
- **ffmpeg:** requerido para metadatos/thumbnails de HEVC. Si falta o falla, el
  thumbnail se degrada, pero escaneo y copia no dependen de él.
- **MVP1 no libera espacio del PC**, solo de la cámara. Liberar el PC recién en
  MVP2, después de respaldo verificado.
- **Google Photos (MVP2):** desde 2025 no existen scopes amplios; la app solo ve
  y gestiona ítems que ella creó. La Library API no borra media items. Límites
  oficiales y soporte de formatos (DNG, HEVC 10-bit) se validan en spike.
  Subidas en calidad original consumen cuota de la cuenta. En apps OAuth en
  modo testing los refresh tokens pueden vencer a los 7 días; la publicación y
  verificación de scopes son fricción real a validar antes de construir.
- **Sin Google Drive, sin MCP, sin subida automática.**
