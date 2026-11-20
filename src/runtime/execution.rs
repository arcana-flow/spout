use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth;
use crate::cli::{Platform, UploadSourceSnapshots, Visibility as CliVisibility};
use crate::queue::{CreationState, Job, JobOutcome, Result as QueueResult, RunningJob};
use crate::upload::{self, Checkpoint, Hooks, Outcome, Stage, Submit, Visibility};

use super::RuntimeConfig;

/// Serializable upload request persisted as the queue job payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobPayload {
    pub platform: Platform,
    pub channel_id: String,
    pub channel_name: String,
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub category_id: Option<String>,
    pub visibility: CliVisibility,
    #[serde(default)]
    pub ad_slots: Vec<u64>,
    #[serde(default)]
    pub content_owner: Option<String>,
    pub snapshots: UploadSourceSnapshots,
}

impl JobPayload {
    /// Converts this persisted payload into a YouTube upload submission.
    pub fn to_submit(&self) -> Submit {
        Submit {
            video_path: self.snapshots.video.canonical_path.clone(),
            thumbnail_path: self
                .snapshots
                .thumbnail
                .as_ref()
                .map(|t| t.canonical_path.clone()),
            title: self.title.clone(),
            description: self.description.clone(),
            channel_id: self.channel_id.clone(),
            category_id: self.category_id.clone(),
            visibility: map_visibility(self.visibility),
            ad_timestamps: self.ad_slots.clone(),
            content_owner: self.content_owner.clone(),
        }
    }
}

/// Summary of a wrong-channel `Checkpoint::Blocked` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedInfo {
    pub video_id: String,
    pub expected_channel_id: String,
    pub actual_channel_id: String,
    pub reason: String,
}

/// Maps CLI visibility into the upload module's visibility enum.
pub fn map_visibility(vis: CliVisibility) -> Visibility {
    match vis {
        CliVisibility::Private => Visibility::Private,
        CliVisibility::Unlisted => Visibility::Unlisted,
        CliVisibility::Public => Visibility::Public,
    }
}

/// Maps an upload `Checkpoint` into a queue `CreationState`.
pub fn checkpoint_to_creation(checkpoint: &Checkpoint) -> CreationState {
    match checkpoint {
        Checkpoint::NoVideo => CreationState::None,
        Checkpoint::Unconfirmed => CreationState::Unconfirmed,
        Checkpoint::Video { video_id, .. } | Checkpoint::Blocked { video_id, .. } => {
            CreationState::Known(video_id.clone())
        }
    }
}

/// Parses an optional JSON value stored on a queue job into an upload `Checkpoint`.
pub fn parse_checkpoint(value: Option<&Value>) -> Result<Option<Checkpoint>, String> {
    value
        .map(|v| serde_json::from_value::<Checkpoint>(v.clone()))
        .transpose()
        .map_err(|e| format!("corrupt upload checkpoint: {e}"))
}

/// Returns `BlockedInfo` if any job in the lineage recorded `Checkpoint::Blocked`.
pub fn find_blocked_in_lineage(jobs: &[Job]) -> Option<BlockedInfo> {
    for job in jobs {
        if let Ok(Some(Checkpoint::Blocked {
            video_id,
            expected_channel_id,
            actual_channel_id,
            reason,
        })) = parse_checkpoint(job.checkpoint.as_ref())
        {
            return Some(BlockedInfo {
                video_id,
                expected_channel_id,
                actual_channel_id,
                reason,
            });
        }
    }
    None
}

