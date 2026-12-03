use reqwest::Client as AsyncClient;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime},
};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use crate::{
    network,
    paths::{engine_available, engine_path, model_path, models_dir, user_runtime_dir},
    system,
    types::{CudaDownloadPayload, ModelDownloadPayload, ModelInfo},
};

// Upstream publishes v1.9.5 binaries as b5454 (d1be6fde11ac6e0407606b4e42fe72d34add8037).
const CUDA_ENGINE_ASSET_TAG: &str = "b5454";
const CUDA_ENGINE_BUILD: &str = "12.4.0";
const CUDA_ENGINE_SHA256: &str = "afef0b881c500958921c3f5523b50e59ee2ec9b6f5cbd25b324c51ed308a957a";
const MAX_CUDA_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
// Keep connection establishment bounded, but allow GitHub/CDN responses and
// slow links more time before declaring the large CUDA archive stalled.
const CUDA_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CUDA_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);
const CUDA_CHUNK_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(120);
const CUDA_DOWNLOAD_ATTEMPTS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ModelFingerprint {
    size: u64,
    modified: SystemTime,
    identity: Option<[u64; 3]>,
    changed: [i64; 2],
}

#[derive(Clone, Copy)]
struct ModelVerification {
    fingerprint: ModelFingerprint,
    expected_sha256: &'static str,
    valid: bool,
}

const MODEL_INVALID: &str = "model_invalid:";
static VERIFIED_MODELS: OnceLock<Mutex<HashMap<PathBuf, ModelVerification>>> = OnceLock::new();

fn verified_models() -> &'static Mutex<HashMap<PathBuf, ModelVerification>> {
    VERIFIED_MODELS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn clear_verified_models() {
    if let Ok(mut cache) = verified_models().lock() {
        cache.clear();
    }
}

fn model_fingerprint(path: &Path) -> Result<ModelFingerprint, String> {
    open_model_for_verification(path).map(|(_, fingerprint)| fingerprint)
}

fn open_model_for_verification(path: &Path) -> Result<(fs::File, ModelFingerprint), String> {
    let file =
        crate::durable::open_regular_read(path).map_err(|e| format!("Gagal membuka model: {e}"))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("Gagal membaca metadata model: {e}"))?;
    let (identity, changed) = crate::runtime_snapshot::file_identity(&file, &metadata);
    let fingerprint = ModelFingerprint {
        identity,
        changed,
        size: metadata.len(),
        modified: metadata
            .modified()
            .map_err(|e| format!("Waktu perubahan model tidak dapat dibaca: {e}"))?,
    };
    Ok((file, fingerprint))
}

struct TemporaryFileGuard {
    path: PathBuf,
    committed: bool,
}

impl TemporaryFileGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for TemporaryFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            if let Err(error) = fs::remove_file(&self.path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "WhisperTube model temporary file cleanup warning ({}): {error}",
                        self.path.display()
                    );
                }
            }
        }
    }
}

fn cuda_engine_url() -> String {
    format!(
        "https://github.com/ggml-org/whisper.cpp/releases/download/{CUDA_ENGINE_ASSET_TAG}/whisper-bin-win-cuda-{CUDA_ENGINE_BUILD}-x64.zip"
    )
}

#[derive(Clone)]
pub struct ModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub size_mb: u64,
    pub vram_required_mb: u64,
    pub sha256: &'static str,
}

// SHA-256 values are pinned Git LFS object IDs from the matching Hugging Face
// repositories. Qwen additionally pins the conversion repository revision.
// Every model is hash-verified before use.
const MODELS: [ModelSpec; 4] = [
    ModelSpec {
        id: crate::qwen::MODEL_ID,
        label: "Qwen3-ASR 1.7B Q8",
        description: "Alibaba multilingual ASR; subtitle timing follows audio chunks",
        size_mb: 2084,
        vram_required_mb: 4096,
        sha256: "9a0d81792dfea2d5f278b8a63deb3ea6e02139ce42c2301f32ea19c4f77526b7",
    },
    ModelSpec {
        id: "base",
        label: "Fast",
        description: "Ringan untuk CPU/laptop sederhana",
        size_mb: 142,
        vram_required_mb: 2048,
        sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
    },
    ModelSpec {
        id: "large-v3-turbo-q5_0",
        label: "Balanced",
        description: "Default: cepat dan akurat untuk penggunaan umum",
        size_mb: 547,
        vram_required_mb: 4096,
        sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
    },
    ModelSpec {
        id: "large-v3-q5_0",
        label: "Accurate",
        description: "Akurasi tinggi, lebih berat dan lambat",
        size_mb: 1100,
        vram_required_mb: 7168,
        sha256: "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1",
    },
];

pub fn model_spec(id: &str) -> Result<ModelSpec, String> {
    MODELS
        .iter()
        .find(|model| model.id == id)
        .cloned()
        .ok_or_else(|| format!("Model tidak dikenal: {id}"))
}

