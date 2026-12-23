//! Standalone maintenance tool. Compile with rustc outside the target tree.
use std::env;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind};
use std::path::Path;

const MIB: u64 = 1024 * 1024;
const CACHES: [&str; 4] = ["incremental", "build", "deps", ".fingerprint"];

fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    let meta = match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    #[cfg(windows)]
    let linked = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    };
    #[cfg(not(windows))]
    let linked = meta.is_symlink();
    if linked {
        return Err(io::Error::other(format!(
            "Tautan ditolak: {}",
            path.display()
        )));
    }
    Ok(Some(meta))
}

fn size(dir: &Path) -> io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if let Some(meta) = metadata(&path)? {
            bytes += if meta.is_dir() {
                size(&path)?
            } else {
                meta.len()
            };
        }
    }
    Ok(bytes)
}

fn clean(profile: &str, limit: u64) -> io::Result<()> {
    let mut base = env::current_dir()?;
    for part in ["src-tauri", "target", profile] {
        base.push(part);
        match metadata(&base)? {
            None => return Ok(()),
            Some(meta) if meta.is_dir() => (),
            _ => return Err(io::Error::other("Direktori Cargo tidak valid")),
        }
    }
    // Older Cargo versions use .cargo-lock. Keep all locks until removal finishes.
    let mut locks = Vec::new();
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let path = base.join(name);
        if metadata(&path)?.is_some_and(|m| !m.is_file()) {
            return Err(io::Error::other("File kunci Cargo tidak valid"));
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()
            .map_err(|err| io::Error::other(format!("Cache {profile} terkunci: {err}")))?;
        locks.push(file);
    }

    // Complete the safety checks before deleting anything. Never remove the profile
    // directory itself, its app binaries, runtime, bundle, symbols or lock files.
    let mut dirs = Vec::new();
    let mut bytes = 0;
    for name in CACHES {
        let path = base.join(name);
        if let Some(meta) = metadata(&path)? {
            if !meta.is_dir() {
                return Err(io::Error::other(format!(
                    "Cache tidak valid: {}",
                    path.display()
                )));
            }
            bytes += size(&path)?;
            dirs.push(path);
        }
    }
    if bytes > limit || limit == 0 {
        for dir in dirs {
            fs::remove_dir_all(dir)?;
        }
        println!("Cache {profile} dibersihkan ({} MiB).", bytes / MIB);
    } else {
        println!("Cache {profile}: {} / {} MiB.", bytes / MIB, limit / MIB);
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mode = env::args().nth(1).unwrap_or_default();
    if mode == "all" || mode == "release" {
        clean("release", 0)?;
    } else if mode != "dev" {
        return Err(io::Error::other("Mode pembersihan tidak valid"));
    }
    let limit = if mode == "all" {
        0
    } else {
        let value = env::var_os("WHISPERTUBE_DEV_CACHE_MB").unwrap_or_else(|| "2048".into());
        value
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
            .and_then(|n| n.checked_mul(MIB))
            .ok_or_else(|| {
                io::Error::other("WHISPERTUBE_DEV_CACHE_MB harus berupa bilangan bulat nonnegatif")
            })?
    };
    clean("debug", limit)
}
