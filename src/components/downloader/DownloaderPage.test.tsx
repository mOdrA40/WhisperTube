import type { DownloadItem, DownloadQueueAction } from "../../types";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { I18nProvider } from "../../i18n";
import { useDownloader } from "../../hooks/useDownloader";
import DownloaderPage from "./DownloaderPage";

const api = vi.hoisted(() => ({
  downloadQueue: vi.fn(), cancelJob: vi.fn(), chooseDownloadFolder: vi.fn(), downloadVideo: vi.fn(), forgetDownload: vi.fn(),
  inspectMedia: vi.fn(), listDownloads: vi.fn(), readPlaylist: vi.fn(), revealDownload: vi.fn(),
}));
vi.mock("../../services/tauri", () => api);

const entries = [{ title: "Ocean", url: "https://vimeo.com/1" }, { title: "Land", url: "https://vimeo.com/2" }];
const report = vi.fn();
let sequence = 0;
function Harness() {
  const downloads = useDownloader("cookies.txt", () => String(++sequence), report);
  return <DownloaderPage downloads={downloads} busy={downloads.active} />;
}
function click(name: string) { fireEvent.click(screen.getByRole("button", { name })); }
function input(value: string) { fireEvent.change(screen.getByRole("textbox"), { target: { value } }); }
async function addList() {
  click("Playlist");
  input("https://www.youtube.com/playlist?list=demo");
  click("Add to queue");
  await screen.findByText("Ocean");
}

let saved: DownloadItem[];
let folder: string | null;
beforeEach(async () => {
  vi.resetAllMocks();
  saved = [];
  folder = null;
  api.downloadQueue.mockImplementation(async (action: DownloadQueueAction) => {
    if (action.type === "add") {
      for (const entry of action.entries) {
        if (!saved.some(item => item.url === entry.url && item.quality === action.quality)) {
          saved.push({ ...entry, quality: action.quality, id: "item-" + saved.length, status: "waiting" });
        }
      }
    }
    if (action.type === "remove") saved = saved.filter(item => item.id !== action.id);
    if (action.type === "retry") saved = saved.map(item => item.id === action.id ? { ...item, status: "waiting" } : item);
    return { items: [...saved], folder };
  });
  api.chooseDownloadFolder.mockImplementation(async () => { folder = "D:/Movies"; return folder; });
  api.readPlaylist.mockResolvedValue({ entries, skipped: 0, hasMore: false });
  render(<I18nProvider><Harness /></I18nProvider>);
  await screen.findByRole("textbox");
});

it("queues an inspected single link, exposes six resolutions, and passes MP3 to the selected folder", async () => {
  api.inspectMedia.mockResolvedValue({ title: "Ocean", webpageUrl: entries[0].url });
  api.downloadVideo.mockImplementation(async () => {
    saved[0] = { ...saved[0], status: "done", path: "D:/Movies/Ocean.mp3" };
    return saved[0].path;
  });
  fireEvent.click(screen.getByRole("combobox", { name: "Output format" }));
  expect(screen.getAllByRole("option").map(item => item.textContent)).toEqual([
    "MP4 · 360p", "MP4 · 480p", "MP4 · 720p", "MP4 · 1080p", "MP4 · 1440p", "MP4 · 2160p (4K)", "MP3 · 192 kbps",
  ]);
  fireEvent.click(screen.getByRole("option", { name: /MP3/ }));
  input(entries[0].url);
  click("Add to queue");
  await screen.findByText("Ocean");
  click("Download (1)");
  await screen.findByText("D:/Movies/Ocean.mp3");
  expect(api.inspectMedia).toHaveBeenCalledWith(entries[0].url, "cookies.txt", expect.any(String), true);
  expect(api.downloadVideo).toHaveBeenCalledWith(entries[0].url, "Ocean", "cookies.txt", expect.any(String),
    expect.any(Function), { id: "item-0", folder: "D:/Movies", quality: "mp3" });
});

