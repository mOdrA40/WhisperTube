#[path = "../build_support.rs"]
mod build_support;

#[test]
fn native_release_checks_the_whisper_revision_inventory_and_bytes() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("whisper-cli");
    let receipt = root.path().join(".whisper-pin");
    let bytes = b"approved Whisper fixture";
    let pin = serde_json::json!({"unixSourceRevision": "current"});
    let record = |revision| {
        serde_json::json!({
            "revision": revision,
            "files": {"whisper-cli": format!("{:x}", Sha256::digest(bytes))}
        })
        .to_string()
    };
    std::fs::write(&executable, bytes).unwrap();
    std::fs::write(&receipt, record("old")).unwrap();
    assert!(build_support::verify_whisper_runtime(root.path(), &pin, false).is_err());
    std::fs::write(&receipt, record("current")).unwrap();
    build_support::verify_whisper_runtime(root.path(), &pin, false).unwrap();
    let extra = root.path().join("untracked-library");
    std::fs::write(&extra, bytes).unwrap();
    assert!(build_support::verify_whisper_runtime(root.path(), &pin, false).is_err());
    std::fs::remove_file(extra).unwrap();
    std::fs::write(&executable, b"modified").unwrap();
    assert!(build_support::verify_whisper_runtime(root.path(), &pin, false).is_err());
}

#[cfg(windows)]
#[test]
fn native_release_rejects_invalid_and_unsigned_windows_redistributables() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let executable = b"approved Whisper fixture";
    std::fs::write(root.path().join("whisper-cli.exe"), executable).unwrap();
    let mut pin: serde_json::Value =
        serde_json::from_str(include_str!("../runtime-pins.json")).unwrap();
    let pin = &mut pin["whisper"];
    pin["windowsCpuFiles"] = serde_json::json!({
        "whisper-cli.exe": format!("{:x}", Sha256::digest(executable))
    });
    let directory = root.path();
    let sidecars = pin["windowsCpuRedistributable"].as_array().unwrap();
    for name in sidecars {
        std::fs::write(directory.join(name.as_str().unwrap()), b"not a DLL").unwrap();
    }
    let verify = || build_support::verify_whisper_runtime(directory, pin, true);
    let error = verify().unwrap_err();
    assert!(error.to_string().contains("DLL Windows x64"), "{error}");

    // A PE-shaped fixture passes header checks while remaining unsigned.
    let mut unsigned = [0; 512];
    unsigned[..2].copy_from_slice(b"MZ");
    unsigned[60..64].copy_from_slice(&128u32.to_le_bytes());
    unsigned[128..132].copy_from_slice(b"PE\0\0");
    unsigned[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
    unsigned[150..152].copy_from_slice(&0x2000u16.to_le_bytes());
    unsigned[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
    for name in sidecars {
        std::fs::write(directory.join(name.as_str().unwrap()), unsigned).unwrap();
    }
    let error = verify().unwrap_err();
    assert!(
        error.to_string().contains("Tanda tangan Microsoft"),
        "{error}"
    );
}

#[test]
fn unix_ffmpeg_build_receipt_requires_the_platform_profile_and_matching_binary() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let executable = root.path().join("ffmpeg");
    let receipt = root.path().join(".ffmpeg-pin");
    let bytes = b"verified FFmpeg fixture";
    let digest = format!("{:x}", Sha256::digest(bytes));
    std::fs::write(&executable, bytes).unwrap();
    let verify =
        |profile| build_support::verify_runtime_receipt(&executable, &receipt, "9.0.2", profile);
    std::fs::write(&receipt, format!("9.0.1 {digest} https-mp3")).unwrap();
    assert!(verify("https-mp3").is_err());
    std::fs::write(&receipt, format!("9.0.2 {digest}")).unwrap();
    assert!(verify("https-mp3").is_err());
    std::fs::write(&receipt, format!("9.0.2 {digest} https")).unwrap();
    assert!(verify("https-mp3").is_err());
    std::fs::write(&receipt, format!("9.0.2 {digest} https-mp3")).unwrap();
    verify("https-mp3").unwrap();
    assert!(verify("https-tls13-mp3").is_err());
    std::fs::write(&receipt, format!("9.0.2 {digest} https-tls13-mp3")).unwrap();
    verify("https-tls13-mp3").unwrap();
    std::fs::write(&executable, b"changed FFmpeg fixture").unwrap();
    assert!(verify("https-tls13-mp3").is_err());
}

#[test]
fn native_build_rejects_old_or_modified_downloader_without_running_it() {
    use sha2::{Digest, Sha256};
    let root = std::env::temp_dir().join(format!("native-runtime-pin-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("yt-dlp");
    let fixture = b"approved executable fixture; never execute";
    let expected = format!("{:x}", Sha256::digest(fixture));
    std::fs::write(&path, fixture).unwrap();
    build_support::verify_digest(&path, &expected).unwrap();
    for bytes in [
        &b"outdated executable"[..],
        &b"changed executable"[..],
        &b""[..],
    ] {
        std::fs::write(&path, bytes).unwrap();
        assert!(build_support::verify_digest(&path, &expected).is_err());
    }
    assert!(build_support::verify_digest(&root, &expected).is_err());
    assert!(build_support::verify_digest(&root.join("absent"), &expected).is_err());
    assert_eq!(
        std::fs::canonicalize(&root).unwrap().parent(),
        Some(
            std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .as_path()
        )
    );
    std::fs::remove_dir_all(root).unwrap();
}
