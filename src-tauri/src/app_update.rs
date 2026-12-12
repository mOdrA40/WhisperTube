use std::{
    fs::File,
    path::Path,
    time::{Duration, Instant},
};

use reqwest_updater::{header, Client, Proxy, Response};
use serde::Serialize;
use tauri::{ipc::Channel, Manager, ResourceId, State, Webview};
use tauri_plugin_updater::Update;
use tokio::io::AsyncWriteExt;

use crate::{
    state::{AppState, OperationGuard},
    types::ErrorPayload,
};

#[cfg(any(target_os = "linux", test))]
mod debian;
#[cfg(target_os = "linux")]
pub use debian::run_privileged_installer;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", test))]
mod macos_architecture;
#[cfg(target_os = "macos")]
pub use macos::run_privileged_installer;

const MAX_UPDATE_BYTES: u64 = 256 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DOWNLOAD_INACTIVITY: Duration = Duration::from_secs(30);

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn privileged_public_key() -> Result<String, String> {
    let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
        .map_err(|_| "Konfigurasi bawaan updater tidak valid.")?;
    config["plugins"]["updater"]["pubkey"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "Kunci publik bawaan updater tidak tersedia.".into())
}

#[cfg(any(target_os = "linux", test))]
fn stage_verified_package(
    input: impl std::io::Read,
    staged: &mut File,
    advertised_version: &str,
    signature: &str,
    public_key: &str,
) -> Result<semver::Version, String> {
    use std::io::{self, Write};

    let version = semver::Version::parse(advertised_version)
        .map_err(|_| "Versi paket pembaruan tidak valid.")?;
    let size = io::copy(&mut input.take(MAX_UPDATE_BYTES + 1), staged)
        .map_err(|error| format!("Gagal menerima paket pembaruan: {error}"))?;
    if size == 0 || size > MAX_UPDATE_BYTES {
        return Err("Ukuran paket pembaruan tidak valid.".into());
    }
    staged
        .flush()
        .map_err(|error| format!("Gagal menyelesaikan staging pembaruan: {error}"))?;
    // SAFETY: the caller owns a fresh staging file exclusively and all writes are complete.
    let bytes = unsafe { memmap2::MmapOptions::new().map(&*staged) }
        .map_err(|error| format!("Gagal membaca staging pembaruan: {error}"))?;
    tauri_plugin_updater::verify_versioned_update(
        &bytes,
        signature,
        public_key,
        advertised_version,
    )
    .map_err(|_| "Tanda tangan atau versi paket pembaruan tidak valid.".to_string())?;
    Ok(version)
}

#[cfg(target_os = "linux")]
pub(crate) fn is_eligible_linux_update(
    current: &semver::Version,
    advertised: &semver::Version,
) -> bool {
    advertised > current
        || (advertised == current
            && tauri::utils::platform::bundle_type() == Some(tauri::utils::config::BundleType::Deb)
            && debian::can_retry_unconfigured(current))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    percent: f64,
    downloading: bool,
}

fn checked_size(bytes: u64, next: u64, limit: u64) -> Result<u64, String> {
    bytes
        .checked_add(next)
        .filter(|&total| total <= limit)
        .ok_or_else(|| "Ukuran paket pembaruan melebihi batas aman.".into())
}

