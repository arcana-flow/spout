use serde_json::{Value, json};

use crate::cli::{Audience, Platform, SourceFileError, UploadRoute, UploadSourceSnapshots};
use crate::queue::{CreationState, Job, JobOutcome, QueueError, Result as QueueResult};
use crate::studio::bridge::StudioBridgeConfig;
use crate::studio::cdp::validate_local_cdp_url;
use crate::studio::models::{HttpStudioModels, ModelRolesConfig};
use crate::studio::orchestrator::run_studio_upload;
use crate::studio::schedule::parse_publish_at;
use crate::studio::{
    StudioCheckpoint, StudioHooks, StudioIntent, StudioOutcome, StudioPhase, StudioReceipt,
};
use crate::upload;

use super::{JobPayload, JobStore, extract_blocked_info, job_route, merge_creation_monotonic};

impl JobPayload {
    /// Converts this persisted payload into a validated YouTube Studio upload intent.
    pub fn to_studio_intent(&self, fallback_job_id: &str) -> Result<StudioIntent, String> {
        let publish_at = self
            .publish_at
            .as_deref()
            .map(parse_publish_at)
            .transpose()?;
        let raw_cdp = self
            .cdp_url
            .as_deref()
            .ok_or_else(|| "Studio job is missing pinned local CDP endpoint".to_string())?;
        let cdp_url = validate_local_cdp_url(raw_cdp)?;
        let task_token = self
            .task_token
            .clone()
            .unwrap_or_else(|| format!("task_{fallback_job_id}"));

        Ok(StudioIntent {
            channel_id: self.channel_id.clone(),
            channel_name: self.channel_name.clone(),
            video_path: self.snapshots.video.canonical_path.clone(),
            video_size_bytes: self.snapshots.video.size_bytes,
            thumbnail_path: self
                .snapshots
                .thumbnail
                .as_ref()
                .map(|t| t.canonical_path.clone()),
            title: self.title.clone(),
            description: self.description.clone(),
            visibility: self.visibility,
            audience: self.audience.unwrap_or(Audience::NotMadeForKids),
            publish_at,
            ad_slots: self.ad_slots.clone(),
            cdp_url,
            task_token,
        })
    }
}

pub fn parse_studio_checkpoint(value: Option<&Value>) -> Option<StudioCheckpoint> {
    let val = value?;
    if val.get("route").and_then(Value::as_str) != Some("studio") {
        return None;
    }
    serde_json::from_value::<StudioCheckpoint>(val.clone()).ok()
}

/// Parses a persisted `StudioReceipt` from a job's finalized `result` JSON.
pub fn parse_studio_receipt(result: Option<&Value>) -> Option<StudioReceipt> {
    let res = result?;
    let receipt_val = res.get("receipt")?;
    serde_json::from_value::<StudioReceipt>(receipt_val.clone()).ok()
}

/// Returns the selected `UploadRoute` persisted inside a job's payload.
pub fn resolve_studio_checkpoint(job: &Job, payload: &JobPayload) -> StudioCheckpoint {
    if let Some(cp) = parse_studio_checkpoint(job.checkpoint.as_ref()) {
        return cp;
    }
    if let Some(cp) = job
        .result
        .as_ref()
        .and_then(|r| parse_studio_checkpoint(r.get("checkpoint")))
    {
        return cp;
    }
    StudioCheckpoint::initial(
        payload.cdp_url.clone().unwrap_or_default(),
        payload
            .task_token
            .clone()
            .unwrap_or_else(|| format!("task_{}", job.root_job_id)),
    )
}

