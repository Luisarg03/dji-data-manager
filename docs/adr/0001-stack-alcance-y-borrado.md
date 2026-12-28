# ADR 0001 — Stack, alcance y política de borrado

- **Fecha:** 2026-12-27
- **Estado:** aceptado

## Decisión

- App de escritorio Linux con **Rust** para core y trabajo pesado, **Tauri 2**
  como shell y **Svelte + TypeScript** en la UI. Core en crates separados
  (`dji-core`, `dji-device`, `dji-media`, `dji-cli`) testeable sin ventana.
- **MVP1 local-only:** cámara → PC, SQLite, tags, limpieza de cámara. Sin red,
  OAuth ni nube. **MVP2:** solo Google Photos, subida manual desde la app.
- **Solo Google Photos.** Sin Google Drive, MCP, RPC web no oficial ni cookies.
- **Borrado por tag:** la app borra una copia física solo si tiene el tag
  `secure-delete` en SQLite, asignado únicamente por el sistema al verificarse
  una copia de respaldo. Nunca es manual, nunca xattr, nunca por contenido.
- **LRF:** proxy sin respaldo; se borra con su MP4 verificado. **DNG y JPG:**
  originales separados, agrupados en UI. **MP4 + LRF:** una captura.
- **Cámara:** solo `DCIM/`; `MISC/`, raíz y desconocidos nunca se tocan.
  Panorama preserva su subcarpeta.

## Por qué

- Rust + Tauri da rendimiento y un binario nativo liviano en Linux.
- Un tag explícito en una DB local auditable evita borrados implícitos por
  "existe una copia" y separa la decisión de la ejecución.
- La Library API de Google Photos ya no permite scopes amplios ni borrar media
  items, y la app solo puede ver ítems que creó. Un MCP no oficial no es una
  base segura para respaldos.

## Consecuencias

- El primer gate es comprobar que el host puede borrar archivos en la cámara
  (probe rw); hoy no está probado.
- La UI muestra `secure-delete` como estado de solo lectura.
- MVP2 debe validar formatos (DNG, HEVC 10-bit), límites, cuota y OAuth antes
  de implementar el flujo de respaldo.