it("loads another playlist page, deduplicates, and lets the user remove queued items", async () => {
  api.readPlaylist.mockResolvedValueOnce({ entries, skipped: 1, hasMore: true });
  await addList();
  click("Add next 100");
  await screen.findByText("Added 0 · Skipped 2");
  expect(api.readPlaylist.mock.calls.map(args => args[3])).toEqual([0, 100]);
  click("Remove from queue · Land");
  await waitFor(() => expect(screen.queryByText("Land")).toBeNull());
  expect(screen.getByText("Download (1)")).toBeTruthy();
});

function chooseSerial() {
  fireEvent.click(screen.getByRole("combobox", { name: "Simultaneous downloads" }));
  fireEvent.click(screen.getByRole("option", { name: "1" }));
}

it("limits concurrency, tracks each video independently and pauses all active transfers", async () => {
  const jobs = new Map<string, { finish: () => void; pause: () => void }>();
  api.readPlaylist.mockResolvedValueOnce({
    entries: [...entries, { title: "Sky", url: "https://vimeo.com/3" }, { title: "Ice", url: "https://vimeo.com/4" }],
    skipped: 0, hasMore: false,
  });
  api.downloadVideo.mockImplementation((_url, title, _cookies, id, _progress, options) =>
    new Promise((resolve, reject) => {
      const item = saved.find(entry => entry.id === options.id)!;
      jobs.set(id, {
        finish() { item.status = "done"; resolve(title + ".mp4"); },
        pause() { item.status = "paused"; reject({ code: "operation_cancelled" }); },
      });
    }));
  api.cancelJob.mockImplementation(id => jobs.get(id)!.pause());
  await addList();
  click("Download (4)");
  await screen.findByRole("progressbar", { name: "Ocean" });
  expect(api.downloadVideo).toHaveBeenCalledTimes(2);
  const [first, second] = api.downloadVideo.mock.calls;
  act(() => {
    first[4]({ bytes: 1024, total: 4096, speed: 512, eta: 6 });
    second[4]({ bytes: 256, total: null, speed: null, eta: null });
  });
  expect(screen.getByRole("progressbar", { name: "Ocean" }).getAttribute("value")).toBe("25");
  expect(screen.getByText(/1.0 KB \/ 4.0 KB · 512 B\/s · Time left 0:06/)).toBeTruthy();
  expect(screen.getByRole("progressbar", { name: "Land" }).hasAttribute("value")).toBe(false);
  await act(async () => jobs.get(first[3])!.finish());
  await screen.findByRole("progressbar", { name: "Sky" });
  expect(api.downloadVideo).toHaveBeenCalledTimes(3);
  act(() => first[4]({ bytes: 99, total: 100 }));
  expect(screen.queryByText(/99%/)).toBeNull();
  click("Pause queue");
  await screen.findByText("Resume (3)");
  expect(api.cancelJob.mock.calls.map(call => call[0])).toEqual([second[3], api.downloadVideo.mock.calls[2][3]]);
  expect(api.downloadVideo).toHaveBeenCalledTimes(3);
  expect(screen.getAllByText("Paused")).toHaveLength(2);
  expect(screen.getByText("Waiting")).toBeTruthy();
});

it("runs serially, continues after an unavailable video, and retries only that item", async () => {
  chooseSerial();
  let reject!: (reason: Error) => void;
  api.downloadVideo.mockReturnValueOnce(new Promise((_, fail) => { reject = fail; }))
    .mockResolvedValueOnce("D:/Movies/Land.mp4").mockResolvedValueOnce("D:/Movies/Ocean.mp4");
  await addList();
  click("Download (2)");
  await waitFor(() => expect(api.downloadVideo).toHaveBeenCalledTimes(1));
  saved[0] = { ...saved[0], status: "failed" };
  saved[1] = { ...saved[1], status: "done", path: "D:/Movies/Land.mp4" };
  await act(async () => reject(new Error("unavailable")));
  await screen.findByText("D:/Movies/Land.mp4");
  expect(screen.getByText("unavailable")).toBeTruthy();
  click("Retry");
  await screen.findByText("Download (1)");
  saved[0] = { ...saved[0], status: "done", path: "D:/Movies/Ocean.mp4" };
  click("Download (1)");
  await screen.findByText("D:/Movies/Ocean.mp4");
  expect(api.downloadVideo.mock.calls.map(args => args[1])).toEqual(["Ocean", "Land", "Ocean"]);
  expect(api.chooseDownloadFolder).toHaveBeenCalledOnce();
});

