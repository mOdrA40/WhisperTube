use reqwest::Client;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;

use crate::{
    network,
    paths::{engine_for_status, engine_path, is_regular_file, models_dir, user_runtime_dir},
    process,
    types::{AcceleratorDownloadPayload, AcceleratorInfo},
};

const RELEASE_REPOSITORY: &str = "mOdrA40/WhisperTube";
// Include the release tag so an older package cannot satisfy a newer catalog
// even when both packs were built from the same whisper.cpp source tag.
pub(crate) const PACK_GENERATION: &str = "accelerators-v0.1.4/whisper.cpp-v1.9.5";
const MAX_ACCELERATOR_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
// The lightest supported model needs about 2 GiB for shared-memory Vulkan;
// keep an additional 512 MiB headroom for the process and operating system.
pub const MIN_VULKAN_INSTALL_MEMORY_MB: u64 = 2_560;

// These values are filled by scripts/sync-accelerator-hashes.ps1 after the
// matching public GitHub Release has been built and reviewed. Keeping the
// hashes in the application source prevents a release-side change from being
// silently accepted by a shipped build.
#[allow(dead_code)]
const METAL_MACOS_ARM64_SHA256: Option<&str> =
    Some("c8e4461678b7f5a9bfb883db14380da04b7b1a3c52abc84b96ba552b43f3b344");

#[allow(dead_code)]
const METAL_MACOS_X64_SHA256: Option<&str> =
    Some("c34879b84464145b4fc859b4816f8eed60cafe0e46cfc92231dd9544fcc7efa8");

#[allow(dead_code)]
const VULKAN_WINDOWS_X64_SHA256: Option<&str> =
    Some("3b03f7dcfabc9146a916f503f89f1d3ee5329d3c7e8eeadb1ba306148a20e47e");

#[allow(dead_code)]
const VULKAN_LINUX_X64_SHA256: Option<&str> =
    Some("b5b174bf533a592da66729ea320d4e210823dc16acbb1352fc0ed99fff21323b");

struct PackSpec {
    backend: &'static str,
    label: &'static str,
    asset_name: &'static str,
    trusted_sha256: Option<&'static str>,
    description: &'static str,
}

fn pack_specs() -> Vec<PackSpec> {
    #[cfg(target_os = "macos")]
    {
        let asset_name = if cfg!(target_arch = "aarch64") {
            "whispertube-macos-arm64-metal.zip"
        } else if cfg!(target_arch = "x86_64") {
            "whispertube-macos-x64-metal.zip"
        } else {
            return Vec::new();
        };
        return vec![PackSpec {
            backend: "metal",
            label: "Apple Metal",
            asset_name,
            trusted_sha256: if cfg!(target_arch = "aarch64") {
                METAL_MACOS_ARM64_SHA256
            } else {
                METAL_MACOS_X64_SHA256
            },
            description: "Accelerator GPU Apple Metal untuk macOS",
        }];
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    if cfg!(target_arch = "x86_64") {
        let asset_name = if cfg!(target_os = "windows") {
            "whispertube-windows-x64-vulkan.zip"
        } else {
            "whispertube-linux-x64-vulkan.zip"
        };
        return vec![PackSpec {
            backend: "vulkan",
            label: "Vulkan",
            asset_name,
            trusted_sha256: if cfg!(target_os = "windows") {
                VULKAN_WINDOWS_X64_SHA256
            } else {
                VULKAN_LINUX_X64_SHA256
            },
            description: "Accelerator GPU lintas vendor Vulkan",
        }];
    }

    Vec::new()
}

fn executable_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "whisper-cli.exe"
    } else {
        "whisper-cli"
    }
}

