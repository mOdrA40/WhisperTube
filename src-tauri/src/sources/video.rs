use super::*;
use crate::{io_cancel, process};
use std::time::Instant;
use tauri_plugin_dialog::DialogExt;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

mod progress;
pub(crate) use progress::Progress;

#[derive(Deserialize)]
pub(crate) struct Options {
    pub(crate) id: String,
    folder: String,
    quality: String,
}

pub(crate) struct Request {
    pub url: String,
    pub title: String,
    pub cookies_path: Option<String>,
    pub options: Option<Options>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    id: i64,
    path: String,
    quality: String,
    bytes: i64,
    created_at: String,
}

fn remember(conn: &Connection, path: &str, quality: &str, bytes: u64) -> Result<(), String> {
    conn.execute(
        "INSERT INTO downloads (path, quality, bytes) VALUES (?1, ?2, ?3)",
        rusqlite::params![
            path,
            quality,
            i64::try_from(bytes).map_err(|_| "Ukuran file tidak valid.")?
        ],
    )
    .map_err(|e| format!("Gagal mencatat unduhan: {e}"))?;
    Ok(())
}

pub(crate) fn records(conn: &Connection, before_id: Option<i64>) -> Result<Vec<Record>, String> {
    let mut stmt = conn.prepare("SELECT id, path, quality, bytes, created_at FROM downloads WHERE id < ?1 ORDER BY id DESC LIMIT 50")
        .map_err(|e| format!("Gagal membuka riwayat unduhan: {e}"))?;
    let rows = stmt
        .query_map([before_id.unwrap_or(i64::MAX)], |r| {
            Ok(Record {
                id: r.get(0)?,
                path: r.get(1)?,
                quality: r.get(2)?,
                bytes: r.get(3)?,
                created_at: r.get(4)?,
            })
        })
        .map_err(|e| format!("Gagal mengambil riwayat unduhan: {e}"))?;
    rows.collect::<Result<_, _>>()
        .map_err(|e| format!("Riwayat unduhan tidak valid: {e}"))
}

pub(crate) fn forget(conn: &Connection, id: i64) -> Result<(), String> {
    conn.execute("DELETE FROM downloads WHERE id=?1", [id])
        .map_err(|e| format!("Gagal menghapus catatan: {e}"))?;
    Ok(())
}

pub(crate) fn reveal(app: &AppHandle, id: i64) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let path: String = crate::history::open_connection(app)?
        .query_row("SELECT path FROM downloads WHERE id=?1", [id], |r| r.get(0))
        .map_err(|e| format!("Unduhan tidak ditemukan: {e}"))?;
    let path = Path::new(&path);
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mp3"))
        || !is_regular_file(path)
    {
        return Err("File unduhan sudah dipindahkan atau dihapus.".into());
    }
    app.opener()
        .reveal_item_in_dir(path)
        .map_err(|e| format!("Gagal membuka folder: {e}"))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Entry {
    pub(super) title: String,
    pub(super) url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Playlist {
    entries: Vec<Entry>,
    skipped: usize,
    has_more: bool,
}

fn parse_playlist(data: &[u8]) -> Result<Playlist, String> {
    let mut page = Playlist {
        entries: vec![],
        skipped: 0,
        has_more: false,
    };
    let mut seen = std::collections::HashSet::new();
    for (index, line) in data
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        if index == 100 {
            page.has_more = true;
            break;
        }
        let value: Value =
            serde_json::from_slice(line).map_err(|e| format!("Data playlist tidak valid: {e}"))?;
        // A direct extractor URL may contain a signed CDN link. Only accept webpage URLs.
        let raw = value["webpage_url"]
            .as_str()
            .or_else(|| match value["_type"].as_str() {
                Some("url" | "url_transparent") => value["url"].as_str(),
                _ => None,
            });
        let Some(url) = raw
            .and_then(|s| validate_media_url(s).ok())
            .filter(|s| seen.insert(s.clone()))
        else {
            page.skipped += 1;
            continue;
        };
        let title = required_metadata_text(&value, "title", "Video", MAX_METADATA_TITLE_BYTES)?;
        page.entries.push(Entry { title, url });
    }
    if page.entries.is_empty() && page.skipped == 0 {
        return Err("Playlist kosong atau tidak dapat diakses.".into());
    }
    Ok(page)
}

