use rusqlite::{params, Connection, OpenFlags};
use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;

use crate::{
    paths::app_data_dir,
    types::{
        HistoryDeleteOutcome, HistoryItem, HistoryPageResult, TranscriptRequest, TranscriptResult,
        MAX_TRANSCRIPT_RESULT_BYTES, MAX_TRANSCRIPT_SEGMENTS, MAX_TRANSCRIPT_TEXT_BYTES,
    },
};

const ORPHAN_JOB_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
const HISTORY_PAGE_SIZE: usize = 100;
pub const MAX_JOB_STORAGE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
const STORAGE_USAGE_CACHE_TTL: Duration = Duration::from_secs(5);

pub(crate) fn utc_timestamp(value: SystemTime) -> Result<String, String> {
    time::OffsetDateTime::from(value)
        .format(&time::format_description::well_known::Rfc3339)
        .map_err(|error| format!("Waktu history tidak dapat diformat: {error}"))
}

struct StorageUsageCache {
    bytes: u64,
    measured_at: Instant,
}

static STORAGE_USAGE_CACHE: OnceLock<Mutex<Option<StorageUsageCache>>> = OnceLock::new();

pub fn database_path(app: &AppHandle) -> Result<PathBuf, String> {
    checked_database_path(&app_data_dir(app)?.join("whispertube.db"))
}

fn checked_database_path(database: &Path) -> Result<PathBuf, String> {
    let parent = database.parent().ok_or("Folder database tidak valid.")?;
    let name = database.file_name().ok_or("Nama database tidak valid.")?;
    // Resolve OS-managed aliases in the parent path before asking SQLite not
    // to follow links. The database and all companions still require ordinary
    // file types in the resolved application directory.
    crate::durable::require_plain_directory(parent)
        .map_err(|e| format!("Folder history database tidak valid: {e}"))?;
    let database = fs::canonicalize(parent)
        .map_err(|e| format!("Gagal memvalidasi folder history: {e}"))?
        .join(name);
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut path = database.as_os_str().to_owned();
        path.push(suffix);
        let path = PathBuf::from(path);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !crate::durable::is_link(&metadata) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(format!(
                    "History database atau recovery bukan file biasa: {}",
                    path.display()
                ));
            }
            Err(error) => return Err(format!("Gagal memeriksa file history: {error}")),
        }
    }
    Ok(database)
}

pub(crate) fn storage_tree_bytes(path: &Path) -> Result<u64, String> {
    let mut total = 0u64;
    for entry in fs::read_dir(path).map_err(|e| format!("Gagal membaca job storage: {e}"))? {
        let entry = entry.map_err(|e| format!("Gagal membaca entry job storage: {e}"))?;
        total = total.saturating_add(storage_entry_bytes(&entry.path())?);
    }
    Ok(total)
}

fn storage_entry_bytes(path: &Path) -> Result<u64, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        // The downloader can rename or remove a temporary file after enumeration.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(format!("Gagal membaca metadata job storage: {error}")),
    };
    if crate::durable::is_link(&metadata) {
        // Links can point outside the application-owned storage tree.
        return Ok(0);
    }
    if metadata.is_dir() {
        return storage_tree_bytes(path);
    }
    Ok(if metadata.is_file() {
        metadata.len()
    } else {
        0
    })
}

/// Transcription owns the storage reservation. Hold the byte count for other
/// jobs fixed and recheck only the job that is producing files.
pub(crate) struct JobStorageBudget<'a> {
    job: &'a Path,
    limit: u64,
}

impl<'a> JobStorageBudget<'a> {
    pub fn new(root: &Path, job: &'a Path, limit: u64) -> Result<Self, String> {
        let other_jobs = storage_tree_bytes(root)?.saturating_sub(storage_tree_bytes(job)?);
        if other_jobs > limit {
            return Err(storage_quota_error());
        }
        Ok(Self {
            job,
            limit: limit - other_jobs,
        })
    }

    pub fn remaining(&self) -> Result<u64, String> {
        self.limit
            .checked_sub(storage_tree_bytes(self.job)?)
            .ok_or_else(storage_quota_error)
    }

    pub fn check_growth(&self, growth: u64) -> Result<(), String> {
        if growth > self.remaining()? {
            return Err(storage_quota_error());
        }
        Ok(())
    }
}

fn storage_quota_error() -> String {
    "storage_quota_exceeded:Penyimpanan job WhisperTube tidak cukup. Hapus cache atau history yang tidak diperlukan.".into()
}

pub fn job_storage_bytes(app: &AppHandle) -> Result<u64, String> {
    let cache = STORAGE_USAGE_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.measured_at.elapsed() < STORAGE_USAGE_CACHE_TTL {
                return Ok(cached.bytes);
            }
        }
    }

    let canonical_root = canonical_jobs_root(&crate::paths::jobs_dir(app)?)?;
    let bytes = storage_tree_bytes(&canonical_root)?;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(StorageUsageCache {
            bytes,
            measured_at: Instant::now(),
        });
    }
    Ok(bytes)
}

pub fn invalidate_job_storage_cache() {
    if let Some(cache) = STORAGE_USAGE_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = None;
        }
    }
}

fn configure_connection(conn: &Connection) -> Result<(), String> {
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Gagal mengatur timeout database: {e}"))?;
    Ok(())
}

pub fn init_db(app: &AppHandle) -> Result<PathBuf, String> {
    let db_path = database_path(app)?;
    initialize_database_file(&db_path)?;
    Ok(db_path)
}

fn initialize_database_file(db_path: &Path) -> Result<(), String> {
    let db_path = checked_database_path(db_path)?;
    if db_path
        .symlink_metadata()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        let root = db_path.parent().ok_or("Folder database tidak valid.")?;
        crate::user_data::ensure_recovery_files_removed(root)?;
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| format!("Gagal membuka database: {e}"))?;
    configure_connection(&conn)?;
    initialize_schema(&conn)
}

pub(crate) fn initialize_schema(conn: &Connection) -> Result<(), String> {
    let transaction = conn
        .unchecked_transaction()
        .map_err(|e| format!("Gagal memulai migrasi database: {e}"))?;
    transaction
        .execute_batch(
            "
        CREATE TABLE IF NOT EXISTS pending_job_deletions (job_name TEXT PRIMARY KEY NOT NULL);
        CREATE TABLE IF NOT EXISTS history_file_deletions (
            history_id INTEGER NOT NULL,
            kind TEXT NOT NULL CHECK(kind IN ('audio','transcript')),
            pending INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY(history_id, kind)
        );
        CREATE TABLE IF NOT EXISTS download_queue (
            position INTEGER PRIMARY KEY AUTOINCREMENT,
            id TEXT NOT NULL UNIQUE,
            url TEXT NOT NULL,
            title TEXT NOT NULL,
            quality TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'waiting' CHECK(status IN ('waiting','paused','failed','done')),
            path TEXT,
            source_name TEXT
        );
        CREATE TABLE IF NOT EXISTS download_destination (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            folder TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS downloads (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL,
            quality TEXT NOT NULL,
            bytes INTEGER NOT NULL,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
        );
        CREATE TABLE IF NOT EXISTS history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL,
            channel TEXT NOT NULL,
            source_url TEXT NOT NULL,
            created_at TEXT NOT NULL,
            duration REAL NOT NULL,
            language TEXT NOT NULL,
            model TEXT NOT NULL,
            backend TEXT NOT NULL,
            result_path TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS history_file_deletions_pending
            ON history_file_deletions(history_id, kind) WHERE pending=1;
        ",
        )
        .map_err(|e| format!("Gagal inisialisasi database: {e}"))?;
    let version: i64 = transaction
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| format!("Gagal membaca versi database: {e}"))?;
    if version < 1 {
        // Older cleanup omitted transcript.json. Queue completed legacy intents
        // once; pending work survives a crash before filesystem cleanup runs.
        transaction
            .execute(
                "UPDATE history_file_deletions SET pending=1 WHERE kind='transcript' AND pending=0",
                [],
            )
            .map_err(|e| format!("Gagal menjadwalkan cleanup transkrip legacy: {e}"))?;
        transaction
            .pragma_update(None, "user_version", 1)
            .map_err(|e| format!("Gagal menyimpan versi database: {e}"))?;
    }
    if version < 2 {
        transaction
            .execute(
                "ALTER TABLE history ADD COLUMN retain_audio INTEGER CHECK(retain_audio IN (0,1))",
                [],
            )
            .map_err(|e| format!("Gagal menambahkan preferensi retensi audio: {e}"))?;
        transaction
            .pragma_update(None, "user_version", 2)
            .map_err(|e| format!("Gagal menyimpan versi database: {e}"))?;
    }
    transaction
        .commit()
        .map_err(|e| format!("Gagal menyelesaikan migrasi database: {e}"))
}

pub(crate) fn open_connection(app: &AppHandle) -> Result<Connection, String> {
    // A failed startup or reset must not silently create a database beside an
    // old recovery journal. Initialization is owned by startup and reset.
    let conn = Connection::open_with_flags(
        database_path(app)?,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| format!("Gagal membuka history database. Periksa izin penyimpanan atau buka pengaturan pemulihan: {e}"))?;
    configure_connection(&conn)?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| format!("History database tidak dapat dibaca. Periksa cadangan data: {e}"))?;
    if version < 2 {
        initialize_schema(&conn)?;
    }
    Ok(conn)
}

pub fn save_history_record_with<F>(
    app: &AppHandle,
    request: &TranscriptRequest,
    language: &str,
    backend: &str,
    result_path: &Path,
    write_result: F,
) -> Result<i64, String>
where
    F: FnOnce(i64) -> Result<(), String>,
{
    let mut conn = open_connection(app)?;
    let transaction = conn
        .transaction()
        .map_err(|e| format!("Gagal memulai penyimpanan history: {e}"))?;
    transaction
        .execute(
        "INSERT INTO history (title, channel, source_url, created_at, duration, language, model, backend, result_path, retain_audio)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            request.title,
            request.channel,
            request.url,
            utc_timestamp(SystemTime::now())?,
            request.duration,
            language,
            request.model_id,
            backend,
            result_path.to_string_lossy().to_string(),
            request.keep_audio,
        ],
    )
    .map_err(|e| format!("Gagal menyimpan history: {e}"))?;
    let history_id = transaction.last_insert_rowid();
    write_result(history_id)?;
    transaction
        .commit()
        .map_err(|e| format!("Gagal menyelesaikan penyimpanan history: {e}"))?;
    invalidate_job_storage_cache();
    Ok(history_id)
}

pub fn list_history(
    app: &AppHandle,
    before_id: Option<i64>,
    include_count: bool,
) -> Result<HistoryPageResult, String> {
    if before_id.is_some_and(|id| id <= 0) {
        return Err("Cursor history tidak valid.".into());
    }
    list_history_in(&open_connection(app)?, before_id, include_count)
}

