export type DownloadEntry = { title: string; url: string };
export type DownloadProgress = {
  bytes: number;
  total: number | null;
  estimated: boolean;
  speed: number | null;
  eta: number | null;
  processing: boolean;
};
export type DownloadItem = DownloadEntry & {
  progress?: DownloadProgress;
  id: string;
  quality: string;
  status: "waiting" | "running" | "paused" | "failed" | "done";
  error?: string;
  path?: string | null;
  bytes?: number;
};
export type DownloadQueueAction =
  | { type: "load" | "clearDone" }
  | { type: "add"; entries: DownloadEntry[]; quality: string }
  | { type: "remove" | "retry"; id: string };
export type DownloadRecord = { id: number; path: string; quality: string; bytes: number; createdAt: string };
export type AppTab = "transcribe" | "downloader" | "history" | "settings";
export type BackendChoice = "auto" | "cpu" | "cuda" | "metal" | "vulkan";

export type AppUpdateInfo = {
  version: string;
  notes: string | null;
  date: string | null;
};

export type AppUpdateStatus = "idle" | "checking" | "available" | "up-to-date" | "installing";

export type BackendErrorPayload = {
  code: string;
  detail?: string | null;
};

export type AppUpdateProgress = {
  downloadedBytes: number;
  totalBytes: number | null;
  percent: number;
  downloading?: boolean;
};

export type AcceleratorInfo = {
  id: string;
  label: string;
  backend: Exclude<BackendChoice, "auto" | "cpu" | "cuda">;
  supported: boolean;
  installed: boolean;
  downloadable: boolean;
  memoryAvailableMb: number | null;
  memoryRequiredMb: number | null;
  memorySufficient: boolean;
  preflightChecked: boolean;
  preflightCompatible: boolean;
  description: string;
};

export type SystemStatus = {
  qwenRuntime?: boolean;
  qwenBackends: BackendChoice[];
  ytDlp: boolean;
  ffmpeg: boolean;
  cpuEngine: boolean;
  cudaEngine: boolean;
  cudaSupported: boolean;
  nvidia: boolean;
  gpuName: string | null;
  gpuMemoryMb: number | null;
  gpuFreeMemoryMb: number | null;
  availableMemoryMb: number;
  nvidiaDriverVersion: string | null;
  cudaInstallable: boolean;
  cpuThreads: number;
  recommendation: string;
  recommendedModelId: string;
  recommendedBackend: BackendChoice;
  accelerators: AcceleratorInfo[];
  computeDevices: ComputeDeviceInfo[];
  jobStorageBytes: number | null;
  jobStorageLimitBytes: number;
};

export type ComputeDeviceInfo = {
  id: string;
  backend: Exclude<BackendChoice, "auto" | "cpu">;
  name: string;
  vendor: string;
  deviceIndex: number | null;
  integrated: boolean;
  totalMemoryMb: number | null;
  freeMemoryMb: number | null;
};

export type ModelInfo = {
  weightsPresent?: boolean;
  id: string;
  label: string;
  description: string;
  sizeMb: number;
  vramRequiredMb: number;
  installed: boolean;
};

export type VideoMetadata = {
  audioRecovered?: boolean;
  id: string;
  title: string;
  channel: string;
  duration: number;
  thumbnail: string | null;
  webpageUrl: string;
  availability: string | null;
  source: string;
};

export type ProgressStage =
  | "idle"
  | "downloading"
  | "converting"
  | "transcribing"
  | "finalizing"
  | "done"
  | "error";

export type ProgressPayload = {
  operationId?: string;
  stage: ProgressStage;
  messageCode: string;
  percent: number;
  message: string;
  backend: string | null;
  downloadedBytes: number | null;
  totalBytes: number | null;
  networkBytesPerSecond: number | null;
  cpuUsagePercent: number | null;
  gpuUsagePercent: number | null;
};

export type ModelDownloadPayload = {
  id: string;
  operationId?: string;
  phase?: "model" | "runtime";
  downloadedBytes: number;
  totalBytes: number;
  percent: number;
  bytesPerSecond: number | null;
};

export type CudaDownloadPayload = {
  operationId?: string;
  downloadedBytes: number;
  totalBytes: number;
  percent: number;
  bytesPerSecond: number | null;
};

export type AcceleratorDownloadPayload = {
  operationId?: string;
  backend: Exclude<BackendChoice, "auto" | "cpu" | "cuda">;
  downloadedBytes: number;
  totalBytes: number;
  percent: number;
  bytesPerSecond: number | null;
};

export type Segment = {
  from: string;
  to: string;
  text: string;
};

export type TranscriptResult = {
  audioRecovered?: boolean;
  audioCleanupPending?: boolean;
  historyId: number;
  title: string;
  channel: string;
  language: string;
  duration: number;
  sourceDuration?: number | null;
  model: string;
  backend: string;
  segments: Segment[];
  text: string;
  txtPath: string;
  srtPath: string;
  vttPath: string;
  audioPath: string | null;
  transcriptAvailable?: boolean;
};

export type HistoryFileKind = "audio" | "txt" | "srt" | "vtt";
export type HistoryFileScope = "audio" | "transcript";
export type HistoryFileInfo = { kind: HistoryFileKind; path: string; bytes: number | null; available: boolean; pendingDeletion: boolean };
export type HistoryFilesDeleteOutcome = { updatedIds: number[]; cleanupWarnings: string[] };

export type HistoryItem = {
  id: number;
  title: string;
  channel: string;
  sourceUrl: string;
  createdAt: string;
  duration: number;
  language: string;
  model: string;
  backend: string;
};

export type HistoryDeleteOutcome = {
  deletedIds: number[];
  cleanupWarnings: string[];
};

export type JobCacheEntry = {
  id: string;
  title: string;
  sourceUrl: string;
  bytes: number | null;
  modifiedAt: string;
};

export type HistoryPageResult = {
  items: HistoryItem[];
  hasMore: boolean;
  totalCount?: number;
};

export type TranscriptionResumeStage = "download" | "audio";

export type TranscriptRequest = {
  url: string;
  title: string;
  channel: string;
  duration: number;
  cookiesPath: string | null;
  backend: BackendChoice;
  computeDeviceId: string | null;
  language: string;
  modelId: string;
  keepAudio: boolean;
};

export interface TranscriptionNotificationCopy {
  title: string;
  body: string;
}

export interface TranscriptionNotifications {
  success: TranscriptionNotificationCopy;
  completedWithNote: TranscriptionNotificationCopy;
  cleanupPending?: TranscriptionNotificationCopy;
  failed: TranscriptionNotificationCopy;
  cancelled: TranscriptionNotificationCopy;
}
