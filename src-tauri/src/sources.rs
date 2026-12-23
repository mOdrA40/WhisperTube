use serde_json::Value;
use std::process::{Command, ExitStatus};
use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, SystemTime},
};
use tauri::{AppHandle, Manager};
use url::Url;

use crate::{
    cookies::{CookieJar, ShortLinkCookies},
    paths::{is_regular_file, tool_path},
    transcription::MAX_MEDIA_DURATION_SECONDS,
    types::VideoMetadata,
};

mod duration_probe;
pub(crate) mod local;
pub(crate) mod queue;
pub(crate) mod video;
#[cfg(test)]
pub(crate) use duration_probe::checked_probe_download;
#[cfg(test)]
pub(crate) use duration_probe::probe_import_duration;
pub(crate) use duration_probe::probe_local_duration;

#[derive(Clone, Copy)]
struct SourceDefinition {
    label: &'static str,
    hosts: &'static [&'static str],
}

// Regional domains supported by the pinned yt-dlp Pinterest extractor.
const PINTEREST_HOSTS: &[&str] = &[
    "pinterest.com",
    "pin.it",
    "pinterest.at",
    "pinterest.be",
    "pinterest.ca",
    "pinterest.ch",
    "pinterest.cl",
    "pinterest.co",
    "pinterest.co.at",
    "pinterest.co.in",
    "pinterest.co.kr",
    "pinterest.co.nz",
    "pinterest.co.uk",
    "pinterest.com.au",
    "pinterest.com.bo",
    "pinterest.com.ec",
    "pinterest.com.mx",
    "pinterest.com.pe",
    "pinterest.com.py",
    "pinterest.com.uy",
    "pinterest.com.vn",
    "pinterest.de",
    "pinterest.dk",
    "pinterest.ec",
    "pinterest.es",
    "pinterest.fr",
    "pinterest.hu",
    "pinterest.id",
    "pinterest.ie",
    "pinterest.in",
    "pinterest.info",
    "pinterest.it",
    "pinterest.jp",
    "pinterest.kr",
    "pinterest.mx",
    "pinterest.nl",
    "pinterest.nz",
    "pinterest.pe",
    "pinterest.ph",
    "pinterest.pt",
    "pinterest.ru",
    "pinterest.th",
    "pinterest.tw",
    "pinterest.uk",
    "pinterest.vn",
];

const SOURCES: &[SourceDefinition] = &[
    SourceDefinition {
        label: "YouTube",
        hosts: &["youtube.com", "youtu.be"],
    },
    SourceDefinition {
        label: "TikTok",
        hosts: &["tiktok.com"],
    },
    SourceDefinition {
        label: "X / Twitter",
        hosts: &["x.com", "twitter.com"],
    },
    SourceDefinition {
        label: "Facebook",
        hosts: &["facebook.com", "fb.watch"],
    },
    SourceDefinition {
        label: "Instagram",
        hosts: &["instagram.com", "instagr.am"],
    },
    SourceDefinition {
        label: "Reddit",
        hosts: &["reddit.com", "redd.it"],
    },
    SourceDefinition {
        label: "Twitch",
        hosts: &["twitch.tv"],
    },
    SourceDefinition {
        label: "Vimeo",
        hosts: &["vimeo.com"],
    },
    SourceDefinition {
        label: "Dailymotion",
        hosts: &["dailymotion.com", "dai.ly"],
    },
    SourceDefinition {
        label: "Pinterest",
        hosts: PINTEREST_HOSTS,
    },
    SourceDefinition {
        label: "LinkedIn",
        hosts: &["linkedin.com"],
    },
    SourceDefinition {
        label: "Tumblr",
        hosts: &["tumblr.com"],
    },
    SourceDefinition {
        label: "Bilibili",
        hosts: &["bilibili.com", "b23.tv"],
    },
    SourceDefinition {
        label: "VK",
        hosts: &["vk.com"],
    },
];

const METADATA_MAX_ATTEMPTS: usize = 3;
const METADATA_RETRY_BASE_DELAY: Duration = Duration::from_millis(900);
const METADATA_PROCESS_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_METADATA_STDOUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_METADATA_STDERR_BYTES: usize = 256 * 1024;
const METADATA_PRINT_TEMPLATE: &str = concat!(
    r#"{"id":%(id|"unknown")j,"title":%(title|"Untitled video")j,"#,
    r#""channel":%(channel|null)j,"uploader":%(uploader|null)j,"#,
    r#""duration":%(duration|0)j,"is_live":%(is_live|false)j,"#,
    r#""live_status":%(live_status|null)j,"thumbnail":%(thumbnail|null)j,"#,
    r#""webpage_url":%(webpage_url|null)j,"availability":%(availability|null)j,"#,
    r#""language":%(language|null)j,"acodec":%(acodec|null)j,"vcodec":%(vcodec|null)j,"#,
    r#""abr":%(abr|null)j,"asr":%(asr|null)j,"audio_channels":%(audio_channels|null)j,"#,
    r#""quality":%(quality|null)j,"language_preference":%(language_preference|null)j,"#,
    r#""extractor_key":%(extractor_key|null)j,"extractor":%(extractor|null)j}"#,
);
const MAX_MEDIA_URL_BYTES: usize = 8 * 1024;
const MAX_METADATA_ID_BYTES: usize = 512;
const MAX_METADATA_TITLE_BYTES: usize = 4 * 1024;
const MAX_METADATA_CHANNEL_BYTES: usize = 2 * 1024;
const MAX_METADATA_SOURCE_BYTES: usize = 512;
const MAX_METADATA_AVAILABILITY_BYTES: usize = 512;
const MAX_METADATA_THUMBNAIL_URL_BYTES: usize = 4 * 1024;
const THUMBNAIL_HOSTS: &[&str] = &[
    "ytimg.com",
    "youtube.com",
    "googleusercontent.com",
    "tiktokcdn.com",
    "tiktok.com",
    "fbcdn.net",
    "facebook.com",
    "cdninstagram.com",
    "instagram.com",
    "twimg.com",
    "twitter.com",
    "x.com",
    "redditmedia.com",
    "redd.it",
    "reddit.com",
    "vimeocdn.com",
    "vimeo.com",
    "dmcdn.net",
    "dailymotion.com",
    "pinimg.com",
    "pinterest.com",
    "licdn.com",
    "linkedin.com",
    "tumblr.com",
    "bilibili.com",
    "b23.tv",
    "vk.com",
    "static-cdn.jtvnw.net",
];
const TIKTOK_REHYDRATION_ERROR: &str = "unable to extract universal data for rehydration";
const TIKTOK_TRANSIENT_ERROR_PREFIX: &str = "media_tiktok_transient:";
const SOURCE_TRANSIENT_ERROR_PREFIX: &str = "media_source_transient:";
const SOURCE_RATE_LIMITED_ERROR_PREFIX: &str = "media_source_rate_limited:";
const SOURCE_MEMBERSHIP_ERROR_PREFIX: &str = "media_source_membership_required:";
const SOURCE_ACCESS_ERROR_PREFIX: &str = "media_source_access_required:";
const SOURCE_UNAVAILABLE_ERROR_PREFIX: &str = "media_source_unavailable:";
const SOURCE_INPUT_ERROR_PREFIX: &str = "media_source_input:";
const SOURCE_DURATION_ERROR_PREFIX: &str = "media_source_duration:";
const SOURCE_UNKNOWN_DURATION_ERROR_PREFIX: &str = "media_source_duration_unknown:";
const SOURCE_COOKIE_FILE_ERROR_PREFIX: &str = "media_source_cookie_file:";
const SOURCE_JS_RUNTIME_ERROR_PREFIX: &str = "media_source_js_runtime:";
pub(crate) const SOURCE_RUNTIME_ERROR_PREFIX: &str = "media_source_runtime:";
const SOURCE_METADATA_ERROR_PREFIX: &str = "media_source_metadata:";
const SOURCE_BLOCKED_ERROR_PREFIX: &str = "media_source_blocked:";
const SOURCE_EXTRACTOR_ERROR_PREFIX: &str = "media_source_extractor:";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetadataRetryReason {
    TikTokRehydration,
    RateLimited,
    TransientNetwork,
}

pub(crate) fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn source_for_host(host: &str) -> Option<SourceDefinition> {
    SOURCES
        .iter()
        .find(|source| source.hosts.iter().any(|domain| host_matches(host, domain)))
        .copied()
}

pub fn validate_media_url(raw: &str) -> Result<String, String> {
    validated_media_url(raw).map(Into::into)
}