pub(crate) fn playlist(
    app: &AppHandle,
    raw: &str,
    cookies: Option<&str>,
    offset: u32,
    pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<Playlist, String> {
    let url = validated_media_url(raw)?;
    let end = offset
        .checked_add(101)
        .ok_or("Posisi playlist tidak valid.")?;
    let yt = tool_path(app, "yt-dlp")?;
    let jar = CookieJar::prepare(app, cookies, cancelled)?;
    let url = resolve_validated_media_url(url, &jar, cancelled)?;
    let mut command = Command::new(&yt);
    command
        .args(YT_DLP_EXTRACTOR_ARGS)
        .args([
            "--flat-playlist",
            "--yes-playlist",
            "--skip-download",
            "--playlist-items",
        ])
        .arg(format!("{}:{end}", offset + 1))
        .args(["--print", "%(.{_type,url,webpage_url,title})j"])
        .args(source_js_runtime_args(&url, &yt, pid, cancelled)?)
        .args(jar.args())
        .arg(url);
    let output = run_output_limited(
        command,
        pid,
        cancelled,
        2 * 1024 * 1024,
        METADATA_PROCESS_TIMEOUT,
    )?;
    if !output.status.success() {
        return Err("Playlist tidak dapat dibaca. Periksa URL dan akses akun.".into());
    }
    parse_playlist(&output.stdout)
}

pub(super) fn format_selector(quality: &str) -> Result<String, String> {
    match quality {
        "mp3" => Ok("ba/b".into()),
        "best" => Ok("bv[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/bv+ba/b".into()),
        "360" | "480" | "720" | "1080" | "1440" | "2160" => {
            Ok(format!("bv*[height<={quality}]+ba/b[height<={quality}]"))
        }
        _ => Err("Resolusi video tidak valid.".into()),
    }
}

fn queue_target(folder: &Path, title: &str, quality: &str) -> Result<PathBuf, String> {
    let name = suggested_name(title);
    let stem = name.trim_end_matches(".mp4");
    let ext = if quality == "mp3" { "mp3" } else { "mp4" };
    for n in 0..1000 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!(" ({n})")
        };
        let path = folder.join(format!("{stem}{suffix}.{ext}"));
        if !path
            .try_exists()
            .map_err(|e| format!("Gagal memeriksa nama file: {e}"))?
        {
            return Ok(path);
        }
    }
    Err("Terlalu banyak file dengan nama yang sama.".into())
}

const MAX_VIDEO_BYTES: u64 = 4 * 1024 * 1024 * 1024;

fn suggested_name(title: &str) -> String {
    let name: String = title
        .chars()
        .take(90)
        .filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c))
        .collect();
    format!("Video - {}.mp4", name.trim().trim_matches('.'))
}

fn validate_target(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
    {
        return Err("Pilih lokasi file dengan ekstensi .mp4.".into());
    }
    if path
        .try_exists()
        .map_err(|e| format!("Gagal memeriksa tujuan video: {e}"))?
    {
        return Err("File sudah ada. Pilih nama video lain.".into());
    }
    Ok(())
}

fn publish(file: &Path, target: &Path) -> Result<(), String> {
    if !is_regular_file(file) || file.metadata().map_err(|e| e.to_string())?.len() > MAX_VIDEO_BYTES
    {
        return Err("File kosong, tidak valid, atau melebihi 4 GiB.".into());
    }
    tempfile::TempPath::try_from_path(file)
        .map_err(|e| format!("Gagal membuka video sementara: {e}"))?
        .persist_noclobber(target)
        .map_err(|e| format!("Gagal menyimpan video tanpa menimpa file lain: {e}"))
}

