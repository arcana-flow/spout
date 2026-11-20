use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::header::{
    AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, HeaderValue, LOCATION,
    RANGE, RETRY_AFTER,
};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

const DEFAULT_UPLOAD_BASE_URL: &str = "https://www.googleapis.com/upload/youtube/v3";
const DEFAULT_API_BASE_URL: &str = "https://www.googleapis.com/youtube/v3";
const DEFAULT_PARTNER_BASE_URL: &str = "https://www.googleapis.com/youtube/partner/v1";
const DEFAULT_CATEGORY_ID: &str = "22";
const CHUNK_GRANULARITY: usize = 256 * 1024;
const DEFAULT_CHUNK_SIZE: usize = 4 * 1024 * 1024;
const MAX_STALLED_RETRIES: usize = 3;
const MAX_PROBE_RETRIES: usize = 3;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(50);
const MAX_JSON_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_THUMBNAIL_BYTES: u64 = 2 * 1024 * 1024;

const WRITABLE_STATUS_FIELDS: &[&str] = &[
    "containsSyntheticMedia",
    "embeddable",
    "license",
    "privacyStatus",
    "publicStatsViewable",
    "publishAt",
    "selfDeclaredMadeForKids",
];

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
    #[serde(default)]
    pub category_id: Option<String>,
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
    /// Non-resumable checkpoint recorded when a created or resumed video belongs
    /// to a different channel than `Submit::channel_id`. Preserves the known video ID
    /// while preventing all thumbnail, ad, and visibility mutations.
    Blocked {
        video_id: String,
        expected_channel_id: String,
        actual_channel_id: String,
        reason: String,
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
    /// Video exists on the target channel (or channel verification could not complete
    /// transiently); unfinished settings can be retried using `checkpoint` (`Checkpoint::Video`).
    Partial {
        video_id: String,
        studio_url: String,
        checkpoint: Checkpoint,
        error: String,
    },
    /// Video exists on the wrong channel. Preserves `video_id`, `studio_url`, and a
    /// non-resumable `Checkpoint::Blocked`. No thumbnail, ad, or visibility writes occur.
    Blocked {
        video_id: String,
        studio_url: String,
        checkpoint: Checkpoint,
        error: String,
    },
    /// Upload failed without a confirmed video ID (`Checkpoint::NoVideo` or `Checkpoint::Unconfirmed`).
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

#[derive(Debug, Deserialize)]
struct VideoInsertResponse {
    id: String,
    #[serde(default)]
    snippet: Option<VideoSnippetResponse>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoSnippetResponse {
    #[serde(default)]
    channel_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VideosListResponse {
    items: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct GoogleErrorEnvelope {
    error: Option<GoogleErrorBody>,
}

#[derive(Debug, Deserialize)]
struct GoogleErrorBody {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    errors: Vec<GoogleErrorItem>,
}

#[derive(Debug, Deserialize)]
struct GoogleErrorItem {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreationState {
    NotAttempted,
    UnconfirmedPersisted,
    UnconfirmedUnpersisted,
}

/// Centralizes creation confidence so a persisted or observed `Unconfirmed` state
/// can never be downgraded to `NoVideo` by subsequent local I/O or HTTP errors.
struct CreationConfidence {
    state: CreationState,
}

impl CreationConfidence {
    fn new() -> Self {
        Self {
            state: CreationState::NotAttempted,
        }
    }

    fn failure_checkpoint(&self) -> Checkpoint {
        match self.state {
            CreationState::NotAttempted => Checkpoint::NoVideo,
            CreationState::UnconfirmedPersisted | CreationState::UnconfirmedUnpersisted => {
                Checkpoint::Unconfirmed
            }
        }
    }

    fn mark_remote_ambiguous(&mut self) {
        if self.state == CreationState::NotAttempted {
            self.state = CreationState::UnconfirmedUnpersisted;
        }
    }

    fn persist_unconfirmed_before_final_send(
        &mut self,
        hooks: &mut impl Hooks,
    ) -> Result<(), UploadAbort> {
        if self.state == CreationState::UnconfirmedPersisted {
            return Ok(());
        }
        hooks.checkpoint(&Checkpoint::Unconfirmed).map_err(|e| {
            UploadAbort::Failed(
                self.failure_checkpoint(),
                format!("failed to persist Unconfirmed checkpoint: {e}"),
            )
        })?;
        self.state = CreationState::UnconfirmedPersisted;
        Ok(())
    }

    fn persist_unconfirmed_after_ambiguity(
        &mut self,
        hooks: &mut impl Hooks,
    ) -> Result<(), UploadAbort> {
        self.mark_remote_ambiguous();
        if self.state == CreationState::UnconfirmedPersisted {
            return Ok(());
        }
        hooks.checkpoint(&Checkpoint::Unconfirmed).map_err(|e| {
            UploadAbort::Failed(
                Checkpoint::Unconfirmed,
                format!("failed to persist Unconfirmed checkpoint after remote ambiguity: {e}"),
            )
        })?;
        self.state = CreationState::UnconfirmedPersisted;
        Ok(())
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
    retry_base_delay: Duration,
}

impl fmt::Debug for YouTube {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YouTube")
            .field("token", &"<redacted>")
            .field("upload_base_url", &self.upload_base_url)
            .field("api_base_url", &self.api_base_url)
            .field("partner_base_url", &self.partner_base_url)
            .field("chunk_size", &self.chunk_size)
            .finish()
    }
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
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(300))
            .build()
            .expect("failed to build reqwest blocking client");

        Self {
            client,
            token: token.into(),
            upload_base_url: upload_base_url.into(),
            api_base_url: api_base_url.into(),
            partner_base_url: partner_base_url.into(),
            chunk_size: DEFAULT_CHUNK_SIZE,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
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

    /// Overrides the base retry backoff delay (useful for deterministic tests).
    pub fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    /// Executes or resumes an upload from the supplied checkpoint.
    pub fn run(&self, submit: &Submit, checkpoint: Checkpoint, hooks: &mut impl Hooks) -> Outcome {
        match checkpoint {
            Checkpoint::Unconfirmed => Outcome::Failed {
                checkpoint: Checkpoint::Unconfirmed,
                error: "upload outcome is unconfirmed; check platform before retrying".to_string(),
            },
            Checkpoint::Blocked {
                video_id,
                expected_channel_id,
                actual_channel_id,
                reason,
            } => Outcome::Blocked {
                studio_url: studio_edit_url(&video_id),
                video_id: video_id.clone(),
                checkpoint: Checkpoint::Blocked {
                    video_id,
                    expected_channel_id,
                    actual_channel_id,
                    reason: reason.clone(),
                },
                error: reason,
            },
            Checkpoint::NoVideo => {
                let bases = match self.validated_bases() {
                    Ok(b) => b,
                    Err(error) => {
                        return Outcome::Failed {
                            checkpoint: Checkpoint::NoVideo,
                            error,
                        };
                    }
                };
                let expected_channel = submit.channel_id.trim();
                if expected_channel.is_empty() {
                    return Outcome::Failed {
                        checkpoint: Checkpoint::NoVideo,
                        error: "submit.channel_id must not be empty".to_string(),
                    };
                }

                if hooks.is_cancelled() {
                    return Outcome::Cancelled {
                        checkpoint: Checkpoint::NoVideo,
                        video_id: None,
                        studio_url: None,
                    };
                }

                let uploaded = match self.upload_video_private(&bases.upload, submit, hooks) {
                    Ok(res) => res,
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

                let channel_verified = match uploaded.channel_id {
                    Some(actual_channel) if actual_channel != expected_channel => {
                        let reason = format!(
                            "uploaded video channel mismatch: expected {expected_channel}, got {actual_channel}"
                        );
                        return block_wrong_channel(
                            uploaded.id,
                            expected_channel,
                            actual_channel,
                            reason,
                            hooks,
                        );
                    }
                    Some(_) => true,
                    None => false,
                };

                let next_stage = if submit.thumbnail_path.is_some() {
                    Stage::Thumbnail
                } else {
                    Stage::Ads
                };
                let initial_cp = Checkpoint::Video {
                    video_id: uploaded.id.clone(),
                    next_stage,
                    ads_skipped: false,
                };
                if let Err(err) = hooks.checkpoint(&initial_cp) {
                    return Outcome::Partial {
                        studio_url: studio_edit_url(&uploaded.id),
                        video_id: uploaded.id,
                        checkpoint: initial_cp,
                        error: format!("failed to persist checkpoint: {err}"),
                    };
                }

                if !channel_verified {
                    let studio_url = studio_edit_url(&uploaded.id);
                    if hooks.is_cancelled() {
                        return Outcome::Cancelled {
                            checkpoint: initial_cp,
                            video_id: Some(uploaded.id),
                            studio_url: Some(studio_url),
                        };
                    }
                    match self.verify_video_channel(
                        &bases.api,
                        &uploaded.id,
                        expected_channel,
                        submit.content_owner.as_deref(),
                    ) {
                        Ok(()) => {}
                        Err(ChannelCheckError::Mismatch {
                            actual_channel_id,
                            reason,
                        }) => {
                            return block_wrong_channel(
                                uploaded.id,
                                expected_channel,
                                actual_channel_id,
                                reason,
                                hooks,
                            );
                        }
                        Err(ChannelCheckError::Unverified(error)) => {
                            return Outcome::Partial {
                                studio_url,
                                video_id: uploaded.id,
                                checkpoint: initial_cp,
                                error,
                            };
                        }
                    }
                }

                self.run_post_upload(&bases, submit, uploaded.id, next_stage, false, hooks)
            }
            Checkpoint::Video {
                video_id,
                next_stage,
                ads_skipped,
            } => {
                let studio_url = studio_edit_url(&video_id);
                let current_cp = Checkpoint::Video {
                    video_id: video_id.clone(),
                    next_stage,
                    ads_skipped,
                };
                let bases = match self.validated_bases() {
                    Ok(b) => b,
                    Err(error) => {
                        return Outcome::Partial {
                            video_id,
                            studio_url,
                            checkpoint: current_cp,
                            error,
                        };
                    }
                };
                let expected_channel = submit.channel_id.trim();
                if expected_channel.is_empty() {
                    return Outcome::Partial {
                        video_id,
                        studio_url,
                        checkpoint: current_cp,
                        error: "submit.channel_id must not be empty".to_string(),
                    };
                }
                if hooks.is_cancelled() {
                    return Outcome::Cancelled {
                        checkpoint: current_cp,
                        video_id: Some(video_id),
                        studio_url: Some(studio_url),
                    };
                }
                match self.verify_video_channel(
                    &bases.api,
                    &video_id,
                    expected_channel,
                    submit.content_owner.as_deref(),
                ) {
                    Ok(()) => self.run_post_upload(
                        &bases,
                        submit,
                        video_id,
                        next_stage,
                        ads_skipped,
                        hooks,
                    ),
                    Err(ChannelCheckError::Mismatch {
                        actual_channel_id,
                        reason,
                    }) => block_wrong_channel(
                        video_id,
                        expected_channel,
                        actual_channel_id,
                        reason,
                        hooks,
                    ),
                    Err(ChannelCheckError::Unverified(error)) => Outcome::Partial {
                        studio_url,
                        video_id,
                        checkpoint: current_cp,
                        error,
                    },
                }
            }
        }
    }

    fn validated_bases(&self) -> Result<ValidatedBases, String> {
        Ok(ValidatedBases {
            upload: validate_base_url(&self.upload_base_url, "upload")?,
            api: validate_base_url(&self.api_base_url, "api")?,
            partner: validate_base_url(&self.partner_base_url, "partner")?,
        })
    }

    fn auth_header(&self) -> Result<HeaderValue, String> {
        let mut val = HeaderValue::from_str(&format!("Bearer {}", self.token))
            .map_err(|_| "invalid OAuth token for Authorization header".to_string())?;
        val.set_sensitive(true);
        Ok(val)
    }

    fn run_post_upload(
        &self,
        bases: &ValidatedBases,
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
                        && let Err(error) = self.set_thumbnail(
                            &bases.upload,
                            &video_id,
                            thumb_path,
                            submit.content_owner.as_deref(),
                        )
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
                    match self.configure_ads(&bases.partner, &video_id, submit) {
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
                        && let Err(error) = self.set_visibility(
                            &bases.api,
                            &video_id,
                            submit.visibility,
                            submit.content_owner.as_deref(),
                        )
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
        upload_base: &Url,
        submit: &Submit,
        hooks: &mut impl Hooks,
    ) -> Result<UploadedVideo, UploadAbort> {
        let mut confidence = CreationConfidence::new();

        let category_id = resolve_category_id(submit.category_id.as_deref())
            .map_err(|e| UploadAbort::Failed(Checkpoint::NoVideo, e))?;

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

        let auth = self
            .auth_header()
            .map_err(|e| UploadAbort::Failed(Checkpoint::NoVideo, e))?;
        let mime_type = video_mime_type(&submit.video_path);
        let mut session_url = self.initiate_resumable_session(
            upload_base,
            submit,
            category_id,
            total_bytes,
            mime_type,
            &auth,
        )?;

        let mut highest_acknowledged: u64 = 0;
        hooks.progress(0, total_bytes);

        let mut offset: u64 = 0;
        let mut stalled_retries: usize = 0;
        let mut buf = vec![0u8; self.chunk_size];

        while offset < total_bytes {
            if hooks.is_cancelled() {
                return Err(UploadAbort::Cancelled(confidence.failure_checkpoint()));
            }

            let to_read = (total_bytes - offset).min(self.chunk_size as u64) as usize;
            file.seek(SeekFrom::Start(offset)).map_err(|e| {
                UploadAbort::Failed(
                    confidence.failure_checkpoint(),
                    format!("failed to seek video: {e}"),
                )
            })?;
            file.read_exact(&mut buf[..to_read]).map_err(|e| {
                UploadAbort::Failed(
                    confidence.failure_checkpoint(),
                    format!("failed to read video: {e}"),
                )
            })?;

            let end_inclusive = offset + to_read as u64 - 1;
            let is_final_chunk = end_inclusive + 1 == total_bytes;
            let content_range = format!("bytes {offset}-{end_inclusive}/{total_bytes}");

            if is_final_chunk {
                confidence.persist_unconfirmed_before_final_send(hooks)?;
            }

            let response = self
                .client
                .put(session_url.clone())
                .header(AUTHORIZATION, auth.clone())
                .header(CONTENT_LENGTH, to_read.to_string())
                .header(CONTENT_RANGE, content_range)
                .header(CONTENT_TYPE, mime_type)
                .body(buf[..to_read].to_vec())
                .send();

            match response {
                Ok(resp) => {
                    let status = resp.status();

                    if status == StatusCode::OK || status == StatusCode::CREATED {
                        let uploaded = parse_video_id_from_response(resp, &mut confidence, hooks)?;
                        if total_bytes > highest_acknowledged {
                            hooks.progress(total_bytes, total_bytes);
                        }
                        return Ok(uploaded);
                    }

                    if status == StatusCode::PERMANENT_REDIRECT {
                        let parsed_ack = parse_range_header(resp.headers().get(RANGE), total_bytes)
                            .map_err(|e| UploadAbort::Failed(confidence.failure_checkpoint(), e))?;

                        if parsed_ack == Some(total_bytes) {
                            confidence.persist_unconfirmed_after_ambiguity(hooks)?;
                        }

                        if let Some(loc_hdr) = resp.headers().get(LOCATION) {
                            session_url =
                                validate_location_header(loc_hdr, &session_url, upload_base)
                                    .map_err(|e| {
                                        UploadAbort::Failed(confidence.failure_checkpoint(), e)
                                    })?;
                        }

                        if let Some(ack) = parsed_ack {
                            if ack > offset && ack < total_bytes {
                                stalled_retries = 0;
                                offset = ack;
                                if ack > highest_acknowledged {
                                    highest_acknowledged = ack;
                                    hooks.progress(ack, total_bytes);
                                }
                                continue;
                            }
                            if ack == total_bytes {
                                match self.probe_session_with_backoff(
                                    upload_base,
                                    &mut session_url,
                                    total_bytes,
                                    offset,
                                    &mut highest_acknowledged,
                                    &mut confidence,
                                    &auth,
                                    &mut stalled_retries,
                                    hooks,
                                    "server returned 308 at total_bytes",
                                    None,
                                )? {
                                    ResumeState::Completed(uploaded) => return Ok(uploaded),
                                    ResumeState::ContinueAt(next_offset) => {
                                        offset = next_offset;
                                        continue;
                                    }
                                }
                            }
                        }

                        stalled_retries += 1;
                        if stalled_retries > MAX_STALLED_RETRIES {
                            return Err(UploadAbort::Failed(
                                confidence.failure_checkpoint(),
                                "upload stalled after repeated 308 responses without forward progress"
                                    .to_string(),
                            ));
                        }
                        if let Some(ack) = parsed_ack
                            && ack < offset
                        {
                            offset = ack;
                        }
                        continue;
                    }

                    if is_ambiguous_retryable_status(status) {
                        if is_final_chunk {
                            confidence.persist_unconfirmed_after_ambiguity(hooks)?;
                        }
                        let retry_after = parse_retry_after(resp.headers());
                        match self.probe_session_with_backoff(
                            upload_base,
                            &mut session_url,
                            total_bytes,
                            offset,
                            &mut highest_acknowledged,
                            &mut confidence,
                            &auth,
                            &mut stalled_retries,
                            hooks,
                            &format!("HTTP {status} during chunk upload"),
                            retry_after,
                        )? {
                            ResumeState::Completed(uploaded) => return Ok(uploaded),
                            ResumeState::ContinueAt(next_offset) => {
                                offset = next_offset;
                                continue;
                            }
                        }
                    }

                    let snippet = read_error_snippet(resp);
                    return Err(UploadAbort::Failed(
                        confidence.failure_checkpoint(),
                        format!("chunk upload failed with HTTP {status}: {snippet}"),
                    ));
                }
                Err(err) => {
                    if is_final_chunk {
                        confidence.persist_unconfirmed_after_ambiguity(hooks)?;
                    }
                    let cause = format!(
                        "network error during chunk upload: {}",
                        sanitize_reqwest_error(err)
                    );
                    match self.probe_session_with_backoff(
                        upload_base,
                        &mut session_url,
                        total_bytes,
                        offset,
                        &mut highest_acknowledged,
                        &mut confidence,
                        &auth,
                        &mut stalled_retries,
                        hooks,
                        &cause,
                        None,
                    )? {
                        ResumeState::Completed(uploaded) => return Ok(uploaded),
                        ResumeState::ContinueAt(next_offset) => offset = next_offset,
                    }
                }
            }
        }

        if let Err(UploadAbort::Failed(_, storage_err)) =
            confidence.persist_unconfirmed_after_ambiguity(hooks)
        {
            return Err(UploadAbort::Failed(
                Checkpoint::Unconfirmed,
                format!("upload loop exited without video creation confirmation; {storage_err}"),
            ));
        }
        Err(UploadAbort::Failed(
            Checkpoint::Unconfirmed,
            "upload loop exited without video creation confirmation".to_string(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_session_with_backoff(
        &self,
        upload_base: &Url,
        session_url: &mut Url,
        total_bytes: u64,
        current_offset: u64,
        highest_acknowledged: &mut u64,
        confidence: &mut CreationConfidence,
        auth: &HeaderValue,
        stalled_retries: &mut usize,
        hooks: &mut impl Hooks,
        cause: &str,
        initial_retry_after: Option<Duration>,
    ) -> Result<ResumeState, UploadAbort> {
        let mut next_delay = initial_retry_after;

        for attempt in 0..=MAX_PROBE_RETRIES {
            if hooks.is_cancelled() {
                return Err(UploadAbort::Cancelled(confidence.failure_checkpoint()));
            }
            if let Some(delay) = next_delay {
                thread::sleep(delay);
                if hooks.is_cancelled() {
                    return Err(UploadAbort::Cancelled(confidence.failure_checkpoint()));
                }
            } else if attempt > 0 {
                let exp = self
                    .retry_base_delay
                    .saturating_mul(1u32.checked_shl((attempt - 1) as u32).unwrap_or(u32::MAX))
                    .min(MAX_BACKOFF);
                thread::sleep(exp);
                if hooks.is_cancelled() {
                    return Err(UploadAbort::Cancelled(confidence.failure_checkpoint()));
                }
            }

            let query_resp = self
                .client
                .put(session_url.clone())
                .header(AUTHORIZATION, auth.clone())
                .header(CONTENT_LENGTH, "0")
                .header(CONTENT_RANGE, format!("bytes */{total_bytes}"))
                .send();

            match query_resp {
                Ok(resp) => {
                    let status = resp.status();

                    if status == StatusCode::OK || status == StatusCode::CREATED {
                        let uploaded = parse_video_id_from_response(resp, confidence, hooks)?;
                        if total_bytes > *highest_acknowledged {
                            *highest_acknowledged = total_bytes;
                            hooks.progress(total_bytes, total_bytes);
                        }
                        return Ok(ResumeState::Completed(uploaded));
                    }

                    if status == StatusCode::PERMANENT_REDIRECT {
                        let ack = parse_range_header(resp.headers().get(RANGE), total_bytes)
                            .map_err(|e| UploadAbort::Failed(confidence.failure_checkpoint(), e))?
                            .unwrap_or(0);

                        if ack >= total_bytes {
                            if let Err(UploadAbort::Failed(_, storage_err)) =
                                confidence.persist_unconfirmed_after_ambiguity(hooks)
                            {
                                return Err(UploadAbort::Failed(
                                    Checkpoint::Unconfirmed,
                                    format!(
                                        "session probe returned 308 at total_bytes without video resource; {storage_err}"
                                    ),
                                ));
                            }
                            return Err(UploadAbort::Failed(
                                Checkpoint::Unconfirmed,
                                "session probe returned 308 at total_bytes without video resource"
                                    .to_string(),
                            ));
                        }

                        if let Some(loc_hdr) = resp.headers().get(LOCATION) {
                            *session_url =
                                validate_location_header(loc_hdr, session_url, upload_base)
                                    .map_err(|e| {
                                        UploadAbort::Failed(confidence.failure_checkpoint(), e)
                                    })?;
                        }

                        if ack > current_offset {
                            *stalled_retries = 0;
                        } else {
                            *stalled_retries += 1;
                            if *stalled_retries > MAX_STALLED_RETRIES {
                                return Err(UploadAbort::Failed(
                                    confidence.failure_checkpoint(),
                                    format!(
                                        "{cause}; resume made no progress after {MAX_STALLED_RETRIES} attempts"
                                    ),
                                ));
                            }
                        }
                        if ack > *highest_acknowledged {
                            *highest_acknowledged = ack;
                            hooks.progress(ack, total_bytes);
                        }
                        return Ok(ResumeState::ContinueAt(ack));
                    }

                    if is_ambiguous_retryable_status(status) && attempt < MAX_PROBE_RETRIES {
                        next_delay = parse_retry_after(resp.headers());
                        continue;
                    }

                    return Err(UploadAbort::Failed(
                        confidence.failure_checkpoint(),
                        format!("{cause}; session query returned HTTP {status}"),
                    ));
                }
                Err(query_err) => {
                    if attempt < MAX_PROBE_RETRIES {
                        next_delay = None;
                        continue;
                    }
                    return Err(UploadAbort::Failed(
                        confidence.failure_checkpoint(),
                        format!(
                            "{cause}; session query failed: {}",
                            sanitize_reqwest_error(query_err)
                        ),
                    ));
                }
            }
        }

        Err(UploadAbort::Failed(
            confidence.failure_checkpoint(),
            format!("{cause}; session probe exhausted retries"),
        ))
    }

    fn initiate_resumable_session(
        &self,
        upload_base: &Url,
        submit: &Submit,
        category_id: &str,
        total_bytes: u64,
        mime_type: &str,
        auth: &HeaderValue,
    ) -> Result<Url, UploadAbort> {
        let mut url = append_path_segments(upload_base, &["videos"])
            .map_err(|e| UploadAbort::Failed(Checkpoint::NoVideo, e))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("uploadType", "resumable");
            qp.append_pair("part", "snippet,status");
            if let Some(owner) = &submit.content_owner {
                qp.append_pair("onBehalfOfContentOwner", owner);
                let expected_channel = submit.channel_id.trim();
                if !expected_channel.is_empty() {
                    qp.append_pair("onBehalfOfContentOwnerChannel", expected_channel);
                }
            }
        }

        let payload = json!({
            "snippet": {
                "title": submit.title,
                "description": submit.description,
                "categoryId": category_id,
            },
            "status": {
                "privacyStatus": Visibility::Private.as_str(),
            }
        });

        let resp = self
            .client
            .post(url.clone())
            .header(AUTHORIZATION, auth.clone())
            .header("X-Upload-Content-Length", total_bytes.to_string())
            .header("X-Upload-Content-Type", mime_type)
            .json(&payload)
            .send()
            .map_err(|e| {
                UploadAbort::Failed(
                    Checkpoint::NoVideo,
                    format!(
                        "failed to initiate resumable upload: {}",
                        sanitize_reqwest_error(e)
                    ),
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            let snippet = read_error_snippet(resp);
            return Err(UploadAbort::Failed(
                Checkpoint::NoVideo,
                format!("upload initiation failed with HTTP {status}: {snippet}"),
            ));
        }

        let loc_hdr = resp.headers().get(LOCATION).ok_or_else(|| {
            UploadAbort::Failed(
                Checkpoint::NoVideo,
                "upload initiation response missing Location header".to_string(),
            )
        })?;

        let session_url = validate_location_header(loc_hdr, &url, upload_base)
            .map_err(|e| UploadAbort::Failed(Checkpoint::NoVideo, e))?;
        Ok(session_url)
    }

    fn set_thumbnail(
        &self,
        upload_base: &Url,
        video_id: &str,
        thumb_path: &Path,
        content_owner: Option<&str>,
    ) -> Result<(), String> {
        let mime = thumbnail_mime_type(thumb_path)?;
        let file = File::open(thumb_path).map_err(|e| format!("failed to open thumbnail: {e}"))?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("failed to read thumbnail metadata: {e}"))?
            .len();

        if file_len == 0 {
            return Err("thumbnail file is empty".to_string());
        }
        if file_len > MAX_THUMBNAIL_BYTES {
            return Err(format!(
                "thumbnail file size {file_len} exceeds 2 MiB limit ({MAX_THUMBNAIL_BYTES} bytes)"
            ));
        }

        let mut bytes = Vec::with_capacity(file_len as usize);
        file.take(MAX_THUMBNAIL_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("failed to read thumbnail: {e}"))?;
        if bytes.len() as u64 > MAX_THUMBNAIL_BYTES {
            return Err(format!(
                "thumbnail file exceeded 2 MiB limit ({MAX_THUMBNAIL_BYTES} bytes) while reading"
            ));
        }

        let mut url = append_path_segments(upload_base, &["thumbnails", "set"])?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("videoId", video_id);
            qp.append_pair("uploadType", "media");
            if let Some(owner) = content_owner {
                qp.append_pair("onBehalfOfContentOwner", owner);
            }
        }

        let auth = self.auth_header()?;
        let resp = self
            .client
            .post(url)
            .header(AUTHORIZATION, auth)
            .header(CONTENT_TYPE, mime)
            .body(bytes)
            .send()
            .map_err(|e| {
                format!(
                    "thumbnail upload request failed: {}",
                    sanitize_reqwest_error(e)
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            let snippet = read_error_snippet(resp);
            return Err(format!(
                "thumbnail upload failed with HTTP {status}: {snippet}"
            ));
        }
        validate_non_empty_json_object(resp, "thumbnail upload")
    }

    /// Configures mid-roll ad slots via the YouTube Content ID API.
    /// Returns `Ok(true)` only when permission is explicitly unavailable.
    fn configure_ads(
        &self,
        partner_base: &Url,
        video_id: &str,
        submit: &Submit,
    ) -> Result<bool, String> {
        let mut url = append_path_segments(partner_base, &["videoAdvertisingOptions", video_id])?;
        if let Some(owner) = &submit.content_owner {
            url.query_pairs_mut()
                .append_pair("onBehalfOfContentOwner", owner);
        }

        let payload = if submit.ad_timestamps.is_empty() {
            json!({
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
                "adBreaks": ad_breaks,
                "autoGeneratedBreaks": false
            })
        };

        let auth = self.auth_header()?;
        let resp = self
            .client
            .patch(url)
            .header(AUTHORIZATION, auth)
            .json(&payload)
            .send()
            .map_err(|e| {
                format!(
                    "ad configuration request failed: {}",
                    sanitize_reqwest_error(e)
                )
            })?;

        let status = resp.status();
        if status.is_success() {
            validate_non_empty_json_object(resp, "ad configuration")?;
            return Ok(false);
        }

        let body = read_bounded_body(resp, MAX_ERROR_BODY_BYTES).unwrap_or_default();
        if status == StatusCode::FORBIDDEN && is_explicit_ad_permission_denied(&body) {
            return Ok(true);
        }

        let snippet = String::from_utf8_lossy(&body);
        Err(format!(
            "ad configuration failed with HTTP {status}: {snippet}"
        ))
    }

    fn fetch_video_list_item(
        &self,
        api_base: &Url,
        video_id: &str,
        part: &str,
        content_owner: Option<&str>,
    ) -> Result<Value, String> {
        if video_id.trim().is_empty() {
            return Err("video_id must not be empty".to_string());
        }
        let auth = self.auth_header()?;
        let mut list_url = append_path_segments(api_base, &["videos"])?;
        {
            let mut qp = list_url.query_pairs_mut();
            qp.append_pair("part", part);
            qp.append_pair("id", video_id);
            if let Some(owner) = content_owner {
                qp.append_pair("onBehalfOfContentOwner", owner);
            }
        }

        let list_resp = self
            .client
            .get(list_url)
            .header(AUTHORIZATION, auth)
            .send()
            .map_err(|e| format!("videos.list request failed: {}", sanitize_reqwest_error(e)))?;

        let list_status = list_resp.status();
        if !list_status.is_success() {
            let snippet = read_error_snippet(list_resp);
            return Err(format!(
                "videos.list failed with HTTP {list_status}: {snippet}"
            ));
        }

        let list_bytes = read_bounded_body(list_resp, MAX_JSON_RESPONSE_BYTES)?;
        let list_parsed: VideosListResponse = serde_json::from_slice(&list_bytes)
            .map_err(|e| format!("invalid videos.list JSON schema: {e}"))?;
        if list_parsed.items.len() != 1 {
            return Err(format!(
                "videos.list expected 1 item for video {video_id}, got {}",
                list_parsed.items.len()
            ));
        }
        let item = list_parsed.items.into_iter().next().unwrap();
        if item.get("id").and_then(|v| v.as_str()) != Some(video_id) {
            return Err("videos.list returned mismatched video id".to_string());
        }
        Ok(item)
    }

    fn verify_video_channel(
        &self,
        api_base: &Url,
        video_id: &str,
        expected_channel_id: &str,
        content_owner: Option<&str>,
    ) -> Result<(), ChannelCheckError> {
        let item = self
            .fetch_video_list_item(api_base, video_id, "snippet", content_owner)
            .map_err(ChannelCheckError::Unverified)?;
        let actual_channel = item
            .get("snippet")
            .and_then(|s| s.get("channelId"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ChannelCheckError::Unverified(
                    "videos.list item missing snippet.channelId".to_string(),
                )
            })?;
        if actual_channel != expected_channel_id {
            return Err(ChannelCheckError::Mismatch {
                actual_channel_id: actual_channel.to_string(),
                reason: format!(
                    "video {video_id} channel mismatch: expected {expected_channel_id}, got {actual_channel}"
                ),
            });
        }
        Ok(())
    }

    fn set_visibility(
        &self,
        api_base: &Url,
        video_id: &str,
        visibility: Visibility,
        content_owner: Option<&str>,
    ) -> Result<(), String> {
        let auth = self.auth_header()?;

        // Read existing status via videos.list to preserve writable unrelated status fields.
        let item = self.fetch_video_list_item(api_base, video_id, "status", content_owner)?;

        let existing_status = item
            .get("status")
            .and_then(|v| v.as_object())
            .ok_or_else(|| "videos.list item missing status object".to_string())?;

        let mut filtered_status = Map::new();
        for &field in WRITABLE_STATUS_FIELDS {
            if field == "publishAt" && visibility != Visibility::Private {
                continue;
            }
            if let Some(val) = existing_status.get(field) {
                filtered_status.insert(field.to_string(), val.clone());
            }
        }
        filtered_status.insert("privacyStatus".to_string(), json!(visibility.as_str()));

        let mut update_url = append_path_segments(api_base, &["videos"])?;
        {
            let mut qp = update_url.query_pairs_mut();
            qp.append_pair("part", "status");
            if let Some(owner) = content_owner {
                qp.append_pair("onBehalfOfContentOwner", owner);
            }
        }

        let payload = json!({
            "id": video_id,
            "status": filtered_status
        });

        let resp = self
            .client
            .put(update_url)
            .header(AUTHORIZATION, auth)
            .json(&payload)
            .send()
            .map_err(|e| {
                format!(
                    "visibility update request failed: {}",
                    sanitize_reqwest_error(e)
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            let snippet = read_error_snippet(resp);
            return Err(format!(
                "visibility update failed with HTTP {status}: {snippet}"
            ));
        }
        validate_non_empty_json_object(resp, "visibility update")
    }
}

struct ValidatedBases {
    upload: Url,
    api: Url,
    partner: Url,
}

struct UploadedVideo {
    id: String,
    channel_id: Option<String>,
}

enum ChannelCheckError {
    Mismatch {
        actual_channel_id: String,
        reason: String,
    },
    Unverified(String),
}

fn block_wrong_channel(
    video_id: String,
    expected_channel_id: &str,
    actual_channel_id: String,
    reason: String,
    hooks: &mut impl Hooks,
) -> Outcome {
    let studio_url = studio_edit_url(&video_id);
    let blocked_cp = Checkpoint::Blocked {
        video_id: video_id.clone(),
        expected_channel_id: expected_channel_id.to_string(),
        actual_channel_id,
        reason: reason.clone(),
    };
    let error = match hooks.checkpoint(&blocked_cp) {
        Ok(()) => reason,
        Err(storage_err) => {
            format!("{reason}; failed to persist Blocked checkpoint: {storage_err}")
        }
    };
    Outcome::Blocked {
        video_id,
        studio_url,
        checkpoint: blocked_cp,
        error,
    }
}

enum UploadAbort {
    Cancelled(Checkpoint),
    Failed(Checkpoint, String),
}

enum ResumeState {
    Completed(UploadedVideo),
    ContinueAt(u64),
}

/// Returns the YouTube Studio edit URL for a given video ID.
pub fn studio_edit_url(video_id: &str) -> String {
    format!("https://studio.youtube.com/video/{video_id}/edit")
}

fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("127.0.0.1" | "localhost" | "[::1]" | "::1"))
}

fn validate_base_url(raw: &str, name: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    let mut url = Url::parse(trimmed).map_err(|_| format!("invalid {name} base URL"))?;
    if url.cannot_be_a_base() {
        return Err(format!("{name} base URL must be hierarchical"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{name} base URL must not contain userinfo"));
    }
    if url.query().is_some() {
        return Err(format!("{name} base URL must not contain a query string"));
    }
    if url.fragment().is_some() {
        return Err(format!("{name} base URL must not contain a fragment"));
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_host(url.host_str()) => {}
        _ => {
            return Err(format!(
                "{name} base URL must use https (or http for loopback mocks)"
            ));
        }
    }
    if url.host_str().is_none() {
        return Err(format!("{name} base URL missing host"));
    }
    let normalized_path = url.path().trim_end_matches('/');
    if normalized_path != url.path() {
        let owned = normalized_path.to_string();
        url.set_path(&owned);
    }
    Ok(url)
}

fn path_segments_normalized(url: &Url) -> Vec<&str> {
    let mut segs: Vec<&str> = url
        .path_segments()
        .map(|iter| iter.collect())
        .unwrap_or_default();
    while segs.last() == Some(&"") {
        segs.pop();
    }
    segs
}

fn append_path_segments(base: &Url, segments: &[&str]) -> Result<Url, String> {
    let mut url = base.clone();
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| "base URL cannot be a base".to_string())?;
        segs.pop_if_empty();
        for seg in segments {
            segs.push(seg);
        }
    }
    Ok(url)
}

fn validate_location_header(
    header_val: &HeaderValue,
    request_url: &Url,
    trusted_upload_base: &Url,
) -> Result<Url, String> {
    let raw = header_val
        .to_str()
        .map_err(|_| "Location header is not valid UTF-8".to_string())?
        .trim();
    if raw.is_empty() {
        return Err("Location header is empty".to_string());
    }

    let resolved = request_url
        .join(raw)
        .map_err(|_| "Location header is not a valid URL".to_string())?;

    if !resolved.username().is_empty() || resolved.password().is_some() {
        return Err("Location URL must not contain userinfo".to_string());
    }
    if resolved.scheme() != trusted_upload_base.scheme() {
        return Err("Location URL scheme does not match trusted upload origin".to_string());
    }
    if !is_loopback_host(resolved.host_str()) && resolved.scheme() != "https" {
        return Err("Location URL must use https for non-loopback hosts".to_string());
    }
    if resolved.origin() != trusted_upload_base.origin() {
        return Err("Location URL origin does not match trusted upload origin".to_string());
    }

    let base_segs = path_segments_normalized(trusted_upload_base);
    let resolved_segs = path_segments_normalized(&resolved);
    if !resolved_segs.starts_with(&base_segs) {
        return Err("Location URL path is outside trusted upload route".to_string());
    }

    Ok(resolved)
}

fn resolve_category_id(raw: Option<&str>) -> Result<&str, String> {
    match raw {
        None => Ok(DEFAULT_CATEGORY_ID),
        Some(val) => {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return Err("category_id must not be empty".to_string());
            }
            if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err("category_id must be a numeric YouTube category ID".to_string());
            }
            Ok(trimmed)
        }
    }
}

fn is_ambiguous_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs).min(MAX_BACKOFF))
}

fn parse_range_header(
    range_header: Option<&HeaderValue>,
    total_bytes: u64,
) -> Result<Option<u64>, String> {
    let Some(val) = range_header else {
        return Ok(None);
    };
    let s = val
        .to_str()
        .map_err(|_| "Range header is not valid UTF-8".to_string())?
        .trim();
    let range_part = s
        .strip_prefix("bytes=")
        .ok_or_else(|| "malformed Range header: missing bytes= prefix".to_string())?;
    let (start_str, end_str) = range_part
        .split_once('-')
        .ok_or_else(|| "malformed Range header: missing dash".to_string())?;
    if start_str != "0" {
        return Err("malformed Range header: start offset must be 0".to_string());
    }
    let end = end_str
        .parse::<u64>()
        .map_err(|_| "malformed Range header: invalid end byte".to_string())?;
    if end >= total_bytes {
        return Err("malformed Range header: end byte exceeds total size".to_string());
    }
    let ack = end
        .checked_add(1)
        .ok_or_else(|| "malformed Range header: byte offset overflow".to_string())?;
    Ok(Some(ack))
}

fn read_bounded_body(resp: Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    resp.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read response body: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("response body exceeded {max_bytes} byte limit"));
    }
    Ok(buf)
}

fn read_error_snippet(resp: Response) -> String {
    match read_bounded_body(resp, MAX_ERROR_BODY_BYTES) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => "<error body exceeded size limit>".to_string(),
    }
}

fn sanitize_reqwest_error(err: reqwest::Error) -> String {
    err.without_url().to_string()
}

fn validate_non_empty_json_object(resp: Response, context: &str) -> Result<(), String> {
    let bytes = read_bounded_body(resp, MAX_JSON_RESPONSE_BYTES)?;
    if bytes.is_empty() {
        return Err(format!("{context} returned empty response body"));
    }
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{context} returned invalid JSON: {e}"))?;
    if !val.is_object() {
        return Err(format!("{context} response must be a JSON object"));
    }
    Ok(())
}

fn parse_uploaded_video_body(resp: Response) -> Result<UploadedVideo, String> {
    let bytes = read_bounded_body(resp, MAX_JSON_RESPONSE_BYTES)?;
    let parsed: VideoInsertResponse = serde_json::from_slice(&bytes)
        .map_err(|e| format!("failed to parse upload completion JSON: {e}"))?;
    if parsed.id.trim().is_empty() {
        return Err("upload completion response missing video id".to_string());
    }
    let channel_id = parsed
        .snippet
        .and_then(|s| s.channel_id)
        .filter(|s| !s.trim().is_empty());
    Ok(UploadedVideo {
        id: parsed.id,
        channel_id,
    })
}

fn parse_video_id_from_response(
    resp: Response,
    confidence: &mut CreationConfidence,
    hooks: &mut impl Hooks,
) -> Result<UploadedVideo, UploadAbort> {
    confidence.mark_remote_ambiguous();
    match parse_uploaded_video_body(resp) {
        Ok(uploaded) => Ok(uploaded),
        Err(parse_err) => {
            if let Err(UploadAbort::Failed(_, storage_err)) =
                confidence.persist_unconfirmed_after_ambiguity(hooks)
            {
                return Err(UploadAbort::Failed(
                    Checkpoint::Unconfirmed,
                    format!("{parse_err}; {storage_err}"),
                ));
            }
            Err(UploadAbort::Failed(Checkpoint::Unconfirmed, parse_err))
        }
    }
}

fn is_explicit_ad_permission_denied(body: &[u8]) -> bool {
    let Ok(envelope) = serde_json::from_slice::<GoogleErrorEnvelope>(body) else {
        return false;
    };
    let Some(err_body) = envelope.error else {
        return false;
    };

    let has_quota_reason = err_body.errors.iter().any(|e| {
        matches!(
            e.reason.as_deref(),
            Some(
                "quotaExceeded"
                    | "dailyLimitExceeded"
                    | "rateLimitExceeded"
                    | "userRateLimitExceeded"
            )
        )
    });
    if has_quota_reason {
        return false;
    }

    let has_permission_reason = err_body.errors.iter().any(|e| {
        matches!(
            e.reason.as_deref(),
            Some(
                "forbidden"
                    | "insufficientPermissions"
                    | "insufficient_permissions"
                    | "permissionDenied"
                    | "notAuthorized"
                    | "accessNotConfigured"
                    | "accountNotAuthorized"
                    | "channelNotLinked"
                    | "contentOwnerNotAuthorized"
            )
        )
    });

    has_permission_reason || err_body.status.as_deref() == Some("PERMISSION_DENIED")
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

fn thumbnail_mime_type(path: &Path) -> Result<&'static str, String> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") => Ok("image/jpeg"),
        Some("png") => Ok("image/png"),
        other => Err(format!(
            "unsupported thumbnail format {:?}; expected jpg, jpeg, or png",
            other.unwrap_or("")
        )),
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
                for (idx, stream) in listener.incoming().enumerate() {
                    let Ok(stream) = stream else { break };
                    let req = read_http_request(&stream);
                    let action = {
                        let mut guard = requests_clone.lock().unwrap();
                        guard.push(req.clone());
                        handler(&req, idx)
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
        checkpoint_attempts: usize,
        fail_checkpoints_from: Option<usize>,
        cancel_after_checkpoints: Option<usize>,
        cancel_after_progress: Option<usize>,
        is_cancelled_calls: usize,
        cancel_on_call: Option<usize>,
    }

    impl RecordingHooks {
        fn new() -> Self {
            Self {
                progress_events: Vec::new(),
                checkpoints: Vec::new(),
                checkpoint_attempts: 0,
                fail_checkpoints_from: None,
                cancel_after_checkpoints: None,
                cancel_after_progress: None,
                is_cancelled_calls: 0,
                cancel_on_call: None,
            }
        }
    }

    impl Hooks for RecordingHooks {
        fn progress(&mut self, acknowledged: u64, total: u64) {
            self.progress_events.push((acknowledged, total));
        }

        fn checkpoint(&mut self, checkpoint: &Checkpoint) -> Result<(), String> {
            let attempt = self.checkpoint_attempts;
            self.checkpoint_attempts += 1;
            if let Some(limit) = self.fail_checkpoints_from
                && attempt >= limit
            {
                return Err("simulated checkpoint storage failure".to_string());
            }
            self.checkpoints.push(checkpoint.clone());
            Ok(())
        }

        fn is_cancelled(&mut self) -> bool {
            let call_idx = self.is_cancelled_calls;
            self.is_cancelled_calls += 1;
            if let Some(target) = self.cancel_on_call
                && call_idx >= target
            {
                return true;
            }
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
            category_id: Some("20".to_string()),
            visibility: Visibility::Public,
            ad_timestamps: vec![120, 360],
            content_owner: Some("OWNER_123".to_string()),
        }
    }

    fn test_client(base_url: &str) -> YouTube {
        YouTube::with_base_urls(
            "test-token",
            format!("{base_url}/upload/"),
            format!("{base_url}/api/"),
            format!("{base_url}/partner/"),
        )
        .with_retry_base_delay(Duration::from_millis(1))
    }

    #[test]
    fn happy_path_resumable_upload_and_all_stages() {
        let video_bytes = vec![42u8; CHUNK_GRANULARITY + 100];
        let total = video_bytes.len() as u64;
        let video_path = write_temp_file("video.mp4", &video_bytes);
        let thumb_path = write_temp_file("thumb.jpg", b"jpeg-bytes");
        let submit = sample_submit(video_path, Some(thumb_path));

        let server = MockServer::start(Arc::new(move |req, _idx| {
            if req.method == "POST"
                && req.target
                    == "/upload/videos?uploadType=resumable&part=snippet%2Cstatus&onBehalfOfContentOwner=OWNER_123&onBehalfOfContentOwnerChannel=UC_TEST_CHANNEL"
            {
                let init_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(init_json["status"]["privacyStatus"], "private");
                assert_eq!(init_json["snippet"]["categoryId"], "20");
                assert!(init_json["snippet"].get("channelId").is_none());
                // Relative Location joined against initiating request URL
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![(
                        "Location".to_string(),
                        "?uploadType=resumable&upload_id=sess_1".to_string(),
                    )],
                    body: String::new(),
                };
            }
            if req.method == "PUT"
                && req.target == "/upload/videos?uploadType=resumable&upload_id=sess_1"
            {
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
                    body: r#"{"id":"vid_abc123","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                        .to_string(),
                };
            }
            if req.method == "POST"
                && req.target
                    == "/upload/thumbnails/set?videoId=vid_abc123&uploadType=media&onBehalfOfContentOwner=OWNER_123"
            {
                assert_eq!(req.headers.get("content-type").unwrap(), "image/jpeg");
                assert_eq!(req.body, b"jpeg-bytes");
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"items":[]}"#.to_string(),
                };
            }
            if req.method == "PATCH"
                && req.target
                    == "/partner/videoAdvertisingOptions/vid_abc123?onBehalfOfContentOwner=OWNER_123"
            {
                let ads_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(ads_json["autoGeneratedBreaks"], false);
                assert!(ads_json.get("adFormats").is_none());
                assert_eq!(ads_json["adBreaks"][0]["position"], "midroll");
                assert_eq!(ads_json["adBreaks"][0]["midrollSeconds"], 120);
                assert_eq!(ads_json["adBreaks"][1]["midrollSeconds"], 360);
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#.to_string(),
                };
            }
            if req.method == "GET"
                && req.target
                    == "/api/videos?part=status&id=vid_abc123&onBehalfOfContentOwner=OWNER_123"
            {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"items":[{"id":"vid_abc123","status":{"privacyStatus":"private","containsSyntheticMedia":true,"embeddable":true,"selfDeclaredMadeForKids":false,"publishAt":"2027-01-01T00:00:00Z","uploadStatus":"processed","madeForKids":false}}]}"#.to_string(),
                };
            }
            if req.method == "PUT"
                && req.target == "/api/videos?part=status&onBehalfOfContentOwner=OWNER_123"
            {
                let vis_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(vis_json["id"], "vid_abc123");
                assert_eq!(vis_json["status"]["privacyStatus"], "public");
                assert_eq!(vis_json["status"]["containsSyntheticMedia"], true);
                assert_eq!(vis_json["status"]["embeddable"], true);
                assert_eq!(vis_json["status"]["selfDeclaredMadeForKids"], false);
                // Read-only and private-only fields must be stripped
                assert!(vis_json["status"].get("publishAt").is_none());
                assert!(vis_json["status"].get("uploadStatus").is_none());
                assert!(vis_json["status"].get("madeForKids").is_none());
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"id":"vid_abc123"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);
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
                Checkpoint::Unconfirmed,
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
                    let mut dropped = dropped_for_handler.lock().unwrap();
                    if !*dropped {
                        *dropped = true;
                        return MockAction::DropConnection;
                    }
                }
                if cr.starts_with("bytes */") {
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
                assert_eq!(req.body.len(), CHUNK_GRANULARITY - 36);
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"id":"vid_resumed","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                        .to_string(),
                };
            }
            if req.method == "PATCH" && req.target == "/partner/videoAdvertisingOptions/vid_resumed"
            {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"id":"vid_resumed"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);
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
                    body: r#"{"id":"vid_partial","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                        .to_string(),
                };
            }
            if req.method == "POST" && req.target.starts_with("/upload/thumbnails/set") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"items":[]}"#.to_string(),
                };
            }
            if req.method == "PATCH" && req.target.starts_with("/partner/videoAdvertisingOptions/")
            {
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
                    body: r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#.to_string(),
                };
            }
            if req.method == "GET" && req.target.starts_with("/api/videos") {
                if req.target.contains("part=snippet") {
                    return MockAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![],
                        body: r#"{"items":[{"id":"vid_partial","snippet":{"channelId":"UC_TEST_CHANNEL"}}]}"#
                            .to_string(),
                    };
                }
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body:
                        r#"{"items":[{"id":"vid_partial","status":{"privacyStatus":"private"}}]}"#
                            .to_string(),
                };
            }
            if req.method == "PUT" && req.target.starts_with("/api/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"id":"vid_partial"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url);

        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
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

        *fail_ads.lock().unwrap() = false;
        let req_count_before = server.requests().len();
        let retry_outcome = yt.run(&submit, partial_cp, &mut RecordingHooks::new());
        assert_eq!(
            retry_outcome,
            Outcome::Complete {
                video_id: "vid_partial".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_partial/edit".to_string(),
                ads_skipped: false,
            }
        );
        let new_reqs = &server.requests()[req_count_before..];
        assert_eq!(new_reqs.len(), 4);
        assert_eq!(new_reqs[0].method, "GET");
        assert!(new_reqs[0].target.contains("part=snippet"));
        assert_eq!(new_reqs[1].method, "PATCH");
        assert_eq!(new_reqs[2].method, "GET");
        assert!(new_reqs[2].target.contains("part=status"));
        assert_eq!(new_reqs[3].method, "PUT");
    }

    #[test]
    fn conservative_creation_classification_and_unconfirmed_retry_refusal() {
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
                    headers: vec![(
                        "Location".to_string(),
                        format!("{base}/upload/s3?upload_id=SECRET_ID"),
                    )],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target.starts_with("/upload/s3") {
                return MockAction::DropConnection;
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url);

        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        match outcome {
            Outcome::Failed { checkpoint, error } => {
                assert_eq!(checkpoint, Checkpoint::Unconfirmed);
                assert!(
                    !error.contains("SECRET_ID"),
                    "error must redact URL query params: {error}"
                );
            }
            other => panic!("expected Failed(Unconfirmed), got {other:?}"),
        }

        let retry_outcome = yt.run(&submit, Checkpoint::Unconfirmed, &mut RecordingHooks::new());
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
                    body:
                        r#"{"id":"vid_cancelled_after","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                            .to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);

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

        // Checkpoints: [Unconfirmed, Video { .. }] -> cancel at 2 checkpoints
        let mut cancel_post_hooks = RecordingHooks::new();
        cancel_post_hooks.cancel_after_checkpoints = Some(2);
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

    #[test]
    fn ads_permission_denied_skips_while_401_and_quota_yield_partial() {
        let video_path = write_temp_file("ads.mp4", b"small-video");
        let mut submit = sample_submit(video_path, None);
        submit.ad_timestamps.clear();
        submit.visibility = Visibility::Unlisted;
        submit.content_owner = None;

        let ad_mode = Arc::new(Mutex::new("forbidden_permission"));
        let ad_mode_handler = Arc::clone(&ad_mode);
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
                    body: r#"{"id":"vid_ads","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                        .to_string(),
                };
            }
            if req.method == "PATCH" && req.target == "/partner/videoAdvertisingOptions/vid_ads" {
                let ads_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(ads_json["autoGeneratedBreaks"], true);
                assert!(ads_json.get("adBreaks").is_none());
                assert!(ads_json.get("adFormats").is_none());

                return match *ad_mode_handler.lock().unwrap() {
                    "forbidden_permission" => MockAction::Respond {
                        status: 403,
                        reason: "Forbidden",
                        headers: vec![],
                        body: r#"{"error":{"code":403,"errors":[{"reason":"insufficientPermissions"}]}}"#.to_string(),
                    },
                    "forbidden_quota" => MockAction::Respond {
                        status: 403,
                        reason: "Forbidden",
                        headers: vec![],
                        body: r#"{"error":{"code":403,"errors":[{"reason":"quotaExceeded"}]}}"#.to_string(),
                    },
                    "unauthorized" => MockAction::Respond {
                        status: 401,
                        reason: "Unauthorized",
                        headers: vec![],
                        body: r#"{"error":{"code":401,"errors":[{"reason":"authError"}]}}"#.to_string(),
                    },
                    _ => unreachable!(),
                };
            }
            if req.method == "GET" && req.target == "/api/videos?part=status&id=vid_ads" {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"items":[{"id":"vid_ads","status":{"privacyStatus":"private"}}]}"#
                        .to_string(),
                };
            }
            if req.method == "PUT" && req.target == "/api/videos?part=status" {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"id":"vid_ads"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url);

        let ok_outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert_eq!(
            ok_outcome,
            Outcome::Complete {
                video_id: "vid_ads".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_ads/edit".to_string(),
                ads_skipped: true,
            }
        );

        *ad_mode.lock().unwrap() = "forbidden_quota";
        let quota_outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert!(matches!(
            quota_outcome,
            Outcome::Partial {
                checkpoint: Checkpoint::Video {
                    next_stage: Stage::Ads,
                    ads_skipped: false,
                    ..
                },
                ..
            }
        ));

        *ad_mode.lock().unwrap() = "unauthorized";
        let auth_outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert!(matches!(
            auth_outcome,
            Outcome::Partial {
                checkpoint: Checkpoint::Video {
                    next_stage: Stage::Ads,
                    ads_skipped: false,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn security_rejects_unsafe_bases_and_untrusted_locations() {
        let video_path = write_temp_file("sec.mp4", b"sec-video");
        let submit = sample_submit(video_path, None);

        // 1. Non-HTTPS non-loopback base URL rejected before any auth/request
        let evil_server = MockServer::start(Arc::new(|_req, _idx| MockAction::Respond {
            status: 200,
            reason: "OK",
            headers: vec![],
            body: r#"{"id":"should_not_happen"}"#.to_string(),
        }));

        let non_https_yt = YouTube::with_base_urls(
            "secret-token",
            "http://example.com/upload",
            "https://www.googleapis.com/youtube/v3",
            "https://www.googleapis.com/youtube/partner/v1",
        );
        let outcome = non_https_yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::NoVideo,
                ..
            }
        ));

        // 2. Userinfo in base URL rejected
        let userinfo_yt = YouTube::with_base_urls(
            "secret-token",
            "https://user:pass@www.googleapis.com/upload",
            "https://www.googleapis.com/youtube/v3",
            "https://www.googleapis.com/youtube/partner/v1",
        );
        assert!(matches!(
            userinfo_yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new()),
            Outcome::Failed {
                checkpoint: Checkpoint::NoVideo,
                ..
            }
        ));

        // 3. Untrusted Location origin never receives auth
        let evil_url = evil_server.base_url.clone();
        let server = MockServer::start(Arc::new(move |req, _idx| {
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{evil_url}/upload/steal"))],
                    body: String::new(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        let yt = test_client(&server.base_url);
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::NoVideo,
                ..
            }
        ));
        assert!(evil_server.requests().is_empty());
    }

    #[test]
    fn channel_mismatch_preserves_video_id_without_postprocessing() {
        let video_path = write_temp_file("chan.mp4", b"video");
        let thumb_path = write_temp_file("chan.jpg", b"jpg");
        let submit = sample_submit(video_path, Some(thumb_path));

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_chan"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_chan" {
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![],
                    body: r#"{"id":"vid_wrong_chan","snippet":{"channelId":"UC_OTHER"}}"#
                        .to_string(),
                };
            }
            panic!(
                "postprocessing must not run on channel mismatch: {} {}",
                req.method, req.target
            );
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url);
        let mut hooks = RecordingHooks::new();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);

        let blocked_cp = match outcome {
            Outcome::Blocked {
                video_id,
                studio_url,
                checkpoint,
                error,
            } => {
                assert_eq!(video_id, "vid_wrong_chan");
                assert_eq!(
                    studio_url,
                    "https://studio.youtube.com/video/vid_wrong_chan/edit"
                );
                assert!(error.contains("UC_OTHER"));
                assert!(matches!(
                    checkpoint,
                    Checkpoint::Blocked {
                        ref video_id,
                        ref expected_channel_id,
                        ref actual_channel_id,
                        ..
                    } if video_id == "vid_wrong_chan"
                        && expected_channel_id == "UC_TEST_CHANNEL"
                        && actual_channel_id == "UC_OTHER"
                ));
                checkpoint
            }
            other => panic!("expected Blocked, got {other:?}"),
        };
        assert_eq!(hooks.checkpoints.last(), Some(&blocked_cp));

        let req_count = server.requests().len();
        let retry_outcome = yt.run(&submit, blocked_cp.clone(), &mut RecordingHooks::new());
        assert!(matches!(
            retry_outcome,
            Outcome::Blocked {
                ref video_id,
                checkpoint: ref cp,
                ..
            } if video_id == "vid_wrong_chan" && *cp == blocked_cp
        ));
        assert_eq!(server.requests().len(), req_count);
    }

    #[test]
    fn rejects_malformed_range_headers_and_never_downgrades_unconfirmed() {
        let video_bytes = vec![1u8; CHUNK_GRANULARITY + 10];
        let video_path = write_temp_file("bad_range.mp4", &video_bytes);
        let submit = sample_submit(video_path, None);

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_range"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_range" {
                return MockAction::Respond {
                    status: 308,
                    reason: "Resume Incomplete",
                    headers: vec![("Range".to_string(), "bytes=10-100".to_string())],
                    body: String::new(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::NoVideo,
                ..
            }
        ));
    }

    #[test]
    fn durable_final_chunk_408_reconciles_and_visibility_rejects_empty_or_mismatched() {
        let video_path = write_temp_file("final_408.mp4", b"final-bytes");
        let submit = sample_submit(video_path, None);

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_408"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_408" {
                let cr = req.headers.get("content-range").unwrap();
                if cr.starts_with("bytes */") {
                    return MockAction::Respond {
                        status: 201,
                        reason: "Created",
                        headers: vec![],
                        body: r#"{"id":"vid_408_ok","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                            .to_string(),
                    };
                }
                return MockAction::Respond {
                    status: 408,
                    reason: "Request Timeout",
                    headers: vec![],
                    body: String::new(),
                };
            }
            if req.method == "PATCH" && req.target.starts_with("/partner/videoAdvertisingOptions/")
            {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#.to_string(),
                };
            }
            if req.method == "GET" && req.target.starts_with("/api/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"items":[{"id":"vid_408_ok","status":{"privacyStatus":"private"}}]}"#
                        .to_string(),
                };
            }
            if req.method == "PUT" && req.target.starts_with("/api/videos") {
                // Empty 200 OK body must be rejected for visibility update
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: String::new(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();

        let yt = test_client(&server.base_url);
        let mut hooks = RecordingHooks::new();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);

        assert_eq!(hooks.checkpoints[0], Checkpoint::Unconfirmed);
        assert!(matches!(
            outcome,
            Outcome::Partial {
                ref video_id,
                checkpoint: Checkpoint::Video {
                    next_stage: Stage::Visibility,
                    ads_skipped: false,
                    ..
                },
                ..
            } if video_id == "vid_408_ok"
        ));
    }

    #[test]
    fn thumbnail_rejects_oversized_empty_and_unsupported_formats() {
        let video_path = write_temp_file("vid_thumb.mp4", b"video");
        let empty_thumb = write_temp_file("empty.png", b"");
        let gif_thumb = write_temp_file("anim.gif", b"GIF89a");
        let big_thumb = write_temp_file("big.png", &vec![0u8; (MAX_THUMBNAIL_BYTES as usize) + 1]);

        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder_for_handler = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder_for_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_t"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_t" {
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![],
                    body: r#"{"id":"vid_thumb_fail","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                        .to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url);

        for thumb in [empty_thumb, gif_thumb, big_thumb] {
            let submit = sample_submit(video_path.clone(), Some(thumb));
            let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
            assert!(matches!(
                outcome,
                Outcome::Partial {
                    ref video_id,
                    checkpoint: Checkpoint::Video {
                        next_stage: Stage::Thumbnail,
                        ..
                    },
                    ..
                } if video_id == "vid_thumb_fail"
            ));
        }
    }

    #[test]
    fn post_response_persistence_failure_preserves_id_and_never_claims_no_video() {
        let two_chunk_bytes = vec![3u8; CHUNK_GRANULARITY + 10];
        let two_chunk_total = two_chunk_bytes.len() as u64;
        let two_chunk_path = write_temp_file("persist_fail_2chunk.mp4", &two_chunk_bytes);
        let one_chunk_path = write_temp_file("persist_fail_1chunk.mp4", b"tiny");

        let mode = Arc::new(Mutex::new("early_201_valid"));
        let mode_handler = Arc::clone(&mode);
        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_pf"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_pf" {
                let cr = req.headers.get("content-range").unwrap();
                return match *mode_handler.lock().unwrap() {
                    "early_201_valid" => MockAction::Respond {
                        status: 201,
                        reason: "Created",
                        headers: vec![],
                        body: r#"{"id":"vid_post_fail","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                            .to_string(),
                    },
                    "early_201_bad_json" => MockAction::Respond {
                        status: 201,
                        reason: "Created",
                        headers: vec![],
                        body: "{not-json".to_string(),
                    },
                    "chunk_308_total" => MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![(
                            "Range".to_string(),
                            format!("bytes=0-{}", two_chunk_total - 1),
                        )],
                        body: String::new(),
                    },
                    "probe_308_total" => {
                        if cr.starts_with("bytes */") {
                            MockAction::Respond {
                                status: 308,
                                reason: "Resume Incomplete",
                                headers: vec![(
                                    "Range".to_string(),
                                    format!("bytes=0-{}", two_chunk_total - 1),
                                )],
                                body: String::new(),
                            }
                        } else {
                            MockAction::Respond {
                                status: 500,
                                reason: "Internal Server Error",
                                headers: vec![],
                                body: String::new(),
                            }
                        }
                    }
                    "unexpected_put" => {
                        panic!("final chunk must not be transmitted without durable checkpoint")
                    }
                    _ => unreachable!(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);

        // 1. Valid 201 JSON on non-final chunk survives checkpoint storage failure.
        let mut hooks = RecordingHooks::new();
        hooks.fail_checkpoints_from = Some(0);
        let outcome = yt.run(
            &sample_submit(two_chunk_path.clone(), None),
            Checkpoint::NoVideo,
            &mut hooks,
        );
        assert!(matches!(
            outcome,
            Outcome::Partial {
                ref video_id,
                ref studio_url,
                checkpoint: Checkpoint::Video {
                    video_id: ref cp_vid,
                    next_stage: Stage::Ads,
                    ads_skipped: false,
                },
                ref error,
            } if video_id == "vid_post_fail"
                && cp_vid == "vid_post_fail"
                && studio_url == "https://studio.youtube.com/video/vid_post_fail/edit"
                && error.contains("failed to persist checkpoint")
        ));

        // 2. Malformed 201 JSON + checkpoint storage failure never claims NoVideo.
        *mode.lock().unwrap() = "early_201_bad_json";
        let mut hooks = RecordingHooks::new();
        hooks.fail_checkpoints_from = Some(0);
        let outcome = yt.run(
            &sample_submit(two_chunk_path.clone(), None),
            Checkpoint::NoVideo,
            &mut hooks,
        );
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::Unconfirmed,
                ref error,
            } if error.contains("failed to parse upload completion JSON")
                && error.contains("failed to persist Unconfirmed checkpoint")
        ));

        // 3. 308 at total_bytes + checkpoint storage failure returns Unconfirmed and stops probing.
        *mode.lock().unwrap() = "chunk_308_total";
        let reqs_before = server.requests().len();
        let mut hooks = RecordingHooks::new();
        hooks.fail_checkpoints_from = Some(0);
        let outcome = yt.run(
            &sample_submit(two_chunk_path.clone(), None),
            Checkpoint::NoVideo,
            &mut hooks,
        );
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::Unconfirmed,
                ..
            }
        ));
        assert_eq!(server.requests().len() - reqs_before, 2);

        // 4. Probe 308 at total_bytes + checkpoint storage failure returns Unconfirmed.
        *mode.lock().unwrap() = "probe_308_total";
        let mut hooks = RecordingHooks::new();
        hooks.fail_checkpoints_from = Some(0);
        let outcome = yt.run(
            &sample_submit(two_chunk_path, None),
            Checkpoint::NoVideo,
            &mut hooks,
        );
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::Unconfirmed,
                ..
            }
        ));

        // 5. Pre-send final-chunk storage failure prevents PUT transmission and returns NoVideo.
        *mode.lock().unwrap() = "unexpected_put";
        let reqs_before = server.requests().len();
        let mut hooks = RecordingHooks::new();
        hooks.fail_checkpoints_from = Some(0);
        let outcome = yt.run(
            &sample_submit(one_chunk_path, None),
            Checkpoint::NoVideo,
            &mut hooks,
        );
        assert!(matches!(
            outcome,
            Outcome::Failed {
                checkpoint: Checkpoint::NoVideo,
                ..
            }
        ));
        assert_eq!(server.requests().len() - reqs_before, 1);
    }

    #[test]
    fn monotonic_unconfirmed_never_downgrades_after_final_chunk_attempt() {
        let video_bytes = vec![5u8; CHUNK_GRANULARITY + 200];
        let video_path = write_temp_file("monotonic.mp4", &video_bytes);
        let submit = sample_submit(video_path, None);

        let mode = Arc::new(Mutex::new("malformed_range"));
        let mode_handler = Arc::clone(&mode);
        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_mono"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_mono" {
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
                if cr.starts_with(&format!("bytes {CHUNK_GRANULARITY}-")) {
                    return MockAction::Respond {
                        status: 500,
                        reason: "Internal Server Error",
                        headers: vec![],
                        body: String::new(),
                    };
                }
                if cr.starts_with("bytes */") {
                    return MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![("Range".to_string(), "bytes=0-99".to_string())],
                        body: String::new(),
                    };
                }
                if cr.starts_with("bytes 100-") {
                    return match *mode_handler.lock().unwrap() {
                        "malformed_range" => MockAction::Respond {
                            status: 308,
                            reason: "Resume Incomplete",
                            headers: vec![("Range".to_string(), "bytes=10-20".to_string())],
                            body: String::new(),
                        },
                        "bad_request" => MockAction::Respond {
                            status: 400,
                            reason: "Bad Request",
                            headers: vec![],
                            body: "bad chunk".to_string(),
                        },
                        _ => panic!("unexpected PUT after rollback: {cr}"),
                    };
                }
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);

        for failure_mode in ["malformed_range", "bad_request"] {
            *mode.lock().unwrap() = failure_mode;
            let mut hooks = RecordingHooks::new();
            let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);
            assert!(
                matches!(
                    outcome,
                    Outcome::Failed {
                        checkpoint: Checkpoint::Unconfirmed,
                        ..
                    }
                ),
                "expected Unconfirmed on {failure_mode}, got {outcome:?}"
            );
        }

        // Cancellation on non-final chunk after final-chunk ambiguity + rollback preserves Unconfirmed.
        *mode.lock().unwrap() = "cancel";
        let mut cancel_hooks = RecordingHooks::new();
        cancel_hooks.cancel_on_call = Some(4);
        let cancel_outcome = yt.run(&submit, Checkpoint::NoVideo, &mut cancel_hooks);
        assert_eq!(
            cancel_outcome,
            Outcome::Cancelled {
                checkpoint: Checkpoint::Unconfirmed,
                video_id: None,
                studio_url: None,
            }
        );
    }

    #[test]
    fn wrong_channel_resumption_and_storage_failure_and_list_id_mismatch() {
        let video_path = write_temp_file("wrong_chan_all.mp4", b"video");
        let thumb_path = write_temp_file("wrong_chan_all.jpg", b"jpg");
        let submit = sample_submit(video_path, Some(thumb_path));

        let scenario = Arc::new(Mutex::new("insert_mismatch"));
        let scenario_handler = Arc::clone(&scenario);
        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_wc"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_wc" {
                let body = match *scenario_handler.lock().unwrap() {
                    "insert_mismatch" => {
                        r#"{"id":"vid_mismatch_fail_cp","snippet":{"channelId":"UC_OTHER"}}"#
                    }
                    "insert_no_snippet" => r#"{"id":"vid_no_snip"}"#,
                    _ => unreachable!(),
                };
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![],
                    body: body.to_string(),
                };
            }
            if req.method == "GET" && req.target.starts_with("/api/videos") {
                let mode = *scenario_handler.lock().unwrap();
                if mode == "list_id_mismatch_snippet"
                    || (mode == "list_id_mismatch_status" && req.target.contains("part=status"))
                {
                    return MockAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![],
                        body: r#"{"items":[{"id":"vid_WRONG_ID","snippet":{"channelId":"UC_TEST_CHANNEL"},"status":{"privacyStatus":"private"}}]}"#
                            .to_string(),
                    };
                }
                if mode == "list_id_mismatch_status" && req.target.contains("part=snippet") {
                    return MockAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![],
                        body: r#"{"items":[{"id":"vid_vis_id_check","snippet":{"channelId":"UC_TEST_CHANNEL"}}]}"#
                            .to_string(),
                    };
                }
                if mode == "insert_no_snippet" {
                    return MockAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![],
                        body:
                            r#"{"items":[{"id":"vid_no_snip","snippet":{"channelId":"UC_OTHER"}}]}"#
                                .to_string(),
                    };
                }
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"items":[{"id":"vid_wrong_resume","snippet":{"channelId":"UC_OTHER"}}]}"#
                        .to_string(),
                };
            }
            panic!(
                "forbidden postprocessing request on wrong channel or id mismatch: {} {}",
                req.method, req.target
            );
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url);

        // A. Wrong channel at insert + checkpoint storage error still preserves Blocked & mismatch details.
        let mut hooks = RecordingHooks::new();
        hooks.fail_checkpoints_from = Some(1);
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut hooks);
        let blocked_cp = match outcome {
            Outcome::Blocked {
                video_id,
                studio_url,
                checkpoint,
                error,
            } => {
                assert_eq!(video_id, "vid_mismatch_fail_cp");
                assert_eq!(
                    studio_url,
                    "https://studio.youtube.com/video/vid_mismatch_fail_cp/edit"
                );
                assert!(error.contains("UC_OTHER"));
                assert!(error.contains("failed to persist Blocked checkpoint"));
                checkpoint
            }
            other => panic!("expected Blocked, got {other:?}"),
        };

        // Retrying Checkpoint::Blocked makes 0 HTTP calls even with invalid base URLs.
        let reqs_before = server.requests().len();
        let bad_base_yt = YouTube::with_base_urls(
            "tok",
            "http://example.com/upload",
            "http://example.com/api",
            "http://example.com/partner",
        );
        let retry_blocked =
            bad_base_yt.run(&submit, blocked_cp.clone(), &mut RecordingHooks::new());
        assert!(matches!(
            retry_blocked,
            Outcome::Blocked {
                ref video_id,
                checkpoint: ref cp,
                ..
            } if video_id == "vid_mismatch_fail_cp" && *cp == blocked_cp
        ));
        assert_eq!(server.requests().len(), reqs_before);

        // B. Pre-existing Checkpoint::Video at every stage verifies channel first and blocks.
        *scenario.lock().unwrap() = "resume_wrong_channel";
        for stage in [Stage::Thumbnail, Stage::Ads, Stage::Visibility] {
            let mut hooks = RecordingHooks::new();
            let reqs_before = server.requests().len();
            let cp = Checkpoint::Video {
                video_id: "vid_wrong_resume".to_string(),
                next_stage: stage,
                ads_skipped: false,
            };
            let outcome = yt.run(&submit, cp, &mut hooks);
            assert!(matches!(
                outcome,
                Outcome::Blocked {
                    ref video_id,
                    checkpoint: Checkpoint::Blocked {
                        actual_channel_id: ref actual,
                        ..
                    },
                    ..
                } if video_id == "vid_wrong_resume" && actual == "UC_OTHER"
            ));
            assert_eq!(server.requests().len() - reqs_before, 1);
            assert_eq!(hooks.checkpoints.len(), 1);
        }

        // C. Insert response omitting snippet.channelId verifies via videos.list and blocks.
        *scenario.lock().unwrap() = "insert_no_snippet";
        let reqs_before = server.requests().len();
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert!(matches!(
            outcome,
            Outcome::Blocked {
                ref video_id,
                checkpoint: Checkpoint::Blocked {
                    actual_channel_id: ref actual,
                    ..
                },
                ..
            } if video_id == "vid_no_snip" && actual == "UC_OTHER"
        ));
        assert_eq!(server.requests().len() - reqs_before, 3);

        // D. Invalid base URL on pre-existing Checkpoint::Video preserves video_id/studio_url.
        let invalid_base_resume = bad_base_yt.run(
            &submit,
            Checkpoint::Video {
                video_id: "vid_keep".to_string(),
                next_stage: Stage::Ads,
                ads_skipped: false,
            },
            &mut RecordingHooks::new(),
        );
        assert!(matches!(
            invalid_base_resume,
            Outcome::Partial {
                ref video_id,
                ref studio_url,
                checkpoint: Checkpoint::Video {
                    next_stage: Stage::Ads,
                    ..
                },
                ..
            } if video_id == "vid_keep"
                && studio_url == "https://studio.youtube.com/video/vid_keep/edit"
        ));

        // E. videos.list returning mismatched item id rejects both snippet check and status check.
        *scenario.lock().unwrap() = "list_id_mismatch_snippet";
        let outcome = yt.run(
            &submit,
            Checkpoint::Video {
                video_id: "vid_expected".to_string(),
                next_stage: Stage::Thumbnail,
                ads_skipped: false,
            },
            &mut RecordingHooks::new(),
        );
        assert!(matches!(
            outcome,
            Outcome::Partial {
                ref video_id,
                ref error,
                ..
            } if video_id == "vid_expected" && error.contains("mismatched video id")
        ));

        *scenario.lock().unwrap() = "list_id_mismatch_status";
        let outcome = yt.run(
            &submit,
            Checkpoint::Video {
                video_id: "vid_vis_id_check".to_string(),
                next_stage: Stage::Visibility,
                ads_skipped: false,
            },
            &mut RecordingHooks::new(),
        );
        assert!(matches!(
            outcome,
            Outcome::Partial {
                ref video_id,
                ref error,
                ..
            } if video_id == "vid_vis_id_check" && error.contains("mismatched video id")
        ));
    }

    #[test]
    fn final_201_resource_location_and_relative_session_continuation() {
        let video_bytes = vec![11u8; 2 * CHUNK_GRANULARITY + 10];
        let video_path = write_temp_file("rel_cont.mp4", &video_bytes);
        let mut submit = sample_submit(video_path, None);
        submit.visibility = Visibility::Private;
        submit.ad_timestamps.clear();
        submit.content_owner = None;

        let dropped_once = Arc::new(Mutex::new(false));
        let dropped_handler = Arc::clone(&dropped_once);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![(
                        "Location".to_string(),
                        "/upload/sessions/dir1/sess_a".to_string(),
                    )],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/sessions/dir1/sess_a" {
                return MockAction::Respond {
                    status: 308,
                    reason: "Resume Incomplete",
                    headers: vec![
                        (
                            "Range".to_string(),
                            format!("bytes=0-{}", CHUNK_GRANULARITY - 1),
                        ),
                        ("Location".to_string(), "sess_b".to_string()),
                    ],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/sessions/dir1/sess_b" {
                let cr = req.headers.get("content-range").unwrap();
                if cr.starts_with("bytes */") {
                    return MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![
                            ("Range".to_string(), format!("bytes=0-{CHUNK_GRANULARITY}")),
                            ("Location".to_string(), "?upload_id=sess_c".to_string()),
                        ],
                        body: String::new(),
                    };
                }
                let mut dropped = dropped_handler.lock().unwrap();
                assert!(!*dropped, "sess_b should only fail once before switching");
                *dropped = true;
                return MockAction::DropConnection;
            }
            if req.method == "PUT" && req.target == "/upload/sessions/dir1/sess_b?upload_id=sess_c"
            {
                let cr = req.headers.get("content-range").unwrap();
                if cr.starts_with(&format!("bytes {}-", CHUNK_GRANULARITY + 1)) {
                    return MockAction::Respond {
                        status: 308,
                        reason: "Resume Incomplete",
                        headers: vec![(
                            "Range".to_string(),
                            format!("bytes=0-{}", 2 * CHUNK_GRANULARITY),
                        )],
                        body: String::new(),
                    };
                }
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![(
                        "Location".to_string(),
                        "https://www.googleapis.com/youtube/v3/videos/vid_final_loc".to_string(),
                    )],
                    body: r#"{"id":"vid_final_loc","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                        .to_string(),
                };
            }
            if req.method == "PATCH"
                && req.target == "/partner/videoAdvertisingOptions/vid_final_loc"
            {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);
        let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
        assert_eq!(
            outcome,
            Outcome::Complete {
                video_id: "vid_final_loc".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_final_loc/edit".to_string(),
                ads_skipped: false,
            }
        );

        // Probe returning 201 Created with external resource Location also succeeds.
        let small_path = write_temp_file("probe_201_loc.mp4", b"small-probe");
        let mut small_submit = sample_submit(small_path, None);
        small_submit.visibility = Visibility::Private;
        small_submit.ad_timestamps.clear();
        small_submit.content_owner = None;

        let probe_server = MockServer::start(Arc::new(|req, _idx| {
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), "/upload/s_probe".to_string())],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_probe" {
                let cr = req.headers.get("content-range").unwrap();
                if cr.starts_with("bytes */") {
                    return MockAction::Respond {
                        status: 201,
                        reason: "Created",
                        headers: vec![(
                            "Location".to_string(),
                            "https://youtu.be/vid_probe_loc".to_string(),
                        )],
                        body: r#"{"id":"vid_probe_loc","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                            .to_string(),
                    };
                }
                return MockAction::DropConnection;
            }
            if req.method == "PATCH"
                && req.target == "/partner/videoAdvertisingOptions/vid_probe_loc"
            {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        let probe_yt = test_client(&probe_server.base_url);
        let probe_outcome = probe_yt.run(
            &small_submit,
            Checkpoint::NoVideo,
            &mut RecordingHooks::new(),
        );
        assert_eq!(
            probe_outcome,
            Outcome::Complete {
                video_id: "vid_probe_loc".to_string(),
                studio_url: "https://studio.youtube.com/video/vid_probe_loc/edit".to_string(),
                ads_skipped: false,
            }
        );
    }

    #[test]
    fn security_rejects_base_query_fragment_and_untrusted_continuation_host_or_path() {
        let video_bytes = vec![2u8; CHUNK_GRANULARITY + 10];
        let video_path = write_temp_file("sec_url.mp4", &video_bytes);
        let submit = sample_submit(video_path, None);

        // 1. Reject query or fragment in any base URL before sending requests.
        let invalid_bases = [
            (
                "https://www.googleapis.com/upload/youtube/v3?k=1",
                "https://www.googleapis.com/youtube/v3",
                "https://www.googleapis.com/youtube/partner/v1",
            ),
            (
                "https://www.googleapis.com/upload/youtube/v3#",
                "https://www.googleapis.com/youtube/v3",
                "https://www.googleapis.com/youtube/partner/v1",
            ),
            (
                "https://www.googleapis.com/upload/youtube/v3",
                "https://www.googleapis.com/youtube/v3?part=status",
                "https://www.googleapis.com/youtube/partner/v1",
            ),
            (
                "https://www.googleapis.com/upload/youtube/v3",
                "https://www.googleapis.com/youtube/v3#frag",
                "https://www.googleapis.com/youtube/partner/v1",
            ),
            (
                "https://www.googleapis.com/upload/youtube/v3",
                "https://www.googleapis.com/youtube/v3",
                "https://www.googleapis.com/youtube/partner/v1?",
            ),
            (
                "https://www.googleapis.com/upload/youtube/v3",
                "https://www.googleapis.com/youtube/v3",
                "https://www.googleapis.com/youtube/partner/v1#f",
            ),
        ];
        for (up, api, partner) in invalid_bases {
            let yt = YouTube::with_base_urls("secret-token", up, api, partner);
            let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
            assert!(matches!(
                outcome,
                Outcome::Failed {
                    checkpoint: Checkpoint::NoVideo,
                    ..
                }
            ));
        }

        // 2. Reject path prefix bypasses, cross-host/port, and userinfo on init & 308 continuations.
        let evil_server = MockServer::start(Arc::new(|_req, _idx| MockAction::Respond {
            status: 200,
            reason: "OK",
            headers: vec![],
            body: String::new(),
        }));
        let evil_url = Url::parse(&evil_server.base_url).unwrap();
        let evil_host_port = format!(
            "{}:{}",
            evil_url.host_str().unwrap(),
            evil_url.port().unwrap()
        );

        let bad_location = Arc::new(Mutex::new(String::new()));
        let bad_loc_handler = Arc::clone(&bad_location);
        let phase = Arc::new(Mutex::new("init"));
        let phase_handler = Arc::clone(&phase);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let current_phase = *phase_handler.lock().unwrap();
            let loc = bad_loc_handler.lock().unwrap().clone();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                if current_phase == "init" {
                    return MockAction::Respond {
                        status: 200,
                        reason: "OK",
                        headers: vec![("Location".to_string(), loc)],
                        body: String::new(),
                    };
                }
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), "/upload/sessions/s1".to_string())],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/sessions/s1" {
                return MockAction::Respond {
                    status: 308,
                    reason: "Resume Incomplete",
                    headers: vec![("Location".to_string(), loc)],
                    body: String::new(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        let ok_url = Url::parse(&server.base_url).unwrap();
        let ok_host_port = format!("{}:{}", ok_url.host_str().unwrap(), ok_url.port().unwrap());
        let yt = test_client(&server.base_url).with_chunk_size(CHUNK_GRANULARITY);

        let bad_locations = [
            "/upload-evil/s".to_string(),
            "/upload2/s".to_string(),
            "../../upload-evil/s".to_string(),
            format!("//{evil_host_port}/upload/s"),
            format!("{}/upload/s", evil_server.base_url),
            format!("http://user:pass@{ok_host_port}/upload/s"),
        ];

        for check_phase in ["init", "continuation"] {
            *phase.lock().unwrap() = check_phase;
            for loc in &bad_locations {
                *bad_location.lock().unwrap() = loc.clone();
                let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
                assert!(
                    matches!(
                        outcome,
                        Outcome::Failed {
                            checkpoint: Checkpoint::NoVideo,
                            ..
                        }
                    ),
                    "expected failure for {check_phase} Location `{loc}`, got {outcome:?}"
                );
            }
        }
        assert!(evil_server.requests().is_empty());
    }

    #[test]
    fn visibility_preserves_contains_synthetic_media_false_and_true() {
        let video_path = write_temp_file("synth.mp4", b"video");
        let mut submit = sample_submit(video_path, None);
        submit.visibility = Visibility::Unlisted;
        submit.ad_timestamps.clear();
        submit.content_owner = None;

        let synth_val = Arc::new(Mutex::new(false));
        let synth_handler = Arc::clone(&synth_val);
        let server_url_holder = Arc::new(Mutex::new(String::new()));
        let url_holder = Arc::clone(&server_url_holder);

        let server = MockServer::start(Arc::new(move |req, _idx| {
            let base = url_holder.lock().unwrap().clone();
            let expected_synth = *synth_handler.lock().unwrap();
            if req.method == "POST" && req.target.starts_with("/upload/videos") {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![("Location".to_string(), format!("{base}/upload/s_syn"))],
                    body: String::new(),
                };
            }
            if req.method == "PUT" && req.target == "/upload/s_syn" {
                return MockAction::Respond {
                    status: 201,
                    reason: "Created",
                    headers: vec![],
                    body: r#"{"id":"vid_synth","snippet":{"channelId":"UC_TEST_CHANNEL"}}"#
                        .to_string(),
                };
            }
            if req.method == "PATCH" && req.target == "/partner/videoAdvertisingOptions/vid_synth" {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#.to_string(),
                };
            }
            if req.method == "GET" && req.target == "/api/videos?part=status&id=vid_synth" {
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: format!(
                        r#"{{"items":[{{"id":"vid_synth","status":{{"privacyStatus":"private","containsSyntheticMedia":{expected_synth},"publishAt":"2027-01-01T00:00:00Z","uploadStatus":"processed","madeForKids":false}}}}]}}"#
                    ),
                };
            }
            if req.method == "PUT" && req.target == "/api/videos?part=status" {
                let vis_json: Value = serde_json::from_slice(&req.body).unwrap();
                assert_eq!(vis_json["status"]["privacyStatus"], "unlisted");
                assert_eq!(vis_json["status"]["containsSyntheticMedia"], expected_synth);
                assert!(vis_json["status"].get("publishAt").is_none());
                assert!(vis_json["status"].get("uploadStatus").is_none());
                assert!(vis_json["status"].get("madeForKids").is_none());
                return MockAction::Respond {
                    status: 200,
                    reason: "OK",
                    headers: vec![],
                    body: r#"{"id":"vid_synth"}"#.to_string(),
                };
            }
            panic!("unexpected request: {} {}", req.method, req.target);
        }));

        *server_url_holder.lock().unwrap() = server.base_url.clone();
        let yt = test_client(&server.base_url);

        for flag in [false, true] {
            *synth_val.lock().unwrap() = flag;
            let outcome = yt.run(&submit, Checkpoint::NoVideo, &mut RecordingHooks::new());
            assert_eq!(
                outcome,
                Outcome::Complete {
                    video_id: "vid_synth".to_string(),
                    studio_url: "https://studio.youtube.com/video/vid_synth/edit".to_string(),
                    ads_skipped: false,
                }
            );
        }
    }
}
