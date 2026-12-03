//! Blocking Bilibili UPOS upload and archive submission client.

pub mod auth;
pub mod categories;
pub(crate) mod chapters;
mod charging;
mod draft;
pub use charging::{BilibiliCharging, BilibiliChargingTier, BilibiliPreview};
pub mod line;
pub mod submit;
pub mod upos;

use std::ffi::OsStr;
use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use chapters::{
    BilibiliChapter, BilibiliChapters, parse_chapter_timeline, validate_chapter_timeline,
};

pub use auth::{BiliCookie, BilibiliCredentials, QrCodeSession};
pub use line::{Line, UploadLine};
pub use submit::{BiliVideo, BilibiliSubmit, Copyright, SubmitApi, Visibility};

pub const DEFAULT_MEMBER_BASE_URL: &str = "https://member.bilibili.com";
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

pub type Result<T> = std::result::Result<T, BilibiliError>;

/// Errors returned by the Bilibili upload library.
#[derive(Debug, Error)]
pub enum BilibiliError {
    #[error("invalid Bilibili upload parameters: {0}")]
    Validation(String),

    #[error("Bilibili authentication error: {0}")]
    Auth(String),

    #[error("Bilibili rate limited (code {code}): {message}")]
    RateLimited { code: i64, message: String },

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Bilibili API error (code {code}): {message}")]
    Api { code: i64, message: String },

    #[error("Bilibili submission outcome unconfirmed: {0}")]
    Unconfirmed(String),

    #[error("upload cancelled")]
    Cancelled,

    #[error("{0}")]
    Custom(String),
}

/// Durable checkpoint for a Bilibili upload job.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum BilibiliCheckpoint {
    #[default]
    NoUpload,
    VideoUploaded {
        filename: String,
        cid: u64,
        cover_url: Option<String>,
    },
    Unconfirmed {
        filename: String,
        cid: u64,
        cover_url: Option<String>,
    },
}

/// Result of running a Bilibili upload workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BilibiliOutcome {
    Complete {
        bvid: String,
        aid: u64,
        studio_url: String,
    },
    Failed {
        checkpoint: BilibiliCheckpoint,
        error: String,
    },
    DraftSaved {
        draft_id: String,
        draft_url: String,
        submission_error: Option<String>,
    },
    Cancelled {
        checkpoint: BilibiliCheckpoint,
    },
}

/// Callbacks for progress reporting, checkpointing, and cooperative cancellation.
pub trait BilibiliHooks {
    fn progress(&mut self, _acknowledged: u64, _total: u64) {}

    fn checkpoint(&mut self, _checkpoint: &BilibiliCheckpoint) -> std::result::Result<(), String> {
        Ok(())
    }

    fn is_cancelled(&self) -> bool {
        false
    }

    /// Called when `preupload` encounters Bilibili `code: 601` before sleeping/retrying.
    /// Returning `Err` aborts retries immediately.
    fn on_rate_limit(&mut self) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Blocking Bilibili upload client.
#[derive(Debug, Clone)]
pub struct BilibiliClient {
    http: Client,
    member_base_url: String,
    passport_base_url: String,
    api_base_url: String,
    upos_url_override: Option<String>,
    retry_base_delay: Duration,
}

impl Default for BilibiliClient {
    fn default() -> Self {
        Self::new(None).expect("default reqwest client builds")
    }
}

impl BilibiliClient {
    /// Creates a new blocking Bilibili client with an optional proxy URL.
    pub fn new(proxy: Option<&str>) -> Result<Self> {
        Self::with_base_urls(
            proxy,
            DEFAULT_MEMBER_BASE_URL,
            auth::DEFAULT_PASSPORT_BASE_URL,
            auth::DEFAULT_API_BASE_URL,
        )
    }