fn transfer(
    app: &AppHandle,
    request: &Request,
    directory: &Path,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
    progress: &tauri::ipc::Channel<Progress>,
) -> Result<PathBuf, String> {
    let quality = request
        .options
        .as_ref()
        .map_or("best", |o| o.quality.as_str());
    let selector = format_selector(quality)?;
    let audio = quality == "mp3";
    let url = validated_media_url(&request.url)?;
    let yt = tool_path(app, "yt-dlp")?;
    let ffmpeg = tool_path(app, "ffmpeg")?;
    let jar = CookieJar::prepare(app, request.cookies_path.as_deref(), cancelled)?;
    let url = resolve_validated_media_url(url, &jar, cancelled)?;
    let runtime = source_js_runtime_args(&url, &yt, active_pid, cancelled)?;
    let mut command = Command::new(yt);
    configure_yt_dlp_ffmpeg(&mut command, &ffmpeg);
    command
        .args(YT_DLP_EXTRACTOR_ARGS)
        .args([
            "--no-playlist",
            "--abort-on-error",
            "--abort-on-unavailable-fragments",
            "--no-simulate",
            "--quiet",
            "--match-filter",
        ])
        .arg(download_media_filter(&url))
        .arg("--max-filesize")
        .arg(MAX_VIDEO_BYTES.to_string())
        .arg("-f")
        .arg(selector);
    if !audio {
        command.args(["--merge-output-format", "mp4", "--remux-video", "mp4"]);
    }
    // Some playlist-only extractors ignore --no-playlist. Never fetch a whole list here.
    if x_video_selection(&url).is_none() {
        command.args(["--playlist-items", "1"]);
    }
    // Keep fragments and the .ytdl cursor together. A newly selected stream
    // must never append to a partial file from a different representation.
    command
        .args([
            "--continue",
            "--part",
            "--restrict-filenames",
            "--print",
            "after_move:WT_FILE=%(filepath)j",
            "--print",
            "before_dl:WT_PLAN=%(requested_formats.:.{format_id,filesize,filesize_approx})j",
            "--progress","--newline","--progress-delta","0.25",
            "--progress-template",
            "download:WT_DATA=%(progress.{status,downloaded_bytes,total_bytes,total_bytes_estimate,speed,eta})j|%(info.format_id)j",
            "-o",
            "source.%(extractor_key)s.%(id)s.%(protocol)s.%(format_id)s.%(language)s.%(ext)s",
            "-P",
        ])
        .arg(directory)
        .args(runtime)
        .args(jar.args())
        .args(media_url_args(&url));
    let mut lines = process::OutputLines::default();
    let mut tracker = progress::Tracker::default();
    let mut active = None;
    let mut last = Instant::now() - Duration::from_secs(1);
    let status = process::run_piped(
        &mut command,
        Some(Duration::from_secs(7200)),
        Some(cancelled),
        |pid| {
            active = Some(process::ActiveProcessGuard::new(active_pid, pid)?);
            Ok(())
        },
        |event| {
            if let process::OutputEvent::Data(process::OutputStream::Stdout, bytes) = event {
                lines.push(bytes, |line| {
                    if let Some(event) = tracker.parse(&line)? {
                        progress
                            .send(event)
                            .map_err(|e| format!("Gagal mengirim progres video: {e}"))?;
                    }
                    Ok(())
                })?;
            }
            if last.elapsed() >= Duration::from_millis(500) {
                last = Instant::now();
                let bytes = crate::history::storage_tree_bytes(directory)?;
                // Separate tracks and their merged file can coexist during remux.
                if bytes > 2 * MAX_VIDEO_BYTES {
                    return Err("File sementara video melebihi 8 GiB.".into());
                }
            }
            Ok(())
        },
    )?;
    drop(active);
    if !status.success() {
        return Err(
            "Unduhan gagal. Periksa akses, format, resolusi, batas 4 GiB, dan ruang disk.".into(),
        );
    }
    let path = tracker
        .path
        .ok_or("Tidak ada satu file hasil unduhan yang valid.")?;
    crate::transcription::verified_download_path(directory, &path, MAX_VIDEO_BYTES)
}

pub(crate) fn download(
    app: &AppHandle,
    request: Request,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
    progress: tauri::ipc::Channel<Progress>,
) -> Result<Option<String>, String> {
    validate_media_url(&request.url)?;
    if request.title.len() > MAX_METADATA_TITLE_BYTES {
        return Err("Judul terlalu panjang.".into());
    }
    io_cancel::check(cancelled)?;
    let conn = crate::history::open_connection(app)?;
    let cached = if let Some(options) = &request.options {
        format_selector(&options.quality)?;
        queue::begin(
            &conn,
            &options.id,
            &request.url,
            &request.title,
            &options.quality,
            &options.folder,
        )?
    } else {
        None
    };
    let result = run_download(
        app, &request, active_pid, cancelled, &progress, cached, &conn,
    );
    if let Some(options) = &request.options {
        match &result {
            Ok(Some(_)) => {
                if let Err(error) = crate::paths::app_data_dir(app)
                    .and_then(|root| queue::discard(&root, &options.id))
                {
                    eprintln!("WhisperTube download cache cleanup: {error}");
                }
            }
            Err(error)
                if !io_cancel::is_cancellation_error(error)
                    && !cancelled.load(Ordering::SeqCst) =>
            {
                queue::failed(&conn, &options.id).map_err(|e| format!("{error} {e}"))?;
            }
            _ => {}
        }
    }
    result
}