pub fn catalog(app: &AppHandle, vulkan_engine: Option<&Path>) -> Vec<AcceleratorInfo> {
    pack_specs()
        .into_iter()
        .map(|spec| {
            let (memory_available_mb, memory_required_mb, memory_sufficient) =
                install_memory_status(spec.backend);
            let is_vulkan = spec.backend == "vulkan";
            AcceleratorInfo {
                id: spec.backend.into(),
                label: spec.label.into(),
                backend: spec.backend.into(),
                supported: true,
                installed: if is_vulkan {
                    vulkan_engine.is_some_and(is_regular_file)
                } else {
                    engine_for_status(app, spec.backend).is_ok_and(|engine| engine.is_some())
                },
                downloadable: spec.trusted_sha256.is_some(),
                memory_available_mb,
                memory_required_mb,
                memory_sufficient,
                // Vulkan's driver/device capability can only be probed after
                // this engine has been downloaded. RAM is the only blocking
                // preflight we can prove before installation.
                preflight_checked: !is_vulkan || !memory_sufficient,
                preflight_compatible: memory_sufficient,
                description: spec.description.into(),
            }
        })
        .collect()
}

fn install_memory_status(backend: &str) -> (Option<u64>, Option<u64>, bool) {
    if backend != "vulkan" {
        return (None, None, true);
    }
    install_memory_status_for(backend, crate::resources::available_memory_mb())
}

fn install_memory_status_for(backend: &str, available_mb: u64) -> (Option<u64>, Option<u64>, bool) {
    if backend != "vulkan" {
        return (None, None, true);
    }
    (
        Some(available_mb),
        Some(MIN_VULKAN_INSTALL_MEMORY_MB),
        available_mb >= MIN_VULKAN_INSTALL_MEMORY_MB,
    )
}

pub fn ensure_install_memory(backend: &str) -> Result<(), String> {
    let (available_mb, required_mb, sufficient) = install_memory_status(backend);
    if backend == "vulkan" && !sufficient {
        return Err(format!(
            "RAM tersedia tidak cukup untuk memasang Vulkan. Diperlukan minimal {} GB RAM tersedia, tetapi hanya {} GB yang tersedia. Tutup aplikasi lain lalu coba lagi.",
            required_mb.unwrap_or(MIN_VULKAN_INSTALL_MEMORY_MB) as f64 / 1024.0,
            available_mb.unwrap_or_default() as f64 / 1024.0,
        ));
    }
    Ok(())
}

struct InstallProgress<'a> {
    app: &'a AppHandle,
    operation_id: Option<&'a str>,
    backend: &'a str,
}

fn emit_progress(
    progress: &InstallProgress<'_>,
    percent: f64,
    downloaded_bytes: u64,
    total_bytes: u64,
    bytes_per_second: Option<u64>,
) {
    let _ = progress.app.emit(
        "accelerator-download",
        AcceleratorDownloadPayload {
            backend: progress.backend.into(),
            operation_id: progress.operation_id.map(str::to_owned),
            downloaded_bytes,
            total_bytes,
            percent: percent.clamp(0.0, 100.0),
            bytes_per_second,
        },
    );
}

fn release_tag() -> &'static str {
    PACK_GENERATION
        .split_once('/')
        .expect("accelerator pack generation contains a release tag and engine version")
        .0
}

