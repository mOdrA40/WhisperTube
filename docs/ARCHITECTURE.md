# WhisperTube Architecture

## Product boundary

WhisperTube is a local-first Tauri desktop application. The React WebView
does not receive arbitrary shell access. It can invoke only the Rust commands
explicitly registered by Tauri.

    React UI
      │ typed invoke/event payloads
      ▼
    Tauri IPC
      ▼
    Rust orchestration
      ├─ validates supported video URLs and local cookie paths
      ├─ owns child-process lifecycle and cancellation
      ├─ owns model paths and checksum verification
      ├─ owns SQLite history
      └─ owns transcript export copying
           │
           ├─ yt-dlp
           ├─ FFmpeg
           ├─ whisper.cpp CPU/CUDA/Metal/Vulkan engines
           └─ application --qwen-worker → transcribe.cpp native library (FFI)

Audio and transcript processing remain on the user's device. Network access is
used for source inspection, media downloads, model downloads, accelerator
downloads, and updater checks.

## Source layout

The frontend follows a one-way state flow:

- App.tsx assembles the application shell and pages;
- useWhisperTube owns state, side effects, operation coordination, and event
  subscriptions;
- services/tauri.ts is the typed IPC adapter;
- i18n.tsx provides English, Indonesian, and Simplified Chinese strings;
- components/ owns presentation and user callbacks.

The Rust backend uses similar boundaries:

- commands.rs contains Tauri command adapters;
- types.rs contains IPC DTOs and transcript limits;
- state.rs contains runtime operation state, cancellation flags, and guards;
- paths.rs resolves application-data, resource, model, job, and runtime paths;
- cookies.rs validates and copies a user-selected cookies.txt into temporary
  application-owned storage for yt-dlp, then removes the internal copy;
- archive.rs centralizes bounded ZIP extraction and staged runtime copying;
- network.rs provides cancellable, timeout-bounded HTTP operations;
- io_cancel.rs provides bounded, cancellable copying and hashing;
- runtime_snapshot.rs validates runtime integrity once and checks file identity
  before subsequent transcription sections;
- job_cache.rs lists and selectively discards unfinished jobs;
- models.rs manages model and optional CUDA downloads;
- sources.rs validates source URLs and performs metadata inspection;
- process.rs provides platform-specific child-process setup and termination;
- durable.rs publishes flushed files and synchronizes directory entries;
- resources.rs checks memory and disk allocations. Unix queries the resolved
  destination filesystem directly, including temporary mounts.
- transcription.rs owns the media-to-transcript pipeline;
- checkpoint.rs shares section validation, resumable inference, and exports
  between Whisper and Qwen;
- qwen.rs selects Qwen CUDA candidates and defines the pinned GGUF model;
- qwen/runtime.rs downloads, verifies, and activates the native Qwen library;
- qwen/worker.rs implements the transcribe.cpp ABI and isolated worker entry;
- history.rs owns SQLite history, result files, and exports;
- history_files.rs owns file inventory, safe location reveal, and durable partial
  deletion of saved audio or transcripts;
- accelerators.rs downloads and activates Metal/Vulkan packs;
- system.rs detects hardware and collects telemetry;
- user_data.rs implements the application-data reset;
- main.rs dispatches --qwen-worker before initializing Tauri;
- lib.rs bootstraps Tauri and registers the commands.

## Transcription pipeline

Metadata inspection is a bounded operation that runs before a transcription.
The transcription state machine is:

    READY
      ↓
    DOWNLOADING
      ↓
    CONVERTING
      ↓
    TRANSCRIBING
      ↓
    FINALIZING
      ↓
    DONE

An external stage can terminate in FAILED or CANCELLED.

The pipeline downloads bestaudio/best through yt-dlp, converts it with FFmpeg
to signed 16-bit PCM WAV, mono, 16 kHz, and passes the WAV to the selected
Whisper or Qwen provider. Results contain timestamped segments and are written as
JSON, TXT, SRT, VTT, and a SQLite history row.

