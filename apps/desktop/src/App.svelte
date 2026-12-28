<script lang="ts">
  import { onMount, tick } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { open } from "@tauri-apps/plugin-dialog";
  import { createVolumePoller } from "./lib/volumePoll";
  import type {
    AppSnapshot,
    CancelResponse,
    CleanupOutcome,
    CopyOutcome,
    CurrentOperationView,
    EventView,
    JobMetrics,
    JobView,
    ProgressView,
    RemovableVolume,
    ScannedCapture,
    ScannedFile,
    UsbLinkInfo,
  } from "./lib/types";

  type Tab = "biblioteca" | "actividad";
  type ActivityTab = "resumen" | "rendimiento";
  type PhaseDef = { key: string; label: string; hint: string };

  const COPY_PHASES: PhaseDef[] = [
    { key: "copy", label: "Copia", hint: "lectura, escritura y BLAKE3 incremental" },
    { key: "fsync", label: "Sincronizar disco", hint: "fsync del temporal" },
    { key: "verify", label: "Relectura BLAKE3", hint: "verificación completa del archivo escrito" },
    { key: "publish", label: "Publicar", hint: "renombre atómico sin sobrescritura" },
    { key: "db", label: "Registrar", hint: "catálogo, tags y auditoría" },
  ];
  const CLEANUP_PHASES: PhaseDef[] = [
    { key: "validate", label: "Revalidar", hint: "ruta, tamaño, mtime y tag" },
    { key: "backingVerify", label: "Verificar respaldo", hint: "relectura BLAKE3 de la copia local" },
    { key: "unlink", label: "Borrar de cámara", hint: "unlink real y confirmación de ausencia" },
    { key: "db", label: "Registrar", hint: "estado y evento de auditoría" },
  ];

  let snap = $state<AppSnapshot | null>(null);
  let progress = $state<ProgressView | null>(null);
  let selected = $state<number[]>([]);
  let loading = $state(false);
  let working = $state(false);
  let cancelPending = $state(false);
  let uiError = $state<string | null>(null);
  let notice = $state<string | null>(null);
  let confirmCleanup = $state(false);
  let activeTab = $state<Tab>("biblioteca");
  let activityTab = $state<ActivityTab>("resumen");
  let query = $state("");
  let kindFilter = $state("all");
  let libraryLimit = $state(40);
  let selectedPerfJobId = $state<number | null>(null);

  let modalEl = $state<HTMLDivElement | null>(null);
  let cleanupTriggerButton = $state<HTMLButtonElement | null>(null);
  let pollGeneration = 0;

  let currentOp: CurrentOperationView | null = $derived(
    progress?.operation ?? snap?.currentOperation ?? null,
  );
  let isBusy = $derived(working || Boolean(snap?.busy));
  let cancelRequested = $derived(Boolean(currentOp?.cancelRequested || progress?.cancelRequested));
  let canCancel = $derived(
    Boolean(currentOp?.cancelable) && !cancelRequested && !cancelPending && !confirmCleanup,
  );

  let selectedBytes = $derived.by(() => {
    if (!snap?.scan) return 0;
    let total = 0;
    for (const capture of snap.scan.captures) {
      for (const file of capture.files) {
        if (selected.includes(file.objectId)) total += file.sizeBytes;
      }
    }
    return total;
  });

  let selectableIds = $derived.by(() => {
    if (!snap?.scan) return [] as number[];
    const ids: number[] = [];
    for (const capture of snap.scan.captures) {
      for (const file of capture.files) {
        if (canSelect(file)) ids.push(file.objectId);
      }
    }
    return ids;
  });

  let groupedCaptures = $derived.by(() => {
    const groups: { date: string; label: string; captures: ScannedCapture[] }[] = [];
    for (const capture of snap?.scan?.captures ?? []) {
      const date = capture.date || "sin-fecha";
      let group = groups.find((candidate) => candidate.date === date);
      if (!group) {
        group = { date, label: dateHeading(date), captures: [] };
        groups.push(group);
      }
      group.captures.push(capture);
    }
    return groups;
  });

  let filteredLibrary = $derived.by(() => {
    const items = snap?.library ?? [];
    const needle = query.trim().toLocaleLowerCase("es");
    return items.filter((item) => {
      if (kindFilter !== "all" && item.kind !== kindFilter) return false;
      if (!needle) return true;
      return (
        item.originalName.toLocaleLowerCase("es").includes(needle) ||
        item.relPath.toLocaleLowerCase("es").includes(needle) ||
        (item.captureDate ?? "").includes(needle) ||
        item.blake3.startsWith(needle)
      );
    });
  });
  let pagedLibrary = $derived(filteredLibrary.slice(0, libraryLimit));

  let perfJobs = $derived((snap?.jobs ?? []).filter((job) => job.metrics));
  let perfJob = $derived<JobView | null>(
    perfJobs.find((job) => job.id === selectedPerfJobId) ?? perfJobs[0] ?? null,
  );
  let perfMetrics = $derived<JobMetrics | null>(perfJob?.metrics ?? null);
  let perfPhases = $derived.by(() => {
    if (!perfJob || !perfMetrics) return [];
    const defs = perfJob.type === "cleanup" ? CLEANUP_PHASES : COPY_PHASES;
    const phases = perfMetrics.phasesMs as Record<string, number | undefined>;
    const values = defs.map((def) => Math.max(0, Number(phases[def.key] ?? 0)));
    const max = Math.max(1, ...values);
    const total = Math.max(1, values.reduce((sum, value) => sum + value, 0));
    return defs.map((def, index) => {
      const value = values[index];
      return {
        ...def,
        ms: value,
        share: Math.round((value / total) * 100),
        bar: Math.max(value > 0 ? 3 : 0, Math.round((value / max) * 100)),
      };
    });
  });
  let perfSparkline = $derived.by(() => {
    const samples = perfMetrics?.samples ?? [];
    if (samples.length < 2) return "";
    const width = 360;
    const height = 54;
    const maxX = Math.max(1, samples[samples.length - 1].tMs);
    const maxY = Math.max(1, ...samples.map((sample) => sample.bytes));
    return samples
      .map((sample) => {
        const x = (sample.tMs / maxX) * width;
        const y = height - (sample.bytes / maxY) * (height - 4) - 2;
        return `${x.toFixed(1)},${y.toFixed(1)}`;
      })
      .join(" ");
  });

  let dockPercent = $derived.by(() => {
    if (!isBusy) return 0;
    const done = progress?.bytesDone ?? 0;
    const total = progress?.bytesTotal ?? 0;
    if (total <= 0) return 0;
    const pct = Math.round((done / total) * 100);
    if (progress?.jobState === "done") return 100;
    return Math.min(99, Math.max(0, pct));
  });
  let shownJobType = $derived(progress?.jobType ?? currentOp?.kind ?? null);
  let operationTitle = $derived.by(() => {
    if (shownJobType === "copy") return "Copia y verificación";
    if (shownJobType === "cleanup") return "Limpieza de cámara";
    switch (currentOp?.kind) {
      case "mount":
        return "Montando cámara";
      case "scan":
        return "Escaneando DCIM";
      case "eject":
        return "Expulsando volumen";
      case "library":
        return "Actualizando biblioteca";
      default:
        return "Preparando operación";
    }
  });
  let cancelLabel = $derived.by(() => {
    if (cancelPending || cancelRequested) return "Cancelando…";
    if (shownJobType === "cleanup" || currentOp?.kind === "cleanup") return "Cancelar limpieza";
    if (shownJobType === "copy" || currentOp?.kind === "copy") return "Cancelar copia";
    return "Cancelar";
  });
  let activeUsb = $derived<UsbLinkInfo | null>(
    progress?.usb ?? snap?.activeSource?.usb ?? null,
  );
  let logsFile = $derived(snap ? todayLogFile(snap.logsDir) : "");

  function applySnapshot(next: AppSnapshot) {
    snap = next;
    const scan = next.scan;
    if (!scan) {
      selected = [];
      return;
    }
    const selectable = new Set<number>();
    for (const capture of scan.captures) {
      for (const file of capture.files) {
        if (canSelect(file)) selectable.add(file.objectId);
      }
    }
    selected = selected.filter((id) => selectable.has(id));
  }

  async function refreshProgressOnly(generation: number) {
    try {
      const next = await invoke<ProgressView>("get_progress");
      if (generation === pollGeneration) progress = next;
    } catch {
      // El sondeo de progreso es best-effort; el resultado final manda.
    }
  }

  const volumePoller = createVolumePoller<RemovableVolume>({
    fetch: () => invoke<RemovableVolume[]>("list_volumes"),
    isPaused: () => working || Boolean(snap?.busy) || document.hidden,
    current: () => (snap ? { volumes: snap.volumes, error: snap.volumesError } : null),
    onVolumes: (volumes) => {
      if (snap) snap = { ...snap, volumes, volumesError: null };
    },
    onError: (message) => {
      // Un error pasajero de lsblk no debe hacer desaparecer la cámara ya listada.
      if (snap) snap = { ...snap, volumesError: message };
    },
    formatError,
  });

  async function refresh() {
    if (working) return;
    loading = true;
    uiError = null;
    try {
      applySnapshot(await invoke<AppSnapshot>("get_state"));
      progress = await invoke<ProgressView>("get_progress");
    } catch (err) {
      uiError = formatError(err);
    } finally {
      loading = false;
    }
  }

  async function runAction(action: () => Promise<AppSnapshot>, clearSelection = false) {
    if (working) return;
    working = true;
    uiError = null;
    notice = null;
    cancelPending = false;
    progress = null;
    const generation = ++pollGeneration;
    const timer = setInterval(() => {
      void refreshProgressOnly(generation);
    }, 200);
    void refreshProgressOnly(generation);
    try {
      const next = await action();
      applySnapshot(next);
      if (clearSelection) selected = [];
    } catch (err) {
      uiError = formatError(err);
      try {
        progress = await invoke<ProgressView>("get_progress");
        applySnapshot(await invoke<AppSnapshot>("get_state"));
      } catch {
        // Conservar el error original.
      }
    } finally {
      clearInterval(timer);
      pollGeneration++;
      try {
        progress = await invoke<ProgressView>("get_progress");
        applySnapshot(await invoke<AppSnapshot>("get_state"));
      } catch {
        // El snapshot anterior sigue siendo válido.
      }
      working = false;
      cancelPending = false;
    }
  }

  async function mountDevice(device: string) {
    selected = [];
    await runAction(() => invoke<AppSnapshot>("mount_and_scan", { device }));
  }

  async function chooseCameraFolder() {
    try {
      const chosen = await open({
        directory: true,
        multiple: false,
        title: "Elegir raíz del volumen o carpeta DCIM",
      });
      if (typeof chosen === "string") {
        selected = [];
        await runAction(() => invoke<AppSnapshot>("scan_folder", { path: chosen }));
      }
    } catch (err) {
      uiError = formatError(err);
    }
  }

  async function rescanActive() {
    const active = snap?.activeSource;
    if (!active) return;
    selected = [];
    if (active.device) {
      await runAction(() => invoke<AppSnapshot>("mount_and_scan", { device: active.device }));
    } else {
      await runAction(() => invoke<AppSnapshot>("scan_folder", { path: active.mountRoot }));
    }
  }

  async function chooseLibrary() {
    try {
      const chosen = await open({
        directory: true,
        multiple: false,
        title: "Elegir carpeta de biblioteca local",
        defaultPath: snap?.libraryRoot ?? snap?.suggestedLibraryRoot,
      });
      if (typeof chosen === "string") {
        await runAction(() => invoke<AppSnapshot>("set_library_root", { path: chosen }));
      }
    } catch (err) {
      uiError = formatError(err);
    }
  }

  async function useDefaultLibrary() {
    if (!snap) return;
    await runAction(() =>
      invoke<AppSnapshot>("set_library_root", { path: snap!.suggestedLibraryRoot }),
    );
  }

  async function copySelected() {
    if (selected.length === 0 || isBusy) return;
    await runAction(
      () => invoke<AppSnapshot>("copy_selected", { objectIds: [...selected] }),
      true,
    );
  }

  async function openCleanupModal() {
    if (isBusy || !snap) return;
    uiError = null;
    confirmCleanup = true;
    await tick();
    modalEl?.focus();
  }

  async function closeCleanupModal() {
    if (!confirmCleanup) return;
    confirmCleanup = false;
    await tick();
    cleanupTriggerButton?.focus();
  }

  async function cleanupCamera() {
    if (isBusy) return;
    confirmCleanup = false;
    await runAction(() => invoke<AppSnapshot>("run_cleanup"));
  }

  async function ejectVolume() {
    await runAction(() => invoke<AppSnapshot>("eject_volume"));
  }

  async function cancelOperation() {
    const operation = currentOp;
    if (!operation || !operation.cancelable || cancelPending || cancelRequested) return;
    cancelPending = true;
    uiError = null;
    try {
      const response = await invoke<CancelResponse>("cancel_operation", {
        token: operation.token,
      });
      notice = response.message;
      if (!response.accepted) {
        await refreshProgressOnly(pollGeneration);
        try {
          applySnapshot(await invoke<AppSnapshot>("get_state"));
        } catch {
          // El aviso neutro ya explica que la operación terminó.
        }
      }
    } catch (err) {
      uiError = formatError(err);
    } finally {
      cancelPending = false;
    }
  }

  function handleWindowKeydown(event: KeyboardEvent) {
    if (event.key === "Escape" && confirmCleanup) {
      event.preventDefault();
      void closeCleanupModal();
    }
  }

  function handleModalKeydown(event: KeyboardEvent) {
    if (event.key !== "Tab" || !modalEl) return;
    const focusable = Array.from(
      modalEl.querySelectorAll<HTMLElement>(
        'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
      ),
    );
    if (focusable.length === 0) return;
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (event.shiftKey && (document.activeElement === first || document.activeElement === modalEl)) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  }

  function attachIndeterminate(partial: boolean) {
    return (node: HTMLInputElement) => {
      node.indeterminate = partial;
    };
  }

  function canSelect(file: ScannedFile): boolean {
    return (
      file.copyable &&
      file.state === "present" &&
      !file.blocked &&
      !(file.tag && file.backedUp)
    );
  }

  function isSelected(id: number): boolean {
    return selected.includes(id);
  }

  function toggle(id: number) {
    if (isBusy) return;
    selected = isSelected(id) ? selected.filter((value) => value !== id) : [...selected, id];
  }

  function selectAll() {
    if (isBusy) return;
    selected = [...selectableIds];
  }

  function clearSelection() {
    selected = [];
  }

  function captureSelectable(capture: ScannedCapture): ScannedFile[] {
    return capture.files.filter(canSelect);
  }

  function captureAllSelected(capture: ScannedCapture): boolean {
    const files = captureSelectable(capture);
    return files.length > 0 && files.every((file) => isSelected(file.objectId));
  }

  function capturePartial(capture: ScannedCapture): boolean {
    const files = captureSelectable(capture);
    const count = files.filter((file) => isSelected(file.objectId)).length;
    return count > 0 && count < files.length;
  }

  function toggleCapture(capture: ScannedCapture) {
    if (isBusy) return;
    const files = captureSelectable(capture);
    if (files.length === 0) return;
    const ids = files.map((file) => file.objectId);
    if (captureAllSelected(capture)) {
      selected = selected.filter((id) => !ids.includes(id));
    } else {
      selected = [...new Set([...selected, ...ids])];
    }
  }

  function formatError(err: unknown): string {
    if (typeof err === "string") return err;
    if (err instanceof Error) return err.message;
    try {
      return JSON.stringify(err);
    } catch {
      return String(err);
    }
  }

  function fmtBytes(value: number | null | undefined): string {
    if (value === null || value === undefined || Number.isNaN(value)) return "—";
    if (value < 1024) return `${value} B`;
    const units = ["KiB", "MiB", "GiB", "TiB"];
    let amount = value;
    let unit = -1;
    do {
      amount /= 1024;
      unit += 1;
    } while (amount >= 1024 && unit < units.length - 1);
    return `${amount.toFixed(2)} ${units[unit]}`;
  }

  function fmtSpeed(bps: number | null | undefined): string {
    if (bps === null || bps === undefined || bps <= 0) return "—";
    return `${fmtBytes(Math.round(bps))}/s`;
  }

  function fmtEta(ms: number | null | undefined): string {
    if (ms === null || ms === undefined) return "—";
    if (ms < 1000) return "menos de 1 s";
    const total = Math.round(ms / 1000);
    if (total < 60) return `${total} s`;
    const minutes = Math.floor(total / 60);
    const seconds = total % 60;
    return `${minutes} min ${seconds.toString().padStart(2, "0")} s`;
  }

  function fmtDuration(ms: number | null | undefined): string {
    if (ms === null || ms === undefined) return "—";
    if (ms < 1000) return `${ms} ms`;
    if (ms < 60_000) return `${(ms / 1000).toFixed(2)} s`;
    const minutes = Math.floor(ms / 60_000);
    const seconds = Math.floor((ms % 60_000) / 1000);
    return `${minutes} min ${seconds.toString().padStart(2, "0")} s`;
  }

  function fmtDateTime(value: string | null | undefined): string {
    if (!value) return "—";
    return value.replace("T", " ").slice(0, 19);
  }

  function dateHeading(date: string): string {
    if (!/^\d{4}-\d{2}-\d{2}$/.test(date)) return "Sin fecha";
    const parsed = new Date(`${date}T12:00:00`);
    if (Number.isNaN(parsed.getTime())) return date;
    try {
      const formatted = new Intl.DateTimeFormat("es-AR", {
        weekday: "long",
        day: "numeric",
        month: "long",
        year: "numeric",
      }).format(parsed);
      return formatted.charAt(0).toUpperCase() + formatted.slice(1);
    } catch {
      return date;
    }
  }

  function timeOf(capturedAt: string): string {
    const match = /T(\d{2}:\d{2})/.exec(capturedAt);
    return match ? match[1] : "";
  }

  function todayLogFile(dir: string): string {
    const now = new Date();
    const y = now.getFullYear();
    const m = String(now.getMonth() + 1).padStart(2, "0");
    const d = String(now.getDate()).padStart(2, "0");
    return `${dir}/${y}-${m}-${d}.jsonl`;
  }

  function kindLabel(kind: string): string {
    switch (kind) {
      case "jpeg":
        return "JPG";
      case "dng":
        return "DNG";
      case "mp4":
        return "MP4";
      case "lrf":
        return "LRF";
      default:
        return kind.toUpperCase();
    }
  }

  function captureKindLabel(kind: string): string {
    switch (kind) {
      case "photo":
        return "Foto";
      case "video":
        return "Video";
      case "panorama":
        return "Panorama";
      default:
        return kind;
    }
  }

  function volumeName(label: string | null, name: string): string {
    return label || name;
  }

  function statusLabel(state: string): string {
    switch (state) {
      case "queued":
        return "en cola";
      case "running":
        return "en curso";
      case "done":
        return "terminado";
      case "failed":
        return "falló";
      case "cancelled":
        return "cancelado";
      case "blocked":
        return "bloqueado";
      case "paused":
        return "pausado";
      default:
        return state;
    }
  }

  function jobSpanishState(state: string): string {
    switch (state) {
      case "done":
        return "terminada";
      case "failed":
        return "con errores";
      case "cancelled":
        return "cancelada";
      case "running":
        return "en curso";
      case "queued":
        return "en cola";
      default:
        return state;
    }
  }

  function reportTitle(kind: string): string {
    switch (kind) {
      case "copy":
        return "Copia";
      case "cleanup":
        return "Limpieza";
      case "mount":
        return "Cámara";
      case "scan":
        return "Escaneo";
      case "eject":
        return "Expulsión";
      case "library":
        return "Biblioteca";
      default:
        return "Estado";
    }
  }

  function jobTitle(type: string): string {
    switch (type) {
      case "copy":
        return "Copia";
      case "cleanup":
        return "Limpieza";
      default:
        return type;
    }
  }

  function jobProgress(job: JobView): number {
    if (job.state === "queued") return 0;
    let done = 0;
    let total = 0;
    for (const item of job.items) {
      done += Math.max(0, item.bytesDone);
      total += Math.max(0, item.totalBytes);
    }
    if (job.state === "done") return 100;
    if (total <= 0) return 0;
    return Math.min(99, Math.round((done / total) * 100));
  }

  function jobDetail(job: JobView): string {
    const states = new Map<string, number>();
    for (const item of job.items) {
      states.set(item.state, (states.get(item.state) ?? 0) + 1);
    }
    const parts = [...states.entries()].map(([state, count]) => `${count} ${statusLabel(state)}`);
    return parts.length > 0 ? parts.join(" · ") : "sin ítems";
  }

  function resultSummary(job: JobView): string {
    const result = job.result as (Partial<CopyOutcome> & Partial<CleanupOutcome>) | null;
    if (!result || typeof result !== "object") return "";
    if (typeof result.copied === "number" || typeof result.tagsAssigned === "number") {
      return `${result.copied ?? 0} copiados · ${result.reused ?? 0} reutilizados · ${result.failed ?? 0} fallidos · ${result.tagsAssigned ?? 0} tags`;
    }
    if (typeof result.deleted === "number") {
      return `${result.deleted} borrados · ${result.blocked ?? 0} bloqueados · ${fmtBytes(result.freedBytes ?? 0)} liberados`;
    }
    return "";
  }

  function eventTitle(event: EventView): string {
    switch (event.kind) {
      case "tag_assigned":
        return "Tag secure-delete asignado por el sistema";
      case "copy_verified":
        return "Copia local verificada";
      case "copy_failed":
        return "Copia fallida";
      case "copy_job_finished":
        return "Copia terminada";
      case "cleanup_deleted":
        return "Archivo borrado de la cámara";
      case "cleanup_blocked":
        return "Limpieza bloqueada";
      case "cleanup_failed":
        return "Limpieza fallida";
      case "cleanup_already_absent":
        return "Archivo ya ausente en cámara";
      case "cleanup_job_finished":
        return "Limpieza terminada";
      case "cancel_requested":
        return "Cancelación solicitada";
      case "cancel_acknowledged":
        return "Cancelación atendida";
      case "scan_finished":
        return "Escaneo terminado";
      default:
        return event.kind;
    }
  }

  function eventHint(event: EventView): string {
    const detail = event.detail;
    if (!detail || typeof detail !== "object") return "";
    const record = detail as Record<string, unknown>;
    const parts: string[] = [];
    if (typeof record.relPath === "string") parts.push(record.relPath);
    if (typeof record.reason === "string") parts.push(record.reason);
    if (typeof record.error === "string") parts.push(record.error);
    if (typeof record.captures === "number" && typeof record.files === "number") {
      parts.push(`${record.captures} capturas, ${record.files} archivos`);
    }
    if (typeof record.latencyMs === "number") parts.push(`respuesta en ${record.latencyMs} ms`);
    return parts.join(" · ");
  }

  function jobStateClass(state: string): string {
    switch (state) {
      case "done":
        return "ok";
      case "failed":
      case "blocked":
        return "danger";
      case "running":
        return "info";
      case "cancelled":
        return "warning";
      default:
        return "neutral";
    }
  }

  function countEntries(counts: Record<string, number> | undefined): string[] {
    if (!counts) return [];
    const labels: Record<string, string> = {
      copied: "copiados",
      reused: "reutilizados",
      skipped: "omitidos",
      failed: "fallidos",
      cancelled: "cancelados",
      deleted: "borrados",
      alreadyAbsent: "ya ausentes",
      blocked: "bloqueados",
    };
    return Object.entries(counts)
      .filter(([, value]) => value > 0)
      .map(([key, value]) => `${value} ${labels[key] ?? key}`);
  }

  function usbLabel(usb: UsbLinkInfo | null | undefined, long = false): string {
    if (!usb) return "Sin enlace USB (carpeta local)";
    const speed = usb.speedMbps;
    let generation = "USB";
    if (speed !== null) {
      if (speed <= 480) generation = "USB 2.0";
      else if (speed <= 5000) generation = "USB 3.0";
      else if (speed <= 10000) generation = "USB 3.1";
      else generation = "USB 3.2";
    } else if (usb.version) {
      generation = `USB ${usb.version}`;
    }
    const speedText =
      speed === null
        ? ""
        : speed >= 1000
          ? ` · ${(speed / 1000).toFixed(0)} Gb/s`
          : ` · ${speed % 1 === 0 ? speed.toFixed(0) : speed.toFixed(1)} Mb/s`;
    if (long) {
      return `${generation}${speedText}${usb.version ? ` · versión ${usb.version}` : ""}${usb.product ? ` · ${usb.product}` : ""}`;
    }
    return `${generation}${speedText}`;
  }

  function usbIsSlow(usb: UsbLinkInfo | null | undefined): boolean {
    return Boolean(usb && usb.speedMbps !== null && usb.speedMbps <= 480);
  }

  function openPerformance() {
    activityTab = "rendimiento";
  }

  onMount(() => {
    void refresh();
    // La cámara puede tardar unos segundos en exponer el volumen tras conectarse.
    const timer = setInterval(() => {
      void volumePoller.poll();
    }, 2000);
    return () => clearInterval(timer);
  });
