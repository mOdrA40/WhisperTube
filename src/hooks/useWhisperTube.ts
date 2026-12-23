import { useDownloader } from "./useDownloader";
import { isQwenModel, supportsModelBackend } from "../lib/models";
import { useCallback, useDeferredValue, useEffect, useMemo, useRef, useState } from "react";
import {
  cancelJob as cancelJobRequest,
  checkForAppUpdate,
  deleteHistory as deleteHistoryRequest,
  deleteHistoryFiles as deleteHistoryFilesRequest,
  listHistoryFiles as listHistoryFilesRequest,
  revealHistoryFile as revealHistoryFileRequest,
  deleteModel,
  discardJobCache as discardJobCacheRequest,
  disposeAppUpdate,
  downloadModel,
  downloadVideo,
  exportTranscriptFile,
  getJobStorageUsage,
  getSystemStatus,
  getTranscriptionResumeStage,
  installAccelerator,
  installCudaEngine,
  inspectMedia,
  inspectLocalAudio,
  pickLocalAudio,
  installAppUpdate,
  cancelAppUpdateDownload,
  listHistory,
  listJobCache as listJobCacheRequest,
  listModels,
  loadHistory,
  pickCookiesFile,
  revealAudioFile,
  resetUserData as resetUserDataRequest,
  startTranscription,
  subscribeToModelDownload,
  subscribeToAcceleratorDownload,
  subscribeToCudaDownload,
  subscribeToProgress,
} from "../services/tauri";
import { errorCode, friendlyError, isOperationConflict } from "../lib/format";
import { getAcceleratorCopy, getModelCopy, useI18n, type Translate } from "../i18n";
import type {
  AppUpdateInfo,
  AppUpdateProgress,
  AppUpdateStatus,
  AppTab,
  BackendChoice,
  ComputeDeviceInfo,
  HistoryItem,
  HistoryFileKind,
  HistoryFileScope,
  JobCacheEntry,
  ModelInfo,
  ModelDownloadPayload,
  ProgressPayload,
  SystemStatus,
  TranscriptResult,
  TranscriptionResumeStage,
  VideoMetadata,
} from "../types";

const initialProgress: ProgressPayload = {
  stage: "idle",
  messageCode: "idle",
  percent: 0,
  message: "",
  backend: null,
  downloadedBytes: null,
  totalBytes: null,
  networkBytesPerSecond: null,
  cpuUsagePercent: null,
  gpuUsagePercent: null,
};

function createOperationId() {
  return Array.from(crypto.getRandomValues(new Uint32Array(4)),
    (part) => part.toString(16).padStart(8, "0")).join("");
}

const COOKIES_PATH_STORAGE_KEY = "whispertube.cookiesPath";
type RefreshScope = "all" | "history" | "models" | "storage";

function localizedMetadataError(cause: unknown, t: Translate) {
  const code = errorCode(cause);
  if (code === "media_tiktok_transient") return t("error.tiktokMetadataRetry");
  if (code === "media_source_transient") return t("error.sourceTemporary");
  if (code === "media_source_rate_limited") return t("error.sourceRateLimited");
  if (code === "media_source_membership_required") return t("error.sourceMembershipRequired");
  if (code === "media_source_cookie_file") return t("error.sourceCookiesFile");
  if (code === "media_source_js_runtime") return t("error.sourceJsRuntime");
  if (code === "media_source_access_required") return t("error.sourceAccessRequired");
  if (code === "media_source_unavailable") return t("error.sourceUnavailable");
  if (code === "media_source_runtime") return t("error.sourceRuntime");
  if (code === "media_source_metadata") return t("error.sourceMetadata");
  if (code === "media_source_x_multiple") return t("error.sourceXMultiple");
  if (code === "media_source_duration") return t("error.sourceDuration");
  if (code === "media_source_duration_unknown") return t("error.sourceDurationUnknown");
  if (code === "media_source_blocked") return t("error.sourceBlocked");
  if (code === "media_source_extractor") return t("error.sourceExtractor");
  if (code === "media_source_input") {
    return friendlyError(cause).toLowerCase().includes("domain video")
      ? t("error.sourceUnsupported")
      : t("error.sourceInputInvalid");
  }
  return friendlyError(cause);
}
function readStoredCookiesPath() {
  if (typeof window === "undefined") return "";
  try {
    const path = window.localStorage.getItem(COOKIES_PATH_STORAGE_KEY) ?? "";
    return path;
  } catch {
    return "";
  }
}

function persistCookiesPath(path: string) {
  try {
    if (path) window.localStorage.setItem(COOKIES_PATH_STORAGE_KEY, path);
    else window.localStorage.removeItem(COOKIES_PATH_STORAGE_KEY);
  } catch {
    // The file path still works for the current session if storage is unavailable.
  }
}