fn validated_media_url(raw: &str) -> Result<Url, String> {
    if raw.len() > MAX_MEDIA_URL_BYTES {
        return Err("URL video terlalu panjang.".into());
    }
    let parsed = Url::parse(raw).map_err(|_| "URL tidak valid.".to_string())?;
    if parsed.scheme() != "https" {
        return Err("URL harus menggunakan HTTPS.".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL dengan kredensial tidak diperbolehkan.".into());
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if source_for_host(&host).is_none() {
        return Err("Domain video ini belum termasuk platform yang didukung.".into());
    }
    if parsed.as_str().len() > MAX_MEDIA_URL_BYTES {
        return Err("URL video terlalu panjang.".into());
    }
    Ok(parsed)
}

const SHORT_LINK_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SHORT_LINK_REDIRECTS: usize = 5;

fn short_link_domains(url: &Url) -> Option<(&'static str, &'static str)> {
    let host = url.host_str()?;
    if host_matches(host, "redd.it")
        || (host_matches(host, "reddit.com")
            && (url.path().starts_with("/video/") || is_reddit_share_path(url.path())))
    {
        Some(("reddit.com", "redd.it"))
    } else if host_matches(host, "instagr.am")
        || host == "m.instagram.com"
        || (host_matches(host, "instagram.com") && is_instagram_share_path(url.path()))
    {
        Some(("instagram.com", "instagr.am"))
    } else if host_matches(host, "pin.it")
        || (host == "api.pinterest.com" && url.path().starts_with("/url_shortener/"))
    {
        Some(("pinterest.com", "pin.it"))
    } else if host_matches(host, "fb.watch")
        || (host_matches(host, "facebook.com") && is_facebook_share_path(url.path()))
    {
        Some(("facebook.com", "fb.watch"))
    } else if host_matches(host, "b23.tv") {
        Some(("bilibili.com", "b23.tv"))
    } else {
        None
    }
}

fn is_reddit_share_path(path: &str) -> bool {
    path.strip_prefix("/r/")
        .and_then(|path| path.strip_suffix('/').unwrap_or(path).split_once("/s/"))
        .is_some_and(|(subreddit, token)| {
            !subreddit.is_empty()
                && !token.is_empty()
                && !subreddit.contains('/')
                && !token.contains('/')
        })
}

fn is_instagram_share_path(path: &str) -> bool {
    path.strip_prefix("/share/")
        .and_then(|path| path.strip_suffix('/').unwrap_or(path).split_once('/'))
        .is_some_and(|(kind, token)| {
            matches!(kind, "p" | "reel") && !token.is_empty() && !token.contains('/')
        })
}

fn is_facebook_share_path(path: &str) -> bool {
    path.strip_prefix("/share/")
        .and_then(|path| path.strip_suffix('/').unwrap_or(path).split_once('/'))
        .is_some_and(|(kind, token)| {
            matches!(kind, "p" | "r" | "v") && !token.is_empty() && !token.contains('/')
        })
}

async fn follow_short_link<F: Future<Output = Result<String, String>>>(
    mut url: Url,
    (platform, shortener): (&str, &str),
    cookies: &ShortLinkCookies,
    mut fetch_location: impl FnMut(Url, Option<reqwest::header::HeaderValue>) -> F,
) -> Result<Url, String> {
    for _ in 0..MAX_SHORT_LINK_REDIRECTS {
        let cookie = cookies
            .header_for(&url)
            .map_err(|error| format!("{SOURCE_COOKIE_FILE_ERROR_PREFIX}{error}"))?;
        let location = fetch_location(url.clone(), cookie).await?;
        let next = url
            .join(&location)
            .ok()
            .and_then(|target| validated_media_url(target.as_str()).ok())
            .ok_or_else(|| {
                format!("{SOURCE_INPUT_ERROR_PREFIX}Tujuan tautan pendek tidak valid.")
            })?;
        let host = next.host_str().unwrap_or_default();
        let same_platform = source_for_host(host).is_some_and(|source| {
            source.hosts.contains(&platform) && source.hosts.contains(&shortener)
        });
        if next.port().is_some() || !same_platform {
            return Err(format!(
                "{SOURCE_INPUT_ERROR_PREFIX}Tautan pendek mengarah ke luar platform yang diizinkan."
            ));
        }
        if short_link_domains(&next).is_none() {
            return Ok(next);
        }
        url = next;
    }
    Err(format!(
        "{SOURCE_INPUT_ERROR_PREFIX}Tautan pendek melewati batas pengalihan."
    ))
}

pub(crate) fn resolve_media_url(
    raw: &str,
    cookie_jar: &CookieJar,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    let url =
        validated_media_url(raw).map_err(|error| format!("{SOURCE_INPUT_ERROR_PREFIX}{error}"))?;
    resolve_validated_media_url(url, cookie_jar, cancelled)
}

fn resolve_validated_media_url(
    url: Url,
    cookie_jar: &CookieJar,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    crate::io_cancel::check(cancelled)?;
    let Some(domains) = short_link_domains(&url) else {
        return Ok(url.into());
    };
    if url.port().is_some() {
        return Err(format!(
            "{SOURCE_INPUT_ERROR_PREFIX}Port tautan pendek tidak diizinkan."
        ));
    }
    let cookies = cookie_jar
        .short_link_cookies(domains, cancelled)
        .map_err(|error| {
            if crate::io_cancel::is_cancellation_error(&error) {
                error
            } else {
                format!("{SOURCE_COOKIE_FILE_ERROR_PREFIX}{error}")
            }
        })?;
    tauri::async_runtime::block_on(resolve_short_link(url, domains, &cookies, cancelled))
}

async fn resolve_short_link(
    url: Url,
    domains: (&str, &str),
    cookies: &ShortLinkCookies,
    cancelled: &AtomicBool,
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("WhisperTube/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| {
            format!(
                "Gagal menyiapkan klien tautan pendek: {}",
                error.without_url()
            )
        })?;
    resolve_short_link_with_fetch(url, domains, cookies, cancelled, |url, cookie| {
        let mut request = client.get(url);
        if let Some(cookie) = cookie {
            request = request.header(reqwest::header::COOKIE, cookie);
        }
        async move {
            let response = request.send().await.map_err(|error| {
                format!(
                    "{SOURCE_TRANSIENT_ERROR_PREFIX}Gagal membuka tautan pendek: {}",
                    error.without_url()
                )
            })?;
            short_link_location(response.url(), response.status(), response.headers())
        }
    })
    .await
}

fn short_link_location(
    url: &Url,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> Result<String, String> {
    if !status.is_redirection() {
        let status = format!("HTTP Error {}", status.as_u16());
        let prefix = metadata_error_prefix(url.as_str(), &status);
        return Err(format!(
            "{prefix}Tautan pendek tidak memberikan pengalihan ({status})."
        ));
    }
    headers
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.len() <= MAX_MEDIA_URL_BYTES)
        .map(str::to_owned)
        .ok_or_else(|| format!("{SOURCE_INPUT_ERROR_PREFIX}Tujuan tautan pendek tidak tersedia."))
}

async fn resolve_short_link_with_fetch<F: Future<Output = Result<String, String>>>(
    url: Url,
    domains: (&str, &str),
    cookies: &ShortLinkCookies,
    cancelled: &AtomicBool,
    mut fetch_location: impl FnMut(Url, Option<reqwest::header::HeaderValue>) -> F,
) -> Result<String, String> {
    let mut attempt = 1;
    loop {
        let redirect = follow_short_link(url.clone(), domains, cookies, &mut fetch_location);
        let result = tokio::select! {
            biased;
            _ = crate::network::cancellation_signal(cancelled) => return Err("Proses dibatalkan.".into()),
            result = tokio::time::timeout(SHORT_LINK_TIMEOUT, redirect) => result.unwrap_or_else(|_| {
                Err(format!("{SOURCE_TRANSIENT_ERROR_PREFIX}Waktu membuka tautan pendek habis."))
            }),
        };
        match result {
            Err(error)
                if attempt < METADATA_MAX_ATTEMPTS
                    && (error.starts_with(SOURCE_TRANSIENT_ERROR_PREFIX)
                        || error.starts_with(SOURCE_RATE_LIMITED_ERROR_PREFIX)) =>
            {
                crate::io_cancel::sleep_async(
                    METADATA_RETRY_BASE_DELAY * attempt as u32,
                    cancelled,
                )
                .await?;
                attempt += 1;
            }
            result => return result.map(Into::into),
        }
    }
}

pub(crate) fn validate_media_duration(duration: f64, is_live: bool) -> Result<(), String> {
    if is_live || !duration.is_finite() || duration <= 0.0 {
        return Err("Live stream atau media tanpa durasi pasti belum didukung.".into());
    }
    if duration > MAX_MEDIA_DURATION_SECONDS {
        return Err(format!(
            "Durasi media melebihi batas {} jam.",
            (MAX_MEDIA_DURATION_SECONDS / 3600.0) as u64
        ));
    }
    Ok(())
}

// Only the concrete VOD route with a reproduced missing-duration failure is
// eligible. Do not turn unknown live status on arbitrary sources into a VOD.
pub(crate) fn is_instagram_reel(url: &str) -> bool {
    if validate_media_url(url).is_err() {
        return false;
    }
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    if url.scheme() != "https"
        || !url
            .host_str()
            .is_some_and(|host| host_matches(host, "instagram.com"))
    {
        return false;
    }
    let parts = url.path().trim_matches('/').split('/').collect::<Vec<_>>();
    parts.len() == 2 && matches!(parts[0], "reel" | "reels") && !parts[1].is_empty()
}

fn duration_probe_extractor(raw: &str) -> Option<&'static str> {
    validate_media_url(raw).ok()?;
    if is_instagram_reel(raw) {
        return Some("Instagram");
    }
    let url = Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host_matches(host, "linkedin.com"))
        && url.path().starts_with("/posts/")
        && url.path().trim_matches('/').split('/').count() == 2)
        .then_some("LinkedIn")
}

pub(crate) fn supports_duration_probe(url: &str) -> bool {
    duration_probe_extractor(url).is_some()
}

pub(crate) fn is_youtube_url(raw: &str) -> bool {
    validate_media_url(raw).is_ok()
        && Url::parse(raw).ok().is_some_and(|url| {
            url.host_str().is_some_and(|host| {
                host_matches(host, "youtube.com") || host_matches(host, "youtu.be")
            })
        })
}

pub(crate) fn configure_yt_dlp_ffmpeg(command: &mut Command, bundled: &Path) {
    command.arg("--ffmpeg-location").arg(bundled);
    #[cfg(target_os = "linux")]
    if let Some(bundle) =
        linux_ffmpeg_ca_bundle(std::env::var_os("SSL_CERT_FILE").is_some(), Path::is_file)
    {
        command.env("SSL_CERT_FILE", bundle);
    }
    #[cfg(target_os = "macos")]
    if std::env::var_os("SSL_CERT_FILE").is_none() {
        // The bundled OpenSSL has Homebrew's build-time CA path. Clean Macs
        // provide their CA bundle here, and explicit trust settings still win.
        command.env("SSL_CERT_FILE", "/etc/ssl/cert.pem");
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_ffmpeg_ca_bundle(
    has_override: bool,
    mut is_file: impl FnMut(&Path) -> bool,
) -> Option<&'static Path> {
    if has_override {
        return None;
    }
    // The statically linked OpenSSL can have a different CA path than the host.
    [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/ssl/cert.pem",
    ]
    .into_iter()
    .map(Path::new)
    .find(|path| is_file(path))
}

pub(crate) const AUDIO_FORMAT: &str = "bestaudio/best";

pub(crate) struct YouTubeAudio {
    pub(crate) id: String,
    pub(crate) selector: String,
}

impl YouTubeAudio {
    // Compare against the actual best audio track, not the user's Whisper
    // language. Two different dubs can have identical language_preference.
    pub(crate) fn inspected(value: &Value) -> Option<Self> {
        if value["extractor_key"] != "Youtube" || value["vcodec"] != "none" {
            return None;
        }
        let token = |key: &str| {
            value[key].as_str().filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
        };
        let id = token("id")?;
        let language = token("language")?;
        let codec = token("acodec")?;
        if matches!(language, "und" | "unknown") || codec == "none" {
            return None;
        }
        let mut filters = format!("[language={language}][acodec={codec}][preference>=?0]");
        for field in [
            "quality",
            "abr",
            "asr",
            "audio_channels",
            "language_preference",
        ] {
            let number = value[field].as_f64()?;
            // yt-dlp uses -1 for unranked tracks and accepts only nonnegative
            // numeric filter operands. Exact language matching still applies.
            if field == "language_preference" && number == -1.0 {
                continue;
            }
            if !(0.0..=1_000_000.0).contains(&number)
                || (number == 0.0 && matches!(field, "abr" | "asr" | "audio_channels"))
            {
                return None;
            }
            filters.push_str(&format!("[{field}>={number}]"));
        }
        Some(Self {
            id: id.to_owned(),
            // An unconstrained fallback may select the same unsuitable HTTPS
            // track again even though the inspected DASH track still exists.
            selector: format!("bestaudio[protocol=https]{filters}/bestaudio{filters}/bestaudio[language={language}]/{AUDIO_FORMAT}"),
        })
    }
}

pub(crate) const YT_DLP_EXTRACTOR_ARGS: [&str; 4] = [
    "--ignore-config",
    "--no-plugin-dirs",
    "--use-extractors",
    "default,-generic.*",
];

pub(crate) fn download_media_filter(url: &str) -> String {
    // Missing duration is permitted only on concrete VOD routes that are
    // checked locally during inspection and again before audio conversion.
    let optional = if supports_duration_probe(url) {
        "?"
    } else {
        ""
    };
    let processing_filter = if is_youtube_url(url) {
        // The download rechecks metadata; conversion verifies finite audio.
        // Shorter audio retains a coverage warning in the result and history.
        ""
    } else {
        " & live_status !=? post_live"
    };
    let selection = x_video_selection(url)
        .map_or_else(String::new, |(_, n)| format!(" & playlist_index = {n}"));
    format!("!is_live & live_status !=? is_live & live_status !=? is_upcoming{processing_filter} & duration <={optional} {}{selection}", MAX_MEDIA_DURATION_SECONDS as u64)
}

pub(crate) fn inspected_duration(
    value: &Value,
    url: &str,
    recover: impl FnOnce() -> Result<f64, String>,
) -> Result<f64, String> {
    let status = value.get("live_status").and_then(Value::as_str);
    let youtube_replay = status == Some("post_live")
        && is_youtube_url(url)
        && value.get("extractor_key").and_then(Value::as_str) == Some("Youtube")
        && value.get("is_live").and_then(Value::as_bool) == Some(false);
    let live = value
        .get("is_live")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || matches!(status, Some("is_live" | "is_upcoming"))
        || (status == Some("post_live") && !youtube_replay);
    if live {
        return Err(format!(
            "{SOURCE_DURATION_ERROR_PREFIX}Live stream aktif atau belum siap diproses."
        ));
    }
    let duration = value
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|duration| duration.is_finite() && *duration > 0.0);
    let duration = match duration {
        Some(duration) => duration,
        None if duration_probe_extractor(url).is_some()
            && value.get("extractor_key").and_then(Value::as_str)
                == duration_probe_extractor(url) =>
        {
            recover()?
        }
        None => {
            return Err(format!(
                "{SOURCE_UNKNOWN_DURATION_ERROR_PREFIX}Durasi tidak tersedia dari platform."
            ))
        }
    };
    validate_media_duration(duration, false)
        .map_err(|error| format!("{SOURCE_DURATION_ERROR_PREFIX}{error}"))?;
    Ok(duration)
}