</script>

<svelte:head>
  <title>DJI Data Manager</title>
</svelte:head>

<svelte:window onkeydown={handleWindowKeydown} />

<div class="app">
  <header class="masthead">
    <div class="brand">
      <span class="brand-glyph" aria-hidden="true"></span>
      <div class="brand-text">
        <h1>DJI Data Manager</h1>
        <p>Osmo Pocket 4 · todo queda en tu equipo</p>
      </div>
    </div>
    {#if snap}
      <div class="library-bar" title={snap.dbPath}>
        <span class="library-bar-label">Biblioteca local</span>
        <code>{snap.libraryRoot ?? "sin configurar"}</code>
      </div>
      <div class="masthead-actions">
        <button type="button" class="btn btn-quiet" disabled={isBusy} onclick={chooseLibrary}>
          Cambiar carpeta…
        </button>
        <button type="button" class="btn btn-quiet" disabled={isBusy} onclick={useDefaultLibrary}>
          Predeterminada
        </button>
        <button type="button" class="btn btn-outline" disabled={isBusy || loading} onclick={refresh}>
          {loading ? "Actualizando…" : "Actualizar"}
        </button>
      </div>
    {/if}
  </header>

  {#if !snap}
    <div class="loading-state">Cargando catálogo…</div>
  {:else}
    <section class="dock {isBusy ? 'dock-busy' : 'dock-idle'}" data-testid="dock" aria-label="Transferencia">
      {#if isBusy}
        <div class="dock-running">
          <div class="dock-running-head">
            <span class="dock-kicker">
              <span class="dock-pulse" aria-hidden="true"></span>
              {operationTitle}
              {#if progress?.jobId !== null && progress?.jobId !== undefined}
                <span class="dock-job-id">#{progress.jobId}</span>
              {/if}
            </span>
            {#if activeUsb}
              <span class="usb-chip {usbIsSlow(activeUsb) ? 'usb-chip-slow' : ''}" title={usbLabel(activeUsb, true)}>
                {usbLabel(activeUsb)}
              </span>
            {/if}
          </div>
          <div class="dock-running-grid">
            <div class="dock-percent" aria-live="polite">{dockPercent}<span>%</span></div>
            <div class="dock-progress">
              <div class="dock-progress-top">
                <span>{fmtBytes(progress?.bytesDone ?? 0)} de {fmtBytes(progress?.bytesTotal ?? 0)}</span>
                <span>{progress?.speedBps ? fmtSpeed(progress.speedBps) : "Midiendo velocidad…"}</span>
                <span>Restan {progress?.etaMs !== null && progress?.etaMs !== undefined ? fmtEta(progress.etaMs) : "—"}</span>
              </div>
              <div
                class="progress-track"
                role="progressbar"
                aria-label="Progreso de la operación"
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow={dockPercent}
              >
                <div class="progress-fill" style={`width:${dockPercent}%`}></div>
              </div>
            </div>
            <button
              type="button"
              class="cancel-button"
              data-testid="cancel-operation"
              disabled={!canCancel}
              title={!currentOp?.cancelable
                ? "Montar, escanear y expulsar no se pueden cancelar"
                : cancelRequested
                  ? "Cancelación ya solicitada"
                  : "Se detiene al cerrar el bloque actual"}
              onclick={cancelOperation}
            >
              {cancelLabel}
            </button>
          </div>
          {#if cancelRequested}
            <p class="dock-note dock-note-cancel">
              Cancelación solicitada. Se detendrá al cerrar el bloque actual; si un archivo ya se publicó, se termina de verificar y registrar.
            </p>
          {:else if currentOp && !currentOp.cancelable}
            <p class="dock-note">
              Esta etapa no se puede cancelar; el botón se habilita durante la copia o la limpieza.
            </p>
          {:else if usbIsSlow(activeUsb)}
            <p class="dock-note">
              El enlace USB 2.0 (480 Mb/s) limita la copia a unos 36 MiB/s. Para más velocidad hace falta cable y puerto USB 3.1.
            </p>
          {/if}
        </div>
      {:else}
        <div class="dock-idle-grid">
          <div class="dock-metric">
            <span class="dock-metric-label">Liberado en cámara</span>
            <strong data-testid="stat-freed">{fmtBytes(snap.stats.freedBytes)}</strong>
            <small>borrado verificado</small>
          </div>
          <div class="dock-metric {snap.stats.taggedPending > 0 ? 'dock-metric-pending' : ''}">
            <span class="dock-metric-label">Pendientes de limpiar</span>
            <strong data-testid="stat-pending">{snap.stats.taggedPending}</strong>
            <small>tags secure-delete en cámara</small>
          </div>
          <div class="dock-metric">
            <span class="dock-metric-label">Biblioteca verificada</span>
            <strong data-testid="stat-library">{fmtBytes(snap.stats.libraryBytes)}</strong>
            <small>{snap.stats.libraryObjects} archivos · {snap.stats.libraryMedia} contenidos</small>
          </div>
          <div class="dock-idle-action">
            {#if snap.report}
              <p class="dock-report" data-testid="dock-report">
                <span class="visually-hidden">{reportTitle(snap.report.kind)}:</span>
                {snap.report.message}
              </p>
            {/if}
            <div class="dock-idle-buttons">
              {#if snap.stats.taggedPending > 0}
                <button
                  type="button"
                  class="btn btn-warning"
                  bind:this={cleanupTriggerButton}
                  onclick={openCleanupModal}
                >
                  Limpiar cámara ({snap.stats.taggedPending} pendientes)
                </button>
              {/if}
              {#if activeUsb}
                <span class="usb-chip usb-chip-dark {usbIsSlow(activeUsb) ? 'usb-chip-slow' : ''}" title={usbLabel(activeUsb, true)}>
                  {usbLabel(activeUsb)}
                </span>
              {/if}
            </div>
          </div>
        </div>
      {/if}
    </section>

    {#if uiError}
      <div class="banner banner-error" role="alert">
        <span>{uiError}</span>
        <button type="button" class="banner-close" onclick={() => (uiError = null)}>Cerrar</button>
      </div>
    {/if}
    {#if notice}
      <div class="banner banner-notice" role="status">
        <span>{notice}</span>
        <button type="button" class="banner-close" onclick={() => (notice = null)}>Cerrar</button>
      </div>
    {/if}

    <main class="workspace">
      <section class="panel camera-panel" aria-labelledby="camera-title">
        <div class="panel-head camera-head">
          <div>
            <p class="section-kicker">Origen</p>
            <h2 id="camera-title">Cámara</h2>
          </div>
          {#if snap.activeSource}
            <div class="chip-row">
              <span class="chip">{snap.activeSource.isFolder ? "Carpeta" : snap.activeSource.device}</span>
              <span class="chip {snap.activeSource.readOnly ? 'chip-ro' : 'chip-rw'}">
                {snap.activeSource.readOnly ? "Solo lectura" : "Con escritura"}
              </span>
              {#if snap.activeSource.usb}
                <span class="chip {usbIsSlow(snap.activeSource.usb) ? 'chip-warn' : ''}" title={usbLabel(snap.activeSource.usb, true)}>
                  {usbLabel(snap.activeSource.usb)}
                </span>
              {/if}
            </div>
          {/if}
        </div>

        {#if !snap.activeSource}
          <div class="camera-empty">
            <div class="camera-empty-copy">
              <p class="lead">
                Conectá la Pocket 4 por USB o elegí una carpeta con estructura <code>DCIM</code> para empezar a ordenar.
              </p>
              <p class="hint">
                La app monta en solo lectura para escanear y copiar. Solo pide escritura cuando confirmás una limpieza de archivos ya marcados por el sistema.
              </p>
            </div>

            <div class="volume-section">
              <h3>Volúmenes USB removibles detectados</h3>
              {#if snap.volumesError}
                <p class="text-warn">No se pudieron listar volúmenes: {snap.volumesError}</p>
              {/if}
              {#if snap.volumes.length === 0}
                <p class="muted">
                  No hay volúmenes removibles disponibles. Conectá la cámara o usá el lector SD con la carpeta.
                </p>
              {/if}
              <div class="volume-list">
                {#each snap.volumes as volume (volume.device)}
                  <article class="volume-row">
                    <div class="volume-main">
                      <strong>{volumeName(volume.label, volume.name)}</strong>
                      <code>{volume.device}</code>
                      <span class="muted small">
                        {fmtBytes(volume.sizeBytes)} · {volume.fsType ?? "sin filesystem"} · UUID {volume.uuid ?? "—"}
                        {#if volume.mountPoints.length > 0}
                          · montado en <code>{volume.mountPoints[0]}</code>
                        {/if}
                      </span>
                    </div>
                    <button
                      type="button"
                      class="btn btn-primary"
                      disabled={isBusy}
                      onclick={() => mountDevice(volume.device)}
                    >
                      Montar y escanear
                    </button>
                  </article>
                {/each}
              </div>
            </div>

            <div class="folder-fallback">
              <div>
                <strong>¿Ya está montada o usás lector SD?</strong>
                <p class="hint">Elegí la raíz del volumen o la carpeta DCIM. Se toma la identidad por ruta y la limpieza también revalida esa ruta.</p>
              </div>
              <button type="button" class="btn btn-outline" disabled={isBusy} onclick={chooseCameraFolder}>
                Elegir carpeta de la cámara…
              </button>
            </div>
          </div>
        {:else}
          <div class="source-bar">
            <div class="source-main">
              <strong>{snap.activeSource.label ?? "Fuente activa"}</strong>
              <span class="mono small">{snap.activeSource.identity}</span>
              <span class="mono tiny source-path" title={snap.activeSource.mountRoot}>{snap.activeSource.mountRoot}</span>
            </div>
            <div class="source-actions">
              <button type="button" class="btn btn-quiet btn-small" disabled={isBusy} onclick={rescanActive}>
                Reescanear
              </button>
              <button type="button" class="btn btn-quiet btn-small" disabled={isBusy} onclick={chooseCameraFolder}>
                Cambiar fuente…
              </button>
              <button type="button" class="btn btn-danger-quiet btn-small" disabled={isBusy} onclick={ejectVolume}>
                {snap.activeSource.isFolder ? "Cerrar carpeta" : "Expulsar"}
              </button>
            </div>
          </div>

          {#if snap.scan}
            <div class="selection-bar">
              <span class="selection-count">
                <strong>{selected.length}</strong>
                {selected.length === 1 ? "seleccionado" : "seleccionados"}
                {#if selected.length > 0}
                  <span class="muted"> · {fmtBytes(selectedBytes)}</span>
                {/if}
              </span>
              <div class="selection-actions">
                <button
                  type="button"
                  class="btn btn-quiet btn-small"
                  disabled={isBusy || selectableIds.length === 0}
                  onclick={selectAll}
                >
                  Seleccionar todo ({selectableIds.length})
                </button>
                <button
                  type="button"
                  class="btn btn-quiet btn-small"
                  disabled={isBusy || selected.length === 0}
                  onclick={clearSelection}
                >
                  Limpiar selección
                </button>
              </div>
            </div>

            <div class="camera-scroll">
              {#if snap.scan.captures.length === 0}
                <div class="empty-state">
                  <p>No hay archivos reconocidos en DCIM.</p>
                  <p class="muted small">{snap.scan.ignoredFiles} archivos ignorados. MISC y la raíz del volumen nunca se tocan.</p>
                </div>
              {/if}
              <div class="capture-list">
                {#each groupedCaptures as group (group.date)}
                  <div class="day-group">
                    <h3 class="day-heading">
                      <span>{group.label}</span>
                      <span class="day-count">{group.captures.length} {group.captures.length === 1 ? "captura" : "capturas"}</span>
                    </h3>
                    {#each group.captures as capture (capture.captureKey)}
                      <article class="capture {captureAllSelected(capture) ? 'capture-selected' : ''}">
                        <div class="capture-head">
                          {#if captureSelectable(capture).length > 0}
                            <input
                              type="checkbox"
                              class="capture-check"
                              checked={captureAllSelected(capture)}
                              {@attach attachIndeterminate(capturePartial(capture))}
                              disabled={isBusy}
                              onchange={() => toggleCapture(capture)}
                              aria-label={`Seleccionar captura ${capture.name}`}
                            />
                          {:else}
                            <span class="checkbox-placeholder" aria-hidden="true"></span>
                          {/if}
                          <span class="kind-badge">{captureKindLabel(capture.captureKind)}</span>
                          <strong class="capture-name">{capture.name}</strong>
                          <span class="capture-time mono">{timeOf(capture.capturedAt)}</span>
                        </div>
                        {#each capture.files as file (file.objectId)}
                          <div class="file-row {isSelected(file.objectId) ? 'file-selected' : ''}">
                            {#if canSelect(file)}
                              <input
                                type="checkbox"
                                checked={isSelected(file.objectId)}
                                disabled={isBusy}
                                onchange={() => toggle(file.objectId)}
                                aria-label={`Seleccionar ${file.relPath}`}
                              />
                            {:else}
                              <span class="checkbox-placeholder" aria-hidden="true"></span>
                            {/if}
                            <div class="file-main">
                              <div class="file-title">
                                <span class="ext ext-{file.kind}">{kindLabel(file.kind)}</span>
                                <span class="file-name mono" title={file.relPath}>{file.name}</span>
                                <span class="file-size mono">{fmtBytes(file.sizeBytes)}</span>
                              </div>
                              <div class="badge-row">
                                {#if file.isProxy}
                                  <span class="badge badge-neutral">proxy LRF · no se copia</span>
                                {/if}
                                {#if file.backedUp}
                                  <span class="badge badge-ok">copia local verificada</span>
                                {/if}
                                {#if file.tag}
                                  <span
                                    class="badge badge-tag"
                                    title={`Asignado por ${file.tag.assignedBy} el ${fmtDateTime(file.tag.assignedAt)} · motivo: ${file.tag.reason}. Solo lectura: lo asigna el sistema al verificar.`}
                                  >
                                    secure-delete · {file.tag.reason === "companion_mp4_verified"
                                      ? "LRF de MP4 verificado"
                                      : "copia verificada"}
                                  </span>
                                {/if}
                                {#if file.blocked}
                                  <span class="badge badge-danger" title={file.blocked}>bloqueado: {file.blocked}</span>
                                {/if}
                                {#if file.state !== "present"}
                                  <span class="badge badge-neutral">estado: {file.state}</span>
                                {/if}
                                {#if file.copyable && !file.backedUp && !file.blocked}
                                  <span class="badge badge-ghost">original pendiente</span>
                                {/if}
                              </div>
                            </div>
                          </div>
                        {/each}
                      </article>
                    {/each}
                  </div>
                {/each}
              </div>
              {#if snap.scan.ignoredFiles > 0}
                <p class="ignored-note">
                  Se ignoraron {snap.scan.ignoredFiles} archivos no reconocidos dentro de DCIM. MISC y la raíz del volumen nunca se escanean, copian ni borran.
                </p>
              {/if}
            </div>

            <footer class="copy-footer">
              <div class="copy-footer-text">
                <strong>{selected.length === 1 ? "1 original listo" : `${selected.length} originales listos`} · {fmtBytes(selectedBytes)}</strong>
                <p class="hint">
                  {#if snap.activeSource.readOnly}
                    Se copia y verifica; la limpieza queda pendiente hasta que uses “Limpiar cámara”.
                  {:else}
                    Al verificar cada original se marca <code>secure-delete</code> en la copia de cámara y se intenta limpiar. Nunca se borra sin tag y respaldo local revalidado.
                  {/if}
                </p>
              </div>
              <button
                type="button"
                class="btn btn-primary btn-large"
                disabled={isBusy || selected.length === 0}
                onclick={copySelected}
              >
                {snap.activeSource.readOnly
                  ? `Copiar y verificar (${selected.length})`
                  : `Copiar, verificar y limpiar (${selected.length})`}
              </button>
            </footer>
          {:else}
            <div class="empty-state">
              <p>La fuente está conectada pero falta reescanearla.</p>
            </div>
          {/if}
        {/if}
      </section>

      <section class="panel right-panel">
        <div class="right-tabs" role="tablist" aria-label="Contenido de la biblioteca y actividad">
          <button
            type="button"
            role="tab"
            id="tab-biblioteca"
            aria-selected={activeTab === "biblioteca"}
            aria-controls="panel-biblioteca"
            class="right-tab {activeTab === 'biblioteca' ? 'is-active' : ''}"
            onclick={() => (activeTab = "biblioteca")}
          >
            Biblioteca
            <span class="tab-count">{snap.stats.libraryObjects}</span>
          </button>
          <button
            type="button"
            role="tab"
            id="tab-actividad"
            aria-selected={activeTab === "actividad"}
            aria-controls="panel-actividad"
            class="right-tab {activeTab === 'actividad' ? 'is-active' : ''}"
            onclick={() => (activeTab = "actividad")}
          >
            Actividad
          </button>
        </div>

        {#if activeTab === "biblioteca"}
          <div class="right-body" id="panel-biblioteca" role="tabpanel" aria-labelledby="tab-biblioteca">
            <div class="section-heading">
              <div>
                <p class="section-kicker">Copias verificadas</p>
                <h2>Biblioteca local</h2>
              </div>
              <span class="count-note">{filteredLibrary.length} de {snap.library.length}</span>
            </div>
            <p class="hint">
              En MVP1 el PC no se libera: las copias locales quedan verificadas acá. El borrado del equipo llegará en MVP2, recién con respaldo de Google Photos confirmado.
            </p>
            <div class="library-tools">
              <label class="search-field">
                <span class="visually-hidden">Buscar en la biblioteca</span>
                <input
                  type="search"
                  placeholder="Buscar por nombre, fecha, ruta o hash"
                  bind:value={query}
                  oninput={() => (libraryLimit = 40)}
                />
              </label>
              <div class="filter-group" role="group" aria-label="Filtrar por tipo">
                {#each [["all", "Todos"], ["jpeg", "JPG"], ["dng", "DNG"], ["mp4", "MP4"]] as [value, label] (value)}
                  <button
                    type="button"
                    class="filter-chip {kindFilter === value ? 'is-active' : ''}"
                    aria-pressed={kindFilter === value}
                    onclick={() => {
                      kindFilter = value;
                      libraryLimit = 40;
                    }}
                  >
                    {label}
                  </button>
                {/each}
              </div>
            </div>

            {#if snap.library.length === 0}
              <div class="empty-state">
                <p>Todavía no hay copias locales verificadas.</p>
                <p class="muted small">Elegí originales en la cámara y copiá para verlos acá.</p>
              </div>
            {:else if filteredLibrary.length === 0}
              <div class="empty-state">
                <p>Ningún archivo coincide con el filtro.</p>
                <button type="button" class="btn btn-quiet btn-small" onclick={() => { query = ""; kindFilter = "all"; }}>
                  Limpiar filtros
                </button>
              </div>
            {/if}

            <div class="library-list">
              {#each pagedLibrary as item (item.objectId)}
                <div class="library-item">
                  <div class="lib-head">
                    <span class="ext ext-{item.kind}">{kindLabel(item.kind)}</span>
                    <strong title={item.originalName}>{item.originalName}</strong>
                    <span class="file-size mono">{fmtBytes(item.sizeBytes)}</span>
                  </div>
                  <div class="lib-meta">
                    <span>{item.captureDate ?? "—"}</span>
                    {#if item.captureKind}<span>{captureKindLabel(item.captureKind)}</span>{/if}
                    <span>verificado {fmtDateTime(item.verifiedAt)}</span>
                  </div>
                  <div class="lib-path mono tiny" title={item.absolutePath}>{item.relPath}</div>
                  <div class="lib-hash tiny">BLAKE3 <span class="mono">{item.blake3.slice(0, 16)}…</span></div>
                </div>
              {/each}
            </div>
            {#if filteredLibrary.length > pagedLibrary.length}
              <button type="button" class="btn btn-outline show-more" onclick={() => (libraryLimit += 40)}>
                Mostrar {Math.min(40, filteredLibrary.length - pagedLibrary.length)} más
              </button>
            {/if}
          </div>
        {:else}
          <div class="right-body" id="panel-actividad" role="tabpanel" aria-labelledby="tab-actividad">
            <div class="section-heading">
              <div>
                <p class="section-kicker">Registro y rendimiento</p>
                <h2>Actividad</h2>
              </div>
              <div class="subtabs" role="tablist" aria-label="Vista de actividad">
                <button
                  type="button"
                  role="tab"
                  aria-selected={activityTab === "resumen"}
                  class="subtab {activityTab === 'resumen' ? 'is-active' : ''}"
                  onclick={() => (activityTab = "resumen")}
                >
                  Resumen
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={activityTab === "rendimiento"}
                  class="subtab {activityTab === 'rendimiento' ? 'is-active' : ''}"
                  onclick={() => (activityTab = "rendimiento")}
                >
                  Rendimiento
                </button>
              </div>
            </div>

            {#if activityTab === "resumen"}
              {#if snap.report}
                <div class="report-card">
                  <p>{snap.report.message}</p>
                  {#if snap.report.cleanupError}
                    <p class="text-danger small">Limpieza automática: {snap.report.cleanupError}</p>
                  {/if}
                </div>
              {/if}

              <div class="summary-strip">
                <div>
                  <span class="mini-label">Tags secure-delete totales</span>
                  <strong>{snap.stats.taggedTotal}</strong>
                  <small>asignados solo por el sistema</small>
                </div>
                <div>
                  <span class="mini-label">Último job</span>
                  {#if snap.jobs[0]}
                    <strong>{jobTitle(snap.jobs[0].type)} #{snap.jobs[0].id}</strong>
                    <small>{jobSpanishState(snap.jobs[0].state)} · {fmtDateTime(snap.jobs[0].finishedAt ?? snap.jobs[0].startedAt ?? snap.jobs[0].createdAt)}</small>
                  {:else}
                    <strong>—</strong>
                    <small>sin jobs todavía</small>
                  {/if}
                </div>
              </div>

              <div class="activity-section">
                <div class="activity-section-head">
                  <h3>Jobs recientes</h3>
                  {#if perfJobs.length > 0}
                    <button type="button" class="btn btn-quiet btn-small" onclick={openPerformance}>
                      Ver rendimiento de la última copia
                    </button>
                  {/if}
                </div>
                {#if snap.jobs.length === 0}
                  <p class="muted small">Sin jobs todavía.</p>
                {/if}
                <div class="job-list">
                  {#each snap.jobs.slice(0, 8) as job (job.id)}
                    <div class="job-row">
                      <div class="job-head">
                        <span class="state-chip state-{jobStateClass(job.state)}">{jobSpanishState(job.state)}</span>
                        <strong>{jobTitle(job.type)} #{job.id}</strong>
                        <span class="muted small">{jobDetail(job)}</span>
                      </div>
                      <div class="thin-progress">
                        <div class="thin-progress-fill {job.state === 'failed' || job.state === 'cancelled' ? 'is-warn' : ''}" style={`width:${jobProgress(job)}%`}></div>
                      </div>
                      <div class="job-meta tiny">
                        <span>{fmtDateTime(job.finishedAt ?? job.startedAt ?? job.createdAt)}</span>
                        {#if resultSummary(job)}<span>{resultSummary(job)}</span>{/if}
                      </div>
                      {#if job.error}
                        <div class="tiny text-danger">{job.error}</div>
                      {/if}
                    </div>
                  {/each}
                </div>
              </div>

              <div class="activity-section">
                <h3>Eventos</h3>
                {#if snap.events.length === 0}
                  <p class="muted small">Sin eventos todavía.</p>
                {/if}
                <div class="event-list">
                  {#each snap.events.slice(0, 14) as event (event.id)}
                    <div class="event-row" title={event.detail ? JSON.stringify(event.detail) : ""}>
                      <div class="event-main">
                        <span class="event-title">{eventTitle(event)}</span>
                        {#if eventHint(event)}<span class="event-hint small">{eventHint(event)}</span>{/if}
                      </div>
                      <span class="event-meta tiny">
                        {#if event.bytes}<span class="mono">{fmtBytes(event.bytes)}</span>{/if}
                        <span>{fmtDateTime(event.at)}</span>
                      </span>
                    </div>
                  {/each}
                </div>
              </div>
            {:else}
              <div class="perf-panel" data-testid="perf-panel">
                {#if !perfJob || !perfMetrics}
                  <div class="empty-state">
                    <p>Todavía no hay métricas de rendimiento.</p>
                    <p class="muted small">Cuando termine una copia o limpieza vas a ver fases, velocidad, enlace USB e ítems lentos.</p>
                  </div>
                {:else}
                  <div class="perf-head">
                    <div>
                      <span class="section-kicker">Último trabajo medido</span>
                      <h3>{jobTitle(perfJob.type)} #{perfJob.id} <span class="state-chip state-{jobStateClass(perfJob.state)}">{jobSpanishState(perfJob.state)}</span></h3>
                    </div>
                    {#if perfJobs.length > 1}
                      <label class="perf-select">
                        <span class="visually-hidden">Elegir job</span>
                        <select
                          value={perfJob.id}
                          onchange={(event) => (selectedPerfJobId = Number((event.currentTarget as HTMLSelectElement).value))}
                        >
                          {#each perfJobs as job (job.id)}
                            <option value={job.id}>{jobTitle(job.type)} #{job.id} · {jobSpanishState(job.state)}</option>
                          {/each}
                        </select>
                      </label>
                    {/if}
                  </div>

                  <div class="perf-hero">
                    <div class="perf-figure">
                      <strong>{fmtDuration(perfMetrics.elapsedMs)}</strong>
                      <span>tiempo total</span>
                    </div>
                    <div class="perf-figure">
                      <strong>{fmtSpeed(perfMetrics.avgBps)}</strong>
                      <span>promedio</span>
                    </div>
                    <div class="perf-figure">
                      <strong>{fmtBytes(perfMetrics.bytesVerified)}</strong>
                      <span>{perfJob.type === "cleanup" ? "liberados" : "verificados"}</span>
                    </div>
                    <div class="perf-figure">
                      <strong>{perfJob.items.length}</strong>
                      <span>ítems</span>
                    </div>
                  </div>

                  <div class="perf-meta-row">
                    <span class="chip">Disparo: {perfMetrics.trigger === "auto" ? "automático tras copiar" : "manual"}</span>
                    {#if perfMetrics.cancelAckMs !== null}
                      <span class="chip chip-warn">Cancelación atendida en {fmtDuration(perfMetrics.cancelAckMs)}</span>
                    {/if}
                    <span class="chip">{usbLabel(perfMetrics.usb, true)}</span>
                  </div>
                  {#if usbIsSlow(perfMetrics.usb)}
                    <p class="perf-note">
                      Enlace USB 2.0 (480 Mb/s): el techo práctico ronda los 36 MiB/s. La app no es el cuello de botella; para acelerar hace falta cable y puerto USB 3.1.
                    </p>
                  {/if}

                  <div class="perf-counts">
                    {#each countEntries(perfMetrics.itemCounts) as entry (entry)}
                      <span class="count-pill">{entry}</span>
                    {/each}
                  </div>

                  {#if perfSparkline}
                    <div class="perf-spark">
                      <div class="perf-subhead">
                        <h4>Ritmo de avance</h4>
                        <span class="muted small">{perfMetrics.samples.length} muestras</span>
                      </div>
                      <svg viewBox="0 0 360 54" role="img" aria-label="Curva de bytes procesados en el tiempo">
                        <polyline points={perfSparkline} fill="none" stroke="var(--signal)" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" />
                      </svg>
                    </div>
                  {/if}

                  <div class="perf-phases">
                    <h4>Fases</h4>
                    {#each perfPhases as phase (phase.key)}
                      <div class="phase-row" title={phase.hint}>
                        <div class="phase-label">
                          <strong>{phase.label}</strong>
                          <span class="muted small">{phase.hint}</span>
                        </div>
                        <div class="phase-bar">
                          <div class="phase-bar-fill" style={`width:${phase.bar}%`}></div>
                        </div>
                        <div class="phase-values mono">
                          <span>{fmtDuration(phase.ms)}</span>
                          <small>{phase.share}%</small>
                        </div>
                      </div>
                    {/each}
                  </div>

                  <div class="perf-slowest">
                    <h4>Ítems más lentos</h4>
                    {#if perfMetrics.slowestItems.length === 0}
                      <p class="muted small">Sin ítems medidos.</p>
                    {/if}
                    <div class="slow-list">
                      {#each perfMetrics.slowestItems as item (item.objectId)}
                        <div class="slow-row">
                          <div class="slow-main">
                            <span class="ext ext-{item.kind}">{kindLabel(item.kind)}</span>
                            <span class="mono small slow-name" title={item.relPath}>{item.relPath.split("/").pop()}</span>
                          </div>
                          <div class="slow-values mono">
                            <span>{fmtDuration(item.wallMs)}</span>
                            <span>{fmtSpeed(item.bps)}</span>
                          </div>
                        </div>
                      {/each}
                    </div>
                  </div>
                {/if}
              </div>
            {/if}

            <div class="logs-box">
              <div>
                <strong>Log de la sesión</strong>
                <p class="hint">JSONL diario, best-effort, retención de 14 días. No se escribe por chunk ni se guardan secretos.</p>
              </div>
              <code class="logs-path mono" data-testid="logs-path">{logsFile}</code>
            </div>
          </div>
        {/if}
      </section>
    </main>
  {/if}
</div>

{#if confirmCleanup && snap}
  <div class="modal-layer">
    <button type="button" class="modal-scrim" tabindex="-1" aria-label="Cerrar confirmación de limpieza" onclick={closeCleanupModal}></button>
    <div
      class="modal"
      role="dialog"
      aria-modal="true"
      aria-labelledby="cleanup-modal-title"
      aria-describedby="cleanup-modal-desc"
      tabindex="-1"
      bind:this={modalEl}
      onkeydown={handleModalKeydown}
    >
      <p class="section-kicker">Confirmación</p>
      <h2 id="cleanup-modal-title">Limpiar cámara</h2>
      <p id="cleanup-modal-desc" class="modal-copy">
        Se intentará borrar de la cámara <strong>{snap.stats.taggedPending}</strong>
        {snap.stats.taggedPending === 1 ? "archivo" : "archivos"} con tag <code>secure-delete</code> asignado por el sistema.
      </p>
      <ul class="modal-list">
        <li>Antes de cada borrado se revalidan volumen, ruta, tamaño, mtime y la copia local con BLAKE3.</li>
        <li>Se usa borrado real, no papelera. Si algo no coincide, ese archivo queda pendiente.</li>
        <li>Esta acción no se puede deshacer. Las copias locales de la biblioteca no se tocan.</li>
      </ul>
      <div class="modal-actions">
        <button type="button" class="btn btn-danger" disabled={isBusy} onclick={cleanupCamera}>
          Confirmar limpieza
        </button>
        <button type="button" class="btn btn-quiet" disabled={isBusy} onclick={closeCleanupModal}>
          Cancelar
        </button>
      </div>
    </div>
  </div>
{/if}
