import { MinusIcon } from "@phosphor-icons/react/dist/csr/Minus";
import { SquareIcon } from "@phosphor-icons/react/dist/csr/Square";
import { XIcon } from "@phosphor-icons/react/dist/csr/X";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useEffect, useState } from "react";
import { useI18n } from "../../i18n";
import { WhisperTubeLogo } from "../common/WhisperTubeLogo";

function supportsCustomTitleBar() {
  if (typeof navigator === "undefined") return false;
  return /windows|linux/i.test(navigator.userAgent);
}

export function WindowTitleBar() {
  const { t } = useI18n();
  const supported = supportsCustomTitleBar();
  const [maximized, setMaximized] = useState(false);
  const [actionFailed, setActionFailed] = useState(false);

  useEffect(() => {
    if (!supported) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    const reportFailure = () => { if (!disposed) setActionFailed(true); };
    async function observeWindow() {
      const appWindow = getCurrentWindow();
      const sync = async () => {
        const next = await appWindow.isMaximized();
        if (!disposed) setMaximized(next);
      };
      const listener = await appWindow.onResized(() => { void sync().catch(reportFailure); });
      if (disposed) {
        listener();
        return;
      }
      unlisten = listener;
      await sync();
    }
    void observeWindow().catch(reportFailure);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [supported]);

  if (!supported) return null;
  const maximizeLabel = t(maximized ? "window.restore" : "window.maximize");
  async function runWindowAction(action: "minimize" | "toggleMaximize" | "close") {
    setActionFailed(false);
    try {
      const appWindow = getCurrentWindow();
      await appWindow[action]();
      if (action === "toggleMaximize") setMaximized(await appWindow.isMaximized());
    } catch {
      setActionFailed(true);
    }
  }

  return (
    <div className="window-titlebar" role="presentation">
      <div className="window-titlebar-drag-region" data-tauri-drag-region="deep">
        <span className="window-titlebar-mark" aria-hidden="true">
          <WhisperTubeLogo size={20} />
        </span>
        <span className="window-titlebar-title">WhisperTube</span>
      </div>
      {actionFailed && <span className="bad-text" role="status">{t("window.actionFailed")}</span>}
      <div className="window-controls" aria-label={t("window.controls")}>
        <button type="button" className="window-control-button" onClick={() => void runWindowAction("minimize")} aria-label={t("window.minimize")} title={t("window.minimize")}>
          <MinusIcon aria-hidden="true" size={15} />
        </button>
        <button type="button" className="window-control-button" onClick={() => void runWindowAction("toggleMaximize")} aria-label={maximizeLabel} title={maximizeLabel}>
          <SquareIcon aria-hidden="true" size={13} />
        </button>
        <button type="button" className="window-control-button close" onClick={() => void runWindowAction("close")} aria-label={t("window.close")} title={t("window.close")}>
          <XIcon aria-hidden="true" size={16} />
        </button>
      </div>
    </div>
  );
}
