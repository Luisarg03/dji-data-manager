# dji-data-manager

Gestor local de media para la DJI Osmo Pocket 4 en Linux. Copia archivos de la
cámara al PC con verificación BLAKE3, los cataloga en SQLite, agrupa capturas y
libera espacio en la cámara borrando solo copias verificadas que el sistema
marcó con el tag `secure-delete`. La subida manual a Google Photos y la limpieza
del PC respaldado son MVP2.

## Arquitectura en un vistazo

[![Arquitectura de DJI Data Manager: cámara, app local, SQLite, biblioteca y Google Photos MVP2](docs/diagrams/architecture.png)](docs/diagrams/architecture.html)

*Clic en la imagen para abrir el diagrama completo con notas. Más diagramas en [`docs/diagrams/`](docs/diagrams/README.md).*

**Estado (MVP1):** app de escritorio funcional en local-only:
`dji-core`, `dji-device`, `dji-media`, CLI `dji` y app Tauri 2 + Svelte 5.
Probado con E2E de core, CLI, frontend y UI real (WebDriver sobre WebKitGTK)
con fixtures sintéticos. También corrió sobre la Pocket 4 real: copia
verificada de **361 originales** (25.035.909.168 bytes, 23,32 GiB) en
**45,98 s** a **519 MiB/s** con enlace USB 3.1 de 10 Gb/s (job 1), seguida de
limpieza real de **410 archivos** de cámara (27.232.847.187 bytes liberados,
job 2). La biblioteca local quedó en **361 archivos** (25.035.909.168 bytes).

La UI de escritorio tiene un dock sticky de transferencia con velocidad viva,
ETA, aviso de enlace USB y cancelación contextual con token; biblioteca con
búsqueda/filtros; actividad con rendimiento por job (fases, ítems lentos,
muestras, USB), eventos y ruta del log JSONL diario.

**Riesgos y pendientes:** el benchmark detectó corrupción intermitente del
host en copias grandes ajenas a la app (ver [`docs/performance.md`](docs/performance.md));
revisar NVMe/IOMMU/RAM antes de nuevas limpiezas. El probe rw aislado (G0) no
quedó documentado como prueba controlada. Thumbnails lazy con ffmpeg y
empaquetado/instalador quedan pendientes; el binario release se genera con
`pnpm tauri build --no-bundle`.

## Stack

- Rust 1.94+ (toolchain fijado en 1.100.1), Tauri 2.13.1, Svelte 5 + TypeScript
  + Vite 8 sobre WebKitGTK 4.1
- SQLite (`rusqlite` bundled, WAL), BLAKE3, `lsblk`/`udisksctl` (UDisks2),
  ffmpeg/ffprobe (reservado para thumbnails)
- Linux

## Estructura

```text
crates/core/      dji-core    dominio, SQLite, jobs, tags, copia/verificación, limpieza
crates/device/    dji-device  lsblk/udisksctl, montar/expulsar, identidad de volumen
crates/media/     dji-media   formatos, fechas, parejas, panoramas
crates/cli/       dji-cli     CLI headless `dji` para validación
apps/desktop/     Tauri 2 + Svelte/TS (UI + glue delgado)
fixtures/         documentación de fixtures sintéticos
scripts/          helpers estables (E2E de UI)
docs/             arquitectura, modelo de datos, roadmap, performance, ADRs y diagramas HTML
ai-work/          zona aislada de agentes (gitignored salvo README)
.tmp/             descartable (gitignored)
```

## Inicio rápido

```bash
./init.sh          # usa target/release/dji-desktop; si no existe, target/debug
```

Si no hay binario compilado:

```bash
cd apps/desktop
pnpm install
pnpm tauri build --no-bundle   # -> target/release/dji-desktop
```

## Más diagramas

- [Arquitectura del sistema](docs/diagrams/architecture.html)
- [Copia, verificación y tag](docs/diagrams/copy-verification.html)
- [Ciclo de borrado seguro](docs/diagrams/delete-gate.html)
- [Biblioteca local y Google Photos](docs/diagrams/library-google.html)

