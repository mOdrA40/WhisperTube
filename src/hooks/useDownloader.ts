import { useRef, useState } from "react";
import { useI18n } from "../i18n";
import { errorCode, friendlyError } from "../lib/format";
import {
  cancelJob, chooseDownloadFolder, downloadQueue, downloadVideo, forgetDownload, inspectMedia,
  listDownloads, readPlaylist, revealDownload,
} from "../services/tauri";
import type { DownloadEntry, DownloadItem, DownloadQueueAction, DownloadRecord } from "../types";

type Phase = "adding" | "downloading" | "folder" | "history" | "queue";

// Mounted with the application so switching pages never restarts or loses a transfer.
export function useDownloader(cookies: string, newId: () => string, report: (message: string | null) => void) {
  const { t } = useI18n();
  const [url, setUrl] = useState("");
  const [playlist, setPlaylist] = useState(false);
  const [offset, setOffset] = useState(0);
  const [quality, setQuality] = useState("1080");
  const [parallel, setParallel] = useState("2");
  const activeDownloads = useRef(new Set<string>());
  const [folder, setFolder] = useState("");
  const [queue, setQueue] = useState<DownloadItem[]>([]);
  const [queueState, setQueueState] = useState<"initial" | "ready" | "error">("initial");
  const [notice, setNotice] = useState("");
  const [history, setHistory] = useState<DownloadRecord[]>([]);
  const [more, setMore] = useState(false);
  const [phase, setPhase] = useState<Phase | null>(null);
  const [cancelling, setCancelling] = useState(false);
  const locked = useRef(false);
  const operation = useRef<string | null>(null);
  const stopping = useRef(false);

  async function run(next: Phase, action: () => Promise<void>) {
    if (locked.current) return;
    locked.current = true;
    stopping.current = false;
    setPhase(next);
    report(null);
    try {
      await action();
    } catch (error) {
      if (errorCode(error) !== "operation_cancelled") report(friendlyError(error));
    } finally {
      operation.current = null;
      locked.current = false;
      setPhase(null);
      setCancelling(false);
    }
  }

  async function syncQueue(action: DownloadQueueAction) {
    try {
      const saved = await downloadQueue(action);
      setQueue(previous => {
        const errors = new Map(previous.map(item => [item.id, item.error]));
        return saved.items.map(item => item.status === "failed" ? { ...item, error: errors.get(item.id) } : item);
      });
      setFolder(saved.folder ?? "");
      setQueueState("ready");
      return saved.items.length;
    } catch (error) {
      setQueueState("error");
      throw error;
    }
  }

  function changeSource(value: string, multiple = playlist) {
    setUrl(value);
    setPlaylist(multiple);
    setOffset(0);
    setNotice("");
  }

  function add() {
    if (!url.trim()) return;
    return run("adding", async () => {
      const id = newId();
      operation.current = id;
      let items: DownloadEntry[];
      let skipped = 0;
      let hasMore = false;
      if (playlist) {
        const page = await readPlaylist(url.trim(), cookies, id, offset);
        items = page.entries;
        skipped = page.skipped;
        hasMore = page.hasMore;
      } else {
        const video = await inspectMedia(url.trim(), cookies, id, true);
        items = [{ title: video.title, url: video.webpageUrl }];
      }
      if (stopping.current) return;
      operation.current = null;
      const count = (await syncQueue({ type: "add", entries: items, quality })) - queue.length;
      setNotice(t("dl.added", { count, skipped: skipped + items.length - count }));
      setOffset(hasMore ? offset + 100 : 0);
      if (!hasMore) setUrl("");
    });
  }

  function update(id: string, patch: Partial<DownloadItem>) {
    setQueue(items => items.map(item => item.id === id ? { ...item, ...patch } : item));
  }

  function start() {
    return run("downloading", async () => {
      const destination = folder || await chooseDownloadFolder();
      if (!destination || stopping.current) return;
      setFolder(destination);
      const pending = queue.filter(item => item.status === "waiting" || item.status === "paused");
      let next = 0;
      async function worker(folder: string) {
        while (!stopping.current && next < pending.length) {
          const item = pending[next++];
          const id = newId();
          activeDownloads.current.add(id);
          update(item.id, { status: "running", progress: undefined, error: undefined });
          try {
            const path = await downloadVideo(item.url, item.title, cookies, id, progress => {
              if (activeDownloads.current.has(id)) update(item.id, { bytes: progress.bytes, progress });
            }, { id: item.id, folder, quality: item.quality });
            update(item.id, path ? { status: "done", path } : { status: "waiting" });
          } catch (error) {
            if (errorCode(error) === "operation_cancelled") {
              stopping.current = true;
              update(item.id, { status: "paused", progress: undefined });
            } else {
              update(item.id, { status: "failed", error: friendlyError(error), progress: undefined });
            }
          } finally {
            activeDownloads.current.delete(id);
          }
        }
      }
      const count = Math.min(Number(parallel), pending.length);
      await Promise.all(Array.from({ length: count }, () => worker(destination)));
      // Read the exact retained byte count after the worker has closed its files.
      await syncQueue({ type: "load" });
    });
  }

  async function cancel() {
    if (cancelling) return;
    stopping.current = true;
    setCancelling(true);
    const ids = operation.current ? [operation.current] : [...activeDownloads.current];
    await Promise.all(ids.map(async id => {
      try {
        await cancelJob(id);
      } catch (error) {
        if (operation.current === id || activeDownloads.current.has(id)) {
          setCancelling(false);
          report(friendlyError(error));
        }
      }
    }));
  }

  function loadHistory(append = false) {
    return run("history", async () => {
      const rows = await listDownloads(append ? history.at(-1)?.id : undefined);
      setHistory(previous => append ? [...previous, ...rows] : rows);
      setMore(rows.length === 50);
    });
  }

  function reset() {
    setQueueState("initial");
    setQueue([]);
    setHistory([]);
    setMore(false);
    setFolder("");
    changeSource("", false);
  }

  return {
    parallel, setParallel, url, playlist, offset, quality, setQuality, changeSource, folder, queue, notice, history, more,
    queueState, restore: () => run("queue", async () => { await syncQueue({ type: "load" }); }),
    phase, active: phase !== null, cancelling, cancel, reset, add, start, loadHistory,
    chooseFolder: () => run("folder", async () => {
      const path = await chooseDownloadFolder();
      if (path) setFolder(path);
    }),
    remove: (id: string) => run("queue", async () => { await syncQueue({ type: "remove", id }); setNotice(""); }),
    clearDone: () => run("queue", async () => { await syncQueue({ type: "clearDone" }); setNotice(""); }),
    retry: (id: string) => run("queue", async () => { await syncQueue({ type: "retry", id }); }),
    reveal: (id: number) => run("history", () => revealDownload(id)),
    forget: (id: number) => run("history", async () => {
      await forgetDownload(id);
      setHistory(items => items.filter(item => item.id !== id));
    }),
  };
}
