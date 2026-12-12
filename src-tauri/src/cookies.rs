use reqwest::header::HeaderValue;
use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use tauri::AppHandle;
use url::Url;
use uuid::Uuid;

const MAX_COOKIE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_COOKIE_HEADER_BYTES: usize = 64 * 1024;
const MAX_SHORT_LINK_COOKIE_STORAGE_BYTES: usize = 1024 * 1024;

// yt-dlp writes its cookie jar on exit. The original export is read only.
#[derive(Default)]
pub struct CookieJar {
    directory: Option<PathBuf>,
}

impl CookieJar {
    pub fn prepare(
        app: &AppHandle,
        source: Option<&str>,
        cancelled: &AtomicBool,
    ) -> Result<Self, String> {
        if source.is_none_or(str::is_empty) {
            crate::io_cancel::check(cancelled)?;
            return Ok(Self::default());
        }
        Self::copy_in(
            &crate::paths::app_data_dir(app)?.join("cookie-jars"),
            source,
            cancelled,
        )
    }

    fn copy_in(root: &Path, source: Option<&str>, cancelled: &AtomicBool) -> Result<Self, String> {
        crate::io_cancel::check(cancelled)?;
        let Some(source) = source.filter(|value| !value.is_empty()) else {
            return Ok(Self::default());
        };
        let mut input_options = OpenOptions::new();
        input_options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Validate the opened handle before reading; a FIFO must not wait
            // for a writer, including when the path changes before open.
            input_options.custom_flags(libc::O_NONBLOCK);
        }
        let input = input_options
            .open(source)
            .map_err(|e| format!("File cookies.txt tidak bisa dibaca: {e}"))?;
        let metadata = input
            .metadata()
            .map_err(|e| format!("Gagal membaca metadata cookies: {e}"))?;
        if !metadata.is_file() || metadata.len() > MAX_COOKIE_BYTES {
            return Err("File cookies.txt bukan file biasa atau terlalu besar.".into());
        }
        crate::durable::create_private_dir_all(root)
            .map_err(|e| format!("Gagal membuka storage cookies: {e}"))?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let directory = root.join(Uuid::new_v4().to_string());
        builder
            .recursive(false)
            .create(&directory)
            .map_err(|e| format!("Gagal membuat cookie jar: {e}"))?;
        let jar = Self {
            directory: Some(directory.clone()),
        };
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options
            .open(directory.join("cookies.txt"))
            .map_err(|e| format!("Gagal membuat salinan cookies: {e}"))?;
        let copied = crate::io_cancel::copy(
            &mut input.take(MAX_COOKIE_BYTES + 1),
            &mut output,
            cancelled,
        )?;
        if copied > MAX_COOKIE_BYTES {
            return Err("File cookies.txt terlalu besar.".into());
        }
        Ok(jar)
    }

    pub fn args(&self) -> Vec<String> {
        self.directory
            .as_ref()
            .map(|dir| {
                vec![
                    "--cookies".into(),
                    dir.join("cookies.txt").to_string_lossy().into_owned(),
                ]
            })
            .unwrap_or_default()
    }

    pub(crate) fn short_link_cookies(
        &self,
        domains: (&str, &str),
        cancelled: &AtomicBool,
    ) -> Result<ShortLinkCookies, String> {
        let Some(directory) = &self.directory else {
            return Ok(ShortLinkCookies::default());
        };
        let file = crate::durable::open_regular_read(&directory.join("cookies.txt"))
            .map_err(|error| format!("Gagal membaca salinan cookies: {error}"))?;
        ShortLinkCookies::read(
            BufReader::new(file.take(MAX_COOKIE_BYTES + 1)),
            domains,
            cancelled,
        )
    }
}

#[derive(Default)]
pub(crate) struct ShortLinkCookies(Vec<ShortLinkCookie>);

struct ShortLinkCookie {
    domain: String,
    include_subdomains: bool,
    path: String,
    expires: i64,
    pair: String,
}

