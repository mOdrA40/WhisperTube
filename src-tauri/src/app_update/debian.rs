//! The Debian installer receives bytes through stdin and verifies them again after elevation.

#[cfg(target_os = "linux")]
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    process::{Command, ExitStatus, Stdio},
};

use super::stage_verified_package;

#[cfg(target_os = "linux")]
const INSTALL_FLAG: &str = "--install-whispertube-debian-update";
#[cfg(target_os = "linux")]
const INSTALLED_BINARY: &str = "/usr/bin/whispertube";
#[cfg(target_os = "linux")]
const PACKAGE_NAME: &str = "whisper-tube";
#[cfg(target_os = "linux")]
const DPKG_ADMIN_DIR: &str = "/var/lib/dpkg";
#[cfg(target_os = "linux")]
const SYSTEM_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

// These helper exit codes are separate from the polkit authorization codes.
#[cfg(target_os = "linux")]
const EXIT_DPKG_BUSY: i32 = 20;
#[cfg(target_os = "linux")]
const EXIT_VERSION_CHANGED: i32 = 21;
#[cfg(target_os = "linux")]
const EXIT_PACKAGE_INCOMPLETE: i32 = 22;

#[cfg(target_os = "linux")]
#[derive(Debug)]
enum InstallError {
    DpkgBusy,
    VersionChanged,
    PackageIncomplete(String),
    Other(String),
}

#[cfg(target_os = "linux")]
impl From<String> for InstallError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

#[cfg(target_os = "linux")]
impl From<&str> for InstallError {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

#[cfg(target_os = "linux")]
fn report_install_result(result: Result<(), InstallError>) -> i32 {
    let (code, message) = match result {
        Ok(()) => return 0,
        Err(InstallError::DpkgBusy) => (
            EXIT_DPKG_BUSY,
            "Kunci frontend dpkg sedang dipakai pengelola paket lain.".into(),
        ),
        Err(InstallError::VersionChanged) => (
            EXIT_VERSION_CHANGED,
            "Versi paket WhisperTube terpasang berubah.".into(),
        ),
        Err(InstallError::PackageIncomplete(message)) => (EXIT_PACKAGE_INCOMPLETE, message),
        Err(InstallError::Other(message)) => (1, message),
    };
    eprintln!("WhisperTube: {message}");
    code
}

#[cfg(target_os = "linux")]
fn ensure_trusted_installation() -> Result<(), String> {
    use std::{fs, os::unix::fs::MetadataExt};

    // Tauri caches the canonical startup path before dpkg can replace the running binary.
    let executable = tauri::utils::platform::current_exe()
        .map_err(|error| format!("Lokasi pelaksana pembaruan Debian tidak tersedia: {error}"))?;
    if executable != Path::new(INSTALLED_BINARY) {
        return Err("Pembaruan Debian memerlukan instalasi WhisperTube di lokasi sistem.".into());
    }
    for path in ["/", "/usr", "/usr/bin", INSTALLED_BINARY] {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("Gagal memeriksa lokasi sistem {path}: {error}"))?;
        let expected_type = if path == INSTALLED_BINARY {
            metadata.is_file() && metadata.mode() & 0o111 != 0
        } else {
            metadata.is_dir()
        };
        if !expected_type || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(format!(
                "Lokasi pelaksana pembaruan Debian tidak tepercaya: {path}."
            ));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn has_controlling_terminal() -> bool {
    // stdin is reserved for the package. sudo reads passwords from /dev/tty.
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .is_ok()
}

#[cfg(any(target_os = "linux", test))]
fn sudo_arguments(has_terminal: bool) -> &'static [&'static str] {
    if has_terminal {
        &["--"]
    } else {
        &["-n", "--"]
    }
}

#[cfg(target_os = "linux")]
pub(super) fn request_install(bytes: &[u8], version: &str, signature: &str) -> Result<(), String> {
    ensure_trusted_installation()?;
    let start = |program: &str, arguments: &[&str]| {
        Command::new(program)
            .args(arguments)
            .args([INSTALLED_BINARY, INSTALL_FLAG, version, signature])
            .stdin(Stdio::piped())
            .spawn()
    };
    let (mut child, polkit) = match start("/usr/bin/pkexec", &["--disable-internal-agent"]) {
        Ok(child) => (child, true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (
            start("/usr/bin/sudo", sudo_arguments(has_controlling_terminal()))
                .map_err(|error| format!("Gagal membuka otorisasi pembaruan Debian: {error}"))?,
            false,
        ),
        Err(error) => return Err(format!("Gagal membuka otorisasi pembaruan Debian: {error}")),
    };
    let written = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Pipe pembaruan Debian tidak tersedia."))
        .and_then(|mut input| input.write_all(bytes));
    let status = child
        .wait()
        .map_err(|error| format!("Gagal menunggu installer pembaruan Debian: {error}"))?;
    check_installer_status(status, polkit)?;
    written.map_err(|error| format!("Gagal mengirim paket pembaruan Debian: {error}"))
}

#[cfg(target_os = "linux")]
fn check_installer_status(status: ExitStatus, polkit: bool) -> Result<(), String> {
    // Never relay privileged stderr or dpkg output to the WebView.
    match status.code() {
        Some(0) => Ok(()),
        Some(EXIT_DPKG_BUSY) => Err("update_debian_dpkg_busy:".into()),
        Some(EXIT_VERSION_CHANGED) => Err("update_debian_version_changed:".into()),
        Some(EXIT_PACKAGE_INCOMPLETE) => Err("update_debian_package_incomplete:".into()),
        Some(126) if polkit => Err("Pembaruan dibatalkan.".into()),
        Some(127) if polkit => Err("Otorisasi pembaruan Debian tidak tersedia atau ditolak. Pasang paket .deb resmi melalui pengelola paket sistem jika perlu.".into()),
        _ => Err(format!("Installer pembaruan Debian gagal ({status}).")),
    }
}

#[cfg(target_os = "linux")]
pub fn run_privileged_installer() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(INSTALL_FLAG)) {
        return None;
    }
    let result = match (args.next(), args.next(), args.next()) {
        (Some(version), Some(signature), None) => match (version.to_str(), signature.to_str()) {
            (Some(version), Some(signature))
                if version.len() <= 128 && signature.len() <= 16_384 =>
            {
                install_as_root(version, signature)
            }
            _ => Err("Argumen installer pembaruan Debian tidak valid.".into()),
        },
        _ => Err("Argumen installer pembaruan Debian tidak lengkap.".into()),
    };
    Some(report_install_result(result))
}

