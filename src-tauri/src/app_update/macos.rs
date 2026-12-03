//! Shared installations run the privileged updater from a private root staging directory.

use sha2::{Digest, Sha256};
use std::{
    ffi::{c_void, CString, OsStr},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const APPS: &str = "/Applications";
const BUNDLE: &str = "/Applications/WhisperTube.app";
const EXECUTABLE: &str = "/Applications/WhisperTube.app/Contents/MacOS/whispertube";
const INFO_PLIST: &str = "/Applications/WhisperTube.app/Contents/Info.plist";
const INPUT_DIRECTORY: &str = "/private/tmp";
const PACKAGE_PREFIX: &str = "whispertube-signed-update-";
const ROOT_STAGING_PREFIX: &str = "whispertube-root-update.";
const INSTALL_FLAG: &str = "--install-whispertube-macos-update";
const MACOS_ADMIN_GROUP: libc::gid_t = 80;
const ROOT_BOOTSTRAP: &str = include_str!("macos-install.sh");
const AUTHORIZATION: &str = r#"on run argv
    if (count of argv) is not 9 then error "Invalid updater arguments"
    set commandText to "/usr/bin/env -i PATH=/usr/bin:/bin"
    repeat with arg in argv
        set commandText to commandText & " " & quoted form of (contents of arg)
    end repeat
    try
        do shell script commandText with administrator privileges
        return "installed"
    on error errorText number errorCode
        if errorCode is -128 then return "cancelled"
        error errorText number errorCode
    end try
end run"#;

// Darwin extended ACLs can grant rights even when the UNIX mode is read-only.
unsafe extern "C" {
    fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut c_void;
    fn acl_get_entry(acl: *mut c_void, id: libc::c_int, entry: *mut *mut c_void) -> libc::c_int;
    fn acl_get_tag_type(entry: *mut c_void, tag: *mut libc::c_int) -> libc::c_int;
    fn acl_get_permset(entry: *mut c_void, permissions: *mut *mut c_void) -> libc::c_int;
    fn acl_get_perm_np(permissions: *mut c_void, permission: libc::c_uint) -> libc::c_int;
    fn acl_free(acl: *mut c_void) -> libc::c_int;
    fn mbr_uid_to_uuid(uid: libc::uid_t, uuid: *mut u8) -> libc::c_int;
    fn mbr_gid_to_uuid(gid: libc::gid_t, uuid: *mut u8) -> libc::c_int;
    fn mbr_check_membership(
        user: *const u8,
        group: *const u8,
        member: *mut libc::c_int,
    ) -> libc::c_int;
}

fn acl_allows_mutation(path: &Path) -> io::Result<bool> {
    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    const ACL_FIRST_ENTRY: libc::c_int = 0;
    const ACL_NEXT_ENTRY: libc::c_int = -1;
    const ACL_EXTENDED_ALLOW: libc::c_int = 1;
    const ACL_EXTENDED_DENY: libc::c_int = 2;
    // Write data, delete, append, delete child, write attributes/extended
    // attributes/security, and change owner. Directory aliases use the same bits.
    const MODIFY_PERMISSIONS: [libc::c_uint; 8] = [2, 4, 5, 6, 8, 10, 12, 13];

    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: path is a live NUL-terminated string; ACL handles are released exactly once.
    unsafe {
        let acl = acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED);
        if acl.is_null() {
            let error = io::Error::last_os_error();
            return if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOATTR)) {
                Ok(false)
            } else {
                Err(error)
            };
        }
        let result = (|| {
            let mut entry = std::ptr::null_mut();
            let mut index = ACL_FIRST_ENTRY;
            loop {
                if acl_get_entry(acl, index, &mut entry) != 0 {
                    let error = io::Error::last_os_error();
                    return if error.raw_os_error() == Some(libc::EINVAL) {
                        Ok(false)
                    } else {
                        Err(error)
                    };
                }
                index = ACL_NEXT_ENTRY;
                let mut tag = 0;
                if acl_get_tag_type(entry, &mut tag) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if tag == ACL_EXTENDED_DENY {
                    continue;
                }
                if tag != ACL_EXTENDED_ALLOW {
                    return Err(io::Error::other("Jenis ACL macOS tidak dikenali."));
                }
                let mut permissions = std::ptr::null_mut();
                if acl_get_permset(entry, &mut permissions) != 0 {
                    return Err(io::Error::last_os_error());
                }
                for bit in MODIFY_PERMISSIONS {
                    match acl_get_perm_np(permissions, 1 << bit) {
                        0 => {}
                        1 => return Ok(true),
                        _ => return Err(io::Error::last_os_error()),
                    }
                }
            }
        })();
        acl_free(acl);
        result
    }
}

