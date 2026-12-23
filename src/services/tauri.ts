import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { relaunch } from "@tauri-apps/plugin-process";
import { open, save } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { check, type Update } from "@tauri-apps/plugin-updater";
import type {
  DownloadEntry,
  DownloadItem,
  DownloadProgress,
  DownloadQueueAction,
  DownloadRecord,
  AppUpdateInfo,
  AppUpdateProgress,
  AcceleratorDownloadPayload,
  BackendChoice,
  CudaDownloadPayload,
  HistoryDeleteOutcome,
  HistoryFileInfo,
  HistoryFileKind,
  HistoryFileScope,
  HistoryFilesDeleteOutcome,
  HistoryPageResult,
  JobCacheEntry,
  ModelDownloadPayload,
  ModelInfo,
  ProgressPayload,
  SystemStatus,
  TranscriptRequest,
  TranscriptionNotifications,
  TranscriptionResumeStage,
  TranscriptResult,
  VideoMetadata,
} from "../types";

let pendingAppUpdate: Update | null = null;
let activeAppUpdate: Update | null = null;
let installingAppUpdate = false;
let updateCheckGeneration = 0;
let pendingUpdateCheck: Promise<AppUpdateInfo | null> | null = null;
const UPDATE_CHECK_TIMEOUT_MS = 30_000;

function appUpdateInfo(update: Update | null): AppUpdateInfo | null {
  if (!update) return null;
  return {
    version: update.version,
    notes: update.body?.trim() || null,
    date: update.date ?? null,
  };
}

async function closeAppUpdate(update: Update | null) {
  if (!update) return;
  try {
    await update.close();
  } catch (cause) {
    // A cleanup failure must not hide the original check/install error.
    console.warn("Gagal menutup resource update aplikasi.", cause);
  }
}

function acquirePendingAppUpdate(): Promise<AppUpdateInfo | null> {
  if (pendingUpdateCheck) return pendingUpdateCheck;
  const generation = updateCheckGeneration;
  const request = (async () => {
    const update = await check({ timeout: UPDATE_CHECK_TIMEOUT_MS });
    if (generation !== updateCheckGeneration || activeAppUpdate) {
      await closeAppUpdate(update);
      return appUpdateInfo(activeAppUpdate);
    }
    const previous = pendingAppUpdate;
    pendingAppUpdate = update;
    await closeAppUpdate(previous);
    return appUpdateInfo(update);
  })();
  pendingUpdateCheck = request;
  const clearRequest = () => {
    if (pendingUpdateCheck === request) pendingUpdateCheck = null;
  };
  // Use both handlers rather than an unobserved rejecting finally promise.
  void request.then(clearRequest, clearRequest);
  return request;
}

export function checkForAppUpdate(): Promise<AppUpdateInfo | null> {
  if (installingAppUpdate) return Promise.resolve(appUpdateInfo(activeAppUpdate ?? pendingAppUpdate));
  return acquirePendingAppUpdate();
}

export async function disposeAppUpdate() {
  updateCheckGeneration += 1;
  pendingUpdateCheck = null;
  const update = pendingAppUpdate;
  pendingAppUpdate = null;
  // An installing handle is owned exclusively by installAppUpdate's finally.
  await closeAppUpdate(update);
}

export async function installAppUpdate(onProgress: (progress: AppUpdateProgress) => void) {
  if (installingAppUpdate) throw new Error("APP_UPDATE_IN_PROGRESS");
  installingAppUpdate = true;
  let update: Update | null = null;
  try {
    if (!pendingAppUpdate) await acquirePendingAppUpdate();
    update = pendingAppUpdate;
    pendingAppUpdate = null;
    activeAppUpdate = update;
    // A retry can perform a fresh check after the previous handle was closed.
    // No longer available is a normal outcome; the hook clears the stale offer.
    if (!update) return;

    await installPendingUpdate(update, onProgress);
  } finally {
    await closeAppUpdate(update);
    activeAppUpdate = null;
    installingAppUpdate = false;
  }
}

export function cancelAppUpdateDownload() {
  return invoke<void>("cancel_app_update_download");
}

async function installPendingUpdate(update: Update, onProgress: (progress: AppUpdateProgress) => void) {
  onProgress({ downloadedBytes: 0, totalBytes: null, percent: 0 });
  const progress = new Channel<AppUpdateProgress>(onProgress);
  await invoke("install_app_update", { rid: update.rid, onProgress: progress });

  const isWindows = navigator.userAgent.toLowerCase().includes("windows");
  if (!isWindows) await relaunch();
}

export function getSystemStatus() {
  return invoke<SystemStatus>("system_status");
}

export function getJobStorageUsage() {
  return invoke<number>("job_storage_usage");
}

export function installAccelerator(backend: Exclude<BackendChoice, "auto" | "cpu" | "cuda">, operationId?: string) {
  return invoke("install_accelerator", { backend, ...(operationId === undefined ? {} : { operationId }) });
}

export function listModels(qwenRuntime?: boolean) {
  return invoke<ModelInfo[]>("list_models", { qwenRuntime });
}

export function listHistory(beforeId: number | null = null, includeCount = true) {
  return invoke<HistoryPageResult>("list_history", { beforeId, ...(!includeCount && { includeCount }) });
}

export function downloadQueue(action: DownloadQueueAction) {
  return invoke<{ folder: string | null; items: DownloadItem[] }>("download_queue", { action });
}

export function chooseDownloadFolder() {
  return invoke<string | null>("choose_download_folder");
}

export function readPlaylist(url: string, cookiesPath: string, operationId: string, offset: number) {
  return invoke<{ entries: DownloadEntry[]; skipped: number; hasMore: boolean }>("read_playlist", {
    url, cookiesPath: cookiesPath || null, operationId, offset,
  });
}

