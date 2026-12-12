use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::AppHandle;

use super::validate_media_duration;

const MAX_PROBE_BYTES: usize = 32 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45);
const QUICK_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const FULL_PROBE_TIMEOUT: Duration = Duration::from_secs(600);
const PROBE_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(30);

struct ProbeDirectory(PathBuf);

impl ProbeDirectory {
    fn new() -> Result<Self, String> {
        let path =
            std::env::temp_dir().join(format!("whispertube-media-probe-{}", uuid::Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&path)
            .map_err(|error| format!("Gagal membuat folder probe media: {error}"))?;
        Ok(Self(path))
    }
}

impl Drop for ProbeDirectory {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("WhisperTube media probe cleanup warning: {error}");
        }
    }
}

#[derive(Default)]
struct DurationProgress {
    micros: Option<u64>,
    completed: bool,
}

impl DurationProgress {
    fn line(&mut self, line: &str) {
        self.completed = line == "progress=end";
        if let Some(value) = line.strip_prefix("out_time_us=") {
            self.micros = value.parse().ok();
        }
    }

    fn duration(self) -> Result<f64, String> {
        // Require the completed stream, never a partial header/timeout sample.
        if !self.completed {
            return Err("Probe audio belum selesai.".into());
        }
        let micros = self
            .micros
            .ok_or("Durasi file media tidak dapat diverifikasi.")?;
        let duration = micros as f64 / 1_000_000.0;
        validate_media_duration(duration, false)
            .map_err(|error| format!("{}{error}", super::SOURCE_DURATION_ERROR_PREFIX))?;
        Ok(duration)
    }
}

struct ProbeInactivity {
    last_advance: Instant,
    highest_micros: u64,
}

impl ProbeInactivity {
    fn observe(&mut self, now: Instant, micros: Option<u64>) {
        if let Some(micros) = micros.filter(|&micros| micros > self.highest_micros) {
            self.highest_micros = micros;
            self.last_advance = now;
        }
    }

    fn expired(&self, now: Instant, limit: Duration) -> bool {
        now.duration_since(self.last_advance) >= limit
    }
}

fn run_audio_probe(
    command: &mut Command,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
    timeout: Duration,
    inactivity_timeout: Duration,
) -> Result<(std::process::ExitStatus, String, DurationProgress), String> {
    use crate::process::{ActiveProcessGuard, OutputEvent, OutputLines, OutputStream};

    let mut lines = OutputLines::default();
    let mut progress = DurationProgress::default();
    let mut stderr = Vec::new();
    let mut active = None;
    let mut inactivity = ProbeInactivity {
        last_advance: Instant::now(),
        highest_micros: 0,
    };
    let status = crate::process::run_piped(
        command,
        Some(timeout),
        Some(cancelled),
        |pid| {
            active = Some(ActiveProcessGuard::new(active_pid, pid)?);
            Ok(())
        },
        |event| {
            match event {
                OutputEvent::Data(OutputStream::Stdout, bytes) => {
                    // Keep only the last duration and completion marker. Total
                    // progress output must not limit how long decoding can run.
                    lines.push(bytes, |line| {
                        progress.line(&line);
                        inactivity.observe(Instant::now(), progress.micros);
                        Ok(())
                    })?;
                }
                OutputEvent::Data(OutputStream::Stderr, bytes) => {
                    let retained = bytes
                        .len()
                        .min(super::MAX_METADATA_STDERR_BYTES.saturating_sub(stderr.len()));
                    stderr.extend_from_slice(&bytes[..retained]);
                }
                OutputEvent::Tick if inactivity.expired(Instant::now(), inactivity_timeout) => {
                    return Err("Probe audio berhenti maju sebelum selesai.".into());
                }
                OutputEvent::Tick => {}
            }
            Ok(())
        },
    )?;
    if let Some(line) = lines.finish() {
        progress.line(&line);
    }
    Ok((
        status,
        String::from_utf8_lossy(&stderr).into_owned(),
        progress,
    ))
}