fn source_label_from_metadata(value: &Value, safe_url: &str) -> Result<String, String> {
    let source = value
        .get("extractor_key")
        .or_else(|| value.get("extractor"))
        .and_then(Value::as_str)
        .map(|value| value.replace("IE", ""))
        .filter(|value| !value.is_empty())
        .or_else(|| {
            Url::parse(safe_url)
                .ok()
                .and_then(|url| url.host_str().and_then(source_for_host))
                .map(|source| source.label.to_string())
        })
        .unwrap_or_else(|| "Video".into());
    if source.len() > MAX_METADATA_SOURCE_BYTES {
        return Err(format!(
            "{SOURCE_METADATA_ERROR_PREFIX}Nama source metadata terlalu panjang."
        ));
    }
    Ok(source)
}

fn required_metadata_text(
    value: &Value,
    key: &str,
    fallback: &str,
    maximum: usize,
) -> Result<String, String> {
    let text = value.get(key).and_then(Value::as_str).unwrap_or(fallback);
    if text.len() > maximum {
        return Err(format!(
            "{SOURCE_METADATA_ERROR_PREFIX}Field metadata {key} terlalu panjang."
        ));
    }
    Ok(text.to_string())
}

fn metadata_channel(value: &Value) -> Result<&str, String> {
    let channel = ["channel", "uploader"]
        .into_iter()
        .filter_map(|key| value.get(key).and_then(Value::as_str))
        .find(|text| !text.trim().is_empty())
        .unwrap_or("Unknown channel");
    if channel.len() > MAX_METADATA_CHANNEL_BYTES {
        return Err(format!(
            "{SOURCE_METADATA_ERROR_PREFIX}Field metadata channel terlalu panjang."
        ));
    }
    Ok(channel)
}

fn optional_metadata_text(value: &Value, key: &str, maximum: usize) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| text.len() <= maximum)
        .map(str::to_string)
}

fn safe_thumbnail(value: &Value) -> Option<String> {
    let thumbnail = value
        .get("thumbnail")
        .and_then(Value::as_str)
        .filter(|thumbnail| thumbnail.len() <= MAX_METADATA_THUMBNAIL_URL_BYTES)?;
    let parsed = Url::parse(thumbnail).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !THUMBNAIL_HOSTS
            .iter()
            .any(|domain| host_matches(&host, domain))
    {
        return None;
    }
    Some(parsed.to_string())
}

// A quoted post can expose playlist entries without /video/N attachments.
// Keep the explicit selection in the job identity, never send it to X.
fn x_video_selection(raw: &str) -> Option<(String, u32)> {
    let mut url = Url::parse(raw).ok()?;
    let host = url.host_str()?;
    if !host_matches(host, "x.com") && !host_matches(host, "twitter.com") {
        return None;
    }
    let (_, id) = url.path().trim_end_matches('/').rsplit_once("/status/")?;
    let index = url.fragment()?.strip_prefix("video=")?;
    if id.is_empty()
        || !id.bytes().all(|b| b.is_ascii_digit())
        || !index.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let index = index.parse::<u32>().ok().filter(|n| *n > 0)?;
    url.set_fragment(None);
    Some((url.into(), index))
}

pub(crate) fn media_url_args(raw: &str) -> Vec<String> {
    match x_video_selection(raw) {
        Some((url, index)) => vec!["--playlist-items".into(), index.to_string(), url],
        None => vec![raw.into()],
    }
}

fn safe_webpage_url(value: &Value, safe_url: &str) -> String {
    if x_video_selection(safe_url).is_some() {
        return safe_url.to_owned();
    }
    let candidate = value.get("webpage_url").and_then(Value::as_str);
    candidate
        .filter(|candidate| candidate.len() <= MAX_MEDIA_URL_BYTES)
        .and_then(|candidate| validate_media_url(candidate).ok())
        .unwrap_or_else(|| safe_url.to_string())
}

struct CapturedOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_output(
    command: Command,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
) -> Result<CapturedOutput, String> {
    run_output_limited(
        command,
        active_pid,
        cancelled,
        MAX_METADATA_STDOUT_BYTES,
        METADATA_PROCESS_TIMEOUT,
    )
}

fn run_output_limited(
    mut command: Command,
    active_pid: &Arc<Mutex<Option<u32>>>,
    cancelled: &Arc<AtomicBool>,
    stdout_limit: usize,
    timeout: Duration,
) -> Result<CapturedOutput, String> {
    let mut stdout = Vec::with_capacity(64 * 1024);
    let mut stderr = Vec::with_capacity(64 * 1024);
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    let mut active = None;
    let status = crate::process::run_piped(
        &mut command,
        Some(timeout),
        Some(cancelled),
        |pid| {
            active = Some(crate::process::ActiveProcessGuard::new(active_pid, pid)?);
            Ok(())
        },
        |event| {
            use crate::process::{OutputEvent, OutputStream};
            if let OutputEvent::Data(stream, bytes) = event {
                let (captured, limit, truncated) = match stream {
                    OutputStream::Stdout => (&mut stdout, stdout_limit, &mut stdout_truncated),
                    OutputStream::Stderr => (
                        &mut stderr,
                        MAX_METADATA_STDERR_BYTES,
                        &mut stderr_truncated,
                    ),
                };
                let retained = bytes.len().min(limit.saturating_sub(captured.len()));
                captured.extend_from_slice(&bytes[..retained]);
                *truncated |= retained < bytes.len();
                if stdout_truncated {
                    return Err(
                        "Output metadata/media terlalu besar untuk diproses dengan aman.".into(),
                    );
                }
            }
            Ok(())
        },
    )?;
    if stdout_truncated {
        return Err("Output metadata terlalu besar untuk diproses dengan aman.".into());
    }
    if stderr_truncated {
        stderr.extend_from_slice(b"\n[stderr dipotong karena terlalu panjang]");
    }
    Ok(CapturedOutput {
        status,
        stdout,
        stderr,
    })
}

#[derive(Clone, PartialEq, Eq)]
struct NodeIdentity {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    permissions: std::fs::Permissions,
}

static NODE_PROBE: OnceLock<Mutex<Option<NodeIdentity>>> = OnceLock::new();

fn probe_node_cached(
    cache: &Mutex<Option<NodeIdentity>>,
    program: &Path,
    cancelled: &AtomicBool,
    probe: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    crate::io_cancel::check(cancelled)?;
    let metadata = match std::fs::metadata(program) {
        Ok(metadata) => metadata,
        Err(error) => {
            eprintln!("WhisperTube: runtime Node.js tidak tersedia: {error}");
            return Ok(false);
        }
    };
    let identity = NodeIdentity {
        path: program.into(),
        size: metadata.len(),
        modified: metadata.modified().ok(),
        permissions: metadata.permissions(),
    };
    if identity.modified.is_some()
        && cache
            .lock()
            .map_err(|_| "Cache runtime Node.js terkunci.")?
            .as_ref()
            == Some(&identity)
    {
        return Ok(true);
    }
    let available = probe()?;
    crate::io_cancel::check(cancelled)?;
    // Never cache failures: installing/fixing Node must work on the next try.
    *cache
        .lock()
        .map_err(|_| "Cache runtime Node.js terkunci.")? = available.then_some(identity);
    Ok(available)
}

fn javascript_program(name: &str) -> Option<PathBuf> {
    let mut directories = Vec::new();
    #[cfg(windows)]
    if let Some(parent) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
    {
        directories.push(parent);
    }
    if let Some(path) = std::env::var_os("PATH") {
        directories.extend(std::env::split_paths(&path));
    }
    javascript_program_in(name, directories)
}

fn javascript_program_in(
    name: &str,
    directories: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    let name = crate::paths::exe_name(name);
    directories
        .into_iter()
        // PATH entries may be symlinks (Homebrew and version managers). Resolve
        // each candidate before validating it, preserving executable precedence.
        .filter_map(|directory| std::fs::canonicalize(directory.join(&name)).ok())
        .find(|candidate| {
            if !is_regular_file(candidate) {
                return false;
            }
            #[cfg(unix)]
            {
                use std::{ffi::CString, os::unix::ffi::OsStrExt};
                // Check effective-user execute access (including ACLs), not just
                // mode bits. Spawn errors still propagate through the probe.
                CString::new(candidate.as_os_str().as_bytes()).is_ok_and(|path| unsafe {
                    libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS)
                        == 0
                })
            }
            #[cfg(not(unix))]
            true
        })
}

fn selected_js_runtime(runtime: &str, program: &Path) -> Vec<OsString> {
    debug_assert!(program.is_absolute());
    let mut spec = OsString::from(runtime);
    spec.push(":");
    spec.push(program);
    vec!["--no-js-runtimes".into(), "--js-runtimes".into(), spec]
}

fn js_runtime_args(
    active_pid: &Mutex<Option<u32>>,
    cancelled: &AtomicBool,
) -> Result<Vec<OsString>, String> {
    crate::io_cancel::check(cancelled)?;
    let Some(program) = javascript_program("node") else {
        return Ok(Vec::new());
    };
    let node_available = probe_node_cached(
        NODE_PROBE.get_or_init(|| Mutex::new(None)),
        &program,
        cancelled,
        || {
            let mut command = Command::new(&program);
            configure_node_version_probe(&mut command);
            crate::process::probe_optional_runtime(
                &mut command,
                Duration::from_secs(3),
                active_pid,
                cancelled,
            )
        },
    )?;
    Ok(if node_available {
        selected_js_runtime("node", &program)
    } else {
        Vec::new()
    })
}