fn has_root_only_write_access(uid: u32, mode: u32) -> bool {
    has_trusted_owner_write_access(0, uid, mode)
}

fn has_trusted_owner_write_access(bundle_owner: u32, uid: u32, mode: u32) -> bool {
    (uid == 0 || uid == bundle_owner) && mode & 0o022 == 0
}

fn applications_mode_is_supported(uid: u32, gid: u32, mode: u32) -> bool {
    uid == 0 && mode & 0o002 == 0 && (mode & 0o020 == 0 || gid == MACOS_ADMIN_GROUP)
}

fn require_protected_path(path: &Path, directory: bool) -> Result<fs::Metadata, String> {
    require_owned_path(path, directory, 0)
}

fn require_owned_path(path: &Path, directory: bool, owner: u32) -> Result<fs::Metadata, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("Gagal memeriksa lokasi sistem {}: {error}", path.display()))?;
    let valid_type = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !valid_type
        || !has_trusted_owner_write_access(owner, metadata.uid(), metadata.mode())
        || mutable_acl(path)?
    {
        return Err(format!("Lokasi updater macOS tidak dilindungi: {}. Gunakan DMG resmi untuk memasang pembaruan.", path.display()));
    }
    Ok(metadata)
}

fn mutable_acl(path: &Path) -> Result<bool, String> {
    acl_allows_mutation(path).map_err(|error| {
        format!(
            "Gagal memeriksa ACL lokasi sistem {}: {error}",
            path.display()
        )
    })
}

fn is_administrator(uid: libc::uid_t) -> io::Result<bool> {
    let mut user = [0u8; 16];
    let mut group = [0u8; 16];
    let mut member = 0;
    fn check(status: libc::c_int) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status))
        }
    }
    // SAFETY: the membership APIs use 16-byte UUIDs and a writable int for the result.
    unsafe {
        check(mbr_uid_to_uuid(uid, user.as_mut_ptr()))?;
        check(mbr_gid_to_uuid(MACOS_ADMIN_GROUP, group.as_mut_ptr()))?;
        check(mbr_check_membership(
            user.as_ptr(),
            group.as_ptr(),
            &mut member,
        ))?;
    }
    Ok(member == 1)
}

fn require_shared_installation() -> Result<(fs::Metadata, u32), String> {
    require_protected_path(Path::new("/"), true)?;
    let applications = Path::new(APPS);
    let metadata = fs::symlink_metadata(applications)
        .map_err(|error| format!("Gagal memeriksa direktori Applications: {error}"))?;
    if !metadata.is_dir()
        || !applications_mode_is_supported(metadata.uid(), metadata.gid(), metadata.mode())
        || mutable_acl(applications)?
    {
        return Err(
            "Izin direktori Applications tidak didukung updater macOS. Gunakan DMG resmi.".into(),
        );
    }
    let bundle = Path::new(BUNDLE);
    let owner = fs::symlink_metadata(bundle)
        .map_err(|error| format!("Gagal memeriksa bundle macOS: {error}"))?
        .uid();
    if owner != 0
        && !is_administrator(owner)
            .map_err(|error| format!("Gagal memeriksa pemilik bundle macOS: {error}"))?
    {
        return Err("Bundle bersama macOS harus dimiliki root atau anggota grup admin.".into());
    }
    require_owned_path(bundle, true, owner)?;
    for directory in [
        "/Applications/WhisperTube.app/Contents",
        "/Applications/WhisperTube.app/Contents/MacOS",
    ] {
        require_owned_path(Path::new(directory), true, owner)?;
    }
    let executable = require_owned_path(Path::new(EXECUTABLE), false, owner)?;
    require_owned_path(Path::new(INFO_PLIST), false, owner)?;
    if executable.mode() & 0o111 == 0 {
        return Err("Biner sistem updater macOS tidak dapat dijalankan.".into());
    }
    Ok((metadata, owner))
}

