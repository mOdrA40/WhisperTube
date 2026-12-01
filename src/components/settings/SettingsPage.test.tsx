import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { I18nProvider } from "../../i18n";
import type { SystemStatus } from "../../types";
import { SettingsPage } from "./SettingsPage";

type SettingsPageProps = Parameters<typeof SettingsPage>[0];

function renderSettingsPage(overrides: Partial<SettingsPageProps> = {}) {
  const props: SettingsPageProps = {
    jobCache: null,
    onLoadJobCache: vi.fn().mockResolvedValue(undefined),
    onDiscardJobCache: vi.fn().mockResolvedValue(undefined),
    cookiesPath: "",
    system: null,
    models: [{
      id: "base",
      label: "Fast",
      description: "Lightweight",
      sizeMb: 142,
      vramRequiredMb: 2048,
      installed: true,
    }],
    modelDownloadBlockReasons: {},
    busy: false,
    resettingData: false,
    historyTotalCount: 3,
    downloadingModel: {},
    accelerators: [],
    installingCuda: false,
    cudaDownloadPercent: 0,
    installingAccelerator: null,
    acceleratorDownloadPercent: 0,
    networkSpeedBytesPerSecond: null,
    appUpdate: null,
    appUpdateStatus: "idle",
    appUpdateProgress: { downloadedBytes: 0, totalBytes: null, percent: 0 },
    appUpdateError: null,
    updateChecking: false,
    onSelectCookiesFile: vi.fn(),
    onClearCookiesFile: vi.fn(),
    onOpenUrl: vi.fn(),
    onDownloadModel: vi.fn(),
    onCancelModel: vi.fn(),
    onRemoveModel: vi.fn().mockResolvedValue(undefined),
    onResetUserData: vi.fn().mockResolvedValue(undefined),
    onRefresh: vi.fn(),
    onInstallCuda: vi.fn(),
    onCancelCuda: vi.fn(),
    onInstallAccelerator: vi.fn(),
    onCancelAccelerator: vi.fn(),
    onCheckForUpdate: vi.fn(),
    onInstallAppUpdate: vi.fn(),
    ...overrides,
  };

  const view = render(
    <I18nProvider>
      <SettingsPage {...props} />
    </I18nProvider>,
  );
  return { ...view, props };
}