impl ShortLinkCookies {
    pub(crate) fn read(
        mut input: impl BufRead,
        (platform, shortener): (&str, &str),
        cancelled: &AtomicBool,
    ) -> Result<Self, String> {
        let mut cookies = Vec::new();
        let mut line = Vec::new();
        let mut total = 0;
        let mut storage_bytes = 0;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        loop {
            crate::io_cancel::check(cancelled)?;
            line.clear();
            let count = (&mut input)
                .take(MAX_COOKIE_HEADER_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|error| format!("Gagal membaca salinan cookies: {error}"))?;
            if count == 0 {
                break;
            }
            total += count as u64;
            if count > MAX_COOKIE_HEADER_BYTES || total > MAX_COOKIE_BYTES {
                return Err("Ukuran data cookies untuk tautan pendek melebihi batas.".into());
            }
            let Ok(line) = std::str::from_utf8(&line) else {
                continue;
            };
            let line = line.strip_suffix('\n').unwrap_or(line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            // HttpOnly records have a special prefix that is not a comment.
            let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
            if let Some(cookie) = ShortLinkCookie::parse(line).filter(|cookie| {
                cookie.is_unexpired(now)
                    && (crate::sources::host_matches(&cookie.domain, platform)
                        || crate::sources::host_matches(&cookie.domain, shortener))
            }) {
                storage_bytes += cookie.storage_bytes();
                if storage_bytes > MAX_SHORT_LINK_COOKIE_STORAGE_BYTES {
                    return Err("Penyimpanan cookies untuk tautan pendek melebihi batas.".into());
                }
                cookies.push(cookie);
            }
        }
        // Send more specific cookie paths first when names overlap.
        cookies.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        Ok(Self(cookies))
    }

    pub(crate) fn header_for(&self, url: &Url) -> Result<Option<HeaderValue>, String> {
        let Some(host) = url.host_str().filter(|_| url.scheme() == "https") else {
            return Ok(None);
        };
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let mut value = String::new();
        for cookie in self
            .0
            .iter()
            .filter(|cookie| cookie.matches(host, url.path(), now))
        {
            let separator = if value.is_empty() { "" } else { "; " };
            if value.len() + separator.len() + cookie.pair.len() > MAX_COOKIE_HEADER_BYTES {
                return Err("Header cookies untuk tautan pendek melebihi batas.".into());
            }
            value.push_str(separator);
            value.push_str(&cookie.pair);
        }
        if value.is_empty() {
            return Ok(None);
        }
        let mut header = HeaderValue::from_str(&value)
            .map_err(|_| "Header cookies untuk tautan pendek tidak valid.")?;
        header.set_sensitive(true);
        Ok(Some(header))
    }
}

impl ShortLinkCookie {
    fn parse(line: &str) -> Option<Self> {
        if line.starts_with('#') {
            return None;
        }
        let mut fields = line.split('\t');
        let domain = fields.next()?.trim_start_matches('.').to_ascii_lowercase();
        let include_subdomains = match fields.next()? {
            "TRUE" => true,
            "FALSE" => false,
            _ => return None,
        };
        let path = fields.next()?;
        let secure = fields.next()?;
        let expires = match fields.next()? {
            "" => 0,
            expires => expires.parse().ok()?,
        };
        let name = fields.next()?;
        let value = fields.next()?;
        // Both Secure and ordinary cookies are eligible for HTTPS requests.
        if fields.next().is_some()
            || !path.starts_with('/')
            || !matches!(secure, "TRUE" | "FALSE")
            || name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&byte))
            || !value
                .bytes()
                .all(|byte| (b' '..=b'~').contains(&byte) && byte != b';')
        {
            return None;
        }
        Some(Self {
            domain,
            include_subdomains,
            path: path.into(),
            expires,
            pair: format!("{name}={value}"),
        })
    }

    fn storage_bytes(&self) -> usize {
        // Count fixed overhead as well as string storage, even for tiny records.
        std::mem::size_of::<Self>()
            + self.domain.capacity()
            + self.path.capacity()
            + self.pair.capacity()
    }

    fn is_unexpired(&self, now: i64) -> bool {
        self.expires == 0 || self.expires > now
    }

    fn matches(&self, host: &str, path: &str, now: i64) -> bool {
        self.is_unexpired(now)
            && (host == self.domain
                || (self.include_subdomains && crate::sources::host_matches(host, &self.domain)))
            && (path == self.path
                || path
                    .strip_prefix(&self.path)
                    .is_some_and(|suffix| self.path.ends_with('/') || suffix.starts_with('/')))
    }
}

impl Drop for CookieJar {
    fn drop(&mut self) {
        if let Some(directory) = &self.directory {
            if let Err(error) = fs::remove_dir_all(directory) {
                eprintln!("WhisperTube cookie cleanup warning: {error}");
            }
        }
    }
}

// Startup only: no live operation owns these directories yet.
pub fn cleanup_stale(app: &AppHandle) -> Result<(), String> {
    cleanup_stale_in(&crate::paths::app_data_dir(app)?.join("cookie-jars"))
}