fn should_authorize(
    executable: &Path,
    owner: u32,
    permission_denied: bool,
) -> Result<bool, String> {
    if executable == Path::new(EXECUTABLE) {
        // Keep root ownership even when the caller can rename entries in /Applications.
        // Other owners only need elevation if an in-place update was denied.
        Ok(owner == 0 || permission_denied)
    } else if owner == 0 && executable.starts_with(APPS) {
        Err("Instalasi bersama macOS ini memerlukan pembaruan melalui DMG resmi.".into())
    } else {
        Ok(false)
    }
}

pub(super) fn system_installation_needs_authorization(
    permission_denied: bool,
) -> Result<bool, String> {
    let path = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| format!("Gagal menemukan instalasi macOS: {error}"))?;
    if !path.starts_with(APPS) {
        return Ok(false);
    }
    let bundle = path
        .ancestors()
        .nth(3)
        .ok_or("Lokasi bundle macOS tidak valid.")?;
    let bundle_metadata = fs::symlink_metadata(bundle)
        .map_err(|error| format!("Gagal memeriksa bundle macOS: {error}"))?;
    if !should_authorize(&path, bundle_metadata.uid(), permission_denied)? {
        return Ok(false);
    }
    require_shared_installation()?;
    Ok(true)
}

fn require_input_directory() -> Result<(), String> {
    require_protected_path(Path::new("/private"), true)?;
    let directory = fs::symlink_metadata(INPUT_DIRECTORY)
        .map_err(|error| format!("Gagal memeriksa lokasi staging macOS: {error}"))?;
    if !directory.is_dir()
        || directory.uid() != 0
        || directory.mode() & 0o1000 == 0
        || mutable_acl(Path::new(INPUT_DIRECTORY))?
    {
        return Err("Lokasi staging macOS bukan direktori sistem yang aman.".into());
    }
    Ok(())
}

fn generated_name(name: &str, prefix: &str, random_length: usize) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == random_length && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

fn verify_package(bytes: &[u8], version: &str, signature: &str) -> Result<(), String> {
    tauri_plugin_updater::verify_versioned_update(
        bytes,
        signature,
        &super::privileged_public_key()?,
        version,
    )
    .map_err(|_| "Tanda tangan atau versi paket pembaruan macOS tidak valid.".into())
}

pub(super) fn request_install(bytes: &[u8], version: &str, signature: &str) -> Result<(), String> {
    verify_package(bytes, version, signature)?;
    require_input_directory()?;
    let mut staged = tempfile::Builder::new()
        .prefix(PACKAGE_PREFIX)
        .rand_bytes(24)
        .tempfile_in(INPUT_DIRECTORY)
        .map_err(|error| format!("Gagal membuat staging pembaruan macOS: {error}"))?;
    staged
        .write_all(bytes)
        .map_err(|error| format!("Gagal menyiapkan paket macOS: {error}"))?;
    let staged = staged.into_temp_path();
    let name = staged
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or("Nama staging macOS tidak valid.")?;
    // Bind the verified package to the authorization before the root launcher
    // reads the file.
    let digest = format!("{:x}", Sha256::digest(bytes));
    let capture_limit = (bytes.len() + 1).to_string();
    let result = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            AUTHORIZATION,
            "--",
            "/bin/sh",
            "-c",
            ROOT_BOOTSTRAP,
            "whispertube-updater",
            name,
            &digest,
            version,
            signature,
            &capture_limit,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("Gagal membuka otorisasi pembaruan macOS: {error}"))?;
    if result.status.success() {
        match String::from_utf8_lossy(&result.stdout).trim() {
            "installed" => return Ok(()),
            "cancelled" => return Err("Pembaruan dibatalkan.".into()),
            _ => {}
        }
    }
    Err(format!(
        "Installer pembaruan macOS gagal ({}). {}",
        result.status,
        String::from_utf8_lossy(&result.stderr).trim()
    ))
}

