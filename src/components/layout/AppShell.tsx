import { DownloadSimpleIcon } from "@phosphor-icons/react/dist/csr/DownloadSimple";
import type { ReactNode } from "react";
import { CpuIcon } from "@phosphor-icons/react/dist/csr/Cpu";
import { ClockCounterClockwiseIcon } from "@phosphor-icons/react/dist/csr/ClockCounterClockwise";
import { LockSimpleIcon } from "@phosphor-icons/react/dist/csr/LockSimple";
import { SlidersHorizontalIcon } from "@phosphor-icons/react/dist/csr/SlidersHorizontal";
import { VideoCameraIcon } from "@phosphor-icons/react/dist/csr/VideoCamera";
import { LightningIcon } from "@phosphor-icons/react/dist/csr/Lightning";
import type { AppTab, SystemStatus } from "../../types";
import { useI18n } from "../../i18n";
import { WhisperTubeLogo } from "../common/WhisperTubeLogo";
import { WindowTitleBar } from "./WindowTitleBar";

type AppShellProps = {
  tab: AppTab;
  historyCount: number;
  runtimeReady: boolean;
  systemLoading: boolean;
  system: SystemStatus | null;
  onTabChange: (tab: AppTab) => void;
  children: ReactNode;
};

export function AppShell({
  tab,
  historyCount,
  runtimeReady,
  systemLoading,
  system,
  onTabChange,
  children,
}: AppShellProps) {
  const { t } = useI18n();
  const customTitleBar = typeof navigator !== "undefined" && /windows|linux/i.test(navigator.userAgent);
  const pageCopy: Record<AppTab, { title: string; description: string }> = {
    transcribe: { title: t("page.transcribe.title"), description: t("page.transcribe.description") },
    downloader: { title: t("nav.downloader"), description: t("dl.description") },
    history: { title: t("page.history.title"), description: t("page.history.description") },
    settings: { title: t("page.settings.title"), description: t("page.settings.description") },
  };
  const copy = pageCopy[tab];

  return (
    <div className="app-window-shell">
      <WindowTitleBar />
      <div className={`app-shell ${customTitleBar ? "app-shell-with-window-titlebar" : ""}`}>
      <aside className="sidebar">
        <div className="brand-header">
          <div className="brand-logo-wrap">
            <WhisperTubeLogo size={32} />
          </div>
          <div className="brand-identity">
            <strong className="brand-name">WhisperTube</strong>
            <span className="brand-tagline">{t("app.tagline")}</span>
          </div>
        </div>

        <nav className="nav-container">
          <NavItem
            active={tab === "transcribe"}
            icon={<VideoCameraIcon aria-hidden="true" size={18} />}
            onClick={() => onTabChange("transcribe")}
          >
            {t("nav.transcribe")}
          </NavItem>
          <NavItem
            active={tab === "downloader"}
            icon={<DownloadSimpleIcon aria-hidden="true" size={18} />}
            onClick={() => onTabChange("downloader")}
          >
            {t("nav.downloader")}
          </NavItem>
          <NavItem
            active={tab === "history"}
            icon={<ClockCounterClockwiseIcon aria-hidden="true" size={18} />}
            badge={historyCount > 0 ? historyCount : undefined}
            onClick={() => onTabChange("history")}
          >
            {t("nav.history")}
          </NavItem>
          <NavItem
            active={tab === "settings"}
            icon={<SlidersHorizontalIcon aria-hidden="true" size={18} />}
            onClick={() => onTabChange("settings")}
          >
            {t("nav.settings")}
          </NavItem>
        </nav>

        <div className="sidebar-footer">
          <div className="runtime-card">
            <div className="runtime-header">
              <span className={`status-dot ${runtimeReady ? "dot-online" : "dot-warning"}`} />
              <span className="runtime-label">
                {systemLoading ? t("status.checking") : runtimeReady ? t("status.ready") : t("status.setupNeeded")}
              </span>
            </div>

            <div className="hardware-spec">
              <div className="hardware-icon-box">
                {system?.gpuName ? <LightningIcon aria-hidden="true" size={14} className={system.nvidia ? "nvidia-icon" : undefined} /> : <CpuIcon aria-hidden="true" size={14} />}
              </div>
              <div className="hardware-details">
                <span className="hardware-name">
                  <span title={system?.gpuName ?? undefined}>{system?.gpuName ?? `${system?.cpuThreads ?? "—"} ${t("hardware.cpuThreads")}`}</span>
                </span>
                <span className="hardware-sub">
                  {system?.nvidia && system.gpuMemoryMb
                    ? `${Math.round(system.gpuMemoryMb / 1024)} ${t("hardware.vram")}`
                    : system?.gpuName
                      ? t("hardware.gpu")
                      : t("hardware.cpuCompute")}
                </span>
              </div>
            </div>
          </div>
        </div>
      </aside>

      <main className="main-area">
        <header className="topbar">
          <div className="topbar-title-group">
            <h1 className="topbar-heading">{copy.title}</h1>
            <p className="topbar-subtitle">{copy.description}</p>
          </div>

          <div className="privacy-chip">
            <LockSimpleIcon aria-hidden="true" size={14} className="privacy-icon" />
            <span className="privacy-text">{t("app.localInference")}</span>
          </div>
        </header>

        <div className="main-content-flow">{children}</div>
      </main>
      </div>
    </div>
  );
}

type NavItemProps = {
  active: boolean;
  icon: ReactNode;
  badge?: number;
  onClick: () => void;
  children: string;
};

function NavItem({ active, icon, badge, onClick, children }: NavItemProps) {
  return (
    <button
      type="button"
      className={`nav-item ${active ? "active" : ""}`}
      onClick={onClick}
      aria-label={children}
      aria-current={active ? "page" : undefined}
    >
      <div className="nav-item-icon">{icon}</div>
      <span className="nav-item-label">{children}</span>
      {badge !== undefined && <span className="nav-item-badge">{badge}</span>}
    </button>
  );
}