// Probe only a local, finite file; never hand a platform/CDN URL or cookies
// to FFmpeg. Decode audio to the null sink under a watchdog; do not trust a
// container's claimed duration or text tags. No uncompressed media is stored.
pub(crate) fn probe_local_duration(
    ffmpeg: &Path,
    media: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<f64, String> {
    probe_duration(ffmpeg, media, active_pid, cancelled, FULL_PROBE_TIMEOUT)
}

pub(super) fn probe_duration(
    ffmpeg: &Path,
    media: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
    timeout: Duration,
) -> Result<f64, String> {
    probe_audio(ffmpeg, media, active_pid, cancelled, timeout, false).map(|(duration, _)| duration)
}

pub(crate) fn probe_import_duration(
    ffmpeg: &Path,
    media: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<(f64, bool), String> {
    probe_audio(
        ffmpeg,
        media,
        active_pid,
        cancelled,
        FULL_PROBE_TIMEOUT,
        true,
    )
}

fn probe_audio(
    ffmpeg: &Path,
    media: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
    timeout: Duration,
    allow_recovery: bool,
) -> Result<(f64, bool), String> {
    crate::io_cancel::check(cancelled)?;
    if !crate::paths::is_regular_file(media) {
        return Err("File probe media kosong atau bukan file biasa.".into());
    }
    for recovering in [false, true] {
        let mut command = Command::new(ffmpeg);
        super::local::configure_decode(&mut command, recovering);
        command.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostats",
            "-progress",
            "pipe:1",
        ]);
        super::local::add_media_input(&mut command, media);
        if !allow_recovery {
            // Measure decoded samples, not the timestamp after a missing segment.
            command.args(["-af", "asetpts=N/SR/TB"]);
        }
        command
            .args(["-map", "0:a:0", "-vn", "-sn", "-dn", "-t"])
            .arg((crate::transcription::MAX_MEDIA_DURATION_SECONDS + 1.0).to_string())
            .args(["-f", "null", "-"]);
        let (status, stderr, progress) = run_audio_probe(
            &mut command,
            active_pid,
            cancelled,
            timeout,
            PROBE_INACTIVITY_TIMEOUT,
        )?;
        if !status.success() {
            if !recovering && allow_recovery && super::local::can_recover_mp3(media, &stderr) {
                continue;
            }
            // Raw FFmpeg/yt-dlp stderr can contain signed URLs or credentials.
            return Err(if allow_recovery {
                "File media tidak dapat didekode sebagai audio dalam batas pemulihan. Pemulihan otomatis hanya tersedia untuk error decoding MP3 tertentu. Coba ekspor ulang rekaman dari aplikasi asal.".into()
            } else {
                "File media tidak dapat dibaca sebagai audio untuk memverifikasi durasinya.".into()
            });
        }
        return Ok((progress.duration()?, recovering));
    }
    unreachable!("both decode attempts return or fail")
}

