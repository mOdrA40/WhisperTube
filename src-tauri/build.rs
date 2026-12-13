mod build_support;

fn main() {
    // Direct Cargo/Tauri release builds must not ship a stale cached downloader.
    println!("cargo:rerun-if-changed=runtime-pins.json");
    if std::env::var("PROFILE").as_deref() != Ok("debug") {
        verify_runtime_pins();
    }
    tauri_build::build()
}

fn verify_runtime_pins() {
    use std::path::PathBuf;
    let platform = match std::env::var("CARGO_CFG_TARGET_OS").unwrap().as_str() {
        "windows" => "windows",
        "macos" => "macos",
        "linux" => "linux",
        other => panic!("Unsupported runtime platform: {other}"),
    };
    let pins: serde_json::Value = serde_json::from_str(include_str!("runtime-pins.json")).unwrap();
    let pin = &pins["ytDlp"]["platforms"][platform];
    let root = PathBuf::from("runtime").join(platform);
    if platform == "windows" {
        println!("cargo:rerun-if-changed=../scripts/runtime-integrity.mjs");
    }
    let path = root.join(pin["file"].as_str().unwrap());
    println!("cargo:rerun-if-changed={}", path.display());
    let result = build_support::verify_digest(&path, pin["sha256"].as_str().unwrap());
    assert!(
        result.is_ok(),
        "Pinned yt-dlp checksum failed for {}. Rerun the platform setup before building.",
        path.display()
    );
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let quick_js = &pins["quickJs"]["platforms"][platform][&arch];
    let filename = quick_js["file"]
        .as_str()
        .unwrap_or_else(|| panic!("No pinned QuickJS-NG executable for {platform}/{arch}"));
    let path = root.join(filename);
    println!("cargo:rerun-if-changed={}", path.display());
    let result = if platform == "macos" {
        let receipt = root.join(".quickjs-pin");
        println!("cargo:rerun-if-changed={}", receipt.display());
        let revision = pins["quickJs"]["macosSource"]["revision"].as_str().unwrap();
        let arch = quick_js["arch"].as_str().unwrap();
        let target = quick_js["deploymentTarget"].as_str().unwrap();
        build_support::verify_runtime_receipt(
            &path,
            &receipt,
            revision,
            &format!("macos-{arch}-{target}"),
        )
    } else {
        build_support::verify_digest(&path, quick_js["sha256"].as_str().unwrap())
    };
    result.unwrap_or_else(|error| {
        panic!(
            "Pinned QuickJS-NG verification failed at {}. Rerun the platform setup: {error}",
            path.display()
        );
    });
    let ffmpeg = &pins["ffmpeg"];
    let path = root.join(if platform == "windows" {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    });
    println!("cargo:rerun-if-changed={}", path.display());
    let version = ffmpeg["version"].as_str().unwrap();
    let result = if platform == "windows" {
        build_support::verify_digest(&path, ffmpeg["windowsBinarySha256"].as_str().unwrap())
    } else {
        let receipt = root.join(".ffmpeg-pin");
        println!("cargo:rerun-if-changed={}", receipt.display());
        let profile = ffmpeg["unixReceiptProfiles"][platform].as_str().unwrap();
        build_support::verify_runtime_receipt(&path, &receipt, version, profile)
    };
    assert!(
        result.is_ok(),
        "Pinned FFmpeg verification failed at {}. Rerun the platform setup: {result:?}",
        path.display()
    );
    let backends: &[_] = if platform == "macos" {
        &["cpu", "metal"]
    } else {
        &["cpu"]
    };
    for backend in backends {
        let directory = root.join(backend);
        println!("cargo:rerun-if-changed={}", directory.display());
        build_support::verify_whisper_runtime(&directory, &pins["whisper"], platform == "windows")
            .unwrap_or_else(|error| {
                panic!(
                    "Pinned Whisper runtime failed at {}. Rerun the platform setup: {error}",
                    directory.display()
                )
            });
    }
}