it("pauses only the current ID and resumes it before the untouched entry", async () => {
  chooseSerial();
  let stop!: () => void;
  api.downloadVideo.mockReturnValueOnce(new Promise((_, reject) => { stop = () => reject({ code: "operation_cancelled" }); }));
  api.cancelJob.mockImplementation(() => stop());
  await addList();
  click("Download (2)");
  await waitFor(() => expect(api.downloadVideo).toHaveBeenCalledOnce());
  saved[0] = { ...saved[0], status: "paused", bytes: 2048 };
  folder = "D:/Movies";
  click("Pause queue");
  await screen.findByText("Resume (2)");
  expect(api.cancelJob).toHaveBeenCalledWith(api.downloadVideo.mock.calls[0][3]);
  expect(api.downloadVideo).toHaveBeenCalledOnce();
  expect(screen.getAllByText("Waiting")).toHaveLength(1);
  expect(screen.getByText("Paused")).toBeTruthy();
  api.downloadVideo.mockResolvedValueOnce("D:/Movies/Ocean.mp4").mockResolvedValueOnce("D:/Movies/Land.mp4");
  click("Resume (2)");
  await waitFor(() => expect(api.downloadVideo).toHaveBeenCalledTimes(3));
  expect(api.downloadVideo.mock.calls.map(call => call[5].id)).toEqual(["item-0", "item-0", "item-1"]);
  expect(api.downloadVideo.mock.calls[0][3]).not.toEqual(api.downloadVideo.mock.calls[1][3]);
  expect(api.chooseDownloadFolder).toHaveBeenCalledOnce();
});

it("restores a paused queue and folder after remount without automatically downloading", async () => {
  cleanup();
  saved = [
    { ...entries[0], id: "stable", status: "paused", quality: "mp3", bytes: 2048 },
    { ...entries[1], id: "other", status: "done", quality: "720", path: "D:/Movies/Land.mp4" },
  ];
  folder = "D:/Movies";
  render(<I18nProvider><Harness /></I18nProvider>);
  await screen.findByText("Resume (1)");
  expect(screen.getByText("D:/Movies")).toBeTruthy();
  expect(screen.getByText(/Temporary files 2/)).toBeTruthy();
  expect(api.downloadVideo).not.toHaveBeenCalled();
  api.downloadVideo.mockResolvedValueOnce("D:/Movies/Ocean.mp3");
  click("Resume (1)");
  await waitFor(() => expect(api.downloadVideo).toHaveBeenCalledOnce());
  expect(api.downloadVideo.mock.calls[0][5]).toEqual({ id: "stable", quality: "mp3", folder });
  expect(api.chooseDownloadFolder).not.toHaveBeenCalled();
});

it("shows history and acts on record IDs without sending paths", async () => {
  api.listDownloads.mockResolvedValue([{ id: 12, path: "D:/Movies/Ocean.mp4", bytes: 1024, quality: "720", createdAt: "2026-01-01T00:00:00Z" }]);
  click("Download history");
  await screen.findByText("Ocean.mp4");
  click("Show in folder");
  await waitFor(() => expect(api.revealDownload).toHaveBeenCalledWith(12));
  click("Remove record");
  await screen.findByText("No downloads yet");
  expect(api.forgetDownload).toHaveBeenCalledWith(12);
});
