# fixtures

Árboles DCIM sintéticos y chicos para tests: JPG, DNG, MP4, LRF, pares
DNG+JPG, MP4+LRF, panoramas con nombres repetidos, archivos desconocidos,
`MISC/` y basura en la raíz del volumen.

Reglas:

- Nada de media real del usuario ni datos personales.
- Archivos pequeños; los binarios pesados se generan con `scripts/` o en `.tmp/`.
- Cada fixture imita una condición que el motor debe manejar: colisiones,
  timestamps raros, nombres repetidos, cambios de tamaño, etc.