    /// Creates a client targeting custom base URLs (for testing or mirrors).
    pub fn with_base_urls(
        proxy: Option<&str>,
        member_base_url: impl Into<String>,
        passport_base_url: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Result<Self> {
        let mut builder = Client::builder().connect_timeout(HTTP_CONNECT_TIMEOUT);
        if let Some(proxy_url) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
            builder = builder.proxy(reqwest::Proxy::all(proxy_url)?);
        } else {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;
        Ok(Self {
            http,
            member_base_url: member_base_url.into(),
            passport_base_url: passport_base_url.into(),
            api_base_url: api_base_url.into(),
            upos_url_override: None,
            retry_base_delay: Duration::from_secs(1),
        })
    }

    /// Overrides the UPOS upload endpoint URL (used by tests).
    pub fn with_upos_url_override(mut self, url: impl Into<String>) -> Self {
        self.upos_url_override = Some(url.into());
        self
    }

    /// Overrides the base delay for exponential backoff retries (used by tests).
    pub fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub fn member_base_url(&self) -> &str {
        &self.member_base_url
    }

    pub fn passport_base_url(&self) -> &str {
        &self.passport_base_url
    }

    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    pub fn request_tv_qrcode(&self) -> Result<QrCodeSession> {
        auth::request_tv_qrcode(&self.http, &self.passport_base_url)
    }

    pub fn poll_tv_qrcode(
        &self,
        auth_code: &str,
        timeout: Duration,
    ) -> Result<BilibiliCredentials> {
        let mut creds =
            auth::poll_tv_qrcode(&self.http, &self.passport_base_url, auth_code, timeout)?;
        if let Ok((mid, uname)) = auth::fetch_my_info(&self.http, &self.api_base_url, &creds) {
            creds.mid = mid;
            creds.uname = uname;
        }
        Ok(creds)
    }

    pub fn fetch_my_info(&self, creds: &BilibiliCredentials) -> Result<(String, String)> {
        auth::fetch_my_info(&self.http, &self.api_base_url, creds)
    }

    pub fn validate_tokens(&self, creds: &BilibiliCredentials) -> Result<bool> {
        auth::validate_tokens(&self.http, &self.passport_base_url, creds)
    }

    pub fn renew_tokens(&self, creds: &BilibiliCredentials) -> Result<BilibiliCredentials> {
        auth::renew_tokens(&self.http, &self.passport_base_url, creds)
    }

    /// Lists the monthly charging tiers available to the authorized account.
    pub fn charging_tiers(&self, creds: &BilibiliCredentials) -> Result<Vec<BilibiliChargingTier>> {
        Ok(
            charging::fetch_policy(&self.http, &self.member_base_url, creds)?
                .tiers()
                .cloned()
                .collect(),
        )
    }

    /// Executes the full Bilibili upload & submission state machine starting from `initial`.
    pub fn upload(
        &self,
        creds: &BilibiliCredentials,
        submit_req: &BilibiliSubmit,
        initial: BilibiliCheckpoint,
        hooks: &mut dyn BilibiliHooks,
    ) -> BilibiliOutcome {
        if let Err(err) = submit::validate_submit(submit_req, creds, auth::now_unix()) {
            return BilibiliOutcome::Failed {
                checkpoint: initial,
                error: err.to_string(),
            };
        }

        if let Some(charging) = &submit_req.charging
            && !matches!(initial, BilibiliCheckpoint::Unconfirmed { .. })
            && let Err(err) = charging::fetch_policy(&self.http, &self.member_base_url, creds)
                .and_then(|policy| policy.validate(charging))
        {
            return BilibiliOutcome::Failed {
                checkpoint: initial,
                error: err.to_string(),
            };
        }

        let (filename, cid, mut cover_url) = match initial {
            BilibiliCheckpoint::Unconfirmed { .. } => {
                return BilibiliOutcome::Failed {
                    checkpoint: initial,
                    error: "previous submission outcome is unconfirmed; check Bilibili creator studio before retrying".to_string(),
                };
            }
            BilibiliCheckpoint::VideoUploaded {
                filename,
                cid,
                cover_url,
            } => (filename, cid, cover_url),
            BilibiliCheckpoint::NoUpload => {
                if hooks.is_cancelled() {
                    return BilibiliOutcome::Cancelled {
                        checkpoint: BilibiliCheckpoint::NoUpload,
                    };
                }

                let file_meta = match fs::metadata(&submit_req.video_path) {
                    Ok(m) => m,
                    Err(e) => {
                        return BilibiliOutcome::Failed {
                            checkpoint: BilibiliCheckpoint::NoUpload,
                            error: format!(
                                "failed to read video file {}: {e}",
                                submit_req.video_path.display()
                            ),
                        };
                    }
                };
                let total_size = file_meta.len();
                let file_name = submit_req
                    .video_path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .unwrap_or("video.mp4");

                let line = line::resolve_line(&self.http, &self.member_base_url, submit_req.line);
                let bucket = match line::preupload(
                    &self.http,
                    &self.member_base_url,
                    creds,
                    &line,
                    file_name,
                    total_size,
                    submit_req.chunk_size,
                    self.retry_base_delay,
                    Some(hooks),
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        return BilibiliOutcome::Failed {
                            checkpoint: BilibiliCheckpoint::NoUpload,
                            error: e.to_string(),
                        };
                    }
                };

                let uploaded_filename = match upos::upload_file_upos(
                    &self.http,
                    &bucket,
                    &submit_req.video_path,
                    submit_req.limit,
                    self.upos_url_override.as_deref(),
                    self.retry_base_delay,
                    hooks,
                ) {
                    Ok(name) => name,
                    Err(BilibiliError::Cancelled) => {
                        return BilibiliOutcome::Cancelled {
                            checkpoint: BilibiliCheckpoint::NoUpload,
                        };
                    }
                    Err(e) => {
                        return BilibiliOutcome::Failed {
                            checkpoint: BilibiliCheckpoint::NoUpload,
                            error: e.to_string(),
                        };
                    }
                };

                let cp = BilibiliCheckpoint::VideoUploaded {
                    filename: uploaded_filename.clone(),
                    cid: bucket.biz_id,
                    cover_url: None,
                };
                if let Err(err) = hooks.checkpoint(&cp) {
                    return BilibiliOutcome::Failed {
                        checkpoint: cp,
                        error: format!("failed to persist checkpoint: {err}"),
                    };
                }
                (uploaded_filename, bucket.biz_id, None)
            }
        };

        if hooks.is_cancelled() {
            return BilibiliOutcome::Cancelled {
                checkpoint: BilibiliCheckpoint::VideoUploaded {
                    filename,
                    cid,
                    cover_url,
                },
            };
        }

        // Upload cover if requested and not yet uploaded in checkpoint; never silently drop cover on failure.
        if let Some(thumb_path) = submit_req.thumbnail_path.as_ref()
            && cover_url.is_none()
        {
            let bytes = match fs::read(thumb_path) {
                Ok(b) => b,
                Err(e) => {
                    return BilibiliOutcome::Failed {
                        checkpoint: BilibiliCheckpoint::VideoUploaded {
                            filename,
                            cid,
                            cover_url: None,
                        },
                        error: format!("failed to read cover image {}: {e}", thumb_path.display()),
                    };
                }
            };
            match submit::cover_up(&self.http, &self.member_base_url, creds, &bytes) {
                Ok(url) => {
                    cover_url = Some(url.clone());
                    let cp = BilibiliCheckpoint::VideoUploaded {
                        filename: filename.clone(),
                        cid,
                        cover_url: Some(url),
                    };
                    if let Err(err) = hooks.checkpoint(&cp) {
                        return BilibiliOutcome::Failed {
                            checkpoint: cp,
                            error: format!("failed to persist cover checkpoint: {err}"),
                        };
                    }
                }
                Err(e) => {
                    return BilibiliOutcome::Failed {
                        checkpoint: BilibiliCheckpoint::VideoUploaded {
                            filename,
                            cid,
                            cover_url: None,
                        },
                        error: e.to_string(),
                    };
                }
            }
        }

        if hooks.is_cancelled() {
            return BilibiliOutcome::Cancelled {
                checkpoint: BilibiliCheckpoint::VideoUploaded {
                    filename,
                    cid,
                    cover_url,
                },
            };
        }

        if let Some(chapters) = &submit_req.chapters {
            let result = chapters::save_chapters(
                &self.http,
                &self.member_base_url,
                creds,
                cid,
                chapters.chapters(),
            );
            if let Err(err) = result {
                return BilibiliOutcome::Failed {
                    checkpoint: BilibiliCheckpoint::VideoUploaded {
                        filename,
                        cid,
                        cover_url,
                    },
                    error: format!("failed to save Bilibili chapters: {err}"),
                };
            }
            if hooks.is_cancelled() {
                return BilibiliOutcome::Cancelled {
                    checkpoint: BilibiliCheckpoint::VideoUploaded {
                        filename,
                        cid,
                        cover_url,
                    },
                };
            }
        }

        // Record Unconfirmed right before dispatching archive submission so a crash mid-flight
        // cannot trigger a blind duplicate submission on retry.
        let unconfirmed_cp = BilibiliCheckpoint::Unconfirmed {
            filename: filename.clone(),
            cid,
            cover_url: cover_url.clone(),
        };
        if let Err(err) = hooks.checkpoint(&unconfirmed_cp) {
            return BilibiliOutcome::Failed {
                checkpoint: BilibiliCheckpoint::VideoUploaded {
                    filename,
                    cid,
                    cover_url,
                },
                error: format!("failed to persist pre-submit checkpoint: {err}"),
            };
        }

        let submission_error = if submit_req.save_as_draft {
            None
        } else {
            match submit::submit_archive(
                &self.http,
                &self.member_base_url,
                creds,
                submit_req,
                &filename,
                cid,
                cover_url.as_deref(),
            ) {
                submit::SubmitResponse::Accepted { bvid, aid } => {
                    return BilibiliOutcome::Complete {
                        studio_url: "https://member.bilibili.com/platform/upload-manager/article"
                            .into(),
                        bvid,
                        aid,
                    };
                }
                submit::SubmitResponse::Rejected { code, message } => Some(format!(
                    "Bilibili rejected submission (code {code}): {message}"
                )),
                submit::SubmitResponse::Unconfirmed { error } => {
                    return BilibiliOutcome::Failed {
                        checkpoint: unconfirmed_cp,
                        error: format!("Bilibili submission outcome unconfirmed: {error}"),
                    };
                }
            }
        };

        if hooks.is_cancelled() {
            let checkpoint = BilibiliCheckpoint::VideoUploaded {
                filename,
                cid,
                cover_url,
            };
            let _ = hooks.checkpoint(&checkpoint);
            return BilibiliOutcome::Cancelled { checkpoint };
        }

        let draft_error = |error: String| match &submission_error {
            Some(submission) => format!("{submission}. Draft save failed: {error}"),
            None => format!("Bilibili draft save failed: {error}"),
        };
        match draft::save(
            &self.http,
            &self.member_base_url,
            creds,
            submit_req,
            &filename,
            cid,
            cover_url.as_deref(),
        ) {
            draft::DraftResponse::Saved { id } => BilibiliOutcome::DraftSaved {
                draft_url: format!(
                    "https://member.bilibili.com/platform/upload/video/frame?type=draft&draftId={id}"
                ),
                draft_id: id,
                submission_error,
            },
            draft::DraftResponse::Rejected { error } => {
                let checkpoint = BilibiliCheckpoint::VideoUploaded {
                    filename,
                    cid,
                    cover_url,
                };
                let _ = hooks.checkpoint(&checkpoint);
                BilibiliOutcome::Failed {
                    checkpoint,
                    error: draft_error(error),
                }
            }
            draft::DraftResponse::Unconfirmed { error } => BilibiliOutcome::Failed {
                checkpoint: unconfirmed_cp,
                error: draft_error(format!("draft outcome unconfirmed: {error}")),
            },
        }
    }
}

pub(crate) fn jittered_backoff_sleep(base_delay: Duration, attempt: usize) {
    if base_delay.is_zero() {
        return;
    }
    let exp_mult = 1u32.checked_shl(attempt.min(6) as u32).unwrap_or(64);
    let wait_secs = base_delay
        .as_secs_f64()
        .mul_add(f64::from(exp_mult), jitter_unit())
        .min(64.0);
    std::thread::sleep(Duration::from_secs_f64(wait_secs));
}

fn jitter_unit() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    f64::from(nanos % 1000) / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    struct TestHooks {
        checkpoints: Vec<BilibiliCheckpoint>,
    }

