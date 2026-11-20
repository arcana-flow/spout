use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, LOCATION, RANGE,
};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const DEFAULT_UPLOAD_BASE_URL: &str = "https://www.googleapis.com/upload/youtube/v3";
const DEFAULT_API_BASE_URL: &str = "https://www.googleapis.com/youtube/v3";
const DEFAULT_PARTNER_BASE_URL: &str = "https://www.googleapis.com/youtube/partner/v1";
const CHUNK_GRANULARITY: usize = 256 * 1024;
const DEFAULT_CHUNK_SIZE: usize = 4 * 1024 * 1024;
const MAX_STALLED_RETRIES: usize = 3;

/// Target audience visibility for an uploaded video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Private,
    Unlisted,
    Public,
}

impl Visibility {
    /// Returns the YouTube Data API `privacyStatus` string.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Unlisted => "unlisted",
            Self::Public => "public",
        }
    }
}

/// Video upload submission parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submit {
    pub video_path: PathBuf,
    pub thumbnail_path: Option<PathBuf>,
    pub title: String,
    pub description: String,
    pub channel_id: String,
    pub visibility: Visibility,
    pub ad_timestamps: Vec<u64>,
    pub content_owner: Option<String>,
}

/// Post-upload configuration stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Thumbnail,
    Ads,
    Visibility,
}

/// Durable progress checkpoint for an upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Checkpoint {
    NoVideo,
    Unconfirmed,
    Video {
        video_id: String,
        next_stage: Stage,
        ads_skipped: bool,
    },
}

/// Result of running a YouTube upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Complete {
        video_id: String,
        studio_url: String,
        ads_skipped: bool,
    },
    Partial {
        video_id: String,
        studio_url: String,
        checkpoint: Checkpoint,
        error: String,
    },
    Failed {
        checkpoint: Checkpoint,
        error: String,
    },
    Cancelled {
        checkpoint: Checkpoint,
        video_id: Option<String>,
        studio_url: Option<String>,
    },
}

/// Callbacks for progress reporting, durable checkpointing, and cancellation.
pub trait Hooks {
    fn progress(&mut self, _acknowledged: u64, _total: u64) {}

    fn checkpoint(&mut self, _checkpoint: &Checkpoint) -> Result<(), String> {
        Ok(())
    }

    fn is_cancelled(&mut self) -> bool {
        false
    }
}

/// YouTube upload client implementing the Data API v3 resumable upload protocol
/// and Content ID API advertising configuration.
pub struct YouTube {
    client: Client,
    token: String,
    upload_base_url: String,
    api_base_url: String,
    partner_base_url: String,
    chunk_size: usize,
}

impl YouTube {
    /// Creates a new YouTube uploader using the given OAuth bearer token.
    pub fn new(token: impl Into<String>) -> Self {
        Self::with_base_urls(
            token,
            DEFAULT_UPLOAD_BASE_URL,
            DEFAULT_API_BASE_URL,
            DEFAULT_PARTNER_BASE_URL,
        )
    }

    /// Creates a YouTube uploader with custom API base URLs (e.g. for mock tests).
    pub fn with_base_urls(
        token: impl Into<String>,
        upload_base_url: impl Into<String>,
        api_base_url: impl Into<String>,
        partner_base_url: impl Into<String>,
    ) -> Self {
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .expect("failed to build reqwest blocking client");

        Self {
            client,
            token: token.into(),
            upload_base_url: upload_base_url.into().trim_end_matches('/').to_string(),
            api_base_url: api_base_url.into().trim_end_matches('/').to_string(),
            partner_base_url: partner_base_url.into().trim_end_matches('/').to_string(),
            chunk_size: DEFAULT_CHUNK_SIZE,
        }
    }

    /// Overrides the upload chunk size, rounding up to a 256 KiB multiple.
    pub fn with_chunk_size(mut self, chunk_size: usize) -> Self {
        let units = chunk_size
            .max(CHUNK_GRANULARITY)
            .div_ceil(CHUNK_GRANULARITY);
        self.chunk_size = units * CHUNK_GRANULARITY;
        self
    }

