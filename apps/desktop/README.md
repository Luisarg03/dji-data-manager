# Desktop

App de escritorio Tauri 2 + Svelte 5 + TypeScript 7 + Vite 8.

```text
apps/desktop/
├── src/                 # Svelte + TypeScript (presentación, estado de UI, sin FS/SQLite)
├── src-tauri/           # glue Tauri: comandos, estado, spawn_blocking, sin lógica de negocio
├── package.json
├── vite.config.ts
└── ...
```

## Comandos

```bash
pnpm install
pnpm run check                       # svelte-check (TS 7 + content mapper)
pnpm test                            # tests de lógica UI (node --test)
pnpm run build                       # Vite -> dist/
pnpm tauri dev                       # desarrollo con Vite
pnpm tauri build --debug --no-bundle # binario en target/debug/dji-desktop con dist embebido
pnpm tauri build --no-bundle         # release sin bundle
```

## Reglas

- La UI no toca filesystem ni SQLite, no decide tags y no dispara borrados
  fuera de los comandos del backend.
- `src-tauri` no contiene lógica de negocio; llama a `dji-core` y `dji-device`.
- No existe comando para asignar o quitar `secure-delete`. El tag se muestra
  solo como estado de lectura con su motivo.
- La operación activa se serializa con una máquina de estados en el backend
  (`Idle | Running(token) | CancelRequested(token)`). `get_progress` es liviano
  para el polling; `get_state` se pide al iniciar/terminar o tras acciones.
  `cancel_operation(token)` solo acepta el token de la copia/limpieza en curso
  (idempotente si ya se pidió; rechaza tokens viejos u operaciones no
  cancelables). Montar/escanear/expulsar no se cancelan.
- Los mensajes de reporte están en español; los detalles técnicos de errores
  quedan en Actividad y en los logs.
- `copy_selected` copia y verifica; si la fuente está en escritura ejecuta
  además la limpieza de objetos taggeados (salvo copia cancelada). Si la cámara
  está montada read-only, la limpieza queda pendiente y se ejecuta con
  `run_cleanup` tras confirmación explícita (puede remontar rw vía UDisks).
- Catálogo real en `$XDG_DATA_HOME/dji-data-manager` (o
  `~/.local/share/dji-data-manager`). Biblioteca por defecto dentro del
  directorio de imágenes del usuario (XDG `PICTURES`, p. ej. `~/Imágenes`), en
  una carpeta propia: `<Pictures>/dji-data-manager/OsmoPocket4/YYYY/YYYY-MM/<subcarpeta>/...` (panoramas en `YYYY-MM-PANORAMA/<id>/`).
  Se puede cambiar desde la UI.
- El diálogo nativo de carpeta usa `tauri-plugin-dialog` (`dialog:default`).
- `list_volumes` sondea volúmenes cada 2 s con `createVolumePoller`
  (`src/lib/volumePoll.ts`): no solapa polls, conserva la lista si `lsblk`
  falla y actualiza solo si cambió. `pnpm test` cubre aparición tardía, error y
  pausa.
- Logs JSONL diarios best-effort en `$XDG_STATE_HOME/dji-data-manager/logs`
  (o `~/.local/state/dji-data-manager/logs`), retención 14 días.
- UI "DJI Data Manager": tokens de color en `src/app.css` (`--paper`, `--surface`,
  `--ink`, `--slate`, `--line`, `--signal`, `--dock`), tipografías Fraunces
  (display) e Instrument Sans (UI) empaquetadas con `@fontsource-variable/*`.
  El dock de transferencia es sticky y contiene el botón de cancelación
  contextual; el modal de limpieza maneja foco, `Escape` y `Tab`; respeta
  `prefers-reduced-motion`.

## E2E de UI

Ver [`scripts/ui_e2e.py`](../../scripts/ui_e2e.py) y
[`scripts/README.md`](../../scripts/README.md). Requiere el binario debug
compilado, `WebKitWebDriver`, `tauri-driver` y un `DISPLAY` accesible.