pub fn model_filename(id: &str) -> String {
    if crate::qwen::is_qwen(id) {
        crate::qwen::MODEL_FILE.into()
    } else {
        format!("ggml-{id}.bin")
    }
}

fn model_weights_ready(path: &Path) -> bool {
    let invalid = verified_models()
        .lock()
        .ok()
        .and_then(|cache| cache.get(path).filter(|entry| !entry.valid).copied());
    match invalid {
        Some(entry) => model_fingerprint(path).is_ok_and(|actual| actual != entry.fingerprint),
        None => true,
    }
}

pub fn list_models(
    app: &AppHandle,
    mut qwen_runtime: Option<bool>,
) -> Result<Vec<ModelInfo>, String> {
    // A full UI refresh supplies its system-status result. Job startup and model
    // installation perform their own checks before using the runtime.
    let dir = models_dir(app)?;
    Ok(list_models_in(&dir, || {
        *qwen_runtime.get_or_insert_with(|| crate::qwen::installed(app))
    }))
}

fn list_models_in(dir: &Path, mut qwen_runtime: impl FnMut() -> bool) -> Vec<ModelInfo> {
    MODELS
        .iter()
        .map(|model| {
            let path = dir.join(model_filename(model.id));
            let weights = fs::symlink_metadata(&path)
                .ok()
                .filter(|metadata| metadata.is_file() && !crate::durable::is_link(metadata));
            let weights_present = weights.is_some();
            let weights_ready =
                weights.is_some_and(|metadata| metadata.len() > 0) && model_weights_ready(&path);
            ModelInfo {
                weights_present,
                id: model.id.into(),
                label: model.label.into(),
                description: model.description.into(),
                size_mb: model.size_mb,
                vram_required_mb: model.vram_required_mb,
                installed: weights_ready && (!crate::qwen::is_qwen(model.id) || qwen_runtime()),
            }
        })
        .collect()
}

pub fn recommended_model_id(available_vram_mb: Option<u64>) -> String {
    let available = available_vram_mb.unwrap_or_default();
    MODELS
        .iter()
        .rev()
        .find(|model| !crate::qwen::is_qwen(model.id) && available >= model.vram_required_mb)
        .map(|model| model.id)
        .unwrap_or("base")
        .to_string()
}

pub fn recommended_model_id_for_system(
    available_vram_mb: Option<u64>,
    cuda_ready: bool,
    has_discrete_vulkan: bool,
    metal_ready: bool,
    cpu_threads: usize,
) -> String {
    if cuda_ready {
        return recommended_model_id(available_vram_mb);
    }

    // Without a ready CUDA backend, NVIDIA VRAM is not a reliable basis for
    // recommending Accurate: Auto may resolve to Vulkan on another adapter or
    // fall back to CPU. Keep non-CUDA recommendations conservative.
    if has_discrete_vulkan || metal_ready || cpu_threads >= 12 {
        "large-v3-turbo-q5_0".into()
    } else {
        "base".into()
    }
}

pub fn ensure_vram_available(model_id: &str, available_vram_mb: Option<u64>) -> Result<(), String> {
    let spec = model_spec(model_id)?;
    let available = available_vram_mb.ok_or_else(|| {
        "VRAM NVIDIA tidak bisa dibaca. Tutup aplikasi GPU lain atau gunakan CPU secara manual."
            .to_string()
    })?;
    if available < spec.vram_required_mb {
        return Err(format!(
            "Model {} membutuhkan sekitar {:.1} GB VRAM bebas, tetapi yang tersedia hanya {:.1} GB. Pilih model yang lebih ringan atau tutup aplikasi GPU lain.",
            spec.label,
            spec.vram_required_mb as f64 / 1024.0,
            available as f64 / 1024.0,
        ));
    }
    Ok(())
}

pub fn ensure_download_supported(
    app: &AppHandle,
    model_id: &str,
    compute_device_id: Option<&str>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let spec = model_spec(model_id)?;
    let target_id = compute_device_id.unwrap_or("auto");

    if let Some(index) = target_id.strip_prefix("cuda:") {
        let index = index
            .parse::<usize>()
            .map_err(|_| format!("Target CUDA tidak valid: {target_id}."))?;
        let gpu = system::detect_nvidia_device(index, Some(cancelled))
            .ok_or_else(|| format!("NVIDIA device {index} tidak terdeteksi."))?;
        return ensure_vram_available(spec.id, gpu.available_memory_mb());
    }

    if let Some(index) = target_id.strip_prefix("vulkan:") {
        let index = index
            .parse::<usize>()
            .map_err(|_| format!("Target Vulkan tidak valid: {target_id}."))?;
        let devices = system::detect_vulkan_devices(app, cancelled)?;
        if !devices
            .iter()
            .any(|device| device.device_index == Some(index))
        {
            return Err(format!("Vulkan device {index} tidak terdeteksi."));
        }
        return Ok(());
    }

    if target_id == "cuda" {
        let gpu = system::detect_nvidia(Some(cancelled))
            .ok_or_else(|| "NVIDIA GPU/driver tidak terdeteksi.".to_string())?;
        return ensure_vram_available(spec.id, gpu.available_memory_mb());
    }

    if target_id == "vulkan" && !engine_available(app, "vulkan")? {
        return Err("Vulkan engine belum terpasang.".into());
    }

    Ok(())
}

