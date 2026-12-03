use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use tauri::{AppHandle, Emitter};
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
        detect_nvidia_driver_version, ensure_cuda_install_supported, UsageMonitor,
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
    write_audio_cache_metadata_with_recovery(job_dir, request, audio_ready, false)
}

fn write_audio_cache_metadata_with_recovery(
    job_dir: &Path,
    request: &TranscriptRequest,
    audio_ready: bool,
    audio_recovered: bool,
) -> Result<(), String> {
    let metadata = AudioCacheMetadata {
        audio_recovered,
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
            || duration.is_some_and(|duration| {
                (cache.duration - duration).abs() > MEDIA_DURATION_TOLERANCE_SECONDS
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

fn has_saved_download(job: &Path) -> Result<bool, String> {
    for entry in fs::read_dir(job).map_err(|e| format!("Gagal membaca progres unduhan: {e}"))? {
        let entry = entry.map_err(|e| format!("Gagal membaca progres unduhan: {e}"))?;
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("Gagal memeriksa progres unduhan: {e}"))?;
        if entry.file_name().to_string_lossy().starts_with("source.")
            && metadata.is_file()
            && !metadata.file_type().is_symlink()
            && metadata.len() > 0
        {
            return Ok(true);
        }
    }
    Ok(false)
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
    // A shorter audio track is legitimate. Never claim it covered the source
    // metadata's full duration: retain that discrepancy for the result UI.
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
        let file_type = entry
            .file_type()
            .map_err(|e| format!("Gagal membaca tipe entry pemakaian disk: {e}"))?;
        if file_type.is_symlink() {
            return Err("Folder job berisi symbolic link yang tidak diizinkan.".into());
        }
        if file_type.is_file() {
            let size = entry
                .metadata()
                .map_err(|e| format!("Gagal membaca metadata pemakaian disk: {e}"))?
                .len();
            largest = largest.max(size);
        }
    }
    Ok(largest)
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
    Position(f64),
}

struct MediaWatchdog {
    last_advance: Instant,
    bytes: u64,
    position: f64,
}

impl MediaWatchdog {
    fn new(now: Instant) -> Self {
        Self {
            last_advance: now,
            bytes: 0,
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
    mut on_line: impl FnMut(&str) -> Result<Option<MediaAdvance>, String>,
) -> Result<(ExitStatus, String), MediaCommandError> {
    let mut lines = process::OutputLines::default();
    let mut stderr = Vec::with_capacity(MAX_CAPTURED_STDERR_BYTES);
    let mut truncated = false;
    let mut watchdog = MediaWatchdog::new(Instant::now());
    let mut stalled = false;
    let mut last_quota_check = Instant::now();
    let mut monitor = None;
    let mut active = None;
    let outcome = process::run_piped(
        command,
        timeout,
        Some(context.cancelled),
        |pid| {
            active = Some(process::ActiveProcessGuard::new(context.active_pid, pid)?);
            monitor = Some(context.usage.track_process(pid));
            Ok(())
        },
        |event| {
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
        },
    );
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
    r#""extractor_key":%(extractor_key|null)j}"#,
);
const DOWNLOADED_FILE_MARKER: &str = "WT_DOWNLOADED_FILE=";
const DOWNLOADED_FILE_TEMPLATE: &str = "after_move:WT_DOWNLOADED_FILE=%(filepath)j";

fn verified_download_path(job_dir: &Path, reported_path: &str) -> Result<PathBuf, String> {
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
    if size == 0 || size > MAX_MEDIA_DOWNLOAD_BYTES_VALUE {
        return Err("Ukuran audio sumber berada di luar batas yang diizinkan.".into());
    }
    Ok(canonical)
}

fn validate_youtube_download_metadata(raw: &str, url: &str, inspected: f64) -> Result<(), String> {
    let metadata: serde_json::Value = serde_json::from_str(raw)
        .map_err(|error| format!("Metadata download YouTube tidak valid: {error}"))?;
    let duration = crate::sources::inspected_duration(&metadata, url, || {
        Err("Durasi download YouTube tidak tersedia.".into())
    })?;
    download_needs_duration_probe(&duration.to_string(), inspected)?;
    Ok(())
}

fn run_download(
    context: &JobContext,
    request: &TranscriptRequest,
    job_dir: &Path,
) -> Result<(PathBuf, bool), String> {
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
    let mut needs_duration_probe = probe_eligible;
    let template = job_dir.join("source.%(ext)s");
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
    let mut command = Command::new(yt_dlp);
    process::hide_console(&mut command);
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
            "-f",
            "bestaudio/best",
            "-o",
        ])
        .arg(&template)
        .args(source_js_runtime_args(&url, context.active_pid, context.cancelled)?)
        .args(cookie_jar.args())
        .args(if youtube {
            vec!["--abort-on-unavailable-fragments", "--no-simulate", "--print", YOUTUBE_DOWNLOAD_METADATA_TEMPLATE]
        } else if probe_eligible {
            vec!["--no-simulate", "--print", "before_dl:WT_SOURCE_DURATION=%(duration|NA)s"]
        } else { vec![] })
        .arg(&url)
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
                    validate_youtube_download_metadata(raw, &url, request.duration)?;
                    youtube_metadata_seen = true;
                }
            }
            if probe_eligible {
                if let Some(value) = line.strip_prefix("WT_SOURCE_DURATION=") {
                    needs_duration_probe = download_needs_duration_probe(value, request.duration)?;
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
    let (status, stderr) =
        verify_external_growth(context, transfer, || history::cleanup_source_audio(job_dir))?;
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
    )?;
    Ok((source, needs_duration_probe))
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
    command
        .args([
            "-y",
            "-nostdin",
            "-nostats",
            "-loglevel",
            "error",
            "-progress",
            "pipe:1",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(input)
        // Match the first audio stream inspected by the duration probe.
        .args(["-map", "0:a:0", "-t"])
        .arg(format!("{:.3}", ffmpeg_target_duration(duration)))
        .args(["-af", "apad=whole_dur=1"])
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
) -> Result<(), String> {
    let probe = || run_engine_probe(context, "cuda", engine, model, None, Some(gpu));
    match (
        runtime.probe_fingerprint(),
        gpu.uuid.as_deref(),
        detect_nvidia_driver_version(Some(context.cancelled)),
    ) {
        (Some(files), Some(uuid), Some(driver)) => {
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
            let nvidia = detect_nvidia(Some(context.cancelled)).is_some();
            let (cuda, runtime) =
                crate::paths::engine_with_snapshot(app, "cuda", context.cancelled)?;
            if !cfg!(all(target_os = "windows", target_arch = "x86_64")) {
                Err("CUDA hanya tersedia pada build Windows yang didukung.".into())
            } else if !nvidia {
                Err("CUDA tidak melihat perangkat NVIDIA yang dapat dipetakan. Periksa visibilitas GPU dan driver.".into())
            } else if let Err(error) = ensure_cuda_install_supported(Some(context.cancelled)) {
                Err(error)
            } else if !is_regular_file(&cuda) {
                Err("CUDA engine belum terpasang. Install CUDA acceleration dari Settings terlebih dahulu.".into())
            } else {
                let device_index = requested_device_index(requested_device_id, "cuda")?;
                let gpu = match device_index {
                    Some(index) => detect_nvidia_device(index, Some(context.cancelled))
                        .ok_or_else(|| format!("NVIDIA device {index} tidak lagi terdeteksi."))?,
                    None => detect_nvidia(Some(context.cancelled))
                        .ok_or_else(|| "NVIDIA GPU/driver tidak terdeteksi.".to_string())?,
                };
                let device_index = gpu.device_index.ok_or_else(|| {
                    format!(
                        "NVIDIA device {} tidak memiliki indeks perangkat.",
                        gpu.name
                    )
                })?;
                run_cuda_probe_with_vram_guard(model_id, &gpu, || {
                    ensure_cuda_probe(context, &cuda, model, &runtime, &gpu)
                })?;
                Ok(ResolvedEngine {
                    selection: ("cuda".into(), cuda, None, Some(device_index)),
                    cuda_uuid: gpu.uuid,
                    runtime,
                })
            }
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
                if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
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
                    let selection = try_cuda_devices(
                        &cuda_devices,
                        |gpu| {
                            let device_index = gpu.device_index.ok_or_else(|| {
                                format!(
                                    "NVIDIA device {} tidak memiliki indeks perangkat.",
                                    gpu.name
                                )
                            })?;
                            let device_id = format!("cuda:{device_index}");
                            let selection = choose_backend(
                                context,
                                "cuda",
                                Some(&device_id),
                                model,
                                wav,
                                model_id,
                                rejected,
                            )?;
                            Ok(selection)
                        },
                        || context.is_cancelled(),
                        &mut failures,
                    )?;
                    if let Some(mut selection) = selection {
                        let backend = &selection.selection.0;
                        let message = (!failures.is_empty())
                            .then(|| format!("Auto beralih ke {backend}: {}", failures.join("; ")));
                        selection.selection.2 = message;
                        return Ok(selection);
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

enum WhisperAttemptError {
    Backend(String),
    Job(String),
}

impl From<String> for WhisperAttemptError {
    fn from(error: String) -> Self {
        Self::Job(error)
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
    ) -> Result<(), WhisperAttemptError>,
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
            Err(WhisperAttemptError::Backend(error)) if requested == "auto" && backend != "cpu" => {
                crate::io_cancel::check(cancelled)?;
                let key = (backend.clone(), *device_index);
                if !engines.rejected.insert(key) {
                    return Err(combine_failures(&failures, error));
                }
                failures.push(format!("{backend}: {error}"));
                engines.selected = None;
            }
            Err(WhisperAttemptError::Backend(error) | WhisperAttemptError::Job(error)) => {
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
) -> Result<(), WhisperAttemptError> {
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
                .map_err(WhisperAttemptError::Backend)?,
            None => detect_nvidia(Some(context.cancelled))
                .ok_or_else(|| {
                    "NVIDIA GPU tidak lagi terdeteksi. Pilih CPU atau periksa driver.".to_string()
                })
                .map_err(WhisperAttemptError::Backend)?,
        };
        if cuda_uuid.is_some() && gpu.uuid.as_deref() != cuda_uuid {
            return Err(WhisperAttemptError::Backend(
                "Perangkat NVIDIA pada indeks terpilih berubah setelah capability probe.".into(),
            ));
        }
        models::ensure_vram_available(config.model_id, gpu.available_memory_mb())
            .map_err(WhisperAttemptError::Backend)?;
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
        configure_cuda_command(&mut command, gpu).map_err(WhisperAttemptError::Backend)?;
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
    let progress_re = Regex::new(r"progress\s*=\s*([0-9]+)%").unwrap();
    let mut last_progress_event = None;
    let inference = run_media_command(
        context,
        &mut command,
        process::OutputStream::Stderr,
        whisper_inactivity_timeout(resolved_backend),
        None,
        |line| {
            if let Some(caps) = progress_re.captures(line) {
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
            WhisperAttemptError::Backend(message)
        }
        other => WhisperAttemptError::Job(other.into()),
    })?;
    if !status.success() {
        let retry = !context.is_cancelled()
            && gpu_execution_failure(status.code(), &stderr, resolved_backend);
        let error = process_failed(context.cancelled, stderr, "Whisper");
        return Err(if retry {
            WhisperAttemptError::Backend(error)
        } else {
            WhisperAttemptError::Job(error)
        });
    }
    if resolved_backend != "cpu" {
        let engine_device_index = if resolved_backend == "cuda" {
            Some(0)
        } else {
            device_index
        };
        require_gpu_backend_attestation(&stderr, resolved_backend, engine_device_index)
            .map_err(WhisperAttemptError::Backend)?;
    }
    Ok(())
}

fn run_qwen(
    context: &JobContext,
    wav: &Path,
    prefix: &Path,
    model: &Path,
    config: WhisperConfig<'_>,
    runtime: &crate::runtime_snapshot::RuntimeSnapshot,
    resolved_cuda: &mut Option<ResolvedEngine>,
) -> Result<checkpoint::ChunkOutput, String> {
    runtime.validate(context.cancelled)?;
    if config.backend == "vulkan" {
        return Err(
            "Qwen belum mendukung pilihan Vulkan di WhisperTube. Pilih Auto, CUDA, atau CPU."
                .into(),
        );
    }
    let mut gpu = None;
    let mut cuda_engine = None;
    let qwen_backends = crate::qwen::supported_backends();
    if qwen_backends.contains(&"cuda") && matches!(config.backend, "cuda" | "auto") {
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
            |gpu| crate::system::nvidia_compute_capability(gpu, Some(context.cancelled)),
        )? {
            let already_resolved = resolved_cuda.is_some();
            let selection = resolve_engine(resolved_cuda, context.cancelled, || {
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
        .arg(config.language)
        .current_dir(folder);
    let mut search = vec![folder.to_path_buf()];
    if let Some(engine) = &cuda_engine {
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
    if let Some(gpu) = &gpu {
        configure_cuda_command(&mut command, gpu)?;
    }
    context
        .usage
        .set_target(backend, gpu.as_ref().and_then(|gpu| gpu.device_index));
    let mut last_progress_event = None;
    let inference = run_media_command(
        context,
        &mut command,
        process::OutputStream::Stderr,
        whisper_inactivity_timeout(backend),
        None,
        |line| {
            if let Some(percent) = line
                .strip_prefix("QWEN_PROGRESS ")
                .and_then(|s| s.parse::<f64>().ok())
            {
                context.emit_media_progress(
                    ProgressUpdate {
                        stage: "transcribing",
                        message_code: "checkpoint_progress",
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
    })?;
    // The reservation retains CUDA dependency handles across all sections.
    if !status.success() {
        return Err(process_failed(context.cancelled, stderr, "Qwen"));
    }
    let bytes = read_bounded_file(
        &prefix.with_extension("json"),
        checkpoint::MAX_CHECKPOINT_BYTES,
        "hasil Qwen",
    )?;
    let output: crate::qwen::WorkerOutput =
        serde_json::from_slice(&bytes).map_err(|e| format!("Hasil worker Qwen invalid: {e}"))?;
    if output.backend != backend {
        return Err("Backend hasil Qwen berbeda dari perangkat yang diminta.".into());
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
    let duration_seconds = request.duration.max(0.0).ceil() as u64;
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
    if !audio_ready {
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
        let (source, needs_duration_probe) = match local_audio.as_ref() {
            Some(input) => (input.decode_path().to_path_buf(), false),
            None => run_download(&context, &request, &job_dir)?,
        };
        if context.is_cancelled() {
            return Err("Job dibatalkan.".into());
        }

        if needs_duration_probe {
            let actual =
                crate::sources::probe_local_duration(&ffmpeg, &source, &active_pid, &cancelled)?;
            if (actual - request.duration).abs() > MEDIA_DURATION_TOLERANCE_SECONDS {
                return Err("Durasi audio berubah setelah pemeriksaan. Periksa ulang URL sebelum transkripsi.".into());
            }
            // Metadata can round seconds or include slightly different codec
            // padding. Convert the measured audio length, never truncate it to
            // the earlier estimate after accepting this small difference.
            request.duration = actual;
            storage.check_growth(MAX_AUDIO_CACHE_METADATA_BYTES)?;
            write_audio_cache_metadata(&job_dir, &request, false)?;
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
            write_audio_cache_metadata_with_recovery(&job_dir, &request, true, audio_recovered)?;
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
    let (audio_duration, source_duration) = reconciled_audio_duration(&audio, request.duration);
    let mut resolved_engine = WhisperEngines::default();
    let mut qwen_cuda_engine = None;
    let completed = checkpoint::transcribe_with_budget(
        &audio,
        job_dir,
        checkpoint::CheckpointRequest {
            request: &request,
            verified_legacy_source,
        },
        |chunk_wav, prefix, language, span| {
            let required = fs::metadata(chunk_wav)
                .map_err(|e| format!("Gagal membaca potongan audio: {e}"))?
                .len()
                .saturating_mul(2)
                .saturating_add(model_bytes)
                .saturating_add(512 * 1024 * 1024);
            resources::require_memory(required, "inference potongan transkripsi")?;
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
                    &mut qwen_cuda_engine,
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
        if let Err(error) = remove_file_if_present(&wav, "WAV hasil konversi") {
            eprintln!("WhisperTube audio cleanup warning: {error}");
        }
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
            super::verified_download_path(&job, current.to_str().unwrap()).unwrap(),
            fs::canonicalize(current).unwrap()
        );
        for path in [&partial, &external] {
            assert!(super::verified_download_path(&job, path.to_str().unwrap()).is_err());
        }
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
                Ok(())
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
        // Normal rounding and codec padding are accepted without a full second decode.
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

    #[test]
    #[ignore = "Requires prepared platform FFmpeg runtime; run explicitly with --ignored"]
    fn native_ffmpeg_accepts_short_track_but_rejects_corrupt_partial_decode() {
        use std::io::Write;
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
        super::write_audio_cache_metadata_with_recovery(&root, &request, true, true).unwrap();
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
                        return Err(super::WhisperAttemptError::Job("Disk penuh".into()));
                    }
                    cancelled.store(cancel_after_gpu, std::sync::atomic::Ordering::SeqCst);
                    Err(super::WhisperAttemptError::Backend("device lost".into()))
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