    impl BilibiliHooks for TestHooks {
        fn checkpoint(&mut self, cp: &BilibiliCheckpoint) -> std::result::Result<(), String> {
            self.checkpoints.push(cp.clone());
            Ok(())
        }
    }

    fn test_creds() -> BilibiliCredentials {
        BilibiliCredentials {
            mid: "42".into(),
            uname: "tester".into(),
            cookies: vec![
                BiliCookie {
                    name: "SESSDATA".into(),
                    value: "sess".into(),
                    domain: None,
                    expires: None,
                },
                BiliCookie {
                    name: "bili_jct".into(),
                    value: "csrf".into(),
                    domain: None,
                    expires: None,
                },
            ],
            access_token: None,
            refresh_token: None,
            platform: None,
            expires_at: None,
        }
    }

    fn test_submit(video_path: PathBuf, thumb: Option<PathBuf>) -> BilibiliSubmit {
        BilibiliSubmit {
            video_path,
            thumbnail_path: thumb,
            title: "Test Video".into(),
            description: "Desc".into(),
            visibility: Visibility::Public,
            publish_at: None,
            tid: 17,
            tid_v2: None,
            tags: vec!["rust".into()],
            copyright: Copyright::Original,
            dynamic: String::new(),
            no_reprint: false,
            dolby: false,
            hires: false,
            charging: None,
            save_as_draft: false,
            up_selection_reply: false,
            up_close_reply: false,
            up_close_danmu: false,
            extra_fields: None,
            chapters: None,
            line: UploadLine::Bldsa,
            limit: 2,
            chunk_size: None,
            submit_api: SubmitApi::Web,
        }
    }