async fn release_asset(
    client: &Client,
    asset_name: &str,
    cancelled: &AtomicBool,
) -> Result<(String, String, Option<String>), String> {
    let tag = release_tag();
    let api_url = format!("https://api.github.com/repos/{RELEASE_REPOSITORY}/releases/tags/{tag}");
    let response = network::send_cancelable(
        client.get(api_url),
        cancelled,
        Duration::from_secs(30),
        "manifest accelerator",
    )
    .await?;
    if response.status().as_u16() == 404 {
        return Err("Release accelerator belum tersedia atau repository masih private. Publikasikan release accelerator terlebih dahulu.".into());
    }
    if !response.status().is_success() {
        return Err(format!(
            "GitHub mengembalikan HTTP {} saat membaca accelerator release.",
            response.status()
        ));
    }
    let bytes = read_small_body(response, 1024 * 1024, cancelled, "manifest").await?;
    let manifest: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Manifest accelerator tidak valid: {e}"))?;
    let assets = manifest
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "Manifest accelerator tidak memiliki daftar asset.".to_string())?;
    let checksum_name = format!(
        "{}.sha256",
        asset_name.strip_suffix(".zip").unwrap_or(asset_name)
    );
    let asset = assets
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(asset_name))
        .ok_or_else(|| format!("Asset accelerator {asset_name} belum dipublish."))?;
    let checksum_asset = assets
        .iter()
        .find(|asset| asset.get("name").and_then(Value::as_str) == Some(checksum_name.as_str()))
        .ok_or_else(|| format!("Checksum asset accelerator {checksum_name} belum dipublish."))?;
    let download_url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "URL download accelerator tidak tersedia.".to_string())?
        .to_string();
    let asset_digest = match asset.get("digest").and_then(Value::as_str) {
        Some(digest) => {
            let digest = digest
                .strip_prefix("sha256:")
                .ok_or_else(|| "Digest accelerator tidak berformat SHA-256.".to_string())?
                .to_ascii_lowercase();
            if digest.len() != 64 || !digest.chars().all(|value| value.is_ascii_hexdigit()) {
                return Err("Digest accelerator tidak berformat SHA-256.".into());
            }
            Some(digest)
        }
        None => None,
    };
    let checksum_url = checksum_asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "URL checksum accelerator tidak tersedia.".to_string())?;
    let checksum_response = network::send_cancelable(
        client.get(checksum_url),
        cancelled,
        Duration::from_secs(30),
        "checksum accelerator",
    )
    .await?;
    if !checksum_response.status().is_success() {
        return Err(format!(
            "Checksum accelerator mengembalikan HTTP {}.",
            checksum_response.status()
        ));
    }
    let checksum_bytes = read_small_body(checksum_response, 4096, cancelled, "checksum").await?;
    let checksum = parse_sidecar_checksum(&checksum_bytes)?;
    Ok((download_url, checksum, asset_digest))
}

fn parse_sidecar_checksum(bytes: &[u8]) -> Result<String, String> {
    let checksum = std::str::from_utf8(bytes)
        .map_err(|_| "Checksum accelerator bukan UTF-8 valid.".to_string())?
        .split_whitespace()
        .next()
        .unwrap_or_default();
    if checksum.len() != 64
        || !checksum
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Err("Checksum accelerator tidak berformat SHA-256.".into());
    }
    Ok(checksum.to_ascii_lowercase())
}

async fn read_small_body(
    mut response: reqwest::Response,
    max_bytes: usize,
    cancelled: &AtomicBool,
    label: &str,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|size| size > max_bytes as u64)
    {
        return Err(format!("Ukuran {label} accelerator melewati batas aman."));
    }
    let mut body = Vec::new();
    while let Some(chunk) =
        network::next_chunk_cancelable(&mut response, cancelled, Duration::from_secs(30), label)
            .await?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("Ukuran {label} accelerator melewati batas aman."));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

struct FinalizePaths<'a> {
    archive: &'a Path,
    extract: &'a Path,
    staging: &'a Path,
    destination: &'a Path,
    trusted_sha256: &'a str,
    sidecar_sha256: &'a str,
    asset_digest: Option<&'a str>,
}