Conversion aborts on FFmpeg decode errors. Result and history duration use the
validated PCM sample count. When available audio differs from source metadata
by more than two seconds, result.json retains `sourceDuration` and the UI says
that only the available audio was transcribed. A genuinely shorter audio track
remains usable. Conversion reads one second beyond the accepted duration window
as a bounded sentinel; audio exceeding metadata by more than two seconds or the
eight-hour limit fails validation rather than being silently truncated to the
metadata duration. Cache/checkpoint matching retains the source duration.

The pipeline accepts on-demand media and completed live replays
with a known duration of at most eight hours and a source download limit of
4 GiB. Active and upcoming live streams remain unsupported. checkpoint.rs
divides normalized audio into approximately 300-second sections (maximum
301 seconds), preferring quiet boundaries. A successful section is validated
and checkpointed atomically; matching completed sections are reused on retry.
Native text segments with equal start/end timestamps receive a minimum 1 ms
interval within the chunk, preserving their text in checkpoints and exports.
Missing timestamps are rejected rather than synthesized by the JSON parser.
Before saving fresh engine output, a final segment that starts within the real
audio and spans at most one 30-second decoder window has its endpoint clipped
to the chunk duration if necessary. Earlier outliers, malformed, reversed or
unordered ranges still fail validation; saved checkpoints are validated without
this repair.
The model reloads per section, and boundary recognition can differ from
whole-file inference. The converted WAV size is checked again
before inference, and transcript text, segment count, serialized result size,
and output files have hard limits.

Qwen uses the same outer checkpoints, but divides each section into roughly
20-second recognition windows. Its segment timestamps are approximate window
boundaries, not forced alignment. The parent starts the current application
executable with --qwen-worker; that child loads the versioned transcribe.cpp
library and returns bounded JSON. ABI size/alignment and version checks precede
parameter initialization and inference. A native driver/library crash is isolated from the WebView process;
this is process isolation, not an OS sandbox with reduced user privileges.

## Operation coordination

AppState exposes one exclusive OperationGuard for destructive and long-running
operations. The guard covers:

- metadata inspection;
- transcription;
- model download and deletion;
- runtime installation;
- history reads, deletion, export, and audio reveal;
- advisory resume lookup (including its SQLite and audio-cache reads);
- application update;
- application-data reset.

A transcription reserves the Transcribing state before spawning the blocking
pipeline. Each other operation reserves its own state. Model/runtime reservations
cover both preflight and transfer.
Blocking preflight owns the guard and checks cancellation before and after its
work, so cancelling during preflight prevents the subsequent transfer. The
guard also remains held until that worker finishes if its IPC future is dropped.
The guard releases its reservation on every return path, so an active child-process PID is used for
termination, not as the sole concurrency lock.

Resume lookup owns its history-read reservation inside the blocking worker,
including after its awaiting IPC future is dropped. The UI holds competing
actions while checking the current source; a rejected advisory conflict is
benign, while actual read/state failures remain visible. Reset and deletion
cannot begin while that reader still holds storage handles.

History and Settings dialogs share focus containment. Their containers remain
focusable when every action is disabled, and background siblings are inert
until the dialog closes. Focus listeners and observers are removed on cleanup;
existing inert state and the dialog's trigger-focus behavior are preserved.

The cancellation path sets the relevant cancellation flag and terminates the
active process tree where supported. Child processes are also cleaned up during
application shutdown.

After inference, JobGuard atomically changes Transcribing to Finalizing under
the same lock used by Cancel. If cancellation wins first, finalization does not
start. If finalization wins, Cancel returns job_finalizing without setting the
token; the UI disables Cancel while exports, result.json and history are saved.
The reservation remains held through completion notification delivery and is
released on success, failure, or unwind. Closing the main window during either
Transcribing or Finalizing hides it to the tray and keeps the worker alive.

OS process creation holds a shared spawn gate instead of the registry mutex,
so a slow spawn cannot block status polling or cancellation of another child.
Shutdown closes admission first, then takes that gate exclusively before its
kill snapshot. In-flight creators must register or clean up their child before
shutdown returns; late creators are rejected. Registry locking still protects
lookup, reaping and ownership removal. A barrier-based regression checks this
ordering without relaxing production timeouts.