/// Resolves the initial `Checkpoint` to feed into `YouTube::run` from durable queue state.
pub fn resolve_initial_checkpoint(job: &Job, payload: &JobPayload) -> Result<Checkpoint, String> {
    let parsed = parse_checkpoint(job.checkpoint.as_ref())?;
    if let Some(cp @ Checkpoint::Blocked { .. }) = parsed {
        return Ok(cp);
    }

    match &job.creation {
        CreationState::None => match parsed {
            None | Some(Checkpoint::NoVideo) => Ok(Checkpoint::NoVideo),
            Some(Checkpoint::Unconfirmed) => Ok(Checkpoint::Unconfirmed),
            Some(Checkpoint::Video { .. }) => {
                Err("inconsistent job checkpoint: video checkpoint without creation id".to_string())
            }
            Some(Checkpoint::Blocked { .. }) => unreachable!(),
        },
        CreationState::Unconfirmed => Ok(Checkpoint::Unconfirmed),
        CreationState::Known(known_id) => match parsed {
            Some(Checkpoint::Video {
                video_id,
                next_stage,
                ads_skipped,
            }) => {
                if video_id != *known_id {
                    return Err(format!(
                        "checkpoint video id {video_id} does not match creation id {known_id}"
                    ));
                }
                Ok(Checkpoint::Video {
                    video_id,
                    next_stage,
                    ads_skipped,
                })
            }
            None | Some(Checkpoint::NoVideo) | Some(Checkpoint::Unconfirmed) => {
                Ok(Checkpoint::Video {
                    video_id: known_id.clone(),
                    next_stage: initial_post_upload_stage(payload),
                    ads_skipped: false,
                })
            }
            Some(Checkpoint::Blocked { .. }) => unreachable!(),
        },
    }
}

fn initial_post_upload_stage(payload: &JobPayload) -> Stage {
    if payload.snapshots.thumbnail.is_some() {
        Stage::Thumbnail
    } else {
        Stage::Ads
    }
}

struct QueueHooks<'r, 'p> {
    running: &'r RunningJob,
    last_checkpoint: Option<Checkpoint>,
    acknowledged_bytes: u64,
    total_bytes: Option<u64>,
    creation: CreationState,
    on_progress: Option<&'p mut dyn FnMut(u64, u64)>,
}

impl<'r, 'p> QueueHooks<'r, 'p> {
    fn new(
        running: &'r RunningJob,
        initial_cp: &Checkpoint,
        video_size_bytes: u64,
        on_progress: Option<&'p mut dyn FnMut(u64, u64)>,
    ) -> Self {
        let job = running.job();
        let last_checkpoint = match initial_cp {
            Checkpoint::NoVideo => None,
            cp => Some(cp.clone()),
        };
        Self {
            running,
            last_checkpoint,
            acknowledged_bytes: job.progress.acknowledged_bytes,
            total_bytes: job.progress.total_bytes.or(Some(video_size_bytes)),
            creation: job.creation.clone(),
            on_progress,
        }
    }

    fn persist_checkpoint_value(&mut self, checkpoint: &Checkpoint) -> Result<(), String> {
        let cp_val = serde_json::to_value(checkpoint)
            .map_err(|e| format!("failed to serialize checkpoint: {e}"))?;
        let next_creation = checkpoint_to_creation(checkpoint);
        self.running
            .save(
                Some(cp_val),
                self.acknowledged_bytes,
                self.total_bytes,
                next_creation.clone(),
            )
            .map_err(|e| e.to_string())?;
        self.last_checkpoint = Some(checkpoint.clone());
        self.creation = merge_creation_monotonic(&self.creation, next_creation);
        Ok(())
    }

    fn persist_final_best_effort(&mut self, checkpoint: &Checkpoint) {
        if matches!(checkpoint, Checkpoint::NoVideo) && self.last_checkpoint.is_none() {
            return;
        }
        let _ = self.persist_checkpoint_value(checkpoint);
    }
}

impl Hooks for QueueHooks<'_, '_> {
    fn progress(&mut self, acknowledged: u64, total: u64) {
        self.acknowledged_bytes = self.acknowledged_bytes.max(acknowledged);
        self.total_bytes = Some(total);
        let cp_val = self
            .last_checkpoint
            .as_ref()
            .and_then(|cp| serde_json::to_value(cp).ok());
        let _ = self.running.save(
            cp_val,
            self.acknowledged_bytes,
            self.total_bytes,
            self.creation.clone(),
        );
        if let Some(cb) = self.on_progress.as_deref_mut() {
            cb(self.acknowledged_bytes, total);
        }
    }

    fn checkpoint(&mut self, checkpoint: &Checkpoint) -> Result<(), String> {
        self.persist_checkpoint_value(checkpoint)
    }

    fn is_cancelled(&mut self) -> bool {
        self.running.cancel_requested().unwrap_or(false)
    }
}