async fn download_archive(
    progress: &InstallProgress<'_>,
    client: &Client,
    url: &str,
    destination: &Path,
    staging: &Path,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let mut response = network::send_cancelable(
        client.get(url),
        cancelled,
        Duration::from_secs(30),
        "accelerator",
    )
    .await?;
    if !response.status().is_success() {
        return Err(format!(
            "Server accelerator mengembalikan HTTP {}",
            response.status()
        ));
    }
    let total = response.content_length().unwrap_or(0);
    if total > MAX_ACCELERATOR_ARCHIVE_BYTES {
        return Err("Ukuran accelerator dari server melebihi batas aman.".into());
    }
    let archive_bytes = if total == 0 {
        MAX_ACCELERATOR_ARCHIVE_BYTES
    } else {
        total
    };
    crate::resources::require_disk_allocations(
        &[
            (
                destination,
                archive_bytes.saturating_add(crate::archive::MAX_EXTRACTED_BYTES),
            ),
            (staging, crate::archive::MAX_EXTRACTED_BYTES),
        ],
        "download dan ekstraksi accelerator",
    )?;
    let mut file = tokio::fs::File::create(destination)
        .await
        .map_err(|e| format!("Gagal membuat file accelerator: {e}"))?;
    let mut downloaded = 0u64;
    let download_started_at = Instant::now();
    let mut last_progress = Duration::ZERO;
    emit_progress(progress, 0.0, 0, total, None);
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Download accelerator dibatalkan.".into());
        }
        let chunk = network::next_chunk_cancelable(
            &mut response,
            cancelled,
            Duration::from_secs(30),
            "accelerator",
        )
        .await?;
        let Some(chunk) = chunk else {
            break;
        };
        if downloaded.saturating_add(chunk.len() as u64) > MAX_ACCELERATOR_ARCHIVE_BYTES {
            return Err("Download accelerator melebihi batas ukuran aman.".into());
        }
        if cancelled.load(Ordering::SeqCst) {
            return Err("Download accelerator dibatalkan.".into());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Gagal menyimpan accelerator: {e}"))?;
        downloaded += chunk.len() as u64;
        let elapsed = download_started_at.elapsed().as_secs_f64();
        let bytes_per_second = (elapsed > 0.0).then(|| (downloaded as f64 / elapsed) as u64);
        let percent = if total > 0 {
            downloaded as f64 / total as f64 * 85.0
        } else {
            0.0
        };
        if network::download_progress_due(download_started_at.elapsed(), &mut last_progress) {
            emit_progress(progress, percent, downloaded, total, bytes_per_second);
        }
    }
    emit_progress(
        progress,
        if total > 0 {
            downloaded as f64 / total as f64 * 85.0
        } else {
            0.0
        },
        downloaded,
        total,
        None,
    );
    file.flush()
        .await
        .map_err(|e| format!("Gagal menyelesaikan file accelerator: {e}"))?;
    Ok(())
}

fn verify_sha256(path: &Path, expected: &str, cancelled: &AtomicBool) -> Result<String, String> {
    let actual = crate::io_cancel::file_sha256(path, cancelled)?;
    if actual != expected {
        return Err(format!(
            "Checksum accelerator tidak cocok. Expected {expected}, actual {actual}."
        ));
    }
    Ok(actual)
}

fn write_capability_probe_wav(path: &Path) -> Result<(), String> {
    const SAMPLE_RATE: u32 = 16_000;
    const CHANNELS: u16 = 1;
    const BITS_PER_SAMPLE: u16 = 16;
    const SAMPLE_COUNT: u32 = SAMPLE_RATE;
    let data_bytes = SAMPLE_COUNT * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8);
    let mut wav = Vec::with_capacity((44 + data_bytes) as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(
        &(SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8)).to_le_bytes(),
    );
    wav.extend_from_slice(&(CHANNELS * (BITS_PER_SAMPLE / 8)).to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    wav.resize((44 + data_bytes) as usize, 0);
    fs::write(path, wav).map_err(|e| format!("Gagal membuat audio capability probe: {e}"))
}

fn select_probe_model(
    directory: &Path,
    cancelled: &AtomicBool,
    mut verify: impl FnMut(&Path, &str) -> Result<(), String>,
) -> Result<Option<PathBuf>, String> {
    let mut failures = Vec::new();
    for model_id in ["base", "large-v3-turbo-q5_0", "large-v3-q5_0"] {
        crate::io_cancel::check(cancelled)?;
        let path = directory.join(format!("ggml-{model_id}.bin"));
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(format!(
                    "Model probe {model_id} tidak dapat diperiksa: {error}"
                ))
            }
        };
        let result = if metadata.is_file() && !crate::durable::is_link(&metadata) {
            verify(&path, model_id)
        } else {
            Err("Path model bukan file biasa.".into())
        };
        crate::io_cancel::check(cancelled)?;
        match result {
            Ok(()) => {
                for failure in failures {
                    eprintln!("WhisperTube skipped invalid probe model: {failure}");
                }
                return Ok(Some(path));
            }
            Err(error) => failures.push(format!("{model_id}: {error}")),
        }
    }
    if failures.is_empty() {
        Ok(None)
    } else {
        Err(format!(
            "Model untuk capability probe tidak valid. Hapus/unduh ulang model dari Settings. {}",
            failures.join("; ")
        ))
    }
}