export function listDownloads(beforeId?: number) {
  return invoke<DownloadRecord[]>("list_downloads", { beforeId });
}

export function forgetDownload(id: number) {
  return invoke<void>("forget_download", { id });
}

export function revealDownload(id: number) {
  return invoke<void>("reveal_download", { id });
}

export function downloadVideo(url: string, title: string, cookiesPath: string, operationId: string,
  onProgress: (progress: DownloadProgress) => void, options?: { id: string; folder: string; quality: string }) {
  return invoke<string | null>("download_video", {
    url, title, cookiesPath: cookiesPath || null, operationId, options, onProgress: new Channel<DownloadProgress>(onProgress),
  });
}

export function inspectMedia(url: string, cookiesPath: string, operationId?: string, forDownload = false) {
  return invoke<VideoMetadata>("inspect_media", {
    ...(forDownload && { forDownload }),
    url,
    cookiesPath: cookiesPath || null,
    ...(operationId === undefined ? {} : { operationId }),
  });
}

export async function pickCookiesFile() {
  const selected = await open({
    multiple: false,
    directory: false,
    filters: [{ name: "Cookies", extensions: ["txt"] }],
  });
  return typeof selected === "string" ? selected : null;
}

export async function pickLocalAudio() {
  const path = await open({
    multiple: false,
    directory: false,
    filters: [{ name: "Audio", extensions: ["mp3", "wav", "m4a", "aac", "flac", "ogg", "opus", "wma", "aiff", "aif", "webm", "mp4"] }],
  });
  return typeof path === "string" ? path : null;
}

export function inspectLocalAudio(path: string, operationId?: string) {
  return invoke<VideoMetadata>("inspect_local_audio", { path, ...(operationId === undefined ? {} : { operationId }) });
}

export function openExternalUrl(url: string) {
  return openUrl(url);
}

export function revealAudioFile(path: string) {
  return invoke("reveal_audio", { path });
}

export function downloadModel(modelId: string, computeDeviceId: string | null = null, operationId?: string) {
  return invoke("download_model", { modelId, computeDeviceId, ...(operationId === undefined ? {} : { operationId }) });
}

export function installCudaEngine(operationId?: string) {
  return operationId === undefined ? invoke("install_cuda_engine") : invoke("install_cuda_engine", { operationId });
}

export function deleteModel(modelId: string) {
  return invoke("delete_model", { modelId });
}

export function resetUserData() {
  return invoke("reset_user_data");
}

export function startTranscription(request: TranscriptRequest, notifications?: TranscriptionNotifications | string, operationId?: string) {
  return invoke<TranscriptResult>("start_transcription", {
    request,
    ...(operationId === undefined ? {} : { operationId }),
    ...(notifications === undefined ? {} : typeof notifications === "string"
      ? { completionMessage: notifications } : { notifications }),
  });
}

export function getTranscriptionResumeStage(url: string, duration: number) {
  return invoke<TranscriptionResumeStage | null>("transcription_resume_stage", { url, duration });
}

export function cancelJob(operationId?: string) {
  return operationId === undefined ? invoke("cancel_job") : invoke("cancel_job", { operationId });
}

export function loadHistory(id: number) {
  return invoke<TranscriptResult>("load_history", { id });
}

export function deleteHistory(ids: number[]) {
  return invoke<HistoryDeleteOutcome>("delete_history", { ids });
}

export function listHistoryFiles(id: number) {
  return invoke<HistoryFileInfo[]>("history_files", { id });
}
export function deleteHistoryFiles(ids: number[], scope: HistoryFileScope) {
  return invoke<HistoryFilesDeleteOutcome>("delete_history_files", { ids, scope });
}
export function revealHistoryFile(id: number, kind: HistoryFileKind) {
  return invoke<void>("reveal_history_file", { id, kind });
}

export function listJobCache() {
  return invoke<JobCacheEntry[]>("list_job_cache");
}

export function discardJobCache(id: string) {
  return invoke<void>("discard_job_cache", { id });
}

export function subscribeToProgress(onProgress: (payload: ProgressPayload) => void) {
  return listen<ProgressPayload>("job-progress", (event) => onProgress(event.payload));
}

export function subscribeToModelDownload(onDownload: (payload: ModelDownloadPayload) => void) {
  return listen<ModelDownloadPayload>("model-download", (event) => onDownload(event.payload));
}

export function subscribeToCudaDownload(onDownload: (payload: CudaDownloadPayload) => void) {
  return listen<CudaDownloadPayload>("cuda-download", (event) => onDownload(event.payload));
}

export function subscribeToAcceleratorDownload(onDownload: (payload: AcceleratorDownloadPayload) => void) {
  return listen<AcceleratorDownloadPayload>("accelerator-download", (event) => onDownload(event.payload));
}

export async function exportTranscriptFile(result: TranscriptResult, kind: "txt" | "srt" | "vtt") {
  const source = kind === "txt" ? result.txtPath : kind === "srt" ? result.srtPath : result.vttPath;
  // Keep the existing UTF-16 budget (also <=240 UTF-8 bytes), but never leave
  // an unmatched high surrogate at the truncation boundary.
  const safeTitle = result.title.replace(/[<>:"/\\|?*]+/g, "_").slice(0, 80).replace(/[\uD800-\uDBFF]$/u, "");
  const target = await save({
    defaultPath: `${safeTitle}.${kind}`,
    filters: [{ name: kind.toUpperCase(), extensions: [kind] }],
  });
  if (target) {
    await invoke("copy_export", { source, target });
  }
}