fn verify_sha256_file(path: &Path, expected: &str, cancelled: &AtomicBool) -> Result<(), String> {
    let actual = crate::io_cancel::file_sha256(path, cancelled)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 model tidak cocok. Expected {expected}, actual {actual}. File tidak dapat digunakan."
        ));
    }
    Ok(())
}

pub fn verify_model_file(
    path: &Path,
    model_id: &str,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    crate::io_cancel::check(cancelled)?;
    let spec = model_spec(model_id)?;
    let (mut file, fingerprint) = open_model_for_verification(path)
        .map_err(|error| format!("Gagal membaca metadata model {}: {error}", spec.label))?;
    if fingerprint.size == 0 {
        return Err(format!(
            "{MODEL_INVALID}Model {} kosong dan tidak dapat digunakan.",
            spec.label
        ));
    }
    if cfg!(windows)
        && fingerprint.identity.is_some()
        && verified_models()
            .lock()
            .map_err(|_| "Cache verifikasi model terkunci".to_string())?
            .get(path)
            .is_some_and(|cached| {
                cached.valid
                    && cached.expected_sha256 == spec.sha256
                    && cached.fingerprint == fingerprint
            })
    {
        return Ok(());
    }
    let actual = crate::io_cancel::hash_reader(&mut file, cancelled)?;
    let valid = actual == spec.sha256;
    let verified_fingerprint = model_fingerprint(path)
        .map_err(|error| format!("Gagal memeriksa ulang model {}: {error}", spec.label))?;
    if verified_fingerprint != fingerprint {
        return Err(format!(
            "Model {} berubah selama proses verifikasi dan tidak dapat digunakan.",
            spec.label
        ));
    }
    verified_models()
        .lock()
        .map_err(|_| "Cache verifikasi model terkunci".to_string())?
        .insert(
            path.to_path_buf(),
            ModelVerification {
                fingerprint: verified_fingerprint,
                expected_sha256: spec.sha256,
                valid,
            },
        );
    if !valid {
        return Err(format!(
            "{MODEL_INVALID}SHA-256 model {} tidak cocok. Unduh ulang model dari Settings.",
            spec.label
        ));
    }
    Ok(())
}

pub(crate) fn emit_model_progress(
    app: &AppHandle,
    id: &str,
    downloaded_bytes: u64,
    total_bytes: u64,
    bytes_per_second: Option<u64>,
    phase: &str,
    operation_id: Option<&str>,
) {
    let percent = if total_bytes > 0 {
        downloaded_bytes as f64 / total_bytes as f64 * 100.0
    } else {
        0.0
    };
    let _ = app.emit(
        "model-download",
        ModelDownloadPayload {
            id: id.into(),
            operation_id: operation_id.map(str::to_owned),
            phase: phase.into(),
            downloaded_bytes,
            total_bytes,
            percent: percent.clamp(0.0, 100.0),
            bytes_per_second,
        },
    );
}