fn lock_installation() -> Result<File, String> {
    for directory in ["/private/var", "/private/var/db"] {
        require_protected_path(Path::new(directory), true)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open("/private/var/db/.whispertube-update.lock")
        .map_err(|error| format!("Gagal mengunci pembaruan macOS: {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("Gagal memeriksa kunci updater: {error}"))?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err("Kunci updater macOS tidak tepercaya.".into());
    }
    // SAFETY: file owns a valid descriptor for the lock lifetime.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("Pembaruan macOS lain sedang berjalan atau kunci tidak tersedia.".into());
    }
    Ok(file)
}

fn installed_version(staging: &Path, owner: u32) -> Result<semver::Version, String> {
    const MAX_INFO_PLIST_BYTES: u64 = 1024 * 1024;
    let installed = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(INFO_PLIST)
        .map_err(|error| format!("Gagal membuka Info.plist terpasang: {error}"))?;
    let metadata = installed
        .metadata()
        .map_err(|error| format!("Gagal memeriksa Info.plist terpasang: {error}"))?;
    if !metadata.is_file()
        || !has_trusted_owner_write_access(owner, metadata.uid(), metadata.mode())
    {
        return Err("Info.plist terpasang tidak dilindungi.".into());
    }
    // The parent Applications directory allows admin renames. The parser
    // sees a bounded copy of the opened file in the protected staging directory.
    let mut info = tempfile::NamedTempFile::new_in(staging)
        .map_err(|error| format!("Gagal membuat staging Info.plist: {error}"))?;
    let size = io::copy(&mut installed.take(MAX_INFO_PLIST_BYTES + 1), &mut info)
        .map_err(|error| format!("Gagal menyalin Info.plist terpasang: {error}"))?;
    if size > MAX_INFO_PLIST_BYTES {
        return Err("Info.plist terpasang melebihi batas ukuran.".into());
    }
    let result = Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", "Print :CFBundleShortVersionString"])
        .arg(info.path())
        .output()
        .map_err(|error| format!("Gagal membaca versi bundle terpasang: {error}"))?;
    if !result.status.success() {
        return Err("Versi bundle macOS terpasang tidak tersedia.".into());
    }
    semver::Version::parse(String::from_utf8_lossy(&result.stdout).trim())
        .map_err(|_| "Versi bundle macOS terpasang tidak valid.".into())
}

fn root_staging_directory() -> Result<PathBuf, String> {
    let executable = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| format!("Gagal menemukan biner updater macOS: {error}"))?;
    let staging = executable
        .parent()
        .ok_or("Lokasi staging root tidak tersedia.")?;
    if executable.file_name() != Some(OsStr::new("helper"))
        || staging.parent() != Some(Path::new(INPUT_DIRECTORY))
        || !staging
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| generated_name(name, ROOT_STAGING_PREFIX, 8))
    {
        return Err("Installer pembaruan macOS harus berjalan dari staging root.".into());
    }
    let directory = require_protected_path(staging, true)?;
    if directory.mode() & 0o077 != 0 {
        return Err("Direktori staging updater macOS tidak privat.".into());
    }
    require_protected_path(&executable, false)?;
    Ok(staging.to_path_buf())
}