fn validate_staged_capability(
    app: &AppHandle,
    backend: &str,
    engine: &Path,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let device_indices = if backend == "vulkan" {
        let devices = crate::system::detect_vulkan_devices_from_engine(engine, Some(cancelled))?;
        let indices = devices
            .into_iter()
            .filter_map(|device| device.device_index)
            .collect::<Vec<_>>();
        if indices.is_empty() {
            return Err("Accelerator Vulkan tidak menemukan device yang dapat diuji.".into());
        }
        indices.into_iter().map(Some).collect::<Vec<_>>()
    } else {
        vec![None]
    };
    let Some(model) = select_probe_model(&models_dir(app)?, cancelled, |path, id| {
        crate::models::verify_model_file(path, id, cancelled)
    })?
    else {
        // A real inference probe cannot run before the user has downloaded a model.
        return Ok(());
    };
    let probe_dir = std::env::temp_dir().join(format!(
        "whispertube-{backend}-probe-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&probe_dir)
        .map_err(|e| format!("Gagal membuat folder capability probe: {e}"))?;
    let wav = probe_dir.join("silence.wav");
    let result = (|| -> Result<(), String> {
        write_capability_probe_wav(&wav)?;
        let mut failures = Vec::new();
        for device_index in device_indices {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Download accelerator dibatalkan.".into());
            }
            let candidate = device_index
                .map(|index| format!("device {index}"))
                .unwrap_or_else(|| "default device".into());
            let output = probe_dir.join(format!("probe-{}", device_index.unwrap_or(0)));
            let mut command = crate::paths::whisper_cli_command(engine);
            if backend == "vulkan" {
                command.env("GGML_VK_DISABLE_COOPMAT", "1");
                command.arg("-nfa");
                if let Some(index) = device_index {
                    command.arg("-dev").arg(index.to_string());
                }
            }
            command
                .args(["-m"])
                .arg(&model)
                .args(["-f"])
                .arg(&wav)
                // -np disables the pinned CLI's GPU attestation callback.
                .args(["-l", "auto", "-t", "1", "-nt", "-of"])
                .arg(&output)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .stdin(std::process::Stdio::null());
            match process::run_with_timeout_captured_cancelable(
                &mut command,
                Duration::from_secs(30),
                64 * 1024,
                cancelled,
            ) {
                Ok((status, stderr)) if status.success() => {
                    match crate::transcription::require_gpu_backend_attestation(
                        &stderr,
                        backend,
                        device_index,
                    ) {
                        Ok(()) => return Ok(()),
                        Err(error) => failures.push(format!("{candidate}: {error}")),
                    }
                }
                Ok((_, stderr)) => {
                    let detail = if stderr.trim().is_empty() {
                        "tanpa detail".into()
                    } else {
                        stderr.trim().to_string()
                    };
                    failures.push(format!("{candidate}: {detail}"));
                }
                Err(_error) if cancelled.load(Ordering::SeqCst) => {
                    return Err("Download accelerator dibatalkan.".into());
                }
                Err(error) => failures.push(format!("{candidate}: {error}")),
            }
        }
        Err(format!(
            "Accelerator tidak lolos capability probe pada semua kandidat. {}",
            failures.join(" | ")
        ))
    })();
    if let Err(error) = fs::remove_dir_all(&probe_dir) {
        eprintln!("WhisperTube accelerator probe cleanup warning: {error}");
    }
    result
}

#[cfg(unix)]
fn mark_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("Gagal mengatur permission accelerator: {e}"))?;
    Ok(())
}