pub async fn download_model(
    app: AppHandle,
    model_id: String,
    cancelled: Arc<AtomicBool>,
    operation_id: Option<&str>,
) -> Result<(), String> {
    let spec = model_spec(&model_id)?;
    if crate::qwen::is_qwen(&model_id) {
        crate::qwen::ensure_runtime(&app, cancelled.clone(), operation_id).await?;
    }
    let dest = model_path(&app, &model_id)?;
    let temp = dest.with_extension("bin.download");
    let temp_guard = TemporaryFileGuard::new(temp.clone());
    match tokio::fs::remove_file(&temp).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Gagal membersihkan download model lama: {error}")),
    }
    if crate::paths::is_regular_file(&dest) {
        let dest_for_verify = dest.clone();
        let cancel_for_verify = cancelled.clone();
        let existing = tokio::task::spawn_blocking(move || {
            verify_model_file(&dest_for_verify, &model_id, &cancel_for_verify)
        })
        .await
        .map_err(|e| format!("Verifikasi model gagal: {e}"))?;
        match existing {
            Ok(()) => return Ok(()),
            Err(error) if error.starts_with(MODEL_INVALID) => {}
            Err(error) => return Err(error),
        }
    } else if dest.symlink_metadata().is_ok() {
        let invalid_dest = dest.clone();
        tokio::task::spawn_blocking(move || clear_invalid_model_destination(&invalid_dest))
            .await
            .map_err(|e| format!("Pembersihan model invalid gagal dijalankan: {e}"))??;
    }
    let url = if crate::qwen::is_qwen(spec.id) {
        crate::qwen::MODEL_URL.to_owned()
    } else {
        format!(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-{}.bin?download=true",
            spec.id
        )
    };
    let client = AsyncClient::builder()
        .https_only(true)
        .user_agent(concat!("WhisperTube/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("Gagal membuat HTTP client: {e}"))?;
    let mut response = network::send_cancelable(
        client.get(url),
        &cancelled,
        Duration::from_secs(30),
        "model",
    )
    .await?;
    if !response.status().is_success() {
        return Err(format!(
            "Server model mengembalikan HTTP {}",
            response.status()
        ));
    }
    let total = response
        .content_length()
        .unwrap_or(spec.size_mb * 1024 * 1024);
    let max_download_bytes = spec.size_mb.saturating_mul(1024 * 1024).saturating_mul(5) / 4;
    if total > max_download_bytes {
        return Err("Ukuran model dari server melebihi batas aman.".into());
    }
    crate::resources::require_disk(
        &dest,
        total.saturating_add(256 * 1024 * 1024),
        "download model",
    )?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await
        .map_err(|e| format!("Gagal membuat file model: {e}"))?;
    let mut downloaded = 0u64;
    let download_started_at = Instant::now();
    let mut last_progress = Duration::ZERO;
    emit_model_progress(&app, spec.id, 0, total, None, "model", operation_id);
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Download model dibatalkan.".into());
        }
        let chunk = network::next_chunk_cancelable(
            &mut response,
            &cancelled,
            Duration::from_secs(30),
            "model",
        )
        .await?;
        let Some(chunk) = chunk else {
            break;
        };
        if downloaded.saturating_add(chunk.len() as u64) > max_download_bytes {
            return Err("Download model melebihi batas ukuran aman.".into());
        }
        if cancelled.load(Ordering::SeqCst) {
            return Err("Download model dibatalkan.".into());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Gagal menulis model: {e}"))?;
        downloaded += chunk.len() as u64;
        let elapsed = download_started_at.elapsed().as_secs_f64();
        let bytes_per_second = (elapsed > 0.0).then(|| (downloaded as f64 / elapsed) as u64);
        if network::download_progress_due(download_started_at.elapsed(), &mut last_progress) {
            emit_model_progress(
                &app,
                spec.id,
                downloaded,
                total,
                bytes_per_second,
                "model",
                operation_id,
            );
        }
    }
    emit_model_progress(
        &app,
        spec.id,
        downloaded,
        total,
        None,
        "model",
        operation_id,
    );
    file.flush()
        .await
        .map_err(|e| format!("Gagal menyelesaikan file model: {e}"))?;
    file.sync_all()
        .await
        .map_err(|e| format!("Gagal menyinkronkan file model: {e}"))?;
    drop(file);
    let temp_for_verify = temp.clone();
    let expected_sha256 = spec.sha256;
    let cancel_for_verify = cancelled.clone();
    tokio::task::spawn_blocking(move || {
        verify_sha256_file(&temp_for_verify, expected_sha256, &cancel_for_verify)
    })
    .await
    .map_err(|e| format!("Verifikasi model gagal: {e}"))??;
    if cancelled.load(Ordering::SeqCst) {
        return Err("Download model dibatalkan.".into());
    }
    let staging = temp.clone();
    tokio::task::spawn_blocking(move || crate::durable::publish(&staging, &dest))
        .await
        .map_err(|e| format!("Pemasangan model gagal dijalankan: {e}"))?
        .map_err(|e| format!("Gagal memasang model: {e}"))?;
    temp_guard.commit();
    emit_model_progress(
        &app,
        spec.id,
        downloaded,
        downloaded,
        None,
        "model",
        operation_id,
    );
    Ok(())
}

fn clear_invalid_model_destination(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("Gagal memeriksa model invalid: {error}"))?;
    if crate::durable::is_link(&metadata) {
        return Err("Model invalid berupa symbolic link dan tidak dapat diganti otomatis.".into());
    }
    if metadata.is_dir() {
        fs::remove_dir_all(path)
            .map_err(|error| format!("Gagal membersihkan folder model invalid: {error}"))
    } else {
        fs::remove_file(path)
            .map_err(|error| format!("Gagal membersihkan file model invalid: {error}"))
    }
}

fn emit_cuda_progress(
    app: &AppHandle,
    operation_id: Option<&str>,
    percent: f64,
    downloaded_bytes: u64,
    total_bytes: u64,
    bytes_per_second: Option<u64>,
) {
    let _ = app.emit(
        "cuda-download",
        CudaDownloadPayload {
            operation_id: operation_id.map(str::to_owned),
            downloaded_bytes,
            total_bytes,
            percent: percent.clamp(0.0, 100.0),
            bytes_per_second,
        },
    );
}