Cancellation resolves the PID through the owned-process registry. On Unix,
waitid with WNOWAIT observes leader exit without releasing its PID/PGID;
remaining group members are killed before the leader is reaped. On Windows,
the owned Job is terminated on leader exit. Piped execution observes leader
exit independently of stream EOF, then drains buffered output after cleanup.
Output polling sleeps only when neither stream delivers data; bounded read
batches still check cancellation and the watchdog while draining large output.
Unix waits on socket readiness so a blocked writer wakes the reader immediately.
Darwin can return EPERM when a group contains only zombies. macOS accepts that
case only after libproc reports no live members and a second complete group
inventory matches the first. Live members, permission failures, incomplete
metadata, and changing inventories remain errors; the leader stays unreaped
throughout this check so the owned process-group identity cannot be reused.

job-progress events carry the current stage, progress percentage, transferred
bytes, network speed, and best-effort CPU/GPU utilization. Unavailable metrics
are reported as unavailable instead of being guessed.
Download speed uses yt-dlp's current transfer rate, which excludes the resume
offset; the cumulative downloaded-byte counter still includes cached bytes.

Each metadata extractor invocation has a 45-second process timeout and bounded
output retention. For missing duration on concrete Instagram Reels and LinkedIn
post VOD routes, inspection downloads at most 32 MiB of audio to a bounded
buffer under a separate 45-second watchdog, then decodes a temporary local file
to a null sink under a 10-second watchdog. Machine-readable completed FFmpeg
progress supplies measured duration; container text metadata is not trusted.
Only local-file protocols are enabled for this probe. Known live/upcoming
streams, non-YouTube processing streams, and media above eight hours remain rejected. Other routes
with unknown duration remain rejected. No new executable/dependency is bundled.
Temporary files are removed on return; crash leftovers use the existing
UUID-scoped, 24-hour transient cleanup. The transcription download applies the
same source-aware filter and captures extractor duration at before_dl. If duration
is still missing, it rechecks actual audio before conversion, rejects a difference
above two seconds and uses measured duration for small rounding/codec-padding
differences. A known extractor duration keeps the normal long-VOD path without
an extra full decode under the probe watchdog. Inspection audio is not a persistent cache.
YouTube `post_live` replays are accepted only with extractor key `Youtube`,
explicit `is_live: false`, and a known positive duration of at most eight hours.
YouTube downloads emit bounded JSON metadata at `before_dl` to revalidate live
state and duration; an absent marker fails closed. Missing fragments abort the
download. Conversion and WAV inspection validate nonempty, finite, bounded PCM
audio before committing readiness. `post_live` uses the same actual-audio
coverage contract as ordinary VODs: shorter decoded audio is accepted, while
`duration` records its real length and `sourceDuration` preserves the source
metadata when the discrepancy exceeds two seconds. Results/history and native
completion notifications show a coverage note instead of claiming full video
coverage. Cache/checkpoint identity remains tied to the inspected source.
Download and inference paths use inactivity watchdogs; CPU
inference receives a longer allowance than downloads, conversion, and
accelerated inference.

Metadata errors distinguish explicit login, HTTP 403/session blocking, transient
network/service errors and extractor parse failures. These codes, including
unknown-duration errors, are preserved through ErrorPayload into localized UI
messages; HTTP 403 alone is not treated as proof that a signed-in account is
required. No unproven browser-profile or IPv4 retry is enabled globally.

## Storage model

WhisperTube-owned application data is stored under the platform-specific
Tauri application-local-data directory:

    models/
      ggml-base.bin
      ggml-large-v3-turbo-q5_0.bin
      ggml-large-v3-q5_0.bin
      Qwen3-ASR-1.7B-Q8_0.gguf
    jobs/
      <uuid>/
        audio.wav
        transcript.json
        transcript.txt
        transcript.srt
        transcript.vtt
        result.json
    runtime/
      <platform>/
        qwen-transcribe-0.4.1/
          transcribe.dll / libtranscribe.dylib / libtranscribe.so
    whispertube.db

Failed/cancelled jobs retain downloads, completed WAV conversion, and validated
inference checkpoints for retry, independently of the final audio preference.
The transcription action checks persisted cache availability for the inspected
source when idle and after operations finish. It offers Continue for a valid
cached WAV or nonempty saved download data, including after reopening the app.
Metadata alone and committed history do not qualify. The hint distinguishes
download reuse from audio reuse; completed inference sections are reused only
after the pipeline checks their settings and fingerprint. This advisory lookup
does not hash the whole WAV or promise a specific completed percentage.
An unsuccessful attempt without reusable data offers Try again rather than
claiming that it can continue saved work. No retry starts automatically.
On success, source downloads and checkpoints are removed; audio.wav remains
only when Keep audio after completion is enabled.