#[cfg(target_os = "linux")]
fn install_as_root(version: &str, signature: &str) -> Result<(), InstallError> {
    use std::{
        fs,
        os::unix::fs::{FileExt, MetadataExt},
    };

    // SAFETY: geteuid reads the current process credentials and requires no pointers.
    if unsafe { libc::geteuid() } != 0 {
        return Err("Installer pembaruan Debian memerlukan otorisasi administrator.".into());
    }
    ensure_trusted_installation()?;
    let root = fs::symlink_metadata("/var")
        .map_err(|error| format!("Gagal memeriksa lokasi staging Debian: {error}"))?;
    let temporary = fs::symlink_metadata("/var/tmp")
        .map_err(|error| format!("Gagal memeriksa lokasi staging Debian: {error}"))?;
    if !root.is_dir()
        || root.uid() != 0
        || root.mode() & 0o022 != 0
        || !temporary.is_dir()
        || temporary.uid() != 0
        || temporary.mode() & 0o1000 == 0
    {
        return Err("Lokasi staging sistem untuk pembaruan Debian tidak tepercaya.".into());
    }
    let public_key = super::privileged_public_key()?;
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .map_err(|_| "Versi bawaan aplikasi Debian tidak valid.")?;
    let mut staged = tempfile::Builder::new()
        .prefix("whispertube-update-")
        .suffix(".deb")
        .tempfile_in("/var/tmp")
        .map_err(|error| format!("Gagal membuat staging paket Debian: {error}"))?;
    let advertised = stage_verified_package(
        io::stdin().lock(),
        staged.as_file_mut(),
        version,
        signature,
        &public_key,
    )?;
    let mut archive_magic = [0; 8];
    staged
        .as_file()
        .read_exact_at(&mut archive_magic, 0)
        .map_err(|_| "Paket pembaruan Debian bukan arsip yang valid.")?;
    if &archive_magic != b"!<arch>\n" {
        return Err("Paket pembaruan Debian bukan arsip yang valid.".into());
    }
    for directory in ["/var/lib", DPKG_ADMIN_DIR] {
        let metadata = fs::symlink_metadata(directory)
            .map_err(|error| format!("Gagal memeriksa direktori dpkg {directory}: {error}"))?;
        if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(format!("Direktori dpkg tidak tepercaya: {directory}.").into());
        }
    }
    install_verified_deb(
        staged.path(),
        &current,
        &advertised,
        Path::new(DPKG_ADMIN_DIR),
        Command::new("/usr/bin/dpkg"),
    )
}