fn verify_sha256(path: &Path, expected: &str, cancelled: &AtomicBool) -> Result<(), String> {
    let actual = crate::io_cancel::file_sha256(path, cancelled)?;
    if actual != expected {
        return Err(format!(
            "Checksum CUDA package tidak cocok. Expected {expected}, actual {actual}. File tidak dipasang."
        ));
    }
    Ok(())
}

async fn download_cuda_package(
    app: &AppHandle,
    operation_id: Option<&str>,
    zip_path: &Path,
    staging_path: &Path,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if cancelled.load(Ordering::SeqCst) {
        return Err("Download CUDA dibatalkan.".into());
    }
    emit_cuda_progress(app, operation_id, 0.0, 0, 0, None);
    let client = AsyncClient::builder()
        .https_only(true)
        .user_agent(concat!("WhisperTube/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CUDA_CONNECT_TIMEOUT)
        .build()
        .map_err(|e| format!("Gagal membuat HTTP client CUDA: {e}"))?;
    let mut downloaded = tokio::fs::metadata(zip_path)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let mut total = None;
    let mut last_error = None;

    for attempt in 0..CUDA_DOWNLOAD_ATTEMPTS {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Download CUDA dibatalkan.".into());
        }
        let resume_from = downloaded;
        let mut request = client.get(cuda_engine_url());
        if resume_from > 0 {
            request = request.header("Range", format!("bytes={resume_from}-"));
        }
        let mut response =
            match network::send_cancelable(request, cancelled, CUDA_RESPONSE_TIMEOUT, "CUDA").await
            {
                Ok(response) => response,
                Err(error) => {
                    if cancelled.load(Ordering::SeqCst) {
                        return Err("Download CUDA dibatalkan.".into());
                    }
                    last_error = Some(error);
                    if attempt + 1 < CUDA_DOWNLOAD_ATTEMPTS {
                        crate::io_cancel::sleep_async(
                            Duration::from_secs(2 * (attempt as u64 + 1)),
                            cancelled,
                        )
                        .await
                        .map_err(|_| "Download CUDA dibatalkan.".to_string())?;
                        continue;
                    }
                    break;
                }
            };

        let status = response.status();
        if status.as_u16() == 416 && resume_from > 0 {
            tokio::fs::remove_file(zip_path).await.ok();
            downloaded = 0;
            total = None;
            continue;
        }
        if !status.is_success() {
            let error = format!("Server CUDA mengembalikan HTTP {status}");
            if matches!(status.as_u16(), 408 | 429) || status.is_server_error() {
                last_error = Some(error.clone());
                if attempt + 1 < CUDA_DOWNLOAD_ATTEMPTS {
                    crate::io_cancel::sleep_async(
                        Duration::from_secs(2 * (attempt as u64 + 1)),
                        cancelled,
                    )
                    .await
                    .map_err(|_| "Download CUDA dibatalkan.".to_string())?;
                    continue;
                }
            }
            return Err(error);
        }

        let response_total = if status.as_u16() == 206 {
            let content_range = response
                .headers()
                .get("content-range")
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    "Server CUDA tidak mengirim Content-Range untuk resume.".to_string()
                })?;
            let (range, total_text) = content_range
                .strip_prefix("bytes ")
                .and_then(|value| value.split_once('/'))
                .ok_or_else(|| "Content-Range CUDA tidak valid.".to_string())?;
            let (range_start, _) = range
                .split_once('-')
                .and_then(|(start, end)| {
                    Some((start.parse::<u64>().ok()?, end.parse::<u64>().ok()?))
                })
                .ok_or_else(|| "Content-Range CUDA tidak valid.".to_string())?;
            if range_start != resume_from {
                return Err(
                    "Server CUDA melanjutkan download dari offset yang tidak sesuai.".into(),
                );
            }
            total_text.parse::<u64>().ok()
        } else {
            if resume_from > 0 {
                // The server ignored Range. Restart safely instead of appending
                // a complete response to a partial archive.
                tokio::fs::File::create(zip_path)
                    .await
                    .map_err(|e| format!("Gagal mengulang file download CUDA: {e}"))?;
                downloaded = 0;
            }
            response.content_length()
        };
        if response_total.is_some() {
            total = response_total;
        }
        if total.is_some_and(|size| size > MAX_CUDA_ARCHIVE_BYTES) {
            return Err("Ukuran CUDA package dari server melebihi batas aman.".into());
        }
        let total_bytes = total.unwrap_or(MAX_CUDA_ARCHIVE_BYTES);
        let remaining_download_bytes = total_bytes.saturating_sub(downloaded);
        crate::resources::require_disk_allocations(
            &[
                (
                    zip_path,
                    remaining_download_bytes.saturating_add(crate::archive::MAX_EXTRACTED_BYTES),
                ),
                (staging_path, crate::archive::MAX_EXTRACTED_BYTES),
            ],
            "download dan ekstraksi CUDA runtime",
        )?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(zip_path)
            .await
            .map_err(|e| format!("Gagal membuka file download CUDA: {e}"))?;
        let download_started_at = Instant::now();
        let mut last_progress = Duration::ZERO;
        emit_cuda_progress(
            app,
            operation_id,
            downloaded as f64 / total_bytes as f64 * 85.0,
            downloaded,
            total.unwrap_or(0),
            None,
        );
        let mut stream_error = None;
        let attempt_start_downloaded = downloaded;
        loop {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Download CUDA dibatalkan.".into());
            }
            let chunk = match network::next_chunk_cancelable(
                &mut response,
                cancelled,
                CUDA_CHUNK_INACTIVITY_TIMEOUT,
                "CUDA",
            )
            .await
            {
                Ok(chunk) => chunk,
                Err(error) => {
                    stream_error = Some(error);
                    break;
                }
            };
            let Some(chunk) = chunk else {
                break;
            };
            if downloaded.saturating_add(chunk.len() as u64) > MAX_CUDA_ARCHIVE_BYTES {
                return Err("Download CUDA melebihi batas ukuran aman.".into());
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("Gagal menyimpan CUDA package: {e}"))?;
            downloaded += chunk.len() as u64;
            let elapsed = download_started_at.elapsed().as_secs_f64();
            let attempt_downloaded = downloaded.saturating_sub(attempt_start_downloaded);
            let bytes_per_second =
                (elapsed > 0.0).then(|| (attempt_downloaded as f64 / elapsed) as u64);
            let percent = total.map_or(0.0, |size| downloaded as f64 / size as f64 * 85.0);
            if network::download_progress_due(download_started_at.elapsed(), &mut last_progress) {
                emit_cuda_progress(
                    app,
                    operation_id,
                    percent,
                    downloaded,
                    total.unwrap_or(0),
                    bytes_per_second,
                );
            }
        }
        emit_cuda_progress(
            app,
            operation_id,
            total.map_or(0.0, |size| downloaded as f64 / size as f64 * 85.0),
            downloaded,
            total.unwrap_or(0),
            None,
        );
        file.flush()
            .await
            .map_err(|e| format!("Gagal menyelesaikan file CUDA: {e}"))?;
        if stream_error.is_none() && total.is_none_or(|size| downloaded == size) {
            return Ok(());
        }
        last_error = stream_error.or_else(|| {
            Some(format!(
                "Download CUDA berhenti sebelum selesai ({downloaded}/{} byte).",
                total.unwrap_or(0)
            ))
        });
        if attempt + 1 < CUDA_DOWNLOAD_ATTEMPTS {
            crate::io_cancel::sleep_async(Duration::from_secs(2 * (attempt as u64 + 1)), cancelled)
                .await
                .map_err(|_| "Download CUDA dibatalkan.".to_string())?;
        }
    }

    Err(format!(
        "Download CUDA gagal setelah {CUDA_DOWNLOAD_ATTEMPTS} percobaan. {}",
        last_error.unwrap_or_else(|| "Tidak ada detail tambahan dari server.".into())
    ))
}