History offers audio-only deletion, transcript-only deletion, and deletion of
the complete history item. Partial deletion records a tombstone and pending
cleanup in `history_file_deletions` before unlinking files. Only pending cleanup
retries on startup and reports locked files as pending. Schema version 1 queues
legacy completed transcript intents once to remove previously omitted JSON;
the migration and version update commit together. Completed tombstones remain
for logical deletion, while a partial index keeps pending lookup independent
of completed intents. Audio-only deletion preserves
JSON/TXT/SRT/VTT; transcript-only deletion removes those plus recognized result/
export staging files and residual checkpoint text, while retaining WAV and the
SQLite metadata row. Loading a transcript-only
deleted item returns metadata and remaining audio, with transcript actions
disabled. Full history deletion removes its tombstones in the same transaction.
Existing history rows and result JSON remain compatible; missing
`transcriptAvailable` in legacy results defaults to true. Exported external
copies are never selected by these deletion operations. The saved-files dialog
lists WAV/TXT/SRT/VTT sizes and paths and reveals only validated internal files.

Each job receives an .in-progress marker. A failed or cancelled pipeline
preserves its job directory for retry. Startup removes an unreferenced job
after 24 hours only when its directory has a canonical UUID and a regular
.in-progress marker. Redirected application storage is rejected. A committed history row protects its job
directory even if result.json is missing or corrupt; cleanup reports that
problem and preserves recoverable artifacts. New History rows retain the audio
preference in SQLite, so deleting the transcript cannot erase that preference.
Legacy History without either record keeps the audio for recovery.

History creation writes result.json atomically and commits the SQLite row only
after the result file is ready. History deletion commits pending_job_deletions
intent and row deletion in one SQLite transaction, then removes owned job
directories. Startup replays committed deletion intent after interruption.
Rollback preserves both rows and files. Export copies to a temporary sibling,
flushes the new file, and publishes it with rename; a failed copy preserves
the old destination. Unix replacement exports preserve the target's owner,
group, mode and access ACL before writing transcript bytes; an inability to
preserve those permissions aborts the export and removes staging. Publication
syncs parent directories after rename on Unix; Windows uses MoveFileExW with
REPLACE_EXISTING and WRITE_THROUGH. Result/checkpoint writers use the same
publisher and propagate sync failures before acknowledging success or committing
new history. A sync failure after rename can leave the new file in place while
the operation reports failure. This does not guarantee survival of physical
power loss on every filesystem or storage device. Linux NFSv4 ACL destinations are rejected
until their access policy can be preserved. macOS staging uses an explicit
non-inheriting ACL at creation to prevent inherited grants during preparation.

The Settings reset operation is intentionally limited to WhisperTube-owned
application data: models, jobs, runtime, internal cookie-jars, whispertube.db
and its recovery sidecars. Recovery files remain when the main database cannot
be removed; reset reports failure instead of reopening a new database with
old recovery files. The frontend also
clears its saved cookie-path preference from local storage.
If a reset fails after partial cleanup, the frontend drops its active transcript
and cache hints before reconciliation, because backing files may be gone. An
operation conflict rejected before cleanup preserves the active transcript.
It does not delete the WebView profile/cache, interface-language preference,
external cookies.txt files, or exports saved outside WhisperTube storage.
Job storage is capped at 20 GiB and the current usage is exposed in Settings.
Settings also lists unfinished job caches, including their size and source
when metadata is available. Discarding one requires explicit confirmation and
an exclusive storage reservation; the backend rechecks committed history
references before removing the selected UUID directory. This recovers quota
without resetting models or unrelated history. Deleting progress requires a
fresh download/conversion/inference for that job on the next retry.

## Runtime layout and verification

YouTube inspection and fresh downloads use yt-dlp EJS scripts and the bundled
QuickJS-NG executable. The backend passes its absolute path to yt-dlp for
direct links and sites that delegate embedded videos to YouTube. Older source
checkouts with no bundled QuickJS-NG can still use Node.js 22+ or Deno 2.3+
after a version probe. Inference from a reusable WAV runs without a JavaScript
runtime.

