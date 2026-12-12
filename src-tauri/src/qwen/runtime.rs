use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;

const VERSION: &str = "qwen-transcribe-0.4.1";
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;
const MAX_UNPACKED: u64 = 1024 * 1024 * 1024;

fn artifact() -> Result<(&'static str, &'static str), String> {
    artifact_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn artifact_for(os: &str, arch: &str) -> Result<(&'static str, &'static str), String> {
    match (os, arch) {
        ("windows", "x86_64") => Ok((
            "windows-x86_64-cuda",
            "ba43fb21a3fe0ab2630e0614fbd742e039c389c68ad10fe23aca903f986adc5b",
        )),
        ("linux", "x86_64") => Ok((
            "linux-x86_64-cuda",
            "c4bdf9c4798bac1868ecdcaa04f27eb7712fb43125268313ce14d508c70d247d",
        )),
        ("linux", "aarch64") => Ok((
            "linux-aarch64-cpu-vulkan",
            "3671d8a07e256642d6bb38cc05ad8bbe88c76f814aeb704d1f8b57c61010db02",
        )),
        ("macos", "aarch64") => Ok((
            "macos-arm64-metal",
            "7369e36dc2a5fc5d52eee5766fa03ad22d3f533c8688bf1deccf3ffdc202ea24",
        )),
        ("macos", "x86_64") => Ok((
            "macos-x86_64-cpu",
            "513a3976a2f0ebc0666c9670551e96c226e39ed14090a51f2efa0874f41258d8",
        )),
        _ => Err("Runtime Qwen belum tersedia untuk platform ini.".into()),
    }
}

fn backends_for(os: &str, arch: &str) -> Vec<&'static str> {
    let Ok((name, _)) = artifact_for(os, arch) else {
        return Vec::new();
    };
    let mut backends = vec!["auto", "cpu"];
    if name.ends_with("-cuda") {
        backends.push("cuda");
    }
    if name.ends_with("-metal") {
        backends.push("metal");
    }
    // Vulkan is intentionally unavailable through the Qwen worker integration.
    backends
}

pub fn supported_backends() -> Vec<&'static str> {
    backends_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn advertised_backends_for(os: &str, arch: &str) -> Vec<&'static str> {
    let mut backends = backends_for(os, arch);
    // CUDA builds in the upstream archive do not imply that WhisperTube ships
    // the verified CUDA loader dependencies for this platform.
    if (os, arch) != ("windows", "x86_64") {
        backends.retain(|backend| *backend != "cuda");
    }
    backends
}

pub fn advertised_backends() -> Vec<&'static str> {
    advertised_backends_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn library_name() -> &'static str {
    if cfg!(windows) {
        "transcribe.dll"
    } else if cfg!(target_os = "macos") {
        "libtranscribe.dylib"
    } else {
        "libtranscribe.so"
    }
}

pub fn library_path(app: &AppHandle) -> Result<PathBuf, String> {
    artifact()?;
    Ok(crate::paths::user_runtime_dir(app)?
        .join(VERSION)
        .join(library_name()))
}

pub fn installed(app: &AppHandle) -> bool {
    library_path(app).is_ok_and(|path| {
        crate::runtime_snapshot::RuntimeSnapshot::capture_for_status(&path, Some(VERSION)).is_ok()
    })
}

pub fn snapshot(
    app: &AppHandle,
    cancelled: &AtomicBool,
) -> Result<crate::runtime_snapshot::RuntimeSnapshot, String> {
    crate::runtime_snapshot::RuntimeSnapshot::capture(&library_path(app)?, Some(VERSION), cancelled)
}

