use std::collections::HashMap;
use std::env;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{self, BilibiliRateLimitLock};
use crate::bilibili::{
    BilibiliCheckpoint, BilibiliClient, BilibiliCredentials, BilibiliHooks, BilibiliOutcome,
    BilibiliSubmit, Copyright, SubmitApi, UploadLine, Visibility as BiliVisibility,
};
use crate::cli::Visibility as CliVisibility;
use crate::queue::{CreationState, Job, JobOutcome, QueueError, Result as QueueResult};

use super::{JobPayload, JobStore};

/// Bilibili-specific job configuration persisted inside `JobPayload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliJobPayload {
    pub tid: u16,
    #[serde(default)]
    pub tid_v2: Option<u32>,
    pub tags: Vec<String>,
    pub copyright: Copyright,
    #[serde(default)]
    pub dynamic: String,
    #[serde(default)]
    pub no_reprint: bool,
    #[serde(default)]
    pub dolby: bool,
    #[serde(default)]
    pub hires: bool,
    #[serde(default)]
    pub charging: Option<crate::bilibili::BilibiliCharging>,
    pub save_as_draft: bool,
    #[serde(default)]
    pub up_selection_reply: bool,
    #[serde(default)]
    pub up_close_reply: bool,
    #[serde(default)]
    pub up_close_danmu: bool,
    #[serde(default)]
    pub extra_fields: Option<HashMap<String, Value>>,
    pub chapters: Option<crate::bilibili::BilibiliChapters>,
    #[serde(default)]
    pub line: UploadLine,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub chunk_size: Option<usize>,
    #[serde(default)]
    pub submit_api: SubmitApi,
    #[serde(default)]
    pub proxy: Option<String>,
    #[serde(default)]
    pub publish_at_unix: Option<u64>,
}

fn default_limit() -> usize {
    3
}

pub fn parse_bilibili_checkpoint(value: Option<&Value>) -> Option<BilibiliCheckpoint> {
    value.and_then(|v| serde_json::from_value::<BilibiliCheckpoint>(v.clone()).ok())
}

fn map_bili_visibility(vis: CliVisibility) -> BiliVisibility {
    match vis {
        CliVisibility::Private => BiliVisibility::Private,
        CliVisibility::Unlisted => BiliVisibility::Unlisted,
        CliVisibility::Public => BiliVisibility::Public,
    }
}

fn resolve_initial_bili_checkpoint(job: &Job) -> Result<BilibiliCheckpoint, String> {
    let from_cp = parse_bilibili_checkpoint(job.checkpoint.as_ref());
    let from_res = job
        .result
        .as_ref()
        .and_then(|r| parse_bilibili_checkpoint(r.get("checkpoint")));
    let effective = from_cp.or(from_res);

    match &job.creation {
        CreationState::Unconfirmed => match effective {
            Some(cp @ BilibiliCheckpoint::Unconfirmed { .. }) => Ok(cp),
            _ => Ok(BilibiliCheckpoint::Unconfirmed {
                filename: String::new(),
                cid: 0,
                cover_url: None,
            }),
        },
        CreationState::Known(_) => Err(
            "Bilibili job already has a confirmed created archive; retry is unnecessary"
                .to_string(),
        ),
        CreationState::None => Ok(effective.unwrap_or(BilibiliCheckpoint::NoUpload)),
    }
}

pub fn prepare_bilibili_retry_checkpoint(
    source: &Job,
    next_creation: &CreationState,
    confirmed_no_video: bool,
) -> QueueResult<Option<Value>> {
    if source
        .result
        .as_ref()
        .and_then(|result| result.get("draft_id"))
        .is_some()
    {
        return Err(QueueError::InvalidInput(
            "this upload has a Bilibili draft; open the draft to review and submit it".into(),
        ));
    }
    let effective = resolve_initial_bili_checkpoint(source).map_err(QueueError::CorruptData)?;
    match next_creation {
        CreationState::Unconfirmed => Err(QueueError::UnconfirmedCreation {
            job_id: source.id.clone(),
        }),
        CreationState::Known(_) => Err(QueueError::InvalidInput(
            "Bilibili archives are created atomically on submit; retrying with --verified-video-id is not needed".to_string(),
        )),
        CreationState::None => match effective {
            BilibiliCheckpoint::Unconfirmed {
                filename,
                cid,
                cover_url,
            } => {
                if !confirmed_no_video {
                    return Err(QueueError::UnconfirmedCreation {
                        job_id: source.id.clone(),
                    });
                }
                if filename.is_empty() {
                    Ok(None)
                } else {
                    let next = BilibiliCheckpoint::VideoUploaded {
                        filename,
                        cid,
                        cover_url,
                    };
                    Ok(Some(serde_json::to_value(next)?))
                }
            }
            cp @ BilibiliCheckpoint::VideoUploaded { .. } => Ok(Some(serde_json::to_value(cp)?)),
            BilibiliCheckpoint::NoUpload => Ok(None),
        },
    }
}