export function useWhisperTube() {
  const { t } = useI18n();
  const [tab, setTab] = useState<AppTab>("transcribe");
  const [url, setUrl] = useState("");
  const [cookiesPath, setCookiesPath] = useState(readStoredCookiesPath);
  const [backend, setBackend] = useState<BackendChoice>("auto");
  const [computeTargetId, setComputeTargetId] = useState("auto");
  const [language, setLanguage] = useState("auto");
  const [modelId, setModelId] = useState("large-v3-turbo-q5_0");
  const [keepAudio, setKeepAudio] = useState(false);
  const [metadata, setMetadata] = useState<VideoMetadata | null>(null);
  const [system, setSystem] = useState<SystemStatus | null>(null);
  const [systemChecked, setSystemChecked] = useState(false);
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [history, setHistory] = useState<HistoryItem[]>([]);
  const [historyTotalCount, setHistoryTotalCount] = useState(0);
  const [historyHasMore, setHistoryHasMore] = useState(false);
  const [loadingMoreHistory, setLoadingMoreHistory] = useState(false);
  const [result, setResult] = useState<TranscriptResult | null>(null);
  const [copiedResult, setCopiedResult] = useState<TranscriptResult | null>(null);
  const [searchQuery, setSearchQuery] = useState("");
  const [progress, setProgress] = useState<ProgressPayload>(initialProgress);
  const [transcriptionElapsedMs, setTranscriptionElapsedMs] = useState<number | null>(null);
  const [transcriptionTimerActive, setTranscriptionTimerActive] = useState(false);
  const transcriptionStartedAtRef = useRef<number | null>(null);
  const localImportCancelled = useRef(false);
  const inspectionOperation = useRef<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [videoBytes, setVideoBytes] = useState<number | null>(null);
  const [savedVideo, setSavedVideo] = useState<string | null>(null);
  useEffect(() => setSavedVideo(null), [metadata]);
  const [inspecting, setInspecting] = useState(false);
  const [cancellingInspection, setCancellingInspection] = useState(false);
  const [resettingData, setResettingData] = useState(false);
  const [historyOperation, setHistoryOperation] = useState<"reading" | "deleting" | "exporting" | "revealing" | null>(null);
  const [jobCache, setJobCache] = useState<JobCacheEntry[] | null>(null);
  const [resumeRevision, setResumeRevision] = useState(0);
  const [retrySource, setRetrySource] = useState<string | null>(null);
  const [resumeCheck, setResumeCheck] = useState<{
    source: string; pending: boolean; stage: TranscriptionResumeStage | null;
  } | null>(null);
  const resolvedResumeSource = useRef<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const downloader = useDownloader(cookiesPath, createOperationId, setError);
  const modelDownloadRequest = useRef<{ id: string; operationId: string } | null>(null);
  const transcriptionOperation = useRef<string | null>(null);
  const runtimeInstall = useRef<{ backend: string; operationId: string } | null>(null);
  const [downloadingModel, setDownloadingModel] = useState<Record<string, ModelDownloadPayload>>({});
  const [installingCuda, setInstallingCuda] = useState(false);
  const [cudaDownloadPercent, setCudaDownloadPercent] = useState(0);
  const [installingAccelerator, setInstallingAccelerator] = useState<Exclude<BackendChoice, "auto" | "cpu" | "cuda"> | null>(null);
  const [acceleratorDownloadPercent, setAcceleratorDownloadPercent] = useState(0);
  const [networkSpeedBytesPerSecond, setNetworkSpeedBytesPerSecond] = useState<number | null>(null);
  const [appUpdate, setAppUpdate] = useState<AppUpdateInfo | null>(null);
  const [appUpdateStatus, setAppUpdateStatus] = useState<AppUpdateStatus>("idle");
  const [appUpdateProgress, setAppUpdateProgress] = useState<AppUpdateProgress>({
    downloadedBytes: 0,
    totalBytes: null,
    percent: 0,
  });
  const [appUpdateError, setAppUpdateError] = useState<string | null>(null);
  const [refreshingSystem, setRefreshingSystem] = useState(false);
  const [deletingModel, setDeletingModel] = useState(false);
  const appUpdateCheckRequest = useRef(0);
  const autoConfigured = useRef(false);
  const refreshQueue = useRef<Promise<void>>(Promise.resolve());
  const pendingRefreshes = useRef(new Map<RefreshScope, Promise<void>>());
  const copyTimeoutRef = useRef<number | null>(null);
  const copyRequestRef = useRef(0);

  const copied = result !== null && copiedResult === result;

  function setCurrentResult(nextResult: TranscriptResult | null) {
    copyRequestRef.current += 1;
    if (copyTimeoutRef.current !== null) {
      window.clearTimeout(copyTimeoutRef.current);
      copyTimeoutRef.current = null;
    }
    setResult(nextResult);
    setCopiedResult(null);
  }

  useEffect(() => () => {
    copyRequestRef.current += 1;
    if (copyTimeoutRef.current !== null) window.clearTimeout(copyTimeoutRef.current);
  }, []);

  const selectedModel = models.find((model) => model.id === modelId);
  const selectedCudaDevice = useMemo(() => {
    const devices = system?.computeDevices.filter((device) => device.backend === "cuda") ?? [];
    if (computeTargetId.startsWith("cuda:")) {
      return devices.find((device) => device.id === computeTargetId);
    }
    return devices.reduce<ComputeDeviceInfo | undefined>((best, device) =>
      !best || (device.freeMemoryMb ?? -1) > (best.freeMemoryMb ?? -1) ? device : best,
    undefined);
  }, [system, computeTargetId]);
  const cudaReady = Boolean(system?.cudaInstallable && system.nvidia && system.cudaEngine &&
    system.computeDevices.some((device) => device.backend === "cuda"));
  const runtimeReady = Boolean(
    system &&
    (metadata?.source === "Local audio" || system?.ytDlp) &&
      system.ffmpeg &&
      (isQwenModel(modelId)
        ? (supportsModelBackend(modelId, backend, system) && (backend !== "cuda" || (cudaReady && selectedCudaDevice !== undefined)))
        : backend === "cpu"
        ? system.cpuEngine
        : backend === "cuda"
          ? cudaReady && selectedCudaDevice !== undefined
          : backend === "metal"
            ? system.accelerators.some((accelerator) => accelerator.backend === "metal" && accelerator.installed)
            : backend === "vulkan"
              ? system.accelerators.some((accelerator) => accelerator.backend === "vulkan" && accelerator.installed)
              : system.cpuEngine ||
                cudaReady ||
                system.accelerators.some((accelerator) => accelerator.installed)),
  );

  const refreshSystemNow = useCallback(async (scope: RefreshScope) => {
    setRefreshingSystem(true);
    try {
      const historyRequest = scope === "all" || scope === "history"
        ? listHistory().then((page) => {
          setHistory(page.items);
          setHistoryHasMore(page.hasMore);
          setHistoryTotalCount(page.totalCount ?? page.items.length);
          return page;
        })
        : Promise.resolve(null);
      const systemRequest = scope === "all" ? getSystemStatus() : Promise.resolve(null);
      const modelsRequest = scope === "all"
        ? systemRequest.then((status) => listModels(status?.qwenRuntime), () => listModels())
        : scope === "models" ? listModels() : Promise.resolve(null);
      const [systemResult, modelsResult, historyResult, storageResult] = await Promise.allSettled([
        systemRequest,
        modelsRequest,
        historyRequest,
        // History and storage each reserve native storage access. Sequence
        // them so they cannot reject one another during reconciliation.
        scope === "history" || scope === "storage"
          ? historyRequest.then(getJobStorageUsage, getJobStorageUsage)
          : Promise.resolve(null),
      ]);

      if (systemResult.status === "fulfilled" && systemResult.value !== null) {
        const nextSystem = systemResult.value;
        setSystem(nextSystem);
        setSystemChecked(true);
        if (!autoConfigured.current) {
          setModelId(nextSystem.recommendedModelId);
          setBackend(nextSystem.recommendedBackend);
          setComputeTargetId("auto");
          autoConfigured.current = true;
        }
      }
      if (systemResult.status === "rejected") setSystemChecked(true);
      if (modelsResult.status === "fulfilled" && modelsResult.value !== null) setModels(modelsResult.value);
      if (storageResult.status === "fulfilled" && storageResult.value !== null) {
        const bytes = storageResult.value;
        setSystem((previous) => previous && { ...previous, jobStorageBytes: bytes });
      } else if (storageResult.status === "rejected") {
        setSystem((previous) => previous && { ...previous, jobStorageBytes: null });
      }

      const failures = [systemResult, modelsResult, historyResult, storageResult]
        .filter((result): result is PromiseRejectedResult => result.status === "rejected")
        .map((result) => friendlyError(result.reason));
      if (failures.length > 0) throw new Error(failures.join(" "));
    } finally {
      setRefreshingSystem(false);
    }
  }, []);

  const refreshSystem = useCallback((scope: RefreshScope = "all") => {
    const pending = pendingRefreshes.current.get(scope);
    if (pending) return pending;
    const run = () => refreshSystemNow(scope);
    const request = refreshQueue.current.then(run, run).finally(() => {
      pendingRefreshes.current.delete(scope);
    });
    pendingRefreshes.current.set(scope, request);
    refreshQueue.current = request;
    return request;
  }, [refreshSystemNow]);

  const refreshSystemFromUi = useCallback(async (scope: RefreshScope = "all") => {
    try {
      await refreshSystem(scope);
    } catch (cause) {
      setError(friendlyError(cause));
    }
  }, [refreshSystem]);

  const refreshAfterSuccessfulOperation = useCallback(async (scope: RefreshScope = "all") => {
    try {
      await refreshSystem(scope);
    } catch (cause) {
      setError(t("error.operationSucceededRefreshFailed", { detail: friendlyError(cause) }));
    }
  }, [refreshSystem, t]);

  const refreshHistoryAfterMutationFailure = useCallback(async () => {
    try {
      const page = await listHistory();
      setHistory(page.items);
      setHistoryHasMore(page.hasMore);
      setHistoryTotalCount(page.totalCount ?? page.items.length);
    } catch {
      // Preserve the mutation error: a failed reconciliation must not hide its cause.
    }
  }, []);

  const refreshAfterMutationFailure = useCallback(async (scope: RefreshScope = "all") => {
    try {
      await refreshSystem(scope);
    } catch {
      // Preserve the mutation error: refreshSystem already applied every fulfilled result.
    }
  }, [refreshSystem]);

  useEffect(() => {
    let disposed = false;
    const listeners: Array<() => void> = [];
    const release = (unlisten: () => void) => {
      try { unlisten(); }
      catch (cause) { console.warn("WhisperTube event cleanup failed.", cause); }
    };
    const ownSubscription = (subscription: Promise<() => void>) => {
      void subscription.then((unlisten) => {
        if (disposed) release(unlisten);
        else listeners.push(unlisten);
      }, (cause) => {
        console.warn("WhisperTube event subscription failed.", cause);
        if (!disposed) setError(friendlyError(cause));
      });
    };
    // An effect replay shares the first in-flight refresh. Its error still
    // belongs to the hook even after that initiating effect has cleaned up.
    refreshSystem().catch((cause) => setError(friendlyError(cause)));
    checkForAppUpdate()
      .then((update) => {
        if (disposed) return;
        setAppUpdate(update);
        setAppUpdateStatus(update ? "available" : "up-to-date");
      })
      .catch(() => {
        // Update checks are best-effort on startup. The Settings action reports manual failures.
      });

    ownSubscription(subscribeToProgress((payload) => {
      if (disposed || transcriptionOperation.current === null || payload.operationId !== transcriptionOperation.current) return;
      if (payload.stage === "transcribing" && transcriptionStartedAtRef.current === null) {
        transcriptionStartedAtRef.current = performance.now();
        setTranscriptionElapsedMs(0);
        setTranscriptionTimerActive(true);
      }
      setProgress((previous) => payload.stage === "transcribing" && previous.stage === "transcribing"
        ? { ...payload, backend: payload.backend ?? previous.backend, percent: Math.max(previous.percent, payload.percent) }
        : payload);
      setNetworkSpeedBytesPerSecond(
        payload.stage === "downloading" ? payload.networkBytesPerSecond : null,
      );
    }));
    ownSubscription(subscribeToModelDownload((payload) => {
      const active = modelDownloadRequest.current;
      if (disposed || !active || active.id !== payload.id || active.operationId !== payload.operationId) return;
      setDownloadingModel((previous) => ({ ...previous, [payload.id]: payload }));
      setNetworkSpeedBytesPerSecond(payload.bytesPerSecond);
    }));
    ownSubscription(subscribeToCudaDownload((payload) => {
      const active = runtimeInstall.current;
      if (disposed || active?.backend !== "cuda" || payload.operationId !== active.operationId) return;
      setCudaDownloadPercent(payload.percent);
      setNetworkSpeedBytesPerSecond(payload.bytesPerSecond);
    }));
    ownSubscription(subscribeToAcceleratorDownload((payload) => {
      const active = runtimeInstall.current;
      if (disposed || !active || payload.backend !== active.backend || payload.operationId !== active.operationId) return;
      setAcceleratorDownloadPercent(payload.percent);
      setNetworkSpeedBytesPerSecond(payload.bytesPerSecond);
    }));

    return () => {
      disposed = true;
      appUpdateCheckRequest.current += 1;
      void disposeAppUpdate();
      for (const unlisten of listeners) release(unlisten);
    };
  }, [refreshSystem]);

  async function handleCheckForAppUpdate() {
    if (appUpdateStatus === "installing") return;
    const request = ++appUpdateCheckRequest.current;
    setAppUpdateStatus("checking");
    setAppUpdateError(null);
    try {
      const update = await checkForAppUpdate();
      if (request !== appUpdateCheckRequest.current) return;
      setAppUpdate(update);
      setAppUpdateStatus(update ? "available" : "up-to-date");
    } catch (cause) {
      if (request !== appUpdateCheckRequest.current) return;
      setAppUpdateStatus(appUpdate ? "available" : "idle");
      setAppUpdateError(friendlyError(cause));
    }
  }

  async function handleInstallAppUpdate() {
    if (!appUpdate || operationActive) return;
    // A check already in flight must not overwrite the install lifecycle.
    appUpdateCheckRequest.current += 1;
    setAppUpdateStatus("installing");
    setAppUpdateError(null);
    setAppUpdateProgress({ downloadedBytes: 0, totalBytes: null, percent: 0 });
    try {
      await installAppUpdate(setAppUpdateProgress);
      setAppUpdate(null);
      setAppUpdateStatus("up-to-date");
    } catch (cause) {
      setAppUpdateStatus("available");
      switch (errorCode(cause)) {
        case "operation_cancelled":
          break;
        case "update_debian_dpkg_busy":
          setAppUpdateError(t("update.debianDpkgBusy"));
          break;
        case "update_debian_version_changed":
          setAppUpdateError(t("update.debianVersionChanged"));
          break;
        case "update_debian_package_incomplete":
          setAppUpdateError(t("update.debianPackageIncomplete"));
          break;
        default:
          setAppUpdateError(friendlyError(cause));
      }
    }
  }

  async function handleCancelAppUpdateDownload() {
    try {
      await cancelAppUpdateDownload();
    } catch (cause) {
      setAppUpdateError(friendlyError(cause));
    }
  }

  function handleUrlChange(nextUrl: string) {
    setUrl(nextUrl);
    setMetadata(null);
    setRetrySource(null);
  }

  function resetInspectedVideo() {
    setMetadata(null);
    setRetrySource(null);
    setCurrentResult(null);
    setSearchQuery("");
  }

  function clearTranscription() {
    if (busy || inspecting) return;
    setUrl("");
    setMetadata(null);
    setRetrySource(null);
    setCurrentResult(null);
    setSearchQuery("");
    setNetworkSpeedBytesPerSecond(null);
    setProgress(initialProgress);
    setTranscriptionElapsedMs(null);
    setError(null);
  }

  async function handleSelectCookiesFile() {
    try {
      const path = await pickCookiesFile();
      if (!path) return;
      setCookiesPath(path);
      persistCookiesPath(path);
      resetInspectedVideo();
      setError(null);
    } catch (cause) {
      setError(friendlyError(cause));
    }
  }

  function handleClearCookiesFile() {
    setCookiesPath("");
    persistCookiesPath("");
    resetInspectedVideo();
    setError(null);
  }

  const deferredSearchQuery = useDeferredValue(searchQuery);
  const searchingTranscript = deferredSearchQuery.trim().length > 0;
  const searchableSegments = useMemo(
    () => searchingTranscript ? result?.segments.map((segment) => segment.text.toLowerCase()) : undefined,
    [result, searchingTranscript],
  );
  const filteredSegments = useMemo(() => {
    if (!result) return [];
    const query = deferredSearchQuery.trim().toLowerCase();
    if (!query) return result.segments;
    return result.segments.filter((_, index) => searchableSegments?.[index].includes(query));
  }, [deferredSearchQuery, result, searchableSegments]);

  const modelDownloadActive = Object.keys(downloadingModel).length > 0;
  const appUpdateInstalling = appUpdateStatus === "installing";
  const foregroundOperationActive = Boolean(
    downloader.active || busy || inspecting || resettingData || deletingModel || historyOperation || modelDownloadActive || installingCuda || installingAccelerator || appUpdateInstalling || refreshingSystem,
  );
  const resumeUrl = metadata?.webpageUrl;
  const resumeDuration = metadata?.duration;
  const resumeSource = JSON.stringify([resumeUrl, resumeDuration, resumeRevision]);
  const checkingResume = Boolean(metadata && !foregroundOperationActive &&
    (resumeCheck?.source !== resumeSource || resumeCheck.pending));
  const operationActive = foregroundOperationActive || checkingResume;
  const resumeStage = !operationActive && resumeCheck?.source === resumeSource
    ? resumeCheck.stage : null;
  const retryAvailable = !operationActive && metadata !== null &&
    retrySource === JSON.stringify([resumeUrl, resumeDuration]);
  useEffect(() => {
    // The lookup itself blocks competing actions, but must not cancel its own
    // effect when checkingResume becomes true.
    if (!resumeUrl || resumeDuration === undefined) {
      resolvedResumeSource.current = null;
      setResumeCheck(null);
      return;
    }
    const source = JSON.stringify([resumeUrl, resumeDuration, resumeRevision]);
    if (foregroundOperationActive || resolvedResumeSource.current === source) return;
    let disposed = false;
    setResumeCheck({ source, pending: true, stage: null });
    getTranscriptionResumeStage(resumeUrl, resumeDuration).then((stage) => {
      if (!disposed) {
        resolvedResumeSource.current = source;
        setResumeCheck({ source, pending: false, stage });
      }
    }).catch((cause) => {
      if (disposed) return;
      resolvedResumeSource.current = source;
      setResumeCheck({ source, pending: false, stage: null });
      if (!isOperationConflict(cause)) setError((previous) => previous ?? friendlyError(cause));
    });
    return () => { disposed = true; };
  }, [resumeUrl, resumeDuration, foregroundOperationActive, resumeRevision]);
  const vramWarning = useMemo(() => {
    if (!selectedModel || backend !== "cuda" || !system) return null;
    if (backend === "cuda" && (!system.cudaSupported || !system.nvidia)) {
      return t("error.cudaUnavailable");
    }
    if (backend === "cuda" && !system.cudaInstallable) {
      return t("settings.cudaDriverIncompatible", {
        driver: system.nvidiaDriverVersion ?? t("hardware.notDetected"),
      });
    }
    if (!system.nvidia || !system.cudaSupported) return null;
    if (!system.cudaEngine) return null;
    if (!selectedCudaDevice) return t("error.cudaDeviceUnavailable");
    const available = selectedCudaDevice.freeMemoryMb;
    if (available === null || available === undefined) {
      return t("error.vramUnreadable");
    }
    if (available !== null && available !== undefined && available < selectedModel.vramRequiredMb) {
      return t("error.vramTooLow", {
        model: getModelCopy(selectedModel, t).label,
        required: `${(selectedModel.vramRequiredMb / 1024).toFixed(1)} GB`,
        available: `${(available / 1024).toFixed(1)} GB`,
      });
    }
    return null;
  }, [backend, selectedCudaDevice, selectedModel, system, t]);
  const acceleratorWarning = useMemo(() => {
    if (!system || isQwenModel(modelId) || backend === "auto" || backend === "cpu" || backend === "cuda") return null;
    if (backend === "vulkan" && !system.computeDevices.some((device) =>
      device.backend === "vulkan" &&
      (!computeTargetId.startsWith("vulkan:") || device.id === computeTargetId),
    )) {
      return t("error.vulkanDeviceUnavailable");
    }
    const accelerator = system.accelerators.find((item) => item.backend === backend);
    if (!accelerator?.installed) {
      return t("error.acceleratorMissing", {
        accelerator: accelerator ? getAcceleratorCopy(accelerator, t).label : backend,
      });
    }
    return null;
  }, [backend, computeTargetId, modelId, system, t]);
  const canStart = Boolean(!operationActive && metadata && selectedModel?.installed && runtimeReady && !acceleratorWarning);
  const modelDownloadBlocked = Boolean(
    backend === "cuda" && !selectedCudaDevice,
  );

  function handleComputeTargetChange(targetId: string) {
    setComputeTargetId(targetId);
    if (targetId === "auto") {
      setBackend("auto");
      return;
    }
    if (targetId === "cpu" || targetId === "metal") {
      setBackend(targetId);
      return;
    }
    const backendFromTarget = targetId.split(":", 1)[0];
    if (backendFromTarget === "cuda" || backendFromTarget === "vulkan") {
      setBackend(backendFromTarget);
      return;
    }
    setError(`Target compute tidak dikenal: ${targetId}`);
  }

  function clearAppUpdateError() {
    setAppUpdateError(null);
  }

  async function handleDownloadVideo() {
    if (operationActive || inspectionOperation.current !== null || !metadata || metadata.source === "Local audio") return;
    const operationId = createOperationId();
    inspectionOperation.current = operationId;
    setInspecting(true);
    setCancellingInspection(false);
    setVideoBytes(0);
    setSavedVideo(null);
    setError(null);
    try {
      const path = await downloadVideo(metadata.webpageUrl, metadata.title, cookiesPath, operationId, ({ bytes }) => {
        if (inspectionOperation.current === operationId) setVideoBytes(bytes);
      });
      setSavedVideo(path);
    } catch (cause) {
      if (errorCode(cause) !== "operation_cancelled") setError(friendlyError(cause));
    } finally {
      inspectionOperation.current = null;
      setVideoBytes(null);
      setInspecting(false);
      setCancellingInspection(false);
    }
  }

  async function inspectVideo() {
    if (operationActive || inspectionOperation.current !== null) return;
    if (!url.trim()) {
      setError(t("error.emptyUrl"));
      return;
    }
    const operationId = createOperationId();
    inspectionOperation.current = operationId;
    setInspecting(true);
    setCancellingInspection(false);
    setError(null);
    setCurrentResult(null);
    try {
      setMetadata(await inspectMedia(url.trim(), cookiesPath, operationId));
      setResumeRevision((revision) => revision + 1);
    } catch (cause) {
      setMetadata(null);
      if (errorCode(cause) === "operation_cancelled") return;
      setError(localizedMetadataError(cause, t));
    } finally {
      inspectionOperation.current = null;
      setInspecting(false);
      setCancellingInspection(false);
    }
  }

  async function importLocalAudio() {
    if (operationActive) return;
    localImportCancelled.current = false;
    setInspecting(true);
    setCancellingInspection(false);
    setError(null);
    try {
      const path = await pickLocalAudio();
      if (!path || localImportCancelled.current) return;
      setMetadata(null);
      setCurrentResult(null);
      setUrl("");
      const operationId = createOperationId();
      inspectionOperation.current = operationId;
      setMetadata(await inspectLocalAudio(path, operationId));
    } catch (cause) {
      const message = friendlyError(cause);
      if (errorCode(cause) !== "operation_cancelled") setError(message);
    } finally {
      inspectionOperation.current = null;
      setInspecting(false);
      setCancellingInspection(false);
    }
  }

  async function handleDownloadModel(id: string, target = computeTargetId) {
    if (operationActive || modelDownloadRequest.current) return;
    const operationId = createOperationId();
    modelDownloadRequest.current = { id, operationId };
    setError(null);
    setDownloadingModel((previous) => ({
      ...previous,
      [id]: { id, downloadedBytes: 0, totalBytes: 0, percent: 0, bytesPerSecond: null },
    }));
    try {
      await downloadModel(id, target, operationId).finally(() => {
        modelDownloadRequest.current = null;
        setNetworkSpeedBytesPerSecond(null);
        setDownloadingModel({});
      });
      await refreshAfterSuccessfulOperation(isQwenModel(id) ? "all" : "models");
    } catch (cause) {
      if (isQwenModel(id)) await refreshAfterMutationFailure();
      const message = friendlyError(cause);
      if (errorCode(cause) !== "operation_cancelled") setError(message);
    }
  }

  async function handleRemoveModel(id: string) {
    if (operationActive) return;
    setDeletingModel(true);
    setError(null);
    try {
      await deleteModel(id);
      if (modelId === id) {
        setModelId("base");
      }
      await refreshAfterSuccessfulOperation("models");
    } catch (cause) {
      setError(friendlyError(cause));
      throw cause;
    } finally {
      setDeletingModel(false);
    }
  }

  async function handleResetUserData() {
    if (operationActive) return;
    setError(null);
    setResettingData(true);
    try {
      await resetUserDataRequest();
      downloader.reset();
      try {
        window.localStorage.removeItem(COOKIES_PATH_STORAGE_KEY);
      } catch {
        // Backend data reset remains successful when WebView storage is unavailable.
      }
      setCookiesPath("");
      setJobCache(null);
      setRetrySource(null);
      setMetadata(null);
      setCurrentResult(null);
      setSearchQuery("");
    } catch (cause) {
      const message = friendlyError(cause);
      if (!isOperationConflict(cause)) {
        // Reset is best-effort: a rejected reset may already have deleted the
        // history and files backing the currently displayed transcript/cache.
        setCurrentResult(null);
        setSearchQuery("");
        setJobCache(null);
        setRetrySource(null);
        setResumeRevision((revision) => revision + 1);
      }
      await refreshAfterMutationFailure();
      setError(message);
      throw cause;
    } finally {
      setResettingData(false);
    }
    await refreshAfterSuccessfulOperation();
  }

  async function handleInstallCuda() {
    if (operationActive || runtimeInstall.current !== null) return;
    if (!system?.cudaSupported || !system.nvidia) {
      setError(t("error.cudaUnavailable"));
      return;
    }
    if (!system.cudaInstallable) {
      setError(t("settings.cudaDriverIncompatible", {
        driver: system.nvidiaDriverVersion ?? t("hardware.notDetected"),
      }));
      return;
    }
    if (installingAccelerator !== null) {
      setError(t("error.installerBusy"));
      return;
    }
    const operationId = createOperationId();
    runtimeInstall.current = { backend: "cuda", operationId };
    setError(null);
    setInstallingCuda(true);
    setCudaDownloadPercent(0);
    setNetworkSpeedBytesPerSecond(null);
    try {
      await installCudaEngine(operationId).finally(() => { runtimeInstall.current = null; });
      await refreshAfterSuccessfulOperation();
    } catch (cause) {
      const message = friendlyError(cause);
      if (errorCode(cause) !== "operation_cancelled") setError(message);
    } finally {
      runtimeInstall.current = null;
      setInstallingCuda(false);
      setNetworkSpeedBytesPerSecond(null);
    }
  }

  async function handleInstallAccelerator(backendToInstall: Exclude<BackendChoice, "auto" | "cpu" | "cuda">) {
    if (operationActive || runtimeInstall.current !== null) return;
    if (installingCuda || installingAccelerator !== null) {
      setError(t("error.installerBusy"));
      return;
    }
    const operationId = createOperationId();
    runtimeInstall.current = { backend: backendToInstall, operationId };
    setError(null);
    setInstallingAccelerator(backendToInstall);
    setAcceleratorDownloadPercent(0);
    setNetworkSpeedBytesPerSecond(null);
    try {
      await installAccelerator(backendToInstall, operationId).finally(() => { runtimeInstall.current = null; });
      await refreshAfterSuccessfulOperation();
    } catch (cause) {
      const message = friendlyError(cause);
      if (errorCode(cause) !== "operation_cancelled") setError(message);
    } finally {
      runtimeInstall.current = null;
      setInstallingAccelerator(null);
      setNetworkSpeedBytesPerSecond(null);
    }
  }

  function stopTranscriptionTimer() {
    const startedAt = transcriptionStartedAtRef.current;
    if (startedAt !== null) setTranscriptionElapsedMs(performance.now() - startedAt);
    transcriptionStartedAtRef.current = null;
    setTranscriptionTimerActive(false);
  }

  async function handleStartTranscription() {
    if (operationActive || checkingResume || transcriptionOperation.current !== null) return;
    if (!metadata) {
      setError(t("error.videoCheckFirst"));
      return;
    }
    if (!selectedModel?.installed) {
      setError(t("error.modelNotDownloaded"));
      return;
    }
    if (!runtimeReady) {
      setError(t("error.runtimeIncomplete"));
      return;
    }
    if (acceleratorWarning) {
      setError(acceleratorWarning);
      return;
    }

    const operationId = createOperationId();
    transcriptionOperation.current = operationId;
    setBusy(true);
    transcriptionStartedAtRef.current = null;
    setTranscriptionElapsedMs(null);
    setTranscriptionTimerActive(false);
    setError(null);
    setCurrentResult(null);
    setNetworkSpeedBytesPerSecond(null);
      setProgress({
        stage: metadata.source === "Local audio" ? "converting" : "downloading",
        messageCode: metadata.source === "Local audio" ? "normalizing_audio" : "preparing_download",
        percent: 0,
      message: "",
      backend: null,
      downloadedBytes: 0,
      totalBytes: null,
      networkBytesPerSecond: null,
      cpuUsagePercent: null,
      gpuUsagePercent: null,
    });
    try {
      const completedResult = await startTranscription({
        url: metadata.webpageUrl,
        title: metadata.title,
        channel: metadata.channel,
        duration: metadata.duration,
        cookiesPath: cookiesPath || null,
        backend,
        computeDeviceId: computeTargetId,
        language,
        modelId,
        keepAudio,
      }, {
        success: { title: t("notification.successTitle"), body: t("notification.transcriptionComplete") },
        completedWithNote: { title: t("notification.noteTitle"), body: t("notification.noteBody") },
        cleanupPending: { title: t("notification.noteTitle"), body: t("notification.cleanupPending") },
        failed: { title: t("notification.failedTitle"), body: t("notification.failedBody") },
        cancelled: { title: t("notification.cancelledTitle"), body: t("notification.cancelledBody") },
      }, operationId);
      transcriptionOperation.current = null;
      stopTranscriptionTimer();
      setCurrentResult(completedResult);
      setRetrySource(null);
      setSearchQuery("");
      await refreshAfterSuccessfulOperation("history");
    } catch (cause) {
      transcriptionOperation.current = null;
      stopTranscriptionTimer();
      await refreshAfterMutationFailure("storage");
      if (errorCode(cause) === "model_invalid") await refreshAfterMutationFailure("models");
      setRetrySource(JSON.stringify([metadata.webpageUrl, metadata.duration]));
      const message = friendlyError(cause);
      if (errorCode(cause) !== "operation_cancelled") {
        setError(
          errorCode(cause) === "media_source_cookie_file"
            ? t("error.sourceCookiesFile")
            : errorCode(cause) === "media_source_js_runtime"
              ? t("error.sourceJsRuntime")
            : errorCode(cause) === "media_source_runtime"
              ? t("error.runtimeIncomplete")
            : errorCode(cause) === "storage_quota_exceeded"
              ? t("error.storageQuotaExceeded")
              : message,
        );
      }
    } finally {
      // Success commits a previously unfinished job; failure/cancel can also
      // create or change retry data. Keep the cache panel lazy, but never stale.
      setJobCache(null);
      setBusy(false);
      setResumeRevision((revision) => revision + 1);
    }
  }

  async function handleCancelJob() {
    if (busy && (progress.stage === "finalizing" || progress.stage === "done")) return;
    try {
      await cancelJobRequest(transcriptionOperation.current ?? modelDownloadRequest.current?.operationId ?? runtimeInstall.current?.operationId);
    } catch (cause) {
      setError(errorCode(cause) === "job_finalizing" ? t("progress.cannotCancelFinalizing") : friendlyError(cause));
    }
  }

  async function handleLoadHistory(id: number) {
    if (operationActive) return;
    setHistoryOperation("reading");
    setError(null);
    try {
      const loadedResult = await loadHistory(id);
      setCurrentResult(loadedResult);
      setTranscriptionElapsedMs(null);
      setTab("transcribe");
      setSearchQuery("");
    } catch (cause) {
      setError(friendlyError(cause));
    } finally {
      setHistoryOperation(null);
    }
  }

  async function handleCancelInspection() {
    if (!inspecting || cancellingInspection) return;
    localImportCancelled.current = true;
    setCancellingInspection(true);
    try {
      if (inspectionOperation.current !== null) await cancelJobRequest(inspectionOperation.current);
    } catch (cause) {
      setCancellingInspection(false);
      setError(friendlyError(cause));
    }
  }

  async function handleLoadJobCache() {
    if (operationActive) return;
    setHistoryOperation("reading");
    setError(null);
    try {
      setJobCache(await listJobCacheRequest());
    } catch (cause) {
      setError(friendlyError(cause));
    } finally {
      setHistoryOperation(null);
    }
  }

  async function handleDiscardJobCache(id: string) {
    if (operationActive) return;
    setHistoryOperation("deleting");
    setError(null);
    try {
      await discardJobCacheRequest(id);
      setJobCache((previous) => previous?.filter((item) => item.id !== id) ?? null);
    } catch (cause) {
      setError(friendlyError(cause));
      await refreshAfterMutationFailure("storage");
      throw cause;
    } finally {
      setHistoryOperation(null);
      setResumeRevision((revision) => revision + 1);
    }
    await refreshAfterSuccessfulOperation("storage");
  }

  async function handleDeleteHistory(ids: number[]) {
    if (operationActive || ids.length === 0) return;
    setHistoryOperation("deleting");
    setError(null);
    try {
      const outcome = await deleteHistoryRequest(ids);
      if (result && outcome.deletedIds.includes(result.historyId)) {
        setCurrentResult(null);
        setSearchQuery("");
      }
      await refreshAfterSuccessfulOperation("history");
      if (outcome.cleanupWarnings.length > 0) {
        setError((previous) => [previous, ...outcome.cleanupWarnings].filter(Boolean).join("\n"));
      }
    } catch (cause) {
      const message = friendlyError(cause);
      await refreshHistoryAfterMutationFailure();
      setError(message);
      throw cause;
    } finally {
      setHistoryOperation(null);
    }
  }

  async function handleListHistoryFiles(id: number) {
    if (operationActive) throw new Error(t("history.operationBusy"));
    setHistoryOperation("reading");
    try { return await listHistoryFilesRequest(id); }
    finally { setHistoryOperation(null); }
  }

  async function handleRevealHistoryFile(id: number, kind: HistoryFileKind) {
    if (operationActive) throw new Error(t("history.operationBusy"));
    setHistoryOperation("revealing");
    try { await revealHistoryFileRequest(id, kind); }
    finally { setHistoryOperation(null); }
  }

  async function handleDeleteHistoryFiles(ids: number[], scope: HistoryFileScope) {
    if (operationActive || ids.length === 0) return;
    setHistoryOperation("deleting");
    setError(null);
    try {
      const outcome = await deleteHistoryFilesRequest(ids, scope);
      if (result && outcome.updatedIds.includes(result.historyId)) {
        // Drop stale transcript/audio immediately; a refresh error must never
        // leave deleted text available to copy or export in the WebView.
        setCurrentResult(null);
        setSearchQuery("");
        try { setCurrentResult(await loadHistory(result.historyId)); }
        catch (cause) { setError(friendlyError(cause)); }
      }
      await refreshAfterSuccessfulOperation("history");
      if (outcome.cleanupWarnings.length) {
        setError((previous) => [previous, ...outcome.cleanupWarnings].filter(Boolean).join("\n"));
      }
    } catch (cause) {
      setError(friendlyError(cause));
      throw cause;
    } finally { setHistoryOperation(null); }
  }

  async function handleExport(kind: "txt" | "srt" | "vtt") {
    if (operationActive || !result || result.transcriptAvailable === false) return;
    setHistoryOperation("exporting");
    try {
      await exportTranscriptFile(result, kind);
    } catch (cause) {
      setError(friendlyError(cause));
    } finally {
      setHistoryOperation(null);
    }
  }

  async function handleLoadMoreHistory() {
    if (operationActive || loadingMoreHistory || !historyHasMore) return;
    setHistoryOperation("reading");
    setLoadingMoreHistory(true);
    setError(null);
    try {
      const page = await listHistory(history.at(-1)?.id ?? null, false);
      setHistory((previous) => {
        const known = new Set(previous.map((item) => item.id));
        return [...previous, ...page.items.filter((item) => !known.has(item.id))];
      });
      setHistoryHasMore(page.hasMore);
    } catch (cause) {
      setError(friendlyError(cause));
    } finally {
      setLoadingMoreHistory(false);
      setHistoryOperation(null);
    }
  }

  async function handleRevealAudio() {
    if (operationActive || !result?.audioPath) return;
    setHistoryOperation("revealing");
    try {
      await revealAudioFile(result.audioPath);
    } catch (cause) {
      setError(friendlyError(cause));
    } finally {
      setHistoryOperation(null);
    }
  }

  async function copyTranscript() {
    if (operationActive || !result || result.transcriptAvailable === false) return;
    const resultToCopy = result;
    const request = ++copyRequestRef.current;
    try {
      await navigator.clipboard.writeText(resultToCopy.text);
      if (request !== copyRequestRef.current) return;
      if (copyTimeoutRef.current !== null) window.clearTimeout(copyTimeoutRef.current);
      setCopiedResult(resultToCopy);
      copyTimeoutRef.current = window.setTimeout(() => {
        copyTimeoutRef.current = null;
        setCopiedResult((current) => current === resultToCopy ? null : current);
      }, 1400);
    } catch (cause) {
      if (request === copyRequestRef.current) setError(friendlyError(cause));
    }
  }

  return {
    jobCache,
    loadJobCache: handleLoadJobCache,
    discardJobCache: handleDiscardJobCache,
    tab,
    setTab,
    url,
    setUrl: handleUrlChange,
    clearTranscription,
    cookiesPath,
    selectCookiesFile: handleSelectCookiesFile,
    clearCookiesFile: handleClearCookiesFile,
    backend,
    computeTargetId,
    setBackend,
    language,
    setLanguage,
    modelId,
    setModelId: (id: string) => {
      setModelId(id);
      if (!supportsModelBackend(id, backend, system)) {
        setBackend("auto"); setComputeTargetId("auto");
      }
    },
    keepAudio,
    setKeepAudio,
    metadata,
    system,
    systemLoading: !systemChecked,
    models,
    history,
    historyTotalCount,
    historyHasMore,
    loadingMoreHistory,
    result,
    searchQuery,
    setSearchQuery,
    progress,
    transcriptionElapsedMs,
    transcriptionStartedAt: transcriptionTimerActive ? transcriptionStartedAtRef.current : null,
    busy,
    operationActive,
    resettingData,
    historyOperation,
    inspecting,
    cancellingInspection,
    error,
    setError,
    downloadingModel,
    copied,
    installingCuda,
    cudaDownloadPercent,
    selectedModel,
    runtimeReady,
    filteredSegments,
    canStart,
    resumeStage,
    checkingResume,
    retryAvailable,
    modelDownloadBlocked,
    vramWarning,
    acceleratorWarning,
    refreshSystem: refreshSystemFromUi,
    inspectVideo,
    downloader,
    downloadVideo: handleDownloadVideo,
    videoBytes,
    savedVideo,
    importLocalAudio,
    cancelInspection: handleCancelInspection,
    downloadModel: handleDownloadModel,
    removeModel: handleRemoveModel,
    resetUserData: handleResetUserData,
    installCuda: handleInstallCuda,
    installAccelerator: handleInstallAccelerator,
    installingAccelerator,
    acceleratorDownloadPercent,
    networkSpeedBytesPerSecond,
    appUpdate,
    appUpdateStatus,
    appUpdateProgress,
    appUpdateError,
    clearAppUpdateError,
    checkForAppUpdate: handleCheckForAppUpdate,
    installAppUpdate: handleInstallAppUpdate,
    cancelAppUpdateDownload: handleCancelAppUpdateDownload,
    startTranscription: handleStartTranscription,
    setComputeTarget: handleComputeTargetChange,
    cancelJob: handleCancelJob,
    loadHistory: handleLoadHistory,
    loadMoreHistory: handleLoadMoreHistory,
    deleteHistory: handleDeleteHistory,
    deleteHistoryFiles: handleDeleteHistoryFiles,
    listHistoryFiles: handleListHistoryFiles,
    revealHistoryFile: handleRevealHistoryFile,
    exportFile: handleExport,
    revealAudio: handleRevealAudio,
    copyTranscript,
  };
}