fn finalize_blocking(
    progress: &InstallProgress<'_>,
    spec: &PackSpec,
    cancelled: &AtomicBool,
    paths: FinalizePaths<'_>,
) -> Result<(), String> {
    let actual_sha256 = verify_sha256(paths.archive, paths.trusted_sha256, cancelled)?;
    if actual_sha256 != paths.sidecar_sha256 {
        return Err(format!(
            "Checksum sidecar accelerator tidak cocok dengan hash tepercaya. Expected {}, actual {}.",
            paths.trusted_sha256, paths.sidecar_sha256
        ));
    }
    if let Some(asset_digest) = paths.asset_digest {
        if actual_sha256 != asset_digest {
            return Err(format!(
                "Digest GitHub accelerator tidak cocok. Expected {asset_digest}, actual {actual_sha256}."
            ));
        }
    }
    if cancelled.load(Ordering::SeqCst) {
        return Err("Download accelerator dibatalkan.".into());
    }
    emit_progress(progress, 88.0, 0, 0, None);
    crate::archive::extract_zip_safely(paths.archive, paths.extract, "accelerator", cancelled)?;
    let cli =
        crate::archive::find_file(paths.extract, executable_name(), "accelerator", cancelled)?
            .ok_or_else(|| {
                format!(
                    "{} tidak ditemukan dalam accelerator package.",
                    executable_name()
                )
            })?;
    let release_dir = cli
        .parent()
        .ok_or_else(|| "Folder accelerator tidak valid.".to_string())?;
    crate::archive::copy_tree(release_dir, paths.staging, "accelerator", cancelled)?;
    let staging_cli = paths.staging.join(executable_name());
    #[cfg(unix)]
    mark_executable(&staging_cli)?;
    if !crate::paths::is_regular_file(&staging_cli) {
        return Err("Accelerator gagal dipasang ke staging.".into());
    }
    emit_progress(progress, 94.0, 0, 0, None);
    let mut command = crate::paths::whisper_cli_command(&staging_cli);
    command.arg("--version");
    let (status, stderr) = crate::process::run_with_timeout_captured_cancelable(
        &mut command,
        Duration::from_secs(10),
        64 * 1024,
        cancelled,
    )
    .map_err(|e| format!("Accelerator gagal melakukan self-check: {e}"))?;
    if !status.success() {
        let detail = if stderr.trim().is_empty() {
            String::new()
        } else {
            format!(" Detail: {}", stderr.trim())
        };
        return Err(format!("Accelerator gagal melakukan self-check.{detail}"));
    }
    validate_staged_capability(progress.app, spec.backend, &staging_cli, cancelled)?;
    if cancelled.load(Ordering::SeqCst) {
        return Err("Download accelerator dibatalkan.".into());
    }
    crate::paths::write_runtime_manifest(
        paths.staging,
        executable_name(),
        crate::paths::accelerator_runtime_manifest_version(),
        cancelled,
    )?;
    crate::paths::clear_invalid_runtime_destination(
        paths.destination,
        executable_name(),
        crate::paths::accelerator_runtime_manifest_version(),
        cancelled,
    )?;
    crate::paths::activate_runtime(paths.staging, paths.destination, cancelled)?;
    emit_progress(progress, 100.0, 0, 0, None);
    Ok(())
}

