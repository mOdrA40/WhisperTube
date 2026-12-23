import { useEffect, useState } from "react";
import { DownloadSimpleIcon } from "@phosphor-icons/react/dist/csr/DownloadSimple";
import { FolderOpenIcon } from "@phosphor-icons/react/dist/csr/FolderOpen";
import { PauseIcon } from "@phosphor-icons/react/dist/csr/Pause";
import { PlayIcon } from "@phosphor-icons/react/dist/csr/Play";
import { PlusIcon } from "@phosphor-icons/react/dist/csr/Plus";
import { XIcon } from "@phosphor-icons/react/dist/csr/X";
import { LinkIcon } from "@phosphor-icons/react/dist/csr/Link";
import { MusicNoteIcon } from "@phosphor-icons/react/dist/csr/MusicNote";
import { VideoCameraIcon } from "@phosphor-icons/react/dist/csr/VideoCamera";
import { CircleNotchIcon } from "@phosphor-icons/react/dist/csr/CircleNotch";
import { CustomSelect } from "../common/CustomSelect";
import type { useDownloader } from "../../hooks/useDownloader";
import { useI18n } from "../../i18n";
import type { DownloadItem } from "../../types";
import { formatBytes, formatDuration, formatLocalDate } from "../../lib/format";
import "./downloader.css";

type Props = { downloads: ReturnType<typeof useDownloader>; busy: boolean };

function TransferProgress({ item }: { item: DownloadItem }) {
  const { t } = useI18n();
  const p = item.progress;
  const percent = p?.total ? Math.min(99, Math.floor(100 * p.bytes / p.total)) : undefined;
  return <div className="dl-progress">
    <progress aria-label={item.title} max={100} value={p?.processing ? 100 : percent} />
    <span>
      {percent !== undefined && <b>{percent}% · </b>}
      {formatBytes(item.bytes ?? 0)}
      {p?.total && (" / " + (p.estimated ? "≈ " : "") + formatBytes(p.total))}
      {!p?.processing && <>
        {" · "}{p?.speed ? formatBytes(p.speed) + "/s" : "—/s"}
        {" · "}{t("dl.eta")} {p?.eta === 0 ? "0:00" : formatDuration(p?.eta ?? 0)}
      </>}
    </span>
  </div>;
}