#[cfg(target_os = "linux")]
fn lock_dpkg_frontend(admin_dir: &Path) -> Result<File, InstallError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o660)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(admin_dir.join("lock-frontend"))
        .map_err(|error| format!("Gagal membuka kunci frontend dpkg: {error}"))?;
    if !file
        .metadata()
        .map_err(|error| format!("Gagal memeriksa kunci frontend dpkg: {error}"))?
        .is_file()
    {
        return Err("Kunci frontend dpkg bukan file biasa.".into());
    }
    // SAFETY: flock contains only integer fields. Zero offset and length cover the entire file.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    // SAFETY: the descriptor and the lock specification remain valid throughout fcntl.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &raw const lock) } == -1 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::EACCES | libc::EAGAIN) => InstallError::DpkgBusy,
            _ => format!("Gagal mengambil kunci frontend dpkg: {error}").into(),
        });
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
fn read_dpkg_output(command: &mut Command, label: &str) -> Result<String, String> {
    let output = command
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{label}: {error}"))?;
    if !output.status.success() {
        return Err(format!("{label} ({}).", output.status));
    }
    String::from_utf8(output.stdout).map_err(|_| format!("{label}: output bukan UTF-8."))
}

#[cfg(target_os = "linux")]
fn installed_package_status(admin_dir: &Path) -> Result<String, String> {
    read_dpkg_output(
        Command::new("/usr/bin/dpkg-query")
            .arg("--admindir")
            .arg(admin_dir)
            .args([
                "--showformat=${db:Status-Status}\t${Version}\n",
                "--show",
                PACKAGE_NAME,
            ]),
        "Gagal membaca versi paket WhisperTube terpasang",
    )
}

#[cfg(target_os = "linux")]
fn needs_configuration(status: &str) -> bool {
    matches!(status, "unpacked" | "half-configured")
}

#[cfg(target_os = "linux")]
fn is_unconfigured_version(record: &str, version: &semver::Version) -> bool {
    record
        .strip_suffix('\n')
        .and_then(|record| record.split_once('\t'))
        .is_some_and(|(status, installed)| {
            needs_configuration(status) && installed == version.to_string()
        })
}

#[cfg(target_os = "linux")]
pub(super) fn can_retry_unconfigured(version: &semver::Version) -> bool {
    // This read only controls whether the app offers a retry. The helper rechecks under lock.
    match installed_package_status(Path::new(DPKG_ADMIN_DIR)) {
        Ok(status) => is_unconfigured_version(&status, version),
        Err(error) => {
            eprintln!("WhisperTube: {error}");
            false
        }
    }
}