Índice y convenciones en [`docs/diagrams/README.md`](docs/diagrams/README.md).

## Uso

Datos reales fuera del repo:

- **Catálogo:** `$XDG_DATA_HOME/dji-data-manager/catalog.sqlite3` (por defecto
  `~/.local/share/dji-data-manager/catalog.sqlite3`).
- **Logs:** `$XDG_STATE_HOME/dji-data-manager/logs/YYYY-MM-DD.jsonl` (por
  defecto `~/.local/state/dji-data-manager/logs`), retención 14 días,
  best-effort; nunca por chunk ni con secretos.
- **Biblioteca por defecto:** dentro del directorio de imágenes del usuario
  (XDG `PICTURES`: por ejemplo `~/Pictures` o `~/Imágenes`, leído de
  `~/.config/user-dirs.dirs`; admite override `XDG_PICTURES_DIR`), en
  `dji-data-manager/`. Las copias quedan en
  `<Pictures>/dji-data-manager/OsmoPocket4/<YYYY>/<YYYY-MM>/...` (panoramas en `<YYYY-MM>-PANORAMA/<id>/`).
- La biblioteca se puede cambiar desde la UI (**Cambiar carpeta…**); una
  biblioteca configurada previamente en SQLite se respeta.

```bash
# Desarrollo (Vite + Tauri)
cd apps/desktop
pnpm install
pnpm tauri dev

# Binario debug con frontend embebido (sin bundle)
pnpm tauri build --debug --no-bundle   # -> target/debug/dji-desktop

# CLI headless
cargo run -p dji-cli -- volumes
cargo run -p dji-cli -- scan --source /run/media/$USER/Pocket4 --db .tmp/dev.sqlite3
cargo run -p dji-cli -- copy --source /run/media/$USER/Pocket4 --library .tmp/library --all --db .tmp/dev.sqlite3
cargo run -p dji-cli -- cleanup --source /run/media/$USER/Pocket4 --db .tmp/dev.sqlite3           # dry-run
cargo run -p dji-cli -- cleanup --source /run/media/$USER/Pocket4 --apply --db .tmp/dev.sqlite3   # borra solo taggeados
cargo run -p dji-cli -- state --db .tmp/dev.sqlite3
cargo run -p dji-cli -- report --db .tmp/dev.sqlite3           # métricas de jobs e ítems
cargo run -p dji-cli -- report --job 1 --db .tmp/dev.sqlite3
```

`cleanup` sin `--apply` no borra nada. `cleanup --apply` solo actúa sobre
objetos de cámara con tag `secure-delete` que pasen toda la revalidación.
`report` devuelve `jobs.metrics` y `jobs[].items[].metrics`; `state` es liviano
y omite métricas por ítem. La cancelación solo existe en la UI/backend Tauri
(CLI no expone agregar/quitar tags ni cancelar).

## Checks y pruebas

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace -- --test-threads=1
cd apps/desktop && pnpm run check && pnpm test && pnpm run build
```

E2E de UI real (requiere `DISPLAY`, `WebKitWebDriver` y
`cargo install tauri-driver --locked`; ver [`scripts/README.md`](scripts/README.md)):

```bash
python3 scripts/ui_e2e.py
```

## Documentación

- [`AGENTS.md`](AGENTS.md): reglas de datos, borrado, zonas y límites.
- [`docs/architecture.md`](docs/architecture.md): componentes, flujos y almacenamiento
- [`docs/data-model.md`](docs/data-model.md): tablas, estados y tag `secure-delete`
- [`docs/roadmap.md`](docs/roadmap.md): estado de fases y MVP2
- [`docs/performance.md`](docs/performance.md): mediciones de transferencia, incidente del host y límites
- [`docs/diagrams/`](docs/diagrams/README.md): cuatro diagramas visuales del sistema
- [`docs/adr/`](docs/adr/): decisiones de arquitectura

## Licencia

MIT. Ver [`LICENSE`](LICENSE).