fn cleanup_stale_in(root: &Path) -> Result<(), String> {
    match fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("Gagal membaca storage cookies: {e}")),
        Ok(meta) if !meta.is_dir() || crate::durable::is_link(&meta) => {
            return Err("Storage cookies bukan direktori biasa.".into());
        }
        Ok(_) => {}
    }
    let canonical_root =
        fs::canonicalize(root).map_err(|e| format!("Gagal memvalidasi cookies: {e}"))?;
    let mut errors = Vec::new();
    for entry in fs::read_dir(root).map_err(|e| format!("Gagal membaca cookies: {e}"))? {
        let result = (|| -> Result<(), String> {
            let entry = entry.map_err(|e| format!("Gagal membaca cookie jar: {e}"))?;
            if Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err() {
                return Ok(());
            }
            let metadata = entry
                .metadata()
                .map_err(|e| format!("Gagal membaca tipe cookie jar: {e}"))?;
            if !metadata.is_dir() || crate::durable::is_link(&metadata) {
                return Ok(());
            }
            let path = fs::canonicalize(entry.path())
                .map_err(|e| format!("Gagal memvalidasi cookie jar: {e}"))?;
            if path.parent() != Some(canonical_root.as_path()) {
                return Err("Cookie jar berada di luar storage.".into());
            }
            fs::remove_dir_all(path).map_err(|e| format!("Gagal membersihkan cookie jar lama: {e}"))
        })();
        if let Err(error) = result {
            errors.push(error);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn short_link_cookies_respect_domain_path_and_expiration() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("original.txt");
        let fixture = concat!(
            "# Netscape HTTP Cookie File\r\n",
            "#HttpOnly_.FACEBOOK.COM\tTRUE\t/share\tTRUE\t0\tsession\tscoped\r\n",
            ".facebook.com\tTRUE\t/\tFALSE\t\tsession\tbase\n",
            "www.facebook.com\tFALSE\t/\tTRUE\t0\tlocal\t\n",
            ".facebook.com\tTRUE\t/\tTRUE\t1\texpired\told\n",
            ".com\tTRUE\t/\tTRUE\t0\tbroad\tnot-a-platform\n",
            ".facebook.com\tTRUE\t/\tTRUE\t0\tinvalid\tvalue; injected=1\n",
            ".facebook.com\tTRUE\t/\tTRUE\t0\tbad=name\tvalue\n",
            "youtube.com\tTRUE\t/\tTRUE\t0\tother\tunrelated"
        );
        fs::write(&source, fixture).unwrap();
        let cancelled = AtomicBool::new(false);
        let jar =
            CookieJar::copy_in(&temp.path().join("jars"), source.to_str(), &cancelled).unwrap();
        let cookies = jar
            .short_link_cookies(("facebook.com", "fb.watch"), &cancelled)
            .unwrap();
        assert_eq!(cookies.0.len(), 3);
        for (url, expected) in [
            (
                "https://www.facebook.com/share/p/token",
                Some("session=scoped; session=base; local="),
            ),
            (
                "https://m.facebook.com/share",
                Some("session=scoped; session=base"),
            ),
            ("https://m.facebook.com/shared", Some("session=base")),
            ("http://www.facebook.com/share", None),
            ("https://fb.watch/token", None),
            ("https://youtube.com/", None),
            ("https://facebook.com.example.org/share", None),
        ] {
            let header = cookies.header_for(&Url::parse(url).unwrap()).unwrap();
            assert_eq!(
                header.as_ref().map(|value| value.to_str().unwrap()),
                expected
            );
        }
        assert_eq!(fs::read_to_string(&source).unwrap(), fixture);
    }

    #[test]
    fn short_link_cookie_parser_rejects_oversized_in_memory_inventory() {
        use std::fmt::Write as _;

        let domains = ("facebook.com", "fb.watch");
        let cancelled = AtomicBool::new(false);
        let mut many_short_records = String::new();
        for index in 0..20_000 {
            writeln!(
                many_short_records,
                "fb.watch\tFALSE\t/p\tTRUE\t0\tc{index}\tv"
            )
            .unwrap();
        }
        assert!(many_short_records.len() < MAX_SHORT_LINK_COOKIE_STORAGE_BYTES);
        let path = "x".repeat(40 * 1024);
        let mut long_paths = String::new();
        for index in 0..32 {
            writeln!(long_paths, "fb.watch\tFALSE\t/{path}\tTRUE\t0\tc{index}\tv").unwrap();
        }
        for fixture in [many_short_records, long_paths] {
            assert!((fixture.len() as u64) < MAX_COOKIE_BYTES);
            let error = ShortLinkCookies::read(fixture.as_bytes(), domains, &cancelled)
                .err()
                .expect("cookie inventory should be capped during parsing");
            assert_eq!(
                error,
                "Penyimpanan cookies untuk tautan pendek melebihi batas."
            );
        }
    }

    #[test]
    fn short_link_cookie_parser_does_not_budget_expired_or_unrelated_records() {
        let path = "x".repeat(40 * 1024);
        let expired = format!("facebook.com\tFALSE\t/{path}\tTRUE\t1\tname\tvalue\n");
        let unrelated = format!("youtube.com\tFALSE\t/{path}\tTRUE\t0\tname\tvalue\n");
        let mut fixture = [expired, unrelated].concat().repeat(32);
        assert!(fixture.len() > MAX_SHORT_LINK_COOKIE_STORAGE_BYTES);
        fixture.push_str("facebook.com\tFALSE\t/\tTRUE\t0\tsession\tcurrent\n");

        let cookies = ShortLinkCookies::read(
            fixture.as_bytes(),
            ("facebook.com", "fb.watch"),
            &AtomicBool::new(false),
        )
        .unwrap();
        let url = Url::parse("https://facebook.com/share/p/token").unwrap();
        assert_eq!(
            cookies.header_for(&url).unwrap().unwrap(),
            "session=current"
        );
    }

    #[test]
    fn writable_copy_preserves_original_and_cleans_up() {
        let root = std::env::temp_dir().join(format!("cookie-test-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let original = root.join("original.txt");
        fs::write(&original, b"original secret").unwrap();
        let original_permissions = fs::metadata(&original).unwrap().permissions();
        let mut readonly = original_permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&original, readonly).unwrap();
        let cancelled = AtomicBool::new(false);
        let jar = CookieJar::copy_in(
            &root.join("jars"),
            Some(original.to_str().unwrap()),
            &cancelled,
        )
        .unwrap();
        let copy = PathBuf::from(&jar.args()[1]);
        assert_ne!(copy, original);
        assert_eq!(fs::read(&copy).unwrap(), b"original secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(copy.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        fs::write(&copy, b"yt-dlp updated jar").unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"original secret");
        drop(jar);
        assert!(!copy.exists());
        let mut stale = CookieJar::copy_in(
            &root.join("jars"),
            Some(original.to_str().unwrap()),
            &cancelled,
        )
        .unwrap();
        cleanup_stale_in(&root.join("jars")).unwrap();
        assert!(!Path::new(&stale.args()[1]).exists());
        stale.directory = None;
        assert!(CookieJar::copy_in(&root.join("jars"), None, &cancelled)
            .unwrap()
            .args()
            .is_empty());
        assert!(
            CookieJar::copy_in(&root.join("jars"), Some("missing-cookie-file"), &cancelled)
                .is_err()
        );
        fs::set_permissions(&original, original_permissions).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn oversized_cookie_file_is_rejected_without_copying() {
        let root = std::env::temp_dir().join(format!("cookie-size-test-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let path = root.join("oversized.txt");
        File::create(&path)
            .unwrap()
            .set_len(MAX_COOKIE_BYTES + 1)
            .unwrap();
        assert!(CookieJar::copy_in(
            &root.join("jars"),
            Some(path.to_str().unwrap()),
            &AtomicBool::new(false)
        )
        .is_err());
        assert!(!root.join("jars").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_cookie_copy_does_not_open_source_or_create_storage() {
        let root = std::env::temp_dir().join(format!("cookie-cancel-test-{}", Uuid::new_v4()));
        for source in [None, Some("missing-cookie-file")] {
            let error = CookieJar::copy_in(&root, source, &AtomicBool::new(true))
                .err()
                .expect("cancellation must win before opening the source");
            assert!(crate::io_cancel::is_cancellation_error(&error));
        }
        assert!(!root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn fifo_cookie_source_is_rejected_without_a_writer() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, process::Command, time::Duration};
        let root = std::env::temp_dir().join(format!("cookie-fifo-test-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let source = root.join("session.txt");
        let path = CString::new(source.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is a valid NUL-terminated string throughout this call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "cookies::tests::fifo_cookie_source_child",
                "--nocapture",
            ])
            .env("WHISPERTUBE_FIFO_COOKIE_FIXTURE", &root);
        // A regression must fail within a deadline rather than hang the suite.
        let result =
            crate::process::run_with_timeout_captured(&mut command, Duration::from_secs(3), 4096);
        fs::remove_dir_all(&root).unwrap();
        let (status, stderr) = result.expect("FIFO validation must not wait for a writer");
        assert!(status.success(), "{stderr}");
    }

    #[cfg(unix)]
    #[test]
    fn fifo_cookie_source_child() {
        let Some(root) = std::env::var_os("WHISPERTUBE_FIFO_COOKIE_FIXTURE") else {
            return;
        };
        let root = PathBuf::from(root);
        let error = CookieJar::copy_in(
            &root.join("jars"),
            Some(root.join("session.txt").to_str().unwrap()),
            &AtomicBool::new(false),
        )
        .err()
        .expect("a FIFO is not a regular cookie file");
        assert_eq!(
            error,
            "File cookies.txt bukan file biasa atau terlalu besar."
        );
        assert!(!root.join("jars").exists());
    }
}