#[cfg(target_os = "linux")]
fn install_verified_deb(
    staged: &Path,
    current: &semver::Version,
    advertised: &semver::Version,
    admin_dir: &Path,
    mut dpkg: Command,
) -> Result<(), InstallError> {
    let metadata = read_dpkg_output(
        Command::new("/usr/bin/dpkg-deb")
            .args(["--showformat=${Package}\t${Version}\n", "--show"])
            .arg(staged),
        "Gagal membaca metadata paket pembaruan Debian",
    )?;
    if metadata != format!("{PACKAGE_NAME}\t{advertised}\n") {
        return Err(
            "Nama atau versi paket Debian tidak cocok dengan pembaruan bertanda tangan.".into(),
        );
    }

    // Use the same POSIX lock as apt and dpkg. Hold it across the version check,
    // installation and confirmation; dpkg still takes its separate database lock.
    let _frontend_lock = lock_dpkg_frontend(admin_dir)?;
    let installed = installed_package_status(admin_dir)?;
    if advertised < current {
        return Err("Pembaruan Debian tidak boleh menurunkan versi terpasang.".into());
    }
    let expected = format!("installed\t{advertised}\n");
    if installed == expected {
        return Ok(());
    }
    if advertised == current && !is_unconfigured_version(&installed, advertised) {
        return Err(
            "Versi Debian yang sama hanya dapat dipasang ulang jika konfigurasinya belum selesai."
                .into(),
        );
    }
    let (status, installed_version) = installed
        .trim_end_matches('\n')
        .split_once('\t')
        .ok_or("Status paket WhisperTube terpasang tidak valid.")?;
    if installed_version != current.to_string() {
        return Err(InstallError::VersionChanged);
    }
    // Tauri writes the SemVer directly to the Debian Version field. dpkg sorts
    // the prerelease suffix as a Debian revision, after the same stable version.
    let prerelease_to_stable = (status == "installed" || needs_configuration(status))
        && !current.pre.is_empty()
        && advertised.pre.is_empty()
        && (current.major, current.minor, current.patch)
            == (advertised.major, advertised.minor, advertised.patch);
    let downgrade_policy = if prerelease_to_stable {
        "--force-downgrade"
    } else {
        "--refuse-downgrade"
    };
    let status = dpkg
        .arg("--admindir")
        .arg(admin_dir)
        .arg(downgrade_policy)
        .arg("--install")
        .arg(staged)
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("DPKG_FRONTEND_LOCKED", "1")
        .stdin(Stdio::null())
        .status()
        .map_err(|error| format!("Gagal menjalankan pengelola paket Debian: {error}"))?;
    if !status.success() {
        return Err(InstallError::PackageIncomplete(format!(
            "dpkg gagal memasang pembaruan ({status})."
        )));
    }
    if installed_package_status(admin_dir)? != expected {
        return Err(InstallError::PackageIncomplete(format!(
            "dpkg belum menyelesaikan pemasangan WhisperTube versi {advertised}."
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    #[test]
    fn sudo_allows_a_prompt_only_with_a_controlling_terminal() {
        assert_eq!(sudo_arguments(true), ["--"]);
        assert_eq!(sudo_arguments(false), ["-n", "--"]);
    }

    #[test]
    fn privileged_receiver_requires_signed_bytes_and_the_advertised_version() {
        // The versioned fixture already used by the vendored updater's tests.
        let key = STANDARD.encode("untrusted comment: fixture public key\nRWTX5qZvdPSepDGWg2bz8n6ArQnBMwgQK1geVosorcbLzcunD+KJ+cYe");
        let signature = STANDARD.encode(concat!(
            "untrusted comment: signature from tauri secret key\n",
            "RUTX5qZvdPSepPF2zsjvP/L/TQtBLRnWRvaq+4omK1UEugtQp/USrGiI1v762sDy3id3aor7bRC9ETyeot6lMHHrWoZ5hjUM1Qc=\n",
            "trusted comment: timestamp:1791649051\tfile:payload\tversion:2.0.0\n",
            "DDq2CLOEl5cQmC2eJRHlnZPVViOZsu1CjpPKQoei4A/XBfkDqGO0B+QMrcrHgEQ5qV3mne75tdFWhJpqUXh9AA==",
        ));
        let mut staged = tempfile::tempfile().unwrap();
        assert_eq!(
            stage_verified_package(b"test".as_slice(), &mut staged, "2.0.0", &signature, &key)
                .unwrap(),
            semver::Version::new(2, 0, 0)
        );
        for (bytes, announced) in [
            (b"modified".as_slice(), "2.0.0"),
            (b"test".as_slice(), "3.0.0"),
            (b"".as_slice(), "2.0.0"),
        ] {
            let mut staged = tempfile::tempfile().unwrap();
            assert!(
                stage_verified_package(bytes, &mut staged, announced, &signature, &key).is_err()
            );
        }
    }

    #[cfg(target_os = "linux")]
    fn deb_fixture(directory: &Path, version: &str) -> std::path::PathBuf {
        deb_fixture_with_postinst(directory, version, None)
    }

    #[cfg(target_os = "linux")]
    fn deb_fixture_with_postinst(
        directory: &Path,
        version: &str,
        postinst: Option<&str>,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let package = directory.join(version);
        let metadata = package.join("DEBIAN");
        std::fs::create_dir_all(&metadata).unwrap();
        std::fs::write(
            metadata.join("control"),
            format!("Package: {PACKAGE_NAME}\nVersion: {version}\nArchitecture: all\nMaintainer: WhisperTube tests\nDescription: isolated updater fixture\n"),
        )
        .unwrap();
        if let Some(script) = postinst {
            let path = metadata.join("postinst");
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let archive = directory.join(format!("{version}.deb"));
        let output = Command::new("/usr/bin/dpkg-deb")
            .arg("--build")
            .arg(package)
            .arg(&archive)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        archive
    }

    #[cfg(target_os = "linux")]
    fn fixture_dpkg(root: &Path) -> Command {
        let mut command = Command::new("/usr/bin/dpkg");
        command
            .arg("--root")
            .arg(root)
            .arg("--log")
            .arg(root.join("dpkg.log"))
            .arg("--force-not-root")
            .env_remove("DPKG_FRONTEND_LOCKED")
            .stdout(Stdio::null());
        command
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn frontend_lock_contention_reaches_the_updater_as_a_safe_error() {
        const ADMIN_DIR: &str = "WHISPERTUBE_TEST_DPKG_LOCK_ADMIN_DIR";
        if let Some(directory) = std::env::var_os(ADMIN_DIR) {
            let result = lock_dpkg_frontend(Path::new(&directory)).map(drop);
            std::process::exit(report_install_result(result));
        }

        let directory = tempfile::tempdir().unwrap();
        let lock = lock_dpkg_frontend(directory.path()).unwrap();
        let mut helper = Command::new(std::env::current_exe().unwrap());
        helper
            .args([
                "--exact",
                "app_update::debian::tests::frontend_lock_contention_reaches_the_updater_as_a_safe_error",
            ])
            .env(ADMIN_DIR, directory.path());

        let status = helper.output().unwrap().status;
        let failure = check_installer_status(status, true).unwrap_err();
        let error = crate::types::ErrorPayload::from(failure);
        assert_eq!(error.code, "update_debian_dpkg_busy");
        assert_eq!(error.detail, None);

        drop(lock);
        assert!(check_installer_status(helper.output().unwrap().status, true).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installer_status_reports_only_known_failure_categories() {
        use std::os::unix::process::ExitStatusExt;

        for (failure, expected) in [
            (
                InstallError::VersionChanged,
                "update_debian_version_changed",
            ),
            (
                InstallError::PackageIncomplete("private dpkg diagnostic".into()),
                "update_debian_package_incomplete",
            ),
        ] {
            let status = ExitStatus::from_raw(report_install_result(Err(failure)) << 8);
            let payload =
                crate::types::ErrorPayload::from(check_installer_status(status, true).unwrap_err());
            assert_eq!(payload.code, expected);
            assert_eq!(payload.detail, None);
        }

        let failed =
            ExitStatus::from_raw(report_install_result(Err("private diagnostic".into())) << 8);
        let payload =
            crate::types::ErrorPayload::from(check_installer_status(failed, true).unwrap_err());
        assert_eq!(payload.code, "backend_error");
        assert!(!payload.detail.unwrap().contains("private diagnostic"));

        let cancelled = ExitStatus::from_raw(126 << 8);
        let payload =
            crate::types::ErrorPayload::from(check_installer_status(cancelled, true).unwrap_err());
        assert_eq!(payload.code, "operation_cancelled");
        assert!(check_installer_status(ExitStatus::from_raw(127 << 8), true)
            .unwrap_err()
            .contains("Otorisasi"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_debian_update_promotes_legacy_beta_and_confirms_the_installed_version() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("install-root");
        let admin_dir = root.join("var/lib/dpkg");
        std::fs::create_dir_all(&admin_dir).unwrap();
        let manager = || fixture_dpkg(&root);

        let beta = semver::Version::parse("0.2.7-beta.1").unwrap();
        let stable = semver::Version::parse("0.2.7").unwrap();
        let stable_archive = deb_fixture(directory.path(), &stable.to_string());
        let beta_archive = deb_fixture(directory.path(), &beta.to_string());
        let installed = manager()
            .arg("--install")
            .arg(&beta_archive)
            .output()
            .unwrap();
        assert!(
            installed.status.success(),
            "{}",
            String::from_utf8_lossy(&installed.stderr)
        );

        let skipped = manager()
            .args(["--refuse-downgrade", "--install"])
            .arg(&stable_archive)
            .output()
            .unwrap();
        assert!(skipped.status.success());
        assert_eq!(
            installed_package_status(&admin_dir).unwrap(),
            format!("installed\t{beta}\n")
        );

        let frontend_lock = lock_dpkg_frontend(&admin_dir).unwrap();
        let concurrent_install = manager()
            .env("LC_ALL", "C")
            .arg("--install")
            .arg(&stable_archive)
            .output()
            .unwrap();
        assert!(!concurrent_install.status.success());
        assert!(String::from_utf8_lossy(&concurrent_install.stderr).contains("frontend lock"));
        drop(frontend_lock);

        assert!(matches!(
            install_verified_deb(&beta_archive, &beta, &stable, &admin_dir, manager())
                .unwrap_err(),
            InstallError::Other(message) if message.contains("tidak cocok")
        ));
        let failure = install_verified_deb(
            &stable_archive,
            &beta,
            &stable,
            &admin_dir,
            Command::new("/bin/true"),
        )
        .unwrap_err();
        assert!(matches!(
            failure,
            InstallError::PackageIncomplete(message) if message.contains("belum menyelesaikan")
        ));
        install_verified_deb(&stable_archive, &beta, &stable, &admin_dir, manager()).unwrap();
        assert_eq!(
            installed_package_status(&admin_dir).unwrap(),
            format!("installed\t{stable}\n")
        );

        let newer = semver::Version::parse("0.2.8").unwrap();
        let newer_archive = deb_fixture(directory.path(), &newer.to_string());
        install_verified_deb(&newer_archive, &stable, &newer, &admin_dir, manager()).unwrap();
        assert!(matches!(
            install_verified_deb(&stable_archive, &beta, &stable, &admin_dir, manager())
                .unwrap_err(),
            InstallError::VersionChanged
        ));
        assert_eq!(
            installed_package_status(&admin_dir).unwrap(),
            format!("installed\t{newer}\n")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_debian_update_promotes_unpacked_beta_without_allowing_downgrades() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("install-root");
        let admin_dir = root.join("var/lib/dpkg");
        std::fs::create_dir_all(&admin_dir).unwrap();
        let manager = || fixture_dpkg(&root);

        let beta = semver::Version::parse("0.2.7-beta.1").unwrap();
        let stable = semver::Version::parse("0.2.7").unwrap();
        let older = semver::Version::parse("0.2.6").unwrap();
        let beta_archive = deb_fixture(directory.path(), &beta.to_string());
        let stable_archive = deb_fixture(directory.path(), &stable.to_string());
        let older_archive = deb_fixture(directory.path(), &older.to_string());
        let output = manager()
            .arg("--unpack")
            .arg(&beta_archive)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let unpacked_beta = format!("unpacked\t{beta}\n");
        assert_eq!(installed_package_status(&admin_dir).unwrap(), unpacked_beta);

        assert!(matches!(
            install_verified_deb(&older_archive, &beta, &older, &admin_dir, manager())
                .unwrap_err(),
            InstallError::Other(message) if message.contains("menurunkan versi")
        ));
        assert_eq!(installed_package_status(&admin_dir).unwrap(), unpacked_beta);

        install_verified_deb(&stable_archive, &beta, &stable, &admin_dir, manager()).unwrap();
        assert_eq!(
            installed_package_status(&admin_dir).unwrap(),
            format!("installed\t{stable}\n")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_debian_update_retries_the_same_version_while_unpacked() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("install-root");
        let admin_dir = root.join("var/lib/dpkg");
        std::fs::create_dir_all(&admin_dir).unwrap();
        let current = semver::Version::parse("0.2.7").unwrap();
        let beta = semver::Version::parse("0.2.7-beta.1").unwrap();
        let archive = deb_fixture(directory.path(), &current.to_string());
        let beta_archive = deb_fixture(directory.path(), &beta.to_string());
        let output = fixture_dpkg(&root)
            .arg("--unpack")
            .arg(&archive)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(is_unconfigured_version(
            &installed_package_status(&admin_dir).unwrap(),
            &current
        ));
        assert!(!is_unconfigured_version(
            &installed_package_status(&admin_dir).unwrap(),
            &beta
        ));

        // Debian considers beta a higher package revision, so dpkg's own downgrade
        // guard would not stop a downgrade from stable to this prerelease.
        assert!(matches!(
            install_verified_deb(&beta_archive, &current, &beta, &admin_dir, fixture_dpkg(&root))
                .unwrap_err(),
            InstallError::Other(message) if message.contains("menurunkan versi")
        ));
        let failure = install_verified_deb(
            &archive,
            &current,
            &current,
            &admin_dir,
            Command::new("/bin/true"),
        )
        .unwrap_err();
        assert!(matches!(
            failure,
            InstallError::PackageIncomplete(message) if message.contains("belum menyelesaikan")
        ));

        install_verified_deb(
            &archive,
            &current,
            &current,
            &admin_dir,
            fixture_dpkg(&root),
        )
        .unwrap();
        assert_eq!(
            installed_package_status(&admin_dir).unwrap(),
            format!("installed\t{current}\n")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_debian_update_retries_a_failed_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("install-root");
        let admin_dir = root.join("var/lib/dpkg");
        std::fs::create_dir_all(&admin_dir).unwrap();
        let version = semver::Version::new(0, 2, 7);
        let archive = deb_fixture_with_postinst(
            directory.path(),
            &version.to_string(),
            Some("#!/bin/sh\ntest -f \"$DPKG_ROOT/allow-configure\"\n"),
        );
        let manager = || {
            let mut command = fixture_dpkg(&root);
            command.arg("--force-script-chrootless");
            command
        };
        let output = manager()
            .args(["--install"])
            .arg(&archive)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let pending = installed_package_status(&admin_dir).unwrap();
        assert_eq!(pending, format!("half-configured\t{version}\n"));
        assert!(is_unconfigured_version(&pending, &version));
        assert!(!is_unconfigured_version(
            &pending,
            &semver::Version::new(0, 2, 6)
        ));

        std::fs::write(root.join("allow-configure"), "").unwrap();
        install_verified_deb(&archive, &version, &version, &admin_dir, manager()).unwrap();
        let installed = installed_package_status(&admin_dir).unwrap();
        assert_eq!(installed, format!("installed\t{version}\n"));
        assert!(!is_unconfigured_version(&installed, &version));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_debian_update_accepts_the_already_installed_target_without_reinstalling() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("install-root");
        let admin_dir = root.join("var/lib/dpkg");
        std::fs::create_dir_all(&admin_dir).unwrap();
        let target = semver::Version::new(0, 2, 7);
        let archive = deb_fixture(directory.path(), &target.to_string());
        let output = fixture_dpkg(&root)
            .arg("--install")
            .arg(&archive)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            installed_package_status(&admin_dir).unwrap(),
            format!("installed\t{target}\n")
        );

        // apt has already installed the target, so the helper is from that version.
        let unexpected_dpkg = || Command::new(directory.path().join("must-not-run-dpkg"));
        install_verified_deb(&archive, &target, &target, &admin_dir, unexpected_dpkg()).unwrap();

        let newer = semver::Version::new(0, 2, 8);
        assert!(matches!(
            install_verified_deb(&archive, &newer, &target, &admin_dir, unexpected_dpkg())
                .unwrap_err(),
            InstallError::Other(message) if message.contains("menurunkan versi")
        ));
    }
}
