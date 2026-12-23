import { lazy, Suspense, useState } from "react";
import { AppUpdateBanner } from "./components/common/AppUpdateBanner";
import { AppShell } from "./components/layout/AppShell";
import { ErrorAlert } from "./components/common/ErrorAlert";
import { TranscribePage } from "./components/transcribe/TranscribePage";
import { useWhisperTube } from "./hooks/useWhisperTube";
import { friendlyError } from "./lib/format";
import { openExternalUrl } from "./services/tauri";
import { useI18n } from "./i18n";

// Keep secondary presentation modules out of the initial transcription bundle.
// The operation-owning hook stays mounted in App while a page module loads.
const DownloaderPage = lazy(() => import("./components/downloader/DownloaderPage"));
const HistoryPage = lazy(() => import("./components/history/HistoryPage").then((module) => ({ default: module.HistoryPage })));
const SettingsPage = lazy(() => import("./components/settings/SettingsPage").then((module) => ({ default: module.SettingsPage })));

export default function App() {
  const app = useWhisperTube();
  const { t } = useI18n();
  const [dismissedUpdateVersion, setDismissedUpdateVersion] = useState<string | null>(null);
  const showUpdateBanner = Boolean(
    app.appUpdate &&
    app.appUpdateStatus !== "up-to-date" &&
    dismissedUpdateVersion !== app.appUpdate.version,
  );
  async function handleManualUpdateCheck() {
    setDismissedUpdateVersion(null);
    await app.checkForAppUpdate();
  }

  return (
    <AppShell
      tab={app.tab}
      historyCount={app.historyTotalCount}
      runtimeReady={app.runtimeReady}
      systemLoading={app.systemLoading}
      system={app.system}
      onTabChange={app.setTab}
    >
      <ErrorAlert
        message={app.error ?? (!showUpdateBanner ? app.appUpdateError : null)}
        onDismiss={() => {
          app.setError(null);
          app.clearAppUpdateError();
        }}
      />
      {showUpdateBanner && app.appUpdate && app.tab !== "settings" && (
        <AppUpdateBanner
          update={app.appUpdate}
          status={app.appUpdateStatus}
          progress={app.appUpdateProgress}
          error={app.appUpdateError}
          busy={app.operationActive}
          onInstall={app.installAppUpdate}
          onCancelDownload={app.cancelAppUpdateDownload}
          onDismiss={() => setDismissedUpdateVersion(app.appUpdate?.version ?? null)}
        />
      )}

      <Suspense fallback={<p className="page-loading" role="status">{t("workspace.loadingPage")}</p>}>
      {app.tab === "transcribe" && (
        <TranscribePage
          url={app.url}
          busy={app.busy}
          operationActive={app.operationActive}
          inspecting={app.inspecting}
          metadata={app.metadata}
          hasResult={Boolean(app.result)}
          progress={app.progress}
          transcriptionElapsedMs={app.transcriptionElapsedMs}
          transcriptionStartedAt={app.transcriptionStartedAt}
          selectedModel={app.selectedModel}
          backend={app.backend}
          system={app.system}
          models={app.models}
          modelId={app.modelId}
          language={app.language}
          keepAudio={app.keepAudio}
          canStart={app.canStart}
          resumeStage={app.resumeStage}
          checkingResume={app.checkingResume}
          retryAvailable={app.retryAvailable}
          modelDownloadBlocked={app.modelDownloadBlocked}
          runtimeReady={app.runtimeReady}
          computeTargetId={app.computeTargetId}
          downloadingModel={app.downloadingModel}
          accelerators={app.system?.accelerators ?? []}
          installingCuda={app.installingCuda}
          cudaDownloadPercent={app.cudaDownloadPercent}
          installingAccelerator={app.installingAccelerator}
          acceleratorDownloadPercent={app.acceleratorDownloadPercent}
          networkSpeedBytesPerSecond={app.networkSpeedBytesPerSecond}
          vramWarning={app.vramWarning}
          acceleratorWarning={app.acceleratorWarning}
          result={app.result}
          copied={app.copied}
          searchQuery={app.searchQuery}
          filteredSegments={app.filteredSegments}
          onTabChange={app.setTab}
          onUrlChange={app.setUrl}
          onInspect={app.inspectVideo}
          onDownloadVideo={app.downloadVideo}
          videoBytes={app.videoBytes}
          savedVideo={app.savedVideo}
          onImportAudio={app.importLocalAudio}
          onClear={app.clearTranscription}
          onCancelInspection={app.cancelInspection}
          onCancelTranscription={app.cancelJob}
          cancellingInspection={app.cancellingInspection}
          onModelChange={app.setModelId}
          onComputeTargetChange={app.setComputeTarget}
          onLanguageChange={app.setLanguage}
          onKeepAudioChange={app.setKeepAudio}
          onDownloadModel={app.downloadModel}
          onCancelModel={app.cancelJob}
          onInstallCuda={app.installCuda}
          onCancelCuda={app.cancelJob}
          onInstallAccelerator={app.installAccelerator}
          onCancelAccelerator={app.cancelJob}
          onStart={app.startTranscription}
          onRefreshCompute={() => void app.refreshSystem()}
          onCopy={app.copyTranscript}
          onExport={app.exportFile}
          onRevealAudio={app.revealAudio}
          onSearchChange={app.setSearchQuery}
        />
      )}
      {app.tab === "downloader" && <DownloaderPage downloads={app.downloader} busy={app.operationActive} />}
      {app.tab === "history" && (
        <HistoryPage
          history={app.history}
          hasMore={app.historyHasMore}
          loadingMore={app.loadingMoreHistory}
          operationActive={app.operationActive}
          onRefresh={() => void app.refreshSystem("history")}
          onLoadMore={app.loadMoreHistory}
          onLoad={app.loadHistory}
          onDelete={app.deleteHistory}
          onDeleteFiles={app.deleteHistoryFiles}
          onListFiles={app.listHistoryFiles}
          onRevealFile={app.revealHistoryFile}
          onTabChange={app.setTab}
        />
      )}
      {app.tab === "settings" && (
        <SettingsPage
          cookiesPath={app.cookiesPath}
          system={app.system}
          models={app.models}
          busy={app.operationActive}
          resettingData={app.resettingData}
          historyTotalCount={app.historyTotalCount}
          downloadingModel={app.downloadingModel}
          accelerators={app.system?.accelerators ?? []}
          installingCuda={app.installingCuda}
          cudaDownloadPercent={app.cudaDownloadPercent}
          installingAccelerator={app.installingAccelerator}
          acceleratorDownloadPercent={app.acceleratorDownloadPercent}
          networkSpeedBytesPerSecond={app.networkSpeedBytesPerSecond}
          updateChecking={app.appUpdateStatus === "checking"}
          appUpdate={app.appUpdate}
          appUpdateStatus={app.appUpdateStatus}
          appUpdateProgress={app.appUpdateProgress}
          appUpdateError={app.appUpdateError}
          onSelectCookiesFile={app.selectCookiesFile}
          onClearCookiesFile={app.clearCookiesFile}
          onOpenUrl={(url) => openExternalUrl(url).catch((cause) => app.setError(friendlyError(cause)))}
          onDownloadModel={(id) => void app.downloadModel(id, "auto")}
          onCancelModel={app.cancelJob}
          onRemoveModel={app.removeModel}
          onResetUserData={app.resetUserData}
          jobCache={app.jobCache}
          onLoadJobCache={app.loadJobCache}
          onDiscardJobCache={app.discardJobCache}
          onRefresh={() => void app.refreshSystem()}
          onInstallCuda={app.installCuda}
          onCancelCuda={app.cancelJob}
          onInstallAccelerator={app.installAccelerator}
          onCancelAccelerator={app.cancelJob}
          onCheckForUpdate={handleManualUpdateCheck}
          onInstallAppUpdate={app.installAppUpdate}
          onCancelAppUpdateDownload={app.cancelAppUpdateDownload}
        />
      )}
      </Suspense>
    </AppShell>
  );
}
