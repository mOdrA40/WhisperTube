use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock, Mutex,
    },
    time::Instant,
};
use tauri::{AppHandle, Emitter, Manager};
use uuid::Uuid;

use crate::{
    checkpoint,
    cookies::CookieJar,
    history, models,
    paths::{is_regular_file, jobs_dir, model_path, tool_path},
    process, resources,
    sources::{
        local::verified_local_input, source_js_runtime_args, validate_media_duration,
        validate_media_url, SOURCE_RUNTIME_ERROR_PREFIX,
    },
    system::{
        configure_cuda_command, cuda_driver_is_compatible, detect_nvidia, detect_nvidia_device,
        UsageMonitor,
    },
    types::{
        ComputeDeviceInfo, ProgressPayload, Segment, TranscriptRequest, TranscriptResult,
        MAX_TRANSCRIPT_SEGMENTS, MAX_TRANSCRIPT_TEXT_BYTES,
    },
};

#[derive(Clone, Copy)]
struct JobContext<'a> {
    app: &'a AppHandle,
    operation_id: Option<&'a str>,
    usage: &'a UsageMonitor,
    active_pid: &'a Arc<Mutex<Option<u32>>>,
    cancelled: &'a Arc<AtomicBool>,
    capability_probe: &'a Arc<Mutex<HashSet<String>>>,
    storage: &'a history::JobStorageBudget<'a>,
    progress_start: f64,
    progress_end: f64,
}

struct ProgressUpdate<'a> {
    stage: &'a str,
    message_code: &'static str,
    percent: f64,
    message: String,
    backend: Option<&'a str>,
    downloaded_bytes: Option<u64>,
    total_bytes: Option<u64>,
    network_bytes_per_second: Option<u64>,
}

struct WhisperConfig<'a> {
    language: &'a str,
    backend: &'a str,
    compute_device_id: Option<&'a str>,
    model_id: &'a str,
}

impl JobContext<'_> {
    fn emit_media_progress(&self, update: ProgressUpdate<'_>, last: &mut Option<Instant>) {
        let now = Instant::now();
        if last.is_some_and(|previous| {
            now.duration_since(previous) < std::time::Duration::from_millis(100)
        }) {
            return;
        }
        *last = Some(now);
        self.emit(update);
    }

    fn emit(&self, update: ProgressUpdate<'_>) {
        let usage_snapshot = self.usage.snapshot();
        let _ = self.app.emit(
            "job-progress",
            ProgressPayload {
                operation_id: self.operation_id.map(str::to_owned),
                stage: update.stage.to_string(),
                message_code: update.message_code.into(),
                percent: if update.stage == "transcribing" {
                    (self.progress_start
                        + (self.progress_end - self.progress_start)
                            * update.percent.clamp(0.0, 100.0)
                            / 100.0)
                        * (FINALIZING_PERCENT / 100.0)
                } else {
                    update.percent.clamp(0.0, 100.0)
                },
                message: update.message,
                backend: update.backend.map(str::to_string),
                downloaded_bytes: update.downloaded_bytes,
                total_bytes: update.total_bytes,
                network_bytes_per_second: update.network_bytes_per_second,
                cpu_usage_percent: usage_snapshot.cpu_usage_percent,
                gpu_usage_percent: usage_snapshot.gpu_usage_percent,
            },
        );
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

fn process_failed(cancelled: &Arc<AtomicBool>, stderr: String, stage: &str) -> String {
    if cancelled.load(Ordering::SeqCst) {
        "Job dibatalkan.".into()
    } else if stderr.trim().is_empty() {
        format!("Process {stage} gagal tanpa detail error.")
    } else {
        format!("{stage}: {}", stderr.trim())
    }
}

fn read_bounded_file(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("Gagal membuka {label}: {e}"))?;
    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024) as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Gagal membaca {label}: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label} melebihi batas ukuran aman."));
    }
    Ok(bytes)
}

struct JobDirectoryGuard {
    path: PathBuf,
    marker: PathBuf,
    committed: bool,
    preserve_on_failure: bool,
}

impl JobDirectoryGuard {
    fn create(path: PathBuf) -> Result<Self, String> {
        crate::durable::create_private_dir_all(&path)
            .map_err(|e| format!("Gagal membuat job directory: {e}"))?;
        let marker = path.join(".in-progress");
        if let Err(error) = File::create(&marker) {
            let _ = fs::remove_dir_all(&path);
            return Err(format!("Gagal membuat marker job: {error}"));
        }
        Ok(Self {
            path,
            marker,
            committed: false,
            preserve_on_failure: false,
        })
    }

    fn resume(path: PathBuf) -> Result<Self, String> {
        if !path.is_dir() {
            return Err("Folder cache audio tidak valid.".into());
        }
        crate::durable::create_private_dir_all(&path)
            .map_err(|e| format!("Gagal mengamankan folder cache audio: {e}"))?;
        let marker = path.join(".in-progress");
        if !fs::symlink_metadata(&marker).is_ok_and(|metadata| metadata.is_file()) {
            return Err("Cache audio tidak memiliki marker job yang valid.".into());
        }
        // The resume selection excludes directories referenced by History or
        // pending deletion. Their published exports are never reclaimed here.
        // These files can be rebuilt from checkpoints after a failed commit.
        for name in [
            "transcript.txt",
            "transcript.srt",
            "transcript.vtt",
            "result.json",
        ] {
            remove_file_if_present(&path.join(name), "keluaran finalisasi yang belum tercatat")?;
        }
        history::cleanup_export_staging(&path)?;
        Ok(Self {
            path,
            marker,
            committed: false,
            preserve_on_failure: true,
        })
    }

    fn preserve_on_failure(&mut self) {
        self.preserve_on_failure = true;
    }

    fn commit(mut self) {
        self.committed = true;
        if let Err(error) = fs::remove_file(&self.marker) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("WhisperTube job marker cleanup warning: {error}");
            }
        }
    }
}

impl Drop for JobDirectoryGuard {
    fn drop(&mut self) {
        if !self.committed && !self.preserve_on_failure {
            if let Err(error) = fs::remove_dir_all(&self.path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "WhisperTube failed job cleanup warning ({}): {error}",
                        self.path.display()
                    );
                }
            }
        }
        history::invalidate_job_storage_cache();
    }
}

fn remove_file_if_present(path: &Path, label: &str) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Gagal menghapus {label}: {error}")),
    }
}

#[derive(Deserialize, Serialize)]
struct AudioCacheMetadata {
    #[serde(default)]
    audio_recovered: bool,
    version: u8,
    url: String,
    #[serde(default)]
    title: String,
    duration: f64,
    // A finished YouTube replay may still have provisional video metadata.
    // Keep it for lookup and warnings, while checkpoints use measured audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay_source_duration: Option<f64>,
    #[serde(default = "audio_ready_default")]
    audio_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified_legacy_source: Option<String>,
}

fn audio_ready_default() -> bool {
    true
}

fn write_audio_cache_metadata(
    job_dir: &Path,
    request: &TranscriptRequest,
    audio_ready: bool,
) -> Result<(), String> {
    write_audio_cache_metadata_with_recovery(job_dir, request, audio_ready, false, None)
}

fn write_audio_cache_metadata_with_recovery(
    job_dir: &Path,
    request: &TranscriptRequest,
    audio_ready: bool,
    audio_recovered: bool,
    replay_source_duration: Option<f64>,
) -> Result<(), String> {
    let metadata = AudioCacheMetadata {
        audio_recovered,
        replay_source_duration,
        version: AUDIO_CACHE_METADATA_VERSION,
        url: request.url.clone(),
        title: request.title.clone(),
        duration: request.duration,
        audio_ready,
        verified_legacy_source: None,
    };
    save_audio_cache_metadata(job_dir, &metadata)
}

fn save_audio_cache_metadata(job_dir: &Path, metadata: &AudioCacheMetadata) -> Result<(), String> {
    let bytes = serde_json::to_vec(metadata)
        .map_err(|error| format!("Gagal serialize metadata cache audio: {error}"))?;
    checkpoint::atomic_write_with(&job_dir.join(AUDIO_CACHE_METADATA_FILE), |file| {
        file.write_all(&bytes)
    })
    .map_err(|error| format!("Gagal menyimpan metadata cache audio: {error}"))
}

fn read_audio_cache_metadata(path: &Path) -> Option<AudioCacheMetadata> {
    if !is_regular_file(path) {
        return None;
    }
    let bytes =
        read_bounded_file(path, MAX_AUDIO_CACHE_METADATA_BYTES, "metadata cache audio").ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(crate) fn cached_job_source(job_dir: &Path) -> Option<(String, String)> {
    let metadata = read_audio_cache_metadata(&job_dir.join(AUDIO_CACHE_METADATA_FILE))?;
    Some((metadata.title.chars().take(256).collect(), metadata.url))
}

#[cfg(test)]
fn find_reusable_audio_job(
    jobs_dir: &Path,
    request: &mut TranscriptRequest,
    committed_jobs: &HashSet<PathBuf>,
) -> Result<Option<(PathBuf, bool)>, String> {
    Ok(find_reusable_audio_job_cancelable(
        jobs_dir,
        request,
        committed_jobs,
        &AtomicBool::new(false),
    )?
    .map(|(path, cache)| (path, cache.audio_ready)))
}

fn find_reusable_audio_job_cancelable(
    jobs_dir: &Path,
    request: &mut TranscriptRequest,
    committed_jobs: &HashSet<PathBuf>,
    cancelled: &AtomicBool,
) -> Result<Option<(PathBuf, AudioCacheMetadata)>, String> {
    let job = find_reusable_audio_job_for_source(
        jobs_dir,
        &request.url,
        Some(request.duration),
        committed_jobs,
        cancelled,
        || false,
        None,
    )?;
    if let Some((_, cache)) = job.as_ref().filter(|(_, cache)| cache.audio_ready) {
        // Checkpoints belong to the measured audio duration, which may
        // differ slightly from the metadata sent again by the frontend.
        request.duration = cache.duration;
    }
    Ok(job)
}

fn legacy_local_url(old: &str, current: &str) -> bool {
    static LEGACY_QUERY: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(
            r"\Asize=[0-9]+&modified=[0-9]+&identity=[0-9a-f]+-[0-9a-f]+-0--?[0-9]+-[0-9]{1,9}\z",
        )
        .expect("valid legacy Unix source query")
    });
    let (Some((path, query)), Some((current_path, _))) =
        (old.split_once('?'), current.split_once('?'))
    else {
        return false;
    };
    path == current_path && path.starts_with("file://") && LEGACY_QUERY.is_match(query)
}

fn find_reusable_audio_job_for_source(
    jobs_dir: &Path,
    url: &str,
    duration: Option<f64>,
    committed_jobs: &HashSet<PathBuf>,
    cancelled: &AtomicBool,
    hint_expired: impl Fn() -> bool,
    fresh_pcm: Option<&checkpoint::PcmAudio>,
) -> Result<Option<(PathBuf, AudioCacheMetadata)>, String> {
    crate::io_cancel::check(cancelled)?;
    let canonical_root = history::canonical_jobs_root(jobs_dir)?;
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&canonical_root)
        .map_err(|error| format!("Gagal membaca folder cache audio: {error}"))?
    {
        if hint_expired() {
            return Ok(None);
        }
        crate::io_cancel::check(cancelled)?;
        let entry = entry.map_err(|error| format!("Gagal membaca cache audio: {error}"))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("Gagal membaca tipe cache audio: {error}"))?;
        if !metadata.is_dir() || crate::durable::is_link(&metadata) {
            continue;
        }
        let canonical_job_dir = match fs::canonicalize(&path) {
            Ok(path) if path.parent() == Some(canonical_root.as_path()) => path,
            _ => continue,
        };
        if !fs::symlink_metadata(canonical_job_dir.join(".in-progress"))
            .is_ok_and(|metadata| metadata.is_file())
        {
            continue;
        }
        let Some(cache) =
            read_audio_cache_metadata(&canonical_job_dir.join(AUDIO_CACHE_METADATA_FILE))
        else {
            continue;
        };
        // The legacy URL identifies a candidate only. Its WAV is eligible only
        // after comparing it against the current source's normalized PCM.
        let source_matches = if fresh_pcm.is_some() {
            cache.audio_ready && legacy_local_url(&cache.url, url)
        } else {
            cache.url == url
                || validate_media_url(&cache.url).is_ok_and(|canonical| canonical == url)
        };
        if !matches!(cache.version, 1 | AUDIO_CACHE_METADATA_VERSION)
            || !source_matches
            || !cache.duration.is_finite()
            || cache.duration <= 0.0
            || cache.duration > MAX_MEDIA_DURATION_SECONDS
            || cache.replay_source_duration.is_some_and(|reported| {
                !cache.audio_ready
                    || !crate::sources::is_youtube_url(url)
                    || validate_media_duration(reported, false).is_err()
            })
            || duration.is_some_and(|duration| {
                (cache.replay_source_duration.unwrap_or(cache.duration) - duration).abs()
                    > MEDIA_DURATION_TOLERANCE_SECONDS
            })
            || (duration.is_none() && !cache.audio_ready)
        {
            continue;
        }
        // SQLite decides whether the job committed. A result file alone may
        // have been written immediately before a transaction rolled back.
        if committed_jobs.contains(&canonical_job_dir) {
            continue;
        }
        if cache.audio_ready {
            let audio = canonical_job_dir.join("audio.wav");
            let inspected = checkpoint::PcmAudio::inspect(&audio, cache.duration, || {
                cancelled.load(Ordering::SeqCst)
            });
            crate::io_cancel::check(cancelled)?;
            let Ok(inspected) = inspected else {
                continue;
            };
            if let Some(fresh_pcm) = fresh_pcm {
                match fresh_pcm.matches_samples(&inspected, || cancelled.load(Ordering::SeqCst)) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        crate::io_cancel::check(cancelled)?;
                        eprintln!("WhisperTube legacy PCM verification skipped: {error}");
                        continue;
                    }
                }
            }
        } else if !has_saved_download(&canonical_job_dir)? {
            continue;
        }
        let modified = fs::metadata(&canonical_job_dir)
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((modified, canonical_job_dir, cache));
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse((candidate.2.audio_ready, candidate.0)));
    Ok(candidates
        .into_iter()
        .next()
        .map(|(_, path, cache)| (path, cache)))
}

fn migrate_legacy_audio_cache(
    jobs_dir: &Path,
    fresh_pcm: &checkpoint::PcmAudio,
    request: &mut TranscriptRequest,
    committed_jobs: &HashSet<PathBuf>,
    cancelled: &AtomicBool,
    audio_recovered: bool,
    check_growth: impl Fn(u64) -> Result<(), String>,
) -> Result<Option<(JobDirectoryGuard, AudioCacheMetadata)>, String> {
    let Some((path, mut cache)) = find_reusable_audio_job_for_source(
        jobs_dir,
        &request.url,
        Some(request.duration),
        committed_jobs,
        cancelled,
        || false,
        Some(fresh_pcm),
    )?
    else {
        return Ok(None);
    };
    let job = JobDirectoryGuard::resume(path)?;
    cache.version = AUDIO_CACHE_METADATA_VERSION;
    cache.verified_legacy_source = Some(std::mem::replace(&mut cache.url, request.url.clone()));
    cache.audio_recovered = audio_recovered;
    cache.title.clone_from(&request.title);
    check_growth(MAX_AUDIO_CACHE_METADATA_BYTES)?;
    crate::io_cancel::check(cancelled)?;
    save_audio_cache_metadata(&job.path, &cache)?;
    request.duration = cache.duration;
    Ok(Some((job, cache)))
}

#[cfg(test)]
fn resume_stage_in(
    root: &Path,
    url: &str,
    duration: f64,
    committed: &HashSet<PathBuf>,
) -> Result<Option<crate::types::TranscriptionResumeStage>, String> {
    resume_stage_before(root, url, duration, committed, || false)
}

fn resume_stage_before(
    root: &Path,
    url: &str,
    duration: f64,
    committed: &HashSet<PathBuf>,
    hint_expired: impl Fn() -> bool,
) -> Result<Option<crate::types::TranscriptionResumeStage>, String> {
    use crate::types::TranscriptionResumeStage;
    let Some((job, cache)) = find_reusable_audio_job_for_source(
        root,
        url,
        Some(duration),
        committed,
        &AtomicBool::new(false),
        hint_expired,
        None,
    )?
    else {
        return Ok(None);
    };
    if cache.audio_ready {
        return Ok(Some(TranscriptionResumeStage::Audio));
    }
    Ok(has_saved_download(&job)?.then_some(TranscriptionResumeStage::Download))
}

enum SavedDownload {
    Missing,
    Partial,
    Final(PathBuf),
    Ambiguous,
}

fn has_saved_download(job: &Path) -> Result<bool, String> {
    Ok(match saved_download(job)? {
        SavedDownload::Missing | SavedDownload::Ambiguous => false,
        SavedDownload::Partial => true,
        SavedDownload::Final(_) => DownloadReceipt::read(job).is_ok(),
    })
}

fn saved_download(job: &Path) -> Result<SavedDownload, String> {
    let mut state = SavedDownload::Missing;
    for entry in fs::read_dir(job).map_err(|e| format!("Gagal membaca progres unduhan: {e}"))? {
        let entry = entry.map_err(|e| format!("Gagal membaca progres unduhan: {e}"))?;
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("Gagal memeriksa progres unduhan: {e}"))?;
        if entry.file_name().to_string_lossy().starts_with("source.")
            && metadata.is_file()
            && !metadata.file_type().is_symlink()
            && metadata.len() > 0
        {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".part") || name.ends_with(".ytdl") || name.contains(".part-Frag") {
                if !matches!(state, SavedDownload::Final(_)) {
                    state = SavedDownload::Partial;
                }
            } else {
                // yt-dlp may rename a file before the parent sees its exit.
                // A final file takes precedence over any remaining fragments.
                if matches!(state, SavedDownload::Final(_)) {
                    return Ok(SavedDownload::Ambiguous);
                }
                state = SavedDownload::Final(entry.path());
            }
        }
    }
    Ok(state)
}

pub(crate) fn cached_local_duration(
    app: &AppHandle,
    source: &str,
    cancelled: &AtomicBool,
) -> Result<Option<(f64, bool)>, String> {
    let deadline = Instant::now() + std::time::Duration::from_millis(350);
    let root = crate::paths::jobs_dir(app)?;
    let committed = history::resume_exclusions(app, &root, deadline)?;
    let Some(committed) = committed else {
        return Ok(None);
    };
    let saved = find_reusable_audio_job_for_source(
        &root,
        source,
        None,
        &committed,
        cancelled,
        || Instant::now() >= deadline,
        None,
    )?;
    Ok(saved.map(|(_, cache)| (cache.duration, cache.audio_recovered)))
}

// Advisory UI lookup: use the pipeline's own candidate selection, without
// hashing full audio or promising any completed inference checkpoints. The
// pipeline revalidates audio and checkpoint settings when the user continues.
pub fn resume_stage(
    app: &AppHandle,
    url: &str,
    duration: f64,
) -> Result<Option<crate::types::TranscriptionResumeStage>, String> {
    let deadline = Instant::now() + std::time::Duration::from_millis(350);
    // This is a hint for an already inspected source. The execution path
    // checks the local file identity again before claiming a checkpoint.
    let url = if url::Url::parse(url).is_ok_and(|parsed| parsed.scheme() == "file") {
        url.to_owned()
    } else {
        validate_media_url(url)?
    };
    validate_media_duration(duration, false)?;
    let root = jobs_dir(app)?;
    let Some(excluded) = history::resume_exclusions(app, &root, deadline)? else {
        return Ok(None);
    };
    resume_stage_before(&root, &url, duration, &excluded, || {
        Instant::now() >= deadline
    })
}

const MAX_CAPTURED_STDERR_BYTES: usize = 64 * 1024;
const FINALIZING_PERCENT: f64 = 92.0;
pub(crate) const MAX_MEDIA_DURATION_SECONDS: f64 = 8.0 * 60.0 * 60.0;
pub(crate) const MEDIA_DURATION_TOLERANCE_SECONDS: f64 = 2.0;
const MAX_MEDIA_DOWNLOAD_BYTES_VALUE: u64 = 4 * 1024 * 1024 * 1024;
const AUDIO_CACHE_METADATA_FILE: &str = ".audio-cache.json";
const AUDIO_CACHE_METADATA_VERSION: u8 = 2;
const MAX_AUDIO_CACHE_METADATA_BYTES: u64 = 64 * 1024;
const DISK_SAFETY_BUFFER_BYTES: u64 = 512 * 1024 * 1024;
const DISK_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const PROCESS_INACTIVITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const CPU_INACTIVITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const MINIMUM_AUDIO_DURATION_SECONDS: f64 = 1.0;
const MAX_REQUEST_TITLE_BYTES: usize = 4 * 1024;
const MAX_REQUEST_CHANNEL_BYTES: usize = 2 * 1024;
const MAX_REQUEST_LANGUAGE_BYTES: usize = 16;
const MAX_REQUEST_DEVICE_ID_BYTES: usize = 64;
const MAX_TIMESTAMP_BYTES: usize = 64;

fn validate_transcript_request(request: &TranscriptRequest) -> Result<(), String> {
    if request.title.len() > MAX_REQUEST_TITLE_BYTES {
        return Err("Judul video terlalu panjang.".into());
    }
    if request.channel.len() > MAX_REQUEST_CHANNEL_BYTES {
        return Err("Nama channel terlalu panjang.".into());
    }
    if request.language.len() > MAX_REQUEST_LANGUAGE_BYTES
        || !matches!(
            request.language.as_str(),
            "auto" | "id" | "en" | "zh" | "ja" | "ko"
        )
    {
        return Err("Bahasa transkripsi tidak didukung.".into());
    }
    if !matches!(
        request.backend.as_str(),
        "auto" | "cpu" | "cuda" | "metal" | "vulkan"
    ) {
        return Err("Compute backend tidak dikenal.".into());
    }
    if request
        .compute_device_id
        .as_deref()
        .is_some_and(|value| value.len() > MAX_REQUEST_DEVICE_ID_BYTES)
    {
        return Err("Target compute terlalu panjang.".into());
    }
    if request
        .cookies_path
        .as_deref()
        .is_some_and(|value| value.len() > 32 * 1024)
    {
        return Err("Path cookies.txt terlalu panjang.".into());
    }
    if crate::qwen::is_qwen(&request.model_id)
        && !crate::qwen::supported_backends().contains(&request.backend.as_str())
    {
        return Err("Backend Qwen tidak tersedia pada platform ini. Pilih backend yang didukung runtime Qwen.".into());
    }
    Ok(())
}

fn pcm_wav_bytes(duration: f64) -> u64 {
    (duration.max(0.0) + MEDIA_DURATION_TOLERANCE_SECONDS)
        .min(MAX_MEDIA_DURATION_SECONDS)
        .ceil() as u64
        * 16_000
        * 2
        + 44
}

fn validate_audio_wav(path: &Path, duration: f64) -> Result<u64, String> {
    if !is_regular_file(path) {
        return Err("Audio hasil konversi tidak ditemukan.".into());
    }
    let size = fs::metadata(path)
        .map_err(|error| format!("Gagal membaca ukuran WAV hasil konversi: {error}"))?
        .len();
    if size <= 44 {
        return Err("Audio hasil konversi kosong atau tidak lengkap.".into());
    }
    if size > pcm_wav_bytes(duration).saturating_add(4096) {
        return Err("WAV hasil konversi melebihi batas durasi media yang diizinkan.".into());
    }
    Ok(size)
}

fn reconciled_audio_duration(audio: &checkpoint::PcmAudio, source: f64) -> (f64, Option<f64>) {
    let actual = audio.duration_seconds();
    // Provisional replay metadata can differ in either direction.
    let source = ((source - actual).abs() > MEDIA_DURATION_TOLERANCE_SECONDS).then_some(source);
    (actual, source)
}

fn media_disk_reservation(duration: f64) -> u64 {
    pcm_wav_bytes(duration).saturating_add(DISK_SAFETY_BUFFER_BYTES)
}

fn remaining_disk_reservation(already_written: u64, maximum: u64, future: u64) -> u64 {
    maximum
        .saturating_sub(already_written)
        .saturating_add(future)
        .saturating_add(DISK_SAFETY_BUFFER_BYTES)
}

fn largest_download_file_bytes(path: &Path) -> Result<u64, String> {
    let mut largest = 0u64;
    for entry in fs::read_dir(path).map_err(|e| format!("Gagal memeriksa pemakaian disk: {e}"))? {
        let entry = entry.map_err(|e| format!("Gagal membaca entry pemakaian disk: {e}"))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("source.") || name.ends_with(".ytdl") || name.contains(".part-Frag") {
            continue;
        }
        largest = largest.max(download_file_bytes(&entry.path())?);
    }
    Ok(largest)
}

fn download_file_bytes(path: &Path) -> Result<u64, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        // yt-dlp can rename the part file between enumeration and this read.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(format!("Gagal membaca metadata pemakaian disk: {error}")),
    };
    if crate::durable::is_link(&metadata) {
        return Err("Folder job berisi symbolic link yang tidak diizinkan.".into());
    }
    Ok(if metadata.is_file() {
        metadata.len()
    } else {
        0
    })
}

fn ffmpeg_target_duration(duration: f64) -> f64 {
    // Read beyond the accepted window. Capping at the metadata duration would
    // silently truncate a longer track and produce a seemingly complete WAV.
    // The extra second is a sentinel: validators reject it before readiness.
    (duration + MEDIA_DURATION_TOLERANCE_SECONDS + 1.0).clamp(
        MINIMUM_AUDIO_DURATION_SECONDS,
        MAX_MEDIA_DURATION_SECONDS + 1.0,
    )
}

fn whisper_inactivity_timeout(backend: &str) -> std::time::Duration {
    if backend == "cpu" {
        CPU_INACTIVITY_TIMEOUT
    } else {
        PROCESS_INACTIVITY_TIMEOUT
    }
}

fn whisper_thread_count(available: usize, backend: &str) -> usize {
    if backend == "cpu" {
        available.clamp(1, 16)
    } else {
        available.clamp(1, 12)
    }
}

fn configure_vulkan_command(command: &mut Command) {
    // AMD Windows drivers, including Radeon 780M, can expose cooperative
    // matrices while failing during Whisper inference through the Vulkan
    // shader path. Keep Vulkan cross-vendor compatibility ahead of that
    // optional optimization; the engine still uses the selected GPU.
    command.env("GGML_VK_DISABLE_COOPMAT", "1");
}

fn media_command_error(
    error: String,
    program: &std::ffi::OsStr,
    stderr: &[u8],
    cancelled: bool,
) -> String {
    if crate::io_cancel::is_cancellation_error(&error)
        || error.starts_with("storage_quota_exceeded:")
    {
        return error;
    }
    let detail = String::from_utf8_lossy(stderr);
    let label = Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy();
    if cancelled || detail.trim().is_empty() {
        format!("{label}: {error}")
    } else {
        format!("{label}: {error} Detail: {}", detail.trim())
    }
}

#[derive(Debug)]
enum MediaCommandError {
    Stalled(String),
    Other(String),
}

impl From<String> for MediaCommandError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<MediaCommandError> for String {
    fn from(error: MediaCommandError) -> Self {
        match error {
            MediaCommandError::Stalled(message) | MediaCommandError::Other(message) => message,
        }
    }
}

#[derive(Clone, Copy)]
enum MediaAdvance {
    Bytes(u64),
    FileBytes(u64),
    Position(f64),
}

struct MediaWatchdog {
    last_advance: Instant,
    bytes: u64,
    file_bytes: u64,
    position: f64,
}

impl MediaWatchdog {
    fn new(now: Instant) -> Self {
        Self {
            last_advance: now,
            bytes: 0,
            file_bytes: 0,
            position: 0.0,
        }
    }

    fn observe(&mut self, now: Instant, advance: MediaAdvance) {
        match advance {
            MediaAdvance::Bytes(bytes) => {
                // yt-dlp can restart the transfer in the same process when the
                // server ignores Range. The reset itself is not progress.
                let previous = std::mem::replace(&mut self.bytes, bytes);
                if bytes <= previous {
                    return;
                }
            }
            MediaAdvance::FileBytes(bytes) => {
                if bytes <= std::mem::replace(&mut self.file_bytes, bytes) {
                    return;
                }
            }
            MediaAdvance::Position(value) if value.is_finite() && value > self.position => {
                self.position = value;
            }
            _ => return,
        }
        self.last_advance = now;
    }

    fn stalled(&self, now: Instant, timeout: std::time::Duration) -> bool {
        now.duration_since(self.last_advance) >= timeout
    }
}

fn run_media_command(
    context: &JobContext,
    command: &mut Command,
    primary: process::OutputStream,
    inactivity_timeout: std::time::Duration,
    timeout: Option<std::time::Duration>,
    download: Option<(&Path, u64, u64)>,
    mut on_line: impl FnMut(&str) -> Result<Option<MediaAdvance>, String>,
) -> Result<(ExitStatus, String), MediaCommandError> {
    let mut lines = process::OutputLines::default();
    let mut stderr = Vec::with_capacity(MAX_CAPTURED_STDERR_BYTES);
    let mut truncated = false;
    let mut watchdog = MediaWatchdog::new(Instant::now());
    let mut stalled = false;
    let mut last_quota_check = Instant::now();
    let mut last_download_check = Instant::now();
    watchdog.file_bytes = download.map_or(0, |(_, _, bytes)| bytes);
    let mut monitor = None;
    let mut active = None;
    let on_spawn = |pid| {
        active = Some(process::ActiveProcessGuard::new(context.active_pid, pid)?);
        monitor = Some(context.usage.track_process(pid));
        Ok(())
    };
    let on_event = |event: process::OutputEvent<'_>| {
        match event {
            process::OutputEvent::Data(stream, bytes) => {
                if stream == process::OutputStream::Stderr {
                    let retained = bytes
                        .len()
                        .min(MAX_CAPTURED_STDERR_BYTES.saturating_sub(stderr.len()));
                    stderr.extend_from_slice(&bytes[..retained]);
                    truncated |= retained < bytes.len();
                }
                if stream == primary {
                    lines.push(bytes, |line| {
                        if let Some(advance) = on_line(&line)? {
                            watchdog.observe(Instant::now(), advance);
                        }
                        Ok(())
                    })?;
                }
            }
            process::OutputEvent::Tick => {
                if let Some((directory, byte_limit, _)) = download {
                    if last_download_check.elapsed() >= DISK_CHECK_INTERVAL {
                        let bytes = largest_download_file_bytes(directory)?;
                        if bytes > byte_limit {
                            return Err("storage_quota_exceeded:Download melebihi kapasitas yang tersedia untuk job.".into());
                        }
                        watchdog.observe(Instant::now(), MediaAdvance::FileBytes(bytes));
                        last_download_check = Instant::now();
                    }
                }
                if last_quota_check.elapsed() >= std::time::Duration::from_millis(250) {
                    context.storage.check_growth(0)?;
                    last_quota_check = Instant::now();
                }
                if let Some(error) = context.usage.memory_pressure() {
                    return Err(error);
                }
                if watchdog.stalled(Instant::now(), inactivity_timeout) {
                    stalled = true;
                    return Err(format!(
                        "Process tidak menghasilkan progress selama {} detik dan dihentikan.",
                        inactivity_timeout.as_secs()
                    ));
                }
            }
        }
        Ok(())
    };
    let outcome = if let Some((directory, _, _)) = download {
        run_checked_download(
            directory,
            command,
            timeout,
            context.cancelled,
            on_spawn,
            on_event,
        )
    } else {
        process::run_piped(
            command,
            timeout,
            Some(context.cancelled),
            on_spawn,
            on_event,
        )
    };
    drop(active);
    let status = outcome.map_err(|error| {
        let cancelled = context.is_cancelled();
        let cleanup_failed = process::is_process_cleanup_failure(&error);
        let message = media_command_error(error, command.get_program(), &stderr, cancelled);
        if stalled && !cancelled && !cleanup_failed {
            MediaCommandError::Stalled(message)
        } else {
            MediaCommandError::Other(message)
        }
    })?;
    if let Some(line) = lines.finish() {
        let _ = on_line(&line)?;
    }
    let mut stderr = String::from_utf8_lossy(&stderr).into_owned();
    if truncated {
        stderr.push_str("\n[stderr dipotong karena terlalu panjang]");
    }
    Ok((status, stderr))
}

const HLS_SEGMENT_LOSS: &str =
    "Unduhan HLS tidak lengkap karena ada segmen media yang kosong, terputus, atau dilewati. Coba unduh ulang.";

#[derive(Default)]
struct DownloadDiagnostics {
    ffmpeg_started: bool,
    playlist_duration: Option<f64>,
    // Count requests per rendition, excluding variants FFmpeg discards.
    segment_counts: HashMap<u32, u32>,
    declared_breaks: u32,
    transport_stream: bool,
    ts_programs: HashMap<u64, TransportPrograms>,
    mp4_fragments: HashMap<u64, FragmentedMp4>,
    audio_timeline: PacketTimeline,
    video_timeline: PacketTimeline,
    pending_segments: HashMap<u32, (String, i64)>,
    http_forbidden: bool,
    hls_request: Option<(String, u32, i64)>,
    opening_segment: Option<(u32, bool)>,
    http_request: Option<(u64, Option<u64>)>,
    http_responses: HashMap<u64, HttpSegmentResponse>,
    short_playlists: HashSet<u32>,
    avio_bytes_read: Option<u64>,
}

// MPEG-TS is probed ahead of packet output, so HTTP opens are not packet
// boundaries. Count program maps followed by actual elementary streams in
// demux order. A probe-only PMT, HTML body or tables alone cannot contribute.
#[derive(Default)]
struct TransportPrograms {
    pending_map: bool,
    with_media: u32,
}

impl TransportPrograms {
    fn observe(&mut self, message: &str) {
        if message.starts_with("PMT:") {
            self.pending_map = true;
        } else if self.pending_map
            && message.starts_with("pid=")
            && message
                .split_once(" stream_id=0x")
                .and_then(|(_, id)| u8::from_str_radix(id, 16).ok())
                .is_some_and(|id| matches!(id, 0xbd | 0xc0..=0xef | 0xfd))
        {
            self.pending_map = false;
            self.with_media = self.with_media.saturating_add(1);
        }
    }
}

// A fragmented MP4 playlist also requests its initialization map. The
// map contains moov, while each media fragment needs both moof and mdat.
#[derive(Default)]
struct FragmentedMp4 {
    maps: u32,
    pending_fragment: bool,
    with_media: u32,
}

impl FragmentedMp4 {
    fn observe(&mut self, message: &str) {
        if message.starts_with("type:'moov' parent:'root'") {
            self.maps = self.maps.saturating_add(1);
        } else if message.starts_with("type:'moof' parent:'root'") {
            self.pending_fragment = true;
        } else if self.pending_fragment && message.starts_with("type:'mdat' parent:'root'") {
            self.pending_fragment = false;
            self.with_media = self.with_media.saturating_add(1);
        }
    }
}

#[derive(Default)]
struct HttpSegmentResponse {
    intermediate: bool,
    content_length: Option<u64>,
    chunked: bool,
    chunk_complete: bool,
    has_body_framing: bool,
    playlist: Option<u32>,
    encrypted: bool,
    encoded: bool,
    ranged: bool,
    range_bytes: Option<u64>,
    range_origin: Option<(String, i64)>,
    requested_bytes: Option<u64>,
    chunk_bytes: u64,
    previous_body_bytes: Option<u64>,
}

impl HttpSegmentResponse {
    fn body_length(&self) -> Option<u64> {
        if self.chunked {
            self.chunk_complete.then_some(self.chunk_bytes)
        } else {
            self.content_length
                .map(|length| length.min(self.requested_bytes.unwrap_or(length)))
        }
    }

    fn short_body(&self, read: u64, comparable: bool) -> bool {
        if !self.intermediate && read == 0 {
            return true;
        }
        if !comparable {
            return false;
        }
        // HLS AES-128 CBC removes 1..=16 bytes of PKCS#7 padding. Compare
        // only an isolated, uncompressed full segment, never a key or range.
        if self.encrypted && !self.encoded && !self.ranged && self.previous_body_bytes == Some(0) {
            return self.body_length().is_some_and(|ciphertext| {
                !ciphertext.is_multiple_of(16)
                    || !(1..=16).contains(&ciphertext.saturating_sub(read))
            });
        }
        if !self.intermediate && self.previous_body_bytes == Some(read) {
            return true;
        }
        self.expected_body_bytes()
            .is_some_and(|expected| read < expected)
    }