Whisper development runtime binaries live under src-tauri/runtime/<platform> so Tauri
can bundle them as resources. In packaged builds, the bundled runtime is
resolved from the application resource directory. An installed user runtime
under application-local-data takes precedence over the bundled engine only
when its runtime manifest matches the expected whisper.cpp version and
the SHA-256 of every runtime file. Modified or legacy user runtimes are ignored until
reinstalled. A transcription owns a verified runtime snapshot across chunks.
Each spawn checks the full file inventory. Windows read-sharing handles deny
runtime writes and deletion during the job. Unix also checks the SHA-256 of
each snapshot file because same-tick writes can preserve the change timestamp.
A Windows runtime without a usable file identity is checked against its
manifest when available. These checks provide runtime integrity within the
application's storage trust boundary.

Qwen has a separate download-on-demand runtime under
runtime/<platform>/qwen-transcribe-0.4.1, with no bundled Whisper-engine fallback.
Its model download also ensures that runtime is installed. The transcribe.cpp
0.4.1 TAR archive and GGUF model have pinned SHA-256 values. Extraction rejects
links, unsafe paths and entries other than regular files/directories and limits
file count/unpacked bytes.
The activated library inventory uses the runtime manifest/snapshot checks;
the worker separately checks the loaded library's ABI version and struct layouts.
A full UI refresh shares its system-status Qwen result with the model listing.

The Windows developer-only CUDA helper stores its optional engine under
runtime-dev/windows/cuda. This directory is intentionally outside the bundled
runtime staging tree, so installing CUDA for local development cannot silently
inflate a release installer or disable the application's download-on-demand
behavior. Packaged applications install CUDA into application-local-data via
the UI instead.

Windows bootstrap:

- yt-dlp 2026.11.23;
- QuickJS-NG v0.18.0 from the pinned upstream x64 executable;
- FFmpeg 9.0.2 from the pinned Gyan.dev essentials archive;
- whisper.cpp v1.9.5 CPU binaries from the upstream b5454 release;
- optional CUDA runtime installed on demand.

Linux also uses a pinned upstream QuickJS-NG executable. The macOS setup builds
QuickJS-NG from pinned source with a deployment target for each architecture
and records the source revision, executable digest, and target in a receipt.

The bootstrap pins must match `src-tauri/runtime-pins.json` (enforced by the
runtime-integrity tests). The Tauri pre-build/pre-bundle hooks and non-debug
Cargo build script verify the media binaries against this catalog without
executing them. A stale local runtime fails packaging with a setup instruction;
an engine manifest version cannot replace verification of the separate media
downloader. This update removes the affected retired emSign G3 trust anchor
from the official executable; it does not claim that every emSign root is unsafe.

macOS bootstrap builds pinned FFmpeg and both CPU and Apple Metal whisper.cpp
engines. Linux bootstrap builds pinned static FFmpeg and a CPU whisper.cpp
engine. The Unix setup scripts and accelerator build workflow pin whisper.cpp
v1.9.5 to commit d1be6fde11ac6e0407606b4e42fe72d34add8037. The application
catalog uses the Metal and Vulkan packs published as accelerators-v0.1.4.
macOS prefers the bundled Metal engine when it is present. Whisper CLI
processes use their engine directory as the working directory and ignore
an inherited GGML_BACKEND_PATH. The application expects ordinary directories
for managed model, runtime, job, and cookie storage, and ordinary files for
the History database and its SQLite recovery files.
User-runtime manifests include the accelerator pack generation, so a legacy
runtime cannot bypass a corrected catalog merely by matching the engine version.
Vulkan pack builds add a model-free device inventory command. New builds report
whether the backend registered, even when the inventory is empty. For a
published v1 pack that reports zero devices, the app requires evidence from
ggml that enumeration finished. An engine that reports the option as unknown
must report a complete inventory in that process or in its CLI help output.
Vulkan status and backend selection use the verified engine's own inventory
even when the system's general GPU probe reports no adapter.
Each inventory process has a ten-second deadline. A completed inventory can
report zero devices. An unsuccessful probe reports an error to job and
installation preflight, while Settings retains the installed engine state.
Settings lists available packages by platform before GPU compatibility is
known. A Vulkan package must enumerate at least one usable device in staging
before activation, including on a profile without a downloaded model.

