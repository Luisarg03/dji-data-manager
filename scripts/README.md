# scripts

Helpers estables de desarrollo y pruebas.

## `ui_e2e.py`

E2E real de la app de escritorio (backend Tauri + frontend Svelte en
WebKitGTK) usando `tauri-driver` + `WebKitWebDriver` por HTTP/WebDriver, sin
dependencias Python externas.

Requisitos:

- Linux con `DISPLAY` accesible (X11/XWayland).
- `WebKitWebDriver` en `PATH` (paquete `webkit2gtk-4.1`).
- `tauri-driver`: `cargo install tauri-driver --locked`.
- Binario con frontend embebido: en `apps/desktop`,
  `pnpm tauri build --debug --no-bundle` (genera `target/debug/dji-desktop`).

Uso:

```bash
python3 scripts/ui_e2e.py
# opcional: guardar capturas de revisión visual
DJI_E2E_SCREENSHOTS=ai-work/artifacts/mesa-de-luz python3 scripts/ui_e2e.py
```

Qué prueba (todo en `.tmp/ui-e2e`, con XDG data/config/state temporales, sin
tocar cámara real ni datos del usuario):

1. Arranque de la app real: onboarding, biblioteca por defecto dentro del XDG
   `PICTURES` temporal (nunca `~/Imágenes` real) y listado de volúmenes.
2. Fase A: fixture en carpeta sin permiso de escritura. Copia verificada, tag
   `secure-delete`, fallo de `unlink` esperado, limpieza pendiente en el dock.
   Modal accesible: foco inicial, `Escape` cierra sin borrar, reapertura y
   confirmación explícita; luego borrado efectivo y backup local intacto.
3. Fase B: fixture completo (JPG+DNG, MP4+LRF, LRF huérfano, panoramas con
   nombre repetido, `MISC/`, raíz y carpeta desconocida). Checkbox por captura,
   selección parcial, copia + verificación + limpieza automática, preservación
   de no seleccionados/ignorados, LRF compañero borrado con su MP4, LRF
   huérfano intacto, DNG y JPG extra copiados/limpiados por separado.
4. Biblioteca: búsqueda, filtro por tipo, contadores y stats del dock.
   Actividad: pestaña Rendimiento con fases, ítems lentos, selector de job
   (incluye copia y limpieza) y ruta del log JSONL visible. Verifica que el
   archivo de log exista, tenga líneas JSON válidas con eventos de job/ítem y
   no escriba por chunk.
5. Cancelación de copia: tres archivos grandes dispersos (1,5 GiB cada uno).
   El botón "Cancelar copia" debe estar en el dock sticky y seguir visible aun
   con `window.scrollTo` al final. Debe cancelar antes del primer publish: job
   `cancelled`, ítems `cancelled`, sin tags nuevos, sin archivos ni `.part`,
   cámara intacta y sin limpieza automática. Un token viejo se rechaza.
6. Cancelación de limpieza: seis archivos con tags pendientes (copia en
   subdirectorio sin permiso de `unlink`). Se restaura el permiso, se lanza
   limpieza desde el modal y se cancela desde el dock: lo ya borrado no se
   revierte, el resto queda pendiente y el reintento limpia exactamente lo que
   falta. Se verifican eventos `cancel_requested`/`cancel_acknowledged` y el
   log JSONL.
7. Cierre de la fuente de carpeta desde la UI.

El diálogo nativo de selección de carpeta no se automatiza: el script invoca el
comando Tauri `scan_folder` en la ventana y luego pulsa el botón real
"Actualizar" y todos los controles reales de la UI. Usa archivos dispersos
grandes solo como datos de prueba descartables dentro de `.tmp/ui-e2e`.

## Pruebas headless

El binario `dji` (`cargo run -p dji-cli -- help`) sirve para probes manuales:
`volumes`, `scan`, `copy`, `cleanup` (dry-run por defecto; `--apply` borra solo
objetos de cámara taggeados y revalidados), `state` (liviano, sin métricas por
ítem) y `report` (métricas de jobs e ítems).

Los experimentos descartables viven en `ai-work/spikes/` y `.tmp/`.