    fn needs_chunk_terminator(&self) -> bool {
        self.playlist.is_some()
            && self.chunked
            && !self.chunk_complete
            && self.chunk_bytes > 0
            && self.range_bytes.is_none()
    }

    fn expected_body_bytes(&self) -> Option<u64> {
        if self.intermediate {
            return self.previous_body_bytes;
        }
        // AVIO counts bytes after decryption and decompression.
        if self.playlist.is_none() || self.encrypted || self.encoded {
            return None;
        }
        self.previous_body_bytes?.checked_add(self.body_length()?)
    }
}

// Observe original demux timestamps, before FFmpeg reorders or repairs them.
// Keep just the preceding packet and running totals, even for multi-hour VODs.
#[derive(Default)]
struct PacketTimeline {
    last: Option<(f64, f64)>,
    seconds: f64,
    breaks: u32,
    forward_gaps: u32,
}

impl PacketTimeline {
    fn observe(&mut self, message: &str) {
        let Some((_, timing)) = message.split_once(" pkt_dts_time:") else {
            return;
        };
        let Some((dts, rest)) = timing.split_once(' ') else {
            return;
        };
        let Some(duration) = rest
            .split_once(" duration_time:")
            .and_then(|(_, value)| value.split_ascii_whitespace().next())
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
        else {
            // A codec priming packet may have no duration.
            self.last = None;
            return;
        };
        self.seconds += duration;
        let Some(start) = dts.parse::<f64>().ok().filter(|value| value.is_finite()) else {
            self.last = None;
            return;
        };
        if let Some((previous, width)) = self.last {
            // One packet of clock jitter can occur when the parser derives
            // the first audio timestamps from a PES header. Larger forward
            // gaps or a replay/rewind must have a declared discontinuity.
            if start <= previous || start - previous > 2.0 * width + 0.001 {
                self.breaks = self.breaks.saturating_add(1);
                if start > previous {
                    self.forward_gaps = self.forward_gaps.saturating_add(1);
                }
            } else {
                // Use actual spacing for the preceding packet. Summing rounded
                // duration_time values drifts by seconds on long AAC tracks.
                self.seconds += (start - previous) - width;
            }
        }
        self.last = Some((start, duration));
    }
}

impl DownloadDiagnostics {
    fn stderr(
        &mut self,
        line: String,
        forward: impl FnOnce(process::OutputEvent<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        // -debug_ts also emits corrected and muxed copies of each timestamp.
        // Keep these high-volume lines out of the regex and user diagnostics.
        if self.hls_request.is_some() {
            if line.starts_with("[aist#") || line.starts_with("[vist#") {
                if let Some((_, raw)) = line.split_once("] [info] demuxer -> ") {
                    if line.starts_with("[aist#") {
                        self.audio_timeline.observe(raw);
                    } else {
                        self.video_timeline.observe(raw);
                    }
                }
                return Ok(());
            }
            if line.starts_with("[aost#") || line.starts_with("[vost#") {
                return Ok(());
            }
        }
        static FFMPEG_LOG: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^(?:\[([^\]]+) @ (?:0x)?([[:xdigit:]]+)\] )?",
                r"\[(?:trace|debug|verbose|info|warning|error|fatal|panic)\] ?(.*)$"
            ))
            .expect("valid FFmpeg diagnostic")
        });
        static HLS_SKIP: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
                r"^(?:Segment [0-9]+ of playlist [0-9]+ failed too many times, skipping",
                r"|skipping [1-9][0-9]* segments ahead, expired from playlists)$"
            ))
            .expect("valid HLS segment diagnostic")
        });
        if let Some(log) = FFMPEG_LOG.captures(&line) {
            self.ffmpeg_started = true;
            let tag = log.get(1).map_or("", |tag| tag.as_str());
            let message = &log[3];
            if tag == "mpegts" {
                self.transport_stream |= message.starts_with("Filter: pid=");
                if let Some(address) = log
                    .get(2)
                    .and_then(|raw| u64::from_str_radix(raw.as_str(), 16).ok())
                {
                    self.ts_programs
                        .entry(address)
                        .or_default()
                        .observe(message);
                }
            }
            if tag.starts_with("mov,") && message.starts_with("type:'m") {
                if let Some(address) = log
                    .get(2)
                    .and_then(|raw| u64::from_str_radix(raw.as_str(), 16).ok())
                {
                    self.mp4_fragments
                        .entry(address)
                        .or_default()
                        .observe(message);
                }
            }
            if tag == "hls"
                || tag.strip_prefix("in#").is_some_and(|input| {
                    input
                        .split_once('/')
                        .is_none_or(|(_, format)| format == "hls")
                })
            {
                if HLS_SKIP.is_match(message) {
                    return Err(HLS_SEGMENT_LOSS.into());
                }
                if message == "Skip ('#EXT-X-DISCONTINUITY')" {
                    self.declared_breaks = self.declared_breaks.saturating_add(1);
                }
                if tag.ends_with("/hls") && message.starts_with("format: start_time: ") {
                    self.playlist_duration = message
                        .split_once(" duration: ")
                        .and_then(|(_, value)| value.split_ascii_whitespace().next())
                        .and_then(|value| value.parse::<f64>().ok())
                        .filter(|duration| duration.is_finite() && *duration > 0.0);
                }
                if let Some((url, playlist, offset)) = message
                    .strip_prefix("HLS request for url '")
                    .and_then(|request| request.rsplit_once("', offset "))
                    .and_then(|(url, offset)| {
                        let (offset, playlist) = offset.split_once(", playlist ")?;
                        Some((url, playlist.parse().ok()?, offset.parse::<i64>().ok()?))
                    })
                {
                    if !self.hls_request.as_ref().is_some_and(|(last, id, start)| {
                        last == url && *id == playlist && *start == offset
                    }) {
                        let count = self.segment_counts.entry(playlist).or_default();
                        *count = count.saturating_add(1);
                    }
                    // FFmpeg requests the suffix of a single-file playlist but
                    // closes it at the next explicit fragment offset. Require
                    // every byte up to that boundary, including the last range.
                    for response in self
                        .http_responses
                        .values_mut()
                        .filter(|r| r.playlist == Some(playlist))
                    {
                        if let Some((origin, start)) = &response.range_origin {
                            if origin == url && offset > *start {
                                let span = offset.abs_diff(*start);
                                if response.range_bytes.is_some_and(|length| span < length) {
                                    response.range_bytes = Some(span);
                                    response.requested_bytes = Some(span);
                                }
                            }
                        }
                    }
                    self.hls_request = Some((url.to_owned(), playlist, offset));
                    self.opening_segment = None;
                }
                if let Some(playlist) = message
                    .strip_prefix("No longer receiving playlist ")
                    .and_then(|value| value.split_ascii_whitespace().next())
                    .and_then(|playlist| playlist.parse::<u32>().ok())
                {
                    // FFmpeg may probe a variant and close its partially read segment
                    // when the output selects a different playlist.
                    self.segment_counts.remove(&playlist);
                    self.short_playlists.remove(&playlist);
                    self.pending_segments.remove(&playlist);
                }
            }
            if let Some(url) = message
                .strip_prefix("Opening '")
                .and_then(|opening| opening.strip_suffix("' for reading"))
            {
                self.avio_bytes_read = None;
                // A key or a playlist can be opened between a segment request
                // and its HTTP response. FFmpeg reads only 16 bytes of a key.
                let media_url = url.strip_prefix("crypto+").unwrap_or(url);
                self.opening_segment = self
                    .hls_request
                    .as_ref()
                    .filter(|(requested, _, _)| requested == media_url)
                    .map(|(_, playlist, _)| (*playlist, media_url != url));
            }
            if tag == "AVIOContext" && message.starts_with("Statistics: ") {
                self.avio_bytes_read = message
                    .strip_prefix("Statistics: ")
                    .and_then(|statistics| statistics.strip_suffix(" bytes read, 0 seeks"))
                    .and_then(|bytes| bytes.parse().ok());
            }
            if matches!(tag, "http" | "https") {
                // AVIO logs before closing its URLContext. Closing the
                // transport can emit diagnostics before HTTP logs its totals.
                // Consume the count even if the HTTP context is untracked.
                let avio_bytes_read = if message.starts_with("Statistics: ") {
                    self.avio_bytes_read.take()
                } else {
                    if message.starts_with("request: ") || message.starts_with("http_code=") {
                        self.avio_bytes_read = None;
                    }
                    None
                };
                self.http_forbidden |= message == "http_code=403";
                if let Some(connection) = log
                    .get(2)
                    .filter(|_| self.hls_request.is_some())
                    .and_then(|address| u64::from_str_radix(address.as_str(), 16).ok())
                {
                    if message.starts_with("request: ") {
                        self.http_request = Some((connection, None));
                    } else {
                        self.check_http_segment(connection, message, avio_bytes_read)?;
                    }
                }
            }
            return Ok(());
        }
        if let Some(((_, requested_bytes), (_, value))) = self.http_request.as_mut().zip(
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("Range")),
        ) {
            // FFmpeg can stop at the requested byte boundary even when the
            // server ignores Range and advertises the size of the whole file.
            *requested_bytes = value.trim().strip_prefix("bytes=").and_then(byte_range_len);
        }
        // Rename errors can contain full paths. FFmpeg can also print raw
        // request headers on continuation lines after its first tagged log.
        let diagnostic = if line.starts_with("ERROR: Unable to rename file:") {
            "yt-dlp gagal mengganti nama file unduhan sementara."
        } else if !self.ffmpeg_started
            || line
                .strip_prefix("ERROR: ffmpeg exited with code ")
                .is_some_and(|code| code.trim().parse::<i64>().is_ok())
        {
            &line
        } else {
            return Ok(());
        };
        forward(process::OutputEvent::Data(
            process::OutputStream::Stderr,
            format!("{diagnostic}\n").as_bytes(),
        ))
    }

    fn check_http_segment(
        &mut self,
        connection: u64,
        message: &str,
        avio_bytes_read: Option<u64>,
    ) -> Result<(), String> {
        // FFmpeg can move on to the next HLS segment even after a premature EOF.
        if let Some(boundary) = message.strip_prefix("Stream ends prematurely at ") {
            // FFmpeg reports u64::MAX when it has no expected end. A clean
            // close can end a nonempty response whose length is unspecified.
            let nonempty_unknown_length =
                boundary
                    .split_once(", should be ")
                    .is_some_and(|(offset, end)| {
                        end.parse::<u64>() == Ok(u64::MAX)
                            && offset.parse::<u64>().is_ok_and(|offset| offset > 0)
                    });
            if nonempty_unknown_length
                && self
                    .http_responses
                    .get(&connection)
                    .is_some_and(|response| !response.intermediate && !response.has_body_framing)
            {
                return Ok(());
            }
            return Err(HLS_SEGMENT_LOSS.into());
        }
        // FFmpeg prefetches on a second connection, so responses may interleave.
        if let Some(status) = message.strip_prefix("http_code=") {
            let requested_bytes = self
                .http_request
                .take_if(|(request, _)| *request == connection)
                .and_then(|(_, length)| length);
            let previous = self.http_responses.remove(&connection);
            if previous
                .as_ref()
                .is_some_and(HttpSegmentResponse::needs_chunk_terminator)
            {
                return Err(HLS_SEGMENT_LOSS.into());
            }
            // A representation may be transformed by an intermediary (203).
            // Check its body and decoded coverage just like an ordinary 200.
            let has_media = matches!(status, "200" | "203" | "206");
            // A redirect or bodyless success is not a delivered segment.
            // Match retries by offset too: byte ranges can share one URL.
            if let (Some((playlist, _)), Some((url, _, offset))) =
                (self.opening_segment, &self.hls_request)
            {
                if status.starts_with(['2', '3']) && !has_media {
                    self.pending_segments
                        .entry(playlist)
                        .or_insert_with(|| (url.clone(), *offset));
                } else if self.pending_segments.get(&playlist).is_some_and(
                    |(pending_url, pending_offset)| pending_url == url && pending_offset == offset,
                ) {
                    self.pending_segments.remove(&playlist);
                }
            }
            if has_media {
                let playlist = self.opening_segment.map(|(playlist, _)| playlist);
                self.http_responses.insert(
                    connection,
                    HttpSegmentResponse {
                        has_body_framing: status == "206",
                        playlist,
                        encrypted: self.opening_segment.is_some_and(|(_, encrypted)| encrypted),
                        ranged: status == "206",
                        range_origin: self
                            .hls_request
                            .as_ref()
                            .filter(|(_, id, _)| {
                                status == "206"
                                    && requested_bytes.is_some()
                                    && Some(*id) == playlist
                            })
                            .map(|(url, _, offset)| (url.clone(), *offset)),
                        requested_bytes,
                        previous_body_bytes: match previous {
                            Some(response) if response.playlist == playlist => {
                                response.expected_body_bytes()
                            }
                            Some(_) => None,
                            None => Some(0),
                        },
                        ..Default::default()
                    },
                );
            } else if let Some(response) = previous {
                // Redirect and error bodies are not counted as media. Keep
                // the preceding media totals until this URLContext closes.
                self.http_responses.insert(
                    connection,
                    HttpSegmentResponse {
                        intermediate: true,
                        playlist: response.playlist,
                        previous_body_bytes: response.expected_body_bytes(),
                        ..Default::default()
                    },
                );
            }
        } else if message.starts_with("Statistics: ") {
            if let Some(response) = self.http_responses.remove(&connection) {
                // Redirects can open more transports under the same URLContext.
                // Their bodies are excluded from AVIO, unlike a reconnect that
                // can resume a partially read response.
                let comparable = message.starts_with("Statistics: 1 connection,")
                    || message.contains(", 0 reconnections, ");
                // A bounded range may finish without reading the chunk terminator.
                let short_range = response.playlist.is_some()
                    && response.chunked
                    && !response.chunk_complete
                    && !response.encrypted
                    && comparable
                    && response.previous_body_bytes == Some(0)
                    && response
                        .range_bytes
                        .zip(avio_bytes_read)
                        .is_some_and(|(expected, read)| read < expected);
                if response.needs_chunk_terminator() || short_range {
                    return Err(HLS_SEGMENT_LOSS.into());
                }
                // A final object has no following timestamp to reveal a gap.
                // A complete standalone MPEG-TS segment must contain at least
                // one transport packet, even if its HTTP length is consistent.
                let incomplete_ts = self.transport_stream
                    && !response.intermediate
                    && !response.ranged
                    && comparable
                    && response.previous_body_bytes == Some(0)
                    && avio_bytes_read.is_some_and(|read| read < 188);
                if incomplete_ts
                    || avio_bytes_read.is_some_and(|read| response.short_body(read, comparable))
                {
                    self.short_playlists.extend(response.playlist);
                }
            }
        } else if let Some(response) = self
            .http_responses
            .get_mut(&connection)
            .filter(|response| !response.intermediate)
        {
            if message == "header=''" && !response.chunked {
                if response.content_length == Some(0) {
                    return Err(HLS_SEGMENT_LOSS.into());
                }
            } else if let Some((name, value)) = message
                .strip_prefix("header='")
                .and_then(|header| header.strip_suffix('\''))
                .and_then(|header| header.split_once(':'))
            {
                if name.eq_ignore_ascii_case("Content-Length") {
                    response.has_body_framing = true;
                    response.content_length = value.trim().parse().ok();
                } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
                    response.has_body_framing = true;
                    response.chunked = value.trim().eq_ignore_ascii_case("chunked");
                } else if name.eq_ignore_ascii_case("Content-Encoding") {
                    response.encoded = !value.trim().eq_ignore_ascii_case("identity");
                } else if name.eq_ignore_ascii_case("Content-Range") {
                    response.has_body_framing = true;
                    if response.ranged {
                        let range = value
                            .trim()
                            .strip_prefix("bytes ")
                            .and_then(|range| range.split_once('/'))
                            .map(|(range, _)| range);
                        response.range_bytes = range.and_then(byte_range_len);
                        if let Some((_, offset)) = response.range_origin.as_ref() {
                            let start = range
                                .and_then(|range| range.split_once('-'))
                                .and_then(|(start, _)| start.parse::<i64>().ok());
                            if start != Some(*offset)
                                || response.range_bytes != response.requested_bytes
                            {
                                return Err(HLS_SEGMENT_LOSS.into());
                            }
                        }
                    }
                }
            } else if let Some(size) = message
                .strip_prefix("Chunked encoding data size: ")
                .and_then(|size| size.parse::<u64>().ok())
            {
                if size == 0 {
                    if response.chunk_bytes == 0
                        || response
                            .range_bytes
                            .is_some_and(|expected| response.chunk_bytes < expected)
                    {
                        return Err(HLS_SEGMENT_LOSS.into());
                    }
                    response.chunk_complete = true;
                } else {
                    response.chunk_bytes = response.chunk_bytes.saturating_add(size);
                }
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<(), String> {
        if !self.pending_segments.is_empty()
            || !self.short_playlists.is_empty()
            || self
                .http_responses
                .values()
                .any(HttpSegmentResponse::needs_chunk_terminator)
        {
            return Err(HLS_SEGMENT_LOSS.into());
        }
        Ok(())
    }

    fn http_failure_diagnostic(&self) -> Option<&'static [u8]> {
        if self.http_forbidden {
            Some(b"Server media menolak permintaan (HTTP 403 Forbidden).\n")
        } else {
            None
        }
    }
}

fn byte_range_len(range: &str) -> Option<u64> {
    let (start, end) = range.split_once('-')?;
    end.parse::<u64>()
        .ok()?
        .checked_sub(start.parse().ok()?)?
        .checked_add(1)
}

// Publish only after yt-dlp exits and all its diagnostics have been drained.
// A retry may reuse a final source without producing any new FFmpeg trace.
const DOWNLOAD_COVERAGE: &str = ".download-coverage";

#[derive(Serialize, Deserialize)]
enum DownloadCoverage {
    Other,
    #[serde(rename = "HlsTimeline")]
    Hls {
        minimum_seconds: f64,
    },
}

#[derive(Serialize, Deserialize)]
struct DownloadReceipt {
    // The old unbound enum cannot deserialize as this receipt.
    // A stdout duration probe has no resumable file.
    source: Option<SourceIdentity>,
    coverage: DownloadCoverage,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct SourceIdentity {
    name: String,
    length: u64,
    modified: std::time::SystemTime,
    sha256: String,
}

impl SourceIdentity {
    fn matches(&self, path: &Path) -> bool {
        path.file_name()
            .is_some_and(|name| name == self.name.as_str())
            && fs::symlink_metadata(path).is_ok_and(|meta| {
                meta.is_file()
                    && meta.len() == self.length
                    && meta.modified().ok() == Some(self.modified)
            })
    }

    fn capture(path: &Path, cancelled: &AtomicBool) -> Result<Self, String> {
        let mut file = crate::durable::open_regular_read(path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let identity = Self {
            name: path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Nama file unduhan tidak valid.")?
                .to_owned(),
            length: meta.len(),
            modified: meta.modified().map_err(|e| e.to_string())?,
            sha256: crate::io_cancel::hash_reader(&mut file, cancelled)?,
        };
        if !identity.matches(path) {
            return Err("File berubah saat verifikasi status unduhan.".into());
        }
        Ok(identity)
    }
}

impl DownloadReceipt {
    fn read(directory: &Path) -> Result<Self, String> {
        let file = crate::durable::open_regular_read(&directory.join(DOWNLOAD_COVERAGE))
            .map_err(|error| format!("Gagal membaca status unduhan: {error}"))?;
        let receipt: Self = serde_json::from_reader(file.take(4096))
            .map_err(|error| format!("Status unduhan tidak valid: {error}"))?;
        match (&receipt.source, saved_download(directory)?) {
            (Some(source), SavedDownload::Final(path)) if source.matches(&path) => Ok(receipt),
            (None, SavedDownload::Missing) => Ok(receipt),
            _ => Err("File tidak cocok dengan status unduhan.".into()),
        }
    }

    fn save(&self, directory: &Path) -> Result<(), String> {
        checkpoint::atomic_write_with(&directory.join(DOWNLOAD_COVERAGE), |file| {
            serde_json::to_writer(file, self).map_err(std::io::Error::other)
        })
    }
}

#[cfg(test)]
impl DownloadCoverage {
    fn save(self, directory: &Path) -> Result<(), String> {
        let source = match saved_download(directory)? {
            SavedDownload::Final(path) => {
                Some(SourceIdentity::capture(&path, &AtomicBool::new(false))?)
            }
            _ => None,
        };
        DownloadReceipt {
            source,
            coverage: self,
        }
        .save(directory)
    }
}

impl DownloadDiagnostics {
    fn coverage(&self, previous: Option<DownloadCoverage>) -> Result<DownloadCoverage, String> {
        if self.hls_request.is_none() && self.playlist_duration.is_none() {
            return Ok(previous.unwrap_or(DownloadCoverage::Other));
        }
        // A CDN can serve a shorter object or an HTML error with 200.
        let duration = self.playlist_duration.ok_or(HLS_SEGMENT_LOSS)?;
        // The command selects one audio and at most one video track. A
        // declared boundary may reset both, independently of interleaving.
        let audio = &self.audio_timeline;
        let video = &self.video_timeline;
        // A declaration can describe a clock reset. It cannot supply a
        // missing interval of audio. Forward spacing of video frames alone
        // is not evidence of loss (VFR); still check rewinds on both tracks.
        if audio.forward_gaps > 0
            || audio.breaks > self.declared_breaks
            || video.breaks.saturating_sub(video.forward_gaps) > self.declared_breaks
            || (video.forward_gaps > 0 && audio.seconds == 0.0)
        {
            return Err(HLS_SEGMENT_LOSS.into());
        }

        // FFmpeg exposes the aggregate, not the individual EXTINF literals.
        // Integer durations are legal in every version. Their rounding errors
        // accumulate, so the manifest supplies a lower bound, not a PCM clock.
        let segments = self.segment_counts.values().copied().max().unwrap_or(1);
        if self.transport_stream
            && self.segment_counts.len() == 1
            && !self
                .ts_programs
                .values()
                .any(|program| program.with_media >= segments)
        {
            return Err(HLS_SEGMENT_LOSS.into());
        }
        if self.segment_counts.len() == 1
            && !self.mp4_fragments.is_empty()
            && !self.mp4_fragments.values().any(|track| {
                !track.pending_fragment
                    && track.with_media > 0
                    && track.with_media.saturating_add(track.maps) >= segments
            })
        {
            return Err(HLS_SEGMENT_LOSS.into());
        }
        let rounding = if duration.fract() == 0.0 {
            f64::from(segments) * 0.5
        } else {
            0.0
        };
        let minimum_media = (duration - rounding - 0.15).max(0.0);
        // Compare the playlist to the longest track, then the decoded PCM
        // to audio packets only. A video tail is not missing audio.
        let media_seconds = audio.seconds.max(video.seconds);
        if media_seconds > 0.0 && media_seconds < minimum_media {
            return Err(HLS_SEGMENT_LOSS.into());
        }
        let minimum_seconds = if video.seconds > 0.0 {
            (audio.seconds - 0.15).max(0.0)
        } else {
            minimum_media.max(audio.seconds - 0.15)
        };
        Ok(DownloadCoverage::Hls { minimum_seconds })
    }
}

pub(crate) fn verify_hls_coverage(directory: &Path, decoded_seconds: f64) -> Result<(), String> {
    verify_download_coverage(directory, || Ok(decoded_seconds))
}

fn verify_download_coverage(
    directory: &Path,
    decoded_duration: impl FnOnce() -> Result<f64, String>,
) -> Result<(), String> {
    let coverage = DownloadReceipt::read(directory)
        .map(|receipt| receipt.coverage)
        .map_err(|error| invalidate_hls_download(directory, error))?;
    if let DownloadCoverage::Hls { minimum_seconds } = coverage {
        let actual = decoded_duration()?;
        if !actual.is_finite() || actual <= 0.0 || actual < minimum_seconds {
            return Err(invalidate_hls_download(directory, HLS_SEGMENT_LOSS.into()));
        }
    }
    Ok(())
}

fn verify_normalized_download(
    directory: &Path,
    normalized_seconds: f64,
    unpadded_duration: impl FnOnce() -> Result<f64, String>,
) -> Result<(), String> {
    // Only an output exactly at the apad floor may contain synthetic silence.
    // Reuse the same sample-counting probe as inspection in that case.
    verify_download_coverage(directory, || {
        if normalized_seconds == MINIMUM_AUDIO_DURATION_SECONDS {
            unpadded_duration()
        } else {
            Ok(normalized_seconds)
        }
    })
}

pub(crate) fn run_checked_download(
    job_dir: &Path,
    command: &mut Command,
    timeout: Option<std::time::Duration>,
    cancelled: &AtomicBool,
    on_spawn: impl FnOnce(u32) -> Result<(), String>,
    mut on_event: impl FnMut(process::OutputEvent<'_>) -> Result<(), String>,
) -> Result<ExitStatus, String> {
    crate::io_cancel::check(cancelled)?;
    // Recheck at the point of use. Never let yt-dlp silently reuse a final
    // file from an interrupted transfer, even if the caller bypassed lookup.
    let previous = match saved_download(job_dir)? {
        SavedDownload::Final(path) => {
            let receipt = DownloadReceipt::read(job_dir)
                .map_err(|error| invalidate_hls_download(job_dir, error))?;
            if receipt.source != Some(SourceIdentity::capture(&path, cancelled)?) {
                return Err(invalidate_hls_download(
                    job_dir,
                    "Isi file tidak cocok dengan status unduhan.".into(),
                ));
            }
            Some((path, receipt))
        }
        SavedDownload::Ambiguous => {
            return Err(invalidate_hls_download(
                job_dir,
                "Ada beberapa file akhir tanpa status unduhan tunggal.".into(),
            ))
        }
        SavedDownload::Missing | SavedDownload::Partial => None,
    };
    // Keep the old receipt until an actual replacement has been verified.
    // A failed extraction does not modify the previously committed file.
    let mut stdout = process::OutputLines::default();
    let mut reported = None;
    let observe_path = |reported: &mut Option<PathBuf>, line: &str| -> Result<(), String> {
        if let Some(raw) = line.strip_prefix(DOWNLOADED_FILE_MARKER) {
            let path = serde_json::from_str::<String>(raw).map_err(|e| e.to_string())?;
            if reported
                .replace(verified_download_path(job_dir, &path, u64::MAX)?)
                .is_some()
            {
                return Err("yt-dlp melaporkan lebih dari satu file hasil download.".into());
            }
        }
        Ok(())
    };
    let report_path = command
        .get_args()
        .any(|arg| arg == DOWNLOADED_FILE_TEMPLATE);
    // Route both m3u8 and m3u8_native through the same observable demuxer.
    // FFmpeg can skip empty or truncated HLS segments and still exit successfully.
    // Its trace exposes HTTP body framing and premature EOFs.
    command
        .args([
            "--abort-on-unavailable-fragments",
            "--downloader",
            "m3u8:ffmpeg",
            "--downloader-args",
            // FFmpeg defaults to skipping a segment on the first open failure.
            // Retry once in place. The skip, packet and coverage checks below
            // still reject an incomplete transfer even on a zero exit status.
            // Seekable coalescing can skip intermediate fMP4 fragments
            // sharing an EXT-X-MAP file. Keep explicit HLS byte offsets.
            "ffmpeg_i:-loglevel repeat+level+trace -nostats -debug_ts -seg_max_retry 1 -http_seekable 0",
        ])
        .env_remove("AV_LOG_FORCE_COLOR")
        .env_remove("FFREPORT");
    let mut lines = process::OutputLines::default();
    let mut diagnostics = DownloadDiagnostics::default();
    let result = process::run_piped(command, timeout, Some(cancelled), on_spawn, |event| {
        if let process::OutputEvent::Data(process::OutputStream::Stderr, bytes) = event {
            lines.push(bytes, |line| diagnostics.stderr(line, &mut on_event))
        } else {
            if report_path {
                if let process::OutputEvent::Data(process::OutputStream::Stdout, bytes) = &event {
                    stdout.push(bytes, |line| observe_path(&mut reported, &line))?;
                }
            }
            on_event(event)
        }
    })
    .and_then(|status| {
        if let Some(line) = lines.finish() {
            diagnostics.stderr(line, &mut on_event)?;
        }
        // Invalidate a known incomplete segment even if remuxing also failed.
        diagnostics.finish()?;
        if status.success() {
            if let Some(line) = stdout.finish() {
                observe_path(&mut reported, &line)?;
            }
            let path = match reported {
                Some(path) => Some(path),
                None if report_path => {
                    return Err("yt-dlp tidak melaporkan file hasil download.".into())
                }
                None => match saved_download(job_dir)? {
                    SavedDownload::Final(path) => Some(path),
                    _ => None,
                },
            };
            let source = path
                .as_deref()
                .map(|path| SourceIdentity::capture(path, cancelled))
                .transpose()?;
            let mut superseded = None;
            let mut reused = None;
            if let Some((old, receipt)) = previous {
                if receipt.source == source {
                    reused = Some(receipt.coverage);
                } else if old.file_name() != path.as_deref().and_then(Path::file_name) {
                    superseded = Some(old);
                }
            }
            let receipt = DownloadReceipt {
                source,
                coverage: diagnostics.coverage(reused)?,
            };
            receipt.save(job_dir)?;
            if let Some(old) = superseded {
                remove_file_if_present(&old, "representasi unduhan lama")?;
            }
        } else if let Some(message) = diagnostics.http_failure_diagnostic() {
            on_event(process::OutputEvent::Data(
                process::OutputStream::Stderr,
                message,
            ))?;
        }
        Ok(status)
    });
    match result {
        Err(error)
            if error == HLS_SEGMENT_LOSS
                || (process::is_process_cleanup_failure(&error)
                    && error.ends_with(HLS_SEGMENT_LOSS)) =>
        {
            Err(invalidate_hls_download(job_dir, error))
        }
        result => result,
    }
}

fn invalidate_hls_download(job_dir: &Path, error: String) -> String {
    // Invalidate the retry cache even if a partial file cannot be
    // removed (for example, another process has it open on Windows).
    let warnings = [
        remove_file_if_present(
            &job_dir.join(AUDIO_CACHE_METADATA_FILE),
            "metadata cache unduhan HLS",
        ),
        history::cleanup_source_audio(job_dir),
        remove_file_if_present(&job_dir.join("audio.wav"), "audio HLS tidak lengkap"),
        remove_file_if_present(&job_dir.join(DOWNLOAD_COVERAGE), "status unduhan"),
    ]
    .into_iter()
    .filter_map(Result::err)
    .collect::<Vec<_>>();
    if warnings.is_empty() {
        error
    } else {
        format!(
            "{error} Pembersihan cache belum selesai: {}",
            warnings.join(". ")
        )
    }
}

fn verify_external_growth<T, E: From<String>>(
    context: &JobContext,
    result: Result<T, E>,
    cleanup: impl FnOnce() -> Result<(), String>,
) -> Result<T, E> {
    if let Err(error) = context.storage.check_growth(0) {
        if error.starts_with("storage_quota_exceeded:") {
            if let Err(cleanup_error) = cleanup() {
                return Err(
                    format!("{error} Pembersihan output belum selesai: {cleanup_error}").into(),
                );
            }
            if context.is_cancelled() {
                return Err(String::from("Job dibatalkan.").into());
            }
        }
        return Err(error.into());
    }
    result
}

fn download_needs_duration_probe(value: &str, inspected: f64) -> Result<bool, String> {
    let Some(duration) = value
        .parse::<f64>()
        .ok()
        .filter(|duration| duration.is_finite() && *duration > 0.0)
    else {
        return Ok(true);
    };
    validate_media_duration(duration, false)?;
    if (duration - inspected).abs() > MEDIA_DURATION_TOLERANCE_SECONDS {
        return Err(
            "Durasi audio berubah setelah pemeriksaan. Periksa ulang URL sebelum transkripsi."
                .into(),
        );
    }
    Ok(false)
}

const YOUTUBE_DOWNLOAD_METADATA_TEMPLATE: &str = concat!(
    r#"before_dl:WT_YOUTUBE_METADATA={"duration":%(duration|null)j,"#,
    r#""is_live":%(is_live|null)j,"live_status":%(live_status|null)j,"#,
    r#""extractor_key":%(extractor_key|null)j,"id":%(id|null)j}"#,
);
const DOWNLOADED_FILE_MARKER: &str = "WT_DOWNLOADED_FILE=";
const DOWNLOADED_FILE_TEMPLATE: &str = "after_move:WT_DOWNLOADED_FILE=%(filepath)j";

pub(crate) fn verified_download_path(
    job_dir: &Path,
    reported_path: &str,
    max_bytes: u64,
) -> Result<PathBuf, String> {
    let source = PathBuf::from(reported_path);
    let file_name = source
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or("Nama file hasil download tidak valid.")?;
    if !source.is_absolute()
        || !file_name.starts_with("source.")
        || file_name.ends_with(".part")
        || file_name.ends_with(".ytdl")
        || !is_regular_file(&source)
    {
        return Err("File hasil download tidak valid.".into());
    }
    let root = fs::canonicalize(job_dir).map_err(|e| format!("Folder download: {e}"))?;
    let canonical = fs::canonicalize(&source).map_err(|e| format!("File hasil download: {e}"))?;
    if canonical.parent() != Some(&root) || canonical.file_name() != source.file_name() {
        return Err("File hasil download berada di luar folder job.".into());
    }
    let size = fs::metadata(&canonical)
        .map_err(|e| format!("Ukuran file hasil download: {e}"))?
        .len();
    if size == 0 || size > max_bytes {
        return Err("Ukuran audio sumber berada di luar batas yang diizinkan.".into());
    }
    Ok(canonical)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownloadTiming {
    Inspected,
    VerifyDuration,
    YouTubeReplay,
}

impl DownloadTiming {
    fn conversion_duration(
        self,
        job: &Path,
        inspected: f64,
        probe: impl FnOnce() -> Result<f64, String>,
    ) -> Result<f64, String> {
        if self == Self::Inspected {
            return Ok(inspected);
        }
        let actual = probe()?;
        validate_media_duration(actual, false)?;
        verify_hls_coverage(job, actual)?;
        if self == Self::VerifyDuration
            && (actual - inspected).abs() > MEDIA_DURATION_TOLERANCE_SECONDS
        {
            return Err(
                "Durasi audio berubah setelah pemeriksaan. Periksa ulang URL sebelum transkripsi."
                    .into(),
            );
        }
        Ok(actual)
    }
}

fn youtube_video_id(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.path() == "/watch" {
        return parsed
            .query_pairs()
            .find(|(key, _)| key == "v")
            .map(|(_, value)| value.into_owned());
    }
    let path = parsed.path().trim_end_matches('/');
    if matches!(parsed.host_str(), Some("youtu.be" | "www.youtu.be")) {
        return path.strip_prefix('/').map(str::to_owned);
    }
    ["/live/", "/shorts/", "/embed/"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix).map(str::to_owned))
}

fn validate_youtube_download_metadata(
    raw: &str,
    url: &str,
    inspected: f64,
) -> Result<DownloadTiming, String> {
    let metadata: serde_json::Value = serde_json::from_str(raw)
        .map_err(|error| format!("Metadata download YouTube tidak valid: {error}"))?;
    let duration = crate::sources::inspected_duration(&metadata, url, || {
        Err("Durasi download YouTube tidak tersedia.".into())
    })?;
    let ended = matches!(
        metadata["live_status"].as_str(),
        Some("post_live" | "was_live")
    ) && metadata["is_live"].as_bool() == Some(false)
        && metadata["extractor_key"].as_str() == Some("Youtube")
        && crate::sources::is_youtube_url(url);
    // YouTube can revise its estimate between inspection and before_dl.
    // Only accept that change when the extractor confirms the same video.
    let identity = youtube_video_id(url).zip(metadata["id"].as_str().filter(|id| !id.is_empty()));
    if identity
        .as_ref()
        .is_some_and(|(expected, id)| expected != id)
    {
        return Err("Id video YouTube berubah setelah pemeriksaan. Periksa ulang URL.".into());
    }
    if !ended || identity.is_none() {
        download_needs_duration_probe(&duration.to_string(), inspected)?;
    }
    Ok(if ended {
        DownloadTiming::YouTubeReplay
    } else {
        DownloadTiming::Inspected
    })
}

// Four completed all benchmark runs on a 910-fragment replay. Eight and
// sixteen failed repeatedly, including after refreshing the manifest.
const YOUTUBE_FRAGMENTS: &str = "4";

fn configure_audio_format(command: &mut Command, url: &str, selector: &str) {
    command.args(["-f", selector]);
    if url::Url::parse(url).is_ok_and(|url| {
        url.host_str()
            .is_some_and(|host| crate::sources::host_matches(host, "vk.com"))
    }) {
        // VK also offers standalone AAC files. The HLS demuxer can merge
        // adjacent byte ranges yet emit only the first fMP4 fragment.
        command.args([
            "--format-sort",
            "lang,quality,channels,acodec,abr,asr,proto",
        ]);
    }
}

fn youtube_audio_format<'a>(
    url: &str,
    inspected: Option<&'a crate::sources::YouTubeAudio>,
) -> &'a str {
    inspected
        .filter(|audio| {
            crate::sources::is_youtube_url(url)
                && youtube_video_id(url).as_deref() == Some(audio.id.as_str())
        })
        .map_or(crate::sources::AUDIO_FORMAT, |audio| {
            audio.selector.as_str()
        })
}

fn run_download(
    context: &JobContext,
    request: &TranscriptRequest,
    job_dir: &Path,
) -> Result<(PathBuf, DownloadTiming), String> {
    let yt_dlp = tool_path(context.app, "yt-dlp")?;
    let cookie_jar = CookieJar::prepare(
        context.app,
        request.cookies_path.as_deref(),
        context.cancelled,
    )
    .map_err(|error| {
        if request.cookies_path.is_some() && !crate::io_cancel::is_cancellation_error(&error) {
            format!("media_source_cookie_file:{error}")
        } else {
            error
        }
    })?;
    let url = crate::sources::resolve_media_url(&request.url, &cookie_jar, context.cancelled)?;
    let probe_eligible = crate::sources::supports_duration_probe(&url);
    let youtube = crate::sources::is_youtube_url(&url);
    let mut youtube_metadata_seen = false;
    let mut downloaded_file: Option<String> = None;
    let mut known_download_total = None;
    // Fail closed if the marker is absent. A known extractor duration keeps
    // the existing long-VOD path, without an extra full decode under 10 seconds.
    let mut timing = if probe_eligible {
        DownloadTiming::VerifyDuration
    } else {
        DownloadTiming::Inspected
    };
    let mut command = Command::new(&yt_dlp);
    if youtube {
        let state = context.app.state::<crate::state::AppState>();
        let inspected = state
            .youtube_audio
            .lock()
            .map_err(|_| "Pilihan audio YouTube terkunci.")?;
        configure_audio_format(
            &mut command,
            &url,
            youtube_audio_format(&url, inspected.as_ref()),
        );
        command.args(["--concurrent-fragments", YOUTUBE_FRAGMENTS]);
    } else {
        configure_audio_format(&mut command, &url, crate::sources::AUDIO_FORMAT);
    }
    // Any extractor can switch representations between attempts.
    // Never append a different representation to an existing .part file.
    let template = job_dir.join("source.%(protocol)s.%(format_id)s.%(language)s.%(ext)s");
    let existing_bytes = largest_download_file_bytes(job_dir)?;
    let transfer_budget = context
        .storage
        .remaining()?
        .saturating_sub(pcm_wav_bytes(request.duration))
        .saturating_add(existing_bytes)
        .min(MAX_MEDIA_DOWNLOAD_BYTES_VALUE);
    if transfer_budget == 0 {
        context
            .storage
            .check_growth(pcm_wav_bytes(request.duration).saturating_add(1))?;
    }
    let transfer_limit = transfer_budget.to_string();
    process::hide_console(&mut command);
    crate::sources::configure_yt_dlp_ffmpeg(&mut command, &tool_path(context.app, "ffmpeg")?);
    command
        .args(crate::sources::YT_DLP_EXTRACTOR_ARGS)
        .args(["--continue", "--part", "--no-playlist", "--match-filter"])
        .arg(crate::sources::download_media_filter(&url))
        .args([
            "--max-filesize",
            &transfer_limit,
            "--newline",
            "--quiet",
            "--progress",
            "--no-simulate",
            "--print",
            DOWNLOADED_FILE_TEMPLATE,
            "--progress-template",
            "download:WT_PROGRESS=%(progress._percent|NA)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s",
            "-o",
        ])
        .arg(&template)
        .args(source_js_runtime_args(&url, &yt_dlp, context.active_pid, context.cancelled)?)
        .args(cookie_jar.args())
        .args(if youtube {
            vec!["--no-simulate", "--print", YOUTUBE_DOWNLOAD_METADATA_TEMPLATE]
        } else if probe_eligible {
            vec!["--no-simulate", "--print", "before_dl:WT_SOURCE_DURATION=%(duration|NA)s"]
        } else { vec![] })
        .args(crate::sources::media_url_args(&url))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());