fn finalize_cuda_engine_blocking(
    app: &AppHandle,
    operation_id: Option<&str>,
    cancelled: &AtomicBool,
    zip_path: &Path,
    extract_path: &Path,
    staging_path: &Path,
    destination: &Path,
) -> Result<(), String> {
    verify_sha256(zip_path, CUDA_ENGINE_SHA256, cancelled)?;
    if cancelled.load(Ordering::SeqCst) {
        return Err("Download CUDA dibatalkan.".into());
    }
    emit_cuda_progress(app, operation_id, 88.0, 0, 0, None);
    crate::archive::extract_zip_safely(zip_path, extract_path, "CUDA", cancelled)?;
    let cli = crate::archive::find_file(extract_path, "whisper-cli.exe", "CUDA", cancelled)?
        .ok_or_else(|| "whisper-cli.exe tidak ditemukan dalam CUDA package.".to_string())?;
    let release_dir = cli
        .parent()
        .ok_or_else(|| "Folder CUDA tidak valid.".to_string())?;
    crate::archive::copy_tree(release_dir, staging_path, "CUDA", cancelled)?;
    let staging_cli = staging_path.join("whisper-cli.exe");
    if !crate::paths::is_regular_file(&staging_cli) {
        return Err("CUDA engine gagal dipasang ke staging.".into());
    }
    emit_cuda_progress(app, operation_id, 94.0, 0, 0, None);
    let mut command = crate::paths::whisper_cli_command(&staging_cli);
    command.arg("--version");
    let (status, stderr) = crate::process::run_with_timeout_captured_cancelable(
        &mut command,
        Duration::from_secs(10),
        64 * 1024,
        cancelled,
    )
    .map_err(|e| format!("CUDA engine gagal melakukan self-check: {e}"))?;
    if !status.success() {
        let detail = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(" Detail: {}", stderr.trim())
        };
        return Err(format!("CUDA engine gagal melakukan self-check.{detail}"));
    }
    if cancelled.load(Ordering::SeqCst) {
        return Err("Download CUDA dibatalkan.".into());
    }
    crate::paths::write_runtime_manifest(
        staging_path,
        "whisper-cli.exe",
        crate::paths::core_runtime_manifest_version(),
        cancelled,
    )?;
    crate::paths::clear_invalid_runtime_destination(
        destination,
        "whisper-cli.exe",
        crate::paths::core_runtime_manifest_version(),
        cancelled,
    )?;
    crate::paths::activate_runtime(staging_path, destination, cancelled)?;
    emit_cuda_progress(app, operation_id, 100.0, 0, 0, None);
    Ok(())
}

