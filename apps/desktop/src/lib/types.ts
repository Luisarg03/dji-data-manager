export interface TagView {
  tag: string;
  assignedBy: string;
  reason: string;
  assignedAt: string;
}

export interface VolumeView {
  id: number;
  kind: string;
  identity: string;
  label: string | null;
  fsType: string | null;
  mountRoot: string;
  lastSeenAt: string;
}

export interface ScannedFile {
  objectId: number;
  relPath: string;
  name: string;
  kind: string;
  isProxy: boolean;
  copyable: boolean;
  sizeBytes: number;
  mtimeNs: number;
  capturedAt: string;
  state: string;
  tag: TagView | null;
  backedUp: boolean;
  blocked: string | null;
}

export interface ScannedCapture {
  captureKey: string;
  captureKind: string;
  capturedAt: string;
  date: string;
  name: string;
  selectable: boolean;
  files: ScannedFile[];
}

export interface ScanResult {
  volume: VolumeView;
  captures: ScannedCapture[];
  ignoredFiles: number;
}

export interface LibraryItem {
  objectId: number;
  mediaId: number;
  kind: string;
  originalName: string;
  relPath: string;
  absolutePath: string;
  sizeBytes: number;
  blake3: string;
  capturedAt: string | null;
  verifiedAt: string;
  captureKey: string | null;
  captureKind: string | null;
  captureDate: string | null;
}

export interface SlowItemMetric {
  objectId: number;
  relPath: string;
  kind: string;
  wallMs: number;
  bytes: number;
  bps: number;
}

export interface SampleMetric {
  tMs: number;
  bytes: number;
}

export interface UsbLinkInfo {
  speedMbps: number | null;
  version: string | null;
  product: string | null;
}

export interface PhaseMetrics {
  copy?: number;
  fsync?: number;
  verify?: number;
  publish?: number;
  db?: number;
  validate?: number;
  backingVerify?: number;
  unlink?: number;
}

export interface JobMetrics {
  elapsedMs: number;
  bytesTotal: number;
  bytesVerified: number;
  avgBps: number;
  phasesMs: PhaseMetrics;
  itemCounts: Record<string, number>;
  slowestItems: SlowItemMetric[];
  samples: SampleMetric[];
  usb: UsbLinkInfo | null;
  trigger: string;
  cancelRequestedAt: string | null;
  cancelAckMs: number | null;
}

export interface ItemMetrics {
  wallMs?: number;
  copyMs?: number;
  fsyncMs?: number;
  verifyMs?: number;
  publishMs?: number;
  dbMs?: number;
  validateMs?: number;
  backingVerifyMs?: number;
  unlinkMs?: number;
  bytes?: number;
  bps?: number;
}

export interface JobItemView {
  id: number;
  objectId: number | null;
  kind: string | null;
  relPath: string | null;
  state: string;
  bytesDone: number;
  totalBytes: number;
  error: string | null;
  startedAt: string | null;
  finishedAt: string | null;
  metrics: ItemMetrics | null;
}

export interface JobView {
  id: number;
  type: string;
  state: string;
  payload: unknown;
  result: unknown;
  error: string | null;
  attempts: number;
  createdAt: string;
  startedAt: string | null;
  finishedAt: string | null;
  metrics: JobMetrics | null;
  items: JobItemView[];
}

export interface EventView {
  id: number;
  at: string;
  kind: string;
  objectId: number | null;
  mediaId: number | null;
  bytes: number | null;
  detail: unknown;
}

export interface StatsView {
  freedBytes: number;
  libraryObjects: number;
  libraryBytes: number;
  libraryMedia: number;
  taggedPending: number;
  taggedTotal: number;
}

export interface CopyOutcome {
  jobId: number;
  state: string;
  copied: number;
  reused: number;
  skipped: number;
  failed: number;
  tagsAssigned: number;
  bytesCopied: number;
  errors: string[];
}

export interface CleanupOutcome {
  jobId: number | null;
  state: string;
  deleted: number;
  alreadyAbsent: number;
  blocked: number;
  failed: number;
  freedBytes: number;
  errors: string[];
}

export interface RemovableVolume {
  device: string;
  name: string;
  parentDevice: string | null;
  sizeBytes: number;
  fsType: string | null;
  label: string | null;
  uuid: string | null;
  mountPoints: string[];
  isUsb: boolean;
  isRemovable: boolean;
}

export interface ActiveSourceInfo {
  volumeId: number;
  identity: string;
  mountRoot: string;
  label: string | null;
  device: string | null;
  expectedUuid: string | null;
  readOnly: boolean;
  isFolder: boolean;
  usb: UsbLinkInfo | null;
}

export interface OperationReport {
  kind: "copy" | "cleanup" | "mount" | "scan" | "eject" | "library" | "info" | string;
  message: string;
  copy: CopyOutcome | null;
  cleanup: CleanupOutcome | null;
  cleanupError: string | null;
}

export interface CurrentOperationView {
  token: number;
  kind: string;
  cancelable: boolean;
  cancelRequested: boolean;
  startedAt: string;
}

export interface ProgressView {
  busy: boolean;
  operation: CurrentOperationView | null;
  jobId: number | null;
  jobType: string | null;
  jobState: string | null;
  bytesDone: number;
  bytesTotal: number;
  elapsedMs: number;
  speedBps: number | null;
  avgBps: number | null;
  etaMs: number | null;
  usb: UsbLinkInfo | null;
  cancelRequested: boolean;
}

export interface CancelResponse {
  accepted: boolean;
  alreadyRequested: boolean;
  message: string;
}

export interface AppSnapshot {
  dbPath: string;
  logsDir: string;
  libraryRoot: string | null;
  suggestedLibraryRoot: string;
  activeSource: ActiveSourceInfo | null;
  scan: ScanResult | null;
  volumes: RemovableVolume[];
  stats: StatsView;
  library: LibraryItem[];
  jobs: JobView[];
  events: EventView[];
  report: OperationReport | null;
  busy: boolean;
  currentOperation: CurrentOperationView | null;
  volumesError: string | null;
}
