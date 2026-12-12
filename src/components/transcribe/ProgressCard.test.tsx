import { act, fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { I18nProvider } from "../../i18n";
import { ProgressCard } from "./ProgressCard";

it("updates the elapsed label once a second and freezes it when the job settles", () => {
  vi.useFakeTimers({ toFake: ["setInterval", "clearInterval", "performance"] });
  try {
    const progress = { stage: "transcribing" as const, messageCode: "", message: "Processing", percent: 40,
      backend: "cpu", downloadedBytes: null, totalBytes: null, networkBytesPerSecond: null, cpuUsagePercent: null, gpuUsagePercent: null };
    const view = (startedAt: number | null, elapsedMs: number) => (
      <I18nProvider><ProgressCard progress={progress} selectedModel={undefined} backend="cpu"
        networkSpeedBytesPerSecond={null} transcriptionElapsedMs={elapsedMs} transcriptionStartedAt={startedAt} onCancel={vi.fn()} /></I18nProvider>
    );
    const { rerender } = render(view(0, 0));
    act(() => vi.advanceTimersByTime(999));
    expect(screen.getByText("00:00")).toBeTruthy();
    act(() => vi.advanceTimersByTime(1));
    expect(screen.getByText("00:01")).toBeTruthy();
    rerender(view(null, 1000));
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.getByText("00:01")).toBeTruthy();
    expect(vi.getTimerCount()).toBe(0);
  } finally {
    vi.useRealTimers();
  }
});

it("distinguishes the selected GPU from a backend actually reported by the runtime", () => {
  const progress = { stage: "transcribing" as const, messageCode: "", message: "Processing", percent: 42, backend: null as string | null,
    downloadedBytes: null, totalBytes: null, networkBytesPerSecond: null, cpuUsagePercent: null, gpuUsagePercent: 0 };
  const { rerender } = render(<I18nProvider><ProgressCard progress={progress} selectedModel={undefined} backend="cuda"
    networkSpeedBytesPerSecond={null} transcriptionElapsedMs={null} onCancel={vi.fn()} /></I18nProvider>);
  expect(screen.getByText(/Awaiting runtime backend/)).toBeTruthy();
  expect(screen.queryByText(/• CUDA/)).toBeNull();
  expect(screen.getByText("0%")).toBeTruthy();
  rerender(<I18nProvider><ProgressCard progress={{ ...progress, backend: "cpu" }} selectedModel={undefined} backend="cuda"
    networkSpeedBytesPerSecond={null} transcriptionElapsedMs={null} onCancel={vi.fn()} /></I18nProvider>);
  expect(screen.getByText(/• CPU/)).toBeTruthy();
  expect(screen.queryByText(/Awaiting runtime backend/)).toBeNull();
});

it.each(["transcribing", "finalizing", "done"] as const)("offers cancellation only before persistence (%s)", (stage) => {
  const onCancel = vi.fn();
  const progress = { stage, messageCode: "", message: "Processing", percent: 92, backend: "cpu",
    downloadedBytes: null, totalBytes: null, networkBytesPerSecond: null, cpuUsagePercent: null, gpuUsagePercent: null };
  render(<I18nProvider><ProgressCard progress={progress} selectedModel={undefined} backend="cpu"
    networkSpeedBytesPerSecond={null} transcriptionElapsedMs={null} onCancel={onCancel} /></I18nProvider>);
  const button = screen.getByRole("button") as HTMLButtonElement;
  expect(button.disabled).toBe(stage !== "transcribing");
  fireEvent.click(button);
  expect(onCancel).toHaveBeenCalledTimes(stage === "transcribing" ? 1 : 0);
  if (stage === "finalizing") expect(button.title).toContain("cancellation is no longer available");
});