pub async fn install_cuda_engine(
    app: AppHandle,
    cancelled: Arc<AtomicBool>,
    operation_id: Option<String>,
) -> Result<(), String> {
    if !cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        return Err("Download CUDA otomatis saat ini hanya didukung di Windows.".into());
    }
    let runtime_root = user_runtime_dir(&app)?;
    let destination = runtime_root.join("cuda");
    if engine_path(&app, "cuda")? == destination.join("whisper-cli.exe") {
        return Ok(());
    }

    let temp_root = std::env::temp_dir().join(format!("whispertube-cuda-{}", Uuid::new_v4()));
    let zip_path = temp_root.join("whisper-cuda.zip");
    let extract_path = temp_root.join("extract");
    let staging_path = runtime_root.join(format!(".cuda-staging-{}", Uuid::new_v4()));
    fs::create_dir_all(&temp_root)
        .map_err(|e| format!("Gagal membuat temporary CUDA folder: {e}"))?;

    let result = async {
        download_cuda_package(
            &app,
            operation_id.as_deref(),
            &zip_path,
            &staging_path,
            &cancelled,
        )
        .await?;
        let app_for_finalize = app.clone();
        let cancelled_for_finalize = cancelled.clone();
        let zip_for_finalize = zip_path.clone();
        let extract_for_finalize = extract_path.clone();
        let staging_for_finalize = staging_path.clone();
        let destination_for_finalize = destination.clone();
        tokio::task::spawn_blocking(move || {
            finalize_cuda_engine_blocking(
                &app_for_finalize,
                operation_id.as_deref(),
                &cancelled_for_finalize,
                &zip_for_finalize,
                &extract_for_finalize,
                &staging_for_finalize,
                &destination_for_finalize,
            )
        })
        .await
        .map_err(|e| format!("CUDA finalize task gagal: {e}"))?
    }
    .await;

    let cleanup_temp_root = temp_root.clone();
    let cleanup_staging_path = staging_path.clone();
    let cleanup_staging = result.is_err();
    match tokio::task::spawn_blocking(move || {
        cleanup_cuda_installation(
            &cleanup_temp_root,
            cleanup_staging.then_some(cleanup_staging_path.as_path()),
        )
    })
    .await
    {
        Ok(warnings) => {
            for warning in warnings {
                eprintln!("WhisperTube CUDA cleanup warning: {warning}");
            }
        }
        Err(error) => eprintln!("WhisperTube CUDA cleanup task failed: {error}"),
    }
    result
}

fn cleanup_cuda_installation(temporary: &Path, staging: Option<&Path>) -> Vec<String> {
    let mut warnings = Vec::new();
    for directory in std::iter::once(temporary).chain(staging) {
        if let Err(error) = fs::remove_dir_all(directory) {
            if error.kind() != std::io::ErrorKind::NotFound {
                warnings.push(format!("{}: {error}", directory.display()));
            }
        }
    }
    warnings
}

