# ai-work

Zona de trabajo aislada para agentes. Gitignored salvo este README.

```text
ai-work/
├── README.md      # este contrato
├── notes/         # notas de trabajo entre sesiones
├── spikes/        # pruebas de cámara, logs, investigación
├── artifacts/     # capturas, benchmarks, salidas de probes
└── scratch/       # descartable
```

Reglas:

- Solo la escriben agentes; el usuario puede leerla o borrarla cuando quiera.
- No contiene código de producto, dependencias ni nada que la app compile o
  importe.
- No guardar secretos, tokens, cookies, credenciales ni media real del usuario.
- Nada de acá es fuente de verdad. Lo que sirve se mueve a `docs/`, `fixtures/`,
  `scripts/`, tests o crates.
- Los subdirectorios no se versionan; se crean localmente.