    let mut last_disk_check = Instant::now() - DISK_CHECK_INTERVAL;
    let mut reported_downloaded_bytes = None;
    let mut displayed_percent = 0.0;
    let mut last_progress_event = None;
    let transfer = run_media_command(
        context,
        &mut command,
        process::OutputStream::Stdout,
        PROCESS_INACTIVITY_TIMEOUT,
        None,
        Some((job_dir, transfer_budget, existing_bytes)),
        |line| {
            let mut advance = None;
            if let Some(raw) = line.strip_prefix(DOWNLOADED_FILE_MARKER) {
                let path = serde_json::from_str::<String>(raw)
                    .map_err(|e| format!("Path hasil download tidak valid: {e}"))?;
                if downloaded_file.replace(path).is_some() {
                    return Err("yt-dlp melaporkan lebih dari satu file hasil download.".into());
                }
            }
            if youtube {
                if let Some(raw) = line.strip_prefix("WT_YOUTUBE_METADATA=") {
                    timing = validate_youtube_download_metadata(raw, &url, request.duration)?;
                    youtube_metadata_seen = true;
                }
            }
            if probe_eligible {
                if let Some(value) = line.strip_prefix("WT_SOURCE_DURATION=") {
                    timing = if download_needs_duration_probe(value, request.duration)? {
                        DownloadTiming::VerifyDuration
                    } else {
                        DownloadTiming::Inspected
                    };
                }
            }
            if let Some(progress) = parse_download_progress(line) {
                let downloaded_bytes = progress.downloaded_bytes;
                reported_downloaded_bytes = downloaded_bytes.or(reported_downloaded_bytes);
                let exact_total = progress.exact_total;
                if [downloaded_bytes, exact_total]
                    .into_iter()
                    .flatten()
                    .any(|bytes| bytes > transfer_budget)
                {
                    return Err("storage_quota_exceeded:Download melebihi kapasitas yang tersedia untuk job.".into());
                }
                known_download_total = exact_total.or(known_download_total);
                // yt-dlp subtracts the resume offset when calculating speed.
                // downloaded_bytes includes cached bytes and cannot be used
                // as the numerator of this invocation's transfer rate.
                advance = downloaded_bytes
                    .map(MediaAdvance::Bytes)
                    .or_else(|| progress.percent.map(MediaAdvance::Position));
                displayed_percent = progress.percent.unwrap_or(displayed_percent);
                context.emit_media_progress(
                    ProgressUpdate {
                        stage: "downloading",
                        message_code: "downloading_audio",
                        percent: displayed_percent,
                        message: "Mengunduh audio sumber…".into(),
                        backend: None,
                        downloaded_bytes,
                        total_bytes: exact_total.or(progress.estimated_total),
                        network_bytes_per_second: progress.bytes_per_second,
                    },
                    &mut last_progress_event,
                );
            }
            if last_disk_check.elapsed() >= DISK_CHECK_INTERVAL {
                let written = reported_downloaded_bytes.unwrap_or(existing_bytes);
                resources::require_disk(
                    job_dir,
                    remaining_disk_reservation(
                        written,
                        known_download_total
                            .unwrap_or(written)
                            .min(MAX_MEDIA_DOWNLOAD_BYTES_VALUE),
                        pcm_wav_bytes(request.duration),
                    ),
                    "download dan konversi media",
                )?;
                last_disk_check = Instant::now();
            }
            Ok(advance)
        },
    );
    let transfer =
        verify_external_growth(context, transfer, || history::cleanup_source_audio(job_dir));
    if largest_download_file_bytes(job_dir)? > transfer_budget {
        history::cleanup_source_audio(job_dir).map_err(|error| {
            format!("storage_quota_exceeded:Download melebihi kapasitas job. Pembersihan belum selesai: {error}")
        })?;
        crate::io_cancel::check(context.cancelled)?;
        return Err("storage_quota_exceeded:Download melebihi kapasitas job.".into());
    }
    let (status, stderr) = transfer?;
    if !status.success() {
        return Err(process_failed(context.cancelled, stderr, "Download"));
    }
    if youtube && !youtube_metadata_seen {
        return Err("Metadata download YouTube tidak ditemukan; audio belum dapat diverifikasi. Periksa ulang URL.".into());
    }

    let source = verified_download_path(
        job_dir,
        downloaded_file
            .as_deref()
            .ok_or("yt-dlp selesai tanpa melaporkan file audio sumber.")?,
        transfer_budget,
    )
    .inspect_err(|_| {
        if let Err(error) = history::cleanup_source_audio(job_dir) {
            eprintln!("Gagal membersihkan hasil download yang tidak valid: {error}");
        }
    })?;
    Ok((source, timing))
}

struct DownloadProgress {
    percent: Option<f64>,
    downloaded_bytes: Option<u64>,
    exact_total: Option<u64>,
    estimated_total: Option<u64>,
    bytes_per_second: Option<u64>,
}

fn parse_download_progress(line: &str) -> Option<DownloadProgress> {
    let mut fields = line.strip_prefix("WT_PROGRESS=")?.split('|');
    let progress = DownloadProgress {
        percent: fields
            .next()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| (0.0..=100.0).contains(value)),
        downloaded_bytes: fields.next()?.parse().ok(),
        exact_total: fields.next()?.parse().ok(),
        estimated_total: fields.next()?.parse().ok(),
        bytes_per_second: download_speed(fields.next()?),
    };
    fields.next().is_none().then_some(progress)
}

fn download_speed(raw: &str) -> Option<u64> {
    raw.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u64)
}

fn ffmpeg_command(ffmpeg: &Path, input: &Path, output: &Path, duration: f64) -> Command {
    ffmpeg_decode_command(ffmpeg, input, output, duration, false)
}

fn ffmpeg_decode_command(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    duration: f64,
    recovering: bool,
) -> Command {
    let mut command = Command::new(ffmpeg);
    crate::sources::local::configure_decode(&mut command, recovering);
    process::hide_console(&mut command);
    command.args([
        "-y",
        "-nostdin",
        "-nostats",
        "-loglevel",
        "error",
        "-progress",
        "pipe:1",
    ]);
    crate::sources::local::add_media_input(&mut command, input);
    command
        // Match the first audio stream inspected by the duration probe.
        .args(["-map", "0:a:0", "-t"])
        .arg(format!("{:.3}", ffmpeg_target_duration(duration)))
        // The WAV timeline is contiguous PCM. Derive its timestamps from
        // decoded samples so AAC priming/edit lists cannot rewind the muxer.
        .args(["-af", "asetpts=N/SR/TB,apad=whole_dur=1"])
        .args(["-vn", "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
        .arg(output)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    command
}

fn run_ffmpeg(
    context: &JobContext,
    input: &Path,
    output: &Path,
    duration: f64,
    allow_recovery: bool,
) -> Result<bool, String> {
    let ffmpeg = tool_path(context.app, "ffmpeg")?;
    let already_written = fs::metadata(output).map_or(0, |metadata| metadata.len());
    context.storage.check_growth(
        pcm_wav_bytes(ffmpeg_target_duration(duration))
            .saturating_add(4096)
            .saturating_sub(already_written),
    )?;
    for recovering in [false, true] {
        let mut command = if recovering {
            ffmpeg_decode_command(&ffmpeg, input, output, duration, true)
        } else {
            ffmpeg_command(&ffmpeg, input, output, duration)
        };
        let mut last_disk_check = Instant::now() - DISK_CHECK_INTERVAL;
        let mut last_progress_event = None;
        let conversion = run_media_command(
            context,
            &mut command,
            process::OutputStream::Stdout,
            PROCESS_INACTIVITY_TIMEOUT,
            None,
            None,
            |line| {
                let position = line
                    .strip_prefix("out_time_us=")
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .map(|value| value as f64);
                if let Some(microseconds) = position {
                    let seconds = microseconds / 1_000_000.0;
                    let percent = if duration > 0.0 {
                        seconds / duration * 100.0
                    } else {
                        0.0
                    };
                    context.emit_media_progress(
                        ProgressUpdate {
                            stage: "converting",
                            message_code: "converting_audio",
                            percent,
                            message: "Konversi ke PCM 16 kHz mono…".into(),
                            backend: None,
                            downloaded_bytes: None,
                            total_bytes: None,
                            network_bytes_per_second: None,
                        },
                        &mut last_progress_event,
                    );
                }
                if last_disk_check.elapsed() >= DISK_CHECK_INTERVAL {
                    let output_dir = output.parent().unwrap_or_else(|| Path::new("."));
                    let written = fs::metadata(output)
                        .map(|metadata| metadata.len())
                        .unwrap_or(0);
                    let maximum_wav = pcm_wav_bytes(duration);
                    if written > maximum_wav.saturating_add(4096) {
                        return Err(
                            "WAV hasil konversi melebihi batas durasi media yang diizinkan.".into(),
                        );
                    }
                    resources::require_disk(
                        output_dir,
                        remaining_disk_reservation(written, maximum_wav, 0),
                        "konversi media",
                    )?;
                    last_disk_check = Instant::now();
                }
                Ok(position.map(MediaAdvance::Position))
            },
        );
        let (status, stderr) = verify_external_growth(context, conversion, || {
            remove_file_if_present(output, "WAV yang belum selesai")
        })?;
        if !status.success() {
            if !recovering
                && allow_recovery
                && crate::sources::local::can_recover_mp3(input, &stderr)
            {
                crate::io_cancel::check(context.cancelled)?;
                continue;
            }
            return Err(process_failed(context.cancelled, stderr, "FFmpeg"));
        }
        return Ok(recovering);
    }
    unreachable!("both decode attempts return or fail")
}

const CAPABILITY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn write_probe_wav(path: &Path) -> Result<(), String> {
    const SAMPLE_RATE: u32 = 16_000;
    const CHANNELS: u16 = 1;
    const BITS_PER_SAMPLE: u16 = 16;
    const SAMPLE_COUNT: u32 = SAMPLE_RATE;
    let data_bytes = SAMPLE_COUNT * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8);
    let mut file =
        File::create(path).map_err(|e| format!("Gagal membuat input probe Vulkan: {e}"))?;
    file.write_all(b"RIFF")
        .and_then(|_| file.write_all(&(36 + data_bytes).to_le_bytes()))
        .and_then(|_| file.write_all(b"WAVEfmt "))
        .and_then(|_| file.write_all(&16u32.to_le_bytes()))
        .and_then(|_| file.write_all(&1u16.to_le_bytes()))
        .and_then(|_| file.write_all(&CHANNELS.to_le_bytes()))
        .and_then(|_| file.write_all(&SAMPLE_RATE.to_le_bytes()))
        .and_then(|_| {
            file.write_all(
                &(SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8)).to_le_bytes(),
            )
        })
        .and_then(|_| file.write_all(&(CHANNELS * (BITS_PER_SAMPLE / 8)).to_le_bytes()))
        .and_then(|_| file.write_all(&BITS_PER_SAMPLE.to_le_bytes()))
        .and_then(|_| file.write_all(b"data"))
        .and_then(|_| file.write_all(&data_bytes.to_le_bytes()))
        .and_then(|_| file.write_all(&vec![0u8; data_bytes as usize]))
        .map_err(|e| format!("Gagal menulis input probe Vulkan: {e}"))
}

fn probe_file_signature(engine: &Path, model: &Path) -> String {
    fn file_signature(path: &Path) -> String {
        let metadata = fs::metadata(path);
        let length = metadata.as_ref().map(|value| value.len()).unwrap_or(0);
        let modified = metadata
            .and_then(|value| value.modified())
            .ok()
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|value| format!("{}:{}", value.as_secs(), value.subsec_nanos()))
            .unwrap_or_else(|| "unknown".into());
        format!("{}:{length}:{modified}", path.display())
    }

    format!(
        "engine={}|model={}",
        file_signature(engine),
        file_signature(model)
    )
}

fn run_engine_probe(
    context: &JobContext,
    backend: &str,
    engine: &Path,
    model: &Path,
    device_index: Option<usize>,
    cuda_gpu: Option<&crate::system::GpuInfo>,
) -> Result<(), String> {
    let probe_dir =
        std::env::temp_dir().join(format!("whispertube-{backend}-probe-{}", Uuid::new_v4()));
    fs::create_dir_all(&probe_dir)
        .map_err(|e| format!("Gagal membuat folder probe {backend}: {e}"))?;
    let wav = probe_dir.join("silence.wav");
    let output = probe_dir.join("probe");
    let result = (|| -> Result<(), String> {
        write_probe_wav(&wav)?;
        let mut command = crate::paths::whisper_cli_command(engine);
        let probe_device_index = if backend == "cuda" {
            let gpu = cuda_gpu.ok_or("Capability probe CUDA tidak menerima perangkat NVIDIA.")?;
            configure_cuda_command(&mut command, gpu)?;
            Some(0)
        } else {
            device_index
        };
        if backend == "vulkan" {
            configure_vulkan_command(&mut command);
        }
        command
            .args(["-m"])
            .arg(model)
            .args(["-f"])
            .arg(&wav)
            // Keep -np off: the pinned CLI disables the whisper log callback
            // with that flag, including the GPU backend attestation we need.
            .args(["-l", "auto", "-t", "1", "-nt"]);
        if backend == "vulkan" {
            command.arg("-nfa");
        }
        if let Some(device_index) = probe_device_index {
            command.arg("-dev").arg(device_index.to_string());
        }
        command
            .args(["-of"])
            .arg(&output)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        let (status, stderr) = run_media_command(
            context,
            &mut command,
            process::OutputStream::Stderr,
            CAPABILITY_PROBE_TIMEOUT,
            Some(CAPABILITY_PROBE_TIMEOUT),
            None,
            |_| Ok(None),
        )?;
        if !status.success() {
            return Err(process_failed(
                context.cancelled,
                stderr,
                &format!("Capability probe {backend}"),
            ));
        }
        require_gpu_backend_attestation(&stderr, backend, probe_device_index)?;
        Ok(())
    })();
    if let Err(error) = fs::remove_dir_all(&probe_dir) {
        eprintln!("WhisperTube backend probe cleanup warning: {error}");
    }
    result
}

pub(crate) fn require_gpu_backend_attestation(
    stderr: &str,
    backend: &str,
    device_index: Option<usize>,
) -> Result<(), String> {
    let backend = backend.to_ascii_lowercase();
    let backend_prefix = if backend == "metal" { "mtl" } else { &backend };
    let expected_device = device_index.map(|index| format!("{backend_prefix}{index}"));
    let backend_name = stderr.lines().find_map(|line| {
        let (_, suffix) = line.split_once("whisper_backend_init_gpu: using ")?;
        let (name, _) = suffix.split_once(" backend")?;
        let name = name.trim();
        let normalized = name.to_ascii_lowercase();
        let matches_requested = expected_device.as_deref().map_or_else(
            || normalized.starts_with(backend_prefix),
            |expected| normalized == expected,
        );
        matches_requested.then(|| name.to_string())
    });
    let Some(backend_name) = backend_name else {
        return Err(format!(
            "Whisper {backend} selesai tanpa konfirmasi bahwa backend GPU {backend} dipakai."
        ));
    };
    if stderr.to_ascii_lowercase().contains(&format!(
        "failed to initialize {} backend",
        backend_name.to_ascii_lowercase()
    )) {
        return Err(format!(
            "Whisper {backend} gagal menginisialisasi perangkat GPU {backend_name}."
        ));
    }
    Ok(())
}

fn ensure_cuda_probe(
    context: &JobContext,
    engine: &Path,
    model: &Path,
    runtime: &crate::runtime_snapshot::RuntimeSnapshot,
    gpu: &crate::system::GpuInfo,
    driver: &str,
) -> Result<(), String> {
    let probe = || run_engine_probe(context, "cuda", engine, model, None, Some(gpu));
    match (runtime.probe_fingerprint(), gpu.uuid.as_deref()) {
        (Some(files), Some(uuid)) => {
            let signature = format!(
                "{files}|{}|{uuid}|{driver}",
                probe_file_signature(engine, model)
            );
            run_cached_probe(context.capability_probe, signature, probe)
        }
        _ => probe(),
    }
}

fn run_cached_probe<F>(
    cache: &Arc<Mutex<HashSet<String>>>,
    signature: String,
    probe: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    if cache
        .lock()
        .map_err(|_| "Cache capability probe terkunci")?
        .contains(&signature)
    {
        return Ok(());
    }

    let result = probe();
    if result.is_ok() {
        let mut cache = cache
            .lock()
            .map_err(|_| "Cache capability probe terkunci")?;
        const MAX_CACHED_PROBES: usize = 64;
        if cache.len() >= MAX_CACHED_PROBES {
            cache.clear();
        }
        cache.insert(signature);
    }
    result
}

fn requested_device_index(
    requested_device_id: Option<&str>,
    backend: &str,
) -> Result<Option<usize>, String> {
    let Some(requested_device_id) = requested_device_id else {
        return Ok(None);
    };
    if requested_device_id == backend {
        return Ok(None);
    }
    let prefix = format!("{backend}:");
    let value = requested_device_id.strip_prefix(&prefix).ok_or_else(|| {
        format!("Target compute {requested_device_id} tidak cocok dengan backend {backend}.")
    })?;
    value
        .parse::<usize>()
        .map(Some)
        .map_err(|_| format!("Index device compute tidak valid: {requested_device_id}."))
}

fn requested_cuda_gpu(
    devices: Vec<crate::system::GpuInfo>,
    device_index: Option<usize>,
) -> Result<crate::system::GpuInfo, String> {
    let mut devices = devices.into_iter();
    match device_index {
        Some(index) => devices
            .find(|gpu| gpu.device_index == Some(index))
            .ok_or_else(|| format!("NVIDIA device {index} tidak lagi terdeteksi.")),
        None => devices
            .next()
            .ok_or_else(|| "NVIDIA GPU/driver tidak terdeteksi.".into()),
    }
}

fn preflight_cuda_vram(
    request: &TranscriptRequest,
    cancelled: &AtomicBool,
    inventory: impl FnOnce() -> Vec<crate::system::GpuInfo>,
) -> Result<(), String> {
    if request.backend != "cuda" {
        return Ok(());
    }
    let index = requested_device_index(request.compute_device_id.as_deref(), "cuda")?;
    crate::io_cancel::check(cancelled)?;
    let devices = inventory();
    crate::io_cancel::check(cancelled)?;
    let gpu = requested_cuda_gpu(devices, index)?;
    models::ensure_vram_available(&request.model_id, gpu.available_memory_mb())
}

fn vulkan_device_indices(devices: &[ComputeDeviceInfo]) -> Vec<usize> {
    let mut indexed = devices
        .iter()
        .filter_map(|device| device.device_index.map(|index| (device.integrated, index)))
        .collect::<Vec<_>>();
    indexed.sort_by_key(|(integrated, _)| *integrated);

    indexed
        .into_iter()
        .map(|(_, index)| index)
        .collect::<Vec<_>>()
}

fn ensure_vulkan_host_memory(
    devices: &[ComputeDeviceInfo],
    model_id: &str,
    wav: &Path,
    device_index: usize,
) -> Result<(), String> {
    let Some(device) = devices
        .iter()
        .find(|device| device.device_index == Some(device_index))
    else {
        return Err(format!("Device Vulkan {device_index} tidak lagi tersedia."));
    };

    // Vulkan does not expose a portable, trustworthy VRAM budget through the
    // whisper.cpp device listing. UMA/iGPU devices share system RAM, so apply
    // a conservative host-memory guard instead of inventing dedicated VRAM.
    if device.integrated {
        let spec = models::model_spec(model_id)?;
        let wav_bytes = fs::metadata(wav)
            .map_err(|error| format!("Gagal membaca ukuran audio untuk guard Vulkan: {error}"))?
            .len();
        let required = spec
            .vram_required_mb
            .saturating_mul(1024 * 1024)
            .saturating_add(wav_bytes.saturating_mul(2))
            .saturating_add(512 * 1024 * 1024);
        resources::require_memory(required, "inference Vulkan pada GPU shared-memory")?;
    }
    Ok(())
}

fn probe_vulkan_devices(
    context: &JobContext,
    engine: &Path,
    model: &Path,
    model_id: &str,
    wav: &Path,
    devices: &[ComputeDeviceInfo],
    requested_index: Option<usize>,
) -> Result<usize, String> {
    let device_indices = requested_index
        .map(|index| vec![index])
        .unwrap_or_else(|| vulkan_device_indices(devices));
    if device_indices.is_empty() {
        return Err("Tidak ada device Vulkan nyata yang lolos enumerasi.".into());
    }
    let mut errors = Vec::new();
    for device_index in &device_indices {
        crate::io_cancel::check(context.cancelled)?;
        if let Err(error) = ensure_vulkan_host_memory(devices, model_id, wav, *device_index) {
            errors.push(format!("device {device_index}: {error}"));
            continue;
        }
        // GPU driver identity is not available reliably across Vulkan hosts.
        // The chosen device remains cached in the verified job runtime.
        match run_engine_probe(context, "vulkan", engine, model, Some(*device_index), None) {
            Ok(()) => return Ok(*device_index),
            Err(error) => errors.push(format!("device {device_index}: {error}")),
        }
    }
    Err(errors.join("; "))
}

fn run_cuda_probe_with_vram_guard<F>(
    model_id: &str,
    gpu: &crate::system::GpuInfo,
    probe: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    models::ensure_vram_available(model_id, gpu.available_memory_mb())?;
    probe()
}

type BackendSelection = (String, PathBuf, Option<String>, Option<usize>);
type RejectedDevices = HashSet<(String, Option<usize>)>;

fn try_cuda_devices<T>(
    devices: &[crate::system::GpuInfo],
    mut attempt: impl FnMut(&crate::system::GpuInfo) -> Result<T, String>,
    mut is_cancelled: impl FnMut() -> bool,
    failures: &mut Vec<String>,
) -> Result<Option<T>, String> {
    for gpu in devices {
        if is_cancelled() {
            return Err("Transkripsi dibatalkan.".into());
        }
        match attempt(gpu) {
            Ok(selection) => return Ok(Some(selection)),
            Err(error) if is_cancelled() => return Err(error),
            Err(error) => failures.push(format!(
                "cuda:{} ({}): {error}",
                gpu.device_index
                    .map(|index| index.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                gpu.name
            )),
        }
    }
    Ok(None)
}

struct ResolvedEngine {
    selection: BackendSelection,
    runtime: crate::runtime_snapshot::RuntimeSnapshot,
    cuda_uuid: Option<String>,
}

fn resolve_engine(
    resolved: &mut Option<ResolvedEngine>,
    cancelled: &AtomicBool,
    choose: impl FnOnce() -> Result<ResolvedEngine, String>,
) -> Result<BackendSelection, String> {
    match resolved {
        Some(selection) => {
            selection.runtime.validate(cancelled)?;
            Ok(selection.selection.clone())
        }
        None => {
            let selection = choose()?;
            // Selection may run a probe after capturing the runtime snapshot.
            // Revalidate before the first inference, as for subsequent chunks.
            selection.runtime.validate(cancelled)?;
            let tuple = selection.selection.clone();
            *resolved = Some(selection);
            Ok(tuple)
        }
    }
}

fn choose_backend(
    context: &JobContext,
    requested: &str,
    requested_device_id: Option<&str>,
    model: &Path,
    wav: &Path,
    model_id: &str,
    rejected: &RejectedDevices,
) -> Result<ResolvedEngine, String> {
    let app = context.app;
    match requested {
        "cpu" => {
            let (cpu, runtime) = crate::paths::engine_with_snapshot(app, "cpu", context.cancelled)?;
            if !is_regular_file(&cpu) {
                Err("CPU whisper engine belum terpasang.".into())
            } else {
                Ok(ResolvedEngine {
                    selection: ("cpu".into(), cpu, None, None),
                    cuda_uuid: None,
                    runtime,
                })
            }
        }
        "cuda" => {
            if !cfg!(all(target_os = "windows", target_arch = "x86_64")) {
                return Err("CUDA hanya tersedia pada build Windows yang didukung.".into());
            }
            let (devices, driver) = crate::system::cuda_inventory(Some(context.cancelled));
            crate::io_cancel::check(context.cancelled)?;
            if devices.is_empty() {
                return Err("CUDA tidak melihat perangkat NVIDIA yang dapat dipetakan. Periksa visibilitas GPU dan driver.".into());
            }
            let driver = driver.filter(|driver| cuda_driver_is_compatible(driver))
                .ok_or("Driver NVIDIA yang kompatibel tidak dapat diverifikasi. Perbarui driver untuk memakai CUDA.")?;
            let gpu = requested_cuda_gpu(
                devices,
                requested_device_index(requested_device_id, "cuda")?,
            )?;
            let device_index = gpu.device_index.ok_or_else(|| {
                format!(
                    "NVIDIA device {} tidak memiliki indeks perangkat.",
                    gpu.name
                )
            })?;
            let (cuda, runtime) =
                crate::paths::engine_with_snapshot(app, "cuda", context.cancelled)?;
            run_cuda_probe_with_vram_guard(model_id, &gpu, || {
                ensure_cuda_probe(context, &cuda, model, &runtime, &gpu, &driver)
            })?;
            Ok(ResolvedEngine {
                selection: ("cuda".into(), cuda, None, Some(device_index)),
                cuda_uuid: gpu.uuid,
                runtime,
            })
        }
        "metal" => {
            let (metal, runtime) =
                crate::paths::engine_with_snapshot(app, "metal", context.cancelled)?;
            if !cfg!(target_os = "macos") {
                Err("Apple Metal hanya tersedia di macOS.".into())
            } else if !is_regular_file(&metal) {
                Err("Metal engine belum terpasang. Install Apple Metal dari Settings terlebih dahulu.".into())
            } else {
                run_engine_probe(context, "metal", &metal, model, None, None)?;
                Ok(ResolvedEngine {
                    selection: ("metal".into(), metal, None, None),
                    cuda_uuid: None,
                    runtime,
                })
            }
        }
        "vulkan" => {
            if !cfg!(any(target_os = "windows", target_os = "linux")) {
                return Err("Vulkan accelerator saat ini tersedia di Windows/Linux.".into());
            }
            let (vulkan, runtime) =
                crate::paths::engine_with_snapshot(app, "vulkan", context.cancelled)?;
            if !is_regular_file(&vulkan) {
                Err(
                    "Vulkan engine belum terpasang. Install Vulkan dari Settings terlebih dahulu."
                        .into(),
                )
            } else {
                let requested_device_index = requested_device_index(requested_device_id, "vulkan")?;
                let mut devices = crate::system::detect_vulkan_devices_from_engine(
                    &vulkan,
                    Some(context.cancelled),
                )?;
                devices
                    .retain(|device| !rejected.contains(&("vulkan".into(), device.device_index)));
                let device_index = probe_vulkan_devices(
                    context,
                    &vulkan,
                    model,
                    model_id,
                    wav,
                    &devices,
                    requested_device_index,
                )
                .map_err(|error| {
                    if crate::io_cancel::is_cancellation_error(&error) {
                        error
                    } else {
                        format!("Vulkan dipilih tetapi capability probe gagal: {error}")
                    }
                })?;
                Ok(ResolvedEngine {
                    selection: ("vulkan".into(), vulkan, None, Some(device_index)),
                    cuda_uuid: None,
                    runtime,
                })
            }
        }
        "auto" => {
            let (mut cuda_devices, driver) =
                if cfg!(all(target_os = "windows", target_arch = "x86_64"))
                    && crate::paths::engine_candidate_exists(app, "cuda")
                {
                    crate::system::cuda_inventory(Some(context.cancelled))
                } else {
                    (Vec::new(), None)
                };
            cuda_devices.retain(|device| !rejected.contains(&("cuda".into(), device.device_index)));
            let nvidia = !cuda_devices.is_empty();
            let mut candidates = Vec::new();
            if cfg!(all(target_os = "windows", target_arch = "x86_64"))
                && nvidia
                && driver.as_deref().is_some_and(cuda_driver_is_compatible)
            {
                candidates.push("cuda");
            }
            if cfg!(target_os = "macos") && !rejected.contains(&("metal".into(), None)) {
                candidates.push("metal");
            }
            if cfg!(any(target_os = "windows", target_os = "linux"))
                && crate::paths::engine_candidate_exists(app, "vulkan")
            {
                candidates.push("vulkan");
            }
            candidates.push("cpu");
            let mut failures = Vec::new();
            for backend in candidates {
                if context.is_cancelled() {
                    return Err("Transkripsi dibatalkan.".into());
                }
                if backend == "cuda" {
                    let driver = driver
                        .as_deref()
                        .ok_or("Versi driver NVIDIA tidak tersedia.")?;
                    let (engine, runtime) =
                        match crate::paths::engine_with_snapshot(app, "cuda", context.cancelled) {
                            Ok(runtime) => runtime,
                            Err(error) => {
                                crate::io_cancel::check(context.cancelled)?;
                                failures.push(format!("CUDA: {error}"));
                                continue;
                            }
                        };
                    let selection = try_cuda_devices(
                        &cuda_devices,
                        |gpu| {
                            let device_index = gpu.device_index.ok_or_else(|| {
                                format!(
                                    "NVIDIA device {} tidak memiliki indeks perangkat.",
                                    gpu.name
                                )
                            })?;
                            runtime.validate(context.cancelled)?;
                            run_cuda_probe_with_vram_guard(model_id, gpu, || {
                                ensure_cuda_probe(context, &engine, model, &runtime, gpu, driver)
                            })?;
                            Ok((device_index, gpu.uuid.clone()))
                        },
                        || context.is_cancelled(),
                        &mut failures,
                    )?;
                    if let Some((device_index, cuda_uuid)) = selection {
                        let message = (!failures.is_empty())
                            .then(|| format!("Auto beralih ke {backend}: {}", failures.join("; ")));
                        return Ok(ResolvedEngine {
                            selection: (backend.into(), engine, message, Some(device_index)),
                            cuda_uuid,
                            runtime,
                        });
                    }
                    continue;
                }
                // Resolve and hash only the candidate we are about to use.
                // Explicit selection keeps its normal integrity/VRAM/probe guards.
                match choose_backend(context, backend, None, model, wav, model_id, rejected) {
                    Ok(mut selection) => {
                        let backend = &selection.selection.0;
                        let message = (!failures.is_empty())
                            .then(|| format!("Auto beralih ke {backend}: {}", failures.join("; ")));
                        selection.selection.2 = message;
                        return Ok(selection);
                    }
                    Err(error) if context.is_cancelled() => return Err(error),
                    Err(error) => failures.push(format!("{backend}: {error}")),
                }
            }
            Err(format!(
                "Tidak ada whisper engine yang siap digunakan: {}",
                failures.join("; ")
            ))
        }
        _ => Err("Compute backend tidak dikenal.".into()),
    }
}

#[derive(Default)]
struct WhisperEngines {
    selected: Option<ResolvedEngine>,
    rejected: RejectedDevices,
}

enum InferenceAttemptError {
    Backend(String),
    Job(String),
}

impl From<String> for InferenceAttemptError {
    fn from(error: String) -> Self {
        Self::Job(error)
    }
}

impl From<&str> for InferenceAttemptError {
    fn from(error: &str) -> Self {
        Self::Job(error.to_owned())
    }
}

fn run_whisper(
    context: &JobContext,
    wav: &Path,
    output_prefix: &Path,
    model: &Path,
    config: WhisperConfig<'_>,
    engines: &mut WhisperEngines,
) -> Result<String, String> {
    try_whisper_backends(
        engines,
        config.backend,
        context.cancelled,
        |rejected| {
            let outcome = choose_backend(
                context,
                config.backend,
                config.compute_device_id,
                model,
                wav,
                config.model_id,
                rejected,
            );
            crate::io_cancel::check(context.cancelled)?;
            outcome
        },
        |selection, cuda_uuid, fallback| {
            if let Some(message) = fallback {
                context.emit(ProgressUpdate {
                    stage: "transcribing",
                    message_code: "backend_fallback",
                    percent: 0.0,
                    message,
                    backend: Some(&selection.0),
                    downloaded_bytes: None,
                    total_bytes: None,
                    network_bytes_per_second: None,
                });
            }
            // A failed GPU can leave output which the next attempt cannot claim.
            remove_file_if_present(
                &output_prefix.with_extension("json"),
                "output potongan Whisper",
            )?;
            run_whisper_attempt(
                context,
                wav,
                output_prefix,
                model,
                &config,
                selection,
                cuda_uuid,
            )
        },
    )
}

fn try_whisper_backends(
    engines: &mut WhisperEngines,
    requested: &str,
    cancelled: &AtomicBool,
    mut choose: impl FnMut(&RejectedDevices) -> Result<ResolvedEngine, String>,
    mut attempt: impl FnMut(
        &BackendSelection,
        Option<&str>,
        Option<String>,
    ) -> Result<(), InferenceAttemptError>,
) -> Result<String, String> {
    let mut failures = Vec::new();
    loop {
        crate::io_cancel::check(cancelled)?;
        let selection = resolve_engine(&mut engines.selected, cancelled, || {
            choose(&engines.rejected)
        })
        .map_err(|error| combine_failures(&failures, error))?;
        let (backend, _, preflight_message, device_index) = &selection;
        let fallback = if failures.is_empty() {
            preflight_message.clone()
        } else {
            let detail = failures.join("; ");
            Some(match preflight_message {
                Some(message) => format!("{message}; {detail}"),
                None => format!("Auto beralih ke {backend}: {detail}"),
            })
        };
        let cuda_uuid = engines
            .selected
            .as_ref()
            .and_then(|engine| engine.cuda_uuid.as_deref());
        match attempt(&selection, cuda_uuid, fallback) {
            Ok(()) => {
                if let Some(resolved) = engines.selected.as_mut() {
                    resolved.selection.2 = None;
                }
                return Ok(backend.clone());
            }
            Err(InferenceAttemptError::Backend(error))
                if requested == "auto" && backend != "cpu" =>
            {
                crate::io_cancel::check(cancelled)?;
                let key = (backend.clone(), *device_index);
                if !engines.rejected.insert(key) {
                    return Err(combine_failures(&failures, error));
                }
                failures.push(format!("{backend}: {error}"));
                engines.selected = None;
            }
            Err(InferenceAttemptError::Backend(error) | InferenceAttemptError::Job(error)) => {
                return Err(combine_failures(&failures, error));
            }
        }
    }
}

fn combine_failures(failures: &[String], error: String) -> String {
    if failures.is_empty() || crate::io_cancel::is_cancellation_error(&error) {
        error
    } else {
        format!("{}; {error}", failures.join("; "))
    }
}

fn gpu_execution_failure(exit_code: Option<i32>, stderr: &str, backend: &str) -> bool {
    if backend == "cpu" {
        return false;
    }
    let stderr = stderr.to_ascii_lowercase();
    // The pinned CLI writes these status messages to stderr. Their paths can
    // contain the same words as either a filesystem or a GPU error.
    let mut diagnostics = stderr.lines().filter(|line| {
        ![
            "whisper_init_from_file_with_params_no_state: loading model from ",
            "main: processing ",
            "output_json: saving output to ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
    });
    if diagnostics.clone().any(|line| {
        [
            "no space left",
            "disk full",
            "permission denied",
            "failed to open",
            "failed to read",
        ]
        .iter()
        .any(|pattern| line.contains(pattern))
    }) {
        return false;
    }
    // Unix signals and Windows exception status codes indicate that the
    // selected native engine died without returning a normal CLI error.
    if exit_code.is_none_or(|code| code <= -0x10000) {
        return true;
    }
    diagnostics.any(|line| {
        let gpu_related = ["cuda", "vulkan", "metal", "mtl", "gpu"]
            .iter()
            .any(|name| line.contains(name));
        gpu_related
            && [
                "error",
                "failed",
                "out of memory",
                "device lost",
                "no gpu found",
            ]
            .iter()
            .any(|failure| line.contains(failure))
    })
}

fn run_whisper_attempt(
    context: &JobContext,
    wav: &Path,
    output_prefix: &Path,
    model: &Path,
    config: &WhisperConfig<'_>,
    selection: &BackendSelection,
    cuda_uuid: Option<&str>,
) -> Result<(), InferenceAttemptError> {
    let (resolved_backend, engine, _, device_index) = selection;
    let resolved_backend = resolved_backend.as_str();
    let device_index = *device_index;
    let mut usage_device_index = device_index;
    let mut selected_cuda_gpu = None;
    if resolved_backend == "cuda" {
        let gpu = match device_index {
            Some(index) => detect_nvidia_device(index, Some(context.cancelled))
                .ok_or_else(|| {
                    format!(
                    "NVIDIA device {index} tidak lagi terdeteksi. Pilih CPU atau periksa driver."
                )
                })
                .map_err(InferenceAttemptError::Backend)?,
            None => detect_nvidia(Some(context.cancelled))
                .ok_or_else(|| {
                    "NVIDIA GPU tidak lagi terdeteksi. Pilih CPU atau periksa driver.".to_string()
                })
                .map_err(InferenceAttemptError::Backend)?,
        };
        if cuda_uuid.is_some() && gpu.uuid.as_deref() != cuda_uuid {
            return Err(InferenceAttemptError::Backend(
                "Perangkat NVIDIA pada indeks terpilih berubah setelah capability probe.".into(),
            ));
        }
        models::ensure_vram_available(config.model_id, gpu.available_memory_mb())
            .map_err(InferenceAttemptError::Backend)?;
        usage_device_index = gpu.device_index;
        selected_cuda_gpu = Some(gpu);
    }
    context
        .usage
        .set_target(resolved_backend, usage_device_index);
    let available_threads = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4);
    let threads = whisper_thread_count(available_threads, resolved_backend);
    let mut command = crate::paths::whisper_cli_command(engine);
    command
        .args(["-m"])
        .arg(model)
        .args(["-f"])
        .arg(wav)
        .args(["-l", config.language, "-t"])
        .arg(threads.to_string())
        .args(["-pp", "-oj", "-of"])
        .arg(output_prefix)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    if resolved_backend == "cpu" {
        command.arg("-ng");
    } else if resolved_backend == "cuda" {
        let gpu = selected_cuda_gpu
            .as_ref()
            .ok_or_else(|| "CUDA tidak memiliki perangkat NVIDIA terpilih.".to_string())?;
        configure_cuda_command(&mut command, gpu).map_err(InferenceAttemptError::Backend)?;
        command.arg("-dev").arg("0");
    } else if resolved_backend == "vulkan" {
        configure_vulkan_command(&mut command);
        // Keep the actual job on the same conservative Vulkan path as the
        // capability probe. Some AMD drivers are unstable with flash-attn.
        command.arg("-nfa");
        if let Some(device_index) = device_index {
            command.arg("-dev").arg(device_index.to_string());
        }
    }
    static PROGRESS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"progress\s*=\s*([0-9]+)%").unwrap());
    let mut last_progress_event = None;
    let inference = run_media_command(
        context,
        &mut command,
        process::OutputStream::Stderr,
        whisper_inactivity_timeout(resolved_backend),
        None,
        None,
        |line| {
            if let Some(caps) = PROGRESS_RE.captures(line) {
                if let Ok(percent) = caps[1].parse::<f64>() {
                    context.emit_media_progress(
                        ProgressUpdate {
                            stage: "transcribing",
                            message_code: "whisper_via",
                            percent,
                            message: format!(
                                "Whisper sedang bekerja via {}…",
                                resolved_backend.to_uppercase()
                            ),
                            backend: Some(resolved_backend),
                            downloaded_bytes: None,
                            total_bytes: None,
                            network_bytes_per_second: None,
                        },
                        &mut last_progress_event,
                    );
                    return Ok(Some(MediaAdvance::Position(percent)));
                }
            }
            Ok(None)
        },
    );
    let (status, stderr) = verify_external_growth(context, inference, || {
        remove_file_if_present(
            &output_prefix.with_extension("json"),
            "output Whisper sementara",
        )
    })
    .map_err(|error| match error {
        MediaCommandError::Stalled(message)
            if resolved_backend != "cpu" && !context.is_cancelled() =>
        {
            InferenceAttemptError::Backend(message)
        }
        other => InferenceAttemptError::Job(other.into()),
    })?;
    if !status.success() {
        let retry = !context.is_cancelled()
            && gpu_execution_failure(status.code(), &stderr, resolved_backend);
        let error = process_failed(context.cancelled, stderr, "Whisper");
        return Err(if retry {
            InferenceAttemptError::Backend(error)
        } else {
            InferenceAttemptError::Job(error)
        });
    }
    if resolved_backend != "cpu" {
        let engine_device_index = if resolved_backend == "cuda" {
            Some(0)
        } else {
            device_index
        };
        require_gpu_backend_attestation(&stderr, resolved_backend, engine_device_index)
            .map_err(InferenceAttemptError::Backend)?;
    }
    Ok(())
}