const FIRST_HISTORY_PAGE_SQL: &str =
    "SELECT id, title, channel, source_url, created_at, duration, language, model, backend
    FROM history ORDER BY id DESC LIMIT ?1";
const NEXT_HISTORY_PAGE_SQL: &str =
    "SELECT id, title, channel, source_url, created_at, duration, language, model, backend
    FROM history WHERE id < ?2 ORDER BY id DESC LIMIT ?1";

fn list_history_in(
    conn: &Connection,
    before_id: Option<i64>,
    include_count: bool,
) -> Result<HistoryPageResult, String> {
    let total_count = include_count
        .then(|| conn.query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0)))
        .transpose()
        .map_err(|e| format!("Gagal menghitung history: {e}"))?;
    let limit = (HISTORY_PAGE_SIZE + 1) as i64;
    let first_parameters = [&limit as &dyn rusqlite::ToSql];
    let next_parameters = [&limit as &dyn rusqlite::ToSql, &before_id];
    let (sql, parameters) = if before_id.is_some() {
        (NEXT_HISTORY_PAGE_SQL, next_parameters.as_slice())
    } else {
        (FIRST_HISTORY_PAGE_SQL, first_parameters.as_slice())
    };
    let mut statement = conn
        .prepare(sql)
        .map_err(|e| format!("Gagal membaca history: {e}"))?;
    let rows = statement
        .query_map(parameters, |row| {
            Ok(HistoryItem {
                id: row.get(0)?,
                title: row.get(1)?,
                channel: row.get(2)?,
                source_url: row.get(3)?,
                created_at: row.get(4)?,
                duration: row.get(5)?,
                language: row.get(6)?,
                model: row.get(7)?,
                backend: row.get(8)?,
            })
        })
        .map_err(|e| format!("Gagal query history: {e}"))?;
    let mut items = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Gagal decode history: {e}"))?;
    let has_more = items.len() > HISTORY_PAGE_SIZE;
    items.truncate(HISTORY_PAGE_SIZE);
    Ok(HistoryPageResult {
        items,
        has_more,
        total_count,
    })
}

pub fn load_history(app: &AppHandle, id: i64) -> Result<TranscriptResult, String> {
    let conn = open_connection(app)?;
    load_history_in(&conn, &crate::paths::jobs_dir(app)?, id)
}

fn load_history_in(conn: &Connection, root: &Path, id: i64) -> Result<TranscriptResult, String> {
    let result_path: String = conn
        .query_row(
            "SELECT result_path FROM history WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .map_err(|e| format!("History tidak ditemukan: {e}"))?;
    let job_dir = job_dir_for_result_in(root, &result_path)?;
    if crate::history_files::is_deleted(conn, id, "transcript")? {
        return crate::history_files::metadata_only_result(conn, id, job_dir.as_deref());
    }
    let job_dir = job_dir.ok_or("File transcript history tidak ditemukan.")?;
    let mut result = read_result_file(&job_dir)?;
    result.history_id = id;
    result.transcript_available = true;
    result.txt_path = job_dir
        .join("transcript.txt")
        .to_string_lossy()
        .into_owned();
    result.srt_path = job_dir
        .join("transcript.srt")
        .to_string_lossy()
        .into_owned();
    result.vtt_path = job_dir
        .join("transcript.vtt")
        .to_string_lossy()
        .into_owned();
    let audio = job_dir.join("audio.wav");
    result.audio_cleanup_pending =
        audio_retention(conn, id)? == Some(false) && crate::paths::is_regular_file(&audio);
    result.audio_path = (result.audio_path.is_some()
        && !crate::history_files::is_deleted(conn, id, "audio")?
        && crate::paths::is_regular_file(&audio))
    .then(|| audio.to_string_lossy().into_owned());
    Ok(result)
}

pub(crate) fn audio_retention(conn: &Connection, id: i64) -> Result<Option<bool>, String> {
    conn.query_row(
        "SELECT retain_audio FROM history WHERE id=?1",
        [id],
        |row| row.get(0),
    )
    .map_err(|e| format!("Gagal membaca preferensi retensi audio: {e}"))
}

pub(crate) fn read_result_file(job_dir: &Path) -> Result<TranscriptResult, String> {
    let file = crate::durable::open_regular_read(&job_dir.join("result.json"))
        .map_err(|e| format!("File transcript history tidak ditemukan: {e}"))?;
    let mut bytes = Vec::with_capacity(MAX_TRANSCRIPT_RESULT_BYTES.min(64 * 1024) as usize);
    file.take(MAX_TRANSCRIPT_RESULT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Gagal membaca file history: {e}"))?;
    decode_history_result(&bytes)
}

fn decode_history_result(bytes: &[u8]) -> Result<TranscriptResult, String> {
    if bytes.len() as u64 > MAX_TRANSCRIPT_RESULT_BYTES {
        return Err("File history melebihi batas ukuran aman.".into());
    }
    let result: TranscriptResult =
        serde_json::from_slice(bytes).map_err(|e| format!("File history rusak: {e}"))?;
    if result.segments.len() > MAX_TRANSCRIPT_SEGMENTS {
        return Err("File history memiliki terlalu banyak segment.".into());
    }
    if result.text.len() > MAX_TRANSCRIPT_TEXT_BYTES {
        return Err("Teks history melebihi batas ukuran aman.".into());
    }
    Ok(result)
}

// A result file is written inside the SQLite transaction. After a crash it
// can exist without a committed row, so file existence cannot decide whether
// a checkpoint job is finished. Pending deletions must also never be resumed.
pub fn referenced_job_directories(app: &AppHandle) -> Result<HashSet<PathBuf>, String> {
    let conn = open_connection(app)?;
    // Prepare the private roots once, rather than chmod/sync both for every row.
    let jobs_root = crate::paths::jobs_dir(app)?;
    referenced_job_directories_in(&conn, &jobs_root)
}

pub(crate) fn cache_exclusions(app: &AppHandle, root: &Path) -> Result<HashSet<PathBuf>, String> {
    referenced_job_directories_before(&open_connection(app)?, root, None, true)
}

fn referenced_job_directories_in(
    conn: &Connection,
    jobs_root: &Path,
) -> Result<HashSet<PathBuf>, String> {
    referenced_job_directories_before(conn, jobs_root, None, false)
}

pub(crate) fn resume_exclusions(
    app: &AppHandle,
    jobs_root: &Path,
    deadline: Instant,
) -> Result<Option<HashSet<PathBuf>>, String> {
    let conn = Connection::open_with_flags(
        database_path(app)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| format!("Gagal membuka history untuk resume: {e}"))?;
    conn.busy_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|e| format!("Gagal mengatur timeout history untuk resume: {e}"))?;
    let result = referenced_job_directories_before(&conn, jobs_root, Some(deadline), false);
    if Instant::now() >= deadline {
        if let Err(error) = result.as_ref() {
            eprintln!("WhisperTube: pemeriksaan resume melewati batas waktu: {error}");
        }
        return Ok(None);
    }
    result.map(Some)
}

fn referenced_job_directories_before(
    conn: &Connection,
    jobs_root: &Path,
    deadline: Option<Instant>,
    require_complete: bool,
) -> Result<HashSet<PathBuf>, String> {
    let root = canonical_jobs_root(jobs_root)?;
    let (mut directories, warnings) = inventory_history_directories_before(conn, &root, deadline)?;
    if require_complete && !warnings.is_empty() {
        return Err(format!(
            "Kepemilikan cache job tidak dapat dipastikan: {}",
            warnings.join("; ")
        ));
    }
    for warning in warnings {
        eprintln!("WhisperTube history reference warning: {warning}");
    }
    for name in pending_job_names(conn)? {
        if direct_child_name(&name) {
            // The normal spelling matches the canonical direct child. In case
            // of an invalid entry, the cache caller still validates its path.
            directories.insert(root.join(name));
        }
    }
    Ok(directories)
}

fn inventory_history_directories(
    conn: &Connection,
    canonical_root: &Path,
) -> Result<(HashSet<PathBuf>, Vec<String>), String> {
    inventory_history_directories_before(conn, canonical_root, None)
}

fn inventory_history_directories_before(
    conn: &Connection,
    canonical_root: &Path,
    deadline: Option<Instant>,
) -> Result<(HashSet<PathBuf>, Vec<String>), String> {
    let mut statement = conn
        .prepare("SELECT id, result_path FROM history")
        .map_err(|e| format!("Gagal membaca referensi history untuk resume: {e}"))?;
    let mut rows = statement
        .query([])
        .map_err(|e| format!("Gagal query referensi history untuk resume: {e}"))?;
    let mut directories = HashSet::new();
    let mut warnings = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|e| format!("Gagal membaca baris history: {e}"))?
    {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err("Pemeriksaan riwayat untuk resume melewati batas waktu.".into());
        }
        let id: i64 = row
            .get(0)
            .map_err(|e| format!("ID history tidak valid: {e}"))?;
        let path = row
            .get::<_, String>(1)
            .map_err(|e| format!("Path history tidak valid: {e}"));
        match path.and_then(|path| {
            if let Some(job) = portable_job_id(&path).filter(|_| deadline.is_some()) {
                // Resume validates each candidate's containment independently.
                // Build exclusions without reopening every archived job.
                return Ok(Some(canonical_root.join(job)));
            }
            resolve_job_directory(canonical_root, &path).map_err(String::from)
        }) {
            Ok(Some(directory)) => {
                directories.insert(directory);
            }
            Ok(None) => {}
            Err(error) => warnings.push(format!("History {id}: {error}")),
        }
    }
    Ok((directories, warnings))
}

pub(crate) fn canonical_jobs_root(root: &Path) -> Result<PathBuf, String> {
    crate::durable::require_plain_directory(root)
        .and_then(|()| fs::canonicalize(root))
        .map_err(|e| format!("Gagal memvalidasi history storage: {e}"))
}

fn direct_child_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(std::path::Component::Normal(part)) if part == name)
        && parts.next().is_none()
}

// The UUID survives a relocated backup. Retain the absolute representation
// written to SQLite so older versions still read newly written local jobs.
fn portable_job_id(result_path: &str) -> Option<&str> {
    let mut parts = result_path.rsplitn(4, ['/', '\\']);
    if parts.next()? != "result.json" {
        return None;
    }
    let id = parts.next()?;
    if parts.next()? != "jobs" {
        return None;
    }
    if let Some(prefix) = parts.next() {
        let is_absolute = prefix.is_empty()
            || prefix.starts_with('/')
            || prefix.starts_with("\\\\")
            || (prefix.as_bytes().get(1) == Some(&b':')
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && (prefix.len() == 2 || prefix[2..].starts_with(['/', '\\'])));
        if !is_absolute
            || prefix.contains('\0')
            || prefix
                .split(['/', '\\'])
                .any(|part| matches!(part, "." | ".."))
        {
            return None;
        }
    }
    let is_canonical_uuid = uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id);
    is_canonical_uuid.then_some(id)
}