fn install_as_root(version: &str, signature: &str) -> Result<(), String> {
    // SAFETY: geteuid reads the current process credentials and requires no pointers.
    if unsafe { libc::geteuid() } != 0 {
        return Err("Installer pembaruan macOS memerlukan otorisasi administrator.".into());
    }
    require_input_directory()?;
    let staging = root_staging_directory()?;
    let staged_package = staging.join("package");
    require_protected_path(&staged_package, false)?;
    let package = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(staged_package)
        .map_err(|error| format!("Gagal membuka input pembaruan macOS: {error}"))?;
    let metadata = package
        .metadata()
        .map_err(|error| format!("Gagal memeriksa input pembaruan macOS: {error}"))?;
    if metadata.len() == 0 || metadata.len() > super::MAX_UPDATE_BYTES {
        return Err("File input pembaruan macOS tidak valid.".into());
    }
    // SAFETY: the root launcher wrote this new file in private staging, closed
    // the writer and ran the helper without exposing the file to the caller.
    let bytes = unsafe { memmap2::MmapOptions::new().map(&package) }
        .map_err(|error| format!("Gagal memetakan paket pembaruan macOS: {error}"))?;
    verify_package(&bytes, version, signature)?;

    let _lock = lock_installation()?;
    let (applications, owner) = require_shared_installation()?;
    let advertised =
        semver::Version::parse(version).map_err(|_| "Versi paket pembaruan macOS tidak valid.")?;
    if advertised <= installed_version(&staging, owner)? {
        return Err("Pembaruan harus lebih baru dari versi terpasang.".into());
    }
    // Keep install and backup staging out of group-writable Applications.
    // Sticky /private/tmp protects root staging from unprivileged renames.
    let install_staging = if has_root_only_write_access(applications.uid(), applications.mode()) {
        APPS
    } else {
        INPUT_DIRECTORY
    };
    tauri_plugin_updater::install_macos_bundle(
        &bytes,
        Path::new(BUNDLE),
        Some(Path::new(install_staging)),
    )
    .map_err(|error| format!("Gagal memasang bundle pembaruan macOS: {error}"))
}