/// Returns `BlockedInfo` if any job in the lineage recorded a wrong-channel block.
pub(super) fn prepare_studio_retry_checkpoint(
    source: &Job,
    lineage: &[Job],
    next_creation: &CreationState,
    confirmed_no_video: bool,
    audience_override: Option<Audience>,
    discovered_draft_id: Option<&str>,
    submission_confirmed_override: bool,
) -> QueueResult<Option<Value>> {
    // Enforce same-route invariant across the entire lineage.
    for member in lineage {
        if job_route(member) != UploadRoute::Studio {
            return Err(QueueError::LineageConflict {
                job_id: source.id.clone(),
                root_job_id: source.root_job_id.clone(),
                reason: "lineage contains mixed upload routes; refusing route switch".to_string(),
            });
        }
    }

    let payload: JobPayload = serde_json::from_value(source.payload.clone())?;
    for member in lineage {
        let member_checkpoint = resolve_studio_checkpoint(member, &payload);
        let Some(bound) = member_checkpoint.draft_video_id.as_deref() else {
            continue;
        };
        let conflicts = match next_creation {
            CreationState::None => true,
            CreationState::Known(id) => id != bound,
            CreationState::Unconfirmed => discovered_draft_id.is_some_and(|id| id != bound),
        };
        if conflicts {
            return Err(QueueError::InvalidInput(format!(
                "Studio lineage {} is already bound to draft {bound}",
                source.root_job_id
            )));
        }
    }
    let mut cp = resolve_studio_checkpoint(source, &payload);
    cp.pause_reason = None;
    if let Some(aud) = audience_override {
        cp.audience = Some(aud);
    }
    if let Some(vid) = discovered_draft_id
        && cp.draft_video_id.is_none()
    {
        cp.draft_video_id = Some(vid.to_string());
    }

    match next_creation {
        CreationState::Unconfirmed => {
            // Only allow resuming an Unconfirmed Studio job when it is pre-submit AND bound
            // to its original tab and verified draft video ID.
            if cp.phase.rank() >= StudioPhase::SubmissionUnconfirmed.rank()
                || cp.tab_id.is_none()
                || cp.draft_video_id.is_none()
            {
                return Err(QueueError::UnconfirmedCreation {
                    job_id: source.id.clone(),
                });
            }
            if cp.phase.rank() < StudioPhase::Details.rank() {
                cp.phase = StudioPhase::Details;
            }
            Ok(Some(serde_json::to_value(&cp)?))
        }
        CreationState::None => {
            if !confirmed_no_video && cp.phase.rank() >= StudioPhase::Transferring.rank() {
                return Err(QueueError::UnconfirmedCreation {
                    job_id: source.id.clone(),
                });
            }
            if confirmed_no_video {
                // Confirmed no video created: restart upload on the same selected browser & tab.
                cp.phase = if cp.tab_id.is_some() {
                    StudioPhase::Attached
                } else {
                    StudioPhase::Init
                };
                cp.draft_video_id = None;
                cp.upload_percent = 0;
                cp.monetization_applied = false;
                cp.ad_suitability_certified = false;
            }
            Ok(Some(serde_json::to_value(&cp)?))
        }
        CreationState::Known(known_id) => {
            cp.draft_video_id = Some(known_id.clone());
            if submission_confirmed_override {
                cp.phase = StudioPhase::SubmissionUnconfirmed;
            }
            Ok(Some(serde_json::to_value(&cp)?))
        }
    }
}

struct StudioQueueHooks<'r, 'p, S: JobStore> {
    store: &'r S,
    total_bytes: u64,
    acknowledged_bytes: u64,
    creation: CreationState,
    on_percent: Option<&'p mut dyn FnMut(u8)>,
}

impl<'r, 'p, S: JobStore> StudioQueueHooks<'r, 'p, S> {
    fn new(store: &'r S, total_bytes: u64, on_percent: Option<&'p mut dyn FnMut(u8)>) -> Self {
        let job = store.job();
        Self {
            store,
            total_bytes,
            acknowledged_bytes: job.progress.acknowledged_bytes,
            creation: job.creation.clone(),
            on_percent,
        }
    }

    fn persist_studio(
        &mut self,
        checkpoint: &StudioCheckpoint,
        creation_update: CreationState,
    ) -> Result<(), String> {
        let cp_val = serde_json::to_value(checkpoint)
            .map_err(|e| format!("failed to serialize Studio checkpoint: {e}"))?;
        let next_creation = merge_creation_monotonic(&self.creation, creation_update);
        self.store
            .save(
                Some(cp_val),
                self.acknowledged_bytes,
                Some(self.total_bytes),
                next_creation.clone(),
            )
            .map_err(|e| e.to_string())?;
        self.creation = next_creation;
        Ok(())
    }
}

impl<S: JobStore> StudioHooks for StudioQueueHooks<'_, '_, S> {
    fn progress_percent(&mut self, percent: u8, total_bytes: u64) {
        let clamped = u64::from(percent.min(100));
        self.total_bytes = total_bytes;
        let scaled = if total_bytes > 0 {
            total_bytes.saturating_mul(clamped) / 100
        } else {
            clamped
        };
        self.acknowledged_bytes = self.acknowledged_bytes.max(scaled);
        if let Some(cb) = self.on_percent.as_deref_mut() {
            cb(percent.min(100));
        }
    }