    fn read_req(stream: &mut std::net::TcpStream) -> (String, String, String) {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut header_end = 0;
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let header_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let first_line = header_str.lines().next().unwrap_or("").to_string();
        let content_len = header_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while raw.len().saturating_sub(header_end) < content_len {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let mut parts = first_line.split_whitespace();
        (
            parts.next().unwrap_or("").to_string(),
            parts.next().unwrap_or("").to_string(),
            String::from_utf8_lossy(&raw[header_end..]).into_owned(),
        )
    }

    #[test]
    fn cover_and_chapter_failures_preserve_uploaded_video_for_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let preupload_hits = Arc::new(AtomicUsize::new(0));
        let cover_hits = Arc::new(AtomicUsize::new(0));
        let pre_h = Arc::clone(&preupload_hits);
        let cov_h = Arc::clone(&cover_hits);

        let srv = thread::spawn(move || {
            let mut chapter_hits = 0;
            // First attempt stops at cover, second at chapters, third submits.
            for _ in 0..9 {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, target, request_body) = read_req(&mut stream);
                let (status, body) = if target.starts_with("/preupload") {
                    pre_h.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        format!(
                            r#"{{"chunk_size":1024,"auth":"a","endpoint":"http://{addr}/upos","biz_id":7,"upos_uri":"upos://b/vid_key.mp4"}}"#
                        ),
                    )
                } else if method == "POST" && target.contains("?uploads") {
                    ("200 OK", r#"{"upload_id":"u1"}"#.to_string())
                } else if method == "PUT" {
                    ("200 OK", String::new())
                } else if target.contains("uploadId=u1") {
                    ("200 OK", r#"{"OK":1}"#.to_string())
                } else if target.starts_with("/x/vu/web/cover/up") {
                    let hit = cov_h.fetch_add(1, Ordering::SeqCst);
                    if hit == 0 {
                        ("500 Internal Server Error", "cover error".to_string())
                    } else {
                        (
                            "200 OK",
                            r#"{"code":0,"data":{"url":"https://i0.hdslb.com/cover.jpg"}}"#
                                .to_string(),
                        )
                    }
                } else if target == "/x/web/card/pre/chapter/submit" {
                    assert_eq!(method, "POST");
                    let fields: std::collections::HashMap<_, _> =
                        reqwest::Url::parse(&format!("http://localhost/?{request_body}"))
                            .unwrap()
                            .query_pairs()
                            .into_owned()
                            .collect();
                    assert_eq!(fields["cid"], "7");
                    assert_eq!(fields["permanent"], "true");
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(&fields["chapters"]).unwrap(),
                        serde_json::json!([
                            {"from": 0, "to": 150, "content": "开场"},
                            {"from": 150, "to": 360, "content": "正文"}
                        ])
                    );
                    chapter_hits += 1;
                    if chapter_hits == 1 {
                        (
                            "200 OK",
                            r#"{"code":-400,"message":"test rejection"}"#.into(),
                        )
                    } else {
                        ("200 OK", r#"{"code":0}"#.into())
                    }
                } else if target.starts_with("/x/vu/web/add/v3") {
                    assert_eq!(chapter_hits, 2);
                    let payload: serde_json::Value = serde_json::from_str(&request_body).unwrap();
                    assert_eq!(payload["videos"][0]["filename"], "vid_key");
                    assert_eq!(payload["videos"][0]["cid"], 7);
                    assert_eq!(payload["has_chapter"], true);
                    assert!(payload["videos"][0].get("pre_command").is_none());
                    (
                        "200 OK",
                        r#"{"code":0,"data":{"bvid":"BV1xx411c7mD","aid":999}}"#.to_string(),
                    )
                } else {
                    ("404 Not Found", String::new())
                };
                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(http.as_bytes()).unwrap();
            }
        });

        let video = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(video.path(), b"video-bytes").unwrap();
        let thumb = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(thumb.path(), b"jpg-bytes").unwrap();

        let client = BilibiliClient::with_base_urls(
            None,
            format!("http://{addr}"),
            format!("http://{addr}"),
            format!("http://{addr}"),
        )
        .unwrap()
        .with_upos_url_override(format!("http://{addr}/upos"))
        .with_retry_base_delay(Duration::from_millis(1));

        let mut submit_req =
            test_submit(video.path().to_path_buf(), Some(thumb.path().to_path_buf()));
        submit_req.chapters = Some(parse_chapter_timeline("00:00 开场\n02:30 正文", 360).unwrap());
        let creds = test_creds();
        let mut hooks1 = TestHooks {
            checkpoints: Vec::new(),
        };

        let out1 = client.upload(
            &creds,
            &submit_req,
            BilibiliCheckpoint::NoUpload,
            &mut hooks1,
        );
        let cp_after_fail = match out1 {
            BilibiliOutcome::Failed { checkpoint, .. } => checkpoint,
            other => panic!("expected Failed on cover failure, got {other:?}"),
        };
        assert_eq!(
            cp_after_fail,
            BilibiliCheckpoint::VideoUploaded {
                filename: "vid_key".into(),
                cid: 7,
                cover_url: None
            }
        );

        let mut hooks2 = TestHooks {
            checkpoints: Vec::new(),
        };
        let out2 = client.upload(&creds, &submit_req, cp_after_fail, &mut hooks2);
        let BilibiliOutcome::Failed { checkpoint, error } = out2 else {
            panic!("expected chapter failure, got {out2:?}");
        };
        assert!(error.contains("test rejection"));
        assert_eq!(
            checkpoint,
            BilibiliCheckpoint::VideoUploaded {
                filename: "vid_key".into(),
                cid: 7,
                cover_url: Some("https://i0.hdslb.com/cover.jpg".into()),
            }
        );
        let out3 = client.upload(&creds, &submit_req, checkpoint, &mut hooks2);
        srv.join().unwrap();

        assert_eq!(preupload_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            out3,
            BilibiliOutcome::Complete {
                bvid: "BV1xx411c7mD".into(),
                aid: 999,
                studio_url: "https://member.bilibili.com/platform/upload-manager/article".into(),
            }
        );
    }