#[derive(Default)]
struct QwenCompute {
    cuda: Option<ResolvedEngine>,
    cuda_capabilities: HashMap<String, (u32, u32)>,
    cuda_unavailable: bool,
    cpu_after_failure: bool,
    previous_backend: Option<&'static str>,
}

impl QwenCompute {
    fn run_with_cpu_retry<T>(
        &mut self,
        requested: &str,
        backend: &'static str,
        before_fallback: impl FnOnce() -> Result<(), String>,
        mut run: impl FnMut(&str) -> Result<T, InferenceAttemptError>,
    ) -> Result<T, String> {
        match run(backend) {
            Err(InferenceAttemptError::Backend(error))
                if requested == "auto" && backend != "cpu" =>
            {
                before_fallback()?;
                self.cpu_after_failure = true;
                self.cuda = None;
                self.previous_backend = Some("cpu");
                run("cpu").map_err(|failure| {
                    combine_failures(&[error], inference_attempt_message(failure))
                })
            }
            result => result.map_err(inference_attempt_message),
        }
    }
}

fn run_qwen(
    context: &JobContext,
    wav: &Path,
    prefix: &Path,
    model: &Path,
    config: WhisperConfig<'_>,
    runtime: &crate::runtime_snapshot::RuntimeSnapshot,
    compute: &mut QwenCompute,
) -> Result<checkpoint::ChunkOutput, String> {
    runtime.validate(context.cancelled)?;
    if compute.cpu_after_failure {
        return run_qwen_attempt(context, wav, prefix, model, config.language, "cpu", None)
            .map_err(inference_attempt_message);
    }
    if config.backend == "vulkan" {
        return Err(
            "Qwen belum mendukung pilihan Vulkan di WhisperTube. Pilih Auto, CUDA, atau CPU."
                .into(),
        );
    }
    let mut gpu = None;
    let mut cuda_engine = None;
    let qwen_backends = crate::qwen::supported_backends();
    let try_cuda = qwen_backends.contains(&"cuda") && matches!(config.backend, "cuda" | "auto");
    if try_cuda
        && !compute.cuda_unavailable
        && compute.cuda.is_none()
        && !crate::paths::engine_candidate_exists(context.app, "cuda")
    {
        compute.cuda_unavailable = true;
    }
    if try_cuda && !compute.cuda_unavailable {
        let (mut candidates, driver) = crate::system::cuda_inventory(Some(context.cancelled));
        if !driver.as_deref().is_some_and(cuda_driver_is_compatible) {
            candidates.clear();
        }
        let index = if config.backend == "cuda" {
            requested_device_index(config.compute_device_id, "cuda")?
        } else {
            None
        };
        if let Some(index) = index {
            candidates.retain(|device| device.device_index == Some(index));
        } else if config.backend != "auto" {
            candidates.truncate(1);
        }
        if let Some(candidate) = crate::qwen::select_cuda_candidate(
            config.backend,
            &candidates,
            context.cancelled,
            |gpu| {
                let uuid = gpu
                    .uuid
                    .as_ref()
                    .ok_or("UUID NVIDIA Qwen tidak tersedia.")?;
                if let Some(capability) = compute.cuda_capabilities.get(uuid) {
                    return Ok(*capability);
                }
                let capability =
                    crate::system::nvidia_compute_capability(gpu, Some(context.cancelled))?;
                compute.cuda_capabilities.insert(uuid.clone(), capability);
                Ok(capability)
            },
        )? {
            let already_resolved = compute.cuda.is_some();
            let selection = resolve_engine(&mut compute.cuda, context.cancelled, || {
                let (engine, runtime) =
                    crate::paths::engine_with_snapshot(context.app, "cuda", context.cancelled)?;
                Ok(ResolvedEngine {
                    selection: ("cuda".into(), engine, None, None),
                    cuda_uuid: None,
                    runtime,
                })
            });
            match selection {
                Ok((_, engine, _, _)) => {
                    cuda_engine = Some(engine);
                    gpu = Some(candidate);
                }
                // Auto may use CPU when CUDA has not been installed. A change
                // to a runtime already used by this job must instead fail closed.
                Err(error) if config.backend == "auto" && !already_resolved => {
                    crate::io_cancel::check(context.cancelled)?;
                    compute.cuda_unavailable = true;
                    eprintln!(
                        "WhisperTube: runtime CUDA Qwen tidak siap; Auto memakai CPU: {error}"
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }
    let backend = match config.backend {
        "cuda" if gpu.is_none() => return Err("CUDA Qwen belum siap atau VRAM bebas kurang. Pasang akselerasi NVIDIA, tutup aplikasi GPU lain, atau pilih CPU.".into()),
        "cuda" => "cuda",
        "auto" if gpu.is_some() => "cuda",
        "metal" if qwen_backends.contains(&"metal") => "metal",
        "auto" if qwen_backends.contains(&"metal") => "metal",
        "auto" | "cpu" => "cpu",
        _ => return Err("Backend Qwen tidak tersedia pada platform ini.".into()),
    };
    if backend == "cpu"
        && compute
            .previous_backend
            .is_some_and(|previous| previous != "cpu")
    {
        emit_qwen_cpu_fallback(context);
    }
    compute.previous_backend = Some(backend);
    let cuda = gpu.as_ref().zip(cuda_engine.as_deref());
    compute.run_with_cpu_retry(
        config.backend,
        backend,
        || {
            crate::io_cancel::check(context.cancelled)?;
            runtime.validate(context.cancelled)?;
            emit_qwen_cpu_fallback(context);
            Ok(())
        },
        |backend| {
            run_qwen_attempt(
                context,
                wav,
                prefix,
                model,
                config.language,
                backend,
                cuda.filter(|_| backend == "cuda"),
            )
        },
    )
}

fn inference_attempt_message(error: InferenceAttemptError) -> String {
    match error {
        InferenceAttemptError::Backend(error) | InferenceAttemptError::Job(error) => error,
    }
}

fn emit_qwen_cpu_fallback(context: &JobContext) {
    context.emit(ProgressUpdate {
        stage: "transcribing",
        message_code: "backend_fallback",
        percent: 0.0,
        message: "Qwen Auto beralih ke CPU.".into(),
        backend: Some("cpu"),
        downloaded_bytes: None,
        total_bytes: None,
        network_bytes_per_second: None,
    });
}

fn qwen_worker_failure(
    cancelled: &Arc<AtomicBool>,
    exit_code: Option<i32>,
    stderr: String,
    backend: &str,
) -> InferenceAttemptError {
    let retryable = !cancelled.load(Ordering::SeqCst)
        && backend != "cpu"
        // The native OOM status also covers allocations on the selected GPU.
        && (matches!(
            exit_code,
            Some(crate::qwen::WORKER_BACKEND_FAILURE | crate::qwen::WORKER_OUT_OF_MEMORY)
        ) || gpu_execution_failure(exit_code, &stderr, backend));
    let message = process_failed(cancelled, stderr, "Qwen");
    if retryable {
        InferenceAttemptError::Backend(message)
    } else {
        InferenceAttemptError::Job(message)
    }
}

fn run_qwen_attempt(
    context: &JobContext,
    wav: &Path,
    prefix: &Path,
    model: &Path,
    language: &str,
    backend: &str,
    cuda: Option<(&crate::system::GpuInfo, &Path)>,
) -> Result<checkpoint::ChunkOutput, InferenceAttemptError> {
    remove_file_if_present(&prefix.with_extension("json"), "output Qwen sementara")?;
    let library = crate::qwen::library_path(context.app)?;
    let folder = library.parent().ok_or("Folder runtime Qwen invalid.")?;
    let mut command =
        Command::new(std::env::current_exe().map_err(|e| format!("Executable worker Qwen: {e}"))?);
    command
        .arg("--qwen-worker")
        .arg(&library)
        .arg(model)
        .arg(wav)
        .arg(prefix.with_extension("json"))
        .arg(backend)
        .arg(language)
        .current_dir(folder);
    let mut search = vec![folder.to_path_buf()];
    if let Some((_, engine)) = cuda {
        search.push(engine.parent().ok_or("Folder CUDA invalid.")?.to_path_buf());
    }
    search.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    command.env(
        "PATH",
        std::env::join_paths(search).map_err(|e| format!("Path worker Qwen: {e}"))?,
    );
    // Dynamic modules must come only from the verified runtime, never from a
    // developer's global GGML override or an arbitrary working directory.
    command.env_remove("GGML_BACKEND_PATH");
    command.env_remove("TRANSCRIBE_BACKENDS");
    if let Some((gpu, _)) = cuda {
        configure_cuda_command(&mut command, gpu)?;
    }
    context
        .usage
        .set_target(backend, cuda.and_then(|(gpu, _)| gpu.device_index));
    let mut last_progress_event = None;
    let inference = run_media_command(
        context,
        &mut command,
        process::OutputStream::Stderr,
        whisper_inactivity_timeout(backend),
        None,
        None,
        |line| {
            if let Some(percent) = line
                .strip_prefix("QWEN_PROGRESS ")
                .and_then(|s| s.parse::<f64>().ok())
            {
                context.emit_media_progress(
                    ProgressUpdate {
                        stage: "transcribing",
                        message_code: "qwen_via",
                        percent,
                        message: format!("Qwen sedang bekerja via {}…", backend.to_uppercase()),
                        backend: Some(backend),
                        downloaded_bytes: None,
                        total_bytes: None,
                        network_bytes_per_second: None,
                    },
                    &mut last_progress_event,
                );
                return Ok(Some(MediaAdvance::Position(percent)));
            }
            Ok(None)
        },
    );
    let (status, stderr) = verify_external_growth(context, inference, || {
        remove_file_if_present(&prefix.with_extension("json"), "output Qwen sementara")
    })
    .map_err(|error| match error {
        MediaCommandError::Stalled(message) if backend != "cpu" => {
            InferenceAttemptError::Backend(message)
        }
        MediaCommandError::Stalled(message) | MediaCommandError::Other(message) => {
            InferenceAttemptError::Job(message)
        }
    })?;
    if !status.success() {
        return Err(qwen_worker_failure(
            context.cancelled,
            status.code(),
            stderr,
            backend,
        ));
    }
    let bytes = read_bounded_file(
        &prefix.with_extension("json"),
        checkpoint::MAX_CHECKPOINT_BYTES,
        "hasil Qwen",
    )?;
    let output: crate::qwen::WorkerOutput =
        serde_json::from_slice(&bytes).map_err(|e| format!("Hasil worker Qwen invalid: {e}"))?;
    if output.backend != backend {
        return Err(InferenceAttemptError::Job(
            "Backend hasil Qwen berbeda dari perangkat yang diminta.".into(),
        ));
    }
    Ok(checkpoint::ChunkOutput {
        language: output.language,
        backend: output.backend,
        segments: output.segments,
    })
}

#[derive(Deserialize)]
struct WhisperOutput {
    #[serde(default)]
    result: Option<WhisperResultMetadata>,
    transcription: Vec<WhisperOutputSegment>,
}

#[derive(Deserialize)]
struct WhisperResultMetadata {
    #[serde(default)]
    language: Option<String>,
}

#[derive(Deserialize)]
struct WhisperOutputSegment {
    #[serde(default)]
    timestamps: Option<WhisperTimestamps>,
    text: String,
}

#[derive(Deserialize)]
struct WhisperTimestamps {
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
}

fn parse_whisper_result(path: &Path) -> Result<(String, Vec<Segment>), String> {
    let bytes = read_bounded_file(path, checkpoint::MAX_CHECKPOINT_BYTES, "output Whisper")?;
    let json = String::from_utf8_lossy(&bytes);
    let output: WhisperOutput = serde_json::from_str(&json)
        .map_err(|error| format!("Output JSON Whisper rusak: {error}"))?;

    let language = output
        .result
        .and_then(|result| result.language)
        .unwrap_or_else(|| "unknown".into());
    if language.len() > MAX_REQUEST_LANGUAGE_BYTES {
        return Err("Bahasa hasil Whisper terlalu panjang.".into());
    }
    let mut segments = Vec::new();
    let mut total_text_bytes = 0usize;
    for item in output.transcription {
        let text = item.text.trim();
        if text.is_empty() {
            continue;
        }
        let from = item
            .timestamps
            .as_ref()
            .and_then(|timestamps| timestamps.from.as_deref())
            .ok_or("Timestamp awal hasil Whisper tidak tersedia.")?
            .to_string();
        let to = item
            .timestamps
            .as_ref()
            .and_then(|timestamps| timestamps.to.as_deref())
            .ok_or("Timestamp akhir hasil Whisper tidak tersedia.")?
            .to_string();
        if from.len() > MAX_TIMESTAMP_BYTES || to.len() > MAX_TIMESTAMP_BYTES {
            return Err("Timestamp hasil Whisper terlalu panjang.".into());
        }
        if segments.len() >= MAX_TRANSCRIPT_SEGMENTS {
            return Err("Output Whisper memiliki terlalu banyak segment.".into());
        }
        total_text_bytes = total_text_bytes
            .saturating_add(text.len())
            .saturating_add(usize::from(!segments.is_empty()));
        if total_text_bytes > MAX_TRANSCRIPT_TEXT_BYTES {
            return Err("Teks output Whisper melebihi batas ukuran aman.".into());
        }
        segments.push(Segment {
            from,
            to,
            text: text.into(),
        });
    }
    Ok((language, segments))
}

fn inference_error(error: String) -> String {
    if crate::io_cancel::is_cancellation_error(&error) {
        error
    } else {
        format!("{error} Audio dan checkpoint yang berhasil disimpan tetap tersedia. Percobaan dengan sumber dan pengaturan yang sama dapat memakai ulang progres tersebut.")
    }
}

fn validate_media_runtime(yt_dlp: &Path, ffmpeg: &Path, local_audio: bool) -> Result<(), String> {
    if (!local_audio && !is_regular_file(yt_dlp)) || !is_regular_file(ffmpeg) {
        return Err(format!("{SOURCE_RUNTIME_ERROR_PREFIX}Runtime transkripsi belum lengkap. Pasang ulang WhisperTube atau gunakan script setup sesuai platform jika menjalankan dari source."));
    }
    Ok(())
}

pub fn pipeline(
    app: AppHandle,
    active_pid: Arc<Mutex<Option<u32>>>,
    cancelled: Arc<AtomicBool>,
    capability_probe: Arc<Mutex<HashSet<String>>>,
    mut request: TranscriptRequest,
    reservation: &mut crate::state::JobGuard,
    operation_id: Option<&str>,
) -> Result<TranscriptResult, String> {
    if cancelled.load(Ordering::SeqCst) {
        return Err("Job dibatalkan.".into());
    }
    let local_audio = verified_local_input(&request.url, &cancelled, true)?;
    if local_audio.is_none() {
        request.url = validate_media_url(&request.url)?;
    }
    validate_transcript_request(&request)?;
    validate_media_duration(request.duration, false)?;
    let yt_dlp = tool_path(&app, "yt-dlp")?;
    let ffmpeg = tool_path(&app, "ffmpeg")?;
    validate_media_runtime(&yt_dlp, &ffmpeg, local_audio.is_some())?;
    if request.backend == "vulkan" {
        if let Some(index) = requested_device_index(request.compute_device_id.as_deref(), "vulkan")?
        {
            let devices = crate::system::detect_vulkan_devices(&app, &cancelled)?;
            crate::io_cancel::check(&cancelled)?;
            if !devices
                .iter()
                .any(|device| device.device_index == Some(index))
            {
                return Err(format!("Device Vulkan {index} tidak lagi tersedia."));
            }
        }
    }
    let model = model_path(&app, &request.model_id)?;
    if !is_regular_file(&model) {
        return Err("Model belum diunduh. Unduh model dari UI terlebih dahulu.".into());
    }
    models::verify_model_file(&model, &request.model_id, &cancelled)?;
    let qwen_runtime = if crate::qwen::is_qwen(&request.model_id) {
        Some(crate::qwen::snapshot(&app, &cancelled)?)
    } else {
        None
    };
    let jobs_dir = jobs_dir(&app)?;
    // The final replay can be longer than the provisional duration.
    let duration_seconds = if crate::sources::is_youtube_url(&request.url) {
        checkpoint::CHUNK_SECONDS + 1
    } else {
        request.duration.max(0.0).ceil() as u64
    };
    let inference_bytes = duration_seconds
        .min(checkpoint::CHUNK_SECONDS + 1)
        .saturating_mul(16_000)
        .saturating_mul(4);
    let model_bytes = model
        .metadata()
        .map_err(|error| format!("Gagal membaca ukuran model untuk guard RAM: {error}"))?
        .len();
    let inference_required = inference_bytes
        .saturating_add(model_bytes)
        .saturating_add(512 * 1024 * 1024);
    let committed_jobs = history::referenced_job_directories(&app)?;
    let (reusable_job_dir, cached_audio) =
        find_reusable_audio_job_cancelable(&jobs_dir, &mut request, &committed_jobs, &cancelled)?
            .unzip();
    let audio_ready = cached_audio.as_ref().is_some_and(|cache| cache.audio_ready);
    let mut replay_source_duration = cached_audio
        .as_ref()
        .and_then(|cache| cache.replay_source_duration);
    if !audio_ready {
        // A retry with ready audio may finalize from complete checkpoints without using a GPU.
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) || qwen_runtime.is_some() {
            preflight_cuda_vram(&request, &cancelled, || {
                crate::system::cuda_inventory(Some(&cancelled)).0
            })?;
        }
        crate::resources::require_memory(inference_required, "transkripsi")?;
    }
    let disk_reservation = if audio_ready {
        DISK_SAFETY_BUFFER_BYTES
    } else {
        // A partial conversion is overwritten. Keep room for the full WAV;
        // the download checks known bytes and live free space separately.
        media_disk_reservation(request.duration)
    };
    crate::resources::require_disk(&jobs_dir, disk_reservation, "transkripsi")?;
    let (job_dir, mut job_guard) = match reusable_job_dir {
        Some(path) => (path.clone(), JobDirectoryGuard::resume(path)?),
        None => {
            let path = jobs_dir.join(Uuid::new_v4().to_string());
            let guard = JobDirectoryGuard::create(path.clone())?;
            (path, guard)
        }
    };
    let storage =
        history::JobStorageBudget::new(&jobs_dir, &job_dir, history::MAX_JOB_STORAGE_BYTES)?;
    // Preserve stage files on failure/cancel regardless of the final keep-audio
    // preference. Startup expires abandoned jobs after 24 hours.
    if !audio_ready {
        storage.check_growth(MAX_AUDIO_CACHE_METADATA_BYTES)?;
        write_audio_cache_metadata(&job_dir, &request, false)?;
    }
    job_guard.preserve_on_failure();
    let usage_monitor = UsageMonitor::start();
    let context = JobContext {
        app: &app,
        operation_id,
        usage: &usage_monitor,
        active_pid: &active_pid,
        cancelled: &cancelled,
        capability_probe: &capability_probe,
        storage: &storage,
        progress_start: 0.0,
        progress_end: 100.0,
    };

    let wav = job_dir.join("audio.wav");
    let migrated_job = if audio_ready {
        context.emit(ProgressUpdate {
            stage: "converting",
            message_code: "reusing_audio",
            percent: 100.0,
            message: "Memakai audio tersimpan; download dan konversi dilewati.".into(),
            backend: None,
            downloaded_bytes: None,
            total_bytes: None,
            network_bytes_per_second: None,
        });
        validate_audio_wav(&wav, request.duration)?;
        None
    } else {
        if local_audio.is_none() {
            context.emit(ProgressUpdate {
                stage: "downloading",
                message_code: "preparing_download",
                percent: 0.0,
                message: "Menyiapkan download…".into(),
                backend: None,
                downloaded_bytes: None,
                total_bytes: None,
                network_bytes_per_second: None,
            });
        }
        let allow_recovery = local_audio.is_some();
        let (source, timing) = match local_audio.as_ref() {
            Some(input) => (input.decode_path().to_path_buf(), DownloadTiming::Inspected),
            None => run_download(&context, &request, &job_dir)?,
        };
        if context.is_cancelled() {
            return Err("Job dibatalkan.".into());
        }

        context.emit(ProgressUpdate {
            stage: "converting",
            message_code: "normalizing_audio",
            percent: 0.0,
            message: "Menormalisasi audio untuk transkripsi…".into(),
            backend: None,
            downloaded_bytes: None,
            total_bytes: None,
            network_bytes_per_second: None,
        });
        let actual = timing.conversion_duration(&job_dir, request.duration, || {
            crate::sources::probe_local_duration(&ffmpeg, &source, &active_pid, &cancelled)
        })?;
        if timing == DownloadTiming::YouTubeReplay {
            // Preserve the original lookup key until a complete WAV is durable.
            replay_source_duration = Some(request.duration);
            crate::resources::require_disk(
                &job_dir,
                media_disk_reservation(actual),
                "konversi replay YouTube",
            )?;
        }
        request.duration = actual;
        if timing == DownloadTiming::VerifyDuration {
            storage.check_growth(MAX_AUDIO_CACHE_METADATA_BYTES)?;
            write_audio_cache_metadata(&job_dir, &request, false)?;
        }
        let audio_recovered =
            run_ffmpeg(&context, &source, &wav, request.duration, allow_recovery)?;
        if let Some(input) = local_audio.as_ref() {
            input.verify_after_decode(&request.url, &cancelled)?;
        }
        validate_audio_wav(&wav, request.duration)?;
        if context.is_cancelled() {
            return Err("Job dibatalkan.".into());
        }
        // Commit readiness only after FFmpeg succeeded and the WAV validates.
        // A killed conversion is never eligible as completed audio.
        // Post-live audio can be shorter than video metadata even after a clean
        // decode. Preserve its actual coverage through reconciled_audio_duration
        // and the existing result/history warning rather than rejecting it.
        let normalized =
            checkpoint::PcmAudio::inspect(&wav, request.duration, || context.is_cancelled())?;
        if local_audio.is_none() {
            verify_normalized_download(&job_dir, normalized.duration_seconds(), || {
                crate::sources::probe_local_duration(&ffmpeg, &source, &active_pid, &cancelled)
            })?;
        }
        let migrated_job = if cfg!(unix) && allow_recovery {
            migrate_legacy_audio_cache(
                &jobs_dir,
                &normalized,
                &mut request,
                &committed_jobs,
                &cancelled,
                audio_recovered,
                |bytes| storage.check_growth(bytes),
            )?
        } else {
            None
        };
        if migrated_job.is_none() {
            storage.check_growth(MAX_AUDIO_CACHE_METADATA_BYTES)?;
            write_audio_cache_metadata_with_recovery(
                &job_dir,
                &request,
                true,
                audio_recovered,
                replay_source_duration,
            )?;
        }
        migrated_job
    };
    drop(local_audio);
    let mut migrated_cache = None;
    if let Some((legacy_job, cache)) = migrated_job {
        // The legacy job is durable under the new URL before discarding
        // the job that held the temporary normalization.
        job_guard.preserve_on_failure = false;
        job_guard = legacy_job;
        migrated_cache = Some(cache);
    }
    let job_dir = job_guard.path.as_path();
    let migrated_storage = migrated_cache
        .as_ref()
        .map(|_| history::JobStorageBudget::new(&jobs_dir, job_dir, history::MAX_JOB_STORAGE_BYTES))
        .transpose()?;
    let storage = migrated_storage.as_ref().unwrap_or(&storage);
    let context = JobContext { storage, ..context };
    let verified_legacy_source = migrated_cache
        .as_ref()
        .or(cached_audio.as_ref())
        .and_then(|cache| cache.verified_legacy_source.as_deref())
        .filter(|source| legacy_local_url(source, &request.url));
    let wav = job_dir.join("audio.wav");
    // Retry cleanup even when a completed WAV bypasses download/conversion.
    history::cleanup_source_audio(job_dir)?;
    remove_file_if_present(&job_dir.join(DOWNLOAD_COVERAGE), "status unduhan")?;

    let output_prefix = job_dir.join("transcript");
    context.emit(ProgressUpdate {
        stage: "transcribing",
        message_code: "loading_model",
        percent: 0.0,
        message: "Memuat model transkripsi…".into(),
        backend: None,
        downloaded_bytes: None,
        total_bytes: None,
        network_bytes_per_second: None,
    });
    let audio = checkpoint::PcmAudio::open(&wav, request.duration, || context.is_cancelled())?;
    let (audio_duration, source_duration) =
        reconciled_audio_duration(&audio, replay_source_duration.unwrap_or(request.duration));
    let mut resolved_engine = WhisperEngines::default();
    let mut qwen_compute = QwenCompute::default();
    let completed = checkpoint::transcribe_with_budget(
        &audio,
        job_dir,
        checkpoint::CheckpointRequest {
            request: &request,
            verified_legacy_source,
            inference_model_bytes: Some(model_bytes),
        },
        |chunk_wav, prefix, language, span| {
            let chunk_context = JobContext {
                progress_start: span.0,
                progress_end: span.1,
                ..context
            };
            if let Some(runtime) = &qwen_runtime {
                return run_qwen(
                    &chunk_context,
                    chunk_wav,
                    prefix,
                    &model,
                    WhisperConfig {
                        language,
                        backend: &request.backend,
                        compute_device_id: request.compute_device_id.as_deref(),
                        model_id: &request.model_id,
                    },
                    runtime,
                    &mut qwen_compute,
                );
            }
            let backend = run_whisper(
                &chunk_context,
                chunk_wav,
                prefix,
                &model,
                WhisperConfig {
                    language,
                    backend: &request.backend,
                    compute_device_id: request.compute_device_id.as_deref(),
                    model_id: &request.model_id,
                },
                &mut resolved_engine,
            )?;
            let (language, segments) = parse_whisper_result(&prefix.with_extension("json"))?;
            Ok(checkpoint::ChunkOutput {
                language,
                backend,
                segments,
            })
        },
        || context.is_cancelled(),
        |percent, reused| {
            context.emit(ProgressUpdate {
                stage: "transcribing",
                message_code: if reused {
                    "resuming_transcription"
                } else {
                    "checkpoint_progress"
                },
                percent,
                message: if reused {
                    "Melanjutkan hasil bagian yang sudah tersimpan.".into()
                } else {
                    "Memproses audio per bagian; progres selesai disimpan otomatis.".into()
                },
                backend: None,
                downloaded_bytes: None,
                total_bytes: None,
                network_bytes_per_second: None,
            });
        },
        |bytes| storage.check_growth(bytes),
    )
    .map_err(inference_error)?;
    reservation.begin_finalization()?;
    context.emit(ProgressUpdate {
        stage: "finalizing",
        message_code: "finalizing_result",
        percent: FINALIZING_PERCENT,
        message: "Merapikan transcript dan menyimpan history…".into(),
        backend: Some(&completed.backend),
        downloaded_bytes: None,
        total_bytes: None,
        network_bytes_per_second: None,
    });
    checkpoint::cleanup_audio(job_dir)?;
    let resolved_backend = completed.backend;
    let language = completed.language;
    let segments = completed.segments;
    let text = completed.text;
    let txt_path = output_prefix.with_extension("txt");
    let srt_path = output_prefix.with_extension("srt");
    let vtt_path = output_prefix.with_extension("vtt");
    let result_store_path = job_dir.join("result.json");
    let mut result = TranscriptResult {
        audio_cleanup_pending: false,
        audio_recovered: read_audio_cache_metadata(&job_dir.join(AUDIO_CACHE_METADATA_FILE))
            .ok_or("Metadata cache audio tidak dapat dibaca saat menyimpan hasil.")?
            .audio_recovered,
        transcript_available: true,
        history_id: 0,
        title: request.title.clone(),
        channel: request.channel.clone(),
        language: language.clone(),
        duration: audio_duration,
        source_duration,
        model: request.model_id.clone(),
        backend: resolved_backend.clone(),
        segments,
        text,
        txt_path: txt_path.to_string_lossy().to_string(),
        srt_path: srt_path.to_string_lossy().to_string(),
        vtt_path: vtt_path.to_string_lossy().to_string(),
        audio_path: request
            .keep_audio
            .then(|| wav.to_string_lossy().to_string()),
    };
    // Keep cache/checkpoint identity tied to the inspected source, but persist
    // the duration actually transcribed in both the result and SQLite.
    let mut history_request = request.clone();
    history_request.duration = audio_duration;
    let history_id = history::save_history_record_with(
        &app,
        &history_request,
        &language,
        &resolved_backend,
        &result_store_path,
        |history_id| {
            result.history_id = history_id;
            // Check the serialized shape before publishing any exports. The
            // actual result is streamed, so escaped text never grows a Vec.
            let result_size = checkpoint::measure_transcript_output(|out| {
                serde_json::to_writer(out, &result).map_err(std::io::Error::other)
            })?;
            storage.check_growth(result_size)?;
            checkpoint::write_exports_with_budget(
                &output_prefix,
                &result.text,
                &result.segments,
                |bytes| storage.check_growth(bytes),
            )?;
            storage.check_growth(result_size)?;
            checkpoint::atomic_write_with(&result_store_path, |file| {
                let mut out = std::io::BufWriter::new(file);
                serde_json::to_writer(&mut out, &result)?;
                out.flush()
            })
        },
    )?;

    // History is committed: cleanup errors must not turn it into a failed job.
    if let Err(error) = checkpoint::cleanup(job_dir) {
        eprintln!("WhisperTube checkpoint cleanup warning: {error}");
    }
    if let Err(error) = history::cleanup_export_staging(job_dir) {
        eprintln!("WhisperTube transcript staging cleanup warning: {error}");
    }
    if request.keep_audio {
        if let Err(error) = history::record_retained_audio_cleanup(job_dir) {
            eprintln!("WhisperTube retained audio cleanup receipt warning: {error}");
        }
    } else {
        result.audio_cleanup_pending = audio_cleanup_pending(&wav);
    }
    context.emit(ProgressUpdate {
        stage: "done",
        message_code: "complete",
        percent: 100.0,
        message: "Transkripsi selesai.".into(),
        backend: Some(&resolved_backend),
        downloaded_bytes: None,
        total_bytes: None,
        network_bytes_per_second: None,
    });
    result.history_id = history_id;
    job_guard.commit();
    Ok(result)
}

pub(crate) fn audio_cleanup_pending(wav: &Path) -> bool {
    if let Err(error) = remove_file_if_present(wav, "WAV hasil konversi") {
        eprintln!("WhisperTube audio cleanup warning: {error}");
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_media_runtime_has_platform_neutral_structured_error() {
        let root = std::env::temp_dir().join(format!("media-runtime-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let yt_dlp = root.join("yt-dlp");
        let ffmpeg = root.join("ffmpeg");
        fs::write(&yt_dlp, b"fixture; never execute").unwrap();
        fs::write(&ffmpeg, b"fixture; never execute").unwrap();
        for local_audio in [false, true] {
            assert!(super::validate_media_runtime(&yt_dlp, &ffmpeg, local_audio).is_ok());
        }
        fs::remove_file(&yt_dlp).unwrap();
        assert!(super::validate_media_runtime(&yt_dlp, &ffmpeg, true).is_ok());
        let error = super::validate_media_runtime(&yt_dlp, &ffmpeg, false).unwrap_err();
        let error = crate::types::ErrorPayload::from(error);
        assert_eq!(error.code, "media_source_runtime");
        let detail = error.detail.unwrap();
        assert!(detail.contains("Pasang ulang WhisperTube"));
        assert!(detail.contains("setup sesuai platform"));
        assert!(!detail.contains("setup-windows.ps1"));
        fs::remove_file(&ffmpeg).unwrap();
        for local_audio in [false, true] {
            assert!(super::validate_media_runtime(&yt_dlp, &ffmpeg, local_audio).is_err());
        }
        fs::create_dir(&ffmpeg).unwrap();
        assert!(super::validate_media_runtime(&yt_dlp, &ffmpeg, true).is_err());
        assert_eq!(root.parent(), Some(std::env::temp_dir().as_path()));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn whisper_engine_rejects_runtime_changes_during_probe_before_first_inference() {
        let root = std::env::temp_dir().join(format!("whisper-probe-change-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let engine = root.join("whisper-cli.exe");
        fs::write(&engine, b"trusted executable").unwrap();
        let cancelled = AtomicBool::new(false);
        crate::paths::write_runtime_manifest(&root, "whisper-cli.exe", "test", &cancelled).unwrap();
        let mut resolved = None;
        let result = super::resolve_engine(&mut resolved, &cancelled, || {
            let runtime = crate::runtime_snapshot::RuntimeSnapshot::capture(
                &engine,
                Some("test"),
                &cancelled,
            )?;
            // A new dependency can appear during a probe even on Windows,
            // where existing snapshot files are locked against writes.
            fs::write(root.join("unexpected.dll"), b"changed during probe").unwrap();
            Ok(super::ResolvedEngine {
                selection: ("vulkan".into(), engine.clone(), None, Some(0)),
                cuda_uuid: None,
                runtime,
            })
        });
        let rejected_without_caching = resolved.is_none();
        drop(resolved);
        fs::remove_dir_all(root).unwrap();
        assert!(result.unwrap_err().contains("Runtime berubah"));
        assert!(rejected_without_caching);
    }

    #[test]
    fn whisper_engine_reuses_unchanged_runtime_and_rejects_later_changes() {
        let root = std::env::temp_dir().join(format!("whisper-engine-reuse-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let engine = root.join("whisper-cli.exe");
        fs::write(&engine, b"trusted executable").unwrap();
        let cancelled = AtomicBool::new(false);
        crate::paths::write_runtime_manifest(&root, "whisper-cli.exe", "test", &cancelled).unwrap();
        let expected = (
            "vulkan".into(),
            engine.clone(),
            Some("fallback".into()),
            Some(1),
        );
        let mut resolved = None;
        let first = super::resolve_engine(&mut resolved, &cancelled, || {
            Ok(super::ResolvedEngine {
                selection: expected.clone(),
                cuda_uuid: None,
                runtime: crate::runtime_snapshot::RuntimeSnapshot::capture(
                    &engine,
                    Some("test"),
                    &cancelled,
                )?,
            })
        })
        .unwrap();
        assert_eq!(first, expected);
        assert_eq!(
            super::resolve_engine(&mut resolved, &cancelled, || {
                panic!("unchanged runtime must not be selected again")
            })
            .unwrap(),
            expected
        );
        fs::write(root.join("unexpected.dll"), b"changed between chunks").unwrap();
        let error = super::resolve_engine(&mut resolved, &cancelled, || {
            panic!("a changed cached runtime must fail validation")
        })
        .unwrap_err();
        drop(resolved);
        fs::remove_dir_all(root).unwrap();
        assert!(error.contains("Runtime berubah"));
    }

    #[test]
    fn qwen_auto_retries_gpu_failure_on_cpu_but_preserves_explicit_choice_and_other_errors() {
        use super::{qwen_worker_failure, InferenceAttemptError, QwenCompute};
        let cancelled = Arc::new(AtomicBool::new(false));
        for (requested, backend, retry) in [
            ("auto", "cuda", true),
            ("auto", "metal", true),
            ("cuda", "cuda", false),
            ("metal", "metal", false),
            ("auto", "cpu", false),
        ] {
            for (exit_code, diagnostic) in [
                (
                    crate::qwen::WORKER_BACKEND_FAILURE,
                    "Qwen: backend error (8)",
                ),
                (
                    crate::qwen::WORKER_OUT_OF_MEMORY,
                    "qwen3_asr run: KV cache allocation failed — out of memory.\nQwen: out of memory (7)",
                ),
            ] {
                let mut compute = QwenCompute::default();
                let mut attempted = Vec::new();
                let mut prepared = false;
                let result = compute.run_with_cpu_retry(
                    requested,
                    backend,
                    || {
                        prepared = true;
                        Ok(())
                    },
                    |active| {
                        attempted.push(active.to_owned());
                        if attempted.len() == 1 {
                            Err(qwen_worker_failure(
                                &cancelled,
                                Some(exit_code),
                                diagnostic.into(),
                                active,
                            ))
                        } else {
                            Ok(())
                        }
                    },
                );
                assert_eq!(result.is_ok(), retry, "{requested}/{backend}: {diagnostic}");
                assert_eq!(prepared, retry);
                assert_eq!(compute.cpu_after_failure, retry);
                assert_eq!(attempted.len(), if retry { 2 } else { 1 });
                if retry {
                    assert_eq!(attempted.last().unwrap(), "cpu");
                }
            }
        }
        let mut compute = QwenCompute::default();
        for (exit_code, stderr, is_cancelled) in [
            (1, "Qwen: gguf load error (4)", false),
            (1, "Qwen: out of memory (7)", false),
            (
                crate::qwen::WORKER_BACKEND_FAILURE,
                "Qwen: backend error (8)",
                true,
            ),
            (
                crate::qwen::WORKER_OUT_OF_MEMORY,
                "Qwen: out of memory (7)",
                true,
            ),
        ] {
            cancelled.store(is_cancelled, std::sync::atomic::Ordering::SeqCst);
            assert!(matches!(
                qwen_worker_failure(&cancelled, Some(exit_code), stderr.into(), "cuda"),
                InferenceAttemptError::Job(_)
            ));
        }
        for message in ["Job dibatalkan.", "Disk penuh", "Output Qwen invalid"] {
            let result = compute.run_with_cpu_retry::<()>(
                "auto",
                "cuda",
                || panic!("unrelated failure must not switch to CPU"),
                |_| Err(InferenceAttemptError::Job(message.into())),
            );
            assert_eq!(result.unwrap_err(), message);
            assert!(!compute.cpu_after_failure);
        }
    }

    #[test]
    fn delegated_hls_accepts_successful_retries_and_rejects_segment_loss() {
        let mut diagnostics = super::DownloadDiagnostics::default();
        let attempts = [
            "[in#0/hls @ 000001ab] [warning] Failed to open segment 1 of playlist 0",
            "[http @ 0x12ab] [warning] HTTP error 404 Not Found for 'https://media.example/signed'",
            "Cookie: synthetic-session=private",
        ];
        for attempt in attempts {
            diagnostics
                .stderr(attempt.into(), |_| {
                    panic!("FFmpeg diagnostics must not be exposed to the caller")
                })
                .unwrap();
        }
        for skipped in [
            "[in#0/hls @ 000001ab] [warning] Segment 1 of playlist 0 failed too many times, skipping",
            "[hls @ 0x12ab] [warning] skipping 2 segments ahead, expired from playlists",
        ] {
            assert_eq!(
                diagnostics.stderr(skipped.into(), |_| panic!("incomplete HLS")).unwrap_err(),
                super::HLS_SEGMENT_LOSS
            );
        }
    }

    #[test]
    fn delegated_http_403_preserves_only_the_safe_failure_diagnostic() {
        let mut diagnostics = super::DownloadDiagnostics::default();
        assert!(diagnostics.http_failure_diagnostic().is_none());
        for line in [
            "[in#0 @ 1] [debug] Opening 'https://media.example/playlist.m3u8?token=private-url' for reading",
            "[https @ 2] [debug] request: GET /playlist.m3u8?token=private-url HTTP/1.1",
            "Authorization: Bearer private-request",
            "[https @ 2] [trace] http_code=403",
            "[https @ 2] [trace] header='Set-Cookie: private-response'",
            "[in#0 @ 1] [error] Error opening input: Server returned 403 Forbidden (access denied)",
        ] {
            diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
        }
        assert_eq!(
            diagnostics.http_failure_diagnostic(),
            Some(&b"Server media menolak permintaan (HTTP 403 Forbidden).\n"[..])
        );
        // A 403 on an earlier attempt does not fail a successful download.
        assert_eq!(diagnostics.finish(), Ok(()));
    }

    #[test]
    fn download_rename_error_preserves_only_a_safe_diagnostic() {
        for preceding_lines in [
            &[][..],
            &[
                "[in#0/hls @ 000001ab] [verbose] HLS request for url 'https://media.example/?token=secret', offset 0, playlist 0",
                "Cookie: synthetic-session=private",
                "Authorization: Bearer synthetic-token",
                "ERROR: unrelated data that may contain private details",
            ][..],
        ] {
            let mut diagnostics = super::DownloadDiagnostics::default();
            for &line in preceding_lines {
                diagnostics
                    .stderr(line.into(), |_| panic!("private download diagnostic"))
                    .unwrap();
            }
            for line in [
                r"ERROR: Unable to rename file: [WinError 5] Access is denied: 'C:\Users\Private\source.mp4.part' -> 'C:\Users\Private\source.mp4'. Giving up after 3 retries",
                "ERROR: Unable to rename file: [Errno 13] Permission denied: '/home/private/source.mp4.part' -> '/home/private/source.mp4'. Giving up after 3 retries",
            ] {
                let mut forwarded = Vec::new();
                diagnostics
                    .stderr(line.into(), |event| {
                        let super::process::OutputEvent::Data(
                            super::process::OutputStream::Stderr,
                            bytes,
                        ) = event
                        else {
                            panic!("expected stderr data");
                        };
                        forwarded.extend_from_slice(bytes);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(
                    forwarded,
                    b"yt-dlp gagal mengganti nama file unduhan sementara.\n"
                );
            }
        }
    }

    #[test]
    fn delegated_hls_checks_empty_responses_on_their_own_connection() {
        let mut diagnostics = super::DownloadDiagnostics::default();
        for line in [
            "[in#0 @ 1234] [verbose] HLS request for url 'https://media.example/signed', offset 0, playlist 0",
            "[https @ 0x100] [trace] http_code=200",
            "[https @ 0x200] [trace] http_code=404",
            "[https @ 0x200] [trace] header='Content-Length: 0'",
            "[https @ 0x200] [trace] header=''",
            "[https @ 0x100] [trace] header='Content-Length: 0'",
        ] {
            diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
        }
        assert_eq!(
            diagnostics
                .stderr("[https @ 0x100] [trace] header=''".into(), |_| panic!(
                    "private FFmpeg trace"
                ))
                .unwrap_err(),
            super::HLS_SEGMENT_LOSS
        );
    }

    #[test]
    fn delegated_hls_rejects_premature_eof_after_receiving_bytes() {
        let mut diagnostics = super::DownloadDiagnostics::default();
        let premature_eof =
            "[https @ 0x100] [error] Stream ends prematurely at 9588, should be 19176";
        diagnostics
            .stderr(premature_eof.into(), |_| panic!("private FFmpeg trace"))
            .unwrap();
        diagnostics
            .stderr(
                "[in#0/hls @ 0x12ab] [verbose] HLS request for url 'https://media.example/segment.ts', offset 0, playlist 0".into(),
                |_| panic!("private FFmpeg trace"),
            )
            .unwrap();
        assert_eq!(
            diagnostics
                .stderr(premature_eof.into(), |_| panic!("private FFmpeg trace"))
                .unwrap_err(),
            super::HLS_SEGMENT_LOSS
        );
    }

    #[test]
    fn delegated_hls_checks_content_length_across_requests_on_the_same_connection() {
        for (range, read, discarded, reject) in [
            ("0-", 500, false, false),
            ("0-", 0, false, true),
            ("0-", 0, true, false),
            ("0-", 400, false, true),
            ("0-", 400, true, false),
            ("0-199", 400, false, false),
            ("0-199", 350, false, true),
        ] {
            let mut diagnostics = super::DownloadDiagnostics::default();
            for line in [
                "[in#0/hls @ 12ab] [verbose] HLS request for url 'http://local/first.ts', offset 0, playlist 0",
                "[in#0/hls @ 12ab] [info] Opening 'http://local/first.ts' for reading",
                "[http @ 100] [trace] http_code=200",
                "[http @ 100] [trace] header='Content-Length: 200'",
                "[http @ 100] [trace] header=''",
                "[in#0/hls @ 12ab] [verbose] HLS request for url 'http://local/second.ts', offset 0, playlist 0",
                "[http @ 101] [info] Opening 'http://local/second.ts' for reading",
                "[http @ 100] [debug] request: GET /second.ts HTTP/1.1",
                &format!("Range: bytes={range}"),
                "[http @ 100] [trace] http_code=200",
                "[http @ 100] [trace] header='Content-Length: 300'",
                "[http @ 100] [trace] header=''",
                &format!("[AVIOContext @ 101] [verbose] Statistics: {read} bytes read, 0 seeks"),
                "[http @ 100] [debug] Statistics: 1 connection, 2 requests, 0 retries, 0 reconnections, 0 redirects",
            ] {
                diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
            }
            if discarded {
                diagnostics
                    .stderr(
                        "[in#0/hls @ 12ab] [info] No longer receiving playlist 0".into(),
                        |_| panic!("private FFmpeg trace"),
                    )
                    .unwrap();
            }
            assert_eq!(
                diagnostics.finish(),
                if reject {
                    Err(super::HLS_SEGMENT_LOSS.into())
                } else {
                    Ok(())
                }
            );
        }
    }

    #[test]
    fn delegated_hls_partial_download_cannot_hide_an_unverified_final_file() {
        let job = tempfile::tempdir().unwrap();
        let root = job.path();
        fs::write(root.join("source.webm.part"), b"partial").unwrap();
        assert!(super::has_saved_download(root).unwrap());
        fs::write(root.join("source.mp4"), b"unchecked").unwrap();
        assert!(!super::has_saved_download(root).unwrap());
        fs::write(
            root.join(super::DOWNLOAD_COVERAGE),
            br#"{"Hls":{"minimum_seconds":4.5}}"#,
        )
        .unwrap();
        assert!(!super::has_saved_download(root).unwrap());
        super::DownloadCoverage::Other.save(root).unwrap();
        assert!(super::has_saved_download(root).unwrap());
        super::verify_hls_coverage(root, 1.0).unwrap();
        fs::write(root.join(super::DOWNLOAD_COVERAGE), b"broken").unwrap();
        assert!(super::verify_hls_coverage(root, 1.0).is_err());
        assert!(fs::read_dir(root).unwrap().next().is_none());
    }

    #[test]
    fn interrupted_format_change_never_reuses_an_unverified_second_file() {
        let job = tempfile::tempdir().unwrap();
        fs::write(job.path().join("source.mp4"), b"original").unwrap();
        super::DownloadCoverage::Other.save(job.path()).unwrap();
        fs::write(job.path().join("source.m4a"), b"interrupted").unwrap();
        assert!(!super::has_saved_download(job.path()).unwrap());
        assert!(super::DownloadReceipt::read(job.path()).is_err());
    }

    #[test]
    fn retry_checks_bytes_even_if_name_length_and_timestamp_match() {
        let job = tempfile::tempdir().unwrap();
        let path = job.path().join("source.mp4");
        fs::write(&path, b"original").unwrap();
        super::DownloadCoverage::Other.save(job.path()).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, b"replaced").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let result = super::run_checked_download(
            job.path(),
            &mut std::process::Command::new("must-not-run"),
            None,
            &AtomicBool::new(false),
            |_| panic!("unverified reuse"),
            |_| Ok(()),
        );
        assert!(result.unwrap_err().contains("status unduhan"));
        assert!(!super::has_saved_download(job.path()).unwrap());
    }

    #[test]
    fn delegated_hls_version_does_not_imply_fractional_extinf() {
        for version in [2, 3, 7] {
            let job = tempfile::tempdir().unwrap();
            let mut diagnostics = super::DownloadDiagnostics::default();
            for line in [
                format!("[in#0 @ 100] [verbose] Skip ('#EXT-X-VERSION:{version}')"),
                "[in#0/hls @ 100] [trace] format: start_time: 1.4 duration: 6 (estimate from stream)".into(),
            ] {
                diagnostics.stderr(line, |_| panic!("private diagnostics")).unwrap();
            }
            diagnostics
                .coverage(None)
                .unwrap()
                .save(job.path())
                .unwrap();
            super::verify_hls_coverage(job.path(), 5.78).unwrap();
            assert!(super::verify_hls_coverage(job.path(), 5.0).is_err());
        }
    }

    #[test]
    fn delegated_hls_uses_packet_clock_without_long_track_rounding_drift() {
        let mut timeline = super::PacketTimeline::default();
        // 10,000 AAC packets at 44.1 kHz. Duration metadata quantized to
        // 2089 ticks at 90 kHz would underestimate the result by > 0.08 s.
        for packet in 0..10_000 {
            let time = f64::from(packet) * 1024.0 / 44100.0;
            timeline.observe(&format!(
                "type:audio pkt_dts_time:{time:.6} duration:2089 duration_time:0.0232111"
            ));
        }
        assert_eq!(timeline.breaks, 0);
        assert!((timeline.seconds - 10_000.0 * 1024.0 / 44100.0).abs() < 0.0001);
    }

    #[test]
    fn delegated_hls_synthetic_silence_never_counts_as_coverage() {
        let job = tempfile::tempdir().unwrap();
        super::DownloadCoverage::Hls {
            minimum_seconds: 0.941,
        }
        .save(job.path())
        .unwrap();
        assert_eq!(
            super::verify_normalized_download(job.path(), 1.0, || Ok(0.743)).unwrap_err(),
            super::HLS_SEGMENT_LOSS
        );
    }

    #[test]
    fn delegated_hls_cached_source_still_requires_complete_decoded_audio() {
        let job = tempfile::tempdir().unwrap();
        let root = job.path();
        for name in ["source.mp4", "audio.wav", super::AUDIO_CACHE_METADATA_FILE] {
            fs::write(root.join(name), b"partial").unwrap();
        }
        super::DownloadCoverage::Hls {
            minimum_seconds: 6.037191 - 0.15,
        }
        .save(root)
        .unwrap();
        super::verify_hls_coverage(root, 6.0).unwrap();
        assert_eq!(
            super::verify_hls_coverage(root, 5.364).unwrap_err(),
            super::HLS_SEGMENT_LOSS
        );
        assert!(fs::read_dir(root).unwrap().next().is_none());
    }

    #[test]
    fn delegated_hls_redirect_cannot_be_resolved_by_another_range() {
        for (offset, reject) in [(0, false), (1880, true)] {
            let mut diagnostics = super::DownloadDiagnostics::default();
            for line in [
                "[hls @ 123] [verbose] HLS request for url 'http://local/a.ts', offset 0, playlist 0",
                "[hls @ 123] [info] Opening 'http://local/a.ts' for reading",
                "[http @ 100] [trace] http_code=302",
                &format!("[hls @ 123] [verbose] HLS request for url 'http://local/a.ts', offset {offset}, playlist 0"),
                "[hls @ 123] [info] Opening 'http://local/a.ts' for reading",
                "[http @ 200] [trace] http_code=206",
            ] {
                diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
            }
            assert_eq!(diagnostics.finish().is_err(), reject);
        }
    }

    #[test]
    fn delegated_hls_checks_redirected_and_unknown_length_segments_at_close() {
        for (header, read, reject) in [
            ("Content-Length: 10152", 9776, true),
            ("Content-Length: 10152", 10152, false),
            ("Transfer-Encoding: chunked", 0, true),
            ("Connection: close", 0, true),
            ("Connection: close", 9776, false),
        ] {
            let mut diagnostics = super::DownloadDiagnostics::default();
            for line in [
                "[in#0/hls @ 12ab] [verbose] HLS request for url 'http://local/segment.ts', offset 0, playlist 0",
                "[in#0/hls @ 12ab] [info] Opening 'http://local/segment.ts' for reading",
                "[http @ 100] [trace] http_code=302",
                "[http @ 100] [trace] header='Content-Length: 0'",
                "[http @ 100] [trace] header=''",
                "[http @ 100] [trace] http_code=200",
                &format!("[http @ 100] [trace] header='{header}'"),
                "[http @ 100] [trace] header=''",
                &format!("[AVIOContext @ 101] [verbose] Statistics: {read} bytes read, 0 seeks"),
                "[http @ 100] [debug] Statistics: 2 connections, 2 requests, 0 retries, 0 reconnections, 1 redirect",
            ] {
                diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
            }
            let expected = if reject {
                Err(super::HLS_SEGMENT_LOSS.into())
            } else {
                Ok(())
            };
            assert_eq!(diagnostics.finish(), expected, "{header}, read={read}");
        }
    }

    #[test]
    fn delegated_hls_checks_accumulated_bytes_through_redirects_and_retries() {
        for (last_response, expected) in [(false, 200), (true, 500)] {
            for read in [expected - 1, expected] {
                let mut diagnostics = super::DownloadDiagnostics::default();
                let mut feed = |line: &str| {
                    diagnostics
                        .stderr(line.into(), |_| panic!("private FFmpeg trace"))
                        .unwrap();
                };
                for line in [
                    "[in#0/hls @ 12ab] [verbose] HLS request for url 'https://local/first.ts', offset 0, playlist 0",
                    "[in#0/hls @ 12ab] [info] Opening 'https://local/first.ts' for reading",
                    "[https @ 100] [trace] http_code=200",
                    "[https @ 100] [trace] header='Content-Length: 200'",
                    "[in#0/hls @ 12ab] [verbose] HLS request for url 'https://local/second.ts', offset 0, playlist 0",
                    "[in#0/hls @ 12ab] [info] Opening 'https://local/second.ts' for reading",
                    "[https @ 100] [trace] http_code=302",
                    "[https @ 100] [trace] header='Content-Length: 0'",
                    "[https @ 100] [trace] header=''",
                    "[https @ 100] [trace] http_code=503",
                    "[https @ 100] [trace] header='Content-Length: 4000'",
                ] {
                    feed(line);
                }
                if last_response {
                    feed("[https @ 100] [trace] http_code=200");
                    feed("[https @ 100] [trace] header='Content-Length: 300'");
                }
                feed(&format!(
                    "[AVIOContext @ 101] [verbose] Statistics: {read} bytes read, 0 seeks"
                ));
                feed("[https @ 100] [debug] Statistics: 1 connection, 4 requests, 1 retry, 0 reconnections, 1 redirect");
                assert_eq!(
                    diagnostics.finish(),
                    if read < expected {
                        Err(super::HLS_SEGMENT_LOSS.into())
                    } else {
                        Ok(())
                    },
                    "last_response={last_response}, read={read}"
                );
            }
        }
    }

    #[test]
    fn delegated_hls_checks_chunk_terminators_on_connection_reuse_close_and_exit() {
        for boundary in [
            Some("[http @ 100] [trace] http_code=200"),
            Some("[http @ 100] [debug] Statistics: 1 connection, 1 request, 0 retries"),
            None,
        ] {
            let mut diagnostics = super::DownloadDiagnostics::default();
            for line in [
                "[in#0/hls @ 12ab] [verbose] HLS request for url 'http://local/first.ts', offset 0, playlist 0",
                "[in#0/hls @ 12ab] [info] Opening 'http://local/first.ts' for reading",
                "[http @ 100] [trace] http_code=200",
                "[http @ 100] [trace] header='Transfer-Encoding: chunked'",
                "[in#0/hls @ 12ab] [verbose] HLS request for url 'http://local/second.ts', offset 0, playlist 0",
                "[in#0/hls @ 12ab] [info] Opening 'http://local/second.ts' for reading",
                "[http @ 200] [trace] http_code=200",
                "[http @ 200] [trace] header='Transfer-Encoding: chunked'",
                "[http @ 100] [trace] Chunked encoding data size: 1880",
                "[http @ 200] [trace] Chunked encoding data size: 564",
                "[http @ 100] [trace] Chunked encoding data size: 376",
                "[http @ 200] [trace] Chunked encoding data size: 0",
                "[http @ 200] [debug] Statistics: 1 connection, 1 request, 0 retries",
            ] {
                diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
            }
            let outcome = match boundary {
                Some(line) => diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")),
                None => diagnostics.finish(),
            };
            assert_eq!(outcome, Err(super::HLS_SEGMENT_LOSS.into()), "{boundary:?}");
        }
    }

    #[test]
    fn delegated_hls_accepts_finite_reads_of_keys_and_complete_ranges() {
        for read in [1_880, 1_500] {
            let mut diagnostics = super::DownloadDiagnostics::default();
            for line in [
                "[in#0/hls @ 12ab] [verbose] HLS request for url 'http://local/segment.ts', offset 100, playlist 0",
                "[in#0/hls @ 12ab] [info] Opening 'http://local/fixture.key' for reading",
                "[http @ 100] [trace] http_code=200",
                "[http @ 100] [trace] header='Transfer-Encoding: chunked'",
                "[http @ 100] [trace] Chunked encoding data size: 16",
                "[AVIOContext @ 101] [verbose] Statistics: 16 bytes read, 0 seeks",
                "[http @ 100] [debug] Statistics: 1 connection, 1 request, 0 retries",
                "[in#0/hls @ 12ab] [info] Opening 'http://local/segment.ts' for reading",
                "[http @ 100] [trace] http_code=206",
                "[http @ 100] [trace] header='Content-Range: bytes 100-1979/3000'",
                "[http @ 100] [trace] header='Transfer-Encoding: chunked'",
                "[http @ 100] [trace] Chunked encoding data size: 1880",
                &format!("[AVIOContext @ 101] [verbose] Statistics: {read} bytes read, 0 seeks"),
                "[tls @ 102] [debug] Closing transport",
            ] {
                diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
            }
            let outcome = diagnostics.stderr(
                "[http @ 100] [debug] Statistics: 1 connection, 1 request, 0 retries".into(),
                |_| panic!("private FFmpeg trace"),
            );
            assert_eq!(
                outcome,
                if read == 1_880 {
                    Ok(())
                } else {
                    Err(super::HLS_SEGMENT_LOSS.into())
                }
            );
        }
    }

    #[test]
    fn delegated_hls_consumes_avio_statistics_at_an_untracked_http_close() {
        let mut diagnostics = super::DownloadDiagnostics::default();
        for line in [
            "[in#0/hls @ 12ab] [verbose] HLS request for url 'https://local/segment.ts', offset 0, playlist 0",
            "[in#0/hls @ 12ab] [info] Opening 'https://local/segment.ts' for reading",
            "[https @ 100] [trace] http_code=200",
            "[https @ 100] [trace] header='Content-Length: 300'",
            "[AVIOContext @ 201] [verbose] Statistics: 16 bytes read, 0 seeks",
            "[tls @ 202] [debug] Closing transport",
            "[https @ 200] [debug] Statistics: 1 connection, 1 request, 0 retries",
            "[https @ 100] [debug] Statistics: 1 connection, 1 request, 0 retries",
        ] {
            diagnostics.stderr(line.into(), |_| panic!("private FFmpeg trace")).unwrap();
        }
        assert_eq!(diagnostics.finish(), Ok(()));
    }

    #[test]
    fn delegated_hls_accepts_nonempty_close_delimited_responses_only() {
        for (status, framing, offset, reject) in [
            (200, None, 9964, false),
            (200, None, 0, true),
            (
                200,
                Some("Content-Length: 18446744073709551615"),
                9964,
                true,
            ),
            (200, Some("Transfer-Encoding: chunked"), 9964, true),
            (206, None, 9964, true),
        ] {
            let mut diagnostics = super::DownloadDiagnostics::default();
            for line in [
                "[in#0/hls @ 0x12ab] [verbose] HLS request for url 'https://media.example/segment.ts', offset 0, playlist 0".into(),
                format!("[https @ 0x100] [trace] http_code={status}"),
            ] {
                diagnostics.stderr(line, |_| panic!("private FFmpeg trace")).unwrap();
            }
            if let Some(header) = framing {
                diagnostics
                    .stderr(format!("[https @ 0x100] [trace] header='{header}'"), |_| {
                        panic!("private FFmpeg trace")
                    })
                    .unwrap();
            }
            diagnostics
                .stderr("[https @ 0x100] [trace] header=''".into(), |_| {
                    panic!("private FFmpeg trace")
                })
                .unwrap();
            let outcome = diagnostics.stderr(
                format!(
                    "[https @ 0x100] [error] Stream ends prematurely at {offset}, should be {}",
                    u64::MAX
                ),
                |_| panic!("private FFmpeg trace"),
            );
            assert_eq!(
                outcome,
                if reject {
                    Err(super::HLS_SEGMENT_LOSS.into())
                } else {
                    Ok(())
                },
                "{status}, {framing:?}, {offset}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "Requires prepared platform yt-dlp and FFmpeg runtime; run explicitly with --ignored"]
    async fn native_hls_checks_segments_and_normalizes_complete_audio() {
        check_hls_fixtures(false).await;
    }

    #[tokio::test]
    #[ignore = "Requires prepared platform yt-dlp and FFmpeg runtime; run explicitly with --ignored"]
    async fn native_fragmented_mp4_checks_ranges_and_payloads() {
        check_hls_fixtures(true).await;
    }

    async fn check_hls_fixtures(fragmented: bool) {
        use std::{
            collections::HashMap, net::Ipv4Addr, path::Path, process::Command,
            sync::atomic::AtomicUsize, time::Duration,
        };
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let platform = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        let runtime = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("runtime")
            .join(platform);
        let ffmpeg = runtime.join(crate::paths::exe_name("ffmpeg"));
        let yt_dlp = runtime.join(crate::paths::exe_name("yt-dlp"));
        let root = tempfile::tempdir().unwrap();
        let status = Command::new(&ffmpeg)
            .current_dir(root.path())
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=6:sample_rate=44100",
                "-c:a",
                "aac",
                "-f",
                "hls",
                "-hls_time",
                "1",
                "-hls_list_size",
                "0",
                "fixture.m3u8",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        // Generate an independent AES-128 rendition with the bundled FFmpeg.
        fs::write(
            root.path().join("fixture.key"),
            uuid::Uuid::new_v4().as_bytes(),
        )
        .unwrap();
        fs::write(root.path().join("keyinfo"), "fixture.key\nfixture.key\n").unwrap();
        assert!(Command::new(&ffmpeg)
            .current_dir(root.path())
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=6:sample_rate=44100",
                "-c:a",
                "aac",
                "-f",
                "hls",
                "-hls_time",
                "1",
                "-hls_list_size",
                "0",
                "-hls_key_info_file",
                "keyinfo",
                "encrypted.m3u8"
            ])
            .status()
            .unwrap()
            .success());
        for (playlist, encrypted) in [("rounded.m3u8", false), ("rounded-aes.m3u8", true)] {
            let mut generate = Command::new(&ffmpeg);
            generate.current_dir(root.path()).args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=5.75:sample_rate=44100",
                "-c:a",
                "aac",
                "-f",
                "hls",
                "-hls_flags",
                "round_durations",
                "-hls_time",
                "1",
                "-hls_list_size",
                "0",
            ]);
            if encrypted {
                generate.args(["-hls_key_info_file", "keyinfo"]);
            }
            assert!(generate.arg(playlist).status().unwrap().success());
            let manifest = fs::read_to_string(root.path().join(playlist)).unwrap();
            assert_eq!(manifest.matches("#EXTINF:1,").count(), 6);
        }
        // Change frequency throughout the recording so swapping equal-length
        // objects preserves duration but changes the actual decoded content.
        for (name, segment, duration, rounded) in [
            ("sweep", "1", "6", false),
            ("slow", "1.3", "6", true),
            ("fast", "0.86", "6", true),
            ("tiny", "0.12", "6", false),
            ("mini", "0.35", "1.06", false),
        ] {
            let mut generate = Command::new(&ffmpeg);
            generate.current_dir(root.path()).args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!(
                    "aevalsrc=0.1*sin(2*PI*(300*t+50*t*t)):duration={duration}:sample_rate=44100"
                ),
                "-c:a",
                "aac",
                "-f",
                "hls",
                "-hls_time",
                segment,
                "-hls_list_size",
                "0",
            ]);
            if rounded {
                generate.args(["-hls_flags", "round_durations"]);
            }
            assert!(generate
                .arg(format!("{name}.m3u8"))
                .status()
                .unwrap()
                .success());
        }
        for (name, audio) in [("mux", "5.3"), ("muxcontrol", "6"), ("vfr", "6")] {
            assert!(Command::new(&ffmpeg)
                .current_dir(root.path())
                .args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=size=160x120:duration=6:rate=25",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=duration={audio}"),
                    "-vf",
                    if name == "vfr" {
                        r"select=not(between(t\,2\,2.5))"
                    } else {
                        "null"
                    },
                    "-fps_mode",
                    "vfr",
                    "-c:v",
                    "mpeg2video",
                    "-g",
                    "25",
                    "-c:a",
                    "aac",
                    "-f",
                    "hls",
                    "-hls_time",
                    "1",
                    "-hls_list_size",
                    "0",
                    &format!("{name}.m3u8"),
                ])
                .status()
                .unwrap()
                .success());
        }
        for (file, duration, segment, flags) in [
            ("single.m3u8", "6", "1", "single_file"),
            ("large.m3u8", "36", "3", "single_file"),
            ("fragment.m3u8", "5.8", "1", "round_durations"),
            ("replacement.m4a", "5.2", "", ""),
        ] {
            let mut generate = Command::new(&ffmpeg);
            generate.current_dir(root.path()).args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=duration={duration}"),
                "-c:a",
                "aac",
            ]);
            if file.ends_with(".m3u8") {
                generate.args([
                    "-f",
                    "hls",
                    "-hls_time",
                    segment,
                    "-hls_list_size",
                    "0",
                    "-hls_segment_type",
                    "fmp4",
                    "-hls_flags",
                    flags,
                ]);
            }
            assert!(generate.arg(file).status().unwrap().success());
        }
        let mut fixture: HashMap<_, _> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().into_string().unwrap(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .collect();
        assert!(fixture.contains_key("sweep6.ts"));
        let version3 = std::str::from_utf8(&fixture["rounded.m3u8"])
            .unwrap()
            .replace("#EXT-X-VERSION:2", "#EXT-X-VERSION:3");
        assert!(version3.contains("#EXT-X-VERSION:3"));
        let unrelated = version3.replace("rounded4.ts\n", "rounded4.ts\n#EXT-X-DISCONTINUITY\n");
        assert_ne!(unrelated, version3);
        fixture.insert("unrelated.m3u8".into(), unrelated.into_bytes());
        fixture.insert("v3.m3u8".into(), version3.into_bytes());
        // Three independent, timestamp-resetting sections.
        let section = "#EXTINF:1,\nsweep0.ts\n#EXTINF:1,\nsweep1.ts\n";
        let sections = [section; 3].join("#EXT-X-DISCONTINUITY\n");
        fixture.insert(
            "disco.m3u8".into(),
            format!(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n{sections}#EXT-X-ENDLIST\n"
            )
            .into_bytes(),
        );
        assert!(fixture.contains_key("fixture1.ts"));
        let playlist = std::str::from_utf8(&fixture["fixture.m3u8"]).unwrap();
        let mut ranges = String::new();
        let mut combined = Vec::new();
        for line in playlist.lines() {
            if let Some(segment) = fixture.get(line) {
                ranges.push_str(&format!(
                    "#EXT-X-BYTERANGE:{}@{}\nrange.ts\n",
                    segment.len(),
                    combined.len()
                ));
                combined.extend_from_slice(segment);
            } else {
                ranges.push_str(line);
                ranges.push('\n');
            }
        }
        fixture.insert("range.m3u8".into(), ranges.into_bytes());
        fixture.insert("range.ts".into(), combined);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let missing_requests = Arc::new(AtomicUsize::new(0));
        let observed = missing_requests.clone();
        let transient_requests = Arc::new(AtomicUsize::new(0));
        let transient = transient_requests.clone();
        let server = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let response = async {
                    let mut stream = BufReader::new(stream);
                    let mut request = String::new();
                    if stream.read_line(&mut request).await? == 0 {
                        return Ok(());
                    }
                    let path = request.split_whitespace().nth(1).unwrap_or_default();
                    let (route, file) = path
                        .trim_start_matches('/')
                        .split_once('/')
                        .unwrap_or_default();
                    let (file, query) = file.split_once('?').unwrap_or((file, ""));
                    let data = if route == "repeat" && file == "sweep2.ts" {
                        fixture.get("sweep1.ts")
                    } else if route == "swap" && file == "sweep2.ts" {
                        fixture.get("sweep3.ts")
                    } else if route == "swap" && file == "sweep3.ts" {
                        fixture.get("sweep2.ts")
                    } else if route == "broken" && file == "fixture1.ts" {
                        observed.fetch_add(1, Ordering::Relaxed);
                        None
                    } else {
                        fixture.get(file)
                    };
                    let mut header = String::new();
                    let mut range = None;
                    let mut has_private_header = false;
                    loop {
                        header.clear();
                        if stream.read_line(&mut header).await? == 0 {
                            return Ok(());
                        }
                        if header == "\r\n" {
                            break;
                        }
                        has_private_header |= header.trim_end().eq_ignore_ascii_case("Authorization: Bearer private-request");
                        if let Some((start, end)) = header
                            .strip_prefix("Range: bytes=")
                            .and_then(|value| value.trim_end().split_once('-'))
                        {
                            range = start.parse::<usize>().ok().zip(end.parse::<usize>().ok());
                        }
                    }
                    if route == "unavailable" {
                        return stream.get_mut().write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ).await;
                    }
                    if route == "native-transient" && file == "fixture0.ts"
                        && transient.fetch_add(1, Ordering::Relaxed) == 0
                    {
                        return stream.get_mut().write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ).await;
                    }
                    if route == "forbidden" {
                        assert_eq!(query, "token=private-url");
                        assert!(has_private_header);
                    }
                    if file == "fixture1.ts" && matches!(route, "no-content" | "reset-content" | "missing-location") {
                        let status = match route {
                            "no-content" => "204 No Content",
                            "reset-content" => "205 Reset Content",
                            _ => "302 Found",
                        };
                        return stream.get_mut().write_all(format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ).as_bytes()).await;
                    }
                    if route.starts_with("redirect-") && file == "fixture1.ts" && query.is_empty() {
                        let redirect = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{address}/{route}/{file}?target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        return stream.get_mut().write_all(redirect.as_bytes()).await;
                    }
                    if matches!(file, "range.ts" | "single.m4s" | "large.m4s") {
                        let body = data.expect("range fixture");
                        let (start, end) = range.expect("bounded HLS range");
                        let bytes = &body[start..=end];
                        if file == "large.m4s" {
                            let head = format!("HTTP/1.1 206 Partial Content\r\nConnection: close\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\n\r\n", bytes.len(), body.len());
                            stream.get_mut().write_all(head.as_bytes()).await?;
                            return stream.get_mut().write_all(bytes).await;
                        }
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes {start}-{end}/{}\r\n\r\n{:x}\r\n",
                            body.len(), bytes.len(),
                        );
                        let mut response = head.into_bytes();
                        if route == "range-truncated" || (route == "single-short" && start > 0) {
                            response.extend_from_slice(&bytes[..bytes.len().saturating_sub(188)]);
                        } else {
                            response.extend_from_slice(bytes);
                            response.extend_from_slice(b"\r\n0\r\n\r\n");
                        }
                        return stream.get_mut().write_all(&response).await;
                    }
                    let html = b"<html>Service unavailable</html>".repeat(20);
                    let (status, body) = match (route, file, data) {
                        ("rounded-header", "rounded5.ts", Some(data)) => ("200 OK", &data[..188*3]),
                        ("fragment-loss", "fragment5.m4s", _)
                        | ("rounded-head", "rounded0.ts", _) | ("rounded-end", "rounded5.ts", _)
                        | ("rounded-two", "rounded4.ts" | "rounded5.ts", _)
                        | ("unrelated", "rounded2.ts", _) =>
                            ("200 OK", html.as_slice()),
                        ("status203", "fixture1.ts", Some(data)) => ("203 Non-Authoritative Information", data.as_slice()),
                        ("slow-loss", "slow1.ts", _) | ("tiny-loss", "tiny10.ts", _) | ("tail-loss", "sweep6.ts", _)
                        | ("mini-loss", "mini1.ts", _) | ("mux-loss", "mux1.ts", _)
                        | ("html" | "native-html", "fixture1.ts", _) | ("rounded-html", "rounded1.ts", _) =>
                            ("200 OK", b"<html>Service unavailable</html>".as_slice()),
                        ("forbidden", "fixture.m3u8", _) => ("403 Forbidden", &[][..]),
                        ("empty" | "chunked-empty" | "closed-empty", "fixture1.ts", Some(_)) => {
                            ("200 OK", &[][..])
                        }
                        (_, _, Some(data)) => ("200 OK", data.as_slice()),
                        (_, _, None) => ("404 Not Found", &[][..]),
                    };
                    let mut response =
                        format!("HTTP/1.1 {status}\r\nConnection: close\r\n").into_bytes();
                    if route == "forbidden" {
                        response.extend_from_slice(b"X-Fixture-Response: private-response\r\n");
                    }
                    let reset_before_body = route.ends_with("reset-before-body");
                    let aes_reset = route == "aes-reset" && file == "encrypted1.ts";
                    let partial_reset = matches!(route, "reset" | "redirect-reset" | "closed-reset" | "closed-cancel");
                    let short_object = matches!(route, "short" | "native-short" | "chunked-short");
                    let transmitted = if reset_before_body && file == "fixture1.ts" {
                        &body[..0]
                    } else if aes_reset || ((partial_reset || short_object || matches!(route, "truncated" | "chunked-truncated" | "redirect-reset-tail"))
                        && file == "fixture1.ts")
                    {
                        // End at an AAC PES boundary so FFmpeg can remux the packets it received.
                        const TS_PACKET_BYTES: usize = 188;
                        let plain = &fixture["fixture1.ts"];
                        let boundary = if partial_reset || short_object || aes_reset { plain.len() / 2 } else { plain.len() };
                        let last_pes_start = plain
                            .chunks_exact(TS_PACKET_BYTES)
                            .take(boundary / TS_PACKET_BYTES)
                            .rposition(|packet| packet[1] & 0x5f == 0x41 && packet[2] == 0)
                            .expect("fixture includes an AAC PES start on PID 0x100");
                        assert!(last_pes_start > 0);
                        let end = last_pes_start * TS_PACKET_BYTES;
                        &body[..if aes_reset { end.next_multiple_of(16) } else { end }]
                    } else {
                        body
                    };
                    if route.starts_with("chunked") && file == "fixture1.ts" {
                        response.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
                        if route == "chunked-truncated" {
                            response.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
                            response.extend_from_slice(transmitted);
                        } else {
                            for chunk in transmitted.chunks(2_048) {
                                response
                                    .extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                                response.extend_from_slice(chunk);
                                response.extend_from_slice(b"\r\n");
                            }
                            if route != "chunked-no-terminator" && !reset_before_body {
                                response.extend_from_slice(b"0\r\n\r\n");
                            }
                        }
                    } else if (route.starts_with("closed-") && file == "fixture1.ts") || (route=="closed-rounded" && file=="rounded1.ts") {
                        response.extend_from_slice(b"\r\n");
                        response.extend_from_slice(transmitted);
                    } else {
                        response.extend_from_slice(
                            format!("Content-Length: {}\r\n\r\n", if short_object { transmitted.len() } else { body.len() }).as_bytes(),
                        );
                        response.extend_from_slice(transmitted);
                    }
                    stream.get_mut().write_all(&response).await?;
                    if aes_reset || ((reset_before_body || partial_reset || route == "redirect-reset-tail") && file == "fixture1.ts") {
                        // Let FFmpeg read the headers and any partial body before the RST.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        stream.get_ref().set_zero_linger()?;
                    }
                    Ok(())
                }
                .await;
                if let Err(error) = response {
                    // Aborting a rejected download can close an in-flight
                    // prefetch while the fixture reads or writes its socket.
                    assert!(
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::BrokenPipe
                        ),
                        "fixture connection: {error}"
                    );
                }
            }
        });

        let result = tokio::task::spawn_blocking(move || {
            for (route, reject) in [
                ("cache-switch", false),
                ("fragment", false),
                ("fragment-loss", true),
                ("large", false),
                ("single", false),
                ("single-short", true),
                ("rounded-head", true),
                ("rounded-end", true),
                ("rounded-two", true),
                ("rounded-header", true),
                ("unrelated", true),
                ("vfr", false),
                ("native-transient", false),
                ("mux", false),
                ("muxcontrol", false),
                ("mux-loss", true),
                ("tail-loss", true),
                ("sweep", false),
                ("repeat", true),
                ("swap", true),
                ("disco", false),
                ("slow", false),
                ("slow-loss", true),
                ("fast", false),
                ("v3", false),
                ("tiny", false),
                ("tiny-loss", true),
                ("mini", false),
                ("mini-loss", true),
                ("short", true),
                ("chunked-short", true),
                ("html", true),
                ("native-short", true),
                ("native-html", true),
                ("native-complete", false),
                ("status203", false),
                ("closed-cancel", true),
                ("rounded", false),
                ("rounded-aes", false),
                ("closed-rounded", false),
                ("rounded-html", true),
                ("reset-content", true),
                ("missing-location", true),
                ("no-content", true),
                ("closed-reset", true),
                ("aes-complete", false),
                ("aes-reset", true),
                ("redirect-complete", false),
                ("redirect-reset", true),
                ("redirect-reset-tail", true),
                ("chunked-reset-before-body", true),
                ("closed-reset-before-body", true),
                ("complete", false),
                ("chunked-complete", false),
                ("closed-complete", false),
                ("range-complete", false),
                ("broken", true),
                ("empty", true),
                ("chunked-empty", true),
                ("chunked-truncated", true),
                ("chunked-no-terminator", true),
                ("range-truncated", true),
                ("closed-empty", true),
                ("truncated", true),
                ("reset", true),
                ("reset-before-body", true),
                ("forbidden", false),
            ] {
                if fragmented
                    != matches!(
                        route,
                        "fragment" | "fragment-loss" | "large" | "single" | "single-short"
                    )
                {
                    continue;
                }
                let job = root.path().join(route);
                let _guard = JobDirectoryGuard::create(job.clone()).unwrap();
                let rounded = route.contains("rounded");
                let expected = match route {
                    "fragment" => 5.828,
                    "large" => 36.023,
                    "v3" => 5.78175,
                    "mini" => 1.091,
                    "mux" => 5.341,
                    "disco" => 6.06,
                    _ if rounded => 5.78175,
                    _ => 6.03719,
                };
                let extra_manifest = match route {
                    "fragment" | "fragment-loss" => Some("fragment.m3u8"),
                    "large" => Some("large.m3u8"),
                    "single" | "single-short" => Some("single.m3u8"),
                    "unrelated" => Some("unrelated.m3u8"),
                    "vfr" => Some("vfr.m3u8"),
                    "sweep" | "repeat" | "swap" | "tail-loss" => Some("sweep.m3u8"),
                    "slow" | "slow-loss" => Some("slow.m3u8"),
                    "tiny" | "tiny-loss" => Some("tiny.m3u8"),
                    "mini" | "mini-loss" => Some("mini.m3u8"),
                    "mux" | "mux-loss" => Some("mux.m3u8"),
                    "muxcontrol" => Some("muxcontrol.m3u8"),
                    "fast" => Some("fast.m3u8"),
                    "disco" => Some("disco.m3u8"),
                    "v3" => Some("v3.m3u8"),
                    _ => None,
                };
                let playlist = if let Some(name) = extra_manifest {
                    name
                } else if route == "rounded-aes" {
                    "rounded-aes.m3u8"
                } else if rounded {
                    "rounded.m3u8"
                } else if route.starts_with("aes-") {
                    "encrypted.m3u8"
                } else if route.starts_with("range-") {
                    "range.m3u8"
                } else {
                    "fixture.m3u8"
                };
                let query = if route == "forbidden" {
                    "?token=private-url"
                } else {
                    ""
                };
                let url = format!("http://{address}/{route}/{playlist}{query}");
                let inspected = if route.starts_with("mini") {
                    1.06
                } else if route == "large" {
                    36.0
                } else {
                    6.0
                };
                let info = job.join("fixture-info.json");
                let mut fixture_info = serde_json::json!({
                    "id": "fixture", "title": "fixture", "ext": "mp4", "protocol": "m3u8",
                    "url": url, "webpage_url": url, "duration": inspected,
                });
                if route.starts_with("native-") {
                    fixture_info["protocol"] = serde_json::json!("m3u8_native");
                }
                if route == "forbidden" {
                    fixture_info["http_headers"] =
                        serde_json::json!({"Authorization": "Bearer private-request"});
                }
                fs::write(&info, serde_json::to_vec(&fixture_info).unwrap()).unwrap();
                let mut request = TranscriptRequest {
                    url,
                    title: "HLS fixture".into(),
                    channel: String::new(),
                    duration: inspected,
                    cookies_path: None,
                    backend: "cpu".into(),
                    compute_device_id: None,
                    language: "auto".into(),
                    model_id: "base".into(),
                    keep_audio: false,
                };
                super::write_audio_cache_metadata(&job, &request, false).unwrap();
                let mut command = Command::new(&yt_dlp);
                crate::sources::configure_yt_dlp_ffmpeg(&mut command, &ffmpeg);
                command
                    .current_dir(&job)
                    .args([
                        "--ignore-config",
                        "--no-plugin-dirs",
                        "--no-cache-dir",
                        "--proxy",
                        "",
                        "--quiet",
                        "--part",
                        "-o",
                        "source.%(ext)s",
                        "--load-info-json",
                    ])
                    .arg(&info);
                if extra_manifest.is_some()
                    || matches!(
                        route,
                        "complete"
                            | "short"
                            | "chunked-short"
                            | "html"
                            | "status203"
                            | "native-short"
                            | "native-html"
                            | "native-complete"
                            | "rounded"
                            | "rounded-aes"
                            | "closed-rounded"
                            | "rounded-html"
                            | "closed-complete"
                            | "aes-complete"
                            | "aes-reset"
                            | "reset-content"
                            | "missing-location"
                            | "closed-reset"
                            | "reset"
                            | "chunked-reset-before-body"
                            | "closed-reset-before-body"
                            | "reset-before-body"
                    )
                {
                    let probe = tempfile::tempdir().unwrap();
                    let mut probe_command = Command::new(&yt_dlp);
                    crate::sources::configure_yt_dlp_ffmpeg(&mut probe_command, &ffmpeg);
                    probe_command
                        .current_dir(probe.path())
                        .args([
                            "--ignore-config",
                            "--no-plugin-dirs",
                            "--no-cache-dir",
                            "--proxy",
                            "",
                            "--quiet",
                            "--no-progress",
                            "--retries",
                            "0",
                            "--fragment-retries",
                            "0",
                            "--max-filesize",
                            "32M",
                            "-o",
                            "-",
                            "--load-info-json",
                        ])
                        .arg(&info);
                    let duration = crate::sources::checked_probe_download(
                        probe_command,
                        probe.path(),
                        &ffmpeg,
                        &Arc::new(Mutex::new(None)),
                        &Arc::new(AtomicBool::new(false)),
                    );
                    if reject {
                        assert_eq!(
                            duration,
                            Err(super::HLS_SEGMENT_LOSS.into()),
                            "probe {route}"
                        );
                    } else {
                        assert!(
                            (duration.unwrap_or_else(|e| panic!("probe {route}: {e}")) - expected)
                                .abs()
                                < 0.05,
                            "probe {route}"
                        );
                    }
                }
                if route == "closed-cancel" {
                    command.args([
                        "--continue",
                        "--no-simulate",
                        "--print",
                        super::DOWNLOADED_FILE_TEMPLATE,
                    ]);
                    let cancel = AtomicBool::new(false);
                    let mut stdout = Vec::new();
                    let first = super::run_checked_download(
                        &job,
                        &mut command,
                        Some(Duration::from_secs(20)),
                        &cancel,
                        |_| Ok(()),
                        |event| {
                            if let crate::process::OutputEvent::Data(
                                crate::process::OutputStream::Stdout,
                                bytes,
                            ) = event
                            {
                                stdout.extend_from_slice(bytes);
                                if String::from_utf8_lossy(&stdout)
                                    .contains(super::DOWNLOADED_FILE_MARKER)
                                {
                                    cancel.store(true, Ordering::SeqCst);
                                }
                            }
                            Ok(())
                        },
                    );
                    assert!(cancel.load(Ordering::SeqCst));
                    assert!(first.unwrap_err().contains("dibatalkan"));
                    assert!(job.join("source.mp4").exists());
                    assert!(!job.join(super::DOWNLOAD_COVERAGE).exists());
                    assert!(!super::has_saved_download(&job).unwrap());
                    assert!(
                        find_reusable_audio_job(root.path(), &mut request, &HashSet::new())
                            .unwrap()
                            .is_none()
                    );
                    let retry = super::run_checked_download(
                        &job,
                        &mut command,
                        Some(Duration::from_secs(20)),
                        &AtomicBool::new(false),
                        |_| panic!("must not reuse an unchecked final file"),
                        |_| Ok(()),
                    );
                    assert!(retry.unwrap_err().contains("status unduhan"));
                    assert!(!job.join("source.mp4").exists());
                    assert!(!job.join(super::AUDIO_CACHE_METADATA_FILE).exists());
                    continue;
                }
                let mut stderr = Vec::new();
                let outcome = super::run_checked_download(
                    &job,
                    &mut command,
                    Some(Duration::from_secs(20)),
                    &AtomicBool::new(false),
                    |_| Ok(()),
                    |event| {
                        if let crate::process::OutputEvent::Data(
                            crate::process::OutputStream::Stderr,
                            bytes,
                        ) = event
                        {
                            stderr.extend_from_slice(bytes);
                        }
                        Ok(())
                    },
                );
                if route == "forbidden" {
                    assert!(!outcome.unwrap().success());
                    let stderr = String::from_utf8(stderr).unwrap();
                    assert!(stderr.contains("HTTP 403"), "{stderr}");
                    for secret in [
                        "http://",
                        "private-url",
                        "Authorization",
                        "private-request",
                        "X-Fixture-Response",
                        "private-response",
                    ] {
                        assert!(!stderr.contains(secret), "private diagnostic: {stderr}");
                    }
                    continue;
                }
                let outcome = outcome.and_then(|status| {
                    if !status.success() {
                        return Ok(status);
                    }
                    if route == "short" || route == "complete" || route == "mux" {
                        // Simulate a cancelled normalization. On retry yt-dlp
                        // reuses the file and supplies no new playlist trace.
                        assert!(super::has_saved_download(&job).unwrap());
                        let retry = super::run_checked_download(
                            &job,
                            &mut command,
                            Some(Duration::from_secs(20)),
                            &AtomicBool::new(false),
                            |_| Ok(()),
                            |_| Ok(()),
                        )?;
                        assert!(retry.success());
                    }
                    let output = job.join("audio.wav");
                    let (decoded, stderr) = crate::process::run_with_timeout_captured_cancelable(
                        &mut super::ffmpeg_command(
                            &ffmpeg,
                            &job.join("source.mp4"),
                            &output,
                            inspected,
                        ),
                        Duration::from_secs(10),
                        4096,
                        &AtomicBool::new(false),
                    )
                    .unwrap();
                    assert!(decoded.success(), "{route}: {stderr}");
                    let audio =
                        checkpoint::PcmAudio::inspect(&output, inspected, || false).unwrap();
                    super::verify_normalized_download(&job, audio.duration_seconds(), || {
                        crate::sources::probe_local_duration(
                            &ffmpeg,
                            &job.join("source.mp4"),
                            &Arc::new(Mutex::new(None)),
                            &Arc::new(AtomicBool::new(false)),
                        )
                    })?;
                    if route == "sweep" {
                        let samples = fs::read(&output).unwrap();
                        let crossings: Vec<_> = samples
                            .chunks_exact(2)
                            .map(|b| i16::from_le_bytes([b[0], b[1]]))
                            .collect::<Vec<_>>()
                            .chunks_exact(16000)
                            .map(|part| part.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count())
                            .collect();
                        assert_eq!(crossings.len(), 6);
                        assert!(
                            crossings.windows(2).all(|w| w[1] > w[0] + 80),
                            "{crossings:?}"
                        );
                    }
                    assert!(
                        (audio.duration_seconds() - expected).abs() < 0.05,
                        "{route}"
                    );
                    Ok(status)
                });
                if reject {
                    assert_eq!(outcome, Err(super::HLS_SEGMENT_LOSS.into()), "{route}");
                    assert!(!job.join("audio.wav").exists(), "{route}");
                    assert!(!job.join(super::DOWNLOAD_COVERAGE).exists(), "{route}");
                    assert!(!super::has_saved_download(&job).unwrap(), "{route}");
                    assert!(
                        !job.join(super::AUDIO_CACHE_METADATA_FILE).exists(),
                        "{route}"
                    );
                    assert!(
                        fs::read_dir(&job).unwrap().all(|entry| !entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with("source.")),
                        "{route}"
                    );
                } else {
                    assert!(outcome
                        .unwrap_or_else(|error| panic!("{route}: {error}"))
                        .success());
                    assert!(super::has_saved_download(&job).unwrap());
                }
                if route == "cache-switch" {
                    let receipt = job.join(super::DOWNLOAD_COVERAGE);
                    let before = fs::read(&receipt).unwrap();
                    let retry = |mut cmd: Command| {
                        cmd.current_dir(&job).args([
                            "--ignore-config",
                            "--no-plugin-dirs",
                            "--no-cache-dir",
                            "--proxy",
                            "",
                            "--quiet",
                            "--retries",
                            "0",
                            "--extractor-retries",
                            "0",
                            "--no-simulate",
                            "--print",
                            super::DOWNLOADED_FILE_TEMPLATE,
                            "-o",
                            "source.%(ext)s",
                        ]);
                        super::run_checked_download(
                            &job,
                            &mut cmd,
                            Some(Duration::from_secs(20)),
                            &AtomicBool::new(false),
                            |_| Ok(()),
                            |_| Ok(()),
                        )
                        .unwrap()
                    };
                    let mut unavailable = Command::new(&yt_dlp);
                    unavailable.arg(format!("http://{address}/unavailable/index.html"));
                    assert!(!retry(unavailable).success());
                    assert_eq!(fs::read(&receipt).unwrap(), before);
                    assert!(super::has_saved_download(&job).unwrap());
                    assert!(matches!(
                        super::DownloadReceipt::read(&job).unwrap().coverage,
                        super::DownloadCoverage::Hls { .. }
                    ));
                    let mut direct = Command::new(&yt_dlp);
                    let replacement = format!("http://{address}/direct/replacement.m4a");
                    fs::write(
                        &info,
                        serde_json::to_vec(&serde_json::json!({
                            "id":"fixture", "title":"fixture", "ext":"m4a", "protocol":"http",
                            "url":replacement, "duration":6,
                        }))
                        .unwrap(),
                    )
                    .unwrap();
                    direct.arg("--load-info-json").arg(&info);
                    assert!(retry(direct).success());
                    assert_eq!(
                        fs::read(job.join("source.m4a")).unwrap(),
                        fs::read(root.path().join("replacement.m4a")).unwrap()
                    );
                    assert!(!job.join("source.mp4").exists());
                    assert!(matches!(
                        super::DownloadReceipt::read(&job).unwrap().coverage,
                        super::DownloadCoverage::Other
                    ));
                    super::verify_hls_coverage(&job, 5.2).unwrap();
                }
                assert_eq!(
                    find_reusable_audio_job(root.path(), &mut request, &HashSet::new())
                        .unwrap()
                        .is_some(),
                    !reject
                );
            }
        })
        .await;
        server.abort();
        result.unwrap();
        if !fragmented {
            assert_eq!(transient_requests.load(Ordering::Relaxed), 2);
            assert!(missing_requests.load(Ordering::Relaxed) > 0);
        }
    }

    #[test]
    fn download_size_check_tolerates_a_part_file_renamed_after_enumeration() {
        let job = tempfile::tempdir().unwrap();
        let part = job.path().join("source.m4a.part");
        let complete = job.path().join("source.m4a");
        fs::write(&part, b"audio").unwrap();
        assert_eq!(super::largest_download_file_bytes(job.path()).unwrap(), 5);

        let enumerated = fs::read_dir(job.path()).unwrap().next().unwrap().unwrap();
        fs::rename(&part, &complete).unwrap();
        assert_eq!(super::download_file_bytes(&enumerated.path()).unwrap(), 0);
        assert_eq!(super::largest_download_file_bytes(job.path()).unwrap(), 5);
        assert!(super::verified_download_path(job.path(), complete.to_str().unwrap(), 4).is_err());
    }

    #[test]
    fn qwen_cuda_dependencies_are_captured_once_and_released_after_cancellation() {
        let root = std::env::temp_dir().join(format!("qwen-cuda-reuse-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let engine = root.join("whisper-cli.exe");
        let dependency = root.join("cuda.dll");
        fs::write(&engine, b"trusted executable").unwrap();
        fs::write(&dependency, b"trusted dependency").unwrap();
        let cancelled = AtomicBool::new(false);
        crate::paths::write_runtime_manifest(&root, "whisper-cli.exe", "test", &cancelled).unwrap();
        let mut resolved_cuda = None;
        let mut captures = 0;
        for _section in 0..3 {
            let selection = super::resolve_engine(&mut resolved_cuda, &cancelled, || {
                captures += 1;
                Ok(super::ResolvedEngine {
                    selection: ("cuda".into(), engine.clone(), None, None),
                    cuda_uuid: None,
                    runtime: crate::runtime_snapshot::RuntimeSnapshot::capture(
                        &engine,
                        Some("test"),
                        &cancelled,
                    )?,
                })
            })
            .unwrap();
            assert_eq!(selection.1, engine);
        }
        assert_eq!(
            captures, 1,
            "later Qwen sections must not rehash the manifest"
        );
        #[cfg(windows)]
        assert!(fs::write(&dependency, b"changed").is_err());
        cancelled.store(true, Ordering::SeqCst);
        assert!(super::resolve_engine(&mut resolved_cuda, &cancelled, || {
            panic!("cancelled work must not capture another runtime")
        })
        .unwrap_err()
        .contains("dibatalkan"));
        drop(resolved_cuda);
        // Windows snapshot read locks must leave with the reservation as well.
        fs::write(&dependency, b"released").unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_cache_lookup_propagates_cancellation() {
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let error = super::find_reusable_audio_job_for_source(
            std::path::Path::new("unused-cancelled-cache"),
            "file:///unused.mp3",
            Some(1.0),
            &HashSet::new(),
            &cancelled,
            || false,
            None,
        )
        .err()
        .unwrap();
        assert_eq!(error, "Proses dibatalkan.");
    }

    #[test]
    fn media_command_cancellation_remains_recognizable_for_every_pipeline_worker() {
        for program in [
            "yt-dlp.exe",
            "ffmpeg.exe",
            "whisper-cli.exe",
            "whispertube.exe",
        ] {
            let program = std::ffi::OsStr::new(program);
            let cancelled = super::media_command_error(
                "Proses dibatalkan.".into(),
                program,
                b"native log",
                true,
            );
            assert_eq!(super::inference_error(cancelled), "Proses dibatalkan.");
            for token in [false, true] {
                let failure = super::media_command_error(
                    "watchdog timeout".into(),
                    program,
                    b"native log",
                    token,
                );
                assert!(!crate::io_cancel::is_cancellation_error(&failure));
                assert!(failure.contains("watchdog timeout"));
                assert!(failure.contains(program.to_str().unwrap()));
                assert_eq!(failure.contains("native log"), !token);
            }
        }
    }

    #[test]
    fn download_uses_the_reported_final_file_instead_of_an_old_source() {
        let root = tempfile::tempdir().unwrap();
        let job = root.path().join("job");
        fs::create_dir(&job).unwrap();
        let stale = job.join("source.aaa");
        let current = job.join("source.wav");
        let partial = job.join("source.wav.part");
        let external = root.path().join("source.wav");
        for path in [&stale, &current, &partial, &external] {
            fs::write(path, b"audio").unwrap();
        }
        assert_eq!(
            super::verified_download_path(&job, current.to_str().unwrap(), u64::MAX).unwrap(),
            fs::canonicalize(&current).unwrap()
        );
        for path in [&partial, &external] {
            assert!(super::verified_download_path(&job, path.to_str().unwrap(), u64::MAX).is_err());
        }
        assert!(super::verified_download_path(&job, current.to_str().unwrap(), 1).is_err());
    }

    #[test]
    fn cancellation_keeps_its_identity_while_inference_failures_keep_resume_context() {
        for error in [
            "Job dibatalkan.",
            "Transkripsi dibatalkan.",
            "Proses dibatalkan.",
        ] {
            assert_eq!(super::inference_error(error.into()), error);
        }
        let error = super::inference_error("Qwen: output repetition".into());
        assert!(error.starts_with("Qwen: output repetition"));
        assert!(error.contains("checkpoint"));
        for error in [
            "disk full",
            "log: Proses dibatalkan.",
            "Proses dibatalkan. Detail: failure",
        ] {
            assert!(!crate::io_cancel::is_cancellation_error(error));
        }
    }

    #[test]
    #[ignore = "Network QA for a public X multi-video post with no /video/N attachments"]
    fn native_x_playlist_selection_downloads_the_requested_audio() {
        use std::{process::Command, time::Duration};
        let ffmpeg = native_test_ffmpeg();
        let yt_dlp = ffmpeg.with_file_name(crate::paths::exe_name("yt-dlp"));
        let cancel = AtomicBool::new(false);
        let mut hashes = HashSet::new();
        for (index, id) in [(1, "1578400766095654915"), (2, "1578391494028890119")] {
            let job = tempfile::tempdir().unwrap();
            let url =
                format!("https://x.com/primevideouk/status/1578401165338976258#video={index}");
            let mut command = Command::new(&yt_dlp);
            crate::sources::configure_yt_dlp_ffmpeg(&mut command, &ffmpeg);
            super::configure_audio_format(&mut command, &url, crate::sources::AUDIO_FORMAT);
            command
                .current_dir(job.path())
                .args(crate::sources::YT_DLP_EXTRACTOR_ARGS)
                .args([
                    "--no-cache-dir",
                    "--no-playlist",
                    "--quiet",
                    "--no-simulate",
                    "--print",
                    "after_move:%(id)s",
                    "--print",
                    super::DOWNLOADED_FILE_TEMPLATE,
                    "--max-filesize",
                    "32M",
                    "--match-filter",
                ])
                .arg(crate::sources::download_media_filter(&url))
                .arg("-o")
                .arg(
                    job.path()
                        .join("source.%(protocol)s.%(format_id)s.%(language)s.%(ext)s"),
                )
                .args(crate::sources::media_url_args(&url));
            let mut output = Vec::new();
            let status = super::run_checked_download(
                job.path(),
                &mut command,
                Some(Duration::from_secs(60)),
                &cancel,
                |_| Ok(()),
                |event| {
                    if let crate::process::OutputEvent::Data(
                        crate::process::OutputStream::Stdout,
                        bytes,
                    ) = event
                    {
                        output.extend_from_slice(bytes);
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(status.success());
            assert!(String::from_utf8(output)
                .unwrap()
                .lines()
                .any(|line| line == id));
            let super::SavedDownload::Final(path) = super::saved_download(job.path()).unwrap()
            else {
                panic!("Expected one selected X video");
            };
            let wav = job.path().join("audio.wav");
            let (decoded, _) = crate::process::run_with_timeout_captured_cancelable(
                &mut super::ffmpeg_command(&ffmpeg, &path, &wav, 6.006),
                Duration::from_secs(15),
                4096,
                &cancel,
            )
            .unwrap();
            assert!(decoded.success());
            let pcm = checkpoint::PcmAudio::inspect(&wav, 6.006, || false).unwrap();
            assert!((pcm.duration_seconds() - 6.006).abs() < 0.05);
            super::verify_hls_coverage(job.path(), pcm.duration_seconds()).unwrap();
            assert!(hashes.insert(crate::io_cancel::file_sha256(&wav, &cancel).unwrap()));
        }
    }

    #[test]
    #[ignore = "Requires prepared platform yt-dlp runtime; run explicitly with --ignored"]
    fn native_vk_prefers_standalone_audio_without_changing_other_platforms() {
        use serde_json::json;
        let yt_dlp = native_test_ffmpeg().with_file_name(crate::paths::exe_name("yt-dlp"));
        let root = tempfile::tempdir().unwrap();
        let info = root.path().join("fixture.json");
        // Mirror VK's high HLS rendition (unknown codec and bitrate) and
        // audio-only HTTPS representations from its DASH manifest.
        let direct = json!({"format_id":"dash_sep-10","protocol":"https",
            "url":"https://example.invalid/audio.m4a","ext":"m4a","vcodec":"none",
            "acodec":"mp4a.40.2","abr":229.337,"asr":44100});
        let hls = json!({"format_id":"hls_fmp4-12_3-Audio","protocol":"m3u8_native",
            "url":"https://example.invalid/audio.m3u8","ext":"mp4","vcodec":"none",
            "format_note":"Audio, high","source_preference":4});
        for (url, formats, expected) in [
            (
                "https://vk.com/video1_2",
                json!([direct, hls]),
                "dash_sep-10",
            ),
            (
                "https://m.vk.com/video1_2",
                json!([hls]),
                "hls_fmp4-12_3-Audio",
            ),
            (
                "https://x.com/test/status/123",
                json!([direct, hls]),
                "hls_fmp4-12_3-Audio",
            ),
        ] {
            fs::write(
                &info,
                json!({"id":"fixture","title":"Fixture","extractor":"vk",
                "extractor_key":"VK","_format_sort_fields":["res","source"],"formats":formats})
                .to_string(),
            )
            .unwrap();
            let mut command = std::process::Command::new(&yt_dlp);
            super::configure_audio_format(&mut command, url, crate::sources::AUDIO_FORMAT);
            let output = command
                .args([
                    "--ignore-config",
                    "--no-plugin-dirs",
                    "--simulate",
                    "--print",
                    "%(format_id)s",
                    "--load-info-json",
                ])
                .arg(&info)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                expected,
                "{url}"
            );
        }
    }

    fn youtube_audio_fixture() -> serde_json::Value {
        serde_json::json!({
            "id": "YQSxSb3NIog", "extractor_key": "Youtube", "language": "id",
            "language_preference": -1, "quality": 3.0, "vcodec": "none",
            "acodec": "mp4a.40.2", "abr": 144.0, "asr": 44100, "audio_channels": 2
        })
    }

    #[test]
    fn youtube_https_preference_requires_matching_video_and_valid_audio_metadata() {
        use crate::sources::{YouTubeAudio, AUDIO_FORMAT};
        let track = youtube_audio_fixture();
        let inspected = YouTubeAudio::inspected(&track).unwrap();
        let url = "https://youtube.com/live/YQSxSb3NIog";
        assert_eq!(super::youtube_audio_format(url, None), AUDIO_FORMAT);
        for other in [
            "https://youtube.com/live/BoRq9jnGuYs",
            "https://example.org/live/YQSxSb3NIog",
            "https://youtube.com/@channel/live",
        ] {
            assert_eq!(
                super::youtube_audio_format(other, Some(&inspected)),
                AUDIO_FORMAT
            );
        }
        let selector = super::youtube_audio_format(url, Some(&inspected));
        assert!(selector.starts_with("bestaudio[protocol=https][language=id]"));
        assert!(selector.ends_with("/bestaudio/best"));
        for key in [
            "language",
            "quality",
            "abr",
            "audio_channels",
            "asr",
            "acodec",
            "language_preference",
        ] {
            let mut missing = track.clone();
            missing[key] = serde_json::Value::Null;
            assert!(YouTubeAudio::inspected(&missing).is_none(), "{key}");
        }
        for (key, invalid) in [
            ("language", "id]/best"),
            ("language", "und"),
            ("acodec", "aac][abr>0"),
            ("vcodec", "avc1"),
            ("extractor_key", "Generic"),
        ] {
            let mut bad = track.clone();
            bad[key] = serde_json::json!(invalid);
            assert!(YouTubeAudio::inspected(&bad).is_none());
        }
        let mut original = track;
        original["language_preference"] = serde_json::json!(10);
        assert!(YouTubeAudio::inspected(&original)
            .unwrap()
            .selector
            .contains("[language_preference>=10]"));
    }

    #[test]
    #[ignore = "Requires prepared platform yt-dlp runtime; run explicitly with --ignored"]
    fn native_youtube_https_only_for_matching_audio() {
        use serde_json::json;
        let yt_dlp = native_test_ffmpeg().with_file_name(crate::paths::exe_name("yt-dlp"));
        let root = tempfile::tempdir().unwrap();
        let info = root.path().join("fixture.json");
        let mut dash = youtube_audio_fixture();
        let inspected = crate::sources::YouTubeAudio::inspected(&dash).unwrap();
        let selector =
            super::youtube_audio_format("https://youtu.be/YQSxSb3NIog", Some(&inspected));
        // Even with different source preferences, yt-dlp can break ties by
        // protocol. The fallback must retain the inspected language and quality.
        dash.as_object_mut().unwrap().extend(
            json!({
                "format_id":"dash","protocol":"http_dash_segments","ext":"m4a",
                "url":"https://example.invalid/dash","source_preference":10
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let mut direct = dash.clone();
        direct["format_id"] = json!("direct");
        direct["protocol"] = json!("https");
        direct["url"] = json!("https://example.invalid/direct");
        direct["source_preference"] = json!(0);
        for (change, expected) in [
            (json!({}), "direct"),
            (json!({"language":"en"}), "dash"),
            (json!({"language":null}), "dash"),
            (json!({"quality":2}), "dash"),
            (json!({"abr":96}), "dash"),
            (json!({"asr":22050}), "dash"),
            (json!({"audio_channels":1}), "dash"),
            (json!({"acodec":"mp4a.40.5"}), "dash"),
            (json!({"preference":-10}), "dash"),
            (json!(null), "dash"),
        ] {
            let mut formats = vec![dash.clone()];
            if let Some(fields) = change.as_object() {
                let mut candidate = direct.clone();
                candidate.as_object_mut().unwrap().extend(fields.clone());
                formats.push(candidate);
            }
            fs::write(
                &info,
                json!({"id":"YQSxSb3NIog","title":"Fixture",
                "extractor":"youtube","extractor_key":"Youtube","formats":formats})
                .to_string(),
            )
            .unwrap();
            let mut command = std::process::Command::new(&yt_dlp);
            command
                .args([
                    "--ignore-config",
                    "--no-plugin-dirs",
                    "--simulate",
                    "--print",
                    "%(format_id)s",
                    "-f",
                    selector,
                    "--concurrent-fragments",
                    super::YOUTUBE_FRAGMENTS,
                    "--load-info-json",
                ])
                .arg(&info);
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{change}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                expected,
                "{change}"
            );
        }
    }

    #[test]
    fn youtube_download_rechecks_live_state_and_duration_before_accepting_replay_audio() {
        let url = "https://youtube.com/watch?v=kNhgpKpGxV4";
        let metadata = serde_json::json!({
            "duration": 3788, "is_live": false,
            "live_status": "post_live", "extractor_key": "Youtube"
        });
        for status in ["post_live", "was_live", "not_live"] {
            let mut value = metadata.clone();
            value["live_status"] = serde_json::json!(status);
            assert_eq!(
                super::validate_youtube_download_metadata(&value.to_string(), url, 3788.0),
                Ok(if status == "not_live" {
                    super::DownloadTiming::Inspected
                } else {
                    super::DownloadTiming::YouTubeReplay
                })
            );
        }
        for (key, value) in [
            ("duration", serde_json::Value::Null),
            ("duration", serde_json::json!(0)),
            ("duration", serde_json::json!(28801)),
            ("duration", serde_json::json!(4000)),
            ("is_live", serde_json::json!(true)),
            ("is_live", serde_json::Value::Null),
            ("live_status", serde_json::json!("is_upcoming")),
            ("live_status", serde_json::json!("is_live")),
            ("extractor_key", serde_json::json!("Generic")),
        ] {
            let mut invalid = metadata.clone();
            invalid[key] = value;
            assert!(
                super::validate_youtube_download_metadata(&invalid.to_string(), url, 3788.0)
                    .is_err()
            );
        }
        assert!(super::validate_youtube_download_metadata("invalid json", url, 3788.0).is_err());
        let mut revised = metadata.clone();
        revised["id"] = serde_json::json!("kNhgpKpGxV4");
        for link in [
            url,
            "https://youtu.be/kNhgpKpGxV4?t=1",
            "https://www.youtube.com/live/kNhgpKpGxV4",
        ] {
            for status in ["post_live", "was_live"] {
                revised["live_status"] = serde_json::json!(status);
                for inspected in [3772.0, 3804.0] {
                    assert_eq!(
                        super::validate_youtube_download_metadata(
                            &revised.to_string(),
                            link,
                            inspected
                        ),
                        Ok(super::DownloadTiming::YouTubeReplay)
                    );
                }
            }
        }
        assert!(super::validate_youtube_download_metadata(
            &revised.to_string(),
            "https://youtube.com/watch?v=BoRq9jnGuYs",
            3788.0
        )
        .is_err());
        revised["live_status"] = serde_json::json!("not_live");
        assert!(
            super::validate_youtube_download_metadata(&revised.to_string(), url, 3772.0).is_err()
        );
        // Normal rounding and codec padding are accepted.
        assert!(
            super::validate_youtube_download_metadata(&metadata.to_string(), url, 3789.0).is_ok()
        );
    }

    #[test]
    fn post_live_available_audio_preserves_coverage_and_retry_identity() {
        let root = std::env::temp_dir().join(format!("whispertube-replay-{}", Uuid::new_v4()));
        let _root_guard = JobDirectoryGuard::create(root.clone()).unwrap();
        let job = root.join("replay");
        let _job_guard = JobDirectoryGuard::create(job.clone()).unwrap();
        let mut request = TranscriptRequest {
            url: "https://www.youtube.com/watch?v=kNhgpKpGxV4".into(),
            title: "Newly ended replay".into(),
            channel: "Channel".into(),
            duration: 3788.0,
            cookies_path: None,
            backend: "cpu".into(),
            compute_device_id: None,
            language: "id".into(),
            model_id: "base".into(),
            keep_audio: false,
        };
        // Reproduce the reported 8-second difference using a valid PCM WAV.
        let wav = job.join("audio.wav");
        let bytes = 3780 * 32_000;
        let mut file = fs::File::create(&wav).unwrap();
        checkpoint::write_wav_header(&mut file, bytes).unwrap();
        file.set_len(bytes + 44).unwrap();
        drop(file);
        super::validate_audio_wav(&wav, request.duration).unwrap();
        let audio = checkpoint::PcmAudio::inspect(&wav, request.duration, || false).unwrap();
        assert_eq!(
            super::reconciled_audio_duration(&audio, request.duration),
            (3780.0, Some(3788.0))
        );
        write_audio_cache_metadata(&job, &request, true).unwrap();
        let (_, ready) = find_reusable_audio_job(&root, &mut request, &HashSet::new())
            .unwrap()
            .unwrap();
        assert!(ready);
        assert_eq!(request.duration, 3788.0);
        assert_eq!(
            super::resume_stage_in(&root, &request.url, request.duration, &HashSet::new()).unwrap(),
            Some(crate::types::TranscriptionResumeStage::Audio)
        );
    }

    #[test]
    fn youtube_replay_uses_measured_audio_for_retry_without_changing_source_identity() {
        let root = std::env::temp_dir().join(format!("whispertube-replay-{}", Uuid::new_v4()));
        let _root_guard = JobDirectoryGuard::create(root.clone()).unwrap();
        let job = root.join("replay");
        let _job_guard = JobDirectoryGuard::create(job.clone()).unwrap();
        let mut request = TranscriptRequest {
            url: "https://www.youtube.com/watch?v=kNhgpKpGxV4".into(),
            title: "Newly ended replay".into(),
            channel: "Channel".into(),
            duration: 3788.0,
            cookies_path: None,
            backend: "cpu".into(),
            compute_device_id: None,
            language: "id".into(),
            model_id: "base".into(),
            keep_audio: false,
        };

        super::DownloadCoverage::Other.save(&job).unwrap();
        let reported = request.duration;
        let timing = super::DownloadTiming::YouTubeReplay;
        for invalid in [0.0, f64::NAN, 28800.1] {
            assert!(timing
                .conversion_duration(&job, reported, || Ok(invalid))
                .is_err());
        }
        assert!(super::DownloadTiming::VerifyDuration
            .conversion_duration(&job, reported, || Ok(3804.0))
            .is_err());
        for actual in [3804.0, 3780.0] {
            request.duration = timing
                .conversion_duration(&job, reported, || Ok(actual))
                .unwrap();
            let wav = job.join("audio.wav");
            let bytes = actual as u64 * 32_000;
            let mut file = fs::File::create(&wav).unwrap();
            checkpoint::write_wav_header(&mut file, bytes).unwrap();
            file.set_len(bytes + 44).unwrap();
            drop(file);
            super::write_audio_cache_metadata_with_recovery(
                &job,
                &request,
                true,
                false,
                Some(reported),
            )
            .unwrap();
            assert!(
                find_reusable_audio_job(&root, &mut request, &HashSet::new())
                    .unwrap()
                    .is_none()
            );
            request.duration = reported;
            assert_eq!(
                super::resume_stage_in(&root, &request.url, reported, &HashSet::new()).unwrap(),
                Some(crate::types::TranscriptionResumeStage::Audio)
            );
            let (_, ready) = find_reusable_audio_job(&root, &mut request, &HashSet::new())
                .unwrap()
                .unwrap();
            assert!(ready);
            assert_eq!(request.duration, actual);
            let audio = checkpoint::PcmAudio::inspect(&wav, request.duration, || false).unwrap();
            assert_eq!(
                super::reconciled_audio_duration(&audio, reported),
                (actual, Some(reported))
            );
        }
    }

    #[test]
    fn downloaded_duration_preserves_known_long_vod_and_verifies_unknown_or_changed_sources() {
        assert!(!super::download_needs_duration_probe("7200.25", 7200.0).unwrap());
        assert!(!super::download_needs_duration_probe("61.97", 61.97).unwrap());
        for missing in ["NA", "0", "-1", "NaN", "inf", "", "not-a-duration"] {
            assert!(
                super::download_needs_duration_probe(missing, 61.97).unwrap(),
                "{missing}"
            );
        }
        assert!(super::download_needs_duration_probe("28801", 28801.0).is_err());
        assert!(super::download_needs_duration_probe("600", 61.97)
            .unwrap_err()
            .contains("berubah"));
    }
    #[test]
    fn media_watchdog_requires_forward_progress_even_when_logs_continue() {
        use super::{MediaAdvance, MediaWatchdog};
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let timeout = Duration::from_secs(5);
        let mut watchdog = MediaWatchdog::new(start);
        watchdog.observe(start + Duration::from_secs(2), MediaAdvance::Bytes(100));
        watchdog.observe(start + Duration::from_secs(3), MediaAdvance::Bytes(100));
        watchdog.observe(start + Duration::from_secs(4), MediaAdvance::Bytes(50));
        watchdog.observe(
            start + Duration::from_secs(5),
            MediaAdvance::Position(f64::NAN),
        );
        assert!(!watchdog.stalled(start + Duration::from_secs(6), timeout));
        assert!(watchdog.stalled(start + Duration::from_secs(7), timeout));
        watchdog.observe(start + Duration::from_secs(7), MediaAdvance::Bytes(200));
        assert!(!watchdog.stalled(start + Duration::from_secs(8), timeout));

        let mut inference = MediaWatchdog::new(start);
        inference.observe(start + Duration::from_secs(2), MediaAdvance::Position(1.0));
        inference.observe(start + Duration::from_secs(6), MediaAdvance::Position(1.0));
        assert!(inference.stalled(start + Duration::from_secs(7), timeout));
    }

    #[test]
    fn download_watchdog_recognizes_growth_after_yt_dlp_restarts() {
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let timeout = Duration::from_secs(5);
        let mut watchdog = super::MediaWatchdog::new(start);
        for (seconds, downloaded_bytes) in [(1, 523_264), (3, 1_024), (5, 16_384), (8, 32_768)] {
            let now = start + Duration::from_secs(seconds);
            assert!(!watchdog.stalled(now, timeout));
            let line = format!("WT_PROGRESS=NA|{downloaded_bytes}|1048576|NA|NA");
            let progress = super::parse_download_progress(&line).unwrap();
            watchdog.observe(
                now,
                super::MediaAdvance::Bytes(progress.downloaded_bytes.unwrap()),
            );
        }
        let deadline = start + Duration::from_secs(13);
        watchdog.observe(deadline, super::MediaAdvance::Bytes(32_768));
        assert!(watchdog.stalled(deadline, timeout));
    }

    #[test]
    fn download_progress_keeps_transfer_bytes_when_percent_is_unknown() {
        let progress = super::parse_download_progress("WT_PROGRESS=NA|2048|NA|4096|1024").unwrap();
        assert_eq!(progress.percent, None);
        assert_eq!(progress.downloaded_bytes, Some(2048));
        assert_eq!(progress.exact_total, None);
        assert_eq!(progress.estimated_total, Some(4096));
        assert_eq!(progress.bytes_per_second, Some(1024));
        let progress = super::parse_download_progress("WT_PROGRESS=30.25|2048|4096|NA|NA").unwrap();
        assert_eq!(progress.percent, Some(30.25));
        assert_eq!(progress.exact_total, Some(4096));
        assert!(super::parse_download_progress("other progress log").is_none());
    }

    #[test]
    fn download_speed_uses_the_upstream_transfer_rate_not_cached_bytes() {
        assert_eq!(super::download_speed("1048576.5"), Some(1_048_576));
        assert_eq!(super::download_speed("1.048576e6"), Some(1_048_576));
        assert_eq!(super::download_speed("0"), Some(0));
        for unavailable in ["NA", "None", "nan", "inf", "-1"] {
            assert_eq!(super::download_speed(unavailable), None);
        }
    }
    use super::{
        ffmpeg_target_duration, find_reusable_audio_job, parse_whisper_result,
        remaining_disk_reservation, run_cached_probe, run_cuda_probe_with_vram_guard,
        validate_transcript_request, vulkan_device_indices, whisper_inactivity_timeout,
        whisper_thread_count, write_audio_cache_metadata, ComputeDeviceInfo, JobDirectoryGuard,
        CPU_INACTIVITY_TIMEOUT, DISK_SAFETY_BUFFER_BYTES, PROCESS_INACTIVITY_TIMEOUT,
    };
    use crate::{checkpoint, types::TranscriptRequest};
    use std::{
        collections::HashSet,
        fs,
        sync::atomic::{AtomicBool, Ordering},
        sync::{Arc, Mutex},
    };
    use uuid::Uuid;

    #[test]
    fn decoded_audio_duration_is_truthful_and_short_tracks_are_explicit() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("whispertube-duration-{}", Uuid::new_v4()));
        let _guard = JobDirectoryGuard::create(root.clone()).unwrap();
        let wav = root.join("audio.wav");
        let mut file = fs::File::create(&wav).unwrap();
        checkpoint::write_wav_header(&mut file, 32_000).unwrap();
        file.write_all(&vec![0; 32_000]).unwrap();
        drop(file);
        let audio = checkpoint::PcmAudio::open(&wav, 60.0, || false).unwrap();
        assert_eq!(
            super::reconciled_audio_duration(&audio, 60.0),
            (1.0, Some(60.0))
        );
        // Rounding/padding differences do not falsely label normal audio.
        assert_eq!(super::reconciled_audio_duration(&audio, 1.25), (1.0, None));
        assert_eq!(super::reconciled_audio_duration(&audio, 1.0), (1.0, None));
        // The tolerance also applies to sub-second source metadata; the old
        // minimum-padding allowance must not widen the accepted window.
        let mut file = fs::File::create(&wav).unwrap();
        checkpoint::write_wav_header(&mut file, 3 * 32_000).unwrap();
        file.write_all(&vec![0; 3 * 32_000]).unwrap();
        drop(file);
        assert!(checkpoint::PcmAudio::inspect(&wav, 0.25, || false).is_err());
    }

    #[test]
    fn conversion_restricts_input_protocols_before_opening_the_local_media() {
        use std::path::Path;
        let command = super::ffmpeg_command(
            Path::new("ffmpeg"),
            Path::new("source with spaces.wav"),
            Path::new("audio.wav"),
            1.0,
        );
        let args = command.get_args().collect::<Vec<_>>();
        let policy = args
            .iter()
            .position(|arg| *arg == "-protocol_whitelist")
            .unwrap();
        let input = args.iter().position(|arg| *arg == "-i").unwrap();
        assert_eq!(args[policy + 1], "file");
        assert!(policy < input);
        assert_eq!(args[input + 1], "source with spaces.wav");
        let demuxers = args
            .iter()
            .position(|arg| *arg == "-format_whitelist")
            .unwrap();
        let allowed = args[demuxers + 1]
            .to_str()
            .unwrap()
            .split(',')
            .collect::<Vec<_>>();
        assert!(demuxers < input);
        for format in ["wav", "mp3", "mov", "matroska", "ogg", "asf"] {
            assert!(allowed.contains(&format), "missing {format}");
        }
        for format in ["hls", "concat", "image2", "dash"] {
            assert!(!allowed.contains(&format), "unexpected {format}");
        }
    }

    #[test]
    #[ignore = "Requires prepared platform FFmpeg runtime; run explicitly with --ignored"]
    fn native_multitrack_conversion_uses_the_inspected_audio_track() {
        let platform = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        let ffmpeg = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("runtime")
            .join(platform)
            .join(crate::paths::exe_name("ffmpeg"));
        assert!(
            ffmpeg.is_file(),
            "Install the runtime before this native QA test"
        );
        let root = std::env::temp_dir().join(format!("whispertube-multitrack-{}", Uuid::new_v4()));
        let _guard = JobDirectoryGuard::create(root.clone()).unwrap();
        let input = root.join("multitrack.mp4");
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut generate = std::process::Command::new(&ffmpeg);
        generate
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=stereo:d=4",
                "-map",
                "0:a",
                "-map",
                "1:a",
                "-c:a",
                "aac",
                "-disposition:a:0",
                "0",
                "-disposition:a:1",
                "default",
            ])
            .arg(&input);
        let (status, stderr) = crate::process::run_with_timeout_captured_cancelable(
            &mut generate,
            std::time::Duration::from_secs(10),
            4096,
            &cancelled,
        )
        .unwrap();
        assert!(status.success(), "{stderr}");
        let (duration, recovered) = crate::sources::probe_import_duration(
            &ffmpeg,
            &input,
            &Arc::new(Mutex::new(None)),
            &cancelled,
        )
        .unwrap();
        assert!(!recovered);
        assert!((duration - 2.0).abs() < 0.1);
        for recovering in [false, true] {
            let output = root.join(format!("audio-{recovering}.wav"));
            let mut command =
                super::ffmpeg_decode_command(&ffmpeg, &input, &output, duration, recovering);
            let (status, stderr) = crate::process::run_with_timeout_captured_cancelable(
                &mut command,
                std::time::Duration::from_secs(10),
                4096,
                &cancelled,
            )
            .unwrap();
            assert!(status.success(), "{stderr}");
            let audio = checkpoint::PcmAudio::inspect(&output, duration, || false).unwrap();
            assert!((audio.duration_seconds() - duration).abs() < 0.1);
            // Check actual PCM content: selecting the default second track
            // would produce silence instead of the inspected first-track tone.
            let wav = fs::read(&output).unwrap();
            let (samples, _) = wav[wav.len() - 16_000..].as_chunks::<2>();
            let audible_samples = samples
                .iter()
                .filter(|&&sample| i16::from_le_bytes(sample).unsigned_abs() > 1000)
                .count();
            assert!(
                audible_samples > 1000,
                "The inspected tone must remain audible"
            );
        }
    }

    fn native_test_ffmpeg() -> std::path::PathBuf {
        let platform = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("runtime")
            .join(platform)
            .join(crate::paths::exe_name("ffmpeg"))
    }

    #[test]
    #[ignore = "Requires prepared platform FFmpeg runtime; run explicitly with --ignored"]
    fn native_youtube_replay_keeps_audio_past_provisional_end() {
        let ffmpeg = native_test_ffmpeg();
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("source.m4a");
        let wav = root.path().join("audio.wav");
        let cancelled = Arc::new(AtomicBool::new(false));
        let run = |command: &mut std::process::Command| {
            let (status, stderr) = crate::process::run_with_timeout_captured_cancelable(
                command,
                std::time::Duration::from_secs(10),
                4096,
                &cancelled,
            )
            .unwrap();
            assert!(status.success(), "{stderr:?}");
        };
        run(std::process::Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=20.074",
                "-c:a",
                "aac",
            ])
            .arg(&input));
        // Same 16-second underestimate observed on a freshly ended DASH replay.
        let reported = 4.0;
        run(&mut super::ffmpeg_command(&ffmpeg, &input, &wav, reported));
        assert!(super::validate_audio_wav(&wav, reported)
            .unwrap_err()
            .contains("melebihi batas durasi"));
        super::DownloadCoverage::Other.save(root.path()).unwrap();
        let timing = super::validate_youtube_download_metadata(
            r#"{"id":"BoRq9jnGuYs","is_live":false,"live_status":"post_live","duration":4,"extractor_key":"Youtube"}"#,
            "https://www.youtube.com/live/BoRq9jnGuYs", reported).unwrap();
        let actual = timing
            .conversion_duration(root.path(), reported, || {
                crate::sources::probe_local_duration(
                    &ffmpeg,
                    &input,
                    &Arc::new(Mutex::new(None)),
                    &cancelled,
                )
            })
            .unwrap();
        run(&mut super::ffmpeg_command(&ffmpeg, &input, &wav, actual));
        super::validate_audio_wav(&wav, actual).unwrap();
        let audio = checkpoint::PcmAudio::open(&wav, actual, || false).unwrap();
        let (length, source) = super::reconciled_audio_duration(&audio, reported);
        assert!((length - 20.074).abs() < 0.05);
        assert_eq!(source, Some(reported));
    }

    #[test]
    #[ignore = "Requires prepared platform FFmpeg runtime; run explicitly with --ignored"]
    fn native_ffmpeg_probes_and_normalizes_aac_latm() {
        use std::process::Command;

        let ffmpeg = native_test_ffmpeg();
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("recording.aac");
        let output = root.path().join("audio.wav");
        let cancelled = Arc::new(AtomicBool::new(false));
        let run = |command: &mut Command| {
            let (status, stderr) = crate::process::run_with_timeout_captured_cancelable(
                command,
                std::time::Duration::from_secs(10),
                4096,
                &cancelled,
            )
            .unwrap();
            assert!(status.success(), "{stderr}");
        };
        run(Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "aac",
                "-f",
                "latm",
            ])
            .arg(&input));

        let (duration, recovered) = crate::sources::probe_import_duration(
            &ffmpeg,
            &input,
            &Arc::new(Mutex::new(None)),
            &cancelled,
        )
        .unwrap();
        assert!(!recovered);
        assert!((duration - 1.0).abs() < 0.1);
        run(&mut super::ffmpeg_command(
            &ffmpeg, &input, &output, duration,
        ));
        let audio = checkpoint::PcmAudio::inspect(&output, duration, || false).unwrap();
        assert!((audio.duration_seconds() - duration).abs() < 0.01);
    }

    #[test]
    #[ignore = "Requires prepared platform FFmpeg runtime; run explicitly with --ignored"]
    fn native_ffmpeg_accepts_short_track_but_rejects_corrupt_partial_decode() {
        use std::io::Write;
        let ffmpeg = native_test_ffmpeg();
        let root =
            std::env::temp_dir().join(format!("whispertube-ffmpeg-duration-{}", Uuid::new_v4()));
        let _guard = JobDirectoryGuard::create(root.clone()).unwrap();
        for corrupt in [false, true] {
            let input = root.join("source.wav");
            let output = root.join("audio.wav");
            let mut file = fs::File::create(&input).unwrap();
            checkpoint::write_wav_header(&mut file, if corrupt { 60 * 32_000 } else { 32_000 })
                .unwrap();
            file.write_all(&vec![0; 32_000]).unwrap();
            drop(file);
            let mut command = super::ffmpeg_command(&ffmpeg, &input, &output, 60.0);
            let (status, _) = crate::process::run_with_timeout_captured_cancelable(
                &mut command,
                std::time::Duration::from_secs(10),
                4096,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(status.success(), !corrupt, "corrupt={corrupt}");
            if !corrupt {
                let (_, source) = crate::sources::local::local_source(&input).unwrap();
                let local = crate::sources::local::local_path(&source).unwrap().unwrap();
                let duration = crate::sources::probe_local_duration(
                    &ffmpeg,
                    &local,
                    &Arc::new(Mutex::new(None)),
                    &Arc::new(AtomicBool::new(false)),
                )
                .unwrap();
                assert!((duration - 1.0).abs() < 0.01);
                let audio = checkpoint::PcmAudio::open(&output, 60.0, || false).unwrap();
                assert_eq!(
                    super::reconciled_audio_duration(&audio, 60.0),
                    (1.0, Some(60.0))
                );
            }
        }
        // A short but well-formed download can still be missing part of the
        // playlist. Verify that real FFmpeg padding cannot supply the deficit.
        let input = root.join("source.wav");
        let output = root.join("audio.wav");
        let mut file = fs::File::create(&input).unwrap();
        checkpoint::write_wav_header(&mut file, 24_000).unwrap();
        file.write_all(&[0; 24_000]).unwrap();
        drop(file);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (status, stderr) = crate::process::run_with_timeout_captured_cancelable(
            &mut super::ffmpeg_command(&ffmpeg, &input, &output, 1.09),
            std::time::Duration::from_secs(10),
            4096,
            &cancelled,
        )
        .unwrap();
        assert!(status.success(), "{stderr}");
        let padded = checkpoint::PcmAudio::inspect(&output, 1.09, || false).unwrap();
        assert_eq!(padded.duration_seconds(), 1.0);
        super::DownloadCoverage::Hls {
            minimum_seconds: 0.94,
        }
        .save(&root)
        .unwrap();
        let result = super::verify_normalized_download(&root, padded.duration_seconds(), || {
            let actual = crate::sources::probe_local_duration(
                &ffmpeg,
                &input,
                &Arc::new(Mutex::new(None)),
                &cancelled,
            )?;
            assert!((actual - 0.75).abs() < 0.001);
            Ok(actual)
        });
        assert_eq!(result.unwrap_err(), super::HLS_SEGMENT_LOSS);
        assert!(!input.exists() && !output.exists());

        // A longer source must not be cut to the metadata duration and then
        // accepted as complete. The bounded sentinel is rejected instead.
        let input = root.join("long-source.wav");
        let output = root.join("long-audio.wav");
        let mut file = fs::File::create(&input).unwrap();
        checkpoint::write_wav_header(&mut file, 4 * 32_000).unwrap();
        file.write_all(&vec![0; 4 * 32_000]).unwrap();
        drop(file);
        let mut command = super::ffmpeg_command(&ffmpeg, &input, &output, 1.0);
        let (status, _) = crate::process::run_with_timeout_captured_cancelable(
            &mut command,
            std::time::Duration::from_secs(10),
            4096,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(status.success());
        assert!(super::validate_audio_wav(&output, 1.0).is_err());
        assert!(checkpoint::PcmAudio::inspect(&output, 1.0, || false).is_err());
    }

    #[test]
    fn replaces_invalid_utf8_without_panicking() {
        let path = std::env::temp_dir().join(format!("whispertube-result-{}.json", Uuid::new_v4()));
        let mut json = br#"{"transcription":[{"timestamps":{"from":"00:00:00,000","to":"00:00:01,000"},"text":"# .to_vec();
        json.extend_from_slice(b"\"text: \xAE misalnya\"}]}");
        fs::write(&path, json).unwrap();
        assert_eq!(
            parse_whisper_result(&path).unwrap().1[0].text,
            "text: � misalnya"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn recovered_audio_warning_survives_cache_serialization() {
        let root = std::env::temp_dir().join(format!("whispertube-recovery-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let request = TranscriptRequest {
            url: "https://www.youtube.com/watch?v=test".into(),
            title: "test".into(),
            channel: "test".into(),
            duration: 1.0,
            cookies_path: None,
            backend: "cpu".into(),
            compute_device_id: None,
            language: "id".into(),
            model_id: "base".into(),
            keep_audio: false,
        };
        super::write_audio_cache_metadata_with_recovery(&root, &request, true, true, None).unwrap();
        let cache =
            super::read_audio_cache_metadata(&root.join(super::AUDIO_CACHE_METADATA_FILE)).unwrap();
        assert!(cache.audio_ready && cache.audio_recovered);
        let old: super::AudioCacheMetadata = serde_json::from_str(
            r#"{"version":2,"url":"url","title":"title","duration":1,"audio_ready":true}"#,
        )
        .unwrap();
        assert!(!old.audio_recovered);
        let old_result = serde_json::json!({
            "historyId": 1, "title": "test", "channel": "local", "language": "id", "duration": 1,
            "model": "base", "backend": "cpu", "segments": [], "text": "test",
            "txtPath": "", "srtPath": "", "vttPath": "", "audioPath": null
        });
        let mut result: crate::types::TranscriptResult =
            serde_json::from_value(old_result).unwrap();
        assert!(!result.audio_recovered);
        result.audio_recovered = true;
        let saved = serde_json::to_vec(&result).unwrap();
        assert!(
            serde_json::from_slice::<crate::types::TranscriptResult>(&saved)
                .unwrap()
                .audio_recovered
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "Requires prepared platform FFmpeg runtime; run explicitly with --ignored"]
    fn native_mp3_recovery_preserves_readable_audio_and_rejects_invalid_files() {
        use std::{
            io::Write,
            path::{Path, PathBuf},
        };
        let platform = if cfg!(windows) {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        let ffmpeg = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("runtime")
            .join(platform)
            .join(crate::paths::exe_name("ffmpeg"));
        assert!(ffmpeg.is_file());
        let root =
            std::env::temp_dir().join(format!("whispertube-mp3-recovery-{}", Uuid::new_v4()));
        let _guard = JobDirectoryGuard::create(root.clone()).unwrap();
        // MPEG-1 Layer III, 32 kb/s, 44.1 kHz, mono. Zeroed side and main data
        // form an independent silent frame, without needing an MP3 encoder.
        let mut silent_frame = [0u8; 104];
        silent_frame[..4].copy_from_slice(&[0xff, 0xfb, 0x10, 0xc0]);
        let input = root.join("recording.mp3");
        fs::write(&input, silent_frame.repeat(383)).unwrap();
        let tracker = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let clean =
            crate::sources::probe_import_duration(&ffmpeg, &input, &tracker, &cancelled).unwrap();
        assert!(!clean.1);
        assert!((clean.0 - 10.0).abs() < 0.1);
        fs::OpenOptions::new()
            .append(true)
            .open(&input)
            .unwrap()
            .write_all(&[0u8; 1024])
            .unwrap();
        assert!(
            crate::sources::probe_local_duration(&ffmpeg, &input, &tracker, &cancelled).is_err()
        );
        let (duration, recovered) =
            crate::sources::probe_import_duration(&ffmpeg, &input, &tracker, &cancelled).unwrap();
        assert!(recovered);
        assert!((duration - clean.0).abs() < 0.1);
        let output = root.join("audio.wav");
        let mut convert = super::ffmpeg_decode_command(&ffmpeg, &input, &output, duration, true);
        let (status, _) = crate::process::run_with_timeout_captured_cancelable(
            &mut convert,
            std::time::Duration::from_secs(10),
            4096,
            &cancelled,
        )
        .unwrap();
        assert!(status.success());
        super::validate_audio_wav(&output, duration).unwrap();
        checkpoint::PcmAudio::inspect(&output, duration, || false).unwrap();
        assert!(
            crate::sources::probe_local_duration(&ffmpeg, &output, &tracker, &cancelled).is_ok()
        );
        // One bad packet exceeds the recovery limit in a very short recording.
        let short = root.join("too-many-errors.mp3");
        fs::write(&short, silent_frame.repeat(4)).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&short)
            .unwrap()
            .write_all(&[0u8; 1024])
            .unwrap();
        assert!(
            crate::sources::probe_import_duration(&ffmpeg, &short, &tracker, &cancelled).is_err()
        );
        fs::write(&input, b"not audio").unwrap();
        assert!(
            crate::sources::probe_import_duration(&ffmpeg, &input, &tracker, &cancelled).is_err()
        );
        cancelled.store(true, Ordering::SeqCst);
        assert!(
            crate::sources::probe_import_duration(&ffmpeg, &output, &tracker, &cancelled)
                .unwrap_err()
                .contains("dibatalkan")
        );
        assert_eq!(*tracker.lock().unwrap(), None);

        // Optional private QA input is read only and never copied into the repo.
        if let Some(path) = std::env::var_os("WHISPERTUBE_QA_LOCAL_MP3") {
            cancelled.store(false, Ordering::SeqCst);
            let path = PathBuf::from(path);
            let (duration, recovered) =
                crate::sources::probe_import_duration(&ffmpeg, &path, &tracker, &cancelled)
                    .unwrap();
            assert!(recovered && duration > 0.0);
            let mut convert = super::ffmpeg_decode_command(&ffmpeg, &path, &output, duration, true);
            let (status, _) = crate::process::run_with_timeout_captured_cancelable(
                &mut convert,
                std::time::Duration::from_secs(60),
                4096,
                &cancelled,
            )
            .unwrap();
            assert!(status.success());
            super::validate_audio_wav(&output, duration).unwrap();
            checkpoint::PcmAudio::inspect(&output, duration, || false).unwrap();
        }
    }

    #[test]
    fn parses_whisper_result_with_bounded_typed_deserialization() {
        let path = std::env::temp_dir().join(format!("whispertube-result-{}.json", Uuid::new_v4()));
        fs::write(
            &path,
            br#"{"result":{"language":"en"},"transcription":[{"timestamps":{"from":"00:00:00,000","to":"00:00:01,000"},"text":" hello "}]}"#,
        )
        .unwrap();

        let parsed = parse_whisper_result(&path).expect("bounded result should parse");
        assert_eq!(parsed.0, "en");
        assert_eq!(parsed.1.len(), 1);
        assert_eq!(parsed.1[0].text, "hello");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn empty_newer_cache_cannot_hide_a_saved_download() {
        let root = std::env::temp_dir().join(format!("whispertube-candidates-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let url = "https://www.youtube.com/watch?v=candidates";
        for (name, duration, saved) in [("older", 100.0, true), ("newer", 103.0, false)] {
            let job = root.join(name);
            fs::create_dir(&job).unwrap();
            fs::write(job.join(".in-progress"), b"checkpoint").unwrap();
            fs::write(
                job.join(".audio-cache.json"),
                serde_json::to_vec(&serde_json::json!({
                    "version":2,"url":url,"title":"test","duration":duration,"audio_ready":false
                }))
                .unwrap(),
            )
            .unwrap();
            if saved {
                fs::write(job.join("source.webm.part"), b"saved bytes").unwrap();
            }
        }
        assert_eq!(
            super::resume_stage_in(&root, url, 102.0, &HashSet::new()).unwrap(),
            Some(crate::types::TranscriptionResumeStage::Download)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_text_without_complete_timestamps_but_accepts_silence() {
        let path = std::env::temp_dir().join(format!("whispertube-result-{}.json", Uuid::new_v4()));
        for segment in [
            serde_json::json!({"text":"hello"}),
            serde_json::json!({"text":"hello", "timestamps":{"from":"00:00:00,000"}}),
            serde_json::json!({"text":"hello", "timestamps":{"to":"00:00:01,000"}}),
        ] {
            fs::write(
                &path,
                serde_json::to_vec(&serde_json::json!({"transcription":[segment]})).unwrap(),
            )
            .unwrap();
            assert!(parse_whisper_result(&path).is_err());
        }
        for invalid in [
            r#"{}"#,
            r#"{"transcription":[{}]}"#,
            r#"{"transcription":[]}true"#,
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(parse_whisper_result(&path).is_err());
        }
        for silence in [
            r#"{"transcription":[]}"#,
            r#"{"transcription":[{"text":" "}]}"#,
        ] {
            fs::write(&path, silence).unwrap();
            assert!(parse_whisper_result(&path).unwrap().1.is_empty());
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn job_directory_is_removed_when_pipeline_does_not_commit() {
        let path = std::env::temp_dir().join(format!("whispertube-job-test-{}", Uuid::new_v4()));
        {
            let guard = JobDirectoryGuard::create(path.clone()).unwrap();
            assert!(path.join(".in-progress").exists());
            drop(guard);
        }
        assert!(!path.exists());
    }

    #[test]
    fn job_directory_with_saved_audio_is_preserved_for_retry() {
        let path =
            std::env::temp_dir().join(format!("whispertube-job-cache-test-{}", Uuid::new_v4()));
        {
            let mut guard = JobDirectoryGuard::create(path.clone()).unwrap();
            fs::write(path.join("audio.wav"), b"cached audio").unwrap();
            guard.preserve_on_failure();
        }
        assert!(path.exists());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn legacy_local_audio_migration_requires_matching_pcm_and_survives_retry() {
        let root = tempfile::tempdir().unwrap();
        let legacy_job = root.path().join("legacy");
        let _legacy = JobDirectoryGuard::create(legacy_job.clone()).unwrap();
        let legacy_wav = legacy_job.join("audio.wav");
        super::write_probe_wav(&legacy_wav).unwrap();
        let legacy_url =
            "file:///recording%20one.wav?size=32044&modified=101&identity=ab-cd-0-10-1";
        let current_url = format!(
            "file:///recording%20one.wav?size=32056&modified=202&identity={}",
            "a".repeat(64)
        );
        assert!(!super::legacy_local_url(
            &legacy_url.replace("recording%20one", "other"),
            &current_url
        ));
        let mut request = TranscriptRequest {
            url: legacy_url.into(),
            title: "Cached recording".into(),
            channel: "Local audio".into(),
            duration: 1.125,
            cookies_path: None,
            backend: "cpu".into(),
            compute_device_id: None,
            language: "id".into(),
            model_id: "base".into(),
            keep_audio: false,
        };
        write_audio_cache_metadata(&legacy_job, &request, true).unwrap();
        request.url = current_url.clone();
        request.duration = 1.0;
        assert!(
            find_reusable_audio_job(root.path(), &mut request, &HashSet::new())
                .unwrap()
                .is_none()
        );

        let fresh_wav = root.path().join("fresh.wav");
        let mut bytes = fs::read(&legacy_wav).unwrap();
        let junk = b"JUNK\x04\0\0\0test";
        bytes.splice(36..36, *junk);
        let riff_size = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&riff_size.to_le_bytes());
        let sample_offset = 44 + junk.len();
        bytes[sample_offset] = 1;
        fs::write(&fresh_wav, &bytes).unwrap();
        let cancelled = AtomicBool::new(false);
        let no_exclusions = HashSet::new();
        let fresh = || checkpoint::PcmAudio::inspect(&fresh_wav, 1.0, || false).unwrap();
        let migrate = |request: &mut TranscriptRequest, committed: &HashSet<_>| {
            super::migrate_legacy_audio_cache(
                root.path(),
                &fresh(),
                request,
                committed,
                &cancelled,
                false,
                |_| Ok(()),
            )
        };
        assert!(migrate(&mut request, &no_exclusions).unwrap().is_none());
        assert_eq!(super::cached_job_source(&legacy_job).unwrap().1, legacy_url);

        bytes[sample_offset] = 0;
        fs::write(&fresh_wav, bytes).unwrap();
        let committed = HashSet::from([fs::canonicalize(&legacy_job).unwrap()]);
        assert!(migrate(&mut request, &committed).unwrap().is_none());
        cancelled.store(true, Ordering::SeqCst);
        assert!(migrate(&mut request, &no_exclusions).is_err());
        cancelled.store(false, Ordering::SeqCst);
        let (_, migrated) = migrate(&mut request, &no_exclusions).unwrap().unwrap();
        assert_eq!(migrated.verified_legacy_source.as_deref(), Some(legacy_url));
        assert_eq!(request.duration, 1.125);
        assert_eq!(
            super::cached_job_source(&legacy_job).unwrap().1,
            current_url
        );
        let (_, saved) = super::find_reusable_audio_job_cancelable(
            root.path(),
            &mut request,
            &no_exclusions,
            &cancelled,
        )
        .unwrap()
        .unwrap();
        assert!(saved.audio_ready);
        assert_eq!(saved.verified_legacy_source.as_deref(), Some(legacy_url));
        assert_eq!(fs::read(legacy_wav).unwrap().len(), 32_044);
    }

    #[test]
    fn resume_restores_measured_duration_and_reuses_completed_checkpoints() {
        for measured in [620.03, 621.5, 622.0, 618.5] {
            let root =
                std::env::temp_dir().join(format!("whispertube-duration-{}", Uuid::new_v4()));
            let _root_guard = JobDirectoryGuard::create(root.clone()).unwrap();
            let job = root.join("saved-job");
            let _job_guard = JobDirectoryGuard::create(job.clone()).unwrap();
            let mut request = TranscriptRequest {
                url: "https://www.linkedin.com/posts/resume-test".into(),
                title: "Cached video".into(),
                channel: "Test channel".into(),
                duration: measured,
                cookies_path: None,
                backend: "cpu".into(),
                compute_device_id: None,
                language: "id".into(),
                model_id: "base".into(),
                keep_audio: false,
            };
            let wav = job.join("audio.wav");
            let bytes = (measured * checkpoint::SAMPLE_RATE as f64).round() as u64 * 2;
            let mut file = fs::File::create(&wav).unwrap();
            checkpoint::write_wav_header(&mut file, bytes).unwrap();
            file.set_len(bytes + 44).unwrap();
            drop(file);
            write_audio_cache_metadata(&job, &request, true).unwrap();
            let audio = checkpoint::PcmAudio::open(&wav, measured, || false).unwrap();
            let output = || checkpoint::ChunkOutput {
                language: "id".into(),
                backend: "cpu".into(),
                segments: vec![crate::types::Segment {
                    from: "00:00:00,000".into(),
                    to: "00:00:01,000".into(),
                    text: "saved chunk".into(),
                }],
            };
            let mut calls = 0;
            assert!(checkpoint::transcribe(
                &audio,
                &job,
                &request,
                |_, _, _, _| {
                    calls += 1;
                    if calls == 2 {
                        Err("inference interrupted".into())
                    } else {
                        Ok(output())
                    }
                },
                || false,
                |_, _| {},
            )
            .is_err());
            drop(audio);

            // The frontend retries with its original inspection metadata.
            request.duration = 620.0;
            assert_eq!(
                super::resume_stage_in(&root, &request.url, request.duration, &HashSet::new())
                    .unwrap(),
                Some(crate::types::TranscriptionResumeStage::Audio)
            );
            let (resumed_job, ready) =
                find_reusable_audio_job(&root, &mut request, &HashSet::new())
                    .unwrap()
                    .unwrap();
            assert!(ready);
            assert_eq!(request.duration.to_bits(), measured.to_bits());
            super::validate_audio_wav(&resumed_job.join("audio.wav"), request.duration).unwrap();
            let audio = checkpoint::PcmAudio::open(
                &resumed_job.join("audio.wav"),
                request.duration,
                || false,
            )
            .unwrap();
            let mut rerun = 0;
            let mut reused = 0;
            checkpoint::transcribe(
                &audio,
                &resumed_job,
                &request,
                |_, _, _, _| {
                    rerun += 1;
                    Ok(output())
                },
                || false,
                |_, saved| reused += usize::from(saved),
            )
            .unwrap();
            assert_eq!(reused, 1, "measured duration {measured}");
            assert_eq!(rerun, 2, "measured duration {measured}");
        }
    }

    #[test]
    fn resume_preserves_inspected_duration_until_audio_is_ready_and_rejects_changed_sources() {
        let root = std::env::temp_dir().join(format!("whispertube-duration-{}", Uuid::new_v4()));
        let _root_guard = JobDirectoryGuard::create(root.clone()).unwrap();
        let job = root.join("saved-job");
        let _job_guard = JobDirectoryGuard::create(job.clone()).unwrap();
        let mut request = TranscriptRequest {
            url: "https://www.linkedin.com/posts/resume-test".into(),
            title: "Cached video".into(),
            channel: "Test channel".into(),
            duration: 621.5,
            cookies_path: None,
            backend: "cpu".into(),
            compute_device_id: None,
            language: "id".into(),
            model_id: "base".into(),
            keep_audio: false,
        };
        write_audio_cache_metadata(&job, &request, false).unwrap();
        fs::write(job.join("source.webm.part"), b"saved download").unwrap();
        request.duration = 620.0;
        let (_, ready) = find_reusable_audio_job(&root, &mut request, &HashSet::new())
            .unwrap()
            .unwrap();
        assert!(!ready);
        assert_eq!(request.duration, 620.0);
        for changed in [619.499, 623.501] {
            request.duration = changed;
            assert!(
                find_reusable_audio_job(&root, &mut request, &HashSet::new())
                    .unwrap()
                    .is_none()
            );
            assert_eq!(request.duration, changed);
        }
    }

    #[test]
    fn finds_matching_saved_audio_job_without_reusing_another_video() {
        let root =
            std::env::temp_dir().join(format!("whispertube-audio-cache-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let job = root.join("saved-job");
        {
            let mut guard = JobDirectoryGuard::create(job.clone()).unwrap();
            let mut audio = fs::File::create(job.join("audio.wav")).unwrap();
            crate::checkpoint::write_wav_header(&mut audio, 32_000).unwrap();
            audio.set_len(32_044).unwrap();
            drop(audio);
            let request = TranscriptRequest {
                url: "https://www.youtube.com/watch?v=cache-test".into(),
                title: "Cached video".into(),
                channel: "Test channel".into(),
                duration: 60.0,
                cookies_path: None,
                backend: "cpu".into(),
                compute_device_id: None,
                language: "auto".into(),
                model_id: "base".into(),
                keep_audio: true,
            };
            write_audio_cache_metadata(&job, &request, true).unwrap();
            guard.preserve_on_failure();
        }
        let matching_request = TranscriptRequest {
            url: "https://www.youtube.com/watch?v=cache-test".into(),
            title: "Cached video".into(),
            channel: "Test channel".into(),
            duration: 60.0,
            cookies_path: None,
            backend: "cpu".into(),
            compute_device_id: None,
            language: "auto".into(),
            model_id: "base".into(),
            keep_audio: true,
        };
        let other_request = TranscriptRequest {
            url: "https://www.youtube.com/watch?v=other-video".into(),
            ..matching_request.clone()
        };

        assert_eq!(
            find_reusable_audio_job(&root, &mut matching_request.clone(), &HashSet::new()).unwrap(),
            Some((fs::canonicalize(&job).unwrap(), true))
        );
        use crate::types::TranscriptionResumeStage;
        let stage = |url: &str, committed: &HashSet<std::path::PathBuf>| {
            super::resume_stage_in(&root, url, matching_request.duration, committed).unwrap()
        };
        assert_eq!(
            stage(&matching_request.url, &HashSet::new()),
            Some(TranscriptionResumeStage::Audio)
        );
        assert_eq!(stage(&other_request.url, &HashSet::new()), None);
        assert_eq!(
            find_reusable_audio_job(&root, &mut other_request.clone(), &HashSet::new()).unwrap(),
            None
        );
        // Resume is independent of the preference to keep audio after success.
        let no_keep_request = TranscriptRequest {
            keep_audio: false,
            ..matching_request.clone()
        };
        // Legacy audio-only caches remain reusable after upgrading.
        fs::write(
            job.join(super::AUDIO_CACHE_METADATA_FILE),
            serde_json::to_vec(&serde_json::json!({
                "version": 1, "url": matching_request.url, "duration": matching_request.duration
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            find_reusable_audio_job(&root, &mut no_keep_request.clone(), &HashSet::new()).unwrap(),
            Some((fs::canonicalize(&job).unwrap(), true))
        );
        // An interrupted download has metadata but no completed WAV yet.
        let saved_audio = fs::read(job.join("audio.wav")).unwrap();
        fs::remove_file(job.join("audio.wav")).unwrap();
        write_audio_cache_metadata(&job, &matching_request, false).unwrap();
        // Metadata alone is not saved work: a cancellation before download
        // writes bytes must not turn the UI action into Continue.
        assert_eq!(stage(&matching_request.url, &HashSet::new()), None);
        fs::write(job.join("source.webm.part"), b"partial download").unwrap();
        assert_eq!(
            stage(&matching_request.url, &HashSet::new()),
            Some(TranscriptionResumeStage::Download)
        );
        fs::write(job.join("source.webm.part"), b"").unwrap();
        assert_eq!(stage(&matching_request.url, &HashSet::new()), None);
        assert_eq!(
            find_reusable_audio_job(&root, &mut no_keep_request.clone(), &HashSet::new()).unwrap(),
            None
        );
        fs::write(job.join("audio.wav"), saved_audio).unwrap();
        write_audio_cache_metadata(&job, &matching_request, true).unwrap();
        // A result written before a rolled-back commit must still resume.
        fs::write(job.join("result.json"), b"uncommitted result").unwrap();
        assert_eq!(
            find_reusable_audio_job(&root, &mut no_keep_request.clone(), &HashSet::new()).unwrap(),
            Some((fs::canonicalize(&job).unwrap(), true))
        );
        // A committed row, even with a marker left by a crash, prevents duplication.
        let committed = HashSet::from([fs::canonicalize(&job).unwrap()]);
        assert_eq!(stage(&matching_request.url, &committed), None);
        assert_eq!(
            find_reusable_audio_job(&root, &mut no_keep_request.clone(), &committed).unwrap(),
            None
        );
        fs::write(job.join("audio.wav"), b"truncated WAV").unwrap();
        assert_eq!(stage(&matching_request.url, &HashSet::new()), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retry_reclaims_only_uncommitted_exports_before_reserving_new_output() {
        let root = tempfile::tempdir().unwrap();
        let job = root.path().join("job");
        fs::create_dir(&job).unwrap();
        fs::write(job.join(".in-progress"), b"").unwrap();
        fs::write(job.join("audio.wav"), [0; 12]).unwrap();
        fs::create_dir(job.join(".checkpoints")).unwrap();
        fs::write(job.join(".checkpoints/0000.json"), [1; 10]).unwrap();
        for name in [
            "transcript.txt",
            "transcript.srt",
            "transcript.vtt",
            "result.json",
        ] {
            fs::write(job.join(name), [2; 6]).unwrap();
        }
        let staging = job.join(format!("transcript.{}.tmp", uuid::Uuid::new_v4()));
        fs::write(&staging, [3; 5]).unwrap();
        let budget = crate::history::JobStorageBudget::new(root.path(), &job, 60).unwrap();
        assert!(budget.check_growth(24).is_err());
        let resumed = super::JobDirectoryGuard::resume(job.clone()).unwrap();
        assert!(budget.check_growth(24).is_ok());
        assert!(!staging.exists());
        assert!(!job.join("result.json").exists());
        assert!(!job.join("transcript.txt").exists());
        assert_eq!(fs::read(job.join("audio.wav")).unwrap(), [0; 12]);
        assert_eq!(
            fs::read(job.join(".checkpoints/0000.json")).unwrap(),
            [1; 10]
        );
        drop(resumed);
        assert!(job.join(".in-progress").exists());
    }

    #[test]
    fn vulkan_auto_prefers_discrete_devices_before_integrated_devices() {
        let devices = vec![
            ComputeDeviceInfo {
                id: "vulkan:0".into(),
                backend: "vulkan".into(),
                name: "AMD iGPU".into(),
                vendor: "amd".into(),
                device_index: Some(0),
                integrated: true,
                total_memory_mb: None,
                free_memory_mb: None,
            },
            ComputeDeviceInfo {
                id: "vulkan:1".into(),
                backend: "vulkan".into(),
                name: "NVIDIA dGPU".into(),
                vendor: "nvidia".into(),
                device_index: Some(1),
                integrated: false,
                total_memory_mb: None,
                free_memory_mb: None,
            },
        ];

        assert_eq!(vulkan_device_indices(&devices), vec![1, 0]);
    }

    #[test]
    fn transcript_request_rejects_untrusted_enum_and_text_values() {
        let request = TranscriptRequest {
            url: "https://youtube.com/watch?v=test".into(),
            title: "x".repeat(4 * 1024 + 1),
            channel: "channel".into(),
            duration: 60.0,
            cookies_path: None,
            backend: "cpu".into(),
            compute_device_id: None,
            language: "en".into(),
            model_id: "base".into(),
            keep_audio: false,
        };
        assert!(validate_transcript_request(&request).is_err());

        let mut invalid_language = request.clone();
        invalid_language.title = "title".into();
        invalid_language.language = "shell-command".into();
        assert!(validate_transcript_request(&invalid_language).is_err());
    }

    #[test]
    fn qwen_request_validation_rejects_unsupported_backends_before_pipeline_work() {
        let mut request = TranscriptRequest {
            url: "https://youtube.com/watch?v=test".into(),
            title: "title".into(),
            channel: "channel".into(),
            duration: 60.0,
            cookies_path: None,
            backend: "auto".into(),
            compute_device_id: None,
            language: "auto".into(),
            model_id: crate::qwen::MODEL_ID.into(),
            keep_audio: false,
        };
        let supported = crate::qwen::supported_backends();
        for backend in ["auto", "cpu", "cuda", "metal", "vulkan"] {
            request.backend = backend.into();
            assert_eq!(
                validate_transcript_request(&request).is_ok(),
                supported.contains(&backend),
                "{backend}"
            );
        }
        request.model_id = "base".into();
        // General Whisper validation must not inherit the Qwen-only restriction.
        for backend in ["auto", "cpu", "cuda", "metal", "vulkan"] {
            request.backend = backend.into();
            assert!(validate_transcript_request(&request).is_ok(), "{backend}");
        }
    }

    #[test]
    fn cuda_media_preflight_checks_the_requested_physical_gpu() {
        let cancelled = AtomicBool::new(false);
        let mut request = TranscriptRequest {
            url: "https://youtube.com/watch?v=test".into(),
            title: "title".into(),
            channel: "channel".into(),
            duration: 60.0,
            cookies_path: None,
            backend: "cuda".into(),
            compute_device_id: Some("cuda:7".into()),
            language: "auto".into(),
            model_id: "base".into(),
            keep_audio: false,
        };
        let device = |index, free_memory_mb| crate::system::GpuInfo {
            name: format!("NVIDIA {index}"),
            total_memory_mb: Some(8192),
            free_memory_mb,
            uuid: None,
            device_index: Some(index),
        };
        let default = device(2, Some(8192));
        for (selected, error) in [
            (Some(device(7, Some(0))), "membutuhkan"),
            (Some(device(7, None)), "VRAM NVIDIA tidak bisa dibaca"),
            (None, "NVIDIA device 7 tidak lagi terdeteksi"),
        ] {
            let result = super::preflight_cuda_vram(&request, &cancelled, || {
                std::iter::once(default.clone()).chain(selected).collect()
            });
            assert!(result.unwrap_err().contains(error));
        }
        let inventory = || vec![default.clone(), device(7, Some(2048))];
        assert!(super::preflight_cuda_vram(&request, &cancelled, inventory).is_ok());
        request.model_id = crate::qwen::MODEL_ID.into();
        assert!(super::preflight_cuda_vram(&request, &cancelled, inventory)
            .unwrap_err()
            .contains("membutuhkan"));

        request.compute_device_id = None;
        assert!(super::preflight_cuda_vram(&request, &cancelled, inventory).is_ok());
        let error = super::preflight_cuda_vram(&request, &cancelled, || {
            cancelled.store(true, Ordering::SeqCst);
            Vec::new()
        })
        .unwrap_err();
        assert!(crate::io_cancel::is_cancellation_error(&error));

        request.backend = "auto".into();
        assert!(
            super::preflight_cuda_vram(&request, &AtomicBool::new(false), || {
                panic!("Auto must not run explicit CUDA preflight");
            })
            .is_ok()
        );
    }

    #[test]
    fn cuda_vram_guard_runs_before_capability_probe() {
        let probe_called = Arc::new(AtomicBool::new(false));
        let probe_called_by_closure = Arc::clone(&probe_called);
        let gpu = crate::system::GpuInfo {
            name: "Test NVIDIA".into(),
            total_memory_mb: Some(8192),
            free_memory_mb: Some(1024),
            uuid: Some("GPU-aaaaaaaa".into()),
            device_index: Some(0),
        };

        let error = run_cuda_probe_with_vram_guard("large-v3-q5_0", &gpu, || {
            probe_called_by_closure.store(true, Ordering::SeqCst);
            Ok(())
        })
        .expect_err("low VRAM should stop the probe");

        assert!(error.contains("membutuhkan"));
        assert!(!probe_called.load(Ordering::SeqCst));
    }

    #[test]
    fn transient_vulkan_probe_failure_is_retried_and_not_cached() {
        let cache = Arc::new(Mutex::new(HashSet::new()));
        let mut attempts = 0;
        let signature = "engine:model".to_string();

        let first = run_cached_probe(&cache, signature.clone(), || {
            attempts += 1;
            Err("Job dibatalkan.".into())
        });
        let second = run_cached_probe(&cache, signature, || {
            attempts += 1;
            Err("capability probe Vulkan melewati batas waktu.".into())
        });

        assert!(first.is_err());
        assert!(second.is_err());
        assert_eq!(attempts, 2);
        assert!(cache.lock().unwrap().is_empty());
    }

    #[test]
    fn capability_probe_requires_the_requested_gpu_backend_to_initialize() {
        let cuda_zero = "whisper_backend_init_gpu: using CUDA0 backend\n";
        let cuda_one = "whisper_backend_init_gpu: using CUDA1 backend\n";
        assert!(super::require_gpu_backend_attestation(cuda_zero, "cuda", Some(0)).is_ok());
        assert!(super::require_gpu_backend_attestation(cuda_one, "cuda", Some(1)).is_ok());
        assert!(super::require_gpu_backend_attestation(cuda_zero, "cuda", Some(1)).is_err());
        assert!(super::require_gpu_backend_attestation(
            "whisper_backend_init_gpu: no GPU found\n",
            "cuda",
            Some(0)
        )
        .is_err());
        assert!(super::require_gpu_backend_attestation(
            "whisper_backend_init_gpu: using CUDA0 backend\nwhisper_backend_init_gpu: failed to initialize CUDA0 backend\n",
            "cuda",
            Some(0)
        )
        .is_err());
        assert!(super::require_gpu_backend_attestation(cuda_zero, "vulkan", Some(0)).is_err());
        assert!(super::require_gpu_backend_attestation(
            "whisper_backend_init_gpu: using MTL0 backend\n",
            "metal",
            None,
        )
        .is_ok());
        assert!(super::require_gpu_backend_attestation(
            "whisper_backend_init_gpu: using MTL0 backend\nwhisper_backend_init_gpu: failed to initialize MTL0 backend\n", "metal", None,
        ).is_err());
        let vulkan_one = "whisper_backend_init_gpu: using Vulkan1 backend\n";
        assert!(super::require_gpu_backend_attestation(vulkan_one, "vulkan", Some(1)).is_ok());
        assert!(super::require_gpu_backend_attestation(vulkan_one, "vulkan", Some(0)).is_err());
        assert!(super::require_gpu_backend_attestation(
            "whisper_backend_init_gpu: using Vulkan1 backend\nwhisper_backend_init_gpu: failed to initialize Vulkan1 backend\n", "vulkan", Some(1),
        ).is_err());
        for backend in ["metal", "vulkan"] {
            assert!(super::require_gpu_backend_attestation(
                "whisper_backend_init_gpu: no GPU found\n",
                backend,
                None,
            )
            .is_err());
        }
    }

    #[test]
    fn auto_continues_to_another_cuda_device_after_a_probe_failure() {
        let devices = vec![
            crate::system::GpuInfo {
                name: "First GPU".into(),
                total_memory_mb: Some(8192),
                free_memory_mb: Some(4096),
                uuid: Some("GPU-aaaaaaaa".into()),
                device_index: Some(2),
            },
            crate::system::GpuInfo {
                name: "Second GPU".into(),
                total_memory_mb: Some(12288),
                free_memory_mb: Some(8192),
                uuid: Some("GPU-bbbbbbbb".into()),
                device_index: Some(0),
            },
        ];
        let mut attempts = Vec::new();
        let mut failures = Vec::new();
        let selected = super::try_cuda_devices(
            &devices,
            |gpu| {
                let index = gpu.device_index.unwrap();
                attempts.push(index);
                if index == 2 {
                    Err("capability probe failed".into())
                } else {
                    Ok(gpu.name.clone())
                }
            },
            || false,
            &mut failures,
        )
        .unwrap();

        assert_eq!(attempts, vec![2, 0]);
        assert_eq!(selected.as_deref(), Some("Second GPU"));
        assert_eq!(
            failures,
            vec!["cuda:2 (First GPU): capability probe failed"]
        );
    }

    #[test]
    fn successful_cuda_probe_is_cached() {
        let cache = Arc::new(Mutex::new(HashSet::new()));
        let mut attempts = 0;
        let signature = "engine:model".to_string();

        run_cached_probe(&cache, signature.clone(), || {
            attempts += 1;
            Ok(())
        })
        .unwrap();
        run_cached_probe(&cache, signature, || {
            attempts += 1;
            Ok(())
        })
        .unwrap();

        assert_eq!(attempts, 1);
    }

    #[test]
    fn successful_probe_cache_is_bounded() {
        let cache = Arc::new(Mutex::new(HashSet::new()));
        for index in 0..100 {
            run_cached_probe(&cache, index.to_string(), || Ok(())).unwrap();
            assert!(cache.lock().unwrap().len() <= 64);
        }
    }

    #[test]
    fn whisper_retries_inference_on_another_backend_for_auto_only() {
        let fixtures = tempfile::tempdir().unwrap();
        let engine = fixtures.path().join("whisper-cli");
        fs::write(&engine, b"test engine").unwrap();
        for (requested, job_error, cancel_after_gpu) in [
            ("auto", false, false),
            ("vulkan", false, false),
            ("auto", true, false),
            ("auto", false, true),
        ] {
            let cancelled = AtomicBool::new(false);
            let mut engines = super::WhisperEngines::default();
            let mut attempted = Vec::new();
            let result = super::try_whisper_backends(
                &mut engines,
                requested,
                &cancelled,
                |rejected| {
                    let (backend, index) = if rejected.contains(&("vulkan".into(), Some(1))) {
                        ("cpu", None)
                    } else {
                        ("vulkan", Some(1))
                    };
                    Ok(super::ResolvedEngine {
                        selection: (backend.into(), engine.clone(), None, index),
                        runtime: crate::runtime_snapshot::RuntimeSnapshot::capture(
                            &engine, None, &cancelled,
                        )?,
                        cuda_uuid: None,
                    })
                },
                |selection, _, fallback| {
                    attempted.push(selection.0.clone());
                    if selection.0 == "cpu" {
                        assert!(fallback.unwrap().contains("device lost"));
                        return Ok(());
                    }
                    assert!(fallback.is_none());
                    if job_error {
                        return Err(super::InferenceAttemptError::Job("Disk penuh".into()));
                    }
                    cancelled.store(cancel_after_gpu, std::sync::atomic::Ordering::SeqCst);
                    Err(super::InferenceAttemptError::Backend("device lost".into()))
                },
            );
            if requested == "auto" && !job_error && !cancel_after_gpu {
                assert_eq!(result.unwrap(), "cpu");
                assert_eq!(attempted, ["vulkan", "cpu"]);
                assert!(engines.rejected.contains(&("vulkan".into(), Some(1))));
            } else {
                let error = result.unwrap_err();
                assert_eq!(attempted, ["vulkan"]);
                assert!(engines.rejected.is_empty());
                assert_eq!(
                    crate::io_cancel::is_cancellation_error(&error),
                    cancel_after_gpu
                );
            }
        }
    }

    #[test]
    fn gpu_log_failure_is_distinguished_from_shared_job_errors() {
        let no_cuda = "ggml_cuda_init: failed to initialize CUDA: no CUDA-capable device is detected\nwhisper_backend_init_gpu: no GPU found";
        let windows_access_violation = Some(0xC000_0005_u32 as i32);
        assert!(super::gpu_execution_failure(
            windows_access_violation,
            no_cuda,
            "cuda"
        ));
        assert!(!super::gpu_execution_failure(
            windows_access_violation,
            no_cuda,
            "cpu"
        ));
        assert!(super::require_gpu_backend_attestation(no_cuda, "cuda", Some(0)).is_err());
        for (backend, device, error) in [
            ("cuda", "CUDA0", "ggml_cuda: CUDA error: out of memory"),
            (
                "metal",
                "MTL0",
                "ggml_metal: error: failed to allocate buffer",
            ),
            ("vulkan", "Vulkan1", "ggml_vulkan: vk::DeviceLostError"),
        ] {
            assert!(super::gpu_execution_failure(Some(1), error, backend));
            assert!(!super::gpu_execution_failure(
                Some(1),
                "failed to open WAV input",
                backend
            ));
            assert!(!super::gpu_execution_failure(Some(1), error, "cpu"));
            let log = format!("whisper_backend_init_gpu: using {device} backend");
            let ordinal = if backend == "vulkan" { 1 } else { 0 };
            assert!(super::require_gpu_backend_attestation(&log, backend, Some(ordinal)).is_ok());
            assert!(
                super::require_gpu_backend_attestation(&log, backend, Some(ordinal + 1)).is_err()
            );
            let failed = format!("{log}\nfailed to initialize {device} backend");
            assert!(
                super::require_gpu_backend_attestation(&failed, backend, Some(ordinal)).is_err()
            );
        }
    }

    #[test]
    fn whisper_paths_in_status_logs_do_not_change_auto_fallback() {
        let loading = "whisper_init_from_file_with_params_no_state: loading model from 'C:\\Users\\Permission Denied\\ggml-base.bin'";
        let processing =
            "main: processing 'C:\\Users\\Failed to Open\\current.wav' (16000 samples, 1.0 sec)";
        let device_lost = "ggml_vulkan: device lost on AMD Radeon 780M";
        assert!(super::gpu_execution_failure(
            Some(10),
            &format!("{loading}\n{processing}\n{device_lost}"),
            "vulkan"
        ));

        let loading = "whisper_init_from_file_with_params_no_state: loading model from 'C:\\Users\\GPU Error\\ggml-base.bin'";
        assert!(!super::gpu_execution_failure(
            Some(3),
            &format!("{loading}\nerror: failed to initialize whisper context"),
            "vulkan"
        ));
        assert!(!super::gpu_execution_failure(
            Some(10),
            &format!("{device_lost}\nerror: failed to read audio file 'current.wav'"),
            "vulkan"
        ));
    }

    #[test]
    fn conversion_limit_includes_a_sentinel_beyond_the_accepted_duration() {
        assert_eq!(ffmpeg_target_duration(0.25), 3.25);
        assert_eq!(ffmpeg_target_duration(12.0), 15.0);
        assert_eq!(
            ffmpeg_target_duration(super::MAX_MEDIA_DURATION_SECONDS),
            super::MAX_MEDIA_DURATION_SECONDS + 1.0
        );
    }

    #[test]
    fn media_preflight_reserves_wav_and_safety_buffer_without_assuming_a_maximum_download() {
        for duration in [1.0, 60.0, super::MAX_MEDIA_DURATION_SECONDS] {
            let local = super::media_disk_reservation(duration);
            assert_eq!(
                local,
                super::pcm_wav_bytes(duration) + DISK_SAFETY_BUFFER_BYTES
            );
            assert!(local < 1024 * 1024 * 1024 + DISK_SAFETY_BUFFER_BYTES);
        }
    }

    #[test]
    fn periodic_disk_reservation_counts_only_remaining_bytes() {
        let required = remaining_disk_reservation(600, 1_000, 200);
        assert_eq!(required, 400 + 200 + DISK_SAFETY_BUFFER_BYTES);
    }

    #[test]
    fn cpu_watchdog_allows_longer_silent_work() {
        assert_eq!(whisper_inactivity_timeout("cpu"), CPU_INACTIVITY_TIMEOUT);
        assert_eq!(
            whisper_inactivity_timeout("vulkan"),
            PROCESS_INACTIVITY_TIMEOUT
        );
    }

    #[test]
    fn cpu_thread_selection_uses_more_cores_without_becoming_unbounded() {
        assert_eq!(whisper_thread_count(4, "cpu"), 4);
        assert_eq!(whisper_thread_count(32, "cpu"), 16);
        assert_eq!(whisper_thread_count(32, "cuda"), 12);
    }
}