fn run_download(
    app: &AppHandle,
    request: &Request,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
    progress: &tauri::ipc::Channel<Progress>,
    cached: Option<String>,
    conn: &Connection,
) -> Result<Option<String>, String> {
    let quality = request
        .options
        .as_ref()
        .map_or("best", |o| o.quality.as_str());
    let audio = quality == "mp3";
    let target = if let Some(options) = &request.options {
        queue_target(Path::new(&options.folder), &request.title, quality)?
    } else {
        let Some(target) = app
            .dialog()
            .file()
            .add_filter("MP4", &["mp4"])
            .set_file_name(suggested_name(&request.title))
            .blocking_save_file()
        else {
            return Ok(None);
        };
        let path = target
            .into_path()
            .map_err(|e| format!("Tujuan video tidak valid: {e}"))?;
        validate_target(&path)?;
        path
    };
    io_cancel::check(cancelled)?;
    crate::history::external_export_target(&target, &crate::paths::app_data_dir(app)?)?;
    let ffmpeg = tool_path(app, "ffmpeg")?;
    let temp = tempfile::Builder::new()
        .prefix(".whispertube-")
        .tempdir_in(target.parent().ok_or("Folder tujuan tidak valid.")?)
        .map_err(|e| format!("Gagal membuat folder sementara untuk video: {e}"))?;

    let directory = if let Some(options) = &request.options {
        let dir = queue::parts_dir(&crate::paths::app_data_dir(app)?, &options.id)?;
        queue::prepare(&dir)?;
        dir
    } else {
        temp.path().to_owned()
    };
    let input = if let Some(name) = cached.filter(|name| {
        Path::new(name).file_name() == Some(name.as_ref()) && directory.join(name).is_file()
    }) {
        crate::transcription::verified_download_path(
            &directory,
            directory
                .join(name)
                .to_str()
                .ok_or("Path cache tidak valid.")?,
            MAX_VIDEO_BYTES,
        )?
    } else {
        let file = transfer(app, request, &directory, active_pid, cancelled, progress)?;
        if let Some(options) = &request.options {
            let name = file
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("Nama cache tidak valid.")?;
            queue::source_ready(conn, &options.id, name)?;
        }
        file
    };
    io_cancel::check(cancelled)?;
    progress
        .send(Progress::processing(
            input
                .metadata()
                .map_err(|e| format!("Ukuran unduhan tidak tersedia: {e}"))?
                .len(),
        ))
        .map_err(|e| format!("Gagal mengirim progres unduhan: {e}"))?;
    let file = if audio {
        let out = temp.path().join("output.mp3");
        let mut encode = Command::new(&ffmpeg);
        encode
            .args([
                "-nostdin",
                "-v",
                "error",
                "-xerror",
                "-protocol_whitelist",
                "file",
                "-i",
            ])
            .arg(input)
            .args([
                "-map",
                "0:a:0",
                "-vn",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "192k",
                "-ac",
                "2",
                "-n",
            ])
            .arg(&out);
        let result = run_output_limited(
            encode,
            active_pid,
            cancelled,
            4096,
            Duration::from_secs(7200),
        )?;
        if !result.status.success() {
            return Err("Konversi MP3 gagal. Periksa audio dan ruang disk.".into());
        }
        out
    } else {
        let out = temp.path().join("video.mp4");
        if request.options.is_some() {
            // The app cache and the destination may live on different volumes.
            let mut source = crate::durable::open_regular_read(&input)
                .map_err(|e| format!("Gagal membuka video: {e}"))?;
            let mut staged = std::fs::File::create_new(&out)
                .map_err(|e| format!("Gagal menyiapkan video: {e}"))?;
            let copied = io_cancel::copy(&mut source, &mut staged, cancelled)?;
            if copied != source.metadata().map_err(|e| e.to_string())?.len() {
                return Err("Salinan video tidak lengkap.".into());
            }
            staged
                .sync_all()
                .map_err(|e| format!("Gagal menyimpan video: {e}"))?;
            out
        } else {
            input
        }
    };
    if !is_regular_file(&file) {
        return Err("File tidak tersedia untuk format atau resolusi ini.".into());
    }
    let mut verify = Command::new(ffmpeg);
    verify
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-abort_on",
            "empty_output_stream",
            "-protocol_whitelist",
            "file",
            "-f",
            if audio { "mp3" } else { "mov" },
            "-i",
        ])
        .arg(&file);
    if !audio {
        verify.args(["-map", "0:V:0"]);
    }
    verify.args(["-map", "0:a:0", "-t", "1", "-f", "null", "-"]);
    let result = run_output_limited(verify, active_pid, cancelled, 4096, Duration::from_secs(60))?;
    if !result.status.success() {
        return Err("File tidak dapat diputar atau trek yang diperlukan tidak tersedia.".into());
    }
    io_cancel::check(cancelled)?;
    // Closing the window and cancellation both read this lock. Do not let
    // either interrupt the short publish/commit boundary.
    let state = app.state::<crate::state::AppState>();
    let _publishing = state
        .operation
        .lock()
        .map_err(|_| "State operasi terkunci.")?;
    io_cancel::check(cancelled)?;
    // A parallel download with the same title may have just claimed this name.
    let target = if let Some(options) = &request.options {
        queue_target(Path::new(&options.folder), &request.title, quality)?
    } else {
        target
    };
    let path = target.to_str().ok_or("Nama file tidak valid.")?;
    let bytes = file
        .metadata()
        .map_err(|e| format!("Gagal membaca ukuran hasil: {e}"))?
        .len();
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("Riwayat unduhan terkunci: {e}"))?;
    remember(&tx, path, quality, bytes)?;
    if let Some(options) = &request.options {
        queue::finish(&tx, &options.id, path)?;
    }
    publish(&file, &target)?;
    tx.commit()
        .map_err(|e| format!("File tersimpan di {path}, tetapi riwayat gagal dicatat: {e}"))?;
    if let Err(error) = progress.send(Progress::processing(bytes)) {
        eprintln!("WhisperTube final file size: {error}");
    }
    Ok(Some(path.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlists_reject_external_and_duplicate_links_and_offer_more() {
        let data = r#"{"_type":"url","title":"A","url":"https://youtu.be/abc"}
{"_type":"url","url":"https://youtu.be/abc"}
{"webpage_url":"https://example.org/foo"}
{"url":"https://youtube.com/internal"}
{"webpage_url":"https://vimeo.com/123"}"#;
        let page = parse_playlist(data.as_bytes()).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.skipped, 3);
        assert_eq!(page.entries[0].title, "A");
        assert!(parse_playlist(b"").is_err());
        let many = (0..101)
            .map(|i| format!(r#"{{"webpage_url":"https://vimeo.com/{i}"}}"#))
            .collect::<Vec<_>>()
            .join("\n");
        let page = parse_playlist(many.as_bytes()).unwrap();
        assert!(page.has_more);
        assert_eq!(page.entries.len(), 100);
    }

    #[test]
    fn queue_limits_quality_and_preserves_existing_files() {
        for q in ["360", "480", "720", "1080", "1440", "2160"] {
            let selector = format_selector(q).unwrap();
            assert!(selector
                .split('/')
                .all(|part| part.contains(&format!("height<={q}"))));
        }
        assert!(format_selector("720/best").is_err());
        assert_eq!(format_selector("mp3").unwrap(), "ba/b");
        let dir = tempfile::tempdir().unwrap();
        let path = queue_target(dir.path(), "../Song", "mp3").unwrap();
        assert_eq!(path, dir.path().join("Video - Song.mp3"));
        std::fs::write(&path, b"old").unwrap();
        assert_eq!(
            queue_target(dir.path(), "Song", "mp3").unwrap(),
            dir.path().join("Video - Song (1).mp3")
        );
    }

    #[test]
    fn download_history_is_separate_ordered_and_forgetting_keeps_the_file() {
        let conn = Connection::open_in_memory().unwrap();
        crate::history::initialize_schema(&conn).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        remember(&conn, path, "mp3", 42).unwrap();
        remember(&conn, "clip.mp4", "720", 100).unwrap();
        crate::history::initialize_schema(&conn).unwrap();
        let page = records(&conn, None).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].quality, "720");
        assert_eq!(records(&conn, Some(page[0].id)).unwrap()[0].bytes, 42);
        forget(&conn, page[1].id).unwrap();
        assert_eq!(records(&conn, None).unwrap().len(), 1);
        assert!(file.path().exists());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn suggested_title_cannot_supply_a_path() {
        let name = suggested_name("../bad\\name:\n*?<>|");
        assert_eq!(name, "Video - badname.mp4");
        assert!(suggested_name(&"x".repeat(1000)).len() < 110);
    }

    #[test]
    fn publish_requires_new_mp4_and_never_clobbers_a_racing_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("save.mp4");
        let staged = dir.path().join("video.mp4");
        assert!(validate_target(Path::new("relative.mp4")).is_err());
        assert!(validate_target(&target.with_extension("exe")).is_err());
        validate_target(&target).unwrap();
        std::fs::write(&staged, []).unwrap();
        assert!(publish(&staged, &target).is_err());
        std::fs::write(&staged, b"video").unwrap();
        std::fs::write(&target, b"original").unwrap();
        assert!(validate_target(&target).is_err());
        assert!(publish(&staged, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        std::fs::write(&staged, b"video").unwrap();
        let other = dir.path().join("new.MP4");
        validate_target(&other).unwrap();
        publish(&staged, &other).unwrap();
        assert_eq!(std::fs::read(other).unwrap(), b"video");
    }
}