export default function DownloaderPage({ downloads: d, busy }: Props) {
  const { t, language } = useI18n();
  const [showHistory, setShowHistory] = useState(false);
  useEffect(() => {
    if (d.queueState === "initial" && !busy) void d.restore();
  }, [d.queueState, d.restore, busy]);
  const paused = d.queue.some(item => item.status === "paused");
  const waiting = d.queue.filter(item => item.status === "waiting" || item.status === "paused").length;
  const done = d.queue.filter(item => item.status === "done").length;
  const failed = d.queue.filter(item => item.status === "failed").length;
  const formats = ["360", "480", "720", "1080", "1440", "2160", "mp3"].map(value => ({
    value, label: value === "mp3" ? "MP3 · 192 kbps" : "MP4 · " + value + "p" + (value === "2160" ? " (4K)" : ""),
  }));
  const label = (quality: string) => formats.find(option => option.value === quality)?.label ?? "MP4 · " + t("dl.best");
  const cancel = <button type="button" className={d.phase === "adding" ? "danger-button" : "secondary-button"} disabled={d.cancelling} onClick={d.cancel}>
    {d.phase === "adding" || d.cancelling ? <CircleNotchIcon size={16} className="spin" aria-hidden="true" /> : <PauseIcon size={16} aria-hidden="true" />}
    {t(d.phase === "adding" ? (d.cancelling ? "source.cancelling" : "progress.cancel") : (d.cancelling ? "dl.pausing" : "dl.pause"))}
  </button>;

  if (d.queueState !== "ready") {
    return d.queueState === "error"
      ? <button className="secondary-button" disabled={busy} onClick={d.restore}>{t("dl.retry")}</button>
      : <p role="status" className="page-loading">{t("workspace.loadingPage")}</p>;
  }

  return <div className="downloader">
    <form className="card source-hero-card" onSubmit={event => {
      event.preventDefault();
      if (!busy) { setShowHistory(false); void d.add(); }
    }}>
      <div className="dl-toolbar">
        <label className="source-label" htmlFor="download-url">{t(d.playlist ? "dl.playlistUrl" : "source.urlLabel")}</label>
        <div className="dl-switch">
          {[false, true].map(multiple => <button type="button" key={String(multiple)} disabled={busy}
            aria-pressed={multiple === d.playlist} onClick={() => d.changeSource(d.url, multiple)}>
            {t(multiple ? "dl.playlist" : "dl.single")}
          </button>)}
        </div>
      </div>
      <div className="dl-inputs">
        <div className="url-input-box">
          <LinkIcon size={18} aria-hidden="true" />
          <input className="url-text-input" id="download-url" value={d.url} disabled={busy}
            placeholder={t(d.playlist ? "dl.playlistUrl" : "source.placeholder")} onChange={event => d.changeSource(event.target.value)} />
        </div>
        <CustomSelect value={d.quality} options={formats} onChange={d.setQuality} ariaLabel={t("dl.format")} disabled={busy} />
        {d.phase === "adding" ? cancel : <button type="submit" className="primary-button" disabled={busy || !d.url.trim()}>
          <PlusIcon size={16} aria-hidden="true" />{t(d.offset ? "dl.next" : "dl.add")}
        </button>}
      </div>
      <p className="dl-caption">{t(d.quality === "mp3" ? "dl.audio" : "dl.limit")} {t(d.playlist ? "dl.playlistHint" : "dl.singleHint")}</p>
      <div className="dl-folder">
        <button className="secondary-button compact" type="button" onClick={d.chooseFolder} disabled={busy}>
          <FolderOpenIcon size={16} aria-hidden="true" />{t("dl.folder")}
        </button>
        <span className="dl-caption" title={d.folder}>{d.folder || t("dl.folderHint")}</span>
        <div className="dl-parallel">
          <span className="dl-caption">{t("dl.parallel")}</span>
          <CustomSelect value={d.parallel} options={["1", "2", "3", "4"].map(value => ({ value, label: value }))}
            onChange={d.setParallel} ariaLabel={t("dl.parallel")} disabled={busy} />
        </div>
      </div>
    </form>

    <section className="card" aria-label={t(showHistory ? "dl.history" : "dl.queue")}>
      <div className="card-title-row dl-toolbar">
        <div className="dl-switch">
          <button type="button" aria-pressed={!showHistory} onClick={() => setShowHistory(false)}>{t("dl.queue")} · {d.queue.length}</button>
          <button type="button" aria-pressed={showHistory} disabled={busy} onClick={() => {
            setShowHistory(true); void d.loadHistory();
          }}>{t("dl.history")}</button>
        </div>
        {showHistory ? <button className="secondary-button compact" disabled={busy} onClick={() => d.loadHistory()}>{t("history.refresh")}</button>
          : d.phase === "downloading" ? cancel : <div className="dl-actions">
            {done > 0 && <button className="secondary-button compact" disabled={busy} onClick={d.clearDone}>{t("dl.clear")}</button>}
            <button className="primary-button" disabled={busy || !waiting} onClick={d.start}>
              {paused ? <PlayIcon size={17} aria-hidden="true" /> : <DownloadSimpleIcon size={17} aria-hidden="true" />}
              {t(paused ? "dl.resume" : "dl.start", { count: waiting })}
            </button>
          </div>}
      </div>
      {showHistory ? <>
        <p className="dl-info">{t("dl.historyHint")}</p>
        {!d.history.length && <div className="empty-state"><h3>{t(d.phase === "history" ? "history.loadingMore" : "dl.emptyHistory")}</h3></div>}
        {d.history.map(item => <div key={item.id} className="dl-row">
          <div className="dl-details">
            <strong>{item.path.split(/[\\/]/).pop()}</strong>
            <span>{label(item.quality)} · {formatBytes(item.bytes)} · {formatLocalDate(item.createdAt, language)}</span>
            <span>{item.path}</span>
          </div>
          <div className="dl-actions">
            <button disabled={busy} className="secondary-button compact" onClick={() => d.reveal(item.id)}>{t("dl.reveal")}</button>
            <button disabled={busy} className="icon-button" aria-label={t("dl.forget")} title={t("dl.forget")} onClick={() => d.forget(item.id)}><XIcon size={16} /></button>
          </div>
        </div>)}
        {d.more && <button className="secondary-button dl-more" disabled={busy} onClick={() => d.loadHistory(true)}>{t("history.loadMore")}</button>}
      </> : <>
        <div role="status" className="dl-info">
          {paused && <span>{t("dl.resumeHint")}</span>}
          {d.notice && <span>{d.notice}</span>}
          {d.queue.length > 0 && <span>{t("dl.summary", { done, total: d.queue.length, failed })}</span>}
        </div>
        {!d.queue.length && <div className="empty-state">
          <DownloadSimpleIcon size={36} aria-hidden="true" /><h3>{t("dl.empty")}</h3><p>{t("dl.hint")}</p>
        </div>}
        {d.queue.map(item => <div key={item.id} className="dl-row" data-state={item.status}>
          <div className="dl-icon" aria-hidden="true">{item.quality === "mp3" ? <MusicNoteIcon size={19} /> : <VideoCameraIcon size={19} />}</div>
          <div className="dl-details">
            <strong>{item.title}</strong>
            <span>{label(item.quality)} · <b>{t(item.status === "running" && item.progress?.processing ? "dl.processing" : `dl.${item.status}`)}</b>
              {item.status === "done" && !!item.bytes && " · " + formatBytes(item.bytes)}
              {item.status === "paused" && " · " + t("dl.temp", { size: formatBytes(item.bytes) })}</span>
            {item.status === "running" && <TransferProgress item={item} />}
            {item.error && <span className="dl-error">{item.error}</span>}
            {item.path && <span>{item.path}</span>}
          </div>
          <div className="dl-actions">
            {item.status === "failed" && <button className="secondary-button compact" disabled={busy} onClick={() => d.retry(item.id)}>{t("dl.retry")}</button>}
            <button className="icon-button" disabled={busy} aria-label={t("dl.remove") + " · " + item.title} title={t("dl.remove")} onClick={() => d.remove(item.id)}>
              <XIcon size={16} />
            </button>
          </div>
        </div>)}
      </>}
    </section>
  </div>;
}