pub async fn install(
    app: AppHandle,
    backend: String,
    cancelled: Arc<AtomicBool>,
    operation_id: Option<String>,
) -> Result<(), String> {
    ensure_install_memory(&backend)?;
    let spec = pack_specs()
        .into_iter()
        .find(|spec| spec.backend == backend)
        .ok_or_else(|| format!("Accelerator {backend} tidak didukung pada platform ini."))?;
    let trusted_sha256 = spec.trusted_sha256.ok_or_else(|| {
        format!(
            "Accelerator {} belum memiliki checksum tepercaya dalam build aplikasi ini.",
            spec.label
        )
    })?;
    let runtime_root = user_runtime_dir(&app)?;
    let destination = runtime_root.join(spec.backend);
    if engine_path(&app, spec.backend)? == destination.join(executable_name()) {
        return Ok(());
    }
    let temp_root =
        std::env::temp_dir().join(format!("whispertube-accelerator-{}", uuid::Uuid::new_v4()));
    let archive_path = temp_root.join(spec.asset_name);
    let extract_path = temp_root.join("extract");
    let staging_path = runtime_root.join(format!(
        ".{}-staging-{}",
        spec.backend,
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&temp_root)
        .map_err(|e| format!("Gagal membuat temporary accelerator folder: {e}"))?;
    let result = async {
        let client = Client::builder()
            .https_only(true)
            .user_agent(concat!("WhisperTube/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("Gagal membuat HTTP client accelerator: {e}"))?;
        let (url, expected_sha256, asset_digest) =
            release_asset(&client, spec.asset_name, &cancelled).await?;
        download_archive(
            &InstallProgress {
                app: &app,
                operation_id: operation_id.as_deref(),
                backend: spec.backend,
            },
            &client,
            &url,
            &archive_path,
            &staging_path,
            &cancelled,
        )
        .await?;
        let app_for_finalize = app.clone();
        let cancelled_for_finalize = cancelled.clone();
        let archive_for_finalize = archive_path.clone();
        let extract_for_finalize = extract_path.clone();
        let staging_for_finalize = staging_path.clone();
        let destination_for_finalize = destination.clone();
        tokio::task::spawn_blocking(move || {
            finalize_blocking(
                &InstallProgress {
                    app: &app_for_finalize,
                    operation_id: operation_id.as_deref(),
                    backend: spec.backend,
                },
                &spec,
                &cancelled_for_finalize,
                FinalizePaths {
                    archive: &archive_for_finalize,
                    extract: &extract_for_finalize,
                    staging: &staging_for_finalize,
                    destination: &destination_for_finalize,
                    trusted_sha256,
                    sidecar_sha256: &expected_sha256,
                    asset_digest: asset_digest.as_deref(),
                },
            )
        })
        .await
        .map_err(|e| format!("Accelerator finalize task gagal: {e}"))?
    }
    .await;
    let cleanup_temp_root = temp_root.clone();
    let cleanup_staging_path = staging_path.clone();
    let cleanup_staging = result.is_err();
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(error) = fs::remove_dir_all(&cleanup_temp_root) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "WhisperTube accelerator temporary cleanup warning ({}): {error}",
                    cleanup_temp_root.display()
                );
            }
        }
        if cleanup_staging {
            if let Err(error) = fs::remove_dir_all(&cleanup_staging_path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "WhisperTube accelerator staging cleanup warning ({}): {error}",
                        cleanup_staging_path.display()
                    );
                }
            }
        }
    })
    .await;
    result
}