    /// Executes or resumes an upload from the supplied checkpoint.
    pub fn run(&self, submit: &Submit, checkpoint: Checkpoint, hooks: &mut impl Hooks) -> Outcome {
        match checkpoint {
            Checkpoint::Unconfirmed => Outcome::Failed {
                checkpoint: Checkpoint::Unconfirmed,
                error: "upload outcome is unconfirmed; check platform before retrying".to_string(),
            },
            Checkpoint::NoVideo => {
                if hooks.is_cancelled() {
                    return Outcome::Cancelled {
                        checkpoint: Checkpoint::NoVideo,
                        video_id: None,
                        studio_url: None,
                    };
                }

                let video_id = match self.upload_video_private(submit, hooks) {
                    Ok(id) => id,
                    Err(UploadAbort::Cancelled(cp)) => {
                        return Outcome::Cancelled {
                            checkpoint: cp,
                            video_id: None,
                            studio_url: None,
                        };
                    }
                    Err(UploadAbort::Failed(cp, error)) => {
                        return Outcome::Failed {
                            checkpoint: cp,
                            error,
                        };
                    }
                };

                let next_stage = if submit.thumbnail_path.is_some() {
                    Stage::Thumbnail
                } else {
                    Stage::Ads
                };
                let initial_cp = Checkpoint::Video {
                    video_id: video_id.clone(),
                    next_stage,
                    ads_skipped: false,
                };
                if let Err(err) = hooks.checkpoint(&initial_cp) {
                    return Outcome::Partial {
                        studio_url: studio_edit_url(&video_id),
                        video_id,
                        checkpoint: initial_cp,
                        error: format!("failed to persist checkpoint: {err}"),
                    };
                }

                self.run_post_upload(submit, video_id, next_stage, false, hooks)
            }
            Checkpoint::Video {
                video_id,
                next_stage,
                ads_skipped,
            } => self.run_post_upload(submit, video_id, next_stage, ads_skipped, hooks),
        }
    }

    fn run_post_upload(
        &self,
        submit: &Submit,
        video_id: String,
        mut stage: Stage,
        mut ads_skipped: bool,
        hooks: &mut impl Hooks,
    ) -> Outcome {
        let studio_url = studio_edit_url(&video_id);

        loop {
            let current_cp = Checkpoint::Video {
                video_id: video_id.clone(),
                next_stage: stage,
                ads_skipped,
            };
            if hooks.is_cancelled() {
                return Outcome::Cancelled {
                    checkpoint: current_cp,
                    video_id: Some(video_id),
                    studio_url: Some(studio_url),
                };
            }

            match stage {
                Stage::Thumbnail => {
                    if let Some(thumb_path) = &submit.thumbnail_path
                        && let Err(error) = self.set_thumbnail(&video_id, thumb_path)
                    {
                        return Outcome::Partial {
                            video_id,
                            studio_url,
                            checkpoint: current_cp,
                            error,
                        };
                    }
                    stage = Stage::Ads;
                    let next_cp = Checkpoint::Video {
                        video_id: video_id.clone(),
                        next_stage: stage,
                        ads_skipped,
                    };
                    if let Err(err) = hooks.checkpoint(&next_cp) {
                        return Outcome::Partial {
                            video_id,
                            studio_url,
                            checkpoint: next_cp,
                            error: format!("failed to persist checkpoint: {err}"),
                        };
                    }
                }
                Stage::Ads => {
                    match self.configure_ads(&video_id, submit) {
                        Ok(skipped) => ads_skipped = skipped,
                        Err(error) => {
                            return Outcome::Partial {
                                video_id,
                                studio_url,
                                checkpoint: current_cp,
                                error,
                            };
                        }
                    }
                    stage = Stage::Visibility;
                    let next_cp = Checkpoint::Video {
                        video_id: video_id.clone(),
                        next_stage: stage,
                        ads_skipped,
                    };
                    if let Err(err) = hooks.checkpoint(&next_cp) {
                        return Outcome::Partial {
                            video_id,
                            studio_url,
                            checkpoint: next_cp,
                            error: format!("failed to persist checkpoint: {err}"),
                        };
                    }
                }
                Stage::Visibility => {
                    if submit.visibility != Visibility::Private
                        && let Err(error) = self.set_visibility(&video_id, submit.visibility)
                    {
                        return Outcome::Partial {
                            video_id,
                            studio_url,
                            checkpoint: current_cp,
                            error,
                        };
                    }
                    return Outcome::Complete {
                        video_id,
                        studio_url,
                        ads_skipped,
                    };
                }
            }
        }
    }