async fn download(update: &Update, on_progress: &Channel<UpdateProgress>) -> Result<File, String> {
    // Tauri initializes the shared rustls provider before returning an Update.
    let mut client = Client::builder()
        .user_agent(concat!("WhisperTube/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(DOWNLOAD_INACTIVITY)
        .timeout(DOWNLOAD_TIMEOUT);
    if update.no_proxy {
        client = client.no_proxy();
    } else if let Some(proxy) = &update.proxy {
        client = client.proxy(Proxy::all(proxy.as_str()).map_err(|e| e.without_url().to_string())?);
    }
    let mut headers = update.headers.clone();
    headers
        .entry(header::ACCEPT)
        .or_insert(header::HeaderValue::from_static("application/octet-stream"));
    let response = client
        .build()
        .map_err(|e| format!("Klien pembaruan gagal dibuat: {}", e.without_url()))?
        .get(update.download_url.clone())
        .headers(headers)
        .send()
        .await
        .and_then(Response::error_for_status)
        .map_err(|e| format!("Paket pembaruan gagal diunduh: {}", e.without_url()))?;
    if !response.status().is_success() {
        return Err(format!(
            "Paket pembaruan gagal diunduh: HTTP {}",
            response.status()
        ));
    }
    stream_package(
        response,
        MAX_UPDATE_BYTES,
        &std::env::temp_dir(),
        |size, total, finished| {
            let percent = if finished {
                100.0
            } else {
                total.filter(|&length| length != 0).map_or(0.0, |length| {
                    (size as f64 / length as f64 * 100.0).min(100.0)
                })
            };
            let _ = on_progress.send(UpdateProgress {
                downloaded_bytes: size,
                total_bytes: total,
                percent,
                downloading: !finished,
            });
        },
    )
    .await
}

async fn stream_package(
    mut response: Response,
    max_bytes: u64,
    staging_root: &Path,
    mut emit: impl FnMut(u64, Option<u64>, bool),
) -> Result<File, String> {
    let total = response.content_length();
    if let Some(length) = total {
        checked_size(0, length, max_bytes)?;
    }
    let staging_root = staging_root.to_path_buf();
    let (file, disk_budget) = tokio::task::spawn_blocking(move || {
        let available = crate::resources::available_disk_bytes(&staging_root)
            .ok_or("Ruang disk untuk pembaruan tidak dapat diperiksa.")?;
        if available < total.unwrap_or(1) {
            return Err("Ruang disk tidak cukup untuk menyimpan pembaruan.".into());
        }
        let file = tempfile::tempfile_in(staging_root)
            .map_err(|error| format!("File sementara pembaruan: {error}"))?;
        Ok::<_, String>((file, available))
    })
    .await
    .map_err(|error| format!("Gagal menyiapkan staging pembaruan: {error}"))??;
    let mut file = tokio::fs::File::from_std(file);
    let mut size = 0;
    let started = Instant::now();
    let mut last = Duration::ZERO;
    emit(0, total, false);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Unduhan pembaruan terputus: {}", e.without_url()))?
    {
        size = checked_size(size, chunk.len() as u64, max_bytes)?;
        if size > disk_budget {
            return Err("Ruang disk tidak cukup untuk menyimpan pembaruan.".into());
        }
        file.write_all(&chunk).await.map_err(update_write_error)?;
        if crate::network::download_progress_due(started.elapsed(), &mut last) {
            emit(size, total, false);
        }
    }
    if size == 0 || total.is_some_and(|length| length != size) {
        return Err("Paket pembaruan kosong atau belum selesai diunduh.".into());
    }
    file.flush().await.map_err(update_write_error)?;
    emit(size, Some(size), true);
    Ok(file.into_std().await)
}

fn update_write_error(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::StorageFull {
        "Ruang disk tidak cukup untuk menyimpan pembaruan.".into()
    } else {
        format!("Gagal menyimpan file pembaruan: {error}")
    }
}

#[cfg(target_os = "linux")]
fn install_appimage(
    path: &std::path::Path,
    bytes: &[u8],
    sync_directory: impl FnOnce(&File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::{self, Read, Write};

    fn is_appimage(bytes: &[u8]) -> bool {
        bytes.starts_with(b"\x7fELF") && bytes.get(8..11) == Some(b"AI\x02")
    }

    if !is_appimage(bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Paket pembaruan bukan AppImage yang valid.",
        ));
    }

    let target = path.canonicalize()?;
    let mut installed = crate::durable::open_regular_read(&target)?;
    let mut header = [0; 11];
    installed.read_exact(&mut header)?;
    if !is_appimage(&header) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "File AppImage yang sedang berjalan tidak valid.",
        ));
    }
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("Folder AppImage tidak dapat ditentukan."))?;
    let directory = File::open(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged
        .as_file()
        .set_permissions(installed.metadata()?.permissions())?;
    staged.as_file().sync_all()?;
    staged.persist(&target).map_err(|failure| failure.error)?;
    // The new executable is already live. Keep the restart path available
    // even if the filesystem cannot flush the new directory entry.
    if let Err(error) = sync_directory(&directory) {
        let _ = writeln!(
            io::stderr().lock(),
            "WhisperTube AppImage installed, but directory sync failed: {error}"
        );
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn cleanup_stale_installers(app: &tauri::AppHandle) -> std::io::Result<()> {
    cleanup_stale_installers_in(
        &std::env::temp_dir(),
        &app.package_info().name,
        std::time::SystemTime::now(),
    )
}

#[cfg(windows)]
fn cleanup_stale_installers_in(
    root: &std::path::Path,
    app_name: &str,
    now: std::time::SystemTime,
) -> std::io::Result<()> {
    use std::{fs, io, os::windows::fs::OpenOptionsExt, path::Path};

    const GRACE: Duration = Duration::from_secs(24 * 60 * 60);
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const DELETE: u32 = 0x10000;
    const FILE_SHARE_READ: u32 = 1;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x00200000;

    fn expired(metadata: &fs::Metadata, now: std::time::SystemTime) -> bool {
        metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= GRACE)
    }

    fn open_directory(path: &Path, access: u32) -> io::Result<(File, fs::Metadata)> {
        let directory = fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let metadata = directory.metadata()?;
        if !metadata.is_dir() || crate::durable::is_link(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected an ordinary updater directory",
            ));
        }
        Ok((directory, metadata))
    }

    // Keep the root and each candidate directory open without delete sharing
    // while resolving their children. Only aged entries with the updater's
    // exact naming pattern are eligible.
    let (_root_handle, _) = open_directory(root, FILE_READ_ATTRIBUTES)?;
    let prefix = format!("{app_name}-");
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((version, suffix)) = name
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|name| name.rsplit_once("-updater-"))
        else {
            continue;
        };
        if semver::Version::parse(version).is_err()
            || suffix.len() != 6
            || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            continue;
        }
        let path = entry.path();
        let Ok((directory, metadata)) = open_directory(&path, FILE_READ_ATTRIBUTES | DELETE) else {
            continue;
        };
        if !expired(&metadata, now) {
            continue;
        }
        let installer = path.join(format!("{app_name}-{version}-installer.exe"));
        match fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | DELETE)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&installer)
        {
            Ok(handle) => {
                let metadata = handle.metadata()?;
                if !metadata.is_file()
                    || crate::durable::is_link(&metadata)
                    || !expired(&metadata, now)
                {
                    continue;
                }
                if let Err(error) = mark_for_deletion(&handle) {
                    eprintln!("WhisperTube stale updater package skipped: {error}");
                    continue;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        // Windows can only mark this directory for removal if it is empty.
        match mark_for_deletion(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            Err(error) => eprintln!("WhisperTube stale updater directory skipped: {error}"),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn mark_for_deletion(file: &File) -> std::io::Result<()> {
    use std::{ffi::c_void, os::windows::io::AsRawHandle};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            file: *mut c_void,
            class: i32,
            information: *const c_void,
            size: u32,
        ) -> i32;
    }

    const FILE_DISPOSITION_INFO: i32 = 4;
    let delete_on_close = 1u8; // FILE_DISPOSITION_INFO contains one BOOLEAN.
                               // SAFETY: the caller owns a live handle opened with DELETE access.
    let status = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FILE_DISPOSITION_INFO,
            (&delete_on_close as *const u8).cast(),
            std::mem::size_of_val(&delete_on_close) as u32,
        )
    };
    if status == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[tauri::command]
pub async fn install_app_update(
    webview: Webview,
    state: State<'_, AppState>,
    rid: ResourceId,
    on_progress: Channel<UpdateProgress>,
) -> Result<(), ErrorPayload> {
    crate::wait_for_startup(webview.app_handle()).await;
    let mut reservation = OperationGuard::reserve_app_update(&state)?;
    let update = webview
        .resources_table()
        .get::<Update>(rid)
        .map_err(|e| format!("Resource pembaruan tidak tersedia: {e}"))?;
    let version = semver::Version::parse(&update.version)
        .map_err(|e| format!("Versi pembaruan tidak valid: {e}"))?;
    let current = &webview.package_info().version;
    #[cfg(target_os = "linux")]
    let eligible = is_eligible_linux_update(current, &version);
    #[cfg(not(target_os = "linux"))]
    let eligible = &version > current;
    if !eligible {
        return Err("Pembaruan harus lebih baru dari versi terpasang.".into());
    }
    #[cfg(target_os = "linux")]
    let bundle_type = tauri::utils::platform::bundle_type();
    #[cfg(target_os = "linux")]
    let appimage = match bundle_type {
        Some(tauri::utils::config::BundleType::AppImage) => Some(
            webview
                .app_handle()
                .env()
                .appimage
                .clone()
                .ok_or("Lokasi AppImage yang sedang berjalan tidak dapat ditentukan.")?,
        ),
        _ => None,
    };
    let _ = on_progress.send(UpdateProgress {
        downloaded_bytes: 0,
        total_bytes: None,
        percent: 0.0,
        downloading: true,
    });
    let file = tokio::select! {
        biased;
        _ = crate::network::cancellation_signal(&state.app_update_cancelled) => {
            return Err("Pembaruan dibatalkan.".into());
        }
        result = download(&update, &on_progress) => result?,
    };
    reservation.begin_app_update_install(&state.app_update_cancelled)?;
    tokio::task::spawn_blocking(move || {
        let _reservation = reservation;
        // SAFETY: the anonymous tempfile is owned exclusively by this task.
        // All writes finished before the read-only mapping was created.
        let bytes = unsafe { memmap2::MmapOptions::new().map(&file) }
            .map_err(|e| format!("Paket pembaruan tidak dapat dibuka: {e}"))?;
        #[cfg(target_os = "linux")]
        if bundle_type == Some(tauri::utils::config::BundleType::Deb) {
            update
                .verify(&bytes)
                .map_err(|e| format!("Verifikasi paket Debian gagal: {e}"))?;
            return debian::request_install(&bytes, &update.version, &update.signature);
        }
        #[cfg(target_os = "linux")]
        if let Some(path) = appimage {
            update
                .verify(&bytes)
                .map_err(|e| format!("Verifikasi paket AppImage gagal: {e}"))?;
            return install_appimage(std::path::Path::new(&path), &bytes, File::sync_all)
                .map_err(|e| format!("Pemasangan pembaruan AppImage gagal: {e}"));
        }
        #[cfg(target_os = "macos")]
        {
            update.verify(&bytes)
                .map_err(|e| format!("Verifikasi paket macOS gagal: {e}"))?;
            macos_architecture::verify(&bytes, std::env::consts::ARCH)?;
            if macos::system_installation_needs_authorization(false)? {
                return macos::request_install(&bytes, &update.version, &update.signature);
            }
        }
        match update.install(&bytes) {
            Ok(()) => Ok(()),
            #[cfg(target_os = "macos")]
            Err(tauri_plugin_updater::Error::TrustedPackageInstallerRequired) => {
                if macos::system_installation_needs_authorization(true)? {
                    macos::request_install(&bytes, &update.version, &update.signature)
                } else {
                    Err("Lokasi instalasi macOS memerlukan otorisasi administrator. Pasang pembaruan memakai DMG resmi.".into())
                }
            }
            Err(error) => Err(format!("Pemasangan pembaruan gagal: {error}")),
        }
    })
    .await
    .map_err(|e| format!("Pekerja pembaruan gagal: {e}"))??;
    Ok(())
}

#[tauri::command]
pub fn cancel_app_update_download(state: State<'_, AppState>) -> Result<(), ErrorPayload> {
    Ok(OperationGuard::cancel_app_update_download(&state)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_updater_requires_an_authenticated_version() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let updater: tauri_plugin_updater::Config =
            serde_json::from_value(config["plugins"]["updater"].clone()).unwrap();
        assert!(updater.require_signed_version);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_replacement_preserves_an_open_executable_and_its_mode() {
        use std::{fs, io::Read, os::unix::fs::PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("WhisperTube.AppImage");
        let original = b"\x7fELF\x02\x01\x01\x00AI\x02 original executable";
        fs::write(&image, original).unwrap();
        fs::set_permissions(&image, fs::Permissions::from_mode(0o751)).unwrap();
        let mut running = File::open(&image).unwrap();

        let error = install_appimage(&image, b"wrong package format", File::sync_all).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&image).unwrap(), original);

        let replacement = b"\x7fELF\x02\x01\x01\x00AI\x02 replacement fixture";
        install_appimage(&image, replacement, File::sync_all).unwrap();
        assert_eq!(fs::read(&image).unwrap(), replacement);
        assert_eq!(
            fs::metadata(&image).unwrap().permissions().mode() & 0o777,
            0o751
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        let mut old_bytes = Vec::new();
        running.read_to_end(&mut old_bytes).unwrap();
        assert_eq!(old_bytes, original);

        let other = root.path().join("another executable");
        let other_bytes = b"\x7fELF ordinary program";
        fs::write(&other, other_bytes).unwrap();
        let error = install_appimage(&other, replacement, File::sync_all).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(other).unwrap(), other_bytes);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_replacement_allows_restart_when_directory_sync_fails() {
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("WhisperTube.AppImage");
        let original = b"\x7fELF\x02\x01\x01\x00AI\x02 original executable";
        let replacement = b"\x7fELF\x02\x01\x01\x00AI\x02 replacement fixture";
        std::fs::write(&image, original).unwrap();

        let mut sync_attempted = false;
        install_appimage(&image, replacement, |directory| {
            assert!(directory.metadata().unwrap().is_dir());
            assert_eq!(std::fs::read(&image).unwrap(), replacement);
            sync_attempted = true;
            Err(std::io::Error::other("injected directory sync failure"))
        })
        .unwrap();
        assert!(sync_attempted);
    }

    #[cfg(windows)]
    #[test]
    fn stale_updater_cleanup_preserves_recent_and_unrelated_content() {
        use std::{fs, os::windows::fs::OpenOptionsExt};

        let storage = tempfile::tempdir().unwrap();
        let expired = storage.path().join("WhisperTube-1.2.2-updater-abcd12");
        fs::create_dir(&expired).unwrap();
        let owned = storage.path().join("WhisperTube-1.2.3-updater-abcd12");
        let neighbor = storage.path().join("WhisperTube-other-updater-abcd12");
        fs::create_dir(&owned).unwrap();
        fs::create_dir(&neighbor).unwrap();
        let installer = owned.join("WhisperTube-1.2.3-installer.exe");
        fs::write(&installer, b"inert installer fixture").unwrap();
        let canary = owned.join("user.txt");
        fs::write(&canary, b"unrelated").unwrap();
        let now = std::time::SystemTime::now();
        let after_grace = now + Duration::from_secs(48 * 60 * 60);
        cleanup_stale_installers_in(storage.path(), "WhisperTube", now).unwrap();
        assert!(installer.is_file());
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&installer)
            .unwrap();
        cleanup_stale_installers_in(storage.path(), "WhisperTube", after_grace).unwrap();
        assert!(!expired.exists());
        assert!(installer.is_file());
        drop(reader);
        cleanup_stale_installers_in(storage.path(), "WhisperTube", after_grace).unwrap();
        assert!(!installer.exists());
        assert!(neighbor.is_dir());
        assert_eq!(fs::read(&canary).unwrap(), b"unrelated");
    }

    #[test]
    fn checks_total_and_streamed_bytes_against_the_same_limit() {
        assert_eq!(checked_size(0, 16, 16), Ok(16));
        assert_eq!(checked_size(10, 6, 16), Ok(16));
        assert!(checked_size(10, 7, 16).is_err());
        assert!(checked_size(u64::MAX, 1, u64::MAX).is_err());
    }

    async fn package_response(http_response: &'static [u8]) -> Response {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = BufReader::new(&stream);
            loop {
                let mut line = String::new();
                if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            stream.write_all(http_response).unwrap();
        });
        let response = client
            .get(format!("http://{address}"))
            .send()
            .await
            .unwrap();
        server.join().unwrap();
        response
    }

    #[tokio::test]
    async fn streamed_package_enforces_the_budget_without_content_length() {
        use std::io::{Read, Seek};

        let staging = tempfile::tempdir().unwrap();
        for (limit, accepted) in [(6, true), (5, false)] {
            let response = package_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
            ).await;
            assert_eq!(response.content_length(), None);
            let mut last = None;
            let result =
                stream_package(response, limit, staging.path(), |size, length, finished| {
                    last = Some((size, length, finished));
                })
                .await;
            if accepted {
                let mut file = result.unwrap();
                file.rewind().unwrap();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                assert_eq!(bytes, b"abcdef");
                assert_eq!(last, Some((6, Some(6), true)));
            } else {
                assert!(result.unwrap_err().contains("melebihi batas"));
                assert!(!last.unwrap().2);
            }
        }
    }

    async fn check_known_size_update(staging_root: &Path) {
        use std::io::{Read, Seek};

        let response = package_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef",
        )
        .await;
        assert_eq!(response.content_length(), Some(6));
        let mut progress = None;
        let mut file = stream_package(response, 6, staging_root, |size, length, finished| {
            progress = Some((size, length, finished));
        })
        .await
        .unwrap();
        file.rewind().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"abcdef");
        assert_eq!(progress, Some((6, Some(6), true)));
    }

    #[tokio::test]
    async fn known_size_update_checks_and_writes_staging_directory() {
        let staging = tempfile::tempdir().unwrap();
        check_known_size_update(staging.path()).await;
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires a writable UNC directory in WHISPERTUBE_TEST_UPDATER_UNC_TEMP"]
    async fn known_size_update_can_stage_on_unc() {
        use std::path::{Component, Prefix};
        let path = std::env::var_os("WHISPERTUBE_TEST_UPDATER_UNC_TEMP").unwrap();
        let staging_root = Path::new(&path);
        let root = staging_root.canonicalize().unwrap();
        assert!(matches!(
            root.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimUNC(..) | Prefix::UNC(..))
        ));
        check_known_size_update(staging_root).await;
    }

    #[test]
    fn refuses_invalid_signature_encoding() {
        assert!(tauri_plugin_updater::verify_versioned_update(
            b"payload",
            "wrong signature",
            "wrong key",
            "0.2.7"
        )
        .is_err());
    }
}