fn extract(
    archive: &Path,
    staging: &Path,
    tuple: &str,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let file = fs::File::open(archive).map_err(|e| format!("Gagal membuka runtime Qwen: {e}"))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut total = 0u64;
    let mut count = 0;
    for item in archive
        .entries()
        .map_err(|e| format!("Arsip Qwen invalid: {e}"))?
    {
        crate::io_cancel::check(cancelled)?;
        let mut item = item.map_err(|e| format!("Entry Qwen invalid: {e}"))?;
        let path = item
            .path()
            .map_err(|e| format!("Path arsip Qwen invalid: {e}"))?
            .into_owned();
        let relative = archive_relative(&path, tuple)?;
        if item.header().entry_type().is_dir() {
            continue;
        }
        if !item.header().entry_type().is_file() {
            return Err("Arsip Qwen berisi link atau tipe entry yang tidak aman.".into());
        }
        count += 1;
        let size = item.size();
        total = total.saturating_add(size);
        if count > crate::paths::MAX_RUNTIME_FILES || total > MAX_UNPACKED {
            return Err("Arsip Qwen melebihi batas aman.".into());
        }
        let dest = staging.join(relative);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Folder Qwen: {e}"))?;
        }
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|e| format!("File runtime Qwen: {e}"))?;
        let mut buffer = [0; 64 * 1024];
        loop {
            crate::io_cancel::check(cancelled)?;
            let n = item
                .read(&mut buffer)
                .map_err(|e| format!("Ekstraksi Qwen: {e}"))?;
            if n == 0 {
                break;
            }
            std::io::Write::write_all(&mut out, &buffer[..n])
                .map_err(|e| format!("Ekstraksi Qwen: {e}"))?;
        }
        out.sync_all().map_err(|e| format!("Flush Qwen: {e}"))?;
    }
    crate::paths::write_runtime_manifest(staging, library_name(), VERSION, cancelled)
}

fn archive_relative(path: &Path, tuple: &str) -> Result<PathBuf, String> {
    if path
        .components()
        .any(|p| !matches!(p, Component::Normal(_)))
        || path.to_string_lossy().contains(['\\', ':'])
    {
        return Err("Path arsip Qwen tidak aman.".into());
    }
    let root = format!("transcribe-native-{tuple}");
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "Root arsip Qwen tidak cocok.")?;
    if relative.as_os_str().is_empty() {
        return Err("Entry arsip Qwen kosong.".into());
    }
    Ok(relative.to_owned())
}

