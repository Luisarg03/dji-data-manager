# Roadmap

Plan detallado: `~/.opencode/plan/plan-dji-data-manager.md`.

## MVP1 — local-only

Estado actual: implementado y probado con E2E sintéticos (core, CLI, frontend
y UI real WebDriver). Corrida real completada: copia verificada de 361
originales (23,32 GiB en 45,98 s, 519 MiB/s por USB 3.1 de 10 Gb/s) y limpieza
de 410 archivos de cámara. **Riesgo abierto:** corrupción intermitente del host
en copias grandes ajenas a la app (ver `docs/performance.md`); revisar
NVMe/IOMMU/RAM antes de nuevas limpiezas. El probe rw aislado (G0) no quedó
documentado como prueba controlada.

| Fase | Entrega | Estado |
|---|---|---|
| 0. Hardware + scaffold | Scaffold Tauri 2 + Svelte; workspace compila. Probe rw en cámara real. | Scaffold, build release y `init.sh` OK. Lectura/copia/borrado reales ejecutados; **G0 aislado no documentado** y host con corrupción detectada. |
| 1. Catálogo | Esquema SQLite, migraciones, jobs, eventos, tags append-only y solo cámara (MVP1). | Implementado + tests de constraints/transacciones/tags. |
| 2. Cámara y escaneo | `lsblk`/`udisksctl`, montaje ro, expulsión, identidad, escaneo `DCIM`, fechas, parejas, panoramas. | Implementado + tests unitarios/E2E; escaneo real read-only de 410 archivos OK. Thumbnails lazy ffmpeg pendientes (no bloquean MVP1). |
| 3. Copia verificada | Motor de copia, BLAKE3, colisiones, destinos mensuales, tags, recuperación, cancelación con token y bloque atómico post-publicación. | Implementado + E2E; copia real de 361 originales/23,32 GiB verificada y reubicada en biblioteca mensual; rendimiento medido en `docs/performance.md`. |
| 4. Limpieza de cámara | Limpieza con revalidación estricta, pendientes por read-only/desconexión, auditoría. | Implementado + E2E; limpieza real de 410 archivos ejecutada (job 2, 27.232.847.187 bytes liberados). No repetir sin revisar el incidente del host. |
| 5. UI y telemetría | Rediseño de UI (dock sticky, biblioteca/actividad, rendimiento), comandos Tauri, `get_progress`, cancelación con token, logs JSONL, `dji report`, limpieza con modal accesible, expulsión. | Implementado + E2E UI real (`scripts/ui_e2e.py`) y tests de core/CLI/Tauri. |
| 6. Cierre | Endurecimiento, release build, bundle, docs, rendimiento real USB. | Release binario y docs/diagramas OK. Pendiente: bundle/instalador, thumbnails ffmpeg y revisión del host; USB 3.1 medido a 519 MiB/s promedio en copia real. |

## MVP2 — Google Photos

1. Spike de API/OAuth: scopes `appendonly` + `readonly.appcreateddata`, límites
   y formatos (DNG, HEVC), cuota, comportamiento de refresh token en testing,
   publicación de la app.
2. Respaldos: subida manual, resumible + `batchCreate` (máx. 50, serial por
   usuario), álbum mensual app-created, reconciliación por `mediaItem.id` y
   listados app-created (no usar `description` para hashes/metadatos), verificación
   por API con estado `READY` para videos.
3. Limpieza local: tag local solo con respaldo verificado y hash sin cambios;
   worker de limpieza dentro de la raíz de biblioteca.
4. UI de respaldo y estado; nunca borrar en la nube.
5. OAuth desktop (PKCE + loopback), scopes `appendonly` +
   `readonly.appcreateddata`, tokens en keyring. En estado Testing el refresh
   token vence a los 7 días: para automático confiable se necesita Production y
   verificación OAuth. Toda subida consume cuota en calidad original.

## Fuera de alcance

Google Drive, MCP, RPC web no oficial, cookies de navegador, subida automática,
edición de fotos, control de cámara y borrado de la nube.