pub(crate) fn job_dir_for_result_in(
    jobs_root: &Path,
    result_path: &str,
) -> Result<Option<PathBuf>, String> {
    Ok(resolve_job_directory(
        &canonical_jobs_root(jobs_root)?,
        result_path,
    )?)
}

enum JobDirectoryError {
    Invalid(&'static str),
    Io(String),
}

impl From<JobDirectoryError> for String {
    fn from(error: JobDirectoryError) -> Self {
        match error {
            JobDirectoryError::Invalid(message) => message.into(),
            JobDirectoryError::Io(message) => message,
        }
    }
}

fn resolve_job_directory(root: &Path, stored: &str) -> Result<Option<PathBuf>, JobDirectoryError> {
    use JobDirectoryError::{Invalid, Io};

    let result_path = Path::new(stored);
    if let Some(id) = portable_job_id(stored) {
        return resolve_existing_job(root, &root.join(id));
    }
    if result_path.file_name() != Some(OsStr::new("result.json")) {
        return Err(Invalid("Path history tidak valid."));
    }
    let job_dir = result_path
        .parent()
        .ok_or(Invalid("Folder job history tidak valid."))?;
    if !result_path.has_root() && job_dir.to_str().is_some_and(direct_child_name) {
        return resolve_existing_job(root, &root.join(job_dir));
    }
    let parent = job_dir
        .parent()
        .ok_or(Invalid("Path history tidak valid."))?;
    if parent != root {
        match fs::canonicalize(parent) {
            Ok(path) if path == root => {}
            Ok(_) => {
                return Err(Invalid(
                    "Folder history berada di luar storage WhisperTube.",
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Invalid(
                    "Folder history berada di luar storage WhisperTube.",
                ));
            }
            Err(error) => {
                return Err(Io(format!(
                    "Gagal memvalidasi induk folder history: {error}"
                )))
            }
        }
    }
    let name = job_dir
        .file_name()
        .ok_or(Invalid("Nama folder history tidak valid."))?;
    resolve_existing_job(root, &root.join(name))
}

fn resolve_existing_job(root: &Path, path: &Path) -> Result<Option<PathBuf>, JobDirectoryError> {
    use JobDirectoryError::{Invalid, Io};

    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Io(format!("Gagal memeriksa folder job history: {error}"))),
        Ok(meta) if !meta.is_dir() || crate::durable::is_link(&meta) => {
            return Err(Invalid("Folder history bukan direktori biasa."));
        }
        Ok(_) => {}
    }
    let canonical_job_dir = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Io(format!("Gagal memvalidasi folder job history: {error}"))),
    };
    if canonical_job_dir.parent() != Some(root) || canonical_job_dir.file_name() != path.file_name()
    {
        return Err(Invalid(
            "Folder history berada di luar storage WhisperTube.",
        ));
    }
    Ok(Some(canonical_job_dir))
}

fn orphan_is_inactive(
    path: &Path,
    metadata: &fs::Metadata,
    now: SystemTime,
) -> std::io::Result<bool> {
    let expired = |metadata: &fs::Metadata| -> std::io::Result<bool> {
        Ok(now
            .duration_since(metadata.modified()?)
            .is_ok_and(|elapsed| elapsed >= ORPHAN_JOB_GRACE))
    };
    if !expired(metadata)? {
        return Ok(false);
    }
    // In-place writes update the payload's timestamp but can leave its parent unchanged.
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != "audio.wav"
            && name != ".in-progress"
            && !name.to_string_lossy().starts_with("source.")
        {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_file() && !crate::durable::is_link(&metadata) && !expired(&metadata)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn cleanup_job_storage(app: &AppHandle) -> Result<(), String> {
    let root = crate::paths::jobs_dir(app)?;
    let conn = open_connection(app)?;
    let result = cleanup_job_storage_in(&conn, &root);
    invalidate_job_storage_cache();
    result
}

pub(crate) fn cleanup_source_audio(job_dir: &Path) -> Result<(), String> {
    for entry in fs::read_dir(job_dir)
        .map_err(|e| format!("Gagal membaca audio sumber untuk cleanup: {e}"))?
    {
        let entry = entry.map_err(|e| format!("Gagal membaca entry audio sumber: {e}"))?;
        if entry.file_name().to_string_lossy().starts_with("source.") {
            // Unlink only direct source files, never recurse into a matching directory.
            match fs::remove_file(entry.path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("Gagal menghapus audio sumber: {error}")),
            }
        }
    }
    Ok(())
}

fn cleanup_result_signature(path: &Path) -> Result<String, String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| format!("Gagal memeriksa hasil history: {e}"))?;
    if !metadata.is_file() || crate::durable::is_link(&metadata) {
        return Err("File history bukan file biasa.".into());
    }
    let modified = metadata
        .modified()
        .and_then(|time| {
            time.duration_since(SystemTime::UNIX_EPOCH)
                .map_err(std::io::Error::other)
        })
        .map_err(|e| format!("Gagal membaca waktu hasil history: {e}"))?;
    Ok(format!(
        "{}:{}:{}",
        metadata.len(),
        modified.as_secs(),
        modified.subsec_nanos()
    ))
}

// Only the pipeline that has just committed a retained-audio result may call
// this without decoding the result again. Any leftover marker/source/checkpoint
// still forces full validation during startup, regardless of the receipt.
pub(crate) fn record_retained_audio_cleanup(job_dir: &Path) -> Result<(), String> {
    let signature = cleanup_result_signature(&job_dir.join("result.json"))?;
    write_export_atomically(
        &mut signature.as_bytes(),
        &job_dir.join(".cleanup-complete"),
    )
}

fn is_export_staging(name: &str) -> bool {
    if name == "result.json.tmp" {
        return true;
    }
    let id = name
        .strip_prefix("transcript.")
        .or_else(|| name.strip_prefix("result."))
        .and_then(|name| name.strip_suffix(".tmp"));
    id.is_some_and(|id| uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id))
}

pub(crate) fn cleanup_export_staging(job_dir: &Path) -> Result<(), String> {
    let mut errors = Vec::new();
    for entry in
        fs::read_dir(job_dir).map_err(|e| format!("Gagal membaca staging transkrip: {e}"))?
    {
        let entry = entry.map_err(|e| format!("Gagal membaca staging transkrip: {e}"))?;
        if !entry.file_name().to_str().is_some_and(is_export_staging) {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => errors.push(format!(
                "Gagal menghapus staging {:?}: {e}",
                entry.file_name()
            )),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn cleanup_committed_job(job_dir: &Path) -> Result<(), String> {
    let mut has_temporary = false;
    let mut has_wav = false;
    for entry in
        fs::read_dir(job_dir).map_err(|e| format!("Gagal memeriksa cleanup history: {e}"))?
    {
        let entry = entry.map_err(|e| format!("Gagal memeriksa artifact history: {e}"))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        has_temporary |= name == ".in-progress"
            || name == ".checkpoints"
            || name.starts_with("source.")
            || is_export_staging(&name);
        has_wav |= name == "audio.wav";
    }
    // No payload needs decoding when there is nothing to delete. A receipt
    // also avoids decoding retained-audio histories on every launch, but never
    // authorizes deletion: new temporary artifacts always require validation.
    let signature = cleanup_result_signature(&job_dir.join("result.json"))?;
    let receipt = job_dir.join(".cleanup-complete");
    if !has_temporary {
        if !has_wav {
            return Ok(());
        }
        let mut bytes = Vec::new();
        if crate::paths::is_regular_file(&receipt) {
            crate::durable::open_regular_read(&receipt)
                .and_then(|file| file.take(256).read_to_end(&mut bytes))
                .map_err(|e| format!("Gagal membaca receipt cleanup: {e}"))?;
            if bytes == signature.as_bytes() {
                return Ok(());
            }
        }
    }
    cleanup_committed_job_artifacts(job_dir)?;
    // An interrupted receipt write is harmless: the next launch validates the
    // result again. Do not rewrite the receipt on the fast path.
    write_export_atomically(&mut signature.as_bytes(), &receipt)
}

fn cleanup_committed_job_artifacts(job_dir: &Path) -> Result<(), String> {
    let marker = job_dir.join(".in-progress");
    let wav = job_dir.join("audio.wav");
    // Only a committed history row authorizes this cleanup. A result file on
    // its own may belong to a rolled-back transaction and must remain resumable.
    let result = read_result_file(job_dir)?;
    // A missing/unreadable result must not authorize deleting recoverable data,
    // including the original download. Validate retention metadata first.
    cleanup_source_audio(job_dir)?;
    crate::checkpoint::cleanup(job_dir)?;
    cleanup_export_staging(job_dir)?;
    if result.audio_path.is_none() {
        match fs::remove_file(&wav) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Gagal membersihkan audio history: {error}")),
        }
    }
    // Keep the marker until all cleanup succeeds; retries also inspect the
    // artifacts themselves to recover jobs whose marker was already removed.
    match fs::remove_file(marker) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Gagal membersihkan marker history: {error}")),
    }
}

pub(crate) fn cleanup_job_storage_in(conn: &Connection, root: &Path) -> Result<(), String> {
    let canonical_root = canonical_jobs_root(root)?;
    let mut warnings = cleanup_pending_deletions(conn, root)?;
    warnings.extend(crate::history_files::cleanup_pending(conn, root)?);
    let removed_transcripts = crate::history_files::removed_transcript_directories(conn, root)?;
    // The committed row owns its directory even when result.json is missing,
    // corrupt or unreadable. Resolve the parent independently of that file.
    let (committed_jobs, reference_warnings) =
        inventory_history_directories(conn, &canonical_root)?;
    let inventory_complete = reference_warnings.is_empty();
    warnings.extend(reference_warnings);
    let entries =
        fs::read_dir(&canonical_root).map_err(|e| format!("Gagal membaca job storage: {e}"))?;
    let now = SystemTime::now();
    for entry in entries {
        let entry = entry.map_err(|e| format!("Gagal membaca entry job storage: {e}"))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| format!("Gagal membaca tipe job storage: {e}"))?;
        if !metadata.is_dir() || crate::durable::is_link(&metadata) {
            continue;
        }
        let canonical_job_dir =
            fs::canonicalize(&path).map_err(|e| format!("Gagal memvalidasi folder job: {e}"))?;
        if canonical_job_dir.parent() != Some(canonical_root.as_path()) {
            continue;
        }
        if committed_jobs.contains(&canonical_job_dir) {
            if removed_transcripts.contains(&canonical_job_dir) {
                continue;
            }
            if let Err(error) = cleanup_committed_job(&canonical_job_dir) {
                warnings.push(format!(
                    "Pembersihan history {} tertunda: {error}",
                    path.display()
                ));
            }
            continue;
        }
        let name = entry.file_name();
        let owned = name
            .to_str()
            .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok_and(|id| id.to_string() == name));
        let has_marker = fs::symlink_metadata(path.join(".in-progress"))
            .is_ok_and(|marker| marker.is_file() && !crate::durable::is_link(&marker));
        if inventory_complete && owned {
            let cleanup = orphan_is_inactive(&path, &metadata, now).and_then(|inactive| {
                if inactive {
                    if has_marker {
                        fs::remove_dir_all(&path)?;
                    } else if fs::read_dir(&path)?.next().is_none() {
                        // A crash before the initial marker may leave an empty
                        // directory. Do not reclaim any unmarked payload.
                        fs::remove_dir(&path)?;
                    }
                }
                Ok(())
            });
            if let Err(error) = cleanup {
                warnings.push(format!(
                    "Gagal membersihkan job storage orphan {}: {error}",
                    path.display()
                ));
            }
        }
    }
    if warnings.is_empty() {
        Ok(())
    } else {
        Err(warnings.join("; "))
    }
}