pub fn delete_model(app: &AppHandle, model_id: &str) -> Result<(), String> {
    let path = model_path(app, model_id)?;
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Gagal menghapus model: {error}")),
    }
    if let Ok(mut cache) = verified_models().lock() {
        cache.remove(&path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn restored_size_and_mtime_do_not_preserve_model_verification() {
        let path = std::env::temp_dir().join(format!("model-identity-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"old model").unwrap();
        let before = super::model_fingerprint(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(&path, b"new model").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(before.modified))
            .unwrap();
        let after = super::model_fingerprint(&path).unwrap();
        assert_eq!(before.size, after.size);
        assert_eq!(before.modified, after.modified);
        #[cfg(windows)]
        assert!(before != after || after.identity.is_none());
        #[cfg(unix)]
        {
            let spec = super::model_spec("base").unwrap();
            super::verified_models().lock().unwrap().insert(
                path.clone(),
                super::ModelVerification {
                    fingerprint: after,
                    expected_sha256: spec.sha256,
                    valid: true,
                },
            );
            assert!(
                super::verify_model_file(&path, spec.id, &super::AtomicBool::new(false))
                    .unwrap_err()
                    .starts_with(super::MODEL_INVALID)
            );
            super::verified_models().lock().unwrap().remove(&path);
        }
        std::fs::remove_file(path).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn cuda_cleanup_reports_locked_files_and_can_be_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("cuda-cleanup-{}", uuid::Uuid::new_v4()));
        let temporary = root.join("temporary");
        let staging = root.join("staging");
        std::fs::create_dir_all(&temporary).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        let path = temporary.join("archive.zip");
        std::fs::write(&path, b"fixture").unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let warnings = super::cleanup_cuda_installation(&temporary, Some(&staging));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("temporary"));
        assert!(path.exists());
        assert!(!staging.exists());
        drop(lock);
        assert!(super::cleanup_cuda_installation(&temporary, Some(&staging)).is_empty());
        assert!(!temporary.exists());
        std::fs::remove_dir(root).unwrap();
    }
    use super::{
        clear_invalid_model_destination, ensure_vram_available, recommended_model_id,
        recommended_model_id_for_system, verify_model_file, TemporaryFileGuard,
    };
    use std::{fs, path::PathBuf};
    use uuid::Uuid;

    #[test]
    fn recommends_model_from_available_vram() {
        assert_eq!(recommended_model_id(None), "base");
        assert_eq!(recommended_model_id(Some(4096)), "large-v3-turbo-q5_0");
        assert_eq!(recommended_model_id(Some(7168)), "large-v3-q5_0");
    }

    #[test]
    fn does_not_recommend_nvidia_vram_heavy_model_without_cuda() {
        assert_eq!(
            recommended_model_id_for_system(Some(16 * 1024), false, false, false, 8),
            "base"
        );
        assert_eq!(
            recommended_model_id_for_system(None, false, true, false, 8),
            "large-v3-turbo-q5_0"
        );
        assert_eq!(
            recommended_model_id_for_system(Some(4096), true, false, false, 8),
            "large-v3-turbo-q5_0"
        );
    }

    #[test]
    fn rejects_model_when_free_vram_is_below_guardrail() {
        let error = ensure_vram_available("large-v3-q5_0", Some(6144)).unwrap_err();
        assert!(error.contains("Accurate"));
        assert!(ensure_vram_available("large-v3-q5_0", Some(7168)).is_ok());
    }

    #[test]
    fn temporary_model_file_is_removed_when_not_committed() {
        let path =
            std::env::temp_dir().join(format!("whispertube-model-test-{}.bin", Uuid::new_v4()));
        fs::write(&path, b"partial").unwrap();
        {
            let _guard = TemporaryFileGuard::new(PathBuf::from(&path));
        }
        assert!(!path.exists());
    }

    #[test]
    fn model_list_exposes_invalid_weights_for_deletion_and_recognizes_replacement() {
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("ggml-base.bin");
        let base = || {
            super::list_models_in(storage.path(), || false)
                .into_iter()
                .find(|model| model.id == "base")
                .unwrap()
        };
        let missing = base();
        assert!(!missing.weights_present && !missing.installed);
        fs::write(&path, []).unwrap();
        let empty = base();
        assert!(empty.weights_present && !empty.installed);

        fs::write(&path, b"nonempty corrupt model").unwrap();
        assert!(base().installed);
        let error = verify_model_file(&path, "base", &std::sync::atomic::AtomicBool::new(false))
            .unwrap_err();
        assert!(error.starts_with(super::MODEL_INVALID));
        let corrupt = base();
        assert!(corrupt.weights_present && !corrupt.installed);

        // A replacement gets a fresh verification attempt.
        let replacement = storage.path().join("replacement.bin");
        fs::write(&replacement, b"different weights").unwrap();
        crate::durable::publish(&replacement, &path).unwrap();
        assert!(base().installed);
        super::verified_models().lock().unwrap().remove(&path);
    }

    #[test]
    fn rejects_empty_existing_model_file() {
        let path =
            std::env::temp_dir().join(format!("whispertube-empty-model-{}.bin", Uuid::new_v4()));
        fs::write(&path, []).unwrap();
        let error = verify_model_file(&path, "base", &std::sync::atomic::AtomicBool::new(false))
            .unwrap_err();
        assert!(error.contains("kosong"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn removes_empty_file_or_directory_before_redownloading_model() {
        for invalid_kind in ["empty", "directory"] {
            let path = std::env::temp_dir().join(format!(
                "whispertube-invalid-model-{invalid_kind}-{}.bin",
                Uuid::new_v4()
            ));
            if invalid_kind == "empty" {
                fs::write(&path, []).unwrap();
            } else {
                fs::create_dir_all(&path).unwrap();
            }

            clear_invalid_model_destination(&path).unwrap();
            assert!(!path.exists());
        }
    }
}
