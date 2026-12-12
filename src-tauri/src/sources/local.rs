use super::*;
use std::io::Read;

pub(crate) const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "m4a", "aac", "flac", "ogg", "opus", "wma", "aiff", "aif", "webm", "mp4",
];

pub(crate) fn can_recover_mp3(path: &Path, stderr: &str) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
        && (stderr.contains("Header missing")
            || stderr.contains("Error submitting packet to decoder"))
}

pub(crate) fn configure_decode(command: &mut Command, recovering: bool) {
    if recovering {
        // FFmpeg exits unsuccessfully when more than 1% of decoded frames fail.
        // Keep failures visible; do not use ignore_err or discard all diagnostics.
        command.args(["-max_error_rate", "0.01"]);
    } else {
        command.arg("-xerror");
    }
}

pub(crate) fn add_media_input(command: &mut Command, path: &Path) {
    // Decode self-contained recordings. Playlist, image-sequence and concat
    // demuxers can open additional paths even with the file-only protocol.
    const FORMATS: &str = "aac,ac3,aiff,amr,ape,asf,avi,caf,dts,eac3,flac,flv,loas,matroska,webm,mov,mp4,m4a,3gp,3g2,mj2,mp3,mpeg,mpegts,mpegtsraw,mxf,ogg,rm,tta,w64,wav,wv";
    command
        .args([
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            FORMATS,
            "-i",
        ])
        .arg(path);
}

#[cfg(test)]
pub(crate) fn local_source(path: &Path) -> Result<(PathBuf, String), String> {
    local_source_cancelable(path, &AtomicBool::new(false))
}

// Include file identity in cache/checkpoint keys so replacing a recording at the
// same path cannot silently reuse an older transcript.
#[cfg(test)]
fn local_source_cancelable(
    path: &Path,
    cancelled: &AtomicBool,
) -> Result<(PathBuf, String), String> {
    let (input, source) = prepare_local_source(path, cancelled, false)?;
    Ok((input.original_path, source))
}

pub(crate) struct LocalAudioInput {
    original_path: PathBuf,
    snapshot: Option<(tempfile::TempDir, PathBuf)>,
}

impl LocalAudioInput {
    pub(crate) fn decode_path(&self) -> &Path {
        self.snapshot
            .as_ref()
            .map_or(&self.original_path, |(_, path)| path)
    }

    pub(crate) fn verify_after_decode(
        &self,
        source: &str,
        cancelled: &AtomicBool,
    ) -> Result<(), String> {
        if self.snapshot.is_none() {
            local_path_cancelable(source, cancelled)?;
        }
        crate::io_cancel::check(cancelled)
    }
}