    #[test]
    fn cancellation_during_rejected_submission_skips_draft() {
        use std::sync::atomic::AtomicBool;

        struct CancellationHook(Arc<AtomicBool>);

        impl BilibiliHooks for CancellationHook {
            fn is_cancelled(&self) -> bool {
                self.0.load(Ordering::SeqCst)
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let cancelled = Arc::new(AtomicBool::new(false));
        let server_cancelled = Arc::clone(&cancelled);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (_, target, _) = read_req(&mut stream);
            assert!(target.starts_with("/x/vu/web/add/v3"));
            server_cancelled.store(true, Ordering::SeqCst);
            let body = r#"{"code":21583,"message":"test rejection"}"#;
            write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            )
            .unwrap();
        });

        let client = BilibiliClient::with_base_urls(None, &base_url, &base_url, &base_url).unwrap();
        let submit = test_submit(PathBuf::from("test.mp4"), None);
        let checkpoint = BilibiliCheckpoint::VideoUploaded {
            filename: "vid_key".into(),
            cid: 7,
            cover_url: None,
        };
        let result = client.upload(
            &test_creds(),
            &submit,
            checkpoint.clone(),
            &mut CancellationHook(cancelled),
        );
        server.join().unwrap();
        assert_eq!(result, BilibiliOutcome::Cancelled { checkpoint });
    }

    #[test]
    fn lost_submit_response_marks_unconfirmed_and_blocks_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_req(&mut stream);
            // Drop socket immediately without HTTP response to simulate lost receipt
            drop(stream);
        });

        let video = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(video.path(), b"video-bytes").unwrap();
        let client = BilibiliClient::with_base_urls(
            None,
            format!("http://{addr}"),
            format!("http://{addr}"),
            format!("http://{addr}"),
        )
        .unwrap()
        .with_retry_base_delay(Duration::from_millis(1));
        let submit_req = test_submit(video.path().to_path_buf(), None);
        let creds = test_creds();
        let mut hooks = TestHooks {
            checkpoints: Vec::new(),
        };

        let out = client.upload(
            &creds,
            &submit_req,
            BilibiliCheckpoint::VideoUploaded {
                filename: "vid_key".into(),
                cid: 7,
                cover_url: None,
            },
            &mut hooks,
        );
        srv.join().unwrap();

        let cp = match out {
            BilibiliOutcome::Failed { checkpoint, .. } => checkpoint,
            other => panic!("expected Failed with Unconfirmed checkpoint, got {other:?}"),
        };
        assert_eq!(
            cp,
            BilibiliCheckpoint::Unconfirmed {
                filename: "vid_key".into(),
                cid: 7,
                cover_url: None
            }
        );

        let retry_out = client.upload(&creds, &submit_req, cp.clone(), &mut hooks);
        assert!(matches!(
            retry_out,
            BilibiliOutcome::Failed {
                checkpoint: BilibiliCheckpoint::Unconfirmed { .. },
                ..
            }
        ));
    }
}