describe("SettingsPage local data reset", () => {
  it.each([[0, "0.0 GB"], [null, "Not detected"], [1024, "1.0 GB"]] as const)(
    "renders measured free VRAM %s separately from unavailable telemetry", (free, expected) => {
      const system: SystemStatus = {
        qwenBackends: ["auto", "cpu"], ytDlp: true, ffmpeg: true, cpuEngine: true,
        cudaEngine: true, cudaSupported: true, nvidia: true, gpuName: "Fixture GPU",
        gpuMemoryMb: 8192, gpuFreeMemoryMb: free, availableMemoryMb: 8192,
        nvidiaDriverVersion: "fixture", cudaInstallable: true, cpuThreads: 4,
        recommendation: "", recommendedModelId: "base", recommendedBackend: "auto",
        accelerators: [], computeDevices: [], jobStorageBytes: 0, jobStorageLimitBytes: 21474836480,
      };
      renderSettingsPage({ system });
      const row = screen.getByText("Free VRAM").parentElement!;
      expect(row.querySelector("strong")?.textContent).toBe(expected);
    },
  );

  it.each(["reset", "model"] as const)("keeps keyboard focus inside the pending %s dialog", async (kind) => {
    let finish!: () => void;
    const pending = new Promise<void>((resolve) => { finish = resolve; });
    const view = renderSettingsPage({ onResetUserData: vi.fn(() => pending), onRemoveModel: vi.fn(() => pending) });
    const trigger = screen.getByRole("button", { name: kind === "reset" ? "Reset WhisperTube data" : "Delete model" });
    trigger.focus();
    fireEvent.click(trigger);
    const dialog = screen.getByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: kind === "reset" ? "Delete permanently" : "Delete model" }));
    view.rerender(<I18nProvider><SettingsPage {...view.props} busy resettingData={kind === "reset"} /></I18nProvider>);
    await waitFor(() => expect(document.activeElement).toBe(dialog));
    expect(trigger.closest("[inert]")).not.toBeNull();
    for (const shiftKey of [true, false]) {
      expect(fireEvent.keyDown(dialog, { key: "Tab", shiftKey })).toBe(false);
      expect(document.activeElement).toBe(dialog);
    }
    await act(async () => finish());
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(trigger.closest("[inert]")).toBeNull();
    // Parent operation state settles independently of the dialog promise.
    view.rerender(<I18nProvider><SettingsPage {...view.props} /></I18nProvider>);
  });
  it("lists a standalone Qwen runtime in reset confirmation without any model weights", () => {
    const system: SystemStatus = {
      qwenRuntime:true, qwenBackends:["auto","cpu"], ytDlp:false, ffmpeg:false,
      cpuEngine:false, cudaEngine:false, cudaSupported:false, nvidia:false,
      gpuName:null, gpuMemoryMb:null, gpuFreeMemoryMb:null, availableMemoryMb:8192,
      nvidiaDriverVersion:null, cudaInstallable:false, cpuThreads:4, recommendation:"",
      recommendedModelId:"base", recommendedBackend:"auto", accelerators:[], computeDevices:[],
      jobStorageBytes:0, jobStorageLimitBytes:21474836480,
    };
    renderSettingsPage({system, models:[]});
    fireEvent.click(screen.getByRole("button", {name:"Reset WhisperTube data"}));
    expect(screen.getByRole("dialog").textContent).toContain("Qwen3-ASR");
  });
  it("offers deletion and runtime repair when Qwen weights remain without a runtime", () => {
    const onDownloadModel = vi.fn();
    renderSettingsPage({ models: [{ id: "qwen3-asr-1.7b-q8_0", label:"Qwen", description:"", sizeMb:100,
      vramRequiredMb:4096, installed:false, weightsPresent:true }], onDownloadModel });
    fireEvent.click(screen.getByRole("combobox", { name: "Model provider" }));
    fireEvent.click(screen.getByRole("option", { name: "Alibaba · Qwen" }));
    expect(screen.getByRole("button", { name: "Delete model" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Download" }));
    expect(onDownloadModel).toHaveBeenCalledWith("qwen3-asr-1.7b-q8_0");
  });
  it("can delete unusable Whisper weights when redownload is blocked", async () => {
    const { props } = renderSettingsPage({
      models: [{
        id: "base",
        label: "Fast",
        description: "Lightweight",
        sizeMb: 142,
        vramRequiredMb: 2048,
        installed: false,
        weightsPresent: true,
      }],
      modelDownloadBlockReasons: { base: "Insufficient VRAM" },
    });
    expect((screen.getByRole("button", { name: "Download" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Delete model" }));
    const dialog = screen.getByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete model" }));
    await waitFor(() => expect(props.onRemoveModel).toHaveBeenCalledWith("base"));
  });
  it("separates provider models when downloading Qwen", () => {
    const onDownloadModel = vi.fn();
    const model = { label: "", description: "", sizeMb: 100, vramRequiredMb: 4096, installed: false };
    renderSettingsPage({ models: [{ ...model, id: "base" }, { ...model, id: "qwen3-asr-1.7b-q8_0" }], onDownloadModel });
    expect(screen.getByText("Fast")).toBeTruthy();
    expect(screen.queryByText("Qwen3-ASR 1.7B · Q8")).toBeNull();
    fireEvent.click(screen.getByRole("combobox", { name: "Model provider" }));
    fireEvent.click(screen.getByRole("option", { name: "Alibaba · Qwen" }));
    expect(screen.queryByText("Fast")).toBeNull();
    expect(screen.getByText("Qwen3-ASR 1.7B · Q8")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Download" }));
    expect(onDownloadModel).toHaveBeenCalledWith("qwen3-asr-1.7b-q8_0");
  });
  it("keeps an active download and Cancel visible across provider filters and remount", () => {
    const id = "qwen3-asr-1.7b-q8_0";
    const onCancelModel = vi.fn();
    const model = { label: "", description: "", sizeMb: 100, vramRequiredMb: 4096, installed: false };
    const props: Partial<SettingsPageProps> = {
      models: [{ ...model, id: "base" }, { ...model, id }],
      downloadingModel: { [id]: { id, percent: 42, downloadedBytes: 42, totalBytes: 100, bytesPerSecond: null, phase: "runtime" } },
      busy: true,
      onCancelModel,
    };
    const assertActiveDownload = () => {
      expect(screen.getByText("Qwen3-ASR 1.7B · Q8")).toBeTruthy();
      expect(screen.getByText(/42%/)).toBeTruthy();
      const cancel = screen.getByRole("button", { name: "Cancel model download" });
      expect(cancel.hasAttribute("disabled")).toBe(false);
      return cancel;
    };
    const { unmount } = renderSettingsPage(props);
    // The manager initially shows OpenAI, even if a Qwen transfer is active.
    expect(screen.getByText("Fast")).toBeTruthy();
    fireEvent.click(assertActiveDownload());
    expect(onCancelModel).toHaveBeenCalledOnce();
    for (const provider of ["Alibaba · Qwen", "OpenAI · Whisper"]) {
      fireEvent.click(screen.getByRole("combobox", { name: "Model provider" }));
      fireEvent.click(screen.getByRole("option", { name: provider }));
      assertActiveDownload();
      expect(screen.getAllByRole("button", { name: "Cancel model download" })).toHaveLength(1);
    }
    unmount();
    renderSettingsPage(props);
    assertActiveDownload();
  });

  it("returns completed downloads to their provider filter", () => {
    renderSettingsPage({ models: [{ id: "qwen3-asr-1.7b-q8_0", label: "Qwen", description: "", sizeMb: 100,
      vramRequiredMb: 4096, installed: true }], downloadingModel: {} });
    expect(screen.queryByText("Qwen3-ASR 1.7B · Q8")).toBeNull();
    expect(screen.queryByRole("button", { name: "Cancel model download" })).toBeNull();
  });
  it("clears its reset notification timer on unmount", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      const { unmount } = renderSettingsPage();
      fireEvent.click(screen.getByRole("button", { name: "Reset WhisperTube data" }));
      await act(async () => fireEvent.click(screen.getByRole("button", { name: "Delete permanently" })));
      // Flush jsdom/React's zero-delay housekeeping, not the notification.
      act(() => vi.advanceTimersByTime(0));
      expect(vi.getTimerCount()).toBe(1);
      unmount();
      expect(vi.getTimerCount()).toBe(0);
    } finally { vi.useRealTimers(); }
  });

  it("does not schedule a notification when clipboard completes after unmount", async () => {
    const previous = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    let resolve!: () => void;
    const writeText = vi.fn().mockReturnValue(new Promise<void>((done) => { resolve = done; }));
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      const { unmount } = renderSettingsPage();
      fireEvent.click(screen.getByRole("button", { name: "Choose cookies.txt" }));
      fireEvent.click(screen.getAllByRole("button", { name: "Copy link" })[0]);
      expect(writeText).toHaveBeenCalledOnce();
      unmount();
      await act(async () => resolve());
      act(() => vi.advanceTimersByTime(0));
      expect(vi.getTimerCount()).toBe(0);
    } finally {
      vi.useRealTimers();
      if (previous) Object.defineProperty(navigator, "clipboard", previous);
      else Reflect.deleteProperty(navigator, "clipboard");
    }
  });
  it("requires explicit confirmation, keeps data on cancel, and surfaces reset failures", async () => {
    const onResetUserData = vi.fn().mockResolvedValue(undefined);

    renderSettingsPage({ onResetUserData });

    fireEvent.click(screen.getByRole("button", { name: "Reset WhisperTube data" }));
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(screen.getByText("3 saved history item(s) and files in transcription jobs")).toBeTruthy();
    expect(onResetUserData).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Keep my data" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(onResetUserData).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Delete model" }));
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(screen.getByText(/Delete the Fast model\?/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Keep model" }));
    expect(screen.queryByRole("dialog")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Reset WhisperTube data" }));
    fireEvent.click(screen.getByRole("button", { name: "Delete permanently" }));
    await waitFor(() => expect(onResetUserData).toHaveBeenCalledOnce());
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    onResetUserData.mockRejectedValueOnce(new Error("Database sedang terkunci"));
    fireEvent.click(screen.getByRole("button", { name: "Reset WhisperTube data" }));
    fireEvent.click(screen.getByRole("button", { name: "Delete permanently" }));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("Database sedang terkunci"));
    expect(screen.getByRole("dialog")).toBeTruthy();
  });

  it("renders complete compute-device names for long names and multiple vendors", () => {
    const system: SystemStatus = {
      qwenBackends: ["auto", "cpu", "cuda"],
      ytDlp: false,
      ffmpeg: false,
      cpuEngine: true,
      cudaEngine: true,
      cudaSupported: true,
      nvidia: true,
      gpuName: "NVIDIA GeForce RTX 4050 Laptop GPU",
      gpuMemoryMb: 6144,
      gpuFreeMemoryMb: 5632,
      availableMemoryMb: 8192,
      nvidiaDriverVersion: "551.61",
      cudaInstallable: true,
      cpuThreads: 16,
      recommendation: "",
      recommendedModelId: "base",
      recommendedBackend: "auto",
      accelerators: [],
      computeDevices: [
        {
          id: "cuda:0",
          backend: "cuda",
          name: "NVIDIA GeForce RTX 4050 Laptop GPU",
          vendor: "nvidia",
          deviceIndex: 0,
          integrated: false,
          totalMemoryMb: 6144,
          freeMemoryMb: 5632,
        },
        {
          id: "vulkan:0",
          backend: "vulkan",
          name: "AMD Radeon 780M Graphics (very long vendor device name)",
          vendor: "amd",
          deviceIndex: 0,
          integrated: true,
          totalMemoryMb: null,
          freeMemoryMb: null,
        },
        {
          id: "vulkan:1",
          backend: "vulkan",
          name: "Intel Arc Graphics with an intentionally long adapter name",
          vendor: "intel",
          deviceIndex: 1,
          integrated: false,
          totalMemoryMb: null,
          freeMemoryMb: null,
        },
      ],
      jobStorageBytes: 0,
      jobStorageLimitBytes: 20 * 1024 * 1024 * 1024,
    };

    renderSettingsPage({ system });

    for (const device of system.computeDevices) {
      const label = `${device.id}: ${device.name}`;
      expect(screen.getByTitle(label).textContent).toBe(label);
    }
  });

  it.each([
    { memory: 1024, gpuName: "AMD Radeon 780M Graphics", allowed: false },
    { memory: 8192, gpuName: null, allowed: true },
  ])("uses Vulkan preflight RAM even when the GPU name is $gpuName", ({ memory, gpuName, allowed }) => {
    const system: SystemStatus = {
      qwenBackends: ["auto", "cpu", "cuda"],
      ytDlp: true,
      ffmpeg: true,
      cpuEngine: true,
      cudaEngine: false,
      cudaSupported: false,
      nvidia: false,
      gpuName,
      gpuMemoryMb: null,
      gpuFreeMemoryMb: null,
      availableMemoryMb: memory,
      nvidiaDriverVersion: null,
      cudaInstallable: false,
      cpuThreads: 8,
      recommendation: "",
      recommendedModelId: "base",
      recommendedBackend: "auto",
      accelerators: [{
        id: "vulkan",
        label: "Vulkan",
        backend: "vulkan",
        supported: true,
        installed: false,
        downloadable: true,
        memoryAvailableMb: memory,
        memoryRequiredMb: 2560,
        memorySufficient: allowed,
        preflightChecked: !allowed,
        preflightCompatible: allowed,
        description: "GPU acceleration",
      }],
      computeDevices: [],
      jobStorageBytes: 0,
      jobStorageLimitBytes: 20 * 1024 * 1024 * 1024,
    };

    const { props } = renderSettingsPage({ system, accelerators: system.accelerators });

    const installButton = screen.getByRole("button", { name: "Install" });
    expect((installButton as HTMLButtonElement).disabled).toBe(!allowed);
    if (allowed) {
      expect(screen.getByText(/Vulkan compatibility cannot be verified before installation/)).toBeTruthy();
      fireEvent.click(installButton);
      expect(props.onInstallAccelerator).toHaveBeenCalledWith("vulkan");
    } else {
      expect(screen.getByText(/Vulkan disabled: 1\.0 GB RAM available/)).toBeTruthy();
    }
  });
});
