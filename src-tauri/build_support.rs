use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read},
    path::Path,
    process::Command,
};

pub fn verify_whisper_runtime(directory: &Path, pin: &Value, windows: bool) -> io::Result<()> {
    let invalid = || io::Error::other("Invalid pinned Whisper runtime inventory");
    if !fs::symlink_metadata(directory)?.is_dir() {
        return Err(invalid());
    }
    let receipt;
    let (files, sidecars) = if windows {
        (
            pin["windowsCpuFiles"].as_object().ok_or_else(invalid)?,
            pin["windowsCpuRedistributable"]
                .as_array()
                .ok_or_else(invalid)?
                .as_slice(),
        )
    } else {
        let mut raw = Vec::new();
        open_regular(&directory.join(".whisper-pin"))?
            .take(16_385)
            .read_to_end(&mut raw)?;
        if raw.len() > 16_384 {
            return Err(invalid());
        }
        receipt = serde_json::from_slice::<Value>(&raw)?;
        if receipt["revision"].as_str() != pin["unixSourceRevision"].as_str() {
            return Err(invalid());
        }
        (receipt["files"].as_object().ok_or_else(invalid)?, &[][..])
    };
    let engine = if windows {
        "whisper-cli.exe"
    } else {
        "whisper-cli"
    };
    if !files.contains_key(engine) {
        return Err(invalid());
    }
    let sidecars = sidecars
        .iter()
        .map(|value| value.as_str().ok_or_else(invalid))
        .collect::<io::Result<Vec<_>>>()?;
    let expected = files
        .keys()
        .map(String::as_str)
        .chain(sidecars.iter().copied())
        .collect::<BTreeSet<_>>();
    let mut actual = BTreeSet::new();
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name().into_string().map_err(|_| invalid())?;
        if name == ".gitkeep" || (!windows && name == ".whisper-pin") {
            continue;
        }
        actual.insert(name);
    }
    if actual.iter().map(String::as_str).collect::<BTreeSet<_>>() != expected {
        return Err(invalid());
    }
    let canonical_directory = fs::canonicalize(directory)?;
    for (name, digest) in files {
        let mut path = directory.join(name);
        if !windows && fs::symlink_metadata(&path)?.is_symlink() {
            path = fs::canonicalize(path)?;
            if path.parent() != Some(&canonical_directory) {
                return Err(invalid());
            }
        }
        verify_digest(&path, digest.as_str().ok_or_else(invalid)?)?;
    }
    for name in sidecars {
        open_regular(&directory.join(name))?;
    }
    if windows {
        // Reuse the PE and Authenticode checks used by setup and Tauri bundling.
        let verifier =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/runtime-integrity.mjs");
        let output = Command::new("node")
            .arg(verifier)
            .arg("verify-cpu-redistributable")
            // Windows PowerShell's file provider needs a drive or UNC path.
            .arg(std::path::absolute(directory)?)
            .output()
            .map_err(|error| {
                io::Error::other(format!("Could not run runtime verifier: {error}"))
            })?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "Windows CPU redistributable verification failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim(),
            )));
        }
    }
    Ok(())
}

fn open_regular(path: &Path) -> io::Result<File> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("Runtime path is a reparse point"));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other("Runtime path is not a regular file"));
    }
    File::open(path)
}

pub fn verify_runtime_receipt(
    binary: &Path,
    receipt: &Path,
    version: &str,
    profile: &str,
) -> io::Result<()> {
    let mut raw = String::new();
    open_regular(receipt)?.take(129).read_to_string(&mut raw)?;
    let mut fields = raw.split_whitespace();
    let invalid = || std::io::Error::other("Runtime build pin is invalid");
    if raw.len() > 128 || fields.next() != Some(version) {
        return Err(invalid());
    }
    let digest = fields.next().ok_or_else(invalid)?;
    if fields.next() != Some(profile)
        || fields.next().is_some()
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid());
    }
    verify_digest(binary, digest)
}

pub fn verify_digest(path: &Path, expected: &str) -> std::io::Result<()> {
    let mut file = open_regular(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > 128 * 1024 * 1024 {
        return Err(std::io::Error::other("Invalid downloader file/size"));
    }
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > 128 * 1024 * 1024 {
            return Err(std::io::Error::other("Downloader grew beyond limit"));
        }
        hash.update(&buffer[..count]);
    }
    if total != metadata.len() || format!("{:x}", hash.finalize()) != expected {
        return Err(std::io::Error::other("Pinned downloader checksum mismatch"));
    }
    Ok(())
}