pub(super) fn recover_public_duration(
    app: &AppHandle,
    yt_dlp: &Path,
    url: &str,
    runtime_args: &[OsString],
    cookies: &crate::cookies::CookieJar,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<f64, String> {
    let ffmpeg = crate::paths::tool_path(app, "ffmpeg")?;
    recover_with_tools(
        &ffmpeg,
        yt_dlp,
        url,
        runtime_args,
        &cookies.args(),
        active_pid,
        cancelled,
    )
}

fn recover_with_tools(
    ffmpeg: &Path,
    yt_dlp: &Path,
    url: &str,
    runtime_args: &[OsString],
    cookies: &[String],
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<f64, String> {
    crate::io_cancel::check(cancelled)?;
    if !super::supports_duration_probe(url) {
        return Err("Source tidak memenuhi syarat probe media publik.".into());
    }
    let directory = ProbeDirectory::new()?;
    crate::resources::require_disk(
        &directory.0,
        MAX_PROBE_BYTES as u64 + 16 * 1024 * 1024,
        "pemeriksaan durasi media",
    )?;
    let mut command = Command::new(yt_dlp);
    super::configure_yt_dlp_ffmpeg(&mut command, ffmpeg);
    command
        .args(super::YT_DLP_EXTRACTOR_ARGS)
        .args([
            "--no-playlist",
            "--no-warnings",
            "--no-progress",
            "--quiet",
            "--socket-timeout",
            "10",
            "--retries",
            "0",
            "--fragment-retries",
            "0",
            "--max-filesize",
            "32M",
            "--match-filter",
        ])
        .arg(super::download_media_filter(url))
        .args(["-f", "bestaudio/best", "-o", "-"])
        .args(runtime_args)
        .args(cookies)
        .args(super::media_url_args(url));
    checked_probe_download(command, &directory.0, ffmpeg, active_pid, cancelled)
}

pub(crate) fn checked_probe_download(
    mut command: Command,
    directory: &Path,
    ffmpeg: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<f64, String> {
    use crate::process::{ActiveProcessGuard, OutputEvent, OutputStream};
    let mut audio = Vec::new();
    let mut active = None;
    let status = crate::transcription::run_checked_download(
        directory,
        &mut command,
        Some(DOWNLOAD_TIMEOUT),
        cancelled,
        |pid| {
            active = Some(ActiveProcessGuard::new(active_pid, pid)?);
            Ok(())
        },
        |event| {
            if let OutputEvent::Data(OutputStream::Stdout, bytes) = event {
                if bytes.len() > MAX_PROBE_BYTES - audio.len() {
                    return Err("Probe audio publik melebihi batas 32 MiB.".into());
                }
                audio.extend_from_slice(bytes);
            }
            Ok(())
        },
    )?;
    drop(active);
    if !status.success() || audio.is_empty() {
        return Err("Probe audio publik gagal atau melebihi batas 32 MiB/45 detik. Coba cookies platform jika akses dibatasi.".into());
    }
    crate::io_cancel::check(cancelled)?;
    let media = directory.join("media");
    fs::write(&media, audio).map_err(|error| format!("Gagal menulis media probe: {error}"))?;
    let duration = probe_duration(ffmpeg, &media, active_pid, cancelled, QUICK_PROBE_TIMEOUT)?;
    crate::transcription::verify_hls_coverage(directory, duration)?;
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed_duration(bytes: &[u8]) -> Result<f64, String> {
        let mut progress = DurationProgress::default();
        let mut lines = crate::process::OutputLines::default();
        // Exercise progress records split across arbitrary pipe reads.
        for chunk in bytes.chunks(7) {
            lines.push(chunk, |line| {
                progress.line(&line);
                Ok(())
            })?;
        }
        if let Some(line) = lines.finish() {
            progress.line(&line);
        }
        progress.duration()
    }

    #[test]
    fn progress_probe_child() {
        if std::env::var_os("WHISPERTUBE_DURATION_PROGRESS_CHILD").is_some() {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            for _ in 0..10_000 {
                stdout
                    .write_all(b"out_time_us=1000000\nprogress=continue\n")
                    .unwrap();
            }
            stdout
                .write_all(b"out_time_us=61970000\nprogress=end\n")
                .unwrap();
            stdout.flush().unwrap();
            std::process::exit(0);
        }
    }

    #[test]
    fn audio_probe_streams_more_than_64_kib_of_progress() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "sources::duration_probe::tests::progress_probe_child",
                "--nocapture",
            ])
            .env("WHISPERTUBE_DURATION_PROGRESS_CHILD", "1");
        let tracker = Arc::new(Mutex::new(None));
        let token = Arc::new(AtomicBool::new(false));
        let (status, _, progress) = run_audio_probe(
            &mut command,
            &tracker,
            &token,
            Duration::from_secs(10),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(progress.duration(), Ok(61.97));
        assert_eq!(*tracker.lock().unwrap(), None);
    }

    #[test]
    fn probe_allows_longer_decodes_only_while_time_advances() {
        let start = Instant::now();
        let mut inactivity = ProbeInactivity {
            last_advance: start,
            highest_micros: 0,
        };
        let limit = PROBE_INACTIVITY_TIMEOUT;
        for seconds in [10, 20, 30, 40] {
            let now = start + Duration::from_secs(seconds);
            assert!(!inactivity.expired(now, limit));
            inactivity.observe(now, Some(seconds * 1_000_000));
        }
        inactivity.observe(start + Duration::from_secs(50), Some(40_000_000));
        inactivity.observe(start + Duration::from_secs(60), Some(39_000_000));
        inactivity.observe(start + Duration::from_secs(65), None);
        assert!(inactivity.expired(start + Duration::from_secs(70), limit));
        assert!(FULL_PROBE_TIMEOUT > limit);
    }

    #[test]
    fn duration_parser_requires_completed_finite_bounded_audio() {
        assert_eq!(
            parsed_duration(
                b"out_time_us=1000000\nprogress=continue\nout_time_us=61970000\nprogress=end\n"
            ),
            Ok(61.97)
        );
        assert_eq!(
            parsed_duration(b"out_time_us=28800000000\nprogress=end\n"),
            Ok(28800.0)
        );
        for input in [
            "Duration: 00:01:01.97",
            "out_time_us=0\nprogress=end",
            "out_time_us=-1\nprogress=end",
            "out_time_us=NaN\nprogress=end",
            "out_time_us=28800000001\nprogress=end",
            "out_time_us=61970000\nprogress=continue",
        ] {
            assert!(parsed_duration(input.as_bytes()).is_err(), "{input}");
        }
    }

    #[test]
    fn probe_directory_is_removed_on_failure_and_cancellation() {
        let path;
        {
            let directory = ProbeDirectory::new().unwrap();
            path = directory.0.clone();
            fs::write(path.join("media"), b"fixture").unwrap();
        }
        assert!(!path.exists());
        let cancelled = Arc::new(AtomicBool::new(true));
        let tracker = Arc::new(Mutex::new(None));
        assert!(probe_local_duration(
            Path::new("must-not-start"),
            Path::new("unused"),
            &tracker,
            &cancelled
        )
        .unwrap_err()
        .contains("dibatalkan"));
        assert_eq!(*tracker.lock().unwrap(), None);
    }

    #[test]
    #[ignore = "explicit network QA; run with WHISPERTUBE_PUBLIC_VOD_URL and native runtime tools"]
    fn public_vod_without_cookies() {
        let url = std::env::var("WHISPERTUBE_PUBLIC_VOD_URL").expect("explicit URL required");
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("runtime")
            .join(if cfg!(windows) {
                "windows"
            } else if cfg!(target_os = "macos") {
                "macos"
            } else {
                "linux"
            });
        let tracker = Arc::new(Mutex::new(None));
        let token = Arc::new(AtomicBool::new(false));
        // Exercise the installed CLI's actual missing-field semantics, not a
        // handwritten interpretation of its filter language. No network here.
        let fixture = ProbeDirectory::new().unwrap();
        for (duration, live, status, eligible, accepted) in [
            (None, false, None, true, true),
            (None, false, None, false, false),
            (Some(60), false, None, false, true),
            (Some(28800), false, None, true, true),
            (Some(28801), false, None, true, false),
            (Some(60), true, Some("is_live"), true, false),
            (Some(60), false, Some("is_upcoming"), true, false),
            (Some(60), false, Some("post_live"), true, false),
        ] {
            let path = fixture.0.join("info.json");
            fs::write(
                &path,
                serde_json::to_vec(&serde_json::json!({
                    "id":"fixture", "title":"fixture", "url":"https://example.invalid/audio.mp3",
                    "ext":"mp3", "extractor":"generic", "extractor_key":"Generic",
                    "duration":duration, "is_live":live, "live_status":status,
                }))
                .unwrap(),
            )
            .unwrap();
            let mut command = Command::new(root.join(crate::paths::exe_name("yt-dlp")));
            command
                .args([
                    "--ignore-config",
                    "--skip-download",
                    "--no-warnings",
                    "--print",
                    "%(id)s",
                    "--match-filter",
                ])
                .arg(super::super::download_media_filter(if eligible {
                    &url
                } else {
                    "https://youtube.com/watch?v=fixture"
                }))
                .arg("--load-info-json")
                .arg(&path);
            let result = super::super::run_output_limited(
                command,
                &tracker,
                &token,
                4096,
                Duration::from_secs(5),
            )
            .unwrap();
            assert!(
                result.status.success(),
                "fixture CLI rejected filter syntax"
            );
            assert_eq!(
                !result.stdout.is_empty(),
                accepted,
                "duration={duration:?} live={live} status={status:?} eligible={eligible}"
            );
        }
        let duration = recover_with_tools(
            &root.join(crate::paths::exe_name("ffmpeg")),
            &root.join(crate::paths::exe_name("yt-dlp")),
            &url,
            &[],
            &[],
            &tracker,
            &token,
        )
        .unwrap();
        assert!(duration > 0.0);
        assert_eq!(*tracker.lock().unwrap(), None);
        println!("public VOD duration without cookies: {duration}");
    }
}