pub async fn ensure_runtime(
    app: &AppHandle,
    cancelled: Arc<AtomicBool>,
    operation_id: Option<&str>,
) -> Result<(), String> {
    let (tuple, sha) = artifact()?;
    let worker_app = app.clone();
    let token = cancelled.clone();
    let (parent, library, ready) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        crate::io_cancel::check(&token)?;
        let parent = crate::paths::user_runtime_dir(&worker_app)?;
        let library = parent.join(VERSION).join(library_name());
        let mut ready = false;
        if crate::paths::is_regular_file(&library) {
            match crate::runtime_snapshot::RuntimeSnapshot::capture(&library, Some(VERSION), &token)
            {
                Ok(_) => ready = true,
                Err(error) => {
                    crate::io_cancel::check(&token)?;
                    eprintln!("WhisperTube will replace invalid Qwen runtime: {error}");
                }
            }
        }
        Ok((parent, library, ready))
    })
    .await
    .map_err(|e| format!("Verifikasi runtime Qwen: {e}"))??;
    if ready {
        return Ok(());
    }
    let staging = parent.join(format!(".qwen-staging-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir(&staging)
        .await
        .map_err(|e| format!("Folder runtime Qwen: {e}"))?;
    let result = install(app, &staging, &library, tuple, sha, cancelled, operation_id).await;
    if let Err(error) = tokio::fs::remove_dir_all(&staging).await {
        if error.kind() != std::io::ErrorKind::NotFound {
            eprintln!("Qwen staging cleanup: {error}");
        }
    }
    result
}

async fn install(
    app: &AppHandle,
    staging: &Path,
    library: &Path,
    tuple: &str,
    sha: &str,
    cancelled: Arc<AtomicBool>,
    operation_id: Option<&str>,
) -> Result<(), String> {
    let disk_root = staging.to_path_buf();
    tokio::task::spawn_blocking(move || {
        crate::resources::require_disk(&disk_root, MAX_ARCHIVE + MAX_UNPACKED, "runtime Qwen")
    })
    .await
    .map_err(|e| format!("Gagal memeriksa ruang disk Qwen: {e}"))??;
    let archive = staging.join("archive.tar.gz");
    let url=format!("https://github.com/handy-computer/transcribe.cpp/releases/download/v0.4.1/transcribe-native-0.4.1-{tuple}.tar.gz");
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP Qwen: {e}"))?;
    let mut response = crate::network::send_cancelable(
        client.get(url),
        &cancelled,
        Duration::from_secs(120),
        "runtime Qwen",
    )
    .await?;
    if !response.status().is_success() {
        return Err(format!("Runtime Qwen HTTP {}", response.status()));
    }
    if response.content_length().is_some_and(|n| n > MAX_ARCHIVE) {
        return Err("Runtime Qwen terlalu besar.".into());
    }
    let total = response.content_length().unwrap_or(0);
    let mut downloaded = 0u64;
    let mut file = tokio::fs::File::create(&archive)
        .await
        .map_err(|e| format!("Arsip Qwen: {e}"))?;
    crate::models::emit_model_progress(
        app,
        super::MODEL_ID,
        0,
        total,
        None,
        "runtime",
        operation_id,
    );
    let started = Instant::now();
    let mut last_progress = Duration::ZERO;
    while let Some(chunk) = crate::network::next_chunk_cancelable(
        &mut response,
        &cancelled,
        Duration::from_secs(120),
        "runtime Qwen",
    )
    .await?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_ARCHIVE {
            return Err("Runtime Qwen terlalu besar.".into());
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Download Qwen: {e}"))?;
        if crate::network::download_progress_due(started.elapsed(), &mut last_progress) {
            let speed = (started.elapsed().as_secs_f64() > 0.0)
                .then(|| (downloaded as f64 / started.elapsed().as_secs_f64()) as u64);
            crate::models::emit_model_progress(
                app,
                super::MODEL_ID,
                downloaded,
                total,
                speed,
                "runtime",
                operation_id,
            );
        }
    }
    crate::models::emit_model_progress(
        app,
        super::MODEL_ID,
        downloaded,
        downloaded,
        None,
        "runtime",
        operation_id,
    );
    file.flush()
        .await
        .map_err(|e| format!("Flush runtime Qwen: {e}"))?;
    drop(file);
    let archive = archive.to_owned();
    let staging = staging.to_owned();
    let destination = library.parent().ok_or("Folder Qwen invalid.")?.to_owned();
    let tuple = tuple.to_owned();
    let sha = sha.to_owned();
    tokio::task::spawn_blocking(move || {
        if crate::io_cancel::file_sha256(&archive, &cancelled)? != sha {
            return Err("SHA-256 runtime Qwen tidak cocok.".into());
        }
        let unpacked = staging.join("unpacked");
        fs::create_dir(&unpacked).map_err(|e| format!("Folder Qwen: {e}"))?;
        extract(&archive, &unpacked, &tuple, &cancelled)?;
        crate::io_cancel::check(&cancelled)?;
        activate_runtime(&unpacked, &destination, &cancelled)
    })
    .await
    .map_err(|e| format!("Instalasi runtime Qwen: {e}"))?
}

fn activate_runtime(
    staged: &Path,
    destination: &Path,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    crate::paths::clear_invalid_runtime_destination(
        destination,
        library_name(),
        VERSION,
        cancelled,
    )?;
    crate::paths::activate_runtime(staged, destination, cancelled)
}

#[cfg(test)]
mod tests {
    use super::{extract, library_name, AtomicBool, VERSION};
    use std::fs;
    #[test]
    fn activation_replaces_only_invalid_runtime_and_respects_cancel() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("qwen");
        let staged = root.path().join("staged");
        fs::create_dir(&installed).unwrap();
        fs::create_dir(&staged).unwrap();
        fs::write(installed.join(library_name()), b"old corrupt library").unwrap();
        fs::write(staged.join(library_name()), b"verified library").unwrap();
        let cancelled = AtomicBool::new(false);
        crate::paths::write_runtime_manifest(&staged, library_name(), VERSION, &cancelled).unwrap();
        assert!(super::activate_runtime(&staged, &installed, &AtomicBool::new(true)).is_err());
        assert_eq!(
            fs::read(installed.join(library_name())).unwrap(),
            b"old corrupt library"
        );
        super::activate_runtime(&staged, &installed, &cancelled).unwrap();
        assert_eq!(
            fs::read(installed.join(library_name())).unwrap(),
            b"verified library"
        );
        assert!(super::activate_runtime(&staged, &installed, &cancelled).is_err());
        assert!(crate::paths::runtime_manifest_matches_cancelable(
            &installed,
            &installed.join(library_name()),
            VERSION,
            &cancelled,
        )
        .unwrap());
    }

    #[test]
    fn backend_capabilities_match_the_shipping_runtime_architecture() {
        for (os, arch, expected) in [
            ("macos", "x86_64", vec!["auto", "cpu"]),
            ("macos", "aarch64", vec!["auto", "cpu", "metal"]),
            ("windows", "x86_64", vec!["auto", "cpu", "cuda"]),
            ("linux", "x86_64", vec!["auto", "cpu", "cuda"]),
            ("linux", "aarch64", vec!["auto", "cpu"]),
            ("windows", "aarch64", vec![]),
        ] {
            assert_eq!(super::backends_for(os, arch), expected, "{os}/{arch}");
        }
    }

    #[test]
    fn advertised_backends_include_only_shipped_accelerators() {
        assert_eq!(
            super::advertised_backends_for("linux", "x86_64"),
            ["auto", "cpu"]
        );
        assert_eq!(
            super::advertised_backends_for("windows", "x86_64"),
            ["auto", "cpu", "cuda"]
        );
        assert_eq!(
            super::advertised_backends_for("macos", "aarch64"),
            ["auto", "cpu", "metal"]
        );
    }
    #[test]
    fn extraction_creates_a_verifiable_inventory_and_rejects_links() {
        let root = std::env::temp_dir().join(format!("qwen-extract-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        for link in [false, true] {
            let archive_path = root.join(format!("{link}.tar.gz"));
            let gz = flate2::write::GzEncoder::new(
                fs::File::create(&archive_path).unwrap(),
                flate2::Compression::default(),
            );
            let mut builder = tar::Builder::new(gz);
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            if link {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_link_name("outside").unwrap();
                header.set_size(0);
            } else {
                header.set_size(7);
            }
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    format!("transcribe-native-test/{}", library_name()),
                    if link { &b""[..] } else { &b"fixture"[..] },
                )
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
            let staging = root.join(format!("unpacked-{link}"));
            fs::create_dir(&staging).unwrap();
            let cancelled = AtomicBool::new(false);
            let result = extract(&archive_path, &staging, "test", &cancelled);
            if link {
                assert!(result.is_err());
            } else {
                result.unwrap();
                assert!(crate::paths::runtime_manifest_matches_cancelable(
                    &staging,
                    &staging.join(library_name()),
                    VERSION,
                    &cancelled
                )
                .unwrap());
                fs::write(staging.join(library_name()), b"changed").unwrap();
                assert!(!crate::paths::runtime_manifest_matches_cancelable(
                    &staging,
                    &staging.join(library_name()),
                    VERSION,
                    &cancelled
                )
                .unwrap());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_archive_traversal_and_wrong_root() {
        for name in [
            "../evil",
            "/absolute",
            "transcribe-native-test/../evil",
            "transcribe-native-test/C:/evil",
            "other/file",
        ] {
            assert!(
                super::archive_relative(std::path::Path::new(name), "test").is_err(),
                "{name}"
            );
        }
        assert_eq!(
            super::archive_relative(
                std::path::Path::new("transcribe-native-test/licenses/LICENSE"),
                "test"
            )
            .unwrap(),
            std::path::Path::new("licenses/LICENSE")
        );
    }
}
