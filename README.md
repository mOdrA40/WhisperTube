# WhisperTube

WhisperTube is a local-first desktop app that turns local audio files and videos from supported platforms into transcripts using `yt-dlp`, FFmpeg, and local Whisper/Qwen engines. Audio and transcript processing stay on the user's device.

Other languages: [Bahasa Indonesia](README_ID.md) · [中文（普通话）](README_CN.md)

## App preview

Take a look at the desktop interface before [downloading WhisperTube](https://github.com/mOdrA40/WhisperTube/releases/latest). These screenshots show the Windows app in English; the layout and available options may vary by version, operating system, and hardware.

**Transcription workspace** — check a video link, choose a model, language, and compute backend, then start transcription.

![WhisperTube transcription workspace with video preview, model selection, language, and compute backend](docs/screenshots/transcribe.png)

<details>
<summary>View History and Settings (4 screenshots)</summary>

**History** — reopen saved transcription results and manage their files.

![WhisperTube History page with a saved transcription and file management actions](docs/screenshots/history.png)

**Settings: general, source access, and models** — choose the interface language, import an optional cookies.txt file, and manage Whisper models.

![WhisperTube Settings showing interface language, optional cookies file, and Whisper models](docs/screenshots/settings-general.png)

**Settings: compute engine** — inspect detected hardware, memory, and installed CPU/GPU components.

![WhisperTube compute settings showing detected GPU, memory, CPU engine, CUDA, and Vulkan options](docs/screenshots/settings-compute.png)

**Settings: storage, updates, and local data** — review unfinished work, check for updates, inspect external components, and reset application data.

![WhisperTube Settings showing unfinished work, application updates, external components, and data reset](docs/screenshots/settings-storage-updates.png)

</details>

Use **Choose local audio** to select MP3, WAV, M4A, AAC, FLAC, OGG, Opus, WMA, AIFF, WebM, or MP4 files (up to 4 GiB / 8 hours). FFmpeg verifies that the file contains decodable audio before transcription. Local files require FFmpeg and an installed transcription model/engine; no URL, cookies, yt-dlp, or JavaScript runtime is needed. The original file is never moved or deleted. Select the same unchanged file again to reuse saved audio/checkpoints after interruption; replacing or modifying the file invalidates its cache identity.

Local MP3 imports first use strict decoding. For recognized MP3 packet/decoder errors, inspection and conversion automatically retry with FFmpeg's decoding-frame failure limit set to 1%. Other formats, access failures, cancellation, and timeouts do not trigger recovery. Recovery must finish successfully with a valid, bounded audio duration and PCM WAV. The app displays a recovery warning before transcription and stores it in the result/history and retry cache; recovered audio may omit damaged sections or shift timestamps. No manual WAV conversion is needed, and the original file is unchanged. This limit measures decoder failures, not a guarantee that 99% of the original recording is intact. Files that cannot pass recovery still need re-exporting from their recording app.

## Model providers

Choose **OpenAI · Whisper** or **Alibaba · Qwen** in the provider dropdown; only that provider’s models are displayed. Qwen3-ASR-1.7B Q8 runs locally through a separately downloaded native runtime, without Python or cloud credentials. Its subtitle timestamps follow audio sections and are approximate; use Whisper for aligned subtitles. See [Qwen setup, hardware, and limitations](docs/TROUBLESHOOTING.md#qwen-installation-cuda-or-subtitle-timing).

## Current scope

- Windows 10/11 x64 is the primary development and testing target.
- English is the default interface language. Indonesian and Simplified Chinese are also available from Settings.
- CPU inference is included in the development setup.
- NVIDIA CUDA is optional and installed separately so the base setup stays small.
- The app detects the current operating system, architecture, and available GPU before offering optional components.

Supported source families include YouTube, TikTok, X/Twitter, Facebook, Instagram, Reddit, Twitch, Vimeo, Dailymotion, Pinterest, LinkedIn, Tumblr, Bilibili, and VK. Support is based on the current yt-dlp extractor and can change as each platform changes.

**Download without transcription** — Paste a link, select **Check video**, then **Download MP4** and choose a new filename. No AI model is required. The source must provide video and audio tracks compatible with MP4. Limits are 8 hours of media, 4 GiB per output file and 2 hours of download time. Temporary files may use up to about 8 GiB in the destination folder. You can cancel the download. Downloads stay outside transcription history.

### Downloader

Choose **Single video** or **Playlist**, paste a URL and select MP4 (360p, 480p, 720p, 1080p, 1440p or 2160p/4K) or stereo MP3 at 192 kbps. MP4 resolution is a height ceiling. A source without an eligible stream fails instead of being upscaled. Select **Add to queue** to load up to 100 playlist entries at a time. Each entry keeps its selected format. Remove unwanted entries, choose a folder and select **Download**.

Choose 1–4 **Simultaneous downloads** (default 2). Each video shows progress, transfer size, speed and time remaining when available. The ≈ symbol marks estimates. Merging or conversion may change the final size.

**Pause queue** stops all active transfers. You can close the app and select **Resume** in Downloader after reopening. The queue runs in order and never restarts automatically. Choose another folder if the original drive is unavailable. For failed entries select **Retry**, then start the queue.

Local SQLite stores URLs, titles, formats, order, status and the destination folder. The app keeps partial files under `download-parts` in its data directory. yt-dlp resumes compatible byte ranges or fragments when available. A changed stream or a server without range support may require restarting the download. Interrupted MP3 conversion restarts from the downloaded source. Allow space on both the app drive and destination drive.

Removing a queue entry discards its partial data. Download history is separate. Removing a history record or resetting app data leaves exported files intact. Reset clears the queue and partial files.

Linux and macOS developers must rerun runtime setup to enable MP3 encoding.

For predictable disk and memory use, transcription is limited to on-demand media and completed live replays with a known duration of at most 8 hours. Inference runs in sections of approximately five minutes, with validated checkpoints for retry. Active live streams and upcoming streams are rejected before download. See [Resuming transcription](#resuming-transcription) for the quality and memory limits.

YouTube replays still marked `post_live` can be inspected once the stream has
ended and its duration is known. Before transcription, the download rechecks
that status and duration, fails on unavailable fragments, and verifies decoded
audio. For ended YouTube streams, WhisperTube measures the downloaded audio
locally before conversion. It uses that duration even if the video metadata
underestimates or overestimates it by several seconds. A warning shows both
durations when they differ by more than two seconds. Wait for YouTube processing
and check again if you need the complete replay.
Members-only replays still require cookies from an account with access.

## Features

When public Instagram Reels or LinkedIn video posts omit duration, metadata
inspection attempts a temporary audio download capped at 32 MiB/45 seconds,
then verifies local audio under a 10-second watchdog. Cookies are not mandatory
when this succeeds. Temporary files are cleaned up; transcription downloads
audio again. Login, regional and anti-bot restrictions may still require cookies.

YouTube works out of the box with QuickJS-NG and yt-dlp's EJS scripts included in the installer. The same runtime handles YouTube videos embedded on other supported platforms. Installed users can paste a YouTube link without setting up Node.js, Deno, or PATH.

- Paste a supported video URL and inspect metadata before downloading.
- Public videos.
- Login-protected videos through an imported Netscape `cookies.txt` file. The app never asks for site passwords.
- Manual Netscape `cookies.txt` access works across browser families.
- Download `bestaudio/best`; the original download is not converted to MP3 first.
- FFmpeg normalization to signed 16-bit PCM WAV, mono, 16 kHz.
- Local whisper.cpp inference.
- Three interface languages: English, Bahasa Indonesia, and 中文（普通话）.
- Model manager:
  - Fast: `base` (~142 MB)
  - Balanced: `large-v3-turbo-q5_0` (~547 MB)
  - Accurate: `large-v3-q5_0` (~1.1 GB)
- SHA-256 verification for models against pinned checksums.
- CPU fallback.
- Windows x64 NVIDIA CUDA acceleration, installed on demand from the pinned official whisper.cpp release.
- Metal and Vulkan accelerator packs only appear when the platform, architecture, and compatible GPU detection match.
- Progress reporting, cancellation, timestamped transcripts, TXT/SRT/VTT export, and local SQLite history.
- Model and source-video download progress show transferred bytes, with cancellable model downloads.
- Transcription progress shows CPU/GPU utilization when the platform exposes those metrics, plus download network speed.
- Clear the current URL, preview, and transcript from the workspace. Permanently delete individual history items or batches of up to 100.
- Failed/cancelled jobs automatically retain temporary progress. Retry the same source and settings to resume unfinished sections.
- After success, the WAV is removed unless `Keep audio after completion` is enabled.
- Native notifications distinguish successful transcription, completion with a duration note, failure, and cancellation when the main window is not focused, for both Whisper and Qwen. Cancellation is silent on Windows. Messages follow the interface language without video titles or transcript content. OS notification settings or Do Not Disturb can suppress banners; delivery failure never changes the job result.

### Resuming transcription

Partial downloads are retained for yt-dlp continuation when supported by the platform/protocol. Interrupted FFmpeg conversion restarts from the downloaded source; completed WAV conversion is reused. Inference processes sections of approximately five minutes (at most 301 seconds), preferring a nearby quiet boundary. Each section is saved atomically only after the child succeeds and its JSON validates. After memory pressure, cancellation, or app shutdown, retrying reuses valid checkpoints and repeats the interrupted section.

Checkpoints match the audio SHA-256, model, language, backend/device, application version, and algorithm version. Changing inference settings starts a new transcript while retaining compatible source audio. Timestamps are shifted back to their original positions for TXT/SRT/VTT and history. This does not restore decoder state from RAM: the model reloads per section, boundary recognition may differ from whole-file inference, and sufficient model memory is still required.

Caches reside in local jobs storage, count toward the 20 GiB quota, and are removed after history commits. Startup retries interrupted cleanup of committed jobs, preserving WAV files only when the saved result retains audio. Unreferenced jobs at least 24 hours old are cleaned on startup. A deferred history-deletion warning does not stop cleanup of other jobs. Cookies are excluded from checkpoints. Once memory is available, select **Transcribe** again; retries do not run automatically.

Settings lets you review unfinished jobs and discard individual retry caches to free space. Discarding a cache loses that job's retry progress while preserving installed models and committed history.

## Windows development setup

### 1. Extract the project

For example:

```text
D:\Projects\WhisperTube
```

Avoid protected directories such as `C:\Program Files` during development.

### 2. Install prerequisites

#### Node.js

Use Node.js 22 or newer:

```powershell
node -v
npm -v
```

#### Rust

Install Rust from <https://rustup.rs/>. Open a new PowerShell window afterward:

```powershell
rustc --version
cargo --version
```

#### PowerShell 7 for regression tests

Windows regression tests require PowerShell 7 or newer (`pwsh`) on `PATH`.
Windows PowerShell 5.1 (`powershell.exe`) does not satisfy this requirement;
the maintenance scripts tested here use PowerShell 7 encoding options.

```powershell
winget install --id Microsoft.PowerShell --source winget
```

Open a new terminal, verify `pwsh --version`, then run `npm run test:frontend`.
The test command checks this prerequisite before running Vitest and fails with
installation instructions if the runner is unavailable; it does not skip the tests.

#### Microsoft C++ Build Tools

Install Visual Studio Build Tools and select the **Desktop development with C++** workload. Keep the MSVC x64 compiler and a Windows SDK selected. The setup copies and verifies the Microsoft CRT and OpenMP redistributable DLLs next to the bundled CPU engine. WebView2 Runtime is normally already available on Windows 10/11.

### 3. Open PowerShell in the project folder

```powershell
cd D:\Projects\WhisperTube
```

If PowerShell blocks local scripts, bypass the policy only for the current terminal:

```powershell
Set-ExecutionPolicy -Scope Process Bypass
```

### 4. Run the bootstrap

```powershell
.\scripts\setup-windows.ps1
```

The script checks Node/npm/Rust, downloads `yt-dlp.exe`, QuickJS-NG, FFmpeg, and the whisper.cpp CPU engine, installs JavaScript dependencies, and runs a runtime self-check. Whisper models are downloaded later from the UI.

Development runtime files are stored under:

```text
src-tauri\runtime\windows\
```

### 5. Start the development app

```powershell
.\scripts\run-dev.ps1
```

or:

```powershell
npm run tauri:dev
```

The first Rust compilation can take a while. Later runs use incremental compilation. If Vite reports that port `1420` is already in use, close the previous development process before starting another one.

### 6. Download a model

Open the model panel and choose a model. `Balanced` is a good starting point for general use. Model files are stored in the user's application data, not in the source tree.

When a supported NVIDIA CUDA path is available, WhisperTube reads total and free VRAM and applies conservative model guardrails. These limits are safety checks, not a universal guarantee because drivers and other applications can consume VRAM.

### 7. Optional acceleration

Open **Settings → Hardware**. WhisperTube only offers an accelerator that matches the current platform and detected hardware:

- Windows x64 + detected NVIDIA GPU: CUDA may be installed from the official pinned whisper.cpp release.
- macOS: the matching Apple Metal pack can be offered.
- Windows/Linux x64 with a detected GPU: the matching Vulkan pack can be offered as an alternative accelerator.
- A CPU-only or unsupported device does not receive an irrelevant accelerator download button.

When multiple GPUs are available, the compute selector lists installed targets
such as `CUDA · NVIDIA RTX` or `VULKAN · AMD Radeon (iGPU)`. Auto prefers a
working CUDA target on supported Windows NVIDIA systems; manual targets let
you choose a specific CUDA or Vulkan device.

The CUDA package is large, so it is deliberately excluded from the base setup. The app downloads it into user app storage and verifies its SHA-256 before activation.

On Linux x64, manually provisioned Qwen CUDA accepts numeric and UUID masks in
`CUDA_VISIBLE_DEVICES`. The driver resolves the mask, including `CUDA_DEVICE_ORDER`,
and WhisperTube restricts the worker to the selected GPU's UUID.

For development-only CUDA files under `src-tauri/runtime-dev/windows`, run
`npm run clean:dev-runtime` when you want to remove the developer runtime. This
does not touch models or runtimes in the user's application data.

On macOS or Linux, run `npm run clean:dev-runtime:unix` to remove the current
host's generated runtime under `src-tauri/runtime/macos` or
`src-tauri/runtime/linux`. Run the matching platform setup script again before
starting development.

### Uninstalling and local data

WhisperTube separates installed application files from user data. To remove
models, history, jobs, saved audio, and downloaded runtimes on any platform,
use **Settings → Reset WhisperTube data** before removing the application.
External files such as a user-selected `cookies.txt` and exports outside
WhisperTube storage are not removed.

- **Windows NSIS setup EXE:** uninstalling from Windows Settings or from
  `uninstall.exe` offers one delete-app-data checkbox. Leave it unchecked to
  keep data for reinstall, or check it to remove only the managed data listed
  above. WebView/configuration and external files are preserved in either case.
  Application updates always retain user data.
- **macOS DMG/app:** moving the `.app` to Trash removes the application but
  does not remove app-local data. Use the in-app reset first if a full cleanup
  is wanted.
- **Linux AppImage:** deleting the AppImage does not remove app-local data.
  For Debian/Ubuntu packages, removing the package also intentionally keeps
  user data; use the in-app reset first for a full cleanup.
- **Development mode:** `npm run tauri:dev` has no OS uninstaller. The
  developer-only runtime can be removed with `npm run clean:dev-runtime`.

Default app-local data locations are `%LOCALAPPDATA%/app.whispertube.local`
on Windows, `~/Library/Application Support/app.whispertube.local` on macOS,
and `${XDG_DATA_HOME:-~/.local/share}/app.whispertube.local` on Linux.

### 8. First transcription

1. Paste a supported video link.
2. Select **Check video**.
3. Confirm that the metadata preview appears.
4. Download and select a model.
5. Leave **Compute backend** on **Auto** unless you need a specific backend.
6. Choose a transcription language or **Auto detect**.
7. Select **Transcribe now**.

The internal pipeline is:

```text
Supported video source
  ↓ yt-dlp bestaudio
original audio stream
  ↓ FFmpeg
WAV PCM s16le / mono / 16 kHz
  ↓ whisper.cpp
segments + timestamps
  ↓
JSON + TXT + SRT + VTT + SQLite history
```

## Login-protected videos

Log in to the relevant platform first. In WhisperTube, open **Settings → Source access** and import a fresh Netscape-format `cookies.txt` file. Then return to Transcribe and select **Check video**.

WhisperTube does not request site credentials or copy cookies into its database. It gives `yt-dlp` a temporary copy in application storage, which yt-dlp may update. The copy is removed when the process finishes; copies left by a crash are cleaned at the next startup. The original export is never rewritten. Extractor, authentication, anti-bot, and platform changes can still affect protected downloads; keeping `yt-dlp` current is the first line of defense.

WhisperTube uses the same copy to resolve supported short links. It sends only unexpired cookies that match the domain and path of each validated HTTPS request. Browser encryption can prevent exporting usable cookies, so keep the file fresh and private.

## Build a Windows installer

After development testing succeeds:

```powershell
.\scripts\build-windows.ps1
```

The installer is produced under:

```text
src-tauri\target\release\bundle\
```

`npm run tauri:build` is the full release build: it compiles Rust in release mode, builds the frontend, bundles runtime resources, and creates the Windows installer. It is not required for every development test.

### Build cache budget

Successful npm Tauri release builds clear only `build`, `deps`, `incremental` and `.fingerprint` under `src-tauri/target/release`. App binaries, runtime and signed bundles outside those directories stay in place. Dev and test profiles disable debug symbols and incremental compilation. Rebuilds can take longer.

Before and after `npm run tauri:dev` and after successful Tauri builds, the same four debug directories are cleared if their combined size exceeds 2 GiB. Set `WHISPERTUBE_DEV_CACHE_MB` in MiB (0 always clears). Usage can exceed the budget between checks. Run `npm run cache:trim` to check debug manually after direct Cargo commands or forced exits. Use `npm run clean:build` to clear both caches. The helper requires rustc 1.89+, targets only the standard local paths and refuses locked or linked caches.

## Build macOS and Linux bundles from source

The Windows installer is not the only build path. macOS and Linux must be
built on their native host environments because Tauri uses the host's native
WebView and packaging toolchain. The repository includes native bootstrap and
build scripts for both platforms.

### macOS

Install Xcode Command Line Tools, Homebrew, Rust, and Node.js first. Then run
from the repository root:

```bash
xcode-select --install
chmod +x scripts/setup-macos.sh scripts/build-macos.sh
./scripts/setup-macos.sh
./scripts/build-macos.sh
```

The setup builds separate CPU and Metal whisper engines. The application
bundles are written under `src-tauri/target/release/bundle/`, including the
native `.app` and `.dmg` outputs when supported by the host.

### Linux (Ubuntu/Debian)

Install Tauri's system dependencies first:

```bash
sudo apt-get update
sudo apt-get install libwebkit2gtk-4.1-dev build-essential curl wget file perl libxdo-dev libssl-dev libmp3lame-dev libayatana-appindicator3-dev librsvg2-dev patchelf xdg-utils cmake pkg-config git nasm xz-utils
```

Then run:

```bash
chmod +x scripts/setup-linux.sh scripts/build-linux.sh
./scripts/setup-linux.sh
./scripts/build-linux.sh
```

The Linux script builds a pinned static FFmpeg and CPU whisper engine; the
application script requests Debian and AppImage bundles. Outputs are written under
`src-tauri/target/release/bundle/`. Other distributions need their equivalent
WebKitGTK, compiler, OpenSSL, and packaging dependencies.

yt-dlp uses the bundled FFmpeg for delegated HLS downloads. Run platform setup
again if your Linux runtime predates HTTPS support or your macOS runtime
predates TLS 1.3 support. macOS setup builds FFmpeg with static OpenSSL from
Homebrew and verifies a delegated HLS download from a TLS 1.3-only server.
On Linux, including AppImage, bundled FFmpeg uses an available CA bundle from
the host distribution. On macOS it uses `/etc/ssl/cert.pem` by default. An
explicit `SSL_CERT_FILE` takes precedence on both platforms.

The Linux bundle should be built on the oldest supported base distribution;
glibc compatibility can prevent a bundle built on a newer distribution from
running on an older one.

The `.github/workflows/build-application-bundles.yml` runs native builds on
GitHub-hosted Windows, macOS, and Linux runners. Run checks and dependency audits
locally before pushing; there are no separate CI audit or quality-gate workflows. Run it
manually to get short-lived workflow artifacts. To publish native NSIS, DMG,
Debian and AppImage installers, push an unused `vX.Y.Z` application tag matching
all three version manifests. Updater artifacts use Tauri signatures for update verification;
Windows has no Authenticode signing yet, and macOS uses a free ad-hoc signature
without Apple notarization.
Each installer is accompanied by a SHA-256 sidecar. The application bundles
also contain the project license and third-party notices.

The manual `metal_smoke` workflow input runs native inference and the
initialization failure checks against both bundled Metal engines. It uses
matching GPU runners configured through `WHISPERTUBE_METAL_ARM64_RUNNER` and
`WHISPERTUBE_METAL_X64_RUNNER`.

## Accelerator releases for maintainers

`.github/workflows/build-accelerator-packs.yml` builds Metal and Vulkan packs from a pinned official whisper.cpp tag. Run the workflow manually to test artifacts, or push a tag such as `accelerators-v0.1.0` to publish a GitHub Release with SHA-256 sidecars.

The repository can remain private during development and CI. Before shipping an EXE, the accelerator release must be public because the app does not embed a GitHub token. CUDA Windows downloads continue to use the pinned upstream whisper.cpp release.

After the accelerator release is public, maintainers must copy its verified hashes into the application build:

```powershell
.\scripts\sync-accelerator-hashes.ps1
.\scripts\sync-accelerator-hashes.ps1 -Apply
```

Review the source diff, run the release checks, and rebuild the application. The first command is read-only; `-Apply` enables downloads for the four matching platform packs. Do not replace release assets after the application has been built.

The default repository and tag come from `src-tauri/src/accelerators.rs`. `-Apply` rejects a repository/tag different from the catalog; update the catalog identity first when moving to another release.

## Project structure

```text
WhisperTube/
├─ src/
│  ├─ components/          # UI components
│  ├─ assets/fonts/        # Bundled interface fonts
│  ├─ i18n.tsx             # English/Indonesian/Chinese UI translations
│  ├─ hooks/               # Application state and actions
│  ├─ services/            # Tauri IPC boundary
│  └─ styles.css
├─ src-tauri/
│  ├─ src/                  # Rust commands and domain modules
│  ├─ capabilities/
│  ├─ runtime/              # Development runtime downloads
│  ├─ Cargo.toml
│  └─ tauri.conf.json
├─ scripts/
├─ THIRD_PARTY_NOTICES.md
├─ README.md               # English, default documentation
├─ README_ID.md            # Indonesian documentation
└─ README_CN.md            # Simplified Chinese documentation
```

## Local data

Tauri selects the platform-specific app-local-data directory. WhisperTube stores model files, job data, exports, and `whispertube.db` there. Failed jobs retain source/audio and completed transcription checkpoints for retry, regardless of the final audio preference. After success, checkpoints are removed and WAV is retained only when `Keep audio after completion` is enabled. Unreferenced jobs are eligible for startup cleanup after the 24-hour grace period. Job storage has a 20 GiB safety quota and its current usage is shown in Settings.

## Security decisions

- Source URLs are restricted to an explicit allowlist of supported video hosts before downloader execution.
- The frontend has no arbitrary shell execution capability.
- External processes are launched by Rust with argument arrays, not concatenated shell commands.
- Known model and accelerator downloads are verified with checksums before activation.
- The short-link resolver and yt-dlp read imported cookies for the selected local operation.
- Only one transcription job and one runtime installer can run at a time; job reservation is independent of child-process PID state.
- Cancellation terminates the registered process tree through an owned Windows Job Object or a Unix process group. Shutdown uses the same ownership registry, so a stale PID is never used to terminate an unrelated process.
- Failed/cancelled jobs preserve temporary progress for retry within the storage quota and orphan retention period; runtime bootstrap downloads are pinned and checksum-verified before activation.

## Known limitations

1. The pinned CUDA bootstrap currently targets Windows x64 with a detected NVIDIA driver.
2. Metal and Vulkan packs require matching public GitHub Release assets and are not bundled into the base source setup.
3. Protected downloads depend on the exported cookies format, yt-dlp compatibility, and platform authentication behavior.
4. Login-protected downloads can break when a platform changes authentication, anti-bot, or extractor requirements.
5. There are no playlist/batch jobs, speaker diarization, word-level subtitle editing, or runtime/model auto-updates yet. App updates are handled by the signed Tauri updater; see [`docs/UPDATER.md`](docs/UPDATER.md).
6. Native scripts and CI build macOS and Linux packages. macOS uses ad-hoc signing. Platform signing, notarization, and broad distro and hardware QA are still in progress.
7. macOS/Linux bootstrap builds FFmpeg statically from a pinned source archive; clean-machine redistribution and license QA are still required.

## License

WhisperTube source code is MIT-licensed. Runtime components and bundled fonts retain their upstream licenses; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