fn prepare_local_source(
    path: &Path,
    cancelled: &AtomicBool,
    prefer_snapshot: bool,
) -> Result<(LocalAudioInput, String), String> {
    crate::io_cancel::check(cancelled)?;
    if !path.is_absolute() {
        return Err("Pilih path audio absolut.".into());
    }
    let input_url = Url::from_file_path(path).map_err(|()| "Path audio tidak valid.")?;
    if input_url
        .host_str()
        .is_some_and(|host| !host.is_empty() && host != "localhost")
    {
        return Err("Pilih file audio pada disk lokal.".into());
    }
    let path =
        std::fs::canonicalize(path).map_err(|e| format!("File audio tidak dapat dibuka: {e}"))?;
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if !AUDIO_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()) {
        return Err("Format audio tidak didukung.".into());
    }
    let metadata =
        std::fs::metadata(&path).map_err(|e| format!("Gagal membaca file audio: {e}"))?;
    if !metadata.is_file() {
        return Err("Audio harus berupa file biasa.".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path replaced with a FIFO after the check must not block open.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(&path)
        .map_err(|e| format!("Gagal membuka file audio: {e}"))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("Gagal membaca file audio: {e}"))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > 4 * 1024 * 1024 * 1024 {
        return Err("Audio harus berupa file berisi data dengan ukuran maksimal 4 GiB.".into());
    }
    let modified = metadata
        .modified()
        .map_err(|e| format!("Gagal membaca waktu file audio: {e}"))?
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|e| format!("Waktu file audio tidak valid: {e}"))?;
    let mut url = Url::from_file_path(&path).map_err(|()| "Path audio tidak valid.")?;
    let extension = extension.to_ascii_lowercase();
    let mut input = LocalAudioInput {
        original_path: path,
        snapshot: None,
    };
    let identity = if let Some((directory, snapshot_path, snapshot)) = prefer_snapshot
        .then(|| try_decode_snapshot(&file, &extension))
        .flatten()
    {
        let snapshot_metadata = snapshot
            .metadata()
            .map_err(|e| format!("Gagal membaca snapshot audio: {e}"))?;
        let after = file
            .metadata()
            .map_err(|e| format!("Gagal memeriksa ulang file audio: {e}"))?;
        if snapshot_metadata.len() != metadata.len()
            || after.len() != metadata.len()
            || after.modified().ok() != metadata.modified().ok()
            || crate::runtime_snapshot::file_identity(&file, &after)
                != crate::runtime_snapshot::file_identity(&file, &metadata)
        {
            return Err("File audio berubah saat membuat snapshot. Pilih ulang file audio.".into());
        }
        input.snapshot = Some((directory, snapshot_path));
        source_content_hash(&snapshot, &snapshot_metadata, cancelled)?
    } else {
        source_identity(&file, &metadata, cancelled)?
    };
    url.set_query(Some(&format!(
        "size={}&modified={}&identity={}",
        metadata.len(),
        modified.as_nanos(),
        identity
    )));
    Ok((input, url.into()))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn create_snapshot_directory() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;

    tempfile::Builder::new()
        .prefix(&format!(
            "whispertube-audio-snapshot-{}",
            uuid::Uuid::new_v4()
        ))
        .rand_bytes(0)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

#[cfg(target_os = "linux")]
fn create_snapshot_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn try_decode_snapshot(
    file: &std::fs::File,
    extension: &str,
) -> Option<(tempfile::TempDir, PathBuf, std::fs::File)> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let directory = create_snapshot_directory().ok()?;
        let name = format!("input.{extension}");
        let path = directory.path().join(&name);
        #[cfg(target_os = "linux")]
        {
            let target = create_snapshot_file(&path).ok()?;
            // SAFETY: both descriptors remain open, and FICLONE copies data into a new private file.
            if unsafe { libc::ioctl(target.as_raw_fd(), libc::FICLONE, file.as_raw_fd()) } != 0 {
                return None;
            }
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;

            let target = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(directory.path())
                .ok()?;
            crate::durable::remove_directory_acl(&target).ok()?;
            let name = std::ffi::CString::new(name).ok()?;
            // SAFETY: descriptors and the NUL-terminated relative name remain live.
            if unsafe { libc::fclonefileat(file.as_raw_fd(), target.as_raw_fd(), name.as_ptr(), 0) }
                != 0
            {
                return None;
            }
        }
        let snapshot = std::fs::File::open(&path).ok()?;
        Some((directory, path, snapshot))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (file, extension);
        None
    }
}

fn source_identity(
    file: &std::fs::File,
    metadata: &std::fs::Metadata,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    let (identity, changed) = crate::runtime_snapshot::file_identity(file, metadata);
    if let Some(id) = identity.filter(|_| cfg!(windows)) {
        return Ok(format!(
            "{:x}-{:x}-{:x}-{}-{}",
            id[0], id[1], id[2], changed[0], changed[1]
        ));
    }
    source_content_hash(file, metadata, cancelled)
}

fn source_content_hash(
    file: &std::fs::File,
    metadata: &std::fs::Metadata,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    // Unix ctime can stay unchanged across two writes in the same clock tick.
    let mut input = file.take(metadata.len() + 1);
    let hash = crate::io_cancel::hash_reader(&mut input, cancelled)?;
    let after = file
        .metadata()
        .map_err(|e| format!("Gagal memeriksa ulang file audio: {e}"))?;
    if input.limit() != 1
        || after.modified().ok() != metadata.modified().ok()
        || crate::runtime_snapshot::file_identity(file, &after)
            != crate::runtime_snapshot::file_identity(file, metadata)
    {
        return Err("File audio berubah selama verifikasi. Pilih ulang file audio.".into());
    }
    Ok(hash)
}

