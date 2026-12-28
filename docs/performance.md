# Rendimiento de transferencia (mediciones)

Medido el 2026-12-27 con el binario `dji` real, fixtures sintéticos random
(incompresibles) y DB/biblioteca/XDG temporales en `.tmp/perf`. Sin cámara real
(no estaba conectada) ni datos reales. Resultados crudos, logs y script:
evidencia local en `ai-work/perf/` (no versionada; ver `ai-work/README.md`).

## Método

- Equipo de pruebas: CPU x86_64, 30 GiB RAM, NVMe con btrfs `compress=zstd:1`,
  kernel Linux 7.x. Binarios release por defecto (sin LTO).
- `many_medium`: 400 archivos × 8 MiB (3,2 GiB), copia + verificación y luego
  limpieza con revalidación completa de cada respaldo.
- `many_small`: 800 archivos × 128 KiB (100 MiB), copia + verificación.
- Cada corrida usa cámara/biblioteca/DB nuevas; antes de copiar se descarta la
  page cache de las fuentes con `posix_fadvise(DONTNEED)`. Se reporta la mediana
  de 5 corridas válidas (debug: 2). Una corrida solo es válida si la
  verificación BLAKE3 de la app termina `done`.
- Memoria 30 GiB: la relectura de verificación del destino puede venir de page
  cache. Los números miden el camino de software (DB, commits, buffers, hashing,
  fsync, unlink), no el techo del disco ni el enlace USB.

## Resultados (mediana)

| Workload / métrica | Debug baseline | Release baseline | Release final | Final vs release baseline |
|---|---:|---:|---:|---:|
| `many_medium` copia: job | 8216,5 ms · 389,5 MiB/s | 7579 ms · 422,2 MiB/s | **6176 ms · 518,1 MiB/s** | **-18,5 % tiempo · +22,7 % velocidad** |
| `many_medium` copia: wall CLI | 8644,4 ms | 8057,2 ms | **6552,5 ms** | **-18,7 %** |
| `many_medium` limpieza: job | 3950,5 ms · 810,2 MiB/s | 3640 ms · 879,1 MiB/s | **2721 ms · 1176,0 MiB/s** | **-25,2 % tiempo · +33,8 % velocidad** |
| `many_medium` limpieza: wall CLI | 4373,6 ms | 4014,1 ms | **3102,5 ms** | **-22,7 %** |
| `many_small` copia: job | 5802 ms · 17,2 MiB/s | 5384 ms · 18,6 MiB/s | **2752 ms · 36,3 MiB/s** | **-48,9 % tiempo · +95,6 % velocidad** |
| `many_small` copia: wall CLI | 6621,5 ms | 6261,2 ms | **3546,6 ms** | **-43,4 %** |

Solo release vs debug baseline, sin cambios de código: `many_medium` copia
-7,8 %, limpieza -7,9 %, `many_small` -7,2 %.

Fases medianas (release baseline → final):

- `many_medium` copia: copy 3009 → 2657 ms, fsync 1555 → 1529 ms, verify
  492 → 415 ms, db 428 → 424 ms.
- `many_medium` limpieza: backingVerify 1999 → 1714 ms, db 103 → 118 ms,
  unlink 41 → 34 ms, validate 0 ms.
- `many_small` copia: copy 811 → 10 ms (se eliminan commits de progreso por
  ítem), fsync 93 → 80 ms, db 826 → 848 ms (ruido), verify 2 → 0 ms.

## Cambios aceptados (cada uno medido)

1. **Agrupar progreso y quitar commits de estado por ítem** (`A-db-throttle`):
   `job_items.bytes_done` de progreso se escribe como máximo cada 64 MiB o
   250 ms (se flusha al completar el ítem); se eliminó el `UPDATE running`
   previo a cada ítem y `started_at` se registra al finalizar. Mediana vs
   baseline: `many_medium` copia -8,6 %, limpieza -11,5 %; `many_small` -14,7 %.
2. **Un solo commit para ítem terminado + tag/evento** (`B-tx-merge`): en copia,
   `job_items` pasa a `done` con sus métricas en la misma transacción que
   registra la copia y el tag; en limpieza, el ítem borrado se marca `done` en
   la transacción que actualiza el objeto a `deleted` y guarda el evento.
   Mediana acumulada vs baseline: `many_medium` copia -13,4 %, limpieza -19,9 %;
   `many_small` -40,9 %. Los ítems omitidos/bloqueados/fallidos/cancelados
   conservan su actualización propia.
3. **Reutilizar un buffer de 16 MiB por job** (`C-buffer-reuse`) para copiar,
   verificar, colisiones y relectura de respaldo en limpieza. Mediana acumulada
   vs baseline: `many_medium` copia -18,0 %, limpieza -23,9 %; `many_small`
   -48,9 %. La corrida final con el binario release definitivo dio -18,5 % /
   -25,2 % / -48,9 %.

No se tocaron: BLAKE3 incremental, `fsync` del temporal y del directorio,
relectura completa del destino, publicación atómica sin sobrescritura,
transacción/tag por archivo, `synchronous=FULL`, revalidación completa antes de
cada `unlink` ni ninguna regla de `secure-delete`.

## Corridas descartadas y límites

- **Corrupción del host detectada durante el benchmark (no es la app):** con
  `dd` + `sha256` ajenos a la app, copias de 6 GiB, 1,5 GiB y 64 MiB fallaron
  en el host (hash distinto/EIO; también 1/5 copias a tmpfs). El kernel registró
  errores de checksum de btrfs y de IOMMU sobre NVMe; `corruption_errs` de btrfs
  subió de 64 a 77 durante las pruebas. Detalle en evidencia local no versionada
  (`ai-work/perf/storage-incident.md`). Por eso se descartaron los workloads de
  archivos grandes y no hay números válidos de un archivo de 1,5–6 GiB.
- La app **sí detectó** las fallas: en `final-release`, 3 de 8 intentos de
  `many_medium` fallaron en la relectura BLAKE3 (399 copiados, 1 fallido, job
  `failed`, sin tag para el ítem fallido); se reintentaron y solo se usaron las
  5 corridas válidas. En `A-db-throttle` una limpieza bloqueó 1 de 400 por hash
  de respaldo local no coincidente. `baseline-release` tuvo 0 fallos en 5.
- **Cámara real ausente** durante la medición (`lsblk` sin Pocket4): no se midió
  USB 2.0/3.1 ni copia real. El techo USB 2.0 (~36 MiB/s) no cambia con software.
- No se probó LTO/perfil release alternativo ni pipeline paralelo; no hay
  evidencia de ganancia y el host no es confiable para archivos grandes.
- Verificación posterior a los cambios: `cargo fmt --check`, `clippy -D
  warnings`, todos los tests del workspace (incluye 14 unit core, 16 E2E core,
  7 E2E telemetría/cancelación, 4 CLI, 3 Tauri, 8 device, 5 media) y
  `python3 scripts/ui_e2e.py` pasaron con el código final.