Downloaded model files are SHA-256 verified before use. Windows can reuse this
result for the same expected hash and unchanged file identity, size and timestamps.
A data reset clears the cache. Unix verifies the model hash on every use.
Local audio uses a SHA-256 content hash on Unix and when Windows cannot provide
a usable file identity. On Unix, normalization uses a hashed copy-on-write
snapshot when the filesystem supports cloning. Otherwise, a fresh decode checks
the source hash before and after conversion. To resume a Unix job keyed by file
metadata, inspect the source again. On the first attempt, the pipeline normalizes
it and compares its PCM samples with the saved WAV. A match reuses the saved WAV and eligible
checkpoints from v0.2.1 through v0.2.5. The migrated cache uses the current
source identity, so subsequent retries can skip normalization.
Accelerator inference probes use the same verifier: an invalid model is skipped
in favor of the next valid candidate. If models exist but none verify, installation
reports a model error rather than misdiagnosing all GPU devices as incompatible.

Archives are downloaded to unique temporary staging paths, checked for size
and checksum limits, extracted with path-traversal protection, self-tested,
and activated only after validation succeeds. Hashing, extraction, traversal,
copying, and manifest generation check cancellation between bounded I/O blocks.
The final check before rename is the activation commit boundary: cancellation
after commit does not undo an installed runtime. Stale installer staging and
temporary download directories older than 24 hours are cleaned at startup.

## Hardware and backend selection

For Whisper, the application distinguishes execution backends from models:

- CPU is the baseline fallback;
- CUDA is supported on Windows x64 with a detected NVIDIA GPU and an installed
  CUDA engine;
- Metal is supported on macOS with the matching Metal runtime;
- Vulkan is supported on Windows/Linux x64 with a matching Vulkan runtime.

NVIDIA device discovery uses one nvidia-smi query for device data and driver
version and preserves the selected device index. Executable discovery is
cached until a query fails; hardware values are queried afresh. Generic Windows
adapter discovery uses EnumDisplayDevicesW without a PowerShell subprocess.
Vulkan devices are enumerated by the selected whisper.cpp engine, with
known software adapters such as llvmpipe, lavapipe, SwiftShader, and WARP
filtered out. The compute selector exposes explicit targets such as
cuda:<index> and vulkan:<index> when available.

CUDA model guardrails use free NVIDIA VRAM as a conservative preflight:
approximately 2 GiB for Fast, 4 GiB for Balanced, and 7 GiB for Accurate.
An explicit CUDA target uses only that adapter's telemetry. Unknown memory or
a disappeared adapter cannot borrow the default GPU's available-memory value.
These thresholds are not a universal guarantee because other GPU processes
can consume memory.
CUDA installation additionally requires a detected Windows x64 NVIDIA GPU and
an NVIDIA driver compatible with the packaged CUDA 12.x runtime; the current
minimum driver gate is 528.33.

Node availability probes cache successful results for the resolved executable,
size, timestamp and permissions. Failed probes remain retryable. Runtime discovery
uses PATH and also checks the application executable's directory on Windows.
yt-dlp receives the probed absolute executable path in the platform's native
encoding, including paths that are not valid Unicode.

GPU telemetry follows the resolved target where the platform exposes a reliable
mapping. CUDA uses the selected NVIDIA device index. Linux reports Vulkan GPU
busy time only when exactly one measurable DRM adapter exists; multi-adapter
and macOS mappings report unavailable instead of showing another GPU's usage.
Vulkan has no portable dedicated-VRAM budget in the engine listing. Integrated
Vulkan devices therefore receive a conservative shared-system-memory guard,
while discrete devices rely on capability probing plus the runtime memory
monitor. The execution monitor also checks available system memory and
child-process RSS during download, conversion, probing, and inference.
The Vulkan installer also blocks before downloading when available host RAM is
below 2.5 GiB, the minimum preflight budget for the Fast model plus headroom.
Vulkan driver/device capability remains unknown before installation because
the application uses the downloaded whisper.cpp engine to enumerate devices;
the UI warns about this and the backend runs a real capability probe before
manual Vulkan inference.