/// Executes a foreground or background upload job against the platform runtime.
///
/// Domain, snapshot, auth, and upload failures return `Ok(JobOutcome::...)` so the
/// queue records an explicit terminal outcome rather than marking the job `Interrupted`.
pub fn execute_upload_job(
    running: &RunningJob,
    config: &RuntimeConfig,
    on_progress: Option<&mut dyn FnMut(u64, u64)>,
) -> QueueResult<JobOutcome> {
    let job = running.job();
    let payload: JobPayload = match serde_json::from_value(job.payload.clone()) {
        Ok(p) => p,
        Err(err) => {
            return Ok(failed_preserving_creation(
                format!("invalid job payload: {err}"),
                &job.creation,
                None,
            ));
        }
    };

    if payload.platform != Platform::YouTube {
        return Ok(failed_preserving_creation(
            "unsupported upload platform".to_string(),
            &job.creation,
            None,
        ));
    }

    let initial_cp = match resolve_initial_checkpoint(job, &payload) {
        Ok(cp) => cp,
        Err(err) => {
            return Ok(failed_preserving_creation(err, &job.creation, None));
        }
    };

    match &initial_cp {
        Checkpoint::Blocked {
            video_id, reason, ..
        } => {
            let mut hooks = QueueHooks::new(
                running,
                &initial_cp,
                payload.snapshots.video.size_bytes,
                None,
            );
            hooks.persist_final_best_effort(&initial_cp);
            return Ok(JobOutcome::failed(reason.clone())
                .with_result(blocked_result_json(video_id, &initial_cp))
                .with_creation(CreationState::Known(video_id.clone())));
        }
        Checkpoint::Unconfirmed => {
            return Ok(JobOutcome::failed(
                "upload outcome is unconfirmed; check platform before retrying",
            )
            .with_creation(CreationState::Unconfirmed));
        }
        Checkpoint::NoVideo | Checkpoint::Video { .. } => {}
    }

    if running.cancel_requested()? {
        return Ok(cancelled_from_state(&initial_cp, None, None, job));
    }

    let mut hooks = QueueHooks::new(
        running,
        &initial_cp,
        payload.snapshots.video.size_bytes,
        on_progress,
    );

    if matches!(initial_cp, Checkpoint::Video { .. })
        && !matches!(
            parse_checkpoint(job.checkpoint.as_ref()),
            Ok(Some(Checkpoint::Video { .. }))
        )
        && let Err(err) = hooks.persist_checkpoint_value(&initial_cp)
    {
        return Ok(failed_preserving_creation(
            format!("failed to persist reconciled checkpoint: {err}"),
            &checkpoint_to_creation(&initial_cp),
            checkpoint_video_id(&initial_cp),
        ));
    }

    if let Err(err) = payload.snapshots.verify_unchanged() {
        return Ok(failed_preserving_creation(
            err.to_string(),
            &hooks.creation,
            checkpoint_video_id(&initial_cp),
        ));
    }

    let token = match auth::access_token(&payload.channel_id) {
        Ok(tok) => tok,
        Err(err) => {
            return Ok(failed_preserving_creation(
                err.to_string(),
                &hooks.creation,
                checkpoint_video_id(&initial_cp),
            ));
        }
    };

    if running.cancel_requested()? {
        return Ok(cancelled_from_state(&initial_cp, None, None, job));
    }

    let youtube = config.build_youtube_client(token);
    let submit = payload.to_submit();
    let outcome = youtube.run(&submit, initial_cp, &mut hooks);

    let current = running.current_job().unwrap_or_else(|_| job.clone());
    Ok(map_upload_outcome(outcome, &mut hooks, &current))
}