    fn upload_video_private(
        &self,
        submit: &Submit,
        hooks: &mut impl Hooks,
    ) -> Result<String, UploadAbort> {
        let mut file = File::open(&submit.video_path).map_err(|e| {
            UploadAbort::Failed(
                Checkpoint::NoVideo,
                format!("failed to open video file: {e}"),
            )
        })?;
        let total_bytes = file
            .metadata()
            .map_err(|e| {
                UploadAbort::Failed(
                    Checkpoint::NoVideo,
                    format!("failed to read video metadata: {e}"),
                )
            })?
            .len();

        if total_bytes == 0 {
            return Err(UploadAbort::Failed(
                Checkpoint::NoVideo,
                "video file is empty".to_string(),
            ));
        }

        let mime_type = video_mime_type(&submit.video_path);
        let session_uri = self.initiate_resumable_session(submit, total_bytes, mime_type)?;
        hooks.progress(0, total_bytes);

        let mut offset: u64 = 0;
        let mut stalled_retries: usize = 0;
        let mut buf = vec![0u8; self.chunk_size];

        while offset < total_bytes {
            if hooks.is_cancelled() {
                return Err(UploadAbort::Cancelled(Checkpoint::NoVideo));
            }

            let remaining = (total_bytes - offset) as usize;
            let to_read = remaining.min(self.chunk_size);
            file.seek(SeekFrom::Start(offset)).map_err(|e| {
                UploadAbort::Failed(Checkpoint::NoVideo, format!("failed to seek video: {e}"))
            })?;
            file.read_exact(&mut buf[..to_read]).map_err(|e| {
                UploadAbort::Failed(Checkpoint::NoVideo, format!("failed to read video: {e}"))
            })?;

            let end_inclusive = offset + to_read as u64 - 1;
            let is_final_chunk = end_inclusive + 1 == total_bytes;
            let content_range = format!("bytes {offset}-{end_inclusive}/{total_bytes}");

            let response = self
                .client
                .put(&session_uri)
                .header(AUTHORIZATION, format!("Bearer {}", self.token))
                .header(CONTENT_LENGTH, to_read.to_string())
                .header(CONTENT_RANGE, content_range)
                .header(CONTENT_TYPE, mime_type)
                .body(buf[..to_read].to_vec())
                .send();

            match response {
                Ok(resp) => {
                    let status = resp.status();
                    if status == StatusCode::OK || status == StatusCode::CREATED {
                        let video_id = parse_video_id_from_response(resp)
                            .map_err(|e| UploadAbort::Failed(Checkpoint::Unconfirmed, e))?;
                        hooks.progress(total_bytes, total_bytes);
                        return Ok(video_id);
                    }

                    if status == StatusCode::PERMANENT_REDIRECT {
                        let ack = parse_acknowledged_bytes(resp.headers().get(RANGE), offset);
                        if ack > offset {
                            stalled_retries = 0;
                            offset = ack;
                            hooks.progress(offset, total_bytes);
                            continue;
                        }
                        if is_final_chunk {
                            return Err(UploadAbort::Failed(
                                Checkpoint::Unconfirmed,
                                "server returned 308 without advancing past final chunk"
                                    .to_string(),
                            ));
                        }
                        stalled_retries += 1;
                        if stalled_retries > MAX_STALLED_RETRIES {
                            return Err(UploadAbort::Failed(
                                Checkpoint::NoVideo,
                                "upload stalled after repeated 308 responses without progress"
                                    .to_string(),
                            ));
                        }
                        continue;
                    }

                    if status.is_server_error() {
                        match self.query_and_resume(
                            &session_uri,
                            total_bytes,
                            offset,
                            is_final_chunk,
                            &mut stalled_retries,
                            hooks,
                            format!("server error {status} during chunk upload"),
                        )? {
                            ResumeState::Completed(video_id) => return Ok(video_id),
                            ResumeState::ContinueAt(next_offset) => offset = next_offset,
                        }
                        continue;
                    }

                    let body_text = resp.text().unwrap_or_default();
                    let cp = if is_final_chunk && !status.is_client_error() {
                        Checkpoint::Unconfirmed
                    } else {
                        Checkpoint::NoVideo
                    };
                    return Err(UploadAbort::Failed(
                        cp,
                        format!("chunk upload failed with HTTP {status}: {body_text}"),
                    ));
                }
                Err(err) => {
                    match self.query_and_resume(
                        &session_uri,
                        total_bytes,
                        offset,
                        is_final_chunk,
                        &mut stalled_retries,
                        hooks,
                        format!("network error during chunk upload: {err}"),
                    )? {
                        ResumeState::Completed(video_id) => return Ok(video_id),
                        ResumeState::ContinueAt(next_offset) => offset = next_offset,
                    }
                }
            }
        }

        Err(UploadAbort::Failed(
            Checkpoint::Unconfirmed,
            "upload loop exited without video creation confirmation".to_string(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn query_and_resume(
        &self,
        session_uri: &str,
        total_bytes: u64,
        current_offset: u64,
        is_final_chunk: bool,
        stalled_retries: &mut usize,
        hooks: &mut impl Hooks,
        cause: String,
    ) -> Result<ResumeState, UploadAbort> {
        let query_resp = self
            .client
            .put(session_uri)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(CONTENT_LENGTH, "0")
            .header(CONTENT_RANGE, format!("bytes */{total_bytes}"))
            .send();

        match query_resp {
            Ok(resp) => {
                let status = resp.status();
                if status == StatusCode::OK || status == StatusCode::CREATED {
                    let video_id = parse_video_id_from_response(resp)
                        .map_err(|e| UploadAbort::Failed(Checkpoint::Unconfirmed, e))?;
                    hooks.progress(total_bytes, total_bytes);
                    return Ok(ResumeState::Completed(video_id));
                }

                if status == StatusCode::PERMANENT_REDIRECT {
                    let ack = parse_acknowledged_bytes(resp.headers().get(RANGE), 0);
                    if ack > current_offset {
                        *stalled_retries = 0;
                    } else {
                        *stalled_retries += 1;
                        if *stalled_retries > MAX_STALLED_RETRIES {
                            let cp = if is_final_chunk {
                                Checkpoint::Unconfirmed
                            } else {
                                Checkpoint::NoVideo
                            };
                            return Err(UploadAbort::Failed(
                                cp,
                                format!(
                                    "{cause}; resume made no progress after {MAX_STALLED_RETRIES} attempts"
                                ),
                            ));
                        }
                    }
                    hooks.progress(ack, total_bytes);
                    return Ok(ResumeState::ContinueAt(ack));
                }

                let cp = if is_final_chunk {
                    Checkpoint::Unconfirmed
                } else {
                    Checkpoint::NoVideo
                };
                Err(UploadAbort::Failed(
                    cp,
                    format!("{cause}; session query returned HTTP {status}"),
                ))
            }
            Err(query_err) => {
                let cp = if is_final_chunk {
                    Checkpoint::Unconfirmed
                } else {
                    Checkpoint::NoVideo
                };
                Err(UploadAbort::Failed(
                    cp,
                    format!("{cause}; session query failed: {query_err}"),
                ))
            }
        }
    }

    fn initiate_resumable_session(
        &self,
        submit: &Submit,
        total_bytes: u64,
        mime_type: &str,
    ) -> Result<String, UploadAbort> {
        let url = format!(
            "{}/videos?uploadType=resumable&part=snippet,status",
            self.upload_base_url
        );
        let mut snippet = json!({
            "title": submit.title,
            "description": submit.description,
        });
        if !submit.channel_id.is_empty()
            && let Some(obj) = snippet.as_object_mut()
        {
            obj.insert("channelId".to_string(), json!(submit.channel_id));
        }

        let payload = json!({
            "snippet": snippet,
            "status": {
                "privacyStatus": Visibility::Private.as_str(),
            }
        });

        let resp = self
            .client
            .post(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header("X-Upload-Content-Length", total_bytes.to_string())
            .header("X-Upload-Content-Type", mime_type)
            .json(&payload)
            .send()
            .map_err(|e| {
                UploadAbort::Failed(
                    Checkpoint::NoVideo,
                    format!("failed to initiate resumable upload: {e}"),
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(UploadAbort::Failed(
                Checkpoint::NoVideo,
                format!("upload initiation failed with HTTP {status}: {body}"),
            ));
        }

        resp.headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                UploadAbort::Failed(
                    Checkpoint::NoVideo,
                    "upload initiation response missing Location header".to_string(),
                )
            })
    }

    fn set_thumbnail(&self, video_id: &str, thumb_path: &Path) -> Result<(), String> {
        let bytes =
            std::fs::read(thumb_path).map_err(|e| format!("failed to read thumbnail: {e}"))?;
        let mime = thumbnail_mime_type(thumb_path);
        let url = format!("{}/thumbnails/set", self.upload_base_url);

        let resp = self
            .client
            .post(&url)
            .query(&[("videoId", video_id)])
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(CONTENT_TYPE, mime)
            .body(bytes)
            .send()
            .map_err(|e| format!("thumbnail upload request failed: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(format!(
                "thumbnail upload failed with HTTP {status}: {body}"
            ));
        }
        Ok(())
    }

    /// Configures mid-roll ad slots via the YouTube Content ID API.
    /// Returns `Ok(true)` if ad placement was skipped due to unavailable permission.
    fn configure_ads(&self, video_id: &str, submit: &Submit) -> Result<bool, String> {
        let url = format!(
            "{}/videoAdvertisingOptions/{video_id}",
            self.partner_base_url
        );
        let payload = if submit.ad_timestamps.is_empty() {
            json!({
                "adFormats": ["preroll", "midroll", "postroll"],
                "autoGeneratedBreaks": true
            })
        } else {
            let ad_breaks: Vec<Value> = submit
                .ad_timestamps
                .iter()
                .map(|&secs| {
                    json!({
                        "position": "midroll",
                        "midrollSeconds": secs
                    })
                })
                .collect();
            json!({
                "adFormats": ["preroll", "midroll", "postroll"],
                "adBreaks": ad_breaks,
                "autoGeneratedBreaks": false
            })
        };

        let mut req = self
            .client
            .put(&url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .json(&payload);

        if let Some(owner) = &submit.content_owner {
            req = req.query(&[("onBehalfOfContentOwner", owner.as_str())]);
        }

        let resp = req
            .send()
            .map_err(|e| format!("ad configuration request failed: {e}"))?;

        let status = resp.status();
        if status.is_success() {
            return Ok(false);
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Ok(true);
        }

        let body = resp.text().unwrap_or_default();
        Err(format!(
            "ad configuration failed with HTTP {status}: {body}"
        ))
    }

    fn set_visibility(&self, video_id: &str, visibility: Visibility) -> Result<(), String> {
        let url = format!("{}/videos", self.api_base_url);
        let payload = json!({
            "id": video_id,
            "status": {
                "privacyStatus": visibility.as_str()
            }
        });

        let resp = self
            .client
            .put(&url)
            .query(&[("part", "status")])
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .json(&payload)
            .send()
            .map_err(|e| format!("visibility update request failed: {e}"))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().unwrap_or_default();
            return Err(format!(
                "visibility update failed with HTTP {status}: {body}"
            ));
        }
        Ok(())
    }
}

enum UploadAbort {
    Cancelled(Checkpoint),
    Failed(Checkpoint, String),
}

enum ResumeState {
    Completed(String),
    ContinueAt(u64),
}

/// Returns the YouTube Studio edit URL for a given video ID.
pub fn studio_edit_url(video_id: &str) -> String {
    format!("https://studio.youtube.com/video/{video_id}/edit")
}

fn parse_acknowledged_bytes(
    range_header: Option<&reqwest::header::HeaderValue>,
    fallback: u64,
) -> u64 {
    let Some(val) = range_header.and_then(|v| v.to_str().ok()) else {
        return fallback;
    };
    let trimmed = val.trim();
    let Some(range_part) = trimmed.strip_prefix("bytes=") else {
        return fallback;
    };
    let Some((_start, end_str)) = range_part.split_once('-') else {
        return fallback;
    };
    end_str
        .trim()
        .parse::<u64>()
        .map(|end| end + 1)
        .unwrap_or(fallback)
}

fn parse_video_id_from_response(resp: reqwest::blocking::Response) -> Result<String, String> {
    let body: Value = resp
        .json()
        .map_err(|e| format!("failed to parse upload completion JSON: {e}"))?;
    body.get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| "upload completion response missing video id".to_string())
}

fn video_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("avi") => "video/x-msvideo",
        _ => "application/octet-stream",
    }
}

fn thumbnail_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    #[derive(Clone)]
    enum MockAction {
        Respond {
            status: u16,
            reason: &'static str,
            headers: Vec<(String, String)>,
            body: String,
        },
        DropConnection,
    }