#[cfg(test)]
pub(crate) fn local_path(source: &str) -> Result<Option<PathBuf>, String> {
    local_path_cancelable(source, &AtomicBool::new(false))
}

pub(crate) fn local_path_cancelable(
    source: &str,
    cancelled: &AtomicBool,
) -> Result<Option<PathBuf>, String> {
    Ok(verified_local_input(source, cancelled, false)?.map(|input| input.original_path))
}

pub(crate) fn verified_local_input(
    source: &str,
    cancelled: &AtomicBool,
    prefer_snapshot: bool,
) -> Result<Option<LocalAudioInput>, String> {
    crate::io_cancel::check(cancelled)?;
    let Ok(url) = Url::parse(source) else {
        return Ok(None);
    };
    if url.scheme() != "file" {
        return Ok(None);
    }
    if url
        .host_str()
        .is_some_and(|host| !host.is_empty() && host != "localhost")
    {
        return Err("Audio harus berada pada filesystem lokal.".into());
    }
    let path = url.to_file_path().map_err(|()| "Path audio tidak valid.")?;
    let (input, expected) = prepare_local_source(&path, cancelled, prefer_snapshot)?;
    if expected != source {
        return Err("File audio berubah sejak dipilih. Pilih ulang file audio.".into());
    }
    Ok(Some(input))
}

#[cfg(test)]
pub(crate) fn validate_source(source: &str) -> Result<String, String> {
    validate_source_cancelable(source, &AtomicBool::new(false))
}

#[cfg(test)]
pub(crate) fn validate_source_cancelable(
    source: &str,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    if local_path_cancelable(source, cancelled)?.is_some() {
        Ok(source.to_string())
    } else {
        validate_media_url(source)
    }
}

