import { act, configure, fireEvent, getConfig, render, renderHook, screen, waitFor } from "@testing-library/react";
import { type ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import App from "../App";
import { I18nProvider } from "../i18n";
import type { ModelInfo, SystemStatus, TranscriptResult, TranscriptionNotifications, VideoMetadata } from "../types";
import { useWhisperTube } from "./useWhisperTube";

const services = vi.hoisted(() => ({
  getSystemStatus: vi.fn(),
  getJobStorageUsage: vi.fn().mockResolvedValue(0),
  downloadModel: vi.fn(),
  getTranscriptionResumeStage: vi.fn(),
  cancelJob: vi.fn(),
  listModels: vi.fn(),
  listHistory: vi.fn(),
  listJobCache: vi.fn(),
  discardJobCache: vi.fn(),
  inspectMedia: vi.fn(),
  downloadVideo: vi.fn(),
  inspectLocalAudio: vi.fn(),
  pickLocalAudio: vi.fn(),
  startTranscription: vi.fn(),
  deleteHistory: vi.fn(),
  deleteHistoryFiles: vi.fn(),
  listHistoryFiles: vi.fn(),
  revealHistoryFile: vi.fn(),
  deleteModel: vi.fn(),
  loadHistory: vi.fn(),
  resetUserData: vi.fn(),
  checkForAppUpdate: vi.fn(),
  disposeAppUpdate: vi.fn().mockResolvedValue(undefined),
  installAppUpdate: vi.fn(),
  installAccelerator: vi.fn(),
  installCudaEngine: vi.fn(),
  subscribeToProgress: vi.fn(),
  subscribeToModelDownload: vi.fn(),
  subscribeToCudaDownload: vi.fn(),
  subscribeToAcceleratorDownload: vi.fn(),
}));

vi.mock("../services/tauri", () => ({
  ...services,
  exportTranscriptFile: vi.fn(),
  pickCookiesFile: vi.fn(),
  revealAudioFile: vi.fn(),
}));

const system: SystemStatus = {
  qwenBackends: ["auto", "cpu", "cuda"],
  ytDlp: true,
  ffmpeg: true,
  cpuEngine: true,
  cudaEngine: false,
  cudaSupported: false,
  nvidia: false,
  gpuName: null,
  gpuMemoryMb: null,
  gpuFreeMemoryMb: null,
  availableMemoryMb: 8192,
  nvidiaDriverVersion: null,
  cudaInstallable: false,
  cpuThreads: 8,
  recommendation: "CPU",
  recommendedModelId: "base",
  recommendedBackend: "auto",
  accelerators: [],
  computeDevices: [],
  jobStorageBytes: 0,
  jobStorageLimitBytes: 20 * 1024 * 1024 * 1024,
};

const models: ModelInfo[] = [{
  id: "base",
  label: "Fast",
  description: "Test model",
  sizeMb: 100,
  vramRequiredMb: 0,
  installed: true,
}];

const cudaDevice = {
  id: "cuda:0", backend: "cuda", name: "Visible NVIDIA", vendor: "nvidia",
  deviceIndex: 0, integrated: false, totalMemoryMb: 8192, freeMemoryMb: 4096,
};

const metadata: VideoMetadata = {
  id: "video-id",
  title: "Test video",
  channel: "Test channel",
  duration: 60,
  thumbnail: null,
  webpageUrl: "https://www.youtube.com/watch?v=test",
  availability: null,
  source: "YouTube",
};

const transcript: TranscriptResult = {
  historyId: 1,
  title: metadata.title,
  channel: metadata.channel,
  language: "id",
  duration: metadata.duration,
  model: "base",
  backend: "cpu",
  segments: [],
  text: "Transkripsi selesai",
  txtPath: "C:/tmp/transcript.txt",
  srtPath: "C:/tmp/transcript.srt",
  vttPath: "C:/tmp/transcript.vtt",
  audioPath: null,
};

function wrapper({ children }: { children: ReactNode }) {
  return <I18nProvider>{children}</I18nProvider>;
}

describe("useWhisperTube", () => {
  it("downloads the inspected URL without starting transcription and clears the saved path on edit", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl("https://youtu.be/video-id"));
    await act(async () => result.current.inspectVideo());
    services.downloadVideo.mockResolvedValueOnce("/movies/test.mp4");
    await act(async () => result.current.downloadVideo());
    expect(services.downloadVideo).toHaveBeenCalledWith(metadata.webpageUrl, metadata.title, expect.any(String), expect.any(String), expect.any(Function));
    expect(result.current.savedVideo).toBe("/movies/test.mp4");
    expect(result.current.metadata).toEqual(metadata);
    expect(services.startTranscription).not.toHaveBeenCalled();
    act(() => result.current.setUrl(""));
    expect(result.current.savedVideo).toBeNull();
  });

  it("cancels the matching video download and ignores late progress", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    let finish!: (path: null) => void;
    services.downloadVideo.mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    let pending!: Promise<void>;
    act(() => { pending = result.current.downloadVideo(); });
    const [, , , id, progress] = services.downloadVideo.mock.calls.at(-1)!;
    act(() => progress({ bytes: 512 }));
    expect(result.current.videoBytes).toBe(512);
    expect(result.current.operationActive).toBe(true);
    await act(async () => result.current.cancelInspection());
    expect(services.cancelJob).toHaveBeenCalledWith(id);
    await act(async () => { finish(null); await pending; });
    act(() => progress(1024));
    expect(result.current.videoBytes).toBeNull();
    expect(result.current.savedVideo).toBeNull();
    expect(result.current.operationActive).toBe(false);
  });

  it("runs Qwen on its own runtime without requiring a Whisper CPU engine", async () => {
    services.getSystemStatus.mockResolvedValue({ ...system, cpuEngine: false, qwenRuntime: true });
    services.listModels.mockResolvedValue([...models, { ...models[0], id: "qwen3-asr-1.7b-q8_0" }]);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.models).toHaveLength(2));
    expect(services.listModels).toHaveBeenCalledExactlyOnceWith(true);
    act(() => result.current.setModelId("qwen3-asr-1.7b-q8_0"));
    expect(result.current.runtimeReady).toBe(true);
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await waitFor(() => expect(result.current.checkingResume).toBe(false));
    expect(result.current.canStart).toBe(true);
    await act(async () => result.current.startTranscription());
    expect(services.startTranscription).toHaveBeenCalledWith(expect.objectContaining({ modelId: "qwen3-asr-1.7b-q8_0", backend: "auto" }), expect.objectContaining({ success: expect.any(Object), failed: expect.any(Object), cancelled: expect.any(Object) }), expect.any(String));
  });
  it("resets an unsupported Vulkan selection when switching to Qwen", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setComputeTarget("vulkan:0"));
    act(() => result.current.setModelId("qwen3-asr-1.7b-q8_0"));
    expect(result.current.backend).toBe("auto");
    expect(result.current.computeTargetId).toBe("auto");
  });
  it.each([false, true])("uses Qwen architecture capabilities when switching from Whisper Metal (Apple Silicon: %s)", async (appleSilicon) => {
    services.getSystemStatus.mockResolvedValue({ ...system,
      qwenBackends: appleSilicon ? ["auto", "cpu", "metal"] : ["auto", "cpu"],
    });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).not.toBeNull());
    act(() => result.current.setComputeTarget("metal"));
    act(() => result.current.setModelId("qwen3-asr-1.7b-q8_0"));
    expect(result.current.backend).toBe(appleSilicon ? "metal" : "auto");
    expect(result.current.computeTargetId).toBe(appleSilicon ? "metal" : "auto");
  });

  it.each([
    { appleSilicon: false, whisperMetalInstalled: true },
    { appleSilicon: true, whisperMetalInstalled: false },
    { appleSilicon: true, whisperMetalInstalled: true },
  ])("gates Qwen Metal independently of Whisper's accelerator: %j", async ({ appleSilicon, whisperMetalInstalled }) => {
    services.getSystemStatus.mockResolvedValue({ ...system, cpuEngine: false,
      qwenBackends: appleSilicon ? ["auto", "cpu", "metal"] : ["auto", "cpu"],
      accelerators: [{ backend: "metal", installed: whisperMetalInstalled }],
    });
    services.listModels.mockResolvedValue([...models, { ...models[0], id: "qwen3-asr-1.7b-q8_0" }]);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.models).toHaveLength(2));
    act(() => result.current.setModelId("qwen3-asr-1.7b-q8_0"));
    // Also defend against a stale/programmatic target, beyond hiding the option.
    act(() => result.current.setComputeTarget("metal"));
    expect(result.current.runtimeReady).toBe(appleSilicon);
    expect(result.current.acceleratorWarning).toBeNull();
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await waitFor(() => expect(result.current.checkingResume).toBe(false));
    expect(result.current.canStart).toBe(appleSilicon);
    await act(async () => result.current.startTranscription());
    expect(services.startTranscription).toHaveBeenCalledTimes(appleSilicon ? 1 : 0);
  });
  beforeEach(() => {
    window.localStorage.clear();
    vi.clearAllMocks();
    services.getSystemStatus.mockResolvedValue(system);
    services.getTranscriptionResumeStage.mockReset().mockResolvedValue(null);
    services.cancelJob.mockResolvedValue(undefined);
    services.downloadModel.mockReset().mockResolvedValue(undefined);
    services.listModels.mockResolvedValue(models);
    services.listHistory.mockResolvedValue({ items: [], hasMore: false, totalCount: 0 });
    services.listJobCache.mockResolvedValue([]);
    services.discardJobCache.mockResolvedValue(undefined);
    services.inspectMedia.mockResolvedValue(metadata);
    services.pickLocalAudio.mockReset().mockResolvedValue(null);
    services.inspectLocalAudio.mockReset();
    services.startTranscription.mockResolvedValue(transcript);
    services.loadHistory.mockResolvedValue(transcript);
    services.deleteHistory.mockResolvedValue({ deletedIds: [1], cleanupWarnings: [] });
    services.deleteHistoryFiles.mockResolvedValue({ updatedIds: [1], cleanupWarnings: [] });
    services.listHistoryFiles.mockResolvedValue([]);
    services.revealHistoryFile.mockResolvedValue(undefined);
    services.checkForAppUpdate.mockResolvedValue(null);
    const unlisten = vi.fn();
    services.subscribeToProgress.mockResolvedValue(unlisten);
    services.subscribeToModelDownload.mockResolvedValue(unlisten);
    services.subscribeToCudaDownload.mockResolvedValue(unlisten);
    services.subscribeToAcceleratorDownload.mockResolvedValue(unlisten);
  });

  it("disposes updater ownership when the application hook unmounts", async () => {
    const { result, unmount } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    expect(services.disposeAppUpdate).not.toHaveBeenCalled();
    unmount();
    expect(services.disposeAppUpdate).toHaveBeenCalledOnce();
  });

  it("keeps an installed runtime usable when storage usage is unavailable", async () => {
    services.getSystemStatus.mockResolvedValue({ ...system, jobStorageBytes: null });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system?.jobStorageBytes).toBeNull());
    expect(result.current.runtimeReady).toBe(true);
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    expect(result.current.canStart).toBe(true);
  });

  it("transcribes local audio without a downloader or URL", async () => {
    services.getSystemStatus.mockResolvedValue({ ...system, ytDlp: false });
    const local = { ...metadata, title: "Recording.mp3", source: "Local audio", webpageUrl: "file:///recording.mp3?size=100&modified=123" };
    services.pickLocalAudio.mockResolvedValue("D:/Recording.mp3");
    services.inspectLocalAudio.mockResolvedValue(local);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).not.toBeNull());
    await act(async () => result.current.importLocalAudio());
    await waitFor(() => expect(result.current.canStart).toBe(true));
    expect(result.current.metadata).toEqual(local);
    expect(services.inspectMedia).not.toHaveBeenCalled();
    await act(async () => result.current.startTranscription());
    expect(services.startTranscription).toHaveBeenCalledWith(expect.objectContaining({ url: local.webpageUrl, title: local.title, duration: 60 }), expect.anything(), expect.any(String));
  });

  it("keeps the previous source when the audio picker is dismissed and reports invalid audio", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.importLocalAudio());
    expect(result.current.metadata).toEqual(metadata);
    expect(services.inspectLocalAudio).not.toHaveBeenCalled();
    services.pickLocalAudio.mockResolvedValue("D:/broken.mp3");
    services.inspectLocalAudio.mockRejectedValue(new Error("Audio rusak"));
    await act(async () => result.current.importLocalAudio());
    expect(result.current.metadata).toBeNull();
    expect(result.current.error).toContain("Audio rusak");
    expect(result.current.inspecting).toBe(false);
  });

  it("does not start local inspection when selection was cancelled while the picker was open", async () => {
    let select!: (path: string) => void;
    services.pickLocalAudio.mockReturnValueOnce(new Promise<string>((resolve) => { select = resolve; }));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    let pending!: Promise<void>;
    act(() => { pending = result.current.importLocalAudio(); });
    await act(async () => result.current.cancelInspection());
    await act(async () => { select("D:/recording.mp3"); await pending; });
    expect(services.inspectLocalAudio).not.toHaveBeenCalled();
    expect(result.current.inspecting).toBe(false);
    expect(result.current.cancellingInspection).toBe(false);
  });

  it.each([
    ["en", "Transcription complete. Your transcript is ready in WhisperTube."],
    ["id", "Transkripsi selesai. Hasilnya siap dibuka di WhisperTube."],
    ["zh", "转录已完成。请在 WhisperTube 中查看结果。"],
  ])("passes generic %s notification copy without leaking video metadata", async (language, message) => {
    window.localStorage.setItem("whispertube.ui-language", language);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    expect(services.startTranscription).toHaveBeenCalledOnce();
    const notifications = services.startTranscription.mock.calls[0][1];
    expect(notifications).toEqual({
      success: { title: expect.any(String), body: message },
      completedWithNote: { title: expect.any(String), body: expect.any(String) },
      cleanupPending: { title: expect.any(String), body: expect.any(String) },
      failed: { title: expect.any(String), body: expect.any(String) },
      cancelled: { title: expect.any(String), body: expect.any(String) },
    });
    expect(JSON.stringify(notifications)).not.toContain(metadata.title);
    expect(JSON.stringify(notifications)).not.toContain(metadata.webpageUrl);
    const copies = Object.values(notifications as TranscriptionNotifications);
    expect(new Set(copies.map(copy => copy.title)).size).toBe(4);
    expect(result.current.result).toEqual(transcript);
  });

  it("reports subscription failure without an unhandled rejection", async () => {
    const warning = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    services.subscribeToProgress.mockRejectedValueOnce(new Error("Progress subscription unavailable"));
    try {
      const { result } = renderHook(() => useWhisperTube(), { wrapper });
      await waitFor(() => expect(result.current.error).toContain("Progress subscription unavailable"));
      expect(warning).toHaveBeenCalled();
    } finally { warning.mockRestore(); }
  });

  it("preserves a shared startup refresh error across StrictMode effect replay", async () => {
    services.getSystemStatus.mockRejectedValueOnce(new Error("Startup hardware query unavailable"));
    const previous = getConfig().reactStrictMode;
    configure({ reactStrictMode: true });
    try {
      const { result } = renderHook(() => useWhisperTube(), { wrapper });
      await waitFor(() => expect(result.current.error).toContain("Startup hardware query unavailable"));
      expect(services.getSystemStatus).toHaveBeenCalledOnce();
      expect(services.listModels).toHaveBeenCalledExactlyOnceWith();
    } finally { configure({ reactStrictMode: previous }); }
  });

  it("releases a subscription that finishes registering after unmount", async () => {
    let resolve!: (unlisten: () => void) => void;
    services.subscribeToProgress.mockReturnValueOnce(new Promise<() => void>((done) => { resolve = done; }));
    const { result, unmount } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    unmount();
    const unlisten = vi.fn();
    await act(async () => resolve(unlisten));
    expect(unlisten).toHaveBeenCalledOnce();
  });

  it("reports the start and final elapsed time without ticking the full workspace", async () => {
    let finish!: (value: TranscriptResult) => void;
    services.startTranscription.mockReturnValueOnce(new Promise<TranscriptResult>((resolve) => { finish = resolve; }));
    const { result, unmount } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await waitFor(() => expect(result.current.checkingResume).toBe(false));
    let pending!: Promise<void>;
    act(() => { pending = result.current.startTranscription(); });
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "performance"] });
    try {
      const emit = services.subscribeToProgress.mock.calls[0][0];
      const operationId = services.startTranscription.mock.calls[0][2];
      act(() => emit({ ...result.current.progress, operationId, stage: "transcribing", backend: "vulkan", percent: 64 }));
      expect(result.current.transcriptionElapsedMs).toBe(0);
      expect(result.current.transcriptionStartedAt).toBe(0);
      act(() => emit({ ...result.current.progress, backend: null, percent: 60 }));
      expect(result.current.progress).toMatchObject({ backend: "vulkan", percent: 64 });
      act(() => emit({ ...result.current.progress, backend: "cpu", percent: 70 }));
      expect(result.current.progress).toMatchObject({ backend: "cpu", percent: 70 });
      act(() => vi.advanceTimersByTime(999));
      expect(result.current.transcriptionElapsedMs).toBe(0);
      act(() => vi.advanceTimersByTime(1));
      expect(result.current.transcriptionElapsedMs).toBe(0);
      await act(async () => { finish(transcript); await pending; });
      act(() => emit({ ...result.current.progress, operationId, stage: "transcribing", percent: 87 }));
      expect(vi.getTimerCount()).toBe(0);
      expect(result.current.transcriptionStartedAt).toBeNull();
      expect(services.getSystemStatus).toHaveBeenCalledOnce();
      expect(services.getJobStorageUsage).toHaveBeenCalledOnce();
      act(() => vi.advanceTimersByTime(5000));
      expect(result.current.transcriptionElapsedMs).toBe(1000);
    } finally {
      finish(transcript);
      unmount();
      vi.useRealTimers();
    }
  });

  it("keeps Cancel available when an older transcription sends a terminal event", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    const first = services.startTranscription.mock.calls[0][2];
    let finish!: (value: TranscriptResult) => void;
    services.startTranscription.mockReturnValueOnce(new Promise<TranscriptResult>((resolve) => { finish = resolve; }));
    let pending!: Promise<void>;
    act(() => { pending = result.current.startTranscription(); });
    const second = services.startTranscription.mock.calls[1][2];
    expect(second).not.toBe(first);
    const emit = services.subscribeToProgress.mock.calls[0][0];
    act(() => emit({ ...result.current.progress, operationId: first, stage: "done" }));
    expect(result.current.progress.stage).toBe("downloading");
    await act(async () => result.current.cancelJob());
    expect(services.cancelJob).toHaveBeenCalledOnce();
    await act(async () => { finish(transcript); await pending; });
  });

  it.each(["cuda", "vulkan"] as const)("ignores idle and old progress events for %s installs", async (backend) => {
    services.getSystemStatus.mockResolvedValue({ ...system, nvidia: true, cudaSupported: true, cudaInstallable: true });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system?.cudaInstallable).toBe(true));
    const command = backend === "cuda" ? services.installCudaEngine : services.installAccelerator;
    const emit = (backend === "cuda" ? services.subscribeToCudaDownload : services.subscribeToAcceleratorDownload).mock.calls[0][0];
    const install = () => backend === "cuda" ? result.current.installCuda() : result.current.installAccelerator(backend);
    const percent = () => backend === "cuda" ? result.current.cudaDownloadPercent : result.current.acceleratorDownloadPercent;
    const progress = { backend, percent: 75, downloadedBytes: 75, totalBytes: 100, bytesPerSecond: 10 };
    command.mockResolvedValueOnce(undefined);
    await act(async () => install());
    const idIndex = backend === "cuda" ? 0 : 1;
    const first = command.mock.calls[0][idIndex];
    act(() => emit({ ...progress, operationId: first }));
    expect(percent()).toBe(0);

    let finish!: () => void;
    command.mockReturnValueOnce(new Promise<void>((resolve) => { finish = resolve; }));
    let pending!: Promise<void>;
    act(() => { pending = install(); });
    const second = command.mock.calls[1][idIndex];
    expect(second).not.toBe(first);
    act(() => emit({ ...progress, operationId: first }));
    expect(percent()).toBe(0);
    act(() => emit({ ...progress, operationId: second }));
    expect(percent()).toBe(75);
    await act(async () => { finish(); await pending; });
  });

  it("ignores late model progress both when idle and during a newer download of the same model", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    const emit = services.subscribeToModelDownload.mock.calls[0][0];
    await act(async () => result.current.downloadModel("base"));
    const first = services.downloadModel.mock.calls[0][2];
    const progress = { id: "base", percent: 75, downloadedBytes: 75, totalBytes: 100, bytesPerSecond: 10 };
    expect(result.current.operationActive).toBe(false);
    act(() => emit({ ...progress, operationId: first }));
    expect(result.current.operationActive).toBe(false);

    let finish!: () => void;
    services.downloadModel.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve; }));
    let pending!: Promise<void>;
    act(() => { pending = result.current.downloadModel("base"); });
    const second = services.downloadModel.mock.calls[1][2];
    expect(second).not.toBe(first);
    act(() => emit({ ...progress, operationId: first }));
    expect(result.current.downloadingModel.base.percent).toBe(0);
    act(() => emit({ ...progress, operationId: second }));
    expect(result.current.downloadingModel.base.percent).toBe(75);
    await act(async () => { finish(); await pending; });
    expect(result.current.operationActive).toBe(false);
  });

  it("continues releasing other subscriptions if one cleanup throws", async () => {
    const warning = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const release = vi.fn();
    services.subscribeToProgress.mockResolvedValueOnce(() => { throw new Error("cleanup unavailable"); });
    services.subscribeToModelDownload.mockResolvedValueOnce(release);
    try {
      const { result, unmount } = renderHook(() => useWhisperTube(), { wrapper });
      await waitFor(() => expect(result.current.system).toEqual(system));
      unmount();
      expect(release).toHaveBeenCalledOnce();
      expect(warning).toHaveBeenCalled();
    } finally { warning.mockRestore(); }
  });

  it.each([null, 0, 8192, "missing"] as const)("uses only the explicit CUDA adapter's memory (%s)", async (free) => {
    services.getSystemStatus.mockResolvedValue({ ...system, nvidia: true, cudaSupported: true,
      cudaInstallable: true, cudaEngine: true, gpuFreeMemoryMb: free === 8192 ? 0 : 8192,
      computeDevices: free === "missing" ? [] : [{ id: "cuda:1", backend: "cuda", name: "Second GPU",
        vendor: "nvidia", deviceIndex: 1, integrated: false, totalMemoryMb: 8192, freeMemoryMb: free }] });
    services.listModels.mockResolvedValue([{ ...models[0], vramRequiredMb: 4096 }]);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system?.cudaEngine).toBe(true));
    act(() => { result.current.setComputeTarget("cuda:1"); result.current.setUrl(metadata.webpageUrl); });
    await act(async () => result.current.inspectVideo());
    if (free === 8192) {
      expect(result.current.vramWarning).toBeNull();
      expect(result.current.modelDownloadBlocked).toBe(false);
      expect(result.current.canStart).toBe(true);
    } else {
      expect(result.current.vramWarning).toContain(free === "missing" ? "CUDA device is unavailable" : free === 0 ? "but only 0.0 GB" : "VRAM could not be read");
      expect(result.current.modelDownloadBlocked).toBe(free === "missing");
      expect(result.current.canStart).toBe(free !== "missing");
    }
  });

  it("blocks unavailable CUDA while keeping Auto usable on CPU", async () => {
    services.getSystemStatus.mockResolvedValue({ ...system, nvidia: true, cudaSupported: true,
      cudaInstallable: true, cudaEngine: true, gpuFreeMemoryMb: 8192, computeDevices: [] });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system?.cudaEngine).toBe(true));
    act(() => { result.current.setComputeTarget("cuda"); result.current.setUrl(metadata.webpageUrl); });
    await act(async () => result.current.inspectVideo());
    expect(result.current.runtimeReady).toBe(false);
    expect(result.current.vramWarning).toContain("CUDA device is unavailable");
    expect(result.current.canStart).toBe(false);
    act(() => result.current.setComputeTarget("auto"));
    expect(result.current.runtimeReady).toBe(true);
    expect(result.current.canStart).toBe(true);
  });

  it.each(["success", "failure", "cancel"])("invalidates the lazy cache snapshot after transcription %s", async (outcome) => {
    const entry = { id: "unfinished", title: "Video", sourceUrl: metadata.webpageUrl, bytes: 1024, modifiedAt: "2026-10-23T00:00:00Z" };
    services.listJobCache.mockResolvedValue([entry]);
    const failure = "Pembersihan proses belum terverifikasi: wait failed. Penyebab awal: Proses dibatalkan.";
    if (outcome !== "success") services.startTranscription.mockRejectedValueOnce(outcome === "cancel"
      ? { code: "operation_cancelled", detail: "Job dibatalkan." }
      : { code: "backend_error", detail: failure });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    await act(async () => result.current.loadJobCache());
    expect(result.current.jobCache).toEqual([entry]);
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    expect(result.current.jobCache).toBeNull();
    expect(services.listJobCache).toHaveBeenCalledOnce();
    expect(result.current.busy).toBe(false);
    expect(result.current.error).toBe(outcome === "failure" ? failure : null);
  });

  it.each(["RAM tidak cukup", "Job dibatalkan.", "Proses melewati batas waktu"])("offers persisted resume after transcription fails: %s", async (message) => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    expect(result.current.resumeStage).toBeNull();
    services.getTranscriptionResumeStage.mockResolvedValue("audio");
    services.startTranscription.mockRejectedValueOnce(message === "Job dibatalkan."
      ? { code: "operation_cancelled", detail: message }
      : new Error(message));
    await act(async () => result.current.startTranscription());
    await waitFor(() => expect(result.current.resumeStage).toBe("audio"));
    expect(result.current.canStart).toBe(true);
    act(() => result.current.setLanguage("en"));
    expect(result.current.resumeStage).toBe("audio"); // Audio is reusable with different inference settings.
  });

  it("waits for a manually cancelled job to settle before offering resume", async () => {
    let rejectJob!: (error: unknown) => void;
    services.startTranscription.mockReturnValueOnce(new Promise((_, reject) => { rejectJob = reject; }));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    let job!: Promise<void>;
    act(() => { job = result.current.startTranscription(); });
    services.getTranscriptionResumeStage.mockResolvedValue("audio");
    await act(async () => result.current.cancelJob());
    expect(services.cancelJob).toHaveBeenCalledOnce();
    expect(result.current.busy).toBe(true);
    expect(result.current.resumeStage).toBeNull();
    await act(async () => { rejectJob({ code: "operation_cancelled", detail: "Job dibatalkan." }); await job; });
    await waitFor(() => expect(result.current.resumeStage).toBe("audio"));
  });

  it.each(["finalizing", "done"] as const)("does not send Cancel during %s, but permits cancellation of subsequent operations", async (stage) => {
    let finish!: (value: TranscriptResult) => void;
    services.startTranscription.mockReturnValueOnce(new Promise<TranscriptResult>((resolve) => { finish = resolve; }));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await waitFor(() => expect(result.current.checkingResume).toBe(false));
    let pending!: Promise<void>;
    act(() => { pending = result.current.startTranscription(); });
    const operationId = services.startTranscription.mock.calls[0][2];
    act(() => services.subscribeToProgress.mock.calls[0][0]({ ...result.current.progress, operationId, stage }));
    await act(async () => result.current.cancelJob());
    expect(services.cancelJob).not.toHaveBeenCalled();
    expect(result.current.busy).toBe(true);
    await act(async () => { finish(transcript); await pending; });
    expect(result.current.result).toEqual(transcript);
    expect(result.current.error).toBeNull();
    // A retained done event must not suppress model/runtime cancellation.
    await act(async () => result.current.cancelJob());
    expect(services.cancelJob).toHaveBeenCalledOnce();
  });

  it("explains a finalization rejection when Cancel races the progress event", async () => {
    services.cancelJob.mockRejectedValueOnce({ code: "job_finalizing", detail: "native detail" });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    await act(async () => result.current.cancelJob());
    expect(result.current.error).toBe("Saving the result; cancellation is no longer available.");
  });

  it("finds saved downloads after reopening and clears resume after cache discard", async () => {
    services.getTranscriptionResumeStage.mockResolvedValue("download");
    const first = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(first.result.current.system).toEqual(system));
    act(() => first.result.current.setUrl(metadata.webpageUrl));
    await act(async () => first.result.current.inspectVideo());
    expect(first.result.current.resumeStage).toBe("download");
    first.unmount();
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    expect(result.current.resumeStage).toBe("download");
    services.getTranscriptionResumeStage.mockResolvedValue(null);
    await act(async () => result.current.discardJobCache("unfinished"));
    await waitFor(() => expect(result.current.resumeStage).toBeNull());
  });

  it("does not promise resume after a failure that saved no reusable files", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    services.startTranscription.mockRejectedValueOnce(new Error("RAM tidak cukup"));
    await act(async () => result.current.startTranscription());
    expect(result.current.resumeStage).toBeNull();
    expect(result.current.retryAvailable).toBe(true);
    expect(result.current.canStart).toBe(true);
    await act(async () => result.current.startTranscription());
    expect(result.current.retryAvailable).toBe(false);
    expect(result.current.result).toEqual(transcript);
  });

  it("blocks storage mutations while the resume reader is still pending", async () => {
    let finish!: (stage: string | null) => void;
    services.getTranscriptionResumeStage.mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    expect(result.current.checkingResume).toBe(true);
    expect(result.current.operationActive).toBe(true);
    await act(async () => {
      await result.current.resetUserData();
      await result.current.deleteHistory([1]);
    });
    expect(services.resetUserData).not.toHaveBeenCalled();
    expect(services.deleteHistory).not.toHaveBeenCalled();
    await act(async () => finish(null));
    expect(result.current.operationActive).toBe(false);
    expect(result.current.checkingResume).toBe(false);
    expect(services.getTranscriptionResumeStage).toHaveBeenCalledOnce();
    await act(async () => result.current.resetUserData());
    expect(services.resetUserData).toHaveBeenCalledOnce();
  });

  it.each(["operation_conflict", "backend_error"])("retries a failed resume lookup (%s) after checking the same video again", async (code) => {
    services.getTranscriptionResumeStage
      .mockRejectedValueOnce({ code, detail: "fixture lookup failure" })
      .mockResolvedValue("audio");
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await waitFor(() => expect(result.current.checkingResume).toBe(false));
    expect(result.current.operationActive).toBe(false);
    expect(result.current.error).toBe(code === "operation_conflict" ? null : "fixture lookup failure");
    expect(result.current.canStart).toBe(true);
    expect(result.current.resumeStage).toBeNull();
    expect(services.getTranscriptionResumeStage).toHaveBeenCalledOnce();

    await act(async () => result.current.inspectVideo());

    expect(services.getTranscriptionResumeStage).toHaveBeenCalledTimes(2);
    expect(result.current.resumeStage).toBe("audio");
  });

  it("ignores a late resume lookup for a different video", async () => {
    let finishOld!: (stage: string) => void;
    services.getTranscriptionResumeStage.mockReturnValueOnce(new Promise((resolve) => { finishOld = resolve; }));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    expect(result.current.checkingResume).toBe(true);
    expect(result.current.canStart).toBe(false);
    services.inspectMedia.mockResolvedValueOnce({ ...metadata, webpageUrl: "https://www.youtube.com/watch?v=other" });
    act(() => result.current.setUrl("https://www.youtube.com/watch?v=other"));
    await act(async () => result.current.inspectVideo());
    await act(async () => finishOld("audio"));
    expect(result.current.resumeStage).toBeNull();
    expect(result.current.checkingResume).toBe(false);
  });

  it("discards only the selected unfinished job and refreshes storage without resetting models/history", async () => {
    const entry = { id: "unfinished", title: "Video", sourceUrl: "https://www.youtube.com/watch?v=test", bytes: 1024, modifiedAt: "2026-10-22T00:00:00Z" };
    services.listJobCache.mockResolvedValue([entry]);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    await act(async () => result.current.loadJobCache());
    expect(result.current.jobCache).toEqual([entry]);
    await act(async () => result.current.discardJobCache(entry.id));
    expect(services.discardJobCache).toHaveBeenCalledWith(entry.id);
    expect(result.current.jobCache).toEqual([]);
    expect(services.resetUserData).not.toHaveBeenCalled();
    expect(services.deleteHistory).not.toHaveBeenCalled();
    expect(services.deleteModel).not.toHaveBeenCalled();
    expect(services.getSystemStatus).toHaveBeenCalledOnce();
    expect(services.getJobStorageUsage).toHaveBeenCalledOnce();
    expect(services.listHistory).toHaveBeenCalledOnce();
  });

  it("does not let a late update check overwrite the installing status", async () => {
    const update = { version: "0.3.0", notes: null, date: null };
    services.checkForAppUpdate.mockResolvedValueOnce(update);
    let finishCheck!: (value: typeof update) => void;
    let finishInstall!: () => void;
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.appUpdate).toEqual(update));
    services.checkForAppUpdate.mockReturnValueOnce(new Promise((resolve) => { finishCheck = resolve; }));
    services.installAppUpdate.mockReturnValueOnce(new Promise<void>((resolve) => { finishInstall = resolve; }));
    let checking!: Promise<void>;
    let installing!: Promise<void>;
    act(() => { checking = result.current.checkForAppUpdate(); });
    act(() => { installing = result.current.installAppUpdate(); });
    expect(result.current.appUpdateStatus).toBe("installing");
    await act(async () => { finishCheck(update); await checking; });
    expect(result.current.appUpdateStatus).toBe("installing");
    await act(async () => { finishInstall(); await installing; });
    expect(result.current.appUpdateStatus).toBe("up-to-date");
  });

  it("keeps a completed transcription when the following history refresh fails", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));

    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    services.listHistory.mockRejectedValueOnce(new Error("History tidak tersedia"));

    await act(async () => result.current.startTranscription());

    expect(result.current.result).toEqual(transcript);
    expect(result.current.error).toContain("operation succeeded");
    expect(result.current.error).toContain("History tidak tersedia");
  });

  it("ties the copied indicator to the transcript that was copied", async () => {
    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });
    try {
      const first = { ...transcript, historyId: 1, text: "Transkrip pertama" };
      const second = { ...transcript, historyId: 2, text: "Transkrip kedua" };
      services.loadHistory.mockResolvedValueOnce(first).mockResolvedValueOnce(second);
      const { result } = renderHook(() => useWhisperTube(), { wrapper });
      await waitFor(() => expect(result.current.system).toEqual(system));

      await act(async () => result.current.loadHistory(1));
      vi.useFakeTimers();
      await act(async () => result.current.copyTranscript());
      expect(writeText).toHaveBeenCalledWith("Transkrip pertama");
      expect(result.current.copied).toBe(true);
      act(() => vi.advanceTimersByTime(1000));
      await act(async () => result.current.copyTranscript());
      act(() => vi.advanceTimersByTime(400));
      expect(result.current.copied).toBe(true);
      act(() => vi.advanceTimersByTime(1000));
      expect(result.current.copied).toBe(false);
      await act(async () => result.current.copyTranscript());
      expect(result.current.copied).toBe(true);

      await act(async () => result.current.loadHistory(2));
      expect(result.current.result?.historyId).toBe(2);
      expect(result.current.copied).toBe(false);
    } finally {
      vi.useRealTimers();
      if (originalClipboard) {
        Object.defineProperty(navigator, "clipboard", originalClipboard);
      } else {
        Reflect.deleteProperty(navigator, "clipboard");
      }
    }
  });

  it("ignores a late clipboard completion after another transcript was copied", async () => {
    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    let finishFirst!: () => void;
    const writeText = vi.fn()
      .mockReturnValueOnce(new Promise<void>((resolve) => { finishFirst = resolve; }))
      .mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    try {
      services.loadHistory.mockResolvedValueOnce({ ...transcript, historyId: 1 })
        .mockResolvedValueOnce({ ...transcript, historyId: 2 });
      const { result } = renderHook(() => useWhisperTube(), { wrapper });
      await waitFor(() => expect(result.current.system).toEqual(system));
      await act(async () => result.current.loadHistory(1));
      let firstCopy!: Promise<void>;
      act(() => { firstCopy = result.current.copyTranscript(); });
      await act(async () => result.current.loadHistory(2));
      await act(async () => result.current.copyTranscript());
      expect(result.current.copied).toBe(true);
      await act(async () => { finishFirst(); await firstCopy; });
      expect(result.current.result?.historyId).toBe(2);
      expect(result.current.copied).toBe(true);
    } finally {
      if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard);
      else Reflect.deleteProperty(navigator, "clipboard");
    }
  });

  it.each(["audio", "transcript"] as const)("updates an open result after deleting %s without deleting its history", async (scope) => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    const updated = scope === "audio" ? { ...transcript, audioPath: null, transcriptAvailable: true }
      : { ...transcript, text: "", segments: [], txtPath: "", srtPath: "", vttPath: "", transcriptAvailable: false };
    services.loadHistory.mockResolvedValueOnce(updated);
    await act(async () => result.current.deleteHistoryFiles([1], scope));
    expect(services.deleteHistoryFiles).toHaveBeenCalledWith([1], scope);
    expect(services.deleteHistory).not.toHaveBeenCalled();
    expect(result.current.result).toEqual(updated);
  });

  it("drops stale open text after a committed file deletion even if reloading fails", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    services.loadHistory.mockRejectedValueOnce(new Error("Reload failed"));
    await act(async () => result.current.deleteHistoryFiles([1], "transcript"));
    expect(result.current.result).toBeNull();
    expect(result.current.error).toContain("Reload failed");
  });

  it("does not block Auto on CUDA VRAM when CUDA is not installable", async () => {
    const autoFallbackSystem: SystemStatus = {
      ...system,
      cudaEngine: true,
      cudaSupported: true,
      cudaInstallable: false,
      nvidia: true,
      gpuName: "NVIDIA GeForce RTX 2050",
      gpuMemoryMb: 4096,
      gpuFreeMemoryMb: 1024,
      accelerators: [{
        id: "vulkan",
        label: "Vulkan",
        backend: "vulkan",
        supported: true,
        installed: true,
        downloadable: true,
        memoryAvailableMb: 8192,
        memoryRequiredMb: 2560,
        memorySufficient: true,
        preflightChecked: false,
        preflightCompatible: true,
        description: "GPU acceleration",
      }],
      computeDevices: [{
        id: "vulkan:0",
        backend: "vulkan",
        name: "NVIDIA GeForce RTX 2050",
        vendor: "nvidia",
        deviceIndex: 0,
        integrated: false,
        totalMemoryMb: null,
        freeMemoryMb: null,
      }],
    };
    services.getSystemStatus.mockResolvedValueOnce(autoFallbackSystem);
    services.listModels.mockResolvedValueOnce([{ ...models[0], vramRequiredMb: 2048 }]);

    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(autoFallbackSystem));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());

    expect(result.current.canStart).toBe(true);
  });

  it("does not report a user-cancelled metadata inspection as an error", async () => {
    services.inspectMedia.mockRejectedValueOnce({ code: "operation_cancelled", detail: "Pemeriksaan metadata dibatalkan." });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));

    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());

    expect(result.current.error).toBeNull();
  });

  it("explains missing duration separately from live or over-limit media", async () => {
    services.inspectMedia.mockRejectedValueOnce(new Error("media_source_duration_unknown:probe failed"));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl("https://www.instagram.com/reels/Dez2E3jElJn/"));
    await act(async () => result.current.inspectVideo());
    expect(result.current.error).toContain("duration could not be verified");
    expect(result.current.error).toContain("cookies.txt");
    expect(result.current.metadata).toBeNull();
    expect(result.current.canStart).toBe(false);
  });

  it.each([["media_source_blocked", "refused this request"], ["media_source_extractor", "could not read"], ["media_source_x_multiple", "#video=2"]])("localizes structured IPC error %s", async (code, text) => {
    services.inspectMedia.mockRejectedValueOnce({ code, detail: "native detail" });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    expect(result.current.error).toContain(text);
  });

  it.each([0, 1024, null])("lets Auto fall back when installable CUDA has insufficient or unknown VRAM (%s)", async (free) => {
    services.getSystemStatus.mockResolvedValue({ ...system, cudaEngine: true, cudaSupported: true,
      cudaInstallable: true, nvidia: true, gpuFreeMemoryMb: free, gpuMemoryMb: free,
      computeDevices: [{ ...cudaDevice, freeMemoryMb: free }] });
    services.listModels.mockResolvedValue([{ ...models[0], vramRequiredMb: 4096 }]);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system?.cudaInstallable).toBe(true));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    expect(result.current.canStart).toBe(true);
    await act(async () => result.current.startTranscription());
    expect(services.startTranscription).toHaveBeenCalledOnce();
  });

  it.each([0, null])("distinguishes exhausted CUDA VRAM from unreadable memory (%s)", async (free) => {
    services.getSystemStatus.mockResolvedValue({ ...system, recommendedBackend: "cuda", cudaEngine: true,
      cudaSupported: true, cudaInstallable: true, nvidia: true, gpuFreeMemoryMb: 8192,
      computeDevices: [{ ...cudaDevice, freeMemoryMb: free }] });
    services.listModels.mockResolvedValue([{ ...models[0], vramRequiredMb: 4096 }]);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system?.cudaInstallable).toBe(true));
    expect(result.current.vramWarning).toContain(free === 0 ? "but only 0.0 GB is available" : "VRAM could not be read");
    expect(result.current.canStart).toBe(false);
  });

  it("keeps model deletion busy until it settles and releases busy on failure", async () => {
    let fail!: (error: Error) => void;
    services.deleteModel.mockReturnValueOnce(new Promise((_, reject) => { fail = reject; }));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    let removing!: Promise<void>;
    act(() => { removing = result.current.removeModel("base"); });
    expect(result.current.operationActive).toBe(true);
    await act(async () => {
      fail(new Error("File terkunci"));
      await expect(removing).rejects.toThrow("File terkunci");
    });
    expect(result.current.operationActive).toBe(false);
    expect(result.current.error).toContain("File terkunci");
  });

  it.each([["cpu", "cpu"], ["cuda:0", "cuda"]])(
    "preserves compute target %s when deleting the active model",
    async (target, backend) => {
      const activeModel = { ...models[0], id: "small" };
      services.getSystemStatus.mockResolvedValue({ ...system, computeDevices: [cudaDevice] });
      services.listModels.mockResolvedValueOnce([...models, activeModel]);
      services.deleteModel.mockResolvedValueOnce(undefined);
      const { result } = renderHook(() => useWhisperTube(), { wrapper });
      await waitFor(() => expect(result.current.models).toContainEqual(activeModel));
      act(() => {
        result.current.setModelId(activeModel.id);
        result.current.setComputeTarget(target);
      });

      await act(async () => result.current.removeModel(activeModel.id));

      expect(services.deleteModel).toHaveBeenCalledWith(activeModel.id);
      expect(result.current.modelId).toBe("base");
      expect(result.current.backend).toBe(backend);
      expect(result.current.computeTargetId).toBe(target);
    },
  );

  it("clears an active result after committed deletion even when file cleanup is deferred", async () => {
    services.deleteHistory.mockResolvedValueOnce({ deletedIds: [1], cleanupWarnings: ["Pembersihan tertunda"] });
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    expect(result.current.result).toEqual(transcript);
    await act(async () => result.current.deleteHistory([1]));
    expect(result.current.result).toBeNull();
    expect(result.current.error).toContain("Pembersihan tertunda");
  });

  it("preserves an active result when deletion fails before commit", async () => {
    services.deleteHistory.mockRejectedValueOnce(new Error("Database terkunci"));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    await act(async () => { await expect(result.current.deleteHistory([1])).rejects.toThrow("Database terkunci"); });
    expect(result.current.result).toEqual(transcript);
    expect(result.current.error).toContain("Database terkunci");
  });

  it("refreshes history after a rejected database mutation", async () => {
    const historyItem = {
      id: 1,
      title: "Test video",
      channel: "Test channel",
      sourceUrl: metadata.webpageUrl,
      createdAt: "2026-09-08T00:00:00.000Z",
      duration: 60,
      language: "id",
      model: "base",
      backend: "cpu",
    };
    services.listHistory.mockResolvedValueOnce({ items: [historyItem], hasMore: false, totalCount: 1 });
    services.deleteHistory.mockRejectedValueOnce(new Error("Database tidak tersedia"));
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.history).toEqual([historyItem]));
    services.listHistory.mockResolvedValueOnce({ items: [], hasMore: false, totalCount: 0 });

    await act(async () => {
      try {
        await result.current.deleteHistory([historyItem.id]);
      } catch {
        // The mutation error is intentional; the test verifies reconciliation still occurred.
      }
    });

    expect(result.current.history).toEqual([]);
    expect(result.current.error).toContain("Database tidak tersedia");
  });

  it.each(["Settings", "Transcribe"])("re-checks components when clicked in %s", async (page) => {
    services.getSystemStatus.mockResolvedValue({ ...system, recommendedBackend: "cuda" });
    render(<App />, { wrapper });
    await waitFor(() => expect(services.listModels).toHaveBeenCalledOnce());

    if (page === "Settings") fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    const refreshButton = await screen.findByRole("button", { name: "Re-check components" });
    await waitFor(() => expect((refreshButton as HTMLButtonElement).disabled).toBe(false));
    await act(async () => { fireEvent.click(refreshButton); });

    expect(services.getSystemStatus).toHaveBeenCalledTimes(2);
    expect(services.listModels).toHaveBeenCalledTimes(2);
    expect(services.listHistory).toHaveBeenCalledTimes(2);
  });

  it("surfaces a manual refresh failure instead of leaking an unhandled rejection", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    services.listHistory.mockRejectedValueOnce(new Error("History sedang dikunci"));

    await act(async () => {
      await result.current.refreshSystem();
    });

    expect(result.current.error).toContain("History sedang dikunci");
  });

  it("drops the active result after a partially successful reset", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    expect(result.current.result).toEqual(transcript);
    services.resetUserData.mockRejectedValueOnce({ code: "backend_error", detail: "Reset data tidak selesai sepenuhnya: runtime terkunci" });
    services.listHistory.mockResolvedValue({ items: [], hasMore: false, totalCount: 0 });
    await act(async () => {
      await expect(result.current.resetUserData()).rejects.toMatchObject({ code: "backend_error" });
    });
    expect(result.current.result).toBeNull();
    expect(result.current.historyTotalCount).toBe(0);
    expect(result.current.jobCache).toBeNull();
    expect(result.current.error).toContain("runtime terkunci");
  });

  it("explains how to recover from a YouTube runtime failure after inspection", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    services.startTranscription.mockRejectedValueOnce({ code: "media_source_js_runtime", detail: "native detail" });
    await act(async () => result.current.startTranscription());
    expect(result.current.error).toContain("reinstall WhisperTube");
    expect(result.current.error).not.toContain("native detail");
  });

  it.each([
    ["en", "Reinstall WhisperTube"], ["id", "Pasang ulang WhisperTube"], ["zh", "重新安装 WhisperTube"],
  ])("localizes missing media tools after inspection without Windows-only advice in %s", async (language, repair) => {
    window.localStorage.setItem("whispertube.ui-language", language);
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await waitFor(() => expect(result.current.canStart).toBe(true));
    services.startTranscription.mockRejectedValueOnce({
      code: "media_source_runtime", detail: "Runtime belum lengkap. Jalankan scripts/setup-windows.ps1.",
    });
    await act(async () => result.current.startTranscription());
    expect(result.current.error).toContain(repair);
    expect(result.current.error).not.toContain("setup-windows.ps1");
    expect(result.current.busy).toBe(false);
  });

  it("accepts available replay audio and preserves its coverage note in the result", async () => {
    services.inspectMedia.mockResolvedValueOnce({ ...metadata, duration: 3788 });
    const availableReplay = { ...transcript, duration: 3780, sourceDuration: 3788 };
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    services.startTranscription.mockResolvedValueOnce(availableReplay);
    await act(async () => result.current.startTranscription());
    expect(result.current.error).toBeNull();
    expect(result.current.result).toEqual(availableReplay);
    expect(services.startTranscription).toHaveBeenCalledWith(expect.objectContaining({ duration: 3788 }), expect.anything(), expect.any(String));
    expect(result.current.busy).toBe(false);
  });

  it("preserves the result when reset is rejected before mutation", async () => {
    const { result } = renderHook(() => useWhisperTube(), { wrapper });
    await waitFor(() => expect(result.current.system).toEqual(system));
    act(() => result.current.setUrl(metadata.webpageUrl));
    await act(async () => result.current.inspectVideo());
    await act(async () => result.current.startTranscription());
    services.resetUserData.mockRejectedValueOnce({ code: "operation_conflict", detail: "Operasi lain aktif" });
    await act(async () => {
      await expect(result.current.resetUserData()).rejects.toMatchObject({ code: "operation_conflict" });
    });
    expect(result.current.result).toEqual(transcript);
    expect(result.current.error).toContain("Operasi lain aktif");
  });
});