    fn save_checkpoint(&mut self, checkpoint: &StudioCheckpoint) -> Result<(), String> {
        self.persist_studio(checkpoint, self.creation.clone())
    }

    fn mark_unconfirmed(&mut self, checkpoint: &StudioCheckpoint) -> Result<(), String> {
        self.persist_studio(checkpoint, CreationState::Unconfirmed)
    }

    fn mark_known(&mut self, video_id: &str, checkpoint: &StudioCheckpoint) -> Result<(), String> {
        self.persist_studio(checkpoint, CreationState::Known(video_id.to_string()))
    }

    fn is_cancelled(&mut self) -> bool {
        self.store.cancel_requested().unwrap_or(false)
    }
}

fn verify_studio_sources(
    snapshots: &UploadSourceSnapshots,
    checkpoint: &StudioCheckpoint,
    creation: &CreationState,
) -> Result<(), SourceFileError> {
    if creation.is_none()
        && checkpoint.draft_video_id.is_none()
        && matches!(
            checkpoint.phase,
            StudioPhase::Init | StudioPhase::Attached | StudioPhase::Transferring
        )
    {
        snapshots.video.verify_unchanged()?;
    }
    if matches!(
        checkpoint.phase,
        StudioPhase::Init
            | StudioPhase::Attached
            | StudioPhase::Transferring
            | StudioPhase::Details
    ) && let Some(thumb) = &snapshots.thumbnail
    {
        thumb.verify_unchanged()?;
    }
    Ok(())
}

pub(super) fn execute_studio_job_with_store<S: JobStore>(
    store: &S,
    payload: &JobPayload,
    on_percent: Option<&mut dyn FnMut(u8)>,
) -> QueueResult<JobOutcome> {
    let job = store.job();
    if let Some(blocked) = extract_blocked_info(job) {
        return Ok(JobOutcome::failed(blocked.reason.clone())
            .with_result(json!({
                "outcome": "blocked",
                "route": "studio",
                "video_id": blocked.video_id,
                "studio_url": upload::studio_edit_url(&blocked.video_id),
                "expected_channel_id": blocked.expected_channel_id,
                "actual_channel_id": blocked.actual_channel_id,
                "reason": blocked.reason,
            }))
            .with_creation(CreationState::Known(blocked.video_id)));
    }

    if payload.platform != Platform::YouTube {
        return Ok(
            JobOutcome::failed("unsupported upload platform").with_creation(job.creation.clone())
        );
    }

    let checkpoint = resolve_studio_checkpoint(job, payload);
    let mut intent = match payload.to_studio_intent(&job.root_job_id) {
        Ok(i) => i,
        Err(err) => {
            return Ok(JobOutcome::failed(err)
                .with_result(json!({
                    "outcome": "failed",
                    "route": "studio",
                    "checkpoint": checkpoint,
                }))
                .with_creation(job.creation.clone()));
        }
    };
    if let Some(aud) = checkpoint.audience {
        intent.audience = aud;
    }

    if store.cancel_requested()? {
        return Ok(JobOutcome::cancelled(Some(json!({
            "outcome": "cancelled",
            "route": "studio",
            "video_id": job.creation.known_id().or(checkpoint.draft_video_id.as_deref()),
            "checkpoint": checkpoint,
        })))
        .with_creation(job.creation.clone()));
    }

    if let Err(err) = verify_studio_sources(&payload.snapshots, &checkpoint, &job.creation) {
        return Ok(JobOutcome::failed(err.to_string())
            .with_result(json!({
                "outcome": "failed",
                "route": "studio",
                "checkpoint": checkpoint,
            }))
            .with_creation(job.creation.clone()));
    }

    let model_cfg = match ModelRolesConfig::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            return Ok(JobOutcome::failed(err)
                .with_result(json!({
                    "outcome": "failed",
                    "route": "studio",
                    "checkpoint": checkpoint,
                }))
                .with_creation(job.creation.clone()));
        }
    };
    let models = HttpStudioModels::new(model_cfg);

    let bridge_cfg = match StudioBridgeConfig::from_env() {
        Ok(cfg) => cfg,
        Err(err) => {
            return Ok(JobOutcome::failed(err.to_string())
                .with_result(json!({
                    "outcome": "failed",
                    "route": "studio",
                    "checkpoint": checkpoint,
                }))
                .with_creation(job.creation.clone()));
        }
    };
    let mut bridge = match bridge_cfg.spawn() {
        Ok(b) => b,
        Err(err) => {
            return Ok(JobOutcome::failed(err.to_string())
                .with_result(json!({
                    "outcome": "failed",
                    "route": "studio",
                    "checkpoint": checkpoint,
                }))
                .with_creation(job.creation.clone()));
        }
    };

    let mut hooks = StudioQueueHooks::new(store, payload.snapshots.video.size_bytes, on_percent);
    let outcome = run_studio_upload(
        &intent,
        checkpoint,
        job.creation.clone(),
        &mut bridge,
        &models,
        &mut hooks,
    );

    Ok(map_studio_outcome(outcome, &mut hooks))
}