// Delete intent and rows commit together. Files are removed only after commit;
// interrupted cleanup is replayed at startup, including partially removed folders.
fn queue_history_deletion(
    conn: &mut Connection,
    root: &Path,
    ids: &[i64],
) -> Result<HistoryDeleteOutcome, String> {
    queue_history_deletion_with(conn, root, ids, resolve_job_directory)
}

fn queue_history_deletion_with(
    conn: &mut Connection,
    root: &Path,
    ids: &[i64],
    resolve: impl Fn(&Path, &str) -> Result<Option<PathBuf>, JobDirectoryError>,
) -> Result<HistoryDeleteOutcome, String> {
    let root = canonical_jobs_root(root)?;
    let mut cleanup_warnings = Vec::new();
    if ids.len() > 100 || ids.iter().any(|id| *id <= 0) {
        return Err("Daftar history yang akan dihapus tidak valid.".into());
    }
    let ids = ids.iter().copied().collect::<BTreeSet<_>>();
    let transaction = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| format!("Gagal memulai penghapusan: {e}"))?;
    for id in &ids {
        let path: String = transaction
            .query_row(
                "SELECT result_path FROM history WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .map_err(|e| format!("History {id} tidak ditemukan: {e}"))?;
        let directory = match resolve(&root, &path) {
            Ok(directory) => directory,
            Err(JobDirectoryError::Invalid(error)) => {
                // Explicit row deletion is safe even when ownership of its
                // files cannot be identified. Never queue a path from that row.
                cleanup_warnings.push(format!("History {id} dihapus tanpa menghapus file yang tidak dapat diverifikasi: {error}"));
                None
            }
            Err(JobDirectoryError::Io(error)) => {
                return Err(format!("Gagal menghapus history {id}: {error}"));
            }
        };
        if let Some(dir) = directory {
            let name = dir
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| "Nama folder history tidak valid.".to_string())?;
            transaction
                .execute(
                    "INSERT OR IGNORE INTO pending_job_deletions(job_name) VALUES (?1)",
                    [name],
                )
                .map_err(|e| format!("Gagal menyimpan intent penghapusan: {e}"))?;
        }
        transaction
            .execute(
                "DELETE FROM history_file_deletions WHERE history_id = ?1",
                [id],
            )
            .map_err(|e| format!("Gagal membersihkan status file history: {e}"))?;
        transaction
            .execute("DELETE FROM history WHERE id = ?1", [id])
            .map_err(|e| format!("Gagal menghapus history {id}: {e}"))?;
    }
    transaction
        .commit()
        .map_err(|e| format!("Gagal menyelesaikan penghapusan: {e}"))?;
    Ok(HistoryDeleteOutcome {
        deleted_ids: ids.into_iter().collect(),
        cleanup_warnings,
    })
}

fn pending_job_names(conn: &Connection) -> Result<Vec<String>, String> {
    conn.prepare("SELECT job_name FROM pending_job_deletions")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| format!("Gagal membaca intent penghapusan: {e}"))
}

fn cleanup_pending_deletions(conn: &Connection, root: &Path) -> Result<Vec<String>, String> {
    let names = pending_job_names(conn)?;
    if names.is_empty() {
        return Ok(vec![]);
    }
    let root = canonical_jobs_root(root)?;
    let (live_dirs, reference_warnings) = inventory_history_directories(conn, &root)?;
    if !reference_warnings.is_empty() {
        return Ok(vec![format!(
            "Pembersihan history tertunda karena kepemilikan job tidak dapat diverifikasi: {}",
            reference_warnings.join("; ")
        )]);
    }
    let mut warnings = Vec::new();
    for name in names {
        let cleanup = || -> Result<(), String> {
            if !direct_child_name(&name) {
                return Err("Nama folder pada intent penghapusan tidak aman.".into());
            }
            let target = root.join(&name);
            match fs::symlink_metadata(&target) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("Gagal membaca folder tertunda: {e}")),
                Ok(metadata) => {
                    if crate::durable::is_link(&metadata) || !metadata.is_dir() {
                        return Err("Folder tertunda bukan direktori biasa.".into());
                    }
                    let canonical = fs::canonicalize(&target)
                        .map_err(|e| format!("Gagal memvalidasi folder tertunda: {e}"))?;
                    if canonical.parent() != Some(root.as_path()) || live_dirs.contains(&canonical)
                    {
                        return Err(
                            "Folder tertunda berada di luar storage atau masih dirujuk history."
                                .into(),
                        );
                    }
                    fs::remove_dir_all(&target)
                        .map_err(|e| format!("Gagal membersihkan file history: {e}"))?;
                }
            }
            crate::durable::sync_parent(&target)
                .map_err(|e| format!("Gagal menyinkronkan penghapusan job: {e}"))?;
            conn.execute(
                "DELETE FROM pending_job_deletions WHERE job_name = ?1",
                [&name],
            )
            .map_err(|e| format!("Gagal menyelesaikan intent penghapusan: {e}"))?;
            Ok(())
        };
        if let Err(error) = cleanup() {
            warnings.push(format!(
                "History telah dihapus; pembersihan {name} tertunda: {error}"
            ));
        }
    }
    Ok(warnings)
}

pub fn delete_history(app: &AppHandle, ids: &[i64]) -> Result<HistoryDeleteOutcome, String> {
    let mut conn = open_connection(app)?;
    let root = crate::paths::jobs_dir(app)?;
    let mut outcome = queue_history_deletion(&mut conn, &root, ids)?;
    outcome
        .cleanup_warnings
        .extend(
            cleanup_pending_deletions(&conn, &root).unwrap_or_else(|error| {
                vec![format!(
                    "History telah dihapus; pembersihan tertunda: {error}"
                )]
            }),
        );
    invalidate_job_storage_cache();
    Ok(outcome)
}

pub fn copy_export(app: &AppHandle, source: &str, target: &str) -> Result<(), String> {
    let source_path = PathBuf::from(source);
    if !source_path.exists() {
        return Err("File export sumber sudah tidak tersedia.".into());
    }
    let source_name = source_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| "Nama file export tidak valid.".to_string())?;
    if !matches!(
        source_name,
        "transcript.txt" | "transcript.srt" | "transcript.vtt"
    ) {
        return Err("Source export tidak termasuk file transcript yang diizinkan.".into());
    }
    let canonical_source = fs::canonicalize(&source_path)
        .map_err(|e| format!("Gagal memvalidasi source export: {e}"))?;
    let job_dir = source_path
        .parent()
        .ok_or_else(|| "Folder source export tidak valid.".to_string())?;
    let canonical_job_dir = fs::canonicalize(job_dir)
        .map_err(|e| format!("Gagal memvalidasi folder source export: {e}"))?;
    let canonical_jobs_root = canonical_jobs_root(&crate::paths::jobs_dir(app)?)?;
    if canonical_job_dir.parent() != Some(canonical_jobs_root.as_path())
        || canonical_source.parent() != Some(canonical_job_dir.as_path())
    {
        return Err("Source export berada di luar storage job WhisperTube.".into());
    }
    let target_path = external_export_target(Path::new(target), &crate::paths::app_data_dir(app)?)?;
    if target_path.is_dir() || canonical_source == target_path {
        return Err("Target export tidak valid.".into());
    }
    if let Ok(metadata) = fs::symlink_metadata(&target_path) {
        if crate::durable::is_link(&metadata) || !metadata.is_file() {
            return Err(
                "Target export harus berupa file biasa, bukan symbolic link atau device.".into(),
            );
        }
    }
    if target_path.exists() {
        let canonical_target = fs::canonicalize(&target_path)
            .map_err(|e| format!("Gagal memvalidasi target export: {e}"))?;
        if canonical_target == canonical_source {
            return Err("Target export tidak boleh sama dengan source.".into());
        }
    }
    let target_extension = target_path.extension().and_then(|value| value.to_str());
    let source_extension = Path::new(source_name)
        .extension()
        .and_then(|value| value.to_str());
    if !target_extension
        .zip(source_extension)
        .is_some_and(|(target, source)| target.eq_ignore_ascii_case(source))
    {
        return Err("Ekstensi target export harus sama dengan source.".into());
    }
    let mut input = crate::durable::open_regular_read(&canonical_job_dir.join(source_name))
        .map_err(|e| format!("Gagal membuka source export: {e}"))?;
    write_export_atomically(&mut input, &target_path)
}

pub(crate) fn external_export_target(target: &Path, app_root: &Path) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or("Folder target export tidak valid.")?;
    let name = target
        .file_name()
        .ok_or("Nama file target export tidak valid.")?;
    let parent = fs::canonicalize(parent)
        .map_err(|e| format!("Gagal memvalidasi folder target export: {e}"))?;
    let app_root = fs::canonicalize(app_root)
        .map_err(|e| format!("Gagal memvalidasi folder data aplikasi: {e}"))?;
    if parent.starts_with(&app_root) {
        return Err("Pilih target export di luar folder data WhisperTube.".into());
    }
    Ok(parent.join(name))
}

