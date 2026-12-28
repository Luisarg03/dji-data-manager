# Diagramas del sistema

Cuatro diagramas HTML autocontenidos (SVG inline, sin JavaScript) para entender
DJI Data Manager de un vistazo. Se abren directo en el navegador o desde el
editor; no necesitan servidor.

| Archivo | Tipo | Qué explica |
|---|---|---|
| [`architecture.html`](architecture.html) | Architecture | Cámara, app Tauri/Rust, SQLite, biblioteca local y Google Photos MVP2 |
| [`architecture.svg`](architecture.svg) · [`architecture.png`](architecture.png) | Export | Arquitectura en formato portable; el PNG está embebido en el README |
| [`copy-verification.html`](copy-verification.html) | Process | Del original al tag `secure-delete`: temporal, BLAKE3, `fsync`, verificación, publicación atómica y transacción |
| [`delete-gate.html`](delete-gate.html) | State machine | Cuándo una copia de cámara pasa de `present` a `pending` y recién después a `deleted` |
| [`library-google.html`](library-google.html) | Process | Biblioteca mensual (`YYYY-MM/DJI_001` y `YYYY-MM-PANORAMA/<id>`) y respaldo manual MVP2 |

## Convenciones

- Formato: `html`, preset `doc-wide` (SVG `1280×720`), variante mínima clara.
- Identidad visual: paleta de DJI Data Manager (`#f3f1ea` paper, `#181a1c` ink,
  `#b23a15` acento, `#2e5aa8` enlaces/API) con Fraunces + Instrument Sans + Geist
  Mono. Guía de estilo de `diagram-design` personalizada; snapshot default en
  `~/.diagram-design/profiles/default.md`.
- Sin sombras, sin animación, sin JavaScript. Cada figura tiene `<title>`/`<desc>`
  accesibles con IDs propios y una leyenda al pie del SVG.
- El texto de cada tarjeta resume la regla; la fuente de verdad sigue en
  `docs/architecture.md`, `docs/data-model.md` y `AGENTS.md`.

## Verificación

```bash
S=~/.agents/skills/diagram-design
python3 "$S/scripts/self_check.py" docs/diagrams/*.html
python3 "$S/scripts/verify_geometry.py" docs/diagrams/*.html
```

Los cuatro pasan `self_check` (contrato SVG accesible, archivo único, texto
dentro de cajas) y `verify_geometry` (conectores ortogonales, puertos y máscaras
sin solaparse).