fn map_studio_outcome<S: JobStore>(
    outcome: StudioOutcome,
    hooks: &mut StudioQueueHooks<'_, '_, S>,
) -> JobOutcome {
    match outcome {
        StudioOutcome::Complete {
            receipt,
            checkpoint,
            checkpoint_error,
        } => {
            if checkpoint_error.is_some() {
                let _ = hooks.mark_known(&receipt.video_id, &checkpoint);
            }
            JobOutcome::succeeded(Some(json!({
                "outcome": "complete",
                "route": "studio",
                "video_id": receipt.video_id,
                "studio_url": receipt.studio_url,
                "upload_percent": receipt.upload_percent,
                "scheduled_publish_at": receipt.scheduled_publish_at,
                "monetization_applied": receipt.monetization_applied,
                "midrolls_skipped": checkpoint.midrolls_skipped,
                "ad_suitability_certified": receipt.ad_suitability_certified,
                "receipt": receipt,
                "checkpoint": checkpoint,
            })))
            .with_creation(CreationState::Known(receipt.video_id))
        }
        StudioOutcome::Paused {
            reason,
            checkpoint,
            message,
        } => {
            let _ = hooks.save_checkpoint(&checkpoint);
            JobOutcome::paused(
                Some(json!({
                    "outcome": "paused",
                    "route": "studio",
                    "pause_reason": reason,
                    "upload_percent": checkpoint.upload_percent,
                    "checkpoint": checkpoint,
                })),
                Some(message),
            )
            .with_creation(hooks.creation.clone())
        }
        StudioOutcome::PendingConfirmation {
            checkpoint,
            message,
        } => {
            let _ = hooks.mark_unconfirmed(&checkpoint);
            JobOutcome::pending_confirmation(
                Some(json!({
                    "outcome": "pending_confirmation",
                    "route": "studio",
                    "upload_percent": checkpoint.upload_percent,
                    "checkpoint": checkpoint,
                })),
                Some(message),
            )
            .with_creation(CreationState::Unconfirmed)
        }
        StudioOutcome::Blocked {
            info,
            checkpoint,
            checkpoint_error,
        } => {
            if checkpoint_error.is_some() {
                let _ = hooks.mark_known(&info.video_id, &checkpoint);
            }
            JobOutcome::failed(info.reason.clone())
                .with_result(json!({
                    "outcome": "blocked",
                    "route": "studio",
                    "video_id": info.video_id,
                    "studio_url": upload::studio_edit_url(&info.video_id),
                    "expected_channel_id": info.expected_channel_id,
                    "actual_channel_id": info.actual_channel_id,
                    "reason": info.reason,
                    "checkpoint": checkpoint,
                }))
                .with_creation(CreationState::Known(info.video_id))
        }
        StudioOutcome::Failed { checkpoint, error } => {
            let _ = hooks.save_checkpoint(&checkpoint);
            JobOutcome::failed(error)
                .with_result(json!({
                    "outcome": "failed",
                    "route": "studio",
                    "upload_percent": checkpoint.upload_percent,
                    "checkpoint": checkpoint,
                }))
                .with_creation(hooks.creation.clone())
        }
        StudioOutcome::Cancelled {
            checkpoint,
            video_id,
        } => {
            let _ = hooks.save_checkpoint(&checkpoint);
            JobOutcome::cancelled(Some(json!({
                "outcome": "cancelled",
                "route": "studio",
                "video_id": video_id,
                "studio_url": video_id.as_deref().map(upload::studio_edit_url),
                "upload_percent": checkpoint.upload_percent,
                "checkpoint": checkpoint,
            })))
            .with_creation(hooks.creation.clone())
        }
    }
}