Whisper Auto and explicit GPU selection run a bounded capability probe with the
installed engine, model, and a generated one-second silent WAV. Successful CUDA
probes can be reused across jobs when the verified runtime inventory, model,
GPU UUID and driver version match. The cache is bounded. Vulkan and Metal run
their first probe for each job because their driver identity is not tracked.
Auto skips devices that fail GPU initialization, lose VRAM or fail backend
attestation during inference. It retries that chunk with the next candidate
without losing previously completed chunks. Cancellation and unrelated
storage or input failures end the attempt.
If CUDA is not installed, Auto can use CPU directly; CUDA remains an optional
performance accelerator. An explicitly selected GPU target fails closed with
a diagnostic error.

For cross-vendor stability, Vulkan child processes disable the optional
cooperative-matrix shader path and flash attention. This avoids known driver
paths that can be exposed by some AMD devices but fail during inference.

Qwen's backend contract is separate. WhisperTube advertises Auto/CPU/CUDA on
Windows x64, Auto/CPU/Metal on Apple Silicon, and Auto/CPU on Intel macOS
and Linux. Vulkan is not exposed by the worker integration even
when an upstream archive name mentions it. CUDA selection additionally requires
compatible NVIDIA driver/VRAM telemetry, a verified existing Whisper CUDA
runtime for its shared libraries, and compute capability of at least 7.5.
The application's CUDA installer is Windows x64 only. The upstream Linux x64
archive includes CUDA support, but Linux CUDA requires separately provisioned
and verified loader dependencies. Qwen Metal uses
its own native runtime and does not require the Whisper Metal accelerator pack.
Qwen Auto tries the visible CUDA candidates in free-VRAM order, checking VRAM
and compute capability for each before choosing CPU if none qualify; on Apple
Silicon it selects Metal. A selected CUDA dependency runtime is captured once
per job and its snapshot is validated before subsequent CUDA sections, retaining
the dependency file handles until the transcription reservation ends.
It does not use Whisper's one-second probe cache or promise a CPU retry after
every native worker failure. The worker verifies the actually resolved backend
before accepting inference output.

## Browser and cookie handling

Media URLs are checked against the supported platform allowlist before
yt-dlp starts. Inspection and download resolve short links from Reddit (including
`/r/<subreddit>/s/<token>`), Instagram (m.instagram.com, `/share/p/<token>`,
and `/share/reel/<token>`), Pinterest, Facebook (fb.watch, `/share/p/<token>`,
`/share/r/<token>`, and `/share/v/<token>`), and Bilibili (b23.tv) through a
bounded chain of HTTPS redirects within the same platform.
Inspection and download disable external extractor plugins and the generic
extractor. Platform extractors still use their CDN endpoints and redirects
according to yt-dlp's networking rules.

The user can provide a Netscape-format cookies.txt file. WhisperTube validates
the opened handle's regular-file type and size and copies the file into
cookie-jars/<uuid>/cookies.txt in bounded, cancellable blocks. On Unix the
source is opened with O_NONBLOCK before handle validation, so a FIFO without
a writer is rejected instead of hanging during open.
The short-link resolver reads the internal copy and sends unexpired cookies
whose domain and path match each validated HTTPS request. The same copy is
passed to local yt-dlp, which may update it.
Normal completion removes the copy; startup removes stale copies left by a
crash. Reset and Windows uninstall with data removal also remove internal jars
without touching the original export or the WebView profile. Browser
encryption, OS permissions, extractor changes, and platform anti-bot behavior
can still prevent protected downloads.

## Release workflows

Native source builds share scripts/whisper-distribution.cmake. It disables
runner-native ISA selection and optional x86 features beyond the x86-64 SSE2
baseline, and sets an ARMv8-A baseline for AArch64. This favors compatibility
over peak CPU throughput; GPU backends remain enabled by their build recipe.
OpenMP, external BLAS and optional llamafile CPU kernels are disabled to avoid
incidental host-specific dependencies. Metal shaders are embedded.
The Windows Vulkan pack selects its shader compiler, headers, and import
library explicitly from the pinned SDK. A missing input stops configuration.
New builds use @loader_path/@rpath on macOS and $ORIGIN on Linux. Setup/pack
recipes remove build trees before staged executable self-checks. The accelerator
workflow also checks the staged binary load paths and rejects external OpenMP
runtime dependencies. Configuration-policy tests do not replace native
artifact/inference QA.