const NODE_VERSION_CHECK: &str =
    "process.exit(Number(process.versions.node.split('.')[0]) >= 22 ? 0 : 1)";
const DENO_VERSION_CHECK: &str = "const [major,minor]=Deno.version.deno.split('.').map(Number); Deno.exit(major>2||(major===2&&minor>=3)?0:1)";

fn configure_node_version_probe(command: &mut Command) {
    command.args(["-e", NODE_VERSION_CHECK]);
}

fn bundled_js_runtime_args(yt_dlp: &Path) -> Option<Vec<OsString>> {
    let program = yt_dlp.with_file_name(crate::paths::exe_name("qjs"));
    (program.is_absolute() && is_regular_file(&program))
        .then(|| selected_js_runtime("quickjs", &program))
}

/// QuickJS-NG and yt-dlp's EJS scripts ship together in application bundles.
/// Other platforms do not require a runtime up front, but can delegate to YouTube.
pub fn source_js_runtime_args(
    url: &str,
    yt_dlp: &Path,
    active_pid: &Mutex<Option<u32>>,
    cancelled: &AtomicBool,
) -> Result<Vec<OsString>, String> {
    crate::io_cancel::check(cancelled)?;
    if let Some(args) = bundled_js_runtime_args(yt_dlp) {
        return Ok(args);
    }
    // Source checkouts prepared before QuickJS-NG can still use an external runtime.
    select_source_js_runtime_args(url, js_runtime_args(active_pid, cancelled)?, || {
        let Some(program) = javascript_program("deno") else {
            return Ok(None);
        };
        let mut deno = Command::new(&program);
        deno.args(["eval", DENO_VERSION_CHECK]);
        let available = crate::process::probe_optional_runtime(
            &mut deno,
            Duration::from_secs(3),
            active_pid,
            cancelled,
        )?;
        Ok(available.then_some(program))
    })
}

fn select_source_js_runtime_args(
    url: &str,
    node_args: Vec<OsString>,
    probe_deno: impl FnOnce() -> Result<Option<PathBuf>, String>,
) -> Result<Vec<OsString>, String> {
    if !node_args.is_empty() {
        return Ok(node_args);
    }
    // A supported source such as Tumblr can delegate an embed to YouTube.
    if let Some(program) = probe_deno()? {
        return Ok(selected_js_runtime("deno", &program));
    }
    if is_youtube_source(url) {
        return Err(format!("{SOURCE_JS_RUNTIME_ERROR_PREFIX}QuickJS-NG bawaan tidak tersedia, dan Node.js 22+ atau Deno 2.3+ tidak ditemukan. Pasang ulang WhisperTube atau jalankan setup runtime platform jika menggunakan source."));
    }
    Ok(vec!["--no-js-runtimes".into()])
}

fn is_youtube_source(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| host_matches(&host, "youtube.com") || host_matches(&host, "youtu.be"))
}

fn contains_any(value: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| value.contains(needle))
}

fn is_membership_error(normalized: &str) -> bool {
    contains_any(
        normalized,
        &[
            "available to this channel's members",
            "members-only",
            "members only",
            "join this channel",
        ],
    )
}

fn is_access_error(normalized: &str) -> bool {
    contains_any(
        normalized,
        &[
            "sign in to confirm",
            "login required",
            "authentication is required",
            "login-required",
            "private video",
            "age-restricted",
            "age restricted",
            "http error 401",
        ],
    )
}

fn is_unavailable_error(normalized: &str) -> bool {
    contains_any(
        normalized,
        &[
            "video unavailable",
            "requested content is not available",
            "http error 404",
            "geo-restricted",
            "geoblocked",
            "drm",
            "no video formats",
            "no video could be found in this tweet",
            "this broadcast is no longer available",
        ],
    )
}

fn is_tiktok_url(safe_url: &str) -> bool {
    let is_tiktok = Url::parse(safe_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .and_then(|host| source_for_host(&host))
        .is_some_and(|source| source.label == "TikTok");

    is_tiktok
}

fn metadata_retry_reason(safe_url: &str, error: &str) -> Option<MetadataRetryReason> {
    let normalized = error.to_ascii_lowercase();
    if is_membership_error(&normalized)
        || is_access_error(&normalized)
        || is_unavailable_error(&normalized)
        || normalized.contains("http error 403")
    {
        return None;
    }

    if is_tiktok_url(safe_url) && normalized.contains(TIKTOK_REHYDRATION_ERROR) {
        return Some(MetadataRetryReason::TikTokRehydration);
    }

    if normalized.contains("http error 429") {
        return Some(MetadataRetryReason::RateLimited);
    }

    let transient_http_error = [
        "http error 408",
        "http error 425",
        "http error 500",
        "http error 502",
        "http error 503",
        "http error 504",
        "http error 521",
        "http error 522",
        "http error 523",
        "http error 524",
    ];
    let transient_network_error = [
        "timed out",
        "timeout",
        "connection reset",
        "connection aborted",
        "connection refused",
        "temporary failure in name resolution",
        "network is unreachable",
        "incomplete read",
        "remote end closed connection",
    ];

    if transient_http_error
        .iter()
        .chain(transient_network_error.iter())
        .any(|needle| normalized.contains(needle))
    {
        Some(MetadataRetryReason::TransientNetwork)
    } else {
        None
    }
}

fn metadata_error_prefix(safe_url: &str, error: &str) -> &'static str {
    let normalized = error.to_ascii_lowercase();
    if is_membership_error(&normalized) {
        return SOURCE_MEMBERSHIP_ERROR_PREFIX;
    }
    if normalized.contains("no supported javascript runtime")
        || normalized.contains("the page needs to be reloaded")
    {
        return SOURCE_JS_RUNTIME_ERROR_PREFIX;
    }
    if normalized.contains("session request failed") && normalized.contains("http error 403") {
        return SOURCE_BLOCKED_ERROR_PREFIX;
    }
    if is_access_error(&normalized) {
        return SOURCE_ACCESS_ERROR_PREFIX;
    }
    if normalized.contains("http error 403")
        || normalized.contains("your ip address is unable to access")
    {
        return SOURCE_BLOCKED_ERROR_PREFIX;
    }
    if is_unavailable_error(&normalized) {
        return SOURCE_UNAVAILABLE_ERROR_PREFIX;
    }
    if metadata_retry_reason(safe_url, error).is_none()
        && contains_any(
            &normalized,
            &[
                "an extractor error has occurred",
                "unable to extract initial state",
                "failed to extract",
                "cannot parse data",
            ],
        )
    {
        return SOURCE_EXTRACTOR_ERROR_PREFIX;
    }
    match metadata_retry_reason(safe_url, error) {
        Some(MetadataRetryReason::TikTokRehydration) => TIKTOK_TRANSIENT_ERROR_PREFIX,
        Some(MetadataRetryReason::RateLimited) => SOURCE_RATE_LIMITED_ERROR_PREFIX,
        Some(MetadataRetryReason::TransientNetwork) => SOURCE_TRANSIENT_ERROR_PREFIX,
        None => "",
    }
}

fn parse_media_metadata(bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(bytes).map_err(|error| {
        // --no-playlist still emits one record per video for a multi-video
        // tweet. Never silently transcribe only the first attachment.
        let mut records = serde_json::Deserializer::from_slice(bytes).into_iter::<Value>();
        let mut twitter_videos = 0;
        if records.all(|record| {
            twitter_videos += 1;
            record.is_ok_and(|item| item["extractor_key"] == "Twitter")
        }) && twitter_videos > 1 {
            return "media_source_x_multiple:Postingan X berisi beberapa video. Tambahkan #video=2 di akhir URL postingan untuk memilih video kedua.".into();
        }
        format!("{SOURCE_METADATA_ERROR_PREFIX}Output metadata yt-dlp tidak valid: {error}")
    })
}

pub async fn inspect_media(
    app: AppHandle,
    url: String,
    cookies_path: Option<String>,
    active_pid: Arc<Mutex<Option<u32>>>,
    cancelled: Arc<AtomicBool>,
    operation: crate::state::OperationGuard,
    for_download: bool,
) -> Result<VideoMetadata, String> {
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        if cancelled.load(Ordering::SeqCst) {
            return Err("Pemeriksaan metadata dibatalkan.".into());
        }
        let url = validated_media_url(&url)
            .map_err(|error| format!("{SOURCE_INPUT_ERROR_PREFIX}{error}"))?;
        let yt_dlp = tool_path(&app, "yt-dlp")?;
        if !is_regular_file(&yt_dlp) {
            return Err(format!(
                "{SOURCE_RUNTIME_ERROR_PREFIX}yt-dlp belum terpasang. Pasang ulang WhisperTube atau gunakan script setup sesuai platform jika menjalankan dari source."
            ));
        }
        let cookie_jar = CookieJar::prepare(&app, cookies_path.as_deref(), &cancelled)
            .map_err(|error| {
                if crate::io_cancel::is_cancellation_error(&error) {
                    error
                } else {
                    format!("{SOURCE_COOKIE_FILE_ERROR_PREFIX}{error}")
                }
            })?;
        let safe_url = resolve_validated_media_url(url, &cookie_jar, &cancelled)?;
        let runtime_args = source_js_runtime_args(&safe_url, &yt_dlp, &active_pid, &cancelled)?;
        let output = {
            let mut attempt = 0;
            loop {
                attempt += 1;
                let mut command = Command::new(&yt_dlp);
                command.args(YT_DLP_EXTRACTOR_ARGS);
                if is_youtube_url(&safe_url) {
                    command.args(["-f", AUDIO_FORMAT]);
                }
                command.args([
                    "--print",
                    METADATA_PRINT_TEMPLATE,
                    "--skip-download",
                    "--no-playlist",
                    "--no-warnings",
                ]);
                command.args(&runtime_args);
                command.args(cookie_jar.args());
                if let Some((_, index)) = x_video_selection(&safe_url) {
                    command.args(["--match-filter", &format!("playlist_index = {index}")]);
                }
                command.args(media_url_args(&safe_url));
                let output = run_output(command, &active_pid, &cancelled);
                let retry = match &output {
                    Ok(output) if !output.status.success() =>
                        metadata_retry_reason(&safe_url, String::from_utf8_lossy(&output.stderr).trim()).is_some(),
                    Err(error) => crate::process::is_process_timeout(error),
                    Ok(_) => false,
                };
                if !retry || attempt >= METADATA_MAX_ATTEMPTS {
                    break output?;
                }

                if cancelled.load(Ordering::SeqCst) {
                    return Err("Pemeriksaan metadata dibatalkan.".into());
                }
                crate::io_cancel::sleep(METADATA_RETRY_BASE_DELAY * attempt as u32, &cancelled)
                    .map_err(|_| "Pemeriksaan metadata dibatalkan.".to_string())?;
            }
        };

        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let error_prefix = metadata_error_prefix(&safe_url, &error);
            return Err(if error.is_empty() {
                "Metadata video gagal dibaca. Untuk video yang memerlukan login, import cookies.txt yang masih baru.".into()
            } else {
                format!("{error_prefix}yt-dlp: {error}")
            });
        }
        if output.stdout.is_empty() && x_video_selection(&safe_url).is_some() {
            return Err("media_source_x_multiple:Periksa nomor video di tautan X.".into());
        }
        let value = parse_media_metadata(&output.stdout)?;
        let duration = inspected_duration(&value, &safe_url, || {
            duration_probe::recover_public_duration(&app, &yt_dlp, &safe_url, &runtime_args, &cookie_jar, &active_pid, &cancelled)
                .map_err(|error| if cancelled.load(Ordering::SeqCst) || error.starts_with(SOURCE_DURATION_ERROR_PREFIX) { error } else { format!("{SOURCE_UNKNOWN_DURATION_ERROR_PREFIX}{error}") })
        })?;
        let title = required_metadata_text(
            &value,
            "title",
            "Untitled video",
            MAX_METADATA_TITLE_BYTES,
        )?;
        let channel = metadata_channel(&value)?;
        // A separate download must not replace the track chosen for a pending transcript.
        if !for_download {
            *app.state::<crate::state::AppState>().youtube_audio.lock()
                .map_err(|_| "Pilihan audio YouTube terkunci.")? =
                is_youtube_url(&safe_url).then(|| YouTubeAudio::inspected(&value)).flatten();
        }
        Ok(VideoMetadata {
            audio_recovered: false,
            id: required_metadata_text(&value, "id", "unknown", MAX_METADATA_ID_BYTES)?,
            title,
            channel: channel.to_string(),
            duration,
            thumbnail: safe_thumbnail(&value),
            webpage_url: safe_webpage_url(&value, &safe_url),
            availability: optional_metadata_text(
                &value,
                "availability",
                MAX_METADATA_AVAILABILITY_BYTES,
            ),
            source: source_label_from_metadata(&value, &safe_url)?,
        })
    })
    .await
    .map_err(|e| format!("Metadata task gagal: {e}"))?
}