pub fn run_privileged_installer() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(INSTALL_FLAG)) {
        return None;
    }
    let arguments = args.take(3).collect::<Vec<_>>();
    let result = (|| {
        let [version, signature] = arguments.as_slice() else {
            return Err("Argumen installer pembaruan macOS tidak lengkap.".into());
        };
        let text = |value: &OsStr| {
            value
                .to_str()
                .map(str::to_owned)
                .ok_or("Argumen installer macOS tidak valid.")
        };
        let version = text(version)?;
        let signature = text(signature)?;
        if version.len() > 128 || signature.len() > 16_384 {
            return Err("Argumen installer pembaruan macOS melebihi batas.".into());
        }
        install_as_root(&version, &signature)
    })();
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("WhisperTube: {error}");
            1
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_applications_allows_admin_write_access_but_requires_private_helper_permissions() {
        assert!(applications_mode_is_supported(0, 0, 0o755));
        assert!(applications_mode_is_supported(0, 80, 0o775));
        assert!(!applications_mode_is_supported(0, 20, 0o775));
        assert!(!applications_mode_is_supported(0, 80, 0o777));
        assert!(!applications_mode_is_supported(501, 80, 0o775));
        assert!(has_root_only_write_access(0, 0o755));
        assert!(has_root_only_write_access(0, 0o700));
        assert!(!has_root_only_write_access(0, 0o775));
        assert!(!has_root_only_write_access(0, 0o757));
        assert!(!has_root_only_write_access(501, 0o755));
    }

    #[test]
    fn admin_owned_system_bundle_authorizes_after_permission_denied() {
        let executable = Path::new(EXECUTABLE);
        assert!(!should_authorize(executable, 501, false).unwrap());
        assert!(should_authorize(executable, 501, true).unwrap());
        assert!(should_authorize(executable, 0, false).unwrap());

        let renamed = Path::new("/Applications/Other.app/Contents/MacOS/whispertube");
        assert!(!should_authorize(renamed, 501, true).unwrap());
        assert!(should_authorize(renamed, 0, false).is_err());
        let personal =
            Path::new("/Users/example/Applications/WhisperTube.app/Contents/MacOS/whispertube");
        assert!(!should_authorize(personal, 501, true).unwrap());
    }

    #[test]
    fn shared_bundle_files_require_trusted_ownership_and_private_write_access() {
        let admin_owner = 501;
        assert!(has_trusted_owner_write_access(
            admin_owner,
            admin_owner,
            0o755
        ));
        assert!(has_trusted_owner_write_access(admin_owner, 0, 0o644));
        assert!(!has_trusted_owner_write_access(admin_owner, 502, 0o644));
        assert!(!has_trusted_owner_write_access(
            admin_owner,
            admin_owner,
            0o775
        ));
        assert!(!has_trusted_owner_write_access(
            admin_owner,
            admin_owner,
            0o757
        ));
    }

    #[test]
    fn root_staging_name_is_a_single_generated_component() {
        assert!(generated_name(
            "whispertube-root-update.abcd1234",
            ROOT_STAGING_PREFIX,
            8
        ));
        assert!(!generated_name("unrelated", ROOT_STAGING_PREFIX, 8));
        assert!(!generated_name(
            "whispertube-root-update.abcd123/",
            ROOT_STAGING_PREFIX,
            8
        ));
    }

    #[test]
    fn authorization_script_preserves_arguments_without_requesting_elevation() {
        let script = AUTHORIZATION.replace(
            "do shell script commandText with administrator privileges\n        return \"installed\"",
            "return do shell script commandText",
        );
        let arguments = [
            "space here",
            "single'quote",
            "double\"quote",
            "back\\slash",
            "",
            "plain",
            "last",
        ];
        let result = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                &script,
                "--",
                "/usr/bin/printf",
                "%s|%s|%s|%s|%s|%s|%s",
            ])
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim_end(),
            arguments.join("|")
        );
    }

    #[test]
    fn bootstrap_runs_only_the_helper_from_the_approved_package() {
        use flate2::{write::GzEncoder, Compression};

        let directory = tempfile::tempdir().unwrap();
        let script = ROOT_BOOTSTRAP.replace(
            "input_root=/private/tmp",
            "input_root=\"$WHISPERTUBE_TEST_INPUT_ROOT\"",
        );
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let executable = b"#!/bin/sh\nprintf '%s\\n' \"$@\"\n";
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o755);
        header.set_size(executable.len() as u64);
        archive
            .append_data(
                &mut header,
                "WhisperTube.app/Contents/MacOS/whispertube",
                &executable[..],
            )
            .unwrap();
        let package = archive.into_inner().unwrap().finish().unwrap();
        let digest = format!("{:x}", Sha256::digest(&package));
        let token = format!("{PACKAGE_PREFIX}{}", "a0".repeat(12));
        let input = directory.path().join(&token);
        let limit = (package.len() + 1).to_string();
        let run = || {
            Command::new("/bin/sh")
                .args([
                    "-c",
                    &script,
                    "whispertube-updater",
                    &token,
                    &digest,
                    "2.0.0",
                    "signature",
                    &limit,
                ])
                .env("WHISPERTUBE_TEST_INPUT_ROOT", directory.path())
                .output()
                .unwrap()
        };
        fs::write(&input, &package).unwrap();
        let accepted = run();
        assert!(
            accepted.status.success(),
            "{}",
            String::from_utf8_lossy(&accepted.stderr)
        );
        assert_eq!(
            accepted.stdout,
            b"--install-whispertube-macos-update\n2.0.0\nsignature\n"
        );

        let mut altered = package.clone();
        altered.push(b'!');
        fs::write(&input, altered).unwrap();
        let rejected = run();
        assert!(!rejected.status.success());
        assert!(rejected.stdout.is_empty());
        fs::remove_file(&input).unwrap();

        let symlink_target = directory.path().join("original");
        fs::write(&symlink_target, &package).unwrap();
        std::os::unix::fs::symlink(&symlink_target, &input).unwrap();
        let rejected_link = run();
        assert!(!rejected_link.status.success());
        assert!(rejected_link.stdout.is_empty());
        assert_eq!(fs::read(&symlink_target).unwrap(), package);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn darwin_acl_check_distinguishes_read_access_from_write_access() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        assert!(!acl_allows_mutation(fixture.path()).unwrap());
        for (permission, allows_mutation) in [("read", false), ("write", true)] {
            let status = Command::new("/bin/chmod")
                .args(["+a", &format!("everyone allow {permission}")])
                .arg(fixture.path())
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(
                acl_allows_mutation(fixture.path()).unwrap(),
                allows_mutation
            );
        }
    }
}