    type HandlerFn = Arc<dyn Fn(&RecordedRequest, usize) -> MockAction + Send + Sync>;

    struct MockServer {
        base_url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        _handle: thread::JoinHandle<()>,
    }

    impl MockServer {
        fn start(handler: HandlerFn) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_clone = Arc::clone(&requests);

            let handle = thread::spawn(move || {
                let mut idx = 0usize;
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    let req = read_http_request(&stream);
                    let action = {
                        let mut guard = requests_clone.lock().unwrap();
                        let current_idx = idx;
                        idx += 1;
                        guard.push(req.clone());
                        handler(&req, current_idx)
                    };
                    write_http_action(stream, action);
                }
            });

            Self {
                base_url,
                requests,
                _handle: handle,
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn read_http_request(stream: &TcpStream) -> RecordedRequest {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_length = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body).unwrap();
        }

        RecordedRequest {
            method,
            target,
            headers,
            body,
        }
    }

    fn write_http_action(mut stream: TcpStream, action: MockAction) {
        match action {
            MockAction::DropConnection => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
            MockAction::Respond {
                status,
                reason,
                headers,
                body,
            } => {
                let mut head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
        }
    }

    struct RecordingHooks {
        progress_events: Vec<(u64, u64)>,
        checkpoints: Vec<Checkpoint>,
        cancel_after_checkpoints: Option<usize>,
        cancel_after_progress: Option<usize>,
    }

    impl RecordingHooks {
        fn new() -> Self {
            Self {
                progress_events: Vec::new(),
                checkpoints: Vec::new(),
                cancel_after_checkpoints: None,
                cancel_after_progress: None,
            }
        }
    }

    impl Hooks for RecordingHooks {
        fn progress(&mut self, acknowledged: u64, total: u64) {
            self.progress_events.push((acknowledged, total));
        }

        fn checkpoint(&mut self, checkpoint: &Checkpoint) -> Result<(), String> {
            self.checkpoints.push(checkpoint.clone());
            Ok(())
        }

        fn is_cancelled(&mut self) -> bool {
            if let Some(limit) = self.cancel_after_checkpoints
                && self.checkpoints.len() >= limit
            {
                return true;
            }
            if let Some(limit) = self.cancel_after_progress
                && self.progress_events.len() >= limit
            {
                return true;
            }
            false
        }
    }

    fn write_temp_file(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spout_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn sample_submit(video_path: PathBuf, thumbnail_path: Option<PathBuf>) -> Submit {
        Submit {
            video_path,
            thumbnail_path,
            title: "Test Video".to_string(),
            description: "Test Description".to_string(),
            channel_id: "UC_TEST_CHANNEL".to_string(),
            visibility: Visibility::Public,
            ad_timestamps: vec![120, 360],
            content_owner: Some("OWNER_123".to_string()),
        }
    }

    #[test]
    fn happy_path_resumable_upload_and_all_stages() {
        let video_bytes = vec![42u8; CHUNK_GRANULARITY + 100];
        let total = video_bytes.len() as u64;
        let video_path = write_temp_file("video.mp4", &video_bytes);
        let thumb_path = write_temp_file("thumb.jpg", b"jpeg-bytes");
        let submit = sample_submit(video_path, Some(thumb_path));

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST"
                && req
                    .target
                    .starts_with("/upload/videos?uploadType=resumable")
            {
                let init_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(init_json["status"]["privacyStatus"], "private");
                assert_eq!(init_json["snippet"]["channelId"], "UC_TEST_CHANNEL");
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![(
                        "Location".to_string(),
                        format!("{base}/upload/session/sess_1"),
                    )],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/session/sess_1" {
                let cr = req.headers.get("content-range").unwrap();
                if cr.starts_with("bytes 0-") {
                    return MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![(
                            "Range".to_string(),
                            format!("bytes=0-{}", CHUNK_GRANULARITY - 1),
                        )],
                        body: String::new(),
                    };
                }
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                    body: r#"{"id":"vid_abc123"}"#.to_string(),
                };
            }
            if req.method == "POST" && req.target == "/upload/thumbnails/set?videoId=vid_abc123" {
                assert_eq!(req.headers.get("content-type").unwrap(), "image/jpeg");
                assert_eq!(req.body, b"jpeg-bytes");
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            if req.method == "PUT"
                && req.target
                    == "/partner/videoAdvertisingOptions/vid_abc123?onBehalfOfContentOwner=OWNER_123"
            {
                let ads_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(ads_json["autoGeneratedBreaks"], false);
                assert_eq!(ads_json["adBreaks"][0]["position"], "midroll");
                assert_eq!(ads_json["adBreaks"][0]["midrollSeconds"], 120);
                assert_eq!(ads_json["adBreaks"][1]["midrollSeconds"], 360);
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            if req.method == "PUT" && req.target == "/api/videos?part=status" {
                let vis_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(vis_json["id"], "vid_abc123");
                assert_eq!(vis_json["status"]["privacyStatus"], "public");
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = YouTube::with_base_urls(
            "test-token",
            format!("{}/upload", server.base_url),
            format!("{}/api", server.base_url),
            format!("{}/partner", server.base_url),
        )
        .with_chunk_size(CHUNK_GRANULARITY);

        let mut hooks = RecordingHooks::new();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);

        assert_eq!(
            outcome,
            Outcome::Complete {
                video_id: "vid_abc123".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_abc123/edit".to_string(),
                ads_skipped: false,
            }
        );
        assert_eq!(
            hooks.progress_events,
            vec![
                (0, total),
                (CHUNK_GRANULARITY as u64, total),
                (total, total),
            ]
        );
        assert_eq!(
            hooks.checkpoints,
            vec![
                Checkpoint::Video {
                    video_id: "vid_abc123".to_string(),
                    next_stage: Stage::Thumbnail,
                    ads_skipped: false,
                },
                Checkpoint::Video {
                    video_id: "vid_abc123".to_string(),
                    next_stage: Stage::Ads,
                    ads_skipped: false,
                },
                Checkpoint::Video {
                    video_id: "vid_abc123".to_string(),
                    next_stage: Stage::Visibility,
                    ads_skipped: false,
                },
            ]
        );
    }

    #[test]
    fn resume_after_disconnect_using_acknowledged_bytes() {
        let video_bytes = vec![7u8; 2 * CHUNK_GRANULARITY + 64];
        let video_path = write_temp_file("resume.mp4", &video_bytes);
        let mut submit = sample_submit(video_path, None);
        submit.visibility = Visibility::Private;
        submit.ad_timestamps.clear();
        submit.content_owner = None;

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);
        let dropped_once = Arc::new(Mutex::new(false));
        let dropped_for_handler = Arc::clone(&dropped_once);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![(
                        "Location".to_string(),
                        format!("{base}/upload/session/sess_drop"),
                    )],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/session/sess_drop" {
                let cr = req.headers.get("content-range").unwrap();
                if cr.starts_with("bytes 0-") {
                    // Simulate disconnect on first chunk attempt, though server persisted half!
                    let mut dropped = dropped_for_handler.lock().unwrap();
                    if !*dropped {
                        *dropped = true;
                        return MockAction::DropConnection;
                    }
                }
                if cr.starts_with("bytes */") {
                    // Server reports 100 bytes acknowledged
                    return MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![("Range".to_string(), "bytes=0-99".to_string())],
                        body: String::new(),
                    };
                }
                if cr.starts_with("bytes 100-") {
                    assert_eq!(req.body.len(), CHUNK_GRANULARITY);
                    return MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![(
                            "Range".to_string(),
                            format!("bytes=0-{}", 100 + CHUNK_GRANULARITY - 1),
                        )],
                        body: String::new(),
                    };
                }
                // Final remaining bytes
                assert_eq!(req.body.len(), CHUNK_GRANULARITY - 36);
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"id":"vid_resumed"}"#.to_string(),
                };
            }
            if req.method == "PUT" && req.target == "/partner/videoAdvertisingOptions/vid_resumed" {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = YouTube::with_base_urls(
            "test-token",
            format!("{}/upload", server.base_url),
            format!("{}/api", server.base_url),
            format!("{}/partner", server.base_url),
        )
        .with_chunk_size(CHUNK_GRANULARITY);

        let mut hooks = RecordingHooks::new();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);

        assert_eq!(
            outcome,
            Outcome::Complete {
                video_id: "vid_resumed".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_resumed/edit".to_string(),
                ads_skipped: false,
            }
        );
        assert!(hooks.progress_events.iter().any(|(ack, _)| *ack == 100));
    }

    #[test]
    fn ads_auto_generated_when_empty_and_skipped_on_403() {
        let video_path = write_temp_file("small.mp4", b"small-video");
        let mut submit = sample_submit(video_path, None);
        submit.ad_timestamps.clear();
        submit.visibility = Visibility::Unlisted;
        submit.content_owner = None;

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s1"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s1" {
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![],
                    body: r#"{"id":"vid_noads"}"#.to_string(),
                };
            }
            if req.method == "PUT" && req.target == "/partner/videoAdvertisingOptions/vid_noads" {
                let ads_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(ads_json["autoGeneratedBreaks"], true);
                assert!(ads_json.get("adBreaks").is_none());
                return MockAction::Respond {
                    status: 403,
                    reason: "Forbidden",
                    headers: vec![],
                    body: "insufficient permissions".to_string(),
                };
            }
            if req.method == "PUT" && req.target == "/api/videos?part=status" {
                let vis_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(vis_json["status"]["privacyStatus"], "unlisted");
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = YouTube::with_base_urls(
            "test-token",
            format!("{}/upload", server.base_url),
            format!("{}/api", server.base_url),
            format!("{}/partner", server.base_url),
        );

        let mut hooks = RecordingHooks::new();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);

        assert_eq!(
            outcome,
            Outcome::Complete {
                video_id: "vid_noads".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_noads/edit".to_string(),
                ads_skipped: true,
            }
        );
    }

    #[test]
    fn partial_success_and_resume_from_video_checkpoint() {
        let video_path = write_temp_file("partial.mp4", b"video-data");
        let thumb_path = write_temp_file("partial.png", b"png-data");
        let submit = sample_submit(video_path, Some(thumb_path));

        let fail_ads = Arc::new(Mutex::new(true));
        let fail_ads_flag = Arc::clone(&fail_ads);
        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s2"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s2" {
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![],
                    body: r#"{"id":"vid_partial"}"#.to_string(),
                };
            }
            if req.method == "POST" && req.target.starts_with("/upload/thumbnails/set") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            if req.method == "PUT" && req.target.starts_with("/partner/videoAdvertisingOptions/") {
                if *fail_ads_flag.lock().unwrap() {
                    return MockAction::Respond {
                        status: 500,
                        reason: "Internal Server Error",
                        headers: vec![],
                        body: "backend error".to_string(),
                    };
                }
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            if req.method == "PUT" && req.target == "/api/videos?part=status" {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: "{}".to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = YouTube::with_base_urls(
            "test-token",
            format!("{}/upload", server.base_url),
            format!("{}/api", server.base_url),
            format!("{}/partner", server.base_url),
        );

        let mut hooks = RecordingHooks::new();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);

        let partial_cp = match outcome {
            Outcome::Partial {
                video_id,
                studio_url,
                checkpoint,
                ..
            } => {
                assert_eq!(video_id, "vid_partial");
                assert_eq!(
                    studio_url,
                    "https://studio.youtube.com/video/vid_partial/edit"
                );
                assert_eq!(
                    checkpoint,
                    Checkpoint::Video {
                        video_id: "vid_partial".to_string(),
                        next_stage: Stage::Ads,
                        ads_skipped: false,
                    }
                );
                checkpoint
            }
            other => panic!("expected Partial, got {other:?}"),
        };

        // Retry from checkpoint: should not re-upload video or thumbnail
        *fail_ads.lock().unwrap() = false;
        let req_count_before = server.requests().len();
        let mut retry_hooks = RecordingHooks::new();
        let retry_outcome = yt.run(&submit, partial_cp, &mut retry_hooks);

        assert_eq!(
            retry_outcome,
            Outcome::Complete {
                video_id: "vid_partial".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_partial/edit".to_string(),
                ads_skipped: false,
            }
        );
        let new_reqs = &server.requests()[req_count_before..];
        assert_eq!(new_reqs.len(), 2);
        assert!(
            new_reqs[0]
                .target
                .starts_with("/partner/videoAdvertisingOptions/")
        );
        assert_eq!(new_reqs[1].target, "/api/videos?part=status");
    }

    #[test]
    fn conservative_creation_classification_on_final_chunk_disconnect() {
        let video_path = write_temp_file("unconfirmed.mp4", b"final-bytes");
        let submit = sample_submit(video_path, None);

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s3"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s3" {
                return MockAction::DropConnection;
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = YouTube::with_base_urls(
            "test-token",
            format!("{}/upload", server.base_url),
            format!("{}/api", server.base_url),
            format!("{}/partner", server.base_url),
        );

        let mut hooks = RecordingHooks::new();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::Unconfirmed,
                ..
            }
        ));

        // Running with Checkpoint::Unconfirmed must refuse to re-upload
        let mut retry_hooks = RecordingHooks::new();
        let retry_outcome = yt.run(&submit, Checkpoint::Unconfirmed, &mut retry_hooks);
        assert!(matches!(
            retry_outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::Unconfirmed,
                ..
            }
        ));
    }

    #[test]
    fn cancellation_before_final_chunk_and_after_creation() {
        let video_bytes = vec![9u8; CHUNK_GRANULARITY + 10];
        let video_path = write_temp_file("cancel.mp4", &video_bytes);
        let submit = sample_submit(video_path, None);

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s4"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s4" {
                let cr = req.headers.get("content-range").unwrap();
                if cr.starts_with("bytes 0-") {
                    return MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![(
                            "Range".to_string(),
                            format!("bytes=0-{}", CHUNK_GRANULARITY - 1),
                        )],
                        body: String::new(),
                    };
                }
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![],
                    body: r#"{"id":"vid_cancelled_after"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = YouTube::with_base_urls(
            "test-token",
            format!("{}/upload", server.base_url),
            format!("{}/api", server.base_url),
            format!("{}/partner", server.base_url),
        )
        .with_chunk_size(CHUNK_GRANULARITY);

        // Cancel after first chunk progress (0 and chunk1 -> len 2)
        let mut cancel_mid_hooks = RecordingHooks::new();
        cancel_mid_hooks.cancel_after_progress = Some(2);
        let mid_outcome = yt.run(&submit, Checkpoint::NoVideo, &mut cancel_mid_hooks);
        assert_eq!(
            mid_outcome,
            Outcome::Cancelled {
                checkpoint: Checkpoint::NoVideo,
                video_id: None,
                studio_url: None,
            }
        );

        // Cancel after video creation checkpoint
        let mut cancel_post_hooks = RecordingHooks::new();
        cancel_post_hooks.cancel_after_checkpoints = Some(1);
        let post_outcome = yt.run(&submit, Checkpoint::NoVideo, &mut cancel_post_hooks);
        assert_eq!(
            post_outcome,
            Outcome::Cancelled {
                checkpoint: Checkpoint::Video {
                    video_id: "vid_cancelled_after".to_string(),
                    next_stage: Stage::Ads,
                    ads_skipped: false,
                },
                video_id: Some("vid_cancelled_after".to_string()),
                studio_url: Some(
                    "https://studio.youtube.com/video/vid_cancelled_after/edit".to_string()
                ),
            }
        );
    }
}