#[cfg(test)]
mod tests {
    #[test]
    fn linux_ffmpeg_finds_host_ca_bundles_without_overriding_ssl_cert_file() {
        for bundle in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/ca-bundle.pem",
            "/etc/ssl/cert.pem",
        ] {
            let bundle = super::Path::new(bundle);
            assert_eq!(
                super::linux_ffmpeg_ca_bundle(false, |path| path == bundle),
                Some(bundle)
            );
        }
        assert_eq!(super::linux_ffmpeg_ca_bundle(false, |_| false), None);
        assert_eq!(
            super::linux_ffmpeg_ca_bundle(true, |_| panic!("explicit CA override")),
            None
        );
    }

    #[tokio::test]
    async fn short_link_retries_http_503_before_following_a_redirect() {
        use reqwest::{header, StatusCode};

        let start = super::validated_media_url("https://pin.it/example").unwrap();
        let cookies = super::ShortLinkCookies::default();
        let cancelled = super::AtomicBool::new(false);
        let target = "https://www.pinterest.com/pin/123/";
        let mut headers = header::HeaderMap::new();
        headers.insert(header::LOCATION, header::HeaderValue::from_static(target));
        let mut statuses = [StatusCode::SERVICE_UNAVAILABLE, StatusCode::FOUND].into_iter();
        let resolved = super::resolve_short_link_with_fetch(
            start.clone(),
            super::short_link_domains(&start).unwrap(),
            &cookies,
            &cancelled,
            |url, _| {
                assert_eq!(url, start);
                std::future::ready(super::short_link_location(
                    &url,
                    statuses.next().expect("unexpected request"),
                    &headers,
                ))
            },
        )
        .await
        .unwrap();
        assert_eq!(resolved, target);
        assert!(statuses.next().is_none());
    }

    #[tokio::test]
    async fn short_link_stops_on_permanent_error_or_cancellation_during_retry() {
        use reqwest::{header::HeaderMap, StatusCode};

        let start = super::validated_media_url("https://pin.it/example").unwrap();
        let cookies = super::ShortLinkCookies::default();
        for (status, cancel) in [
            (StatusCode::FORBIDDEN, false),
            (StatusCode::TOO_MANY_REQUESTS, true),
        ] {
            let token = super::AtomicBool::new(false);
            let mut calls = 0;
            let error = super::resolve_short_link_with_fetch(
                start.clone(),
                super::short_link_domains(&start).unwrap(),
                &cookies,
                &token,
                |url, _| {
                    calls += 1;
                    token.store(cancel, super::Ordering::SeqCst);
                    std::future::ready(super::short_link_location(&url, status, &HeaderMap::new()))
                },
            )
            .await
            .unwrap_err();
            assert_eq!(calls, 1);
            if cancel {
                assert!(crate::io_cancel::is_cancellation_error(&error));
            } else {
                assert!(error.starts_with(super::SOURCE_BLOCKED_ERROR_PREFIX));
            }
        }
    }

    #[tokio::test]
    async fn short_link_retry_budget_is_finite() {
        use reqwest::{header::HeaderMap, StatusCode};

        let start = super::validated_media_url("https://pin.it/example").unwrap();
        let cookies = super::ShortLinkCookies::default();
        let cancelled = super::AtomicBool::new(false);
        let mut calls = 0;
        let error = super::resolve_short_link_with_fetch(
            start.clone(),
            super::short_link_domains(&start).unwrap(),
            &cookies,
            &cancelled,
            |url, _| {
                calls += 1;
                std::future::ready(super::short_link_location(
                    &url,
                    StatusCode::TOO_MANY_REQUESTS,
                    &HeaderMap::new(),
                ))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(calls, super::METADATA_MAX_ATTEMPTS);
        assert!(error.starts_with(super::SOURCE_RATE_LIMITED_ERROR_PREFIX));
    }

    #[tokio::test]
    async fn short_media_links_resolve_to_platform_extractor_urls() {
        use super::{follow_short_link, short_link_domains, validated_media_url, ShortLinkCookies};

        let cookies = ShortLinkCookies::default();
        let cases = [
            &[
                "https://redd.it/6rrwyj",
                "https://www.reddit.com/comments/6rrwyj",
            ][..],
            &[
                "https://v.redd.it/zv89llsvexdz",
                "https://www.reddit.com/video/zv89llsvexdz",
                "https://www.reddit.com/r/videos/comments/6rrwyj/",
            ],
            &[
                "https://www.reddit.com/r/videos/s/Q8aq74hmbe/?utm_source=share",
                "https://www.reddit.com/r/videos/comments/6rrwyj/",
            ],
            &[
                "https://instagr.am/p/BsmchkrFN-q/",
                "https://www.instagram.com/p/BsmchkrFN-q/?short_redirect=1",
            ],
            &[
                "https://m.instagram.com/reel/Chunk8-jurw/",
                "https://www.instagram.com/reel/Chunk8-jurw/",
            ],
            &[
                "https://www.instagram.com/share/reel/_69O6RoGd/",
                "https://m.instagram.com/reel/DB0YWyzPdcX/?igsh=example",
                "https://www.instagram.com/reel/DB0YWyzPdcX/?igsh=example",
            ],
            &[
                "https://www.instagram.com/share/reel/_69O6RoGd",
                "https://www.instagram.com/reel/DB0YWyzPdcX/",
            ],
            &[
                "https://www.instagram.com/share/reel/_69O6RoGd/?igsh=example",
                "https://www.instagram.com/reel/DB0YWyzPdcX/",
            ],
            &[
                "https://www.instagram.com/share/p/_o22CKDyw",
                "https://www.instagram.com/reel/DIxIO-ATiiv/",
            ],
            &[
                "https://www.instagram.com/share/p/BAKO-f_Mje/?igsh=example",
                "https://www.instagram.com/p/DDwv5NgM0XU/",
            ],
            &[
                "https://pin.it/1IDcxxi",
                "https://api.pinterest.com/url_shortener/1IDcxxi/redirect/",
                "https://www.pinterest.com/pin/1084663891475263837/sent/",
            ],
            &[
                "https://pin.it/L5rTJI5D0",
                "https://api.pinterest.com/url_shortener/L5rTJI5D0/redirect/",
                "https://www.pinterest.co.uk/pin/1017813584540912690/sent/",
            ],
            &[
                "https://pin.it/example",
                "https://www.pinterest.de/pin/1084663891475263837/",
            ],
            &[
                "https://pin.it/info-example",
                "https://api.pinterest.com/url_shortener/info-example/redirect/",
                "https://www.pinterest.info/pin/664281013778109217/",
            ],
            &[
                "https://fb.watch/vAbcDefghi/",
                "https://www.facebook.com/watch/?v=974159357849080",
            ],
            &[
                "https://www.facebook.com/share/r/AbC123/?mibextid=example",
                "https://www.facebook.com/reel/123456789/",
            ],
            &[
                "https://m.facebook.com/share/v/DeF456",
                "https://www.facebook.com/example/videos/987654321/",
            ],
            &[
                "https://www.facebook.com/share/p/GhI789/?mibextid=example",
                "https://www.facebook.com/groups/example/posts/987654321/",
            ],
            &[
                "https://b23.tv/abCDef1",
                "https://www.bilibili.com/video/BV1GJ411x7h7",
            ],
        ];

        for chain in cases {
            let url = validated_media_url(chain[0]).unwrap();
            let domains = short_link_domains(&url).unwrap();
            let mut redirects = chain.windows(2);
            let resolved = follow_short_link(url, domains, &cookies, |request, cookie| {
                let hop = redirects.next().expect("unexpected request");
                assert_eq!(request.as_str(), hop[0]);
                assert!(cookie.is_none());
                std::future::ready(Ok(hop[1].to_owned()))
            })
            .await
            .unwrap();
            assert_eq!(resolved.as_str(), *chain.last().unwrap());
            assert!(redirects.next().is_none());
        }
    }

    #[tokio::test]
    async fn reddit_share_paths_only_follow_redirects_within_reddit() {
        use super::{follow_short_link, short_link_domains, validated_media_url, ShortLinkCookies};

        let cookies = ShortLinkCookies::default();
        let url = validated_media_url("https://reddit.com/r/videos/s/Q8aq74hmbe").unwrap();
        let domains = short_link_domains(&url).unwrap();
        for target in [
            "https://www.youtube.com/watch?v=example",
            "https://www.pinterest.co.uk/pin/1017813584540912690/",
            "https://reddit.com.evil.example/r/videos/comments/6rrwyj/",
            "http://reddit.com/r/videos/comments/6rrwyj/",
        ] {
            let mut calls = 0;
            let error = follow_short_link(url.clone(), domains, &cookies, |request, _| {
                assert_eq!(request, url);
                calls += 1;
                std::future::ready(Ok(target.to_owned()))
            })
            .await
            .unwrap_err();
            assert!(error.starts_with(super::SOURCE_INPUT_ERROR_PREFIX));
            assert_eq!(calls, 1);
        }

        for path in [
            "/r/videos/comments/6rrwyj/",
            "/r/videos/s/",
            "/r//s/Q8aq74hmbe",
            "/r/videos/s/Q8aq74hmbe/extra",
        ] {
            let url = validated_media_url(&format!("https://reddit.com{path}")).unwrap();
            assert!(short_link_domains(&url).is_none(), "{path}");
        }
    }

    #[tokio::test]
    async fn short_media_links_validate_each_redirect_before_requesting_it() {
        use super::{follow_short_link, short_link_domains, validated_media_url, ShortLinkCookies};

        let cookies = ShortLinkCookies::default();
        let url = validated_media_url("https://pin.it/example").unwrap();
        let domains = short_link_domains(&url).unwrap();
        for target in [
            "https://www.reddit.com/comments/6rrwyj",
            "http://www.pinterest.com/pin/123/",
            "https://www.pinterest.com:444/pin/123/",
            "https://user@www.pinterest.com/pin/123/",
            "http://www.pinterest.co.uk/pin/123/",
            "https://www.pinterest.co.uk:444/pin/123/",
            "https://user@www.pinterest.co.uk/pin/123/",
            "https://www.pinterest.co.uk.example/pin/123/",
            "https://notpinterest.co.uk/pin/123/",
        ] {
            let mut calls = 0;
            let error = follow_short_link(url.clone(), domains, &cookies, |request, _| {
                assert_eq!(request, url);
                calls += 1;
                std::future::ready(Ok(target.to_owned()))
            })
            .await
            .unwrap_err();
            assert!(error.starts_with(super::SOURCE_INPUT_ERROR_PREFIX));
            assert_eq!(calls, 1);
        }

        let mut calls = 0;
        let error = follow_short_link(url, domains, &cookies, |request, _| {
            assert_eq!(
                request.path(),
                if calls == 0 { "/example" } else { "/loop" }
            );
            calls += 1;
            std::future::ready(Ok("/loop".into()))
        })
        .await
        .unwrap_err();
        assert!(error.contains("batas pengalihan"));
        assert_eq!(calls, super::MAX_SHORT_LINK_REDIRECTS);
    }

    #[tokio::test]
    async fn facebook_bilibili_and_instagram_short_links_reject_disallowed_redirects() {
        use super::{follow_short_link, short_link_domains, validated_media_url, ShortLinkCookies};

        let cookies = ShortLinkCookies::default();
        for (source, target) in [
            (
                "https://fb.watch/example/",
                "https://www.bilibili.com/video/BV1GJ411x7h7",
            ),
            (
                "https://www.facebook.com/share/r/AbC123/",
                "https://www.youtube.com/watch?v=example",
            ),
            (
                "https://www.facebook.com/share/p/GhI789/",
                "https://www.youtube.com/watch?v=example",
            ),
            (
                "https://m.facebook.com/share/v/DeF456/",
                "https://www.facebook.com.evil.example/watch/?v=987654321",
            ),
            (
                "https://m.facebook.com/share/v/DeF456/",
                "http://www.facebook.com/watch/?v=987654321",
            ),
            (
                "https://www.facebook.com/share/r/AbC123/",
                "https://www.facebook.com:444/reel/123456789/",
            ),
            (
                "https://b23.tv/example",
                "https://www.facebook.com/watch/?v=974159357849080",
            ),
            (
                "https://www.instagram.com/share/p/_o22CKDyw",
                "https://www.youtube.com/watch?v=example",
            ),
        ] {
            let url = validated_media_url(source).unwrap();
            let domains = short_link_domains(&url).unwrap();
            let mut calls = 0;
            let error = follow_short_link(url, domains, &cookies, |request, _| {
                assert_eq!(request.as_str(), source);
                calls += 1;
                std::future::ready(Ok(target.to_owned()))
            })
            .await
            .unwrap_err();
            assert!(error.starts_with(super::SOURCE_INPUT_ERROR_PREFIX));
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn only_supported_facebook_share_paths_trigger_resolution() {
        use super::{short_link_domains, validated_media_url};

        for path in [
            "/share/r/",
            "/share/v/DeF456/extra",
            "/share/p/",
            "/share/p/GhI789/extra",
            "/reel/123456789/",
        ] {
            let url = validated_media_url(&format!("https://www.facebook.com{path}")).unwrap();
            assert!(short_link_domains(&url).is_none(), "{path}");
        }
    }

    #[test]
    fn only_supported_instagram_share_paths_trigger_resolution() {
        use super::{short_link_domains, validated_media_url};

        for path in [
            "/share/reel/",
            "/share/reel/_69O6RoGd/extra",
            "/share/p/",
            "/share/p/_o22CKDyw/extra",
            "/share/story/example/",
            "/reel/DB0YWyzPdcX/",
            "/p/DDwv5NgM0XU/",
        ] {
            let url = validated_media_url(&format!("https://www.instagram.com{path}")).unwrap();
            assert!(short_link_domains(&url).is_none(), "{path}");
        }
    }

    #[test]
    fn resolve_media_url_preserves_ordinary_urls_and_cancellation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let cancelled = AtomicBool::new(false);
        let cookie_jar = super::CookieJar::default();
        let url = "https://www.reddit.com/r/videos/comments/6rrwyj/";
        assert_eq!(
            super::resolve_media_url(url, &cookie_jar, &cancelled).unwrap(),
            url
        );
        cancelled.store(true, Ordering::SeqCst);
        let error = super::resolve_media_url("https://pin.it/example", &cookie_jar, &cancelled)
            .unwrap_err();
        assert!(crate::io_cancel::is_cancellation_error(&error));
    }

    #[tokio::test]
    async fn short_link_requires_and_scopes_the_imported_session_on_each_hop() {
        use super::{follow_short_link, short_link_domains, validated_media_url, ShortLinkCookies};
        use std::sync::atomic::AtomicBool;

        let url = validated_media_url("https://www.facebook.com/share/p/GhI789/").unwrap();
        let domains = short_link_domains(&url).unwrap();
        let fixture = concat!(
            "# Netscape HTTP Cookie File\r\n",
            "#HttpOnly_.facebook.com\tTRUE\t/\tTRUE\t0\tsession\tfake-facebook\r\n",
            "fb.watch\tFALSE\t/\tTRUE\t0\tsession\tfake-shortener\n",
            "youtube.com\tTRUE\t/\tTRUE\t0\tsession\tfake-unrelated\n"
        );
        let cookies =
            ShortLinkCookies::read(fixture.as_bytes(), domains, &AtomicBool::new(false)).unwrap();
        let mut requests = 0;
        let resolved = follow_short_link(url, domains, &cookies, |request, cookie| {
            let (host, expected, target) = match requests {
                0 => (
                    "www.facebook.com",
                    "session=fake-facebook",
                    "https://fb.watch/second/",
                ),
                1 => (
                    "fb.watch",
                    "session=fake-shortener",
                    "https://www.facebook.com/example/posts/987654321/",
                ),
                _ => panic!("unexpected redirect"),
            };
            assert_eq!(request.host_str(), Some(host));
            let cookie = cookie.expect("redirect requires a matching session");
            assert_eq!(cookie, expected);
            assert!(cookie.is_sensitive());
            requests += 1;
            std::future::ready(Ok(target.into()))
        })
        .await
        .unwrap();
        assert_eq!(requests, 2);
        assert_eq!(
            resolved.as_str(),
            "https://www.facebook.com/example/posts/987654321/"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn yt_dlp_runtime_arguments_preserve_non_unicode_paths() {
        use std::{ffi::OsString, process::Command};

        #[cfg(unix)]
        let directory = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![b'r', 0xff])
        };
        #[cfg(windows)]
        let directory = {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[u16::from(b'r'), 0xd800])
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join(directory);
        for runtime in ["node", "deno", "quickjs"] {
            let program = root.join(crate::paths::exe_name(runtime));
            assert!(program.to_str().is_none());
            let args = super::selected_js_runtime(runtime, &program);
            let mut command = Command::new("yt-dlp");
            command.args(args);
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(args.len(), 3);
            assert_eq!(args[0], "--no-js-runtimes");
            assert_eq!(args[1], "--js-runtimes");
            let prefix = format!("{runtime}:");
            assert_eq!(
                args[2].as_encoded_bytes().strip_prefix(prefix.as_bytes()),
                Some(program.as_os_str().as_encoded_bytes())
            );
        }
    }

    #[test]
    fn bundled_quickjs_is_used_for_direct_and_embedded_youtube_links() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let yt_dlp = root.join(crate::paths::exe_name("yt-dlp"));
        let qjs = root.join(crate::paths::exe_name("qjs"));
        assert!(super::bundled_js_runtime_args(&yt_dlp).is_none());
        std::fs::create_dir(&qjs).unwrap();
        assert!(super::bundled_js_runtime_args(&yt_dlp).is_none());
        std::fs::remove_dir(&qjs).unwrap();
        std::fs::write(&qjs, b"bundled executable fixture").unwrap();
        let active_pid = std::sync::Mutex::new(None);
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let expected = super::selected_js_runtime("quickjs", &qjs);
        for url in ["https://youtu.be/example", "https://www.tumblr.com/example"] {
            assert_eq!(
                super::source_js_runtime_args(url, &yt_dlp, &active_pid, &cancelled).unwrap(),
                expected
            );
        }
        assert!(active_pid.lock().unwrap().is_none());
    }

    #[test]
    fn tumblr_youtube_embed_uses_deno_when_node_is_unavailable() {
        // This Tumblr post delegates its embedded video to yt-dlp's YouTube extractor.
        let url = super::validate_media_url(
            "https://prozdvoices.tumblr.com/post/673201091169681408/what-recording-voice-acting-sounds-like",
        )
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let deno = temp.path().join(crate::paths::exe_name("deno"));
        let mut expected = std::ffi::OsString::from("deno:");
        expected.push(&deno);
        let args = super::select_source_js_runtime_args(&url, vec![], || Ok(Some(deno))).unwrap();
        assert_eq!(
            args,
            ["--no-js-runtimes".into(), "--js-runtimes".into(), expected]
        );
    }

    #[test]
    fn youtube_requires_js_but_other_sources_do_not() {
        for url in [
            "https://youtube.com/watch?v=x",
            "https://www.youtube.com/watch?v=x",
            "https://youtu.be/x",
        ] {
            let error = super::select_source_js_runtime_args(url, vec![], || Ok(None)).unwrap_err();
            assert!(error.starts_with("media_source_js_runtime:"));
            assert!(error.contains("Node.js 22+"));
            assert!(error.contains("Deno 2.3+"));
            let args = vec!["--js-runtimes".into(), "node:/runtime/node".into()];
            assert_eq!(
                super::select_source_js_runtime_args(url, args.clone(), || {
                    panic!("Deno should not be probed when Node is available")
                })
                .unwrap(),
                args
            );
        }
        for url in [
            "https://vimeo.com/123",
            "https://www.tiktok.com/video/123",
            "https://notyoutube.com/123",
        ] {
            assert_eq!(
                super::select_source_js_runtime_args(url, vec![], || Ok(None)).unwrap(),
                ["--no-js-runtimes"]
            );
        }
    }
    #[cfg(unix)]
    #[test]
    fn node_lookup_preserves_path_precedence_for_symlinks_and_skips_broken_links() {
        use std::{
            fs,
            os::unix::fs::{symlink, PermissionsExt},
        };
        let root =
            std::env::temp_dir().join(format!("whispertube-node-path-{}", uuid::Uuid::new_v4()));
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let managed = root.join("managed-node");
        fs::write(&managed, b"managed runtime").unwrap();
        fs::write(second.join("node"), b"system runtime").unwrap();
        fs::set_permissions(&managed, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(second.join("node"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&managed, first.join("node")).unwrap();
        assert_eq!(
            super::javascript_program_in("node", [first.clone(), second.clone()]),
            Some(fs::canonicalize(&managed).unwrap())
        );
        fs::remove_file(&managed).unwrap();
        assert_eq!(
            super::javascript_program_in("node", [first, second.clone()]),
            Some(fs::canonicalize(second.join("node")).unwrap())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn node_lookup_skips_non_executable_candidates_before_a_valid_runtime() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let root = std::env::temp_dir().join(format!("node-execute-{}", uuid::Uuid::new_v4()));
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        for (directory, mode) in [(&first, 0o644), (&second, 0o755)] {
            fs::write(directory.join("node"), b"runtime fixture").unwrap();
            fs::set_permissions(directory.join("node"), fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(
            super::javascript_program_in("node", [first.clone(), second.clone()]),
            Some(fs::canonicalize(second.join("node")).unwrap())
        );
        fs::set_permissions(first.join("node"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            super::javascript_program_in("node", [first.clone(), second]),
            Some(fs::canonicalize(first.join("node")).unwrap())
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn node_probe_reuses_success_but_retries_failures_and_changed_binaries() {
        use std::{
            cell::Cell,
            fs,
            sync::{atomic::AtomicBool, Mutex},
        };
        let program =
            std::env::temp_dir().join(format!("whispertube-node-cache-{}", uuid::Uuid::new_v4()));
        fs::write(&program, b"node fixture").unwrap();
        let cache = Mutex::new(None);
        let cancelled = AtomicBool::new(false);
        let calls = Cell::new(0);
        let probe = || {
            calls.set(calls.get() + 1);
            Ok(true)
        };
        assert!(super::probe_node_cached(&cache, &program, &cancelled, probe).unwrap());
        assert!(super::probe_node_cached(&cache, &program, &cancelled, probe).unwrap());
        assert_eq!(calls.get(), 1);
        fs::write(&program, b"new node fixture version").unwrap();
        assert!(super::probe_node_cached(&cache, &program, &cancelled, probe).unwrap());
        assert_eq!(calls.get(), 2);
        let empty = Mutex::new(None);
        assert!(!super::probe_node_cached(&empty, &program, &cancelled, || Ok(false)).unwrap());
        assert!(super::probe_node_cached(&empty, &program, &cancelled, probe).unwrap());
        assert_eq!(calls.get(), 3);
        let cancelled = AtomicBool::new(true);
        assert!(
            super::probe_node_cached(&cache, &program, &cancelled, || panic!(
                "must not probe after cancellation"
            ))
            .unwrap_err()
            .contains("dibatalkan")
        );
        fs::remove_file(program).unwrap();
    }

    #[test]
    fn missing_optional_node_binary_is_unavailable_without_becoming_a_source_error() {
        use std::{
            cell::Cell,
            sync::{atomic::AtomicBool, Mutex},
        };
        let program = std::env::temp_dir().join(format!(
            "whispertube-node-missing-{}{}",
            uuid::Uuid::new_v4(),
            if cfg!(windows) { ".exe" } else { "" }
        ));
        let cache = Mutex::new(None);
        let cancelled = AtomicBool::new(false);
        let calls = Cell::new(0);
        let available = super::probe_node_cached(&cache, &program, &cancelled, || {
            calls.set(calls.get() + 1);
            Ok(true)
        })
        .unwrap();

        assert!(!available);
        assert_eq!(calls.get(), 0);
        assert_eq!(
            super::select_source_js_runtime_args("https://vimeo.com/123", vec![], || Ok(None))
                .unwrap(),
            ["--no-js-runtimes"]
        );
    }
    use super::{
        metadata_error_prefix, metadata_retry_reason, safe_thumbnail, source_for_host,
        validate_media_duration, validate_media_url, MetadataRetryReason, METADATA_PRINT_TEMPLATE,
    };
    use serde_json::{json, Value};
    use std::{
        sync::{atomic::AtomicBool, Arc, Mutex},
        time::Duration,
    };

    #[test]
    fn youtube_post_live_replays_require_known_bounded_duration_and_explicit_ended_status() {
        // Metadata from the reported newly ended replay, including its real duration.
        let metadata = json!({
            "extractor_key": "Youtube", "duration": 3788,
            "is_live": false, "live_status": "post_live"
        });
        for url in [
            "https://www.youtube.com/live/kNhgpKpGxV4?si=share",
            "https://www.youtube.com/watch?v=kNhgpKpGxV4",
            "https://youtu.be/kNhgpKpGxV4",
        ] {
            assert_eq!(
                super::inspected_duration(&metadata, url, || panic!("no probe for YouTube")),
                Ok(3788.0)
            );
        }
        let url = "https://www.youtube.com/live/kNhgpKpGxV4";
        for (key, value) in [
            ("is_live", json!(true)),
            ("is_live", Value::Null),
            ("live_status", json!("is_live")),
            ("live_status", json!("is_upcoming")),
            ("duration", Value::Null),
            ("duration", json!(0)),
            ("duration", json!(-1)),
            ("duration", json!(28801)),
            ("extractor_key", json!("Generic")),
        ] {
            let mut invalid = metadata.clone();
            invalid[key] = value;
            assert!(super::inspected_duration(&invalid, url, || panic!("no probe")).is_err());
        }
        for url in [
            "https://vimeo.com/123",
            "https://youtube.com.evil.test/live/id",
            "https://user:password@youtube.com/live/id",
        ] {
            assert!(super::inspected_duration(&metadata, url, || panic!("no probe")).is_err());
        }
        for status in ["was_live", "not_live"] {
            let mut vod = metadata.clone();
            vod["live_status"] = json!(status);
            assert_eq!(
                super::inspected_duration(&vod, url, || panic!("no probe")),
                Ok(3788.0)
            );
        }
    }

    #[test]
    fn download_filter_allows_processing_replays_only_on_youtube_with_known_duration() {
        assert_eq!(
            super::download_media_filter("https://youtube.com/watch?v=id"),
            "!is_live & live_status !=? is_live & live_status !=? is_upcoming & duration <= 28800"
        );
        assert_eq!(
            super::download_media_filter("https://instagram.com/reel/id"),
            "!is_live & live_status !=? is_live & live_status !=? is_upcoming & live_status !=? post_live & duration <=? 28800"
        );
        assert!(!super::is_youtube_url(
            "https://youtube.com.evil.test/watch?v=id"
        ));
    }

    #[test]
    fn missing_reel_duration_is_recovered_but_live_and_other_sources_are_not() {
        let reel = "https://www.instagram.com/reels/Dez2E3jElJn/";
        let missing = json!({"extractor_key": "Instagram", "duration": null});
        assert_eq!(
            super::inspected_duration(&missing, reel, || Ok(61.97)).unwrap(),
            61.97
        );
        assert_eq!(
            super::inspected_duration(
                &json!({"extractor_key":"LinkedIn"}),
                "https://www.linkedin.com/posts/example-activity-7151241570371948544-id",
                || Ok(42.0)
            )
            .unwrap(),
            42.0
        );
        for status in ["is_live", "is_upcoming", "post_live"] {
            let live = json!({"extractor_key": "Instagram", "live_status": status});
            assert!(
                super::inspected_duration(&live, reel, || panic!("must not download live"))
                    .unwrap_err()
                    .starts_with("media_source_duration:")
            );
        }
        assert!(
            super::inspected_duration(&json!({"is_live": true}), reel, || panic!("live")).is_err()
        );
        assert_eq!(
            super::inspected_duration(&json!({"duration": 60}), reel, || panic!("known duration"))
                .unwrap(),
            60.0
        );
        assert!(
            super::inspected_duration(&json!({"duration": 28801}), reel, || panic!("too long"))
                .is_err()
        );
        assert!(super::inspected_duration(&missing, reel, || Ok(28801.0)).is_err());
        assert!(
            super::inspected_duration(&missing, reel, || Err("cancelled".into()))
                .unwrap_err()
                .contains("cancelled")
        );
        for url in [
            "https://user:password@instagram.com/reel/id",
            "https://instagram.com.evil.test/reel/id",
            "https://instagram.com/user/live",
            "https://instagram.com/p/id",
            "https://youtube.com/watch?v=id",
        ] {
            assert!(!super::is_instagram_reel(url));
            assert!(
                super::inspected_duration(&missing, url, || panic!("unsupported fallback"))
                    .unwrap_err()
                    .starts_with("media_source_duration_unknown:")
            );
        }
        assert!(
            super::inspected_duration(&json!({"extractor_key": "Other"}), reel, || panic!(
                "wrong extractor"
            ))
            .is_err()
        );
    }

    #[test]
    fn bounded_media_capture_aborts_and_clears_the_process_tracker() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process::tests::captured_probe_child",
                "--nocapture",
            ])
            .env("WHISPERTUBE_CAPTURE_CHILD", "large-stdout");
        let tracker = Arc::new(Mutex::new(None));
        let error = super::run_output_limited(
            command,
            &tracker,
            &Arc::new(AtomicBool::new(false)),
            4096,
            Duration::from_secs(5),
        )
        .err()
        .unwrap();
        assert!(error.contains("terlalu besar"));
        assert_eq!(*tracker.lock().unwrap(), None);
    }

    #[test]
    fn metadata_channel_preserves_precedence_and_skips_empty_or_invalid_values() {
        for channel in [
            json!(null),
            json!(""),
            json!(" \t\n"),
            json!(42),
            json!({}),
            json!([]),
        ] {
            assert_eq!(
                super::metadata_channel(&json!({"channel": channel, "uploader": "Uploader"}))
                    .unwrap(),
                "Uploader"
            );
        }
        assert_eq!(
            super::metadata_channel(&json!({"uploader": "Uploader"})).unwrap(),
            "Uploader"
        );
        assert_eq!(
            super::metadata_channel(&json!({"channel": " Channel ", "uploader": "Uploader"}))
                .unwrap(),
            " Channel "
        );
        for value in [
            json!({}),
            json!(null),
            json!([]),
            json!({"channel": null, "uploader": "  "}),
        ] {
            assert_eq!(super::metadata_channel(&value).unwrap(), "Unknown channel");
        }
        let oversized = "x".repeat(super::MAX_METADATA_CHANNEL_BYTES + 1);
        assert!(
            super::metadata_channel(&json!({"channel": oversized, "uploader": "Fallback"}))
                .is_err()
        );
        assert!(super::metadata_channel(&json!({"uploader": oversized})).is_err());
    }

    #[test]
    fn x_playlist_selection_survives_metadata_probe_and_retry() {
        let base = "https://x.com/primevideouk/status/1578401165338976258";
        for n in ["1", "2"] {
            let selected = format!("{base}#video={n}");
            assert_eq!(
                super::media_url_args(&selected),
                ["--playlist-items", n, base]
            );
            assert_eq!(
                super::safe_webpage_url(&serde_json::json!({"webpage_url": base}), &selected),
                selected
            );
            assert!(super::download_media_filter(&selected)
                .ends_with(&format!(" & playlist_index = {n}")));
        }
        for other in [
            "https://example.org/status/123#video=2",
            "https://x.com/user/status/123/video/2",
            "https://x.com/user/status/123#video=1,2",
        ] {
            assert_eq!(super::media_url_args(other), [other]);
        }
    }

    #[test]
    fn accepts_supported_social_video_hosts() {
        for url in [
            "https://www.youtube.com/watch?v=abc",
            "https://www.tiktok.com/@user/video/123",
            "https://x.com/user/status/123",
            "https://www.facebook.com/reel/123",
            "https://www.instagram.com/reel/123/",
            "https://www.reddit.com/r/test/comments/abc/video/",
            "https://www.pinterest.info/pin/664281013778109217/",
        ] {
            assert!(
                validate_media_url(url).is_ok(),
                "expected {url} to be accepted"
            );
        }
    }

    #[test]
    fn rejects_plaintext_http_urls() {
        assert!(validate_media_url("http://www.youtube.com/watch?v=abc").is_err());
    }

    #[test]
    fn rejects_overlong_video_urls() {
        let url = format!("https://youtube.com/watch?v={}", "x".repeat(9 * 1024));
        assert!(validate_media_url(&url).is_err());
    }

    #[test]
    fn rejects_live_unknown_and_excessively_long_media() {
        assert!(validate_media_duration(60.0, false).is_ok());
        assert!(validate_media_duration(0.0, false).is_err());
        assert!(validate_media_duration(f64::NAN, false).is_err());
        assert!(validate_media_duration(60.0, true).is_err());
        assert!(validate_media_duration(8.0 * 60.0 * 60.0, false).is_ok());
        assert!(validate_media_duration(8.0 * 60.0 * 60.0 + 1.0, false).is_err());
    }

    #[test]
    fn bounded_metadata_runner_rejects_oversized_stdout() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "process::tests::captured_probe_child",
                "--nocapture",
            ])
            .env("WHISPERTUBE_CAPTURE_CHILD", "large-stdout");
        let tracker = std::sync::Arc::new(std::sync::Mutex::new(None));
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        assert!(super::run_output(command, &tracker, &cancelled)
            .err()
            .unwrap()
            .contains("terlalu besar"));
        assert_eq!(*tracker.lock().unwrap(), None);
    }

    #[test]
    fn multiple_x_videos_require_an_explicit_attachment() {
        let first = r#"{"extractor_key":"Twitter","id":"1600649511827038209","duration":113.49}"#;
        let second = r#"{"extractor_key":"Twitter","id":"1600649511827013632","duration":102.226}"#;
        let parse_error = |s: String| {
            crate::types::ErrorPayload::from(super::parse_media_metadata(s.as_bytes()).unwrap_err())
                .code
        };
        assert_eq!(
            parse_error(format!("{first}\r\n{second}\r\n")),
            "media_source_x_multiple"
        );
        assert_eq!(
            super::parse_media_metadata(second.as_bytes()).unwrap()["duration"],
            102.226
        );
        for extra in ["broken", r#"{"extractor_key":"Youtube"}"#] {
            assert_eq!(
                parse_error(format!("{first}\n{extra}")),
                "media_source_metadata"
            );
        }
        for error in [
            "No video could be found in this tweet",
            "This broadcast is no longer available",
        ] {
            assert_eq!(
                metadata_error_prefix("https://x.com/user/status/123", error),
                super::SOURCE_UNAVAILABLE_ERROR_PREFIX
            );
        }
    }

    #[test]
    fn metadata_print_template_requests_only_bounded_fields() {
        for field in [
            "id",
            "title",
            "channel",
            "uploader",
            "duration",
            "is_live",
            "live_status",
            "thumbnail",
            "webpage_url",
            "availability",
            "extractor_key",
            "extractor",
        ] {
            assert!(
                METADATA_PRINT_TEMPLATE.contains(&format!("\"{field}\"")),
                "metadata template should contain field {field}"
            );
        }
        for placeholder in [
            r#"%(id|"unknown")j"#,
            r#"%(title|"Untitled video")j"#,
            "%(channel|null)j",
            "%(uploader|null)j",
            "%(duration|0)j",
            "%(is_live|false)j",
            "%(live_status|null)j",
            "%(thumbnail|null)j",
            "%(webpage_url|null)j",
            "%(availability|null)j",
            "%(extractor_key|null)j",
            "%(extractor|null)j",
        ] {
            assert!(
                METADATA_PRINT_TEMPLATE.contains(placeholder),
                "metadata template should contain placeholder {placeholder}"
            );
        }
        assert!(METADATA_PRINT_TEMPLATE.len() < 1024);
        assert!(!METADATA_PRINT_TEMPLATE.contains("formats"));
        assert!(!METADATA_PRINT_TEMPLATE.contains("automatic_captions"));
    }

    #[test]
    fn metadata_print_template_renders_valid_json_with_optional_defaults() {
        let mut rendered = METADATA_PRINT_TEMPLATE.to_string();
        for (placeholder, value) in [
            (r#"%(id|"unknown")j"#, r#""video-id""#),
            (r#"%(title|"Untitled video")j"#, r#""Video title""#),
            ("%(channel|null)j", "null"),
            ("%(uploader|null)j", r#""Uploader""#),
            ("%(duration|0)j", "3600"),
            ("%(is_live|false)j", "false"),
            ("%(live_status|null)j", "null"),
            ("%(thumbnail|null)j", "null"),
            ("%(webpage_url|null)j", r#""https://example.test/video""#),
            ("%(availability|null)j", "null"),
            ("%(language|null)j", "null"),
            ("%(vcodec|null)j", "null"),
            ("%(acodec|null)j", "null"),
            ("%(abr|null)j", "null"),
            ("%(asr|null)j", "null"),
            ("%(audio_channels|null)j", "null"),
            ("%(quality|null)j", "null"),
            ("%(language_preference|null)j", "null"),
            ("%(extractor_key|null)j", r#""Test""#),
            ("%(extractor|null)j", r#""test""#),
        ] {
            rendered = rendered.replace(placeholder, value);
        }

        let parsed: Value = serde_json::from_str(&rendered)
            .expect("metadata print template should render valid JSON");
        assert_eq!(parsed["id"], "video-id");
        assert_eq!(parsed["channel"], Value::Null);
        assert_eq!(parsed["uploader"], "Uploader");
        assert_eq!(parsed["duration"], 3600);
        assert_eq!(parsed["is_live"], false);
    }

    #[test]
    fn rejects_lookalike_or_unsupported_hosts() {
        assert!(validate_media_url("https://notyoutube.com/video").is_err());
        assert!(validate_media_url("https://youtube.com.evil.example/video").is_err());
        assert!(validate_media_url("https://example.com/video").is_err());
        assert!(source_for_host("cdn.tiktok.com").is_some());
    }

    #[test]
    fn thumbnail_policy_allows_platform_cdn_and_rejects_arbitrary_https_hosts() {
        assert!(safe_thumbnail(&json!({
            "thumbnail": "https://i.ytimg.com/vi/video-id/maxresdefault.jpg"
        }))
        .is_some());
        assert!(safe_thumbnail(&json!({
            "thumbnail": "https://tracking.example.test/thumb.jpg"
        }))
        .is_none());
        assert!(safe_thumbnail(&json!({
            "thumbnail": "https://static-cdn.jtvnw.net/cf_vods/preview.jpg"
        }))
        .is_some());
        for thumbnail in [
            "https://static-cdn.jtvnw.net.evil.example/preview.jpg",
            "https://evil.jtvnw.net/preview.jpg",
            "http://static-cdn.jtvnw.net/preview.jpg",
            "https://user:password@static-cdn.jtvnw.net/preview.jpg",
        ] {
            assert!(
                safe_thumbnail(&json!({"thumbnail": thumbnail})).is_none(),
                "{thumbnail}"
            );
        }
    }

    #[test]
    fn retries_tiktok_rehydration_errors() {
        let error = "ERROR: [TikTok] 123: Unable to extract universal data for rehydration";
        assert_eq!(
            metadata_retry_reason("https://www.tiktok.com/@user/video/123", error),
            Some(MetadataRetryReason::TikTokRehydration)
        );
        assert_ne!(
            metadata_retry_reason("https://www.youtube.com/watch?v=123", error),
            Some(MetadataRetryReason::TikTokRehydration)
        );
        assert_eq!(
            metadata_retry_reason(
                "https://www.tiktok.com/@user/video/123",
                "ERROR: unable to download video"
            ),
            None
        );
    }

    #[test]
    fn source_failures_distinguish_access_blocks_from_explicit_login_and_extractor_breakage() {
        let reddit = "https://www.reddit.com/r/test/comments/example";
        for (message, expected) in [
            ("Session request failed: HTTP Error 403: Blocked\nAccount authentication is required", super::SOURCE_BLOCKED_ERROR_PREFIX),
            ("Account authentication is required", super::SOURCE_ACCESS_ERROR_PREFIX),
            ("HTTP Error 403: Forbidden", super::SOURCE_BLOCKED_ERROR_PREFIX),
            ("An extractor error has occurred. KeyError('bvid')", super::SOURCE_EXTRACTOR_ERROR_PREFIX),
            ("Unable to extract initial state", super::SOURCE_EXTRACTOR_ERROR_PREFIX),
            ("Connection timed out", super::SOURCE_TRANSIENT_ERROR_PREFIX),
            ("HTTP Error 429; An extractor error has occurred", super::SOURCE_RATE_LIMITED_ERROR_PREFIX),
            ("Connection timed out; failed to extract", super::SOURCE_TRANSIENT_ERROR_PREFIX),
        ] { assert_eq!(metadata_error_prefix(reddit, message), expected, "{message}"); }
        assert!(
            metadata_retry_reason(reddit, "HTTP Error 403: Forbidden; Connection timed out")
                .is_none()
        );
    }

    #[test]
    fn retries_transient_network_errors_across_supported_sources() {
        for url in [
            "https://www.youtube.com/watch?v=123",
            "https://www.instagram.com/reel/123/",
            "https://x.com/user/status/123",
        ] {
            assert_eq!(
                metadata_retry_reason(url, "HTTP Error 429: Too Many Requests"),
                Some(MetadataRetryReason::RateLimited),
                "expected {url} to retry rate limits"
            );
        }
        assert_eq!(
            metadata_retry_reason(
                "https://www.youtube.com/watch?v=123",
                "ERROR: Sign in to confirm you're not a bot"
            ),
            None
        );
        assert_eq!(
            metadata_retry_reason(
                "https://www.instagram.com/reel/123/",
                "HTTP Error 429: Requested content is not available, rate-limit reached or login required"
            ),
            None
        );
        assert_eq!(
            metadata_retry_reason(
                "https://www.youtube.com/watch?v=123",
                "ERROR: HTTP Error 404: Not Found"
            ),
            None
        );
        assert_eq!(
            metadata_error_prefix(
                "https://www.youtube.com/watch?v=123",
                "HTTP Error 429: Too Many Requests"
            ),
            super::SOURCE_RATE_LIMITED_ERROR_PREFIX
        );
        assert_eq!(
            metadata_error_prefix(
                "https://www.instagram.com/reel/123/",
                "ERROR: login required"
            ),
            super::SOURCE_ACCESS_ERROR_PREFIX
        );
        assert_eq!(
            metadata_error_prefix(
                "https://x.com/user/status/123",
                "ERROR: HTTP Error 404: Not Found"
            ),
            super::SOURCE_UNAVAILABLE_ERROR_PREFIX
        );
        assert_eq!(
            metadata_error_prefix(
                "https://www.youtube.com/watch?v=123",
                "This video is available to this channel's members on level: VIP"
            ),
            super::SOURCE_MEMBERSHIP_ERROR_PREFIX
        );
    }
}