struct BilibiliQueueHooks<'r, 'p, S: JobStore> {
    store: &'r S,
    mid: String,
    last_checkpoint: BilibiliCheckpoint,
    acknowledged_bytes: u64,
    total_bytes: Option<u64>,
    creation: CreationState,
    on_progress: Option<&'p mut dyn FnMut(u64, u64)>,
    rate_limit_lock: Option<BilibiliRateLimitLock>,
}

impl<'r, 'p, S: JobStore> BilibiliQueueHooks<'r, 'p, S> {
    fn new(
        store: &'r S,
        mid: String,
        initial_cp: &BilibiliCheckpoint,
        video_size_bytes: u64,
        on_progress: Option<&'p mut dyn FnMut(u64, u64)>,
    ) -> Self {
        let job = store.job();
        Self {
            store,
            mid,
            last_checkpoint: initial_cp.clone(),
            acknowledged_bytes: job.progress.acknowledged_bytes,
            total_bytes: job.progress.total_bytes.or(Some(video_size_bytes)),
            creation: job.creation.clone(),
            on_progress,
            rate_limit_lock: None,
        }
    }

    fn persist_checkpoint_value(&mut self, cp: &BilibiliCheckpoint) -> Result<(), String> {
        let val = serde_json::to_value(cp)
            .map_err(|e| format!("failed to serialize Bilibili checkpoint: {e}"))?;
        let next_creation = match cp {
            BilibiliCheckpoint::Unconfirmed { .. } => CreationState::Unconfirmed,
            BilibiliCheckpoint::NoUpload | BilibiliCheckpoint::VideoUploaded { .. } => {
                CreationState::None
            }
        };
        self.store
            .save(
                Some(val),
                self.acknowledged_bytes,
                self.total_bytes,
                next_creation.clone(),
            )
            .map_err(|e| e.to_string())?;
        if self.creation == CreationState::Unconfirmed && next_creation == CreationState::None {
            self.store
                .confirm_not_created()
                .map_err(|e| e.to_string())?;
        }
        self.last_checkpoint = cp.clone();
        if matches!(next_creation, CreationState::Unconfirmed) {
            self.creation = CreationState::Unconfirmed;
        } else if !matches!(self.creation, CreationState::Known(_)) {
            self.creation = next_creation;
        }
        Ok(())
    }

    fn persist_final_best_effort(&mut self, cp: &BilibiliCheckpoint) {
        if matches!(cp, BilibiliCheckpoint::NoUpload)
            && matches!(self.last_checkpoint, BilibiliCheckpoint::NoUpload)
        {
            return;
        }
        let _ = self.persist_checkpoint_value(cp);
    }
}

impl<S: JobStore> BilibiliHooks for BilibiliQueueHooks<'_, '_, S> {
    fn progress(&mut self, acknowledged: u64, total: u64) {
        self.acknowledged_bytes = self.acknowledged_bytes.max(acknowledged);
        self.total_bytes = Some(total);
        let cp_val = serde_json::to_value(&self.last_checkpoint).ok();
        let _ = self.store.save(
            cp_val,
            self.acknowledged_bytes,
            self.total_bytes,
            self.creation.clone(),
        );
        if let Some(cb) = self.on_progress.as_deref_mut() {
            cb(self.acknowledged_bytes, total);
        }
    }

    fn checkpoint(&mut self, checkpoint: &BilibiliCheckpoint) -> Result<(), String> {
        self.persist_checkpoint_value(checkpoint)
    }

    fn is_cancelled(&self) -> bool {
        self.store.cancel_requested().unwrap_or(false)
    }

    fn on_rate_limit(&mut self) -> Result<(), String> {
        if self.rate_limit_lock.is_some() {
            return Ok(());
        }
        let mut lock = BilibiliRateLimitLock::for_mid(&self.mid).map_err(|e| e.to_string())?;
        match lock.try_acquire() {
            Ok(true) => {
                self.rate_limit_lock = Some(lock);
                Ok(())
            }
            Ok(false) => Err(format!(
                "another upload process for Bilibili account {} is already handling rate-limit backoff (lock: {})",
                self.mid,
                lock.path().display()
            )),
            Err(e) => Err(format!("failed to acquire rate-limit lock: {e}")),
        }
    }
}