pub(crate) fn inspect(
    app: &AppHandle,
    path: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<VideoMetadata, String> {
    let (input, source) = prepare_local_source(path, cancelled, true)?;
    let cached = match crate::transcription::cached_local_duration(app, &source, cancelled) {
        Ok(cached) => cached,
        Err(error) if crate::io_cancel::is_cancellation_error(&error) => return Err(error),
        Err(error) => {
            eprintln!("WhisperTube local duration cache skipped: {error}");
            None
        }
    };
    let (duration, audio_recovered) = match cached {
        Some(cached) => cached,
        None => {
            let result = super::duration_probe::probe_import_duration(
                &tool_path(app, "ffmpeg")?,
                input.decode_path(),
                active_pid,
                cancelled,
            )?;
            input.verify_after_decode(&source, cancelled)?;
            result
        }
    };
    crate::io_cancel::check(cancelled)?;
    Ok(VideoMetadata {
        audio_recovered,
        id: source.clone(),
        title: input
            .original_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        channel: "Local audio".into(),
        duration,
        thumbnail: None,
        webpage_url: source,
        availability: None,
        source: "Local audio".into(),
    })
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn audio_snapshot_staging_is_created_without_group_or_other_access() {
        use std::os::unix::fs::PermissionsExt;

        let directory = super::create_snapshot_directory().unwrap();
        let mode = directory.path().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);

        #[cfg(target_os = "linux")]
        {
            // Exercise the real destination even on filesystems without FICLONE.
            let file = super::create_snapshot_file(&directory.path().join("input.wav")).unwrap();
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn cloned_audio_stays_identical_after_the_original_is_rewritten() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.wav");
        std::fs::write(&original, b"original audio").unwrap();
        let file = std::fs::File::open(&original).unwrap();
        let Some((_staging, snapshot, _file)) = super::try_decode_snapshot(&file, "wav") else {
            // The production path falls back to full verification on filesystems without clone support.
            return;
        };
        std::fs::write(&original, b"modified audio").unwrap();
        assert_eq!(std::fs::read(snapshot).unwrap(), b"original audio");
    }
    use super::*;

    #[test]
    fn fallback_hash_uses_the_callers_cancellation_token() {
        let path = std::env::temp_dir().join(format!("local-hash-{}.mp3", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"abc").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let metadata = file.metadata().unwrap();
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            source_content_hash(&file, &metadata, &cancelled).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        cancelled.store(true, Ordering::SeqCst);
        assert_eq!(
            source_content_hash(&file, &metadata, &cancelled).unwrap_err(),
            "Proses dibatalkan."
        );
        assert_eq!(
            local_source_cancelable(&path, &cancelled).unwrap_err(),
            "Proses dibatalkan."
        );
        let source = local_source(&path).unwrap().1;
        assert_eq!(
            validate_source_cancelable(&source, &cancelled).unwrap_err(),
            "Proses dibatalkan."
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn recovery_only_applies_to_mp3_decode_failures() {
        assert!(can_recover_mp3(
            Path::new("recording.MP3"),
            "[mp3float] Header missing"
        ));
        assert!(can_recover_mp3(
            Path::new("recording.mp3"),
            "Error submitting packet to decoder: Invalid data"
        ));
        for (path, error) in [
            ("audio.wav", "Header missing"),
            ("audio.mp3", "Permission denied"),
            ("audio.mp3", "No such file or directory"),
            ("audio.mp3", "Invalid argument"),
            ("audio.mp3", "Conversion timed out"),
            ("audio.mp3", "Job dibatalkan."),
        ] {
            assert!(!can_recover_mp3(Path::new(path), error));
        }
    }

    #[test]
    fn local_identity_handles_unicode_spaces_and_invalidates_changed_files() {
        let root = std::env::temp_dir().join(format!("whispertube-local-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("rekaman 日本 #1.MP3");
        std::fs::write(&file, b"test audio").unwrap();
        let (canonical, source) = local_source(&file).unwrap();
        assert_eq!(local_path(&source).unwrap(), Some(canonical));
        assert_eq!(validate_source(&source).unwrap(), source);
        assert!(validate_media_url(&source).is_err());
        std::fs::write(&file, b"replacement recording").unwrap();
        assert!(local_path(&source).unwrap_err().contains("berubah"));
        assert_ne!(local_source(&file).unwrap().1, source);
        std::fs::remove_file(&file).unwrap();
        assert!(local_path(&source).is_err());
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn same_size_and_restored_mtime_do_not_reuse_local_audio() {
        let file =
            std::env::temp_dir().join(format!("local-identity-{}.mp3", uuid::Uuid::new_v4()));
        std::fs::write(&file, b"old audio").unwrap();
        let source = local_source(&file).unwrap().1;
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(&file, b"new audio").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert!(local_path(&source).is_err());
        assert_ne!(local_source(&file).unwrap().1, source);
        std::fs::remove_file(file).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_fifo_without_waiting_for_a_writer() {
        use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

        let path = std::env::temp_dir().join(format!("local-fifo-{}.wav", uuid::Uuid::new_v4()));
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a valid, NUL-terminated path owned for this call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        let source = path.clone();
        let worker = std::thread::spawn(move || {
            sender.send(local_source(&source)).unwrap();
        });
        let result = receiver.recv_timeout(Duration::from_secs(2));
        // Unblock a regressed blocking open before joining, so a failure cannot
        // hang the test suite. No writer exists during the actual assertion.
        let writer = result.is_err().then(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .unwrap()
        });
        worker.join().unwrap();
        drop(writer);
        std::fs::remove_file(path).unwrap();
        assert!(result
            .expect("FIFO validation must not wait for a writer")
            .is_err());
    }

    #[test]
    fn rejects_empty_unsupported_directory_relative_and_remote_sources() {
        let root = std::env::temp_dir().join(format!("whispertube-local-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let empty = root.join("empty.wav");
        let wrong = root.join("playlist.m3u");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(&wrong, b"https://example.test/audio").unwrap();
        assert!(local_source(&empty).is_err());
        assert!(local_source(&wrong).is_err());
        assert!(local_source(&root).is_err());
        assert!(local_source(Path::new("relative.mp3")).is_err());
        assert!(local_path("file://remote.test/audio.mp3").is_err());
        assert!(validate_source("https://youtube.com.evil.test/video").is_err());
        assert!(validate_source("https://www.youtube.com/watch?v=test").is_ok());
        assert_eq!(
            std::fs::read(&wrong).unwrap(),
            b"https://example.test/audio"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