#[cfg(test)]
mod tests {
    use super::{
        install_memory_status_for, pack_specs, select_probe_model, MIN_VULKAN_INSTALL_MEMORY_MB,
    };
    use std::{
        fs,
        sync::atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn sidecar_accepts_case_variants_and_rejects_invalid_digests() {
        let expected = "abcd".repeat(16);
        for input in [
            expected.clone(),
            expected.to_ascii_uppercase(),
            "AbCd".repeat(16),
        ] {
            let body = format!("{input}  pack.zip\n");
            assert_eq!(
                super::parse_sidecar_checksum(body.as_bytes()).unwrap(),
                expected
            );
        }
        assert!(super::parse_sidecar_checksum(b"abc pack.zip").is_err());
        assert!(super::parse_sidecar_checksum("z".repeat(64).as_bytes()).is_err());
    }

    struct ProbeModels(std::path::PathBuf);
    impl ProbeModels {
        fn new() -> Self {
            let directory =
                std::env::temp_dir().join(format!("probe-models-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }
    }
    impl Drop for ProbeModels {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn probe_skips_corrupt_model_and_uses_next_verified_candidate() {
        use sha2::{Digest, Sha256};
        let fixture = ProbeModels::new();
        fs::write(fixture.0.join("ggml-base.bin"), b"corrupt").unwrap();
        let valid = fixture.0.join("ggml-large-v3-turbo-q5_0.bin");
        fs::write(&valid, b"trusted fixture").unwrap();
        let cancelled = AtomicBool::new(false);
        let expected = format!("{:x}", Sha256::digest(b"trusted fixture"));
        let mut checked = Vec::new();
        let selected = select_probe_model(&fixture.0, &cancelled, |path, id| {
            checked.push(id.to_string());
            if crate::io_cancel::file_sha256(path, &cancelled)? == expected {
                Ok(())
            } else {
                Err("checksum mismatch".into())
            }
        })
        .unwrap();
        assert_eq!(selected, Some(valid));
        assert_eq!(checked, ["base", "large-v3-turbo-q5_0"]);
    }

    #[test]
    fn absent_models_skip_inference_but_invalid_models_report_model_error() {
        let fixture = ProbeModels::new();
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            select_probe_model(&fixture.0, &cancelled, |_, _| panic!("no file to verify")).unwrap(),
            None
        );
        fs::create_dir(fixture.0.join("ggml-base.bin")).unwrap();
        fs::write(fixture.0.join("ggml-large-v3-q5_0.bin"), b"corrupt").unwrap();
        let error = select_probe_model(&fixture.0, &cancelled, |_, _| {
            Err("checksum mismatch".into())
        })
        .unwrap_err();
        assert!(error.contains("Model untuk capability probe tidak valid"));
        assert!(error.contains("base: Path model bukan file biasa"));
        assert!(error.contains("large-v3-q5_0: checksum mismatch"));
    }

    #[test]
    fn probe_model_cancellation_is_not_reclassified_as_invalid_model() {
        let fixture = ProbeModels::new();
        fs::write(fixture.0.join("ggml-base.bin"), b"candidate").unwrap();
        let cancelled = AtomicBool::new(false);
        let error = select_probe_model(&fixture.0, &cancelled, |_, _| {
            cancelled.store(true, Ordering::SeqCst);
            Err("verification interrupted".into())
        })
        .unwrap_err();
        assert!(error.contains("dibatalkan"));
        assert!(!error.contains("tidak valid"));
        assert!(
            select_probe_model(&fixture.0, &cancelled, |_, _| panic!("already cancelled")).is_err()
        );
    }

    #[test]
    fn pack_asset_matches_target_platform() {
        let (tag, version) = crate::paths::accelerator_runtime_manifest_version()
            .split_once("/whisper.cpp-v")
            .unwrap();
        assert_eq!(tag, super::release_tag());
        assert!(semver::Version::parse(tag.strip_prefix("accelerators-v").unwrap()).is_ok());
        assert!(semver::Version::parse(version).is_ok());
        let specs = pack_specs();
        if cfg!(target_os = "windows") && cfg!(target_arch = "x86_64") {
            assert_eq!(specs[0].asset_name, "whispertube-windows-x64-vulkan.zip");
        } else if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
            assert_eq!(specs[0].asset_name, "whispertube-linux-x64-vulkan.zip");
        } else if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
            assert_eq!(specs[0].asset_name, "whispertube-macos-arm64-metal.zip");
        } else if cfg!(target_os = "macos") && cfg!(target_arch = "x86_64") {
            assert_eq!(specs[0].asset_name, "whispertube-macos-x64-metal.zip");
        } else {
            assert!(specs.is_empty());
        }
    }

    #[test]
    fn checksum_asset_drops_zip_suffix() {
        let asset_name = "whispertube-windows-x64-vulkan.zip";
        let checksum_name = format!(
            "{}.sha256",
            asset_name.strip_suffix(".zip").unwrap_or(asset_name)
        );
        assert_eq!(checksum_name, "whispertube-windows-x64-vulkan.sha256");
    }

    #[test]
    fn vulkan_install_is_blocked_below_memory_floor() {
        let below =
            install_memory_status_for("vulkan", MIN_VULKAN_INSTALL_MEMORY_MB.saturating_sub(1));
        assert!(!below.2);
        assert_eq!(below.1, Some(MIN_VULKAN_INSTALL_MEMORY_MB));

        let at_floor = install_memory_status_for("vulkan", MIN_VULKAN_INSTALL_MEMORY_MB);
        assert!(at_floor.2);
    }

    #[test]
    fn non_vulkan_install_has_no_host_memory_gate() {
        assert_eq!(install_memory_status_for("metal", 0), (None, None, true));
    }
}