fn write_export_atomically(input: &mut impl Read, target: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "Folder target export tidak valid.".to_string())?;
    let permissions = match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_file() && !crate::durable::is_link(&metadata) => {
            if metadata.permissions().readonly() {
                return Err("Target export bersifat read-only.".into());
            }
            Some(metadata.permissions())
        }
        Ok(_) => return Err("Target export harus berupa file biasa.".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("Gagal memeriksa target export: {error}")),
    };
    // A sibling is on the same filesystem, so rename publishes a complete file
    // without truncating the existing destination during a failed copy.
    let temporary = parent.join(format!(".whispertube-export-{}.tmp", uuid::Uuid::new_v4()));
    let output = create_export_staging(&temporary, permissions.as_ref().map(|_| target))
        .map_err(|e| format!("Gagal membuat staging export: {e}"))?;
    let result = (|| -> std::io::Result<()> {
        let mut output = output;
        #[cfg(unix)]
        if permissions.is_some() {
            crate::export_permissions::preserve(target, &output).map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("Gagal mempertahankan izin target export: {error}"),
                )
            })?;
        }
        let size = std::io::copy(
            &mut (&mut *input).take(MAX_TRANSCRIPT_RESULT_BYTES),
            &mut output,
        )?;
        if size == MAX_TRANSCRIPT_RESULT_BYTES && input.read(&mut [0])? != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "File export melebihi batas ukuran aman.",
            ));
        }
        #[cfg(windows)]
        if let Some(permissions) = permissions {
            output.set_permissions(permissions)?;
        }
        output.sync_all()?;
        drop(output);
        crate::durable::publish(&temporary, target)
    })();
    if let Err(error) = result {
        let cleanup = match fs::remove_file(&temporary) {
            Ok(()) => String::new(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => format!(
                " Staging {} belum dibersihkan: {error}",
                temporary.display()
            ),
        };
        return Err(format!("Gagal menyimpan export: {error}.{cleanup}"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn create_export_staging(
    path: &Path,
    _existing_target: Option<&Path>,
) -> std::io::Result<fs::File> {
    crate::export_permissions::create_private(path)
}

#[cfg(windows)]
fn create_export_staging(path: &Path, existing_target: Option<&Path>) -> std::io::Result<fs::File> {
    use std::{
        ffi::c_void,
        io,
        os::windows::{
            ffi::OsStrExt,
            fs::MetadataExt,
            io::{FromRawHandle, OwnedHandle},
        },
    };
    let Some(target) = existing_target else {
        return fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path);
    };
    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        descriptor: *mut c_void,
        inherit: i32,
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetFileSecurityW(
            path: *const u16,
            information: u32,
            descriptor: *mut c_void,
            size: u32,
            needed: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetVolumePathNameW(path: *const u16, root: *mut u16, root_length: u32) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_length: u32,
            serial: *mut u32,
            maximum_component_length: *mut u32,
            flags: *mut u32,
            filesystem: *mut u16,
            filesystem_length: u32,
        ) -> i32;
        fn CreateFileW(
            path: *const u16,
            access: u32,
            share: u32,
            security: *const SecurityAttributes,
            disposition: u32,
            attributes: u32,
            template: *mut c_void,
        ) -> *mut c_void;
    }
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut units = path.as_os_str().encode_wide().collect::<Vec<_>>();
        if units.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Path export mengandung NUL.",
            ));
        }
        units.push(0);
        Ok(units)
    }
    fn volume_has_no_persistent_acls(path: &[u16]) -> bool {
        const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;
        let mut root = vec![0; 32_768];
        let mut flags = 0;
        // SAFETY: path is NUL-terminated and root is writable for the stated length.
        if unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return false;
        }
        // SAFETY: root is NUL-terminated by the successful call above. Only the
        // filesystem flags are requested, and flags points to writable storage.
        let success = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                std::ptr::null_mut(),
                0,
            )
        };
        success != 0 && flags & FILE_PERSISTENT_ACLS == 0
    }
    // Canonical paths also supply the verbatim prefix for long Windows paths.
    let target = fs::canonicalize(target)?;
    let attributes = fs::metadata(&target)?.file_attributes();
    let target = wide(&target)?;
    if volume_has_no_persistent_acls(&target) {
        return fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path);
    }
    let parent = fs::canonicalize(path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Folder staging tidak valid.")
    })?)?;
    let temporary = wide(&parent.join(path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Nama staging tidak valid.")
    })?))?;
    let mut needed = 0;
    // SAFETY: the first call requests only a buffer size; target is NUL-terminated.
    let success =
        unsafe { GetFileSecurityW(target.as_ptr(), 4, std::ptr::null_mut(), 0, &mut needed) };
    if success == 0 && io::Error::last_os_error().raw_os_error() != Some(122) {
        return Err(io::Error::last_os_error());
    }
    if needed == 0 || needed > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Ukuran ACL export tidak valid.",
        ));
    }
    // DWORD alignment is required for the self-relative security descriptor.
    let mut descriptor = vec![0u32; (needed as usize).div_ceil(4)];
    // SAFETY: descriptor is aligned and has at least needed writable bytes.
    if unsafe {
        GetFileSecurityW(
            target.as_ptr(),
            4,
            descriptor.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let security = SecurityAttributes {
        length: std::mem::size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.as_mut_ptr().cast(),
        inherit: 0,
    };
    // Apply the target's DACL at creation, before any transcript bytes exist.
    // Preserve EFS encryption when the destination file was individually encrypted.
    // SAFETY: all pointers are live for the call; CREATE_NEW cannot clobber a
    // pre-existing staging file, and the returned handle is uniquely owned.
    let handle = unsafe {
        CreateFileW(
            temporary.as_ptr(),
            0x40000000,
            1,
            &security,
            1,
            0x80 | (attributes & 0x4000),
            std::ptr::null_mut(),
        )
    };
    if handle as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW succeeded and transfers an owned, non-inherited handle.
    Ok(fs::File::from(unsafe {
        OwnedHandle::from_raw_handle(handle)
    }))
}

pub fn reveal_audio(app: &AppHandle, audio_path: &str) -> Result<(), String> {
    let path = PathBuf::from(audio_path);
    if path.file_name() != Some(OsStr::new("audio.wav")) {
        return Err("Path audio tidak valid.".into());
    }
    let metadata =
        fs::symlink_metadata(&path).map_err(|e| format!("File audio tidak ditemukan: {e}"))?;
    if !metadata.is_file() || crate::durable::is_link(&metadata) {
        return Err("Audio history harus berupa file biasa.".into());
    }
    let canonical_path =
        fs::canonicalize(&path).map_err(|e| format!("File audio tidak ditemukan: {e}"))?;
    let canonical_job_dir = canonical_path
        .parent()
        .ok_or_else(|| "Folder audio tidak valid.".to_string())?;
    let canonical_jobs_root = canonical_jobs_root(&crate::paths::jobs_dir(app)?)?;
    if canonical_job_dir.parent() != Some(canonical_jobs_root.as_path())
        || canonical_path.file_name() != Some(OsStr::new("audio.wav"))
    {
        return Err("File audio berada di luar storage job WhisperTube.".into());
    }
    app.opener()
        .reveal_item_in_dir(canonical_path)
        .map_err(|e| format!("Gagal membuka lokasi audio: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::decode_history_result;
    use super::{
        cleanup_job_storage_in, cleanup_pending_deletions, cleanup_source_audio, initialize_schema,
        queue_history_deletion,
    };
    use crate::types::MAX_TRANSCRIPT_RESULT_BYTES;
    use rusqlite::Connection;
    use std::{fs, io::Read, path::PathBuf};

    struct Fixture {
        root: PathBuf,
        database: PathBuf,
    }

    #[test]
    fn quota_scan_ignores_a_fragment_renamed_after_enumeration() {
        let root = tempfile::tempdir().unwrap();
        let fragment = root
            .path()
            .join("source.http_dash_segments.140.NA.m4a.part-Frag34.part");
        fs::write(&fragment, b"fragment").unwrap();
        let entry = fs::read_dir(root.path()).unwrap().next().unwrap().unwrap();
        let finished = fragment.with_extension("");
        fs::rename(&fragment, &finished).unwrap();

        assert_eq!(super::storage_entry_bytes(&entry.path()).unwrap(), 0);
        assert_eq!(super::storage_tree_bytes(root.path()).unwrap(), 8);
    }

    #[test]
    fn quota_scan_propagates_other_metadata_errors() {
        let root = tempfile::tempdir().unwrap();
        let invalid = root.path().join("invalid\0name");
        let error = fs::symlink_metadata(&invalid).unwrap_err();
        assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            super::storage_entry_bytes(&invalid).unwrap_err(),
            format!("Gagal membaca metadata job storage: {error}")
        );
    }

    #[test]
    fn bundled_sqlite_meets_the_wal_security_floor() {
        assert!(rusqlite::version_number() >= 3_054_000);
    }

    #[test]
    fn history_cursor_seeks_by_primary_key_and_skips_newer_rows() {
        let conn = Connection::open_in_memory().unwrap();
        initialize_schema(&conn).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM ids WHERE id < 240)
             INSERT INTO history (id, title, channel, source_url, created_at, duration, language,
                                  model, backend, result_path)
             SELECT id, 'title', '', '', '', 0, '', '', '', '' FROM ids;",
        )
        .unwrap();
        let first = super::list_history_in(&conn, None, true).unwrap();
        assert_eq!(first.items[0].id, 240);
        assert!(first.has_more);
        assert_eq!(first.total_count, Some(240));
        let cursor = first.items.last().unwrap().id;
        conn.execute("DELETE FROM history WHERE id = ?1", [cursor - 1])
            .unwrap();
        let next = super::list_history_in(&conn, Some(cursor), false).unwrap();
        assert_eq!(next.items[0].id, cursor - 2);
        assert_eq!(next.total_count, None);
        assert_eq!(
            super::list_history_in(&conn, None, true)
                .unwrap()
                .total_count,
            Some(239)
        );
        let plan: String = conn
            .query_row(
                &format!("EXPLAIN QUERY PLAN {}", super::NEXT_HISTORY_PAGE_SQL),
                [101, cursor],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("SEARCH history USING INTEGER PRIMARY KEY"),
            "{plan}"
        );
    }

    #[test]
    fn history_database_rejects_non_regular_recovery_files() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("whispertube.db");
        super::initialize_database_file(&db).unwrap();
        fs::create_dir(root.path().join("whispertube.db-wal")).unwrap();
        let error = super::initialize_database_file(&db).unwrap_err();
        assert!(error.contains("bukan file biasa"));
        assert!(db.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn history_database_rejects_symlink_even_when_target_is_a_regular_database() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("whispertube.db");
        let separate_database = root.path().join("separate.db");
        super::initialize_database_file(&separate_database).unwrap();
        let original = fs::read(&separate_database).unwrap();
        std::os::unix::fs::symlink(&separate_database, &database).unwrap();
        assert!(super::initialize_database_file(&database).is_err());
        assert_eq!(fs::read(separate_database).unwrap(), original);
    }

    #[test]
    fn startup_preserves_corrupt_database_and_orphaned_recovery_files() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("whispertube.db");
        let journal = root.path().join("whispertube.db-journal");
        let previous = b"existing recovery data";
        fs::write(&journal, previous).unwrap();
        assert!(super::initialize_database_file(&db).is_err());
        assert!(!db.exists());
        assert_eq!(fs::read(&journal).unwrap(), previous);

        fs::remove_file(journal).unwrap();
        let corrupt = b"existing corrupt history database";
        fs::write(&db, corrupt).unwrap();
        assert!(super::initialize_database_file(&db).is_err());
        assert_eq!(fs::read(&db).unwrap(), corrupt);

        fs::remove_file(&db).unwrap();
        super::initialize_database_file(&db).unwrap();
        assert!(db.is_file());
    }

    #[test]
    fn legacy_sqlite_database_preserves_history_and_transactions_after_upgrade() {
        let fixture = Fixture::new();
        // Created by rusqlite 0.32.1, before the bundled SQLite upgrade.
        fs::write(
            &fixture.database,
            include_bytes!("../tests/fixtures/history-rusqlite-0.32.db"),
        )
        .unwrap();
        let mut conn = Connection::open(&fixture.database).unwrap();
        super::configure_connection(&conn).unwrap();
        initialize_schema(&conn).unwrap();
        let row: (i64, String, f64, String) = conn
            .query_row(
                "SELECT id,title,duration,result_path FROM history",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                41,
                "Riwayat lama — 中文".into(),
                12.5,
                "fixture-job/result.json".into()
            )
        );
        let transaction = conn.transaction().unwrap();
        transaction
            .execute("UPDATE history SET title='uncommitted' WHERE id=41", [])
            .unwrap();
        drop(transaction);
        assert_eq!(fixture.insert(&conn, "next"), 42);
        drop(conn);

        let conn = fixture.open();
        assert_eq!(
            conn.query_row("SELECT title FROM history WHERE id=41", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "Riwayat lama — 中文"
        );
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
        let intents = conn
            .prepare("SELECT kind,pending FROM history_file_deletions ORDER BY kind")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(intents, [("audio".into(), 0), ("transcript".into(), 1)]);
        assert_eq!(
            conn.query_row("SELECT job_name FROM pending_job_deletions", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "fixture-orphan"
        );
    }

    #[test]
    fn reference_lookup_retains_containment_and_missing_job_behavior() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        fixture.insert(&conn, "complete");
        fixture.insert(&conn, "missing");
        fs::remove_dir_all(fixture.root.join("missing")).unwrap();
        let referenced = super::referenced_job_directories_in(&conn, &fixture.root).unwrap();
        assert_eq!(
            referenced,
            std::collections::HashSet::from([
                fs::canonicalize(fixture.root.join("complete")).unwrap(),
            ])
        );
        let bad_id = fixture.insert(&conn, "bad");
        let bad_path = fixture.root.parent().unwrap().join("result.json");
        conn.execute(
            "UPDATE history SET result_path = ?1 WHERE id = ?2",
            rusqlite::params![bad_path.to_str().unwrap(), bad_id],
        )
        .unwrap();
        assert!(super::job_dir_for_result_in(&fixture.root, bad_path.to_str().unwrap()).is_err());
        assert!(
            super::referenced_job_directories_before(&conn, &fixture.root, None, true).is_err()
        );
        assert_eq!(
            super::referenced_job_directories_in(&conn, &fixture.root).unwrap(),
            referenced
        );
        let orphan = fixture.root.join("uncertain");
        fs::create_dir(&orphan).unwrap();
        expire_job(&orphan);
        assert!(cleanup_job_storage_in(&conn, &fixture.root).is_err());
        assert!(orphan.is_dir());
    }

    #[test]
    fn metadata_only_history_survives_missing_job_payload() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let id = fixture.insert(&conn, "missing");
        fs::remove_dir_all(fixture.root.join("missing")).unwrap();
        conn.execute(
            "INSERT INTO history_file_deletions(history_id,kind,pending) VALUES (?1,'transcript',0)",
            [id],
        )
        .unwrap();
        let result = super::load_history_in(&conn, &fixture.root, id).unwrap();
        assert_eq!(result.history_id, id);
        assert!(!result.transcript_available);
        assert!(result.audio_path.is_none());
    }

    #[test]
    fn export_target_cannot_replace_files_from_another_local_job() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("app");
        let job = storage.join("jobs").join("other");
        fs::create_dir_all(&job).unwrap();
        assert!(super::external_export_target(&job.join("transcript.txt"), &storage).is_err());
        let target = root.path().join("transcript.txt");
        assert_eq!(
            super::external_export_target(&target, &storage).unwrap(),
            fs::canonicalize(root.path())
                .unwrap()
                .join("transcript.txt")
        );
    }

    #[test]
    fn relocated_history_uses_local_job_identity_and_rebases_export_paths() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let job_id = uuid::Uuid::new_v4().to_string();
        let job = fixture.completed_job(&conn, &job_id, true);
        let id = conn.last_insert_rowid();
        let old_jobs = fixture.root.join("old-profile").join("jobs");
        let old_path = old_jobs.join(&job_id).join("result.json");
        conn.execute(
            "UPDATE history SET result_path=?1 WHERE id=?2",
            rusqlite::params![old_path.to_str().unwrap(), id],
        )
        .unwrap();
        expire_job(&job);
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        let canonical = fs::canonicalize(&job).unwrap();
        for stored in [
            old_path.to_string_lossy().into_owned(),
            format!(r"Z:\old-profile\jobs\{job_id}\result.json"),
            format!("/old-profile/jobs/{job_id}/result.json"),
            format!("{job_id}/result.json"),
        ] {
            conn.execute(
                "UPDATE history SET result_path=?1 WHERE id=?2",
                rusqlite::params![stored, id],
            )
            .unwrap();
            let result = super::load_history_in(&conn, &fixture.root, id).unwrap();
            assert_eq!(result.history_id, id);
            assert_eq!(
                PathBuf::from(result.txt_path),
                canonical.join("transcript.txt")
            );
            assert_eq!(
                result.audio_path.map(PathBuf::from),
                Some(canonical.join("audio.wav"))
            );
        }
        assert!(job.join("result.json").is_file());
    }

    #[test]
    fn pending_deletion_is_ineligible_for_cache_even_before_cleanup_can_run() {
        let fixture = Fixture::new();
        let mut conn = fixture.open();
        let id = fixture.insert(&conn, "pending");
        queue_history_deletion(&mut conn, &fixture.root, &[id]).unwrap();
        let pending = fs::canonicalize(fixture.root.join("pending")).unwrap();
        assert!(!super::inventory_history_directories(
            &conn,
            &fs::canonicalize(&fixture.root).unwrap()
        )
        .unwrap()
        .0
        .contains(&pending));
        assert!(super::referenced_job_directories_in(&conn, &fixture.root)
            .unwrap()
            .contains(&pending));
    }
    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("history-delete-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&root).unwrap();
            Self {
                database: root.join("history.db"),
                root,
            }
        }
        fn open(&self) -> Connection {
            let conn = Connection::open(&self.database).unwrap();
            initialize_schema(&conn).unwrap();
            conn
        }
        fn insert(&self, conn: &Connection, name: &str) -> i64 {
            let dir = self.root.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("result.json"), b"result").unwrap();
            conn.execute("INSERT INTO history(title,channel,source_url,created_at,duration,language,model,backend,result_path)
                VALUES ('title','channel','url','date',1,'id','base','cpu',?1)",
                [dir.join("result.json").to_str().unwrap()]).unwrap();
            conn.last_insert_rowid()
        }

        fn completed_job(&self, conn: &Connection, name: &str, keep_audio: bool) -> PathBuf {
            let id = self.insert(conn, name);
            let job = self.root.join(name);
            let result = crate::types::TranscriptResult {
                audio_recovered: false,
                audio_cleanup_pending: false,
                history_id: id,
                title: "title".into(),
                channel: "channel".into(),
                language: "id".into(),
                duration: 1.0,
                source_duration: None,
                model: "base".into(),
                backend: "cpu".into(),
                segments: vec![],
                text: "saved transcript".into(),
                txt_path: job.join("transcript.txt").to_string_lossy().into_owned(),
                srt_path: job.join("transcript.srt").to_string_lossy().into_owned(),
                vtt_path: job.join("transcript.vtt").to_string_lossy().into_owned(),
                audio_path: keep_audio
                    .then(|| job.join("audio.wav").to_string_lossy().into_owned()),
                transcript_available: true,
            };
            fs::write(
                job.join("result.json"),
                serde_json::to_vec(&result).unwrap(),
            )
            .unwrap();
            for extension in ["txt", "srt", "vtt"] {
                fs::write(job.join(format!("transcript.{extension}")), b"saved export").unwrap();
            }
            fs::write(job.join("audio.wav"), b"saved audio").unwrap();
            fs::write(job.join(".in-progress"), b"checkpoint").unwrap();
            fs::create_dir(job.join(".checkpoints")).unwrap();
            fs::write(job.join(".checkpoints/0000.json"), b"saved chunk").unwrap();
            job
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn history_storage_rejects_a_junction_root_before_use() {
        let container = tempfile::tempdir().unwrap();
        let ordinary = container.path().join("ordinary");
        let linked = container.path().join("jobs");
        fs::create_dir(&ordinary).unwrap();
        let status = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command", "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:WHISPERTUBE_TEST_JOBS -Target $env:WHISPERTUBE_TEST_ORDINARY | Out-Null"])
            .env("WHISPERTUBE_TEST_JOBS", &linked)
            .env("WHISPERTUBE_TEST_ORDINARY", &ordinary)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(super::canonical_jobs_root(&linked).is_err());
        assert!(crate::durable::create_private_dir_all(&linked).is_err());
        assert!(super::canonical_jobs_root(&ordinary).is_ok());
    }

    #[test]
    fn oversize_export_preserves_the_previous_destination() {
        let fixture = Fixture::new();
        let target = fixture.root.join("old.txt");
        fs::write(&target, b"previous").unwrap();
        let mut input = std::io::repeat(0).take(super::MAX_TRANSCRIPT_RESULT_BYTES + 1);
        assert!(super::write_export_atomically(&mut input, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"previous");
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    }

    #[test]
    fn deleting_invalid_metadata_unblocks_pending_cleanup_without_queuing_its_path() {
        let fixture = Fixture::new();
        let mut conn = fixture.open();
        let valid = fixture.insert(&conn, "valid");
        let invalid = fixture.insert(&conn, "preserved");
        conn.execute(
            "UPDATE history SET result_path='untrusted/location/result.json' WHERE id=?1",
            [invalid],
        )
        .unwrap();
        queue_history_deletion(&mut conn, &fixture.root, &[valid]).unwrap();
        assert!(!cleanup_pending_deletions(&conn, &fixture.root)
            .unwrap()
            .is_empty());
        let outcome = queue_history_deletion(&mut conn, &fixture.root, &[invalid]).unwrap();
        assert_eq!(outcome.deleted_ids, [invalid]);
        assert_eq!(outcome.cleanup_warnings.len(), 1);
        assert!(cleanup_pending_deletions(&conn, &fixture.root)
            .unwrap()
            .is_empty());
        assert!(!fixture.root.join("valid").exists());
        assert!(fixture.root.join("preserved/result.json").is_file());
    }

    #[test]
    fn temporary_validation_error_preserves_history_for_retry() {
        let fixture = Fixture::new();
        let mut conn = fixture.open();
        let first = fixture.insert(&conn, "first");
        let retry = fixture.insert(&conn, "retry");

        let error = super::queue_history_deletion_with(
            &mut conn,
            &fixture.root,
            &[first, retry],
            |root, stored| {
                if std::path::Path::new(stored)
                    .parent()
                    .is_some_and(|path| path.ends_with("retry"))
                {
                    return Err(super::JobDirectoryError::Io("fixture access denied".into()));
                }
                super::resolve_job_directory(root, stored)
            },
        )
        .unwrap_err();
        assert!(error.contains(&format!("Gagal menghapus history {retry}")));
        assert!(error.contains("fixture access denied"));
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM pending_job_deletions", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
        assert!(fixture.root.join("first/result.json").is_file());
        assert!(fixture.root.join("retry/result.json").is_file());

        let outcome = queue_history_deletion(&mut conn, &fixture.root, &[first, retry]).unwrap();
        assert_eq!(outcome.deleted_ids, [first, retry]);
        assert!(outcome.cleanup_warnings.is_empty());
        assert!(cleanup_pending_deletions(&conn, &fixture.root)
            .unwrap()
            .is_empty());
        assert!(!fixture.root.join("first").exists());
        assert!(!fixture.root.join("retry").exists());
    }

    #[test]
    fn whole_history_deletion_removes_partial_file_intents_in_the_same_transaction() {
        let fixture = Fixture::new();
        let mut conn = fixture.open();
        let job = fixture.completed_job(&conn, "partial", true);
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(job.join("result.json")).unwrap()).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("transcriptAvailable");
        assert!(
            decode_history_result(&serde_json::to_vec(&legacy).unwrap())
                .unwrap()
                .transcript_available
        );
        assert!(decode_history_result(&serde_json::to_vec(&legacy).unwrap())
            .unwrap()
            .source_duration
            .is_none());
        legacy["sourceDuration"] = serde_json::json!(60.0);
        let decoded = decode_history_result(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(decoded.duration, 1.0);
        assert_eq!(decoded.source_duration, Some(60.0));
        conn.execute(
            "INSERT INTO history_file_deletions(history_id,kind) VALUES (1,'transcript')",
            [],
        )
        .unwrap();
        queue_history_deletion(&mut conn, &fixture.root, &[1]).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history_file_deletions", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(crate::history_files::cleanup_pending(&conn, &fixture.root)
            .unwrap()
            .is_empty());
        assert!(cleanup_pending_deletions(&conn, &fixture.root)
            .unwrap()
            .is_empty());
        assert!(!job.exists());
    }

    fn expire_job(path: &std::path::Path) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                expire_mtime(&entry.path());
            }
        }
        expire_mtime(path);
    }

    fn expire_mtime(path: &std::path::Path) {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x02000000); // FILE_FLAG_BACKUP_SEMANTICS opens a directory.
        }
        #[cfg(not(windows))]
        options.write(false);
        options
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600),
            ))
            .unwrap();
    }

    #[test]
    fn old_orphan_with_recent_partial_download_survives_startup_cleanup() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let orphan = fixture.root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&orphan).unwrap();
        fs::write(orphan.join(".in-progress"), b"job marker").unwrap();
        let partial = orphan.join("source.webm.part");
        fs::write(&partial, b"initial bytes").unwrap();
        expire_job(&orphan);
        fs::write(&partial, b"recent bytes").unwrap();
        // Set this explicitly so the fixture represents an old parent on every filesystem.
        expire_mtime(&orphan);
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert_eq!(fs::read(&partial).unwrap(), b"recent bytes");

        expire_job(&orphan);
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert!(!orphan.exists());
    }

    #[test]
    fn startup_recovers_committed_cleanup_and_preserves_retained_audio_and_exports() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let discard = fixture.completed_job(&conn, "discard", false);
        let retain = fixture.completed_job(&conn, "retain", true);
        let no_marker = fixture.completed_job(&conn, "no-marker", false);
        // A cleanup failure may have been logged before commit() removed the marker.
        fs::remove_file(no_marker.join(".in-progress")).unwrap();
        // Recover both fresh and expired committed jobs without the orphan grace.
        expire_job(&discard);
        drop(conn);
        let conn = fixture.open();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert!(!discard.join("audio.wav").exists());
        assert!(!no_marker.join("audio.wav").exists());
        assert_eq!(fs::read(retain.join("audio.wav")).unwrap(), b"saved audio");
        for job in [&discard, &retain, &no_marker] {
            assert!(!job.join(".checkpoints").exists());
            assert!(!job.join(".in-progress").exists());
            assert!(job.join("result.json").exists());
            for extension in ["txt", "srt", "vtt"] {
                assert_eq!(
                    fs::read(job.join(format!("transcript.{extension}"))).unwrap(),
                    b"saved export"
                );
            }
        }
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
    }

    #[test]
    fn startup_removes_legacy_result_staging_from_a_committed_retry() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let job = fixture.completed_job(&conn, "retried-job", true);
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert!(job.join(".cleanup-complete").exists());

        let legacy_staging = job.join("result.json.tmp");
        let unrelated = job.join("result.notes.tmp");
        fs::write(&legacy_staging, b"legacy transcript staging").unwrap();
        fs::write(&unrelated, b"unrecognized file").unwrap();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();

        assert!(!legacy_staging.exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"unrecognized file");
        assert_eq!(fs::read(job.join("audio.wav")).unwrap(), b"saved audio");
        assert_eq!(
            super::read_result_file(&job).unwrap().text,
            "saved transcript"
        );
    }

    #[test]
    fn changed_retention_metadata_invalidates_cleanup_receipt() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let job = fixture.completed_job(&conn, "retained", true);
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        let original = fs::read(job.join("result.json")).unwrap();
        fs::write(job.join("result.json"), b"{corrupt").unwrap();
        assert!(cleanup_job_storage_in(&conn, &fixture.root).is_err());
        assert!(job.join("audio.wav").exists());
        let mut result: crate::types::TranscriptResult = serde_json::from_slice(&original).unwrap();
        result.audio_path = None;
        fs::write(
            job.join("result.json"),
            serde_json::to_vec(&result).unwrap(),
        )
        .unwrap();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert!(!job.join("audio.wav").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_receipt_cannot_overwrite_a_symlink_target() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let job = fixture.completed_job(&conn, "retained", true);
        let outside = fixture.root.join("unrelated.txt");
        fs::write(&outside, b"preserve").unwrap();
        std::os::unix::fs::symlink(&outside, job.join(".cleanup-complete")).unwrap();
        assert!(cleanup_job_storage_in(&conn, &fixture.root).is_err());
        assert_eq!(fs::read(outside).unwrap(), b"preserve");
        assert!(job.join("audio.wav").exists());
    }

    #[cfg(windows)]
    #[test]
    fn freshly_committed_retained_job_needs_no_payload_read_on_first_startup() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let conn = fixture.open();
        let job = fixture.completed_job(&conn, "new-retained", true);
        crate::checkpoint::cleanup(&job).unwrap();
        super::record_retained_audio_cleanup(&job).unwrap();
        fs::remove_file(job.join(".in-progress")).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(job.join("result.json"))
            .unwrap();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert!(job.join("audio.wav").exists());
        drop(lock);
    }

    #[cfg(windows)]
    #[test]
    fn clean_history_skips_payload_reads_but_new_artifacts_force_validation() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let conn = fixture.open();
        let job = fixture.completed_job(&conn, "retained", true);
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(job.join("result.json"))
            .unwrap();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        fs::write(job.join("source.webm"), b"recoverable").unwrap();
        assert!(cleanup_job_storage_in(&conn, &fixture.root).is_err());
        assert!(job.join("source.webm").exists());
        drop(lock);
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert!(!job.join("source.webm").exists());
        assert!(job.join("audio.wav").exists());
    }

    #[test]
    fn startup_removes_leftover_sources_only_from_committed_jobs() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let discard = fixture.completed_job(&conn, "discard", false);
        let retain = fixture.completed_job(&conn, "retain", true);
        // Simulate a completed retry that already removed every other temporary artifact.
        for job in [&discard, &retain] {
            fs::remove_file(job.join(".in-progress")).unwrap();
            fs::remove_dir_all(job.join(".checkpoints")).unwrap();
            fs::write(job.join("source.webm"), b"leftover download").unwrap();
            fs::write(job.join("source.webm.part"), b"leftover fragment").unwrap();
        }
        fs::remove_file(discard.join("audio.wav")).unwrap();
        let pending = fixture.root.join("pending");
        fs::create_dir(&pending).unwrap();
        fs::write(pending.join("source.webm"), b"resumable download").unwrap();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        for job in [&discard, &retain] {
            assert!(!job.join("source.webm").exists());
            assert!(!job.join("source.webm.part").exists());
            assert_eq!(
                fs::read(job.join("transcript.txt")).unwrap(),
                b"saved export"
            );
            assert!(job.join("result.json").exists());
        }
        assert_eq!(fs::read(retain.join("audio.wav")).unwrap(), b"saved audio");
        assert_eq!(
            fs::read(pending.join("source.webm")).unwrap(),
            b"resumable download"
        );
    }

    #[test]
    fn source_cleanup_reports_failure_without_recursing_and_can_be_retried() {
        let fixture = Fixture::new();
        let blocked = fixture.root.join("source.webm");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("preserve.txt"), b"preserve").unwrap();
        assert!(cleanup_source_audio(&fixture.root).is_err());
        assert_eq!(fs::read(blocked.join("preserve.txt")).unwrap(), b"preserve");
        fs::remove_dir_all(&blocked).unwrap();
        fs::write(&blocked, b"download").unwrap();
        cleanup_source_audio(&fixture.root).unwrap();
        cleanup_source_audio(&fixture.root).unwrap();
        assert!(!blocked.exists());
    }

    #[cfg(windows)]
    #[test]
    fn source_cleanup_retries_after_a_lock_with_ready_audio_preserved() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = Fixture::new();
        let source = fixture.root.join("source.webm");
        let wav = fixture.root.join("audio.wav");
        let metadata = fixture.root.join(".audio-cache.json");
        fs::write(&source, b"download").unwrap();
        fs::write(&wav, b"completed WAV").unwrap();
        fs::write(&metadata, br#"{"audio_ready":true}"#).unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&source)
            .unwrap();
        assert!(cleanup_source_audio(&fixture.root).is_err());
        drop(lock);
        cleanup_source_audio(&fixture.root).unwrap();
        cleanup_source_audio(&fixture.root).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read(&wav).unwrap(), b"completed WAV");
        assert_eq!(fs::read(&metadata).unwrap(), br#"{"audio_ready":true}"#);
    }

    #[test]
    fn pending_deletion_warning_does_not_block_orphan_expiry_or_committed_cleanup() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        conn.execute("INSERT INTO pending_job_deletions VALUES ('../unsafe')", [])
            .unwrap();
        let committed = fixture.completed_job(&conn, "committed", false);
        let unrelated = fixture.root.join("expired-non-job");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join(".in-progress"), b"unrelated marker").unwrap();
        expire_job(&unrelated);
        let unmarked = fixture.root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&unmarked).unwrap();
        fs::write(unmarked.join("unknown.txt"), b"unrecognized user data").unwrap();
        expire_job(&unmarked);
        let empty = fixture.root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&empty).unwrap();
        expire_job(&empty);
        let expired = fixture.root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&expired).unwrap();
        fs::write(expired.join(".in-progress"), b"job marker").unwrap();
        fs::write(expired.join("audio.wav"), b"expired audio").unwrap();
        expire_job(&expired);
        // Even a result file cannot authorize cleanup without a committed row.
        let recent = fixture.root.join("recent");
        fs::create_dir(&recent).unwrap();
        fs::copy(committed.join("result.json"), recent.join("result.json")).unwrap();
        fs::write(recent.join("audio.wav"), b"resumable audio").unwrap();
        let error = cleanup_job_storage_in(&conn, &fixture.root).unwrap_err();
        assert!(error.contains("Nama folder pada intent penghapusan tidak aman"));
        assert!(!expired.exists());
        assert!(unrelated.exists());
        assert_eq!(
            fs::read(unmarked.join("unknown.txt")).unwrap(),
            b"unrecognized user data"
        );
        assert!(!empty.exists());
        assert!(!committed.join("audio.wav").exists());
        assert_eq!(
            fs::read(recent.join("audio.wav")).unwrap(),
            b"resumable audio"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM pending_job_deletions", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn failed_committed_cleanup_is_retried_after_reopen() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let job = fixture.completed_job(&conn, "job", false);
        fs::remove_dir_all(job.join(".checkpoints")).unwrap();
        fs::write(job.join(".checkpoints"), b"blocked").unwrap();
        assert!(cleanup_job_storage_in(&conn, &fixture.root).is_err());
        assert!(job.join(".in-progress").exists());
        assert!(job.join("audio.wav").exists());
        drop(conn);
        fs::remove_file(job.join(".checkpoints")).unwrap();
        let conn = fixture.open();
        cleanup_job_storage_in(&conn, &fixture.root).unwrap();
        assert!(!job.join("audio.wav").exists());
        assert!(!job.join(".in-progress").exists());
        assert!(job.join("result.json").exists());
    }

    #[test]
    fn unreadable_retention_metadata_preserves_audio_and_does_not_block_other_jobs() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        let broken = fixture.completed_job(&conn, "broken", true);
        let healthy = fixture.completed_job(&conn, "healthy", false);
        fs::write(broken.join("result.json"), b"{truncated").unwrap();
        assert!(cleanup_job_storage_in(&conn, &fixture.root).is_err());
        assert!(broken.join("audio.wav").exists());
        assert!(broken.join(".checkpoints").exists());
        assert!(broken.join(".in-progress").exists());
        assert!(!healthy.join("audio.wav").exists());
        assert!(!healthy.join(".checkpoints").exists());
    }

    #[test]
    fn expired_committed_jobs_with_missing_or_invalid_results_keep_recoverable_files() {
        let fixture = Fixture::new();
        let conn = fixture.open();
        for name in ["missing", "corrupt", "directory"] {
            let job = fixture.completed_job(&conn, name, true);
            fs::write(job.join("source.webm"), b"recoverable source").unwrap();
            fs::remove_file(job.join("result.json")).unwrap();
            match name {
                "corrupt" => fs::write(job.join("result.json"), b"{broken").unwrap(),
                "directory" => fs::create_dir(job.join("result.json")).unwrap(),
                _ => {}
            }
            expire_job(&job);
        }
        let orphan = fixture.root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&orphan).unwrap();
        fs::write(orphan.join(".in-progress"), b"job marker").unwrap();
        expire_job(&orphan);
        let error = cleanup_job_storage_in(&conn, &fixture.root).unwrap_err();
        for name in ["missing", "corrupt", "directory"] {
            assert!(error.contains(name));
            let job = fixture.root.join(name);
            assert_eq!(fs::read(job.join("audio.wav")).unwrap(), b"saved audio");
            assert_eq!(
                fs::read(job.join("source.webm")).unwrap(),
                b"recoverable source"
            );
            assert!(job.join(".in-progress").exists());
            assert!(job.join(".checkpoints/0000.json").exists());
            for extension in ["txt", "srt", "vtt"] {
                assert_eq!(
                    fs::read(job.join(format!("transcript.{extension}"))).unwrap(),
                    b"saved export"
                );
            }
        }
        assert!(!orphan.exists());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
    }

    #[test]
    fn failed_export_keeps_the_old_destination_and_removes_partial_staging() {
        use std::io::{self, Read};
        struct BrokenReader(bool);
        impl Read for BrokenReader {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::other("simulated disk/source failure"));
                }
                self.0 = true;
                bytes[0] = b'x';
                Ok(1)
            }
        }
        let fixture = Fixture::new();
        let target = fixture.root.join("saved.txt");
        fs::write(&target, b"old complete export").unwrap();
        assert!(super::write_export_atomically(&mut BrokenReader(false), &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old complete export");
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
        super::write_export_atomically(&mut &b"new complete export"[..], &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new complete export");
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
        let fresh = fixture.root.join("new.txt");
        super::write_export_atomically(&mut &b"fresh"[..], &fresh).unwrap();
        assert_eq!(fs::read(fresh).unwrap(), b"fresh");
    }

    #[cfg(windows)]
    #[test]
    fn export_staging_and_replacement_preserve_a_private_windows_dacl() {
        fn acl(path: &std::path::Path, make_private: bool) -> String {
            let script = if make_private {
                "$p=$env:WHISPERTUBE_EXPORT_ACL_PATH; $a=Get-Acl -LiteralPath $p; $a.SetAccessRuleProtection($true,$false); $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User; $rule=[Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','Allow'); $a.SetAccessRule($rule); Set-Acl -LiteralPath $p -AclObject $a; (Get-Acl -LiteralPath $p).GetSecurityDescriptorSddlForm([Security.AccessControl.AccessControlSections]::Access)"
            } else {
                "(Get-Acl -LiteralPath $env:WHISPERTUBE_EXPORT_ACL_PATH).GetSecurityDescriptorSddlForm([Security.AccessControl.AccessControlSections]::Access)"
            };
            let mut command = std::process::Command::new("pwsh");
            crate::process::hide_console(&mut command);
            let output = command
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!("$ErrorActionPreference='Stop'; {script}"),
                ])
                .env_remove("PSModulePath")
                .env("WHISPERTUBE_EXPORT_ACL_PATH", path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let sddl = String::from_utf8(output.stdout).unwrap();
            let (control, entries) = sddl.trim().split_once('(').unwrap();
            // Windows recomputes the historical AUTO_INHERITED marker when a
            // file is created. Compare every ACE and protection/inheritance
            // policy; that historical marker does not change access rights.
            format!("{}({entries}", control.replace("AI", ""))
        }
        let fixture = Fixture::new();
        let target = fixture.root.join("private.txt");
        fs::write(&target, b"private old export").unwrap();
        let expected = acl(&target, true);
        let staging = fixture.root.join("private-stage.tmp");
        let file = super::create_export_staging(&staging, Some(&target)).unwrap();
        // The empty staging file must already have the private ACL; applying
        // permissions only after copying would expose bytes through the parent ACL.
        assert_eq!(acl(&staging, false), expected);
        drop(file);
        fs::remove_file(staging).unwrap();
        super::write_export_atomically(&mut &b"private new export"[..], &target).unwrap();
        assert_eq!(acl(&target, false), expected);
        assert_eq!(fs::read(target).unwrap(), b"private new export");
    }

    #[cfg(windows)]
    #[test]
    fn locked_export_destination_is_preserved_on_publish_failure() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let target = fixture.root.join("locked.txt");
        fs::write(&target, b"old export").unwrap();
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .unwrap();
        assert!(super::write_export_atomically(&mut &b"replacement"[..], &target).is_err());
        drop(lock);
        assert_eq!(fs::read(target).unwrap(), b"old export");
        assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
    }

    #[test]
    fn committed_delete_is_replayed_after_database_reopen() {
        let fixture = Fixture::new();
        let mut conn = fixture.open();
        let id = fixture.insert(&conn, "job");
        assert_eq!(
            queue_history_deletion(&mut conn, &fixture.root, &[id, id])
                .unwrap()
                .deleted_ids,
            [id]
        );
        assert!(fixture.root.join("job/result.json").exists());
        drop(conn); // Simulate termination after commit, before file cleanup.
        let conn = fixture.open();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(cleanup_pending_deletions(&conn, &fixture.root)
            .unwrap()
            .is_empty());
        assert!(!fixture.root.join("job").exists());
        assert!(cleanup_pending_deletions(&conn, &fixture.root)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn failed_transaction_preserves_rows_and_files() {
        let fixture = Fixture::new();
        let mut conn = fixture.open();
        let id = fixture.insert(&conn, "job");
        assert!(queue_history_deletion(&mut conn, &fixture.root, &[id, id + 1]).is_err());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM history", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM pending_job_deletions", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(fixture.root.join("job/result.json").exists());
    }

    #[test]
    fn cleanup_failures_remain_durable_and_do_not_delete_live_or_external_data() {
        let fixture = Fixture::new();
        let mut conn = fixture.open();
        let id = fixture.insert(&conn, "job");
        queue_history_deletion(&mut conn, &fixture.root, &[id]).unwrap();
        // Deterministic cleanup error, independent of OS permissions.
        fs::remove_dir_all(fixture.root.join("job")).unwrap();
        fs::write(fixture.root.join("job"), b"blocked").unwrap();
        conn.execute(
            "INSERT INTO pending_job_deletions VALUES ('../outside')",
            [],
        )
        .unwrap();
        fixture.insert(&conn, "live");
        conn.execute("INSERT INTO pending_job_deletions VALUES ('live')", [])
            .unwrap();
        assert_eq!(
            cleanup_pending_deletions(&conn, &fixture.root)
                .unwrap()
                .len(),
            3
        );
        assert!(fixture.root.join("live/result.json").exists());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM pending_job_deletions", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            3
        );
        fs::remove_file(fixture.root.join("job")).unwrap();
        assert_eq!(
            cleanup_pending_deletions(&conn, &fixture.root)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn rejects_history_result_before_deserializing_an_oversized_file() {
        let bytes = vec![b'x'; MAX_TRANSCRIPT_RESULT_BYTES as usize + 1];
        let error = match decode_history_result(&bytes) {
            Ok(_) => panic!("oversized history result should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("batas ukuran aman"));
    }
}