fn map_upload_outcome(
    outcome: Outcome,
    hooks: &mut QueueHooks<'_, '_>,
    current: &Job,
) -> JobOutcome {
    match outcome {
        Outcome::Complete {
            video_id,
            studio_url,
            ads_skipped,
        } => JobOutcome::succeeded(Some(json!({
            "outcome": "complete",
            "video_id": video_id,
            "studio_url": studio_url,
            "ads_skipped": ads_skipped,
        })))
        .with_creation(CreationState::Known(video_id)),

        Outcome::Partial {
            video_id,
            studio_url,
            checkpoint,
            error,
        } => {
            hooks.persist_final_best_effort(&checkpoint);
            let (next_stage, ads_skipped) = match &checkpoint {
                Checkpoint::Video {
                    next_stage,
                    ads_skipped,
                    ..
                } => (Some(*next_stage), Some(*ads_skipped)),
                _ => (None, None),
            };
            JobOutcome::partial(
                Some(json!({
                    "outcome": "partial",
                    "video_id": video_id,
                    "studio_url": studio_url,
                    "next_stage": next_stage,
                    "ads_skipped": ads_skipped,
                })),
                Some(error),
            )
            .with_creation(CreationState::Known(video_id))
        }

        Outcome::Blocked {
            video_id,
            studio_url: _,
            checkpoint,
            error,
        } => {
            hooks.persist_final_best_effort(&checkpoint);
            JobOutcome::failed(error)
                .with_result(blocked_result_json(&video_id, &checkpoint))
                .with_creation(CreationState::Known(video_id))
        }

        Outcome::Failed { checkpoint, error } => {
            hooks.persist_final_best_effort(&checkpoint);
            let creation =
                merge_creation_monotonic(&current.creation, checkpoint_to_creation(&checkpoint));
            let vid = checkpoint_video_id(&checkpoint).or_else(|| creation.known_id());
            failed_preserving_creation(error, &creation, vid)
        }

        Outcome::Cancelled {
            checkpoint,
            video_id,
            studio_url,
        } => {
            hooks.persist_final_best_effort(&checkpoint);
            cancelled_from_state(&checkpoint, video_id, studio_url, current)
        }
    }
}

fn blocked_result_json(video_id: &str, checkpoint: &Checkpoint) -> Value {
    json!({
        "outcome": "blocked",
        "video_id": video_id,
        "studio_url": upload::studio_edit_url(video_id),
        "checkpoint": checkpoint,
    })
}

fn failed_preserving_creation(
    error: String,
    creation: &CreationState,
    video_id: Option<&str>,
) -> JobOutcome {
    let vid = video_id.or_else(|| creation.known_id());
    let mut outcome = JobOutcome::failed(error).with_creation(creation.clone());
    if let Some(id) = vid {
        outcome = outcome.with_result(json!({
            "outcome": "failed",
            "video_id": id,
            "studio_url": upload::studio_edit_url(id),
        }));
    }
    outcome
}

fn cancelled_from_state(
    checkpoint: &Checkpoint,
    explicit_video_id: Option<String>,
    explicit_studio_url: Option<String>,
    job: &Job,
) -> JobOutcome {
    let creation = merge_creation_monotonic(&job.creation, checkpoint_to_creation(checkpoint));
    let final_video_id = explicit_video_id
        .or_else(|| checkpoint_video_id(checkpoint).map(str::to_string))
        .or_else(|| creation.known_id().map(str::to_string));
    let final_studio_url =
        explicit_studio_url.or_else(|| final_video_id.as_deref().map(upload::studio_edit_url));

    JobOutcome::cancelled(Some(json!({
        "outcome": "cancelled",
        "video_id": final_video_id,
        "studio_url": final_studio_url,
    })))
    .with_creation(creation)
}

fn checkpoint_video_id(checkpoint: &Checkpoint) -> Option<&str> {
    match checkpoint {
        Checkpoint::Video { video_id, .. } | Checkpoint::Blocked { video_id, .. } => {
            Some(video_id.as_str())
        }
        Checkpoint::NoVideo | Checkpoint::Unconfirmed => None,
    }
}

fn merge_creation_monotonic(existing: &CreationState, incoming: CreationState) -> CreationState {
    match (existing, incoming) {
        (CreationState::Known(id), _) => CreationState::Known(id.clone()),
        (_, CreationState::Known(id)) => CreationState::Known(id),
        (CreationState::Unconfirmed, _) | (_, CreationState::Unconfirmed) => {
            CreationState::Unconfirmed
        }
        (CreationState::None, CreationState::None) => CreationState::None,
    }
}

/// Resolves default video title from `--title` or the video filename stem.
pub fn resolve_title(explicit: Option<String>, video_path: &Path) -> Result<String, String> {
    if let Some(raw) = explicit {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("--title must not be empty".to_string());
        }
        return Ok(trimmed.to_string());
    }

    let derived = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Video");
    Ok(derived.to_string())
}