Before packaging Vulkan artifacts, the workflow runs the staged CLI with the
hash-verified base model. Linux uses Lavapipe and requires the `Vulkan0` log for
ordinal 0. Windows checks the selected ordinal when the runner reports a Vulkan
device. Both platforms verify the requested ordinal in the log. An out-of-range
ordinal must produce `no GPU found`, no GPU backend selection, and a valid CPU
fallback result.

On a Windows or Linux machine with a physical Vulkan GPU, set
WHISPERTUBE_QA_VULKAN_ENGINE to the absolute path of a hash-verified unpacked
engine and WHISPERTUBE_QA_VULKAN_DEVICE to an unambiguous device name reported
by the driver. Run the ignored Rust test
`system::tests::native_vulkan_pack_reports_physical_gpu_through_app_probe`
to verify that the application recognizes that physical device exactly once.

Two checks remain pending until suitable hardware is available.

- On a physical Mac, verify the updater's administrator authorization dialog
  during installation and run Whisper inference through Metal. Bundle recovery
  tests passed on the Apple Silicon and Intel CI runners.
- On bare-metal Linux, run Whisper inference through Vulkan on a physical GPU.
  Installation and inference passed on Radeon 780M through WSL2.

The application catalog pins the verified accelerators-v0.1.4 assets. The old
v0.1.2 Unix packs contain build-host load paths and must not be reinstated.
For a future pack generation, publish a new accelerator tag and inspect all four
packs. The catalog stores the release tag and whisper.cpp version together in
PACK_GENERATION. Never replace old assets or use an application v* tag for this
step.

See [Dependency audit status](../SECURITY.md#dependency-audit-status) for open inherited
Rust advisories and the evidence required to close them.

The repository has two separate release paths:

1. build-application-bundles.yml builds Windows NSIS, macOS DMG, Linux Debian,
   and Linux AppImage installers for v* application tags. It also generates
   updater artifacts, SHA-256 sidecars, and latest.json for a tagged release.
2. build-accelerator-packs.yml builds macOS Metal and Windows/Linux Vulkan
   packs from pinned whisper.cpp source and publishes ZIP files with SHA-256
   sidecars for accelerators-v* tags.

Windows uses `icons/icon.ico` for the application, NSIS installer and
uninstaller. The post-install hook notifies the Shell after files and shortcuts
are updated so upgrades at the same path can refresh cached icons. The Windows
build script reads the actual PE icon resources in the application and installer
and rejects missing, stale or default icons; native NSIS fixtures also verify
the uninstaller. This does not change the application identity or stored data.

Frontend checks, Rust checks and locked-dependency audits are run locally;
there are no separate CI audit or quality-gate workflows. Real CPU inference must pass before application
artifacts are collected. Accelerator jobs run the CMake and load-path regression
checks and verify their native runtime stage independently. Run relevant checks
and secret scans locally before pushing as well. Accelerator assets must be
public before a shipped application can download them without a GitHub credential.

The accelerator hash helper reads the four public release assets without
changing source by default. After artifact review, pass `-ReleaseTag <tag>
-Promote` to preview a new pack generation. The helper reads the whisper.cpp
version from the workflow at that tag and checks each ZIP's GitHub digest
against its sidecar. With `-Apply`, it updates the generation and all four
hashes in one catalog replacement. A regular `-Apply` still refreshes hashes
for the current generation. Rebuild the application after changing the pins
and keep published accelerator assets immutable for the lifetime of that build.

## Known production work

1. Sign runtime and model manifests and release assets where appropriate.
2. Add dedicated ROCm and OpenVINO packs with compatible build runners.
3. Persist the job queue and crash recovery state.
4. Add playlist and batch processing.
5. Add local-file drag and drop.
6. Add VAD model management and VAD-specific controls.
7. Add optional speaker diarization.
8. Add timestamp seeking with an embedded audio player.
9. Configure Windows/macOS signing and macOS notarization.
10. Replace development runtime bundling with per-platform release manifests
    so installers do not contain unnecessary engines.