pub fn build_bilibili_client_from_env(proxy: Option<&str>) -> Result<BilibiliClient, String> {
    let member = env::var("SPOUT_BILIBILI_MEMBER_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let passport = env::var("SPOUT_BILIBILI_PASSPORT_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let api = env::var("SPOUT_BILIBILI_API_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let retry_ms = env::var("SPOUT_BILIBILI_RETRY_BASE_DELAY_MS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());

    let mut client = if member.is_some() || passport.is_some() || api.is_some() {
        BilibiliClient::with_base_urls(
            proxy,
            member.unwrap_or_else(|| crate::bilibili::DEFAULT_MEMBER_BASE_URL.to_string()),
            passport
                .unwrap_or_else(|| crate::bilibili::auth::DEFAULT_PASSPORT_BASE_URL.to_string()),
            api.unwrap_or_else(|| crate::bilibili::auth::DEFAULT_API_BASE_URL.to_string()),
        )
    } else {
        BilibiliClient::new(proxy)
    }
    .map_err(|e| e.to_string())?;

    if let Some(upos_override) = env::var("SPOUT_BILIBILI_UPOS_BASE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        client = client.with_upos_url_override(upos_override);
    }
    if let Some(ms) = retry_ms {
        client = client.with_retry_base_delay(Duration::from_millis(ms));
    }
    Ok(client)
}

pub(crate) fn execute_bilibili_job_with_store<S: JobStore>(
    store: &S,
    payload: &JobPayload,
    on_progress: Option<&mut dyn FnMut(u64, u64)>,
) -> QueueResult<JobOutcome> {
    let job = store.job();
    let Some(bili_cfg) = payload.bilibili.as_ref() else {
        return Ok(
            JobOutcome::failed("missing bilibili configuration in job payload")
                .with_creation(job.creation.clone()),
        );
    };

    let initial_cp = match resolve_initial_bili_checkpoint(job) {
        Ok(cp) => cp,
        Err(err) => {
            return Ok(JobOutcome::failed(err).with_creation(job.creation.clone()));
        }
    };

    if matches!(initial_cp, BilibiliCheckpoint::Unconfirmed { .. }) {
        return Ok(JobOutcome::failed(
            "Bilibili submission or draft outcome is unconfirmed; check Bilibili creator studio before retrying",
        )
        .with_result(json!({
            "outcome": "failed",
            "checkpoint": initial_cp,
        }))
        .with_creation(CreationState::Unconfirmed));
    }

    if store.cancel_requested()? {
        return Ok(JobOutcome::cancelled(Some(json!({
            "outcome": "cancelled",
            "checkpoint": initial_cp,
        })))
        .with_creation(job.creation.clone()));
    }

    if let Ok(lock) = BilibiliRateLimitLock::for_mid(&payload.channel_id)
        && lock.is_locked()
    {
        return Ok(JobOutcome::failed(format!(
            "another upload process for Bilibili account {} is waiting on rate-limit backoff; remove stale lock {} if no process is running",
            payload.channel_id,
            lock.path().display()
        ))
        .with_result(json!({
            "outcome": "failed",
            "checkpoint": initial_cp,
        }))
        .with_creation(job.creation.clone()));
    }

    match &initial_cp {
        BilibiliCheckpoint::NoUpload => {
            if let Err(err) = payload.snapshots.video.verify_unchanged() {
                return Ok(JobOutcome::failed(err.to_string()).with_creation(job.creation.clone()));
            }
            if let Some(thumb) = &payload.snapshots.thumbnail
                && let Err(err) = thumb.verify_unchanged()
            {
                return Ok(JobOutcome::failed(err.to_string()).with_creation(job.creation.clone()));
            }
        }
        BilibiliCheckpoint::VideoUploaded { cover_url, .. } => {
            if cover_url.is_none()
                && let Some(thumb) = &payload.snapshots.thumbnail
                && let Err(err) = thumb.verify_unchanged()
            {
                return Ok(JobOutcome::failed(err.to_string())
                    .with_result(json!({
                        "outcome": "failed",
                        "checkpoint": initial_cp,
                    }))
                    .with_creation(job.creation.clone()));
            }
        }
        BilibiliCheckpoint::Unconfirmed { .. } => unreachable!(),
    }

    let client = match build_bilibili_client_from_env(bili_cfg.proxy.as_deref()) {
        Ok(c) => c,
        Err(err) => {
            return Ok(JobOutcome::failed(err)
                .with_result(json!({
                    "outcome": "failed",
                    "checkpoint": initial_cp,
                }))
                .with_creation(job.creation.clone()));
        }
    };

    let creds: BilibiliCredentials =
        match auth::load_and_refresh_bilibili_credentials(&payload.channel_id, &client) {
            Ok(c) => c,
            Err(err) => {
                return Ok(JobOutcome::failed(err.to_string())
                    .with_result(json!({
                        "outcome": "failed",
                        "checkpoint": initial_cp,
                    }))
                    .with_creation(job.creation.clone()));
            }
        };

    let submit = BilibiliSubmit {
        video_path: payload.snapshots.video.canonical_path.clone(),
        thumbnail_path: payload
            .snapshots
            .thumbnail
            .as_ref()
            .map(|t| t.canonical_path.clone()),
        title: payload.title.clone(),
        description: payload.description.clone(),
        visibility: map_bili_visibility(payload.visibility),
        publish_at: bili_cfg.publish_at_unix,
        tid: bili_cfg.tid,
        tid_v2: bili_cfg.tid_v2,
        tags: bili_cfg.tags.clone(),
        copyright: bili_cfg.copyright.clone(),
        dynamic: bili_cfg.dynamic.clone(),
        no_reprint: bili_cfg.no_reprint,
        dolby: bili_cfg.dolby,
        hires: bili_cfg.hires,
        charging: bili_cfg.charging.clone(),
        save_as_draft: bili_cfg.save_as_draft,
        up_selection_reply: bili_cfg.up_selection_reply,
        up_close_reply: bili_cfg.up_close_reply,
        up_close_danmu: bili_cfg.up_close_danmu,
        extra_fields: bili_cfg.extra_fields.clone(),
        chapters: bili_cfg.chapters.clone(),
        line: bili_cfg.line,
        limit: bili_cfg.limit,
        chunk_size: bili_cfg.chunk_size,
        submit_api: bili_cfg.submit_api,
    };

    let mut hooks = BilibiliQueueHooks::new(
        store,
        payload.channel_id.clone(),
        &initial_cp,
        payload.snapshots.video.size_bytes,
        on_progress,
    );

    if store.cancel_requested()? {
        return Ok(JobOutcome::cancelled(Some(json!({
            "outcome": "cancelled",
            "checkpoint": initial_cp,
        })))
        .with_creation(job.creation.clone()));
    }

    let outcome = client.upload(&creds, &submit, initial_cp, &mut hooks);
    let current = store.current_job().unwrap_or_else(|_| job.clone());

    let mapped =
        match outcome {
            BilibiliOutcome::Complete {
                bvid,
                aid,
                studio_url,
            } => JobOutcome::succeeded(Some(json!({
                "outcome": "complete",
                "video_id": bvid,
                "aid": aid,
                "studio_url": studio_url,
            })))
            .with_creation(CreationState::Known(bvid)),
            BilibiliOutcome::DraftSaved {
                draft_id,
                draft_url,
                submission_error,
            } => {
                // The recovery checkpoint stays unconfirmed until the terminal result is saved.
                // A crash here must not cause an automatic duplicate draft or publication.
                let _ = store.confirm_not_created();
                let result = json!({
                    "outcome": "draft_saved",
                    "draft_id": draft_id,
                    "draft_url": draft_url,
                    "submission_error": submission_error,
                });
                match submission_error {
                    Some(error) => JobOutcome::failed(error).with_result(result),
                    None => JobOutcome::succeeded(Some(result)),
                }
                .with_creation(CreationState::None)
            }
            BilibiliOutcome::Failed { checkpoint, error } => {
                hooks.persist_final_best_effort(&checkpoint);
                let creation = match (&current.creation, &checkpoint) {
                    (CreationState::Known(id), _) => CreationState::Known(id.clone()),
                    (_, BilibiliCheckpoint::Unconfirmed { .. })
                    | (CreationState::Unconfirmed, _) => CreationState::Unconfirmed,
                    _ => CreationState::None,
                };
                JobOutcome::failed(error)
                    .with_result(json!({
                        "outcome": "failed",
                        "checkpoint": checkpoint,
                    }))
                    .with_creation(creation)
            }
            BilibiliOutcome::Cancelled { checkpoint } => {
                hooks.persist_final_best_effort(&checkpoint);
                let creation = match (&current.creation, &checkpoint) {
                    (CreationState::Known(id), _) => CreationState::Known(id.clone()),
                    (_, BilibiliCheckpoint::Unconfirmed { .. })
                    | (CreationState::Unconfirmed, _) => CreationState::Unconfirmed,
                    _ => CreationState::None,
                };
                JobOutcome::cancelled(Some(json!({
                    "outcome": "cancelled",
                    "checkpoint": checkpoint,
                })))
                .with_creation(creation)
            }
        };
    Ok(mapped)
}
