use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{self, AuthError};
use crate::cli::{
    Audience, Platform, SourceFileError, UploadRoute, UploadSourceSnapshots,
    Visibility as CliVisibility,
};
use crate::queue::{CreationState, Job, JobOutcome, QueueError, Result as QueueResult, RunningJob};
use crate::studio::bridge::StudioBridgeConfig;
use crate::studio::cdp::validate_local_cdp_url;
use crate::studio::models::{HttpStudioModels, ModelRolesConfig};
use crate::studio::orchestrator::run_studio_upload;
use crate::studio::schedule::parse_publish_at;
use crate::studio::{
    StudioCheckpoint, StudioHooks, StudioIntent, StudioOutcome, StudioPhase, StudioReceipt,
};
use crate::upload::{self, Checkpoint, Hooks, Outcome, Stage, Submit, Visibility};

use super::UploadClientConfig;

fn default_legacy_route() -> UploadRoute {
    UploadRoute::Api
}

/// Serializable upload request persisted as the queue job payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobPayload {
    pub platform: Platform,
    #[serde(default = "default_legacy_route")]
    pub route: UploadRoute,
    pub channel_id: String,
    pub channel_name: String,
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub category_id: Option<String>,
    pub visibility: CliVisibility,
    #[serde(default)]
    pub audience: Option<Audience>,
    #[serde(default)]
    pub publish_at: Option<String>,
    #[serde(default)]
    pub cdp_url: Option<String>,
    #[serde(default)]
    pub task_token: Option<String>,
    #[serde(default)]
    pub ad_slots: Vec<u64>,
    #[serde(default)]
    pub content_owner: Option<String>,
    pub snapshots: UploadSourceSnapshots,
}

impl JobPayload {
    /// Converts this persisted payload into a YouTube Data API upload submission.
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

/// Summary of a wrong-channel `Checkpoint::Blocked` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedInfo {
    pub video_id: String,
    pub expected_channel_id: String,
    pub actual_channel_id: String,
    pub reason: String,
}

/// Abstraction over `queue::RunningJob` enabling deterministic checkpoint-save failure tests.
pub(crate) trait JobStore {
    fn job(&self) -> &Job;
    fn current_job(&self) -> QueueResult<Job>;
    fn cancel_requested(&self) -> QueueResult<bool>;
    fn save(
        &self,
        checkpoint: Option<Value>,
        acknowledged: u64,
        total: Option<u64>,
        creation: CreationState,
    ) -> QueueResult<()>;
}

impl JobStore for RunningJob {
    fn job(&self) -> &Job {
        RunningJob::job(self)
    }

    fn current_job(&self) -> QueueResult<Job> {
        RunningJob::current_job(self)
    }

    fn cancel_requested(&self) -> QueueResult<bool> {
        RunningJob::cancel_requested(self)
    }

    fn save(
        &self,
        checkpoint: Option<Value>,
        acknowledged: u64,
        total: Option<u64>,
        creation: CreationState,
    ) -> QueueResult<()> {
        RunningJob::save(self, checkpoint, acknowledged, total, creation)
    }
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

/// Parses a `Checkpoint` carried inside a finalized `job.result` JSON document.
pub fn parse_result_checkpoint(result: Option<&Value>) -> Result<Option<Checkpoint>, String> {
    let Some(res) = result else {
        return Ok(None);
    };
    if let Some(cp_val) = res.get("checkpoint").filter(|v| !v.is_null()) {
        return serde_json::from_value::<Checkpoint>(cp_val.clone())
            .map(Some)
            .map_err(|e| format!("corrupt result checkpoint: {e}"));
    }

    let Some(outcome) = res.get("outcome").and_then(Value::as_str) else {
        return Ok(None);
    };
    match outcome {
        "blocked" => {
            let Some(video_id) = non_empty_str(res.get("video_id")) else {
                return Ok(None);
            };
            Ok(Some(Checkpoint::Blocked {
                video_id: video_id.to_string(),
                expected_channel_id: non_empty_str(res.get("expected_channel_id"))
                    .unwrap_or_default()
                    .to_string(),
                actual_channel_id: non_empty_str(res.get("actual_channel_id"))
                    .unwrap_or_default()
                    .to_string(),
                reason: non_empty_str(res.get("reason"))
                    .unwrap_or("video channel mismatch")
                    .to_string(),
            }))
        }
        "partial" => {
            let Some(video_id) = non_empty_str(res.get("video_id")) else {
                return Ok(None);
            };
            let Some(stage_val) = res.get("next_stage").filter(|v| !v.is_null()) else {
                return Ok(None);
            };
            let next_stage: Stage = serde_json::from_value(stage_val.clone())
                .map_err(|e| format!("corrupt result next_stage: {e}"))?;
            let ads_skipped = res
                .get("ads_skipped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(Some(Checkpoint::Video {
                video_id: video_id.to_string(),
                next_stage,
                ads_skipped,
            }))
        }
        _ => Ok(None),
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn stage_rank(stage: Stage) -> u8 {
    match stage {
        Stage::Thumbnail => 0,
        Stage::Ads => 1,
        Stage::Visibility => 2,
    }
}

/// Merges two optional checkpoints monotonically along `NoVideo < Unconfirmed < Video(stage) < Blocked`.
pub fn merge_checkpoints(
    a: Option<Checkpoint>,
    b: Option<Checkpoint>,
) -> Result<Option<Checkpoint>, String> {
    match (a, b) {
        (None, x) | (x, None) => Ok(x),
        (Some(cp1), Some(cp2)) => match (cp1, cp2) {
            (
                Checkpoint::Blocked {
                    video_id: v1,
                    expected_channel_id,
                    actual_channel_id,
                    reason,
                },
                Checkpoint::Blocked { video_id: v2, .. },
            ) => {
                if v1 != v2 {
                    return Err(format!("conflicting blocked video ids: {v1} vs {v2}"));
                }
                Ok(Some(Checkpoint::Blocked {
                    video_id: v1,
                    expected_channel_id,
                    actual_channel_id,
                    reason,
                }))
            }
            (
                Checkpoint::Blocked {
                    video_id: bv,
                    expected_channel_id,
                    actual_channel_id,
                    reason,
                },
                Checkpoint::Video { video_id: vv, .. },
            )
            | (
                Checkpoint::Video { video_id: vv, .. },
                Checkpoint::Blocked {
                    video_id: bv,
                    expected_channel_id,
                    actual_channel_id,
                    reason,
                },
            ) => {
                if bv != vv {
                    return Err(format!(
                        "conflicting video ids between blocked ({bv}) and checkpoint ({vv})"
                    ));
                }
                Ok(Some(Checkpoint::Blocked {
                    video_id: bv,
                    expected_channel_id,
                    actual_channel_id,
                    reason,
                }))
            }
            (blk @ Checkpoint::Blocked { .. }, _) | (_, blk @ Checkpoint::Blocked { .. }) => {
                Ok(Some(blk))
            }
            (
                Checkpoint::Video {
                    video_id: v1,
                    next_stage: s1,
                    ads_skipped: a1,
                },
                Checkpoint::Video {
                    video_id: v2,
                    next_stage: s2,
                    ads_skipped: a2,
                },
            ) => {
                if v1 != v2 {
                    return Err(format!("conflicting video ids: {v1} vs {v2}"));
                }
                let next_stage = if stage_rank(s1) >= stage_rank(s2) {
                    s1
                } else {
                    s2
                };
                Ok(Some(Checkpoint::Video {
                    video_id: v1,
                    next_stage,
                    ads_skipped: a1 || a2,
                }))
            }
            (v @ Checkpoint::Video { .. }, _) | (_, v @ Checkpoint::Video { .. }) => Ok(Some(v)),
            (Checkpoint::Unconfirmed, _) | (_, Checkpoint::Unconfirmed) => {
                Ok(Some(Checkpoint::Unconfirmed))
            }
            (Checkpoint::NoVideo, Checkpoint::NoVideo) => Ok(Some(Checkpoint::NoVideo)),
        },
    }
}

/// Resolves the authoritative checkpoint of a job from `job.checkpoint`, `job.result`, and `job.creation`.
pub fn resolve_effective_checkpoint(job: &Job) -> Result<Option<Checkpoint>, String> {
    let cp_col = parse_checkpoint(job.checkpoint.as_ref())?;
    let cp_res = parse_result_checkpoint(job.result.as_ref())?;
    let merged = merge_checkpoints(cp_col, cp_res)?;

    match &job.creation {
        CreationState::Known(known_id) => {
            if let Some(Checkpoint::Blocked { video_id, .. } | Checkpoint::Video { video_id, .. }) =
                &merged
                && video_id != known_id
            {
                return Err(format!(
                    "checkpoint video id {video_id} does not match creation id {known_id}"
                ));
            }
            Ok(merged)
        }
        CreationState::Unconfirmed => match merged {
            Some(Checkpoint::Blocked { .. }) => Ok(merged),
            Some(Checkpoint::Video { video_id, .. }) => Err(format!(
                "inconsistent state: creation is unconfirmed while checkpoint records video {video_id}"
            )),
            None | Some(Checkpoint::NoVideo) | Some(Checkpoint::Unconfirmed) => {
                Ok(Some(Checkpoint::Unconfirmed))
            }
        },
        CreationState::None => Ok(merged),
    }
}

/// Extracts wrong-channel `BlockedInfo` from either `job.checkpoint` or `job.result`
/// (supports both API and Studio route records).
pub fn extract_blocked_info(job: &Job) -> Option<BlockedInfo> {
    if let Some(cp) = parse_studio_checkpoint(job.checkpoint.as_ref())
        && let Some(b) = cp.blocked
    {
        return Some(BlockedInfo {
            video_id: b.video_id,
            expected_channel_id: b.expected_channel_id,
            actual_channel_id: b.actual_channel_id,
            reason: b.reason,
        });
    }
    if let Some(res) = &job.result {
        if let Some(cp) = parse_studio_checkpoint(res.get("checkpoint"))
            && let Some(b) = cp.blocked
        {
            return Some(BlockedInfo {
                video_id: b.video_id,
                expected_channel_id: b.expected_channel_id,
                actual_channel_id: b.actual_channel_id,
                reason: b.reason,
            });
        }
        if res.get("outcome").and_then(Value::as_str) == Some("blocked")
            && let Some(video_id) = non_empty_str(res.get("video_id"))
        {
            return Some(BlockedInfo {
                video_id: video_id.to_string(),
                expected_channel_id: non_empty_str(res.get("expected_channel_id"))
                    .unwrap_or_default()
                    .to_string(),
                actual_channel_id: non_empty_str(res.get("actual_channel_id"))
                    .unwrap_or_default()
                    .to_string(),
                reason: non_empty_str(res.get("reason"))
                    .unwrap_or("video channel mismatch")
                    .to_string(),
            });
        }
    }

    let from_cp = parse_checkpoint(job.checkpoint.as_ref()).ok().flatten();
    let from_res = parse_result_checkpoint(job.result.as_ref()).ok().flatten();
    for candidate in [from_cp, from_res].into_iter().flatten() {
        if let Checkpoint::Blocked {
            video_id,
            expected_channel_id,
            actual_channel_id,
            reason,
        } = candidate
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

/// Parses a durable `StudioCheckpoint` if `value` carries a Studio checkpoint document.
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
pub fn job_route(job: &Job) -> UploadRoute {
    serde_json::from_value::<JobPayload>(job.payload.clone())
        .map(|p| p.route)
        .unwrap_or(UploadRoute::Api)
}

/// Resolves the latest `StudioCheckpoint` for a Studio route job from `checkpoint`, `result`, or `payload`.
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
pub fn find_blocked_in_lineage(jobs: &[Job]) -> Option<BlockedInfo> {
    jobs.iter().find_map(extract_blocked_info)
}

/// Resolves the initial `Checkpoint` to feed into `YouTube::run` from durable queue state.
pub fn resolve_initial_checkpoint(job: &Job, payload: &JobPayload) -> Result<Checkpoint, String> {
    let effective = resolve_effective_checkpoint(job)?;
    if let Some(cp @ Checkpoint::Blocked { .. }) = effective {
        return Ok(cp);
    }

    match &job.creation {
        CreationState::None => match effective {
            None | Some(Checkpoint::NoVideo) => Ok(Checkpoint::NoVideo),
            Some(Checkpoint::Unconfirmed) => Ok(Checkpoint::Unconfirmed),
            Some(Checkpoint::Video { .. }) => {
                Err("inconsistent job checkpoint: video checkpoint without creation id".to_string())
            }
            Some(Checkpoint::Blocked { .. }) => unreachable!(),
        },
        CreationState::Unconfirmed => Ok(Checkpoint::Unconfirmed),
        CreationState::Known(known_id) => match effective {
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

/// Atomic validation & checkpoint preparation executed inside `Queue::retry_with`.
#[allow(clippy::too_many_arguments)]
pub fn prepare_retry_checkpoint(
    source: &Job,
    lineage: &[Job],
    next_creation: &CreationState,
    _default_cp: Option<Value>,
    confirmed_no_video: bool,
    audience_override: Option<Audience>,
    discovered_draft_id: Option<&str>,
    submission_confirmed_override: bool,
) -> QueueResult<Option<Value>> {
    if let Some(blocked) = find_blocked_in_lineage(lineage) {
        return Err(QueueError::LineageConflict {
            job_id: source.id.clone(),
            root_job_id: source.root_job_id.clone(),
            reason: format!(
                "cannot retry or publish blocked job (video {} belongs to channel {}, expected {}): {}",
                blocked.video_id,
                blocked.actual_channel_id,
                blocked.expected_channel_id,
                blocked.reason
            ),
        });
    }

    if job_route(source) == UploadRoute::Studio {
        return prepare_studio_retry_checkpoint(
            source,
            lineage,
            next_creation,
            confirmed_no_video,
            audience_override,
            discovered_draft_id,
            submission_confirmed_override,
        );
    }

    if audience_override.is_some() {
        return Err(QueueError::InvalidInput(
            "--audience is only supported on the YouTube Studio route".to_string(),
        ));
    }

    for member in lineage {
        let member_cp = resolve_effective_checkpoint(member).map_err(QueueError::CorruptData)?;
        if let Some(vid) = member_cp.as_ref().and_then(checkpoint_video_id) {
            match next_creation {
                CreationState::None => {
                    return Err(QueueError::InvalidInput(format!(
                        "lineage {} already recorded video id {vid}; cannot retry as not_created",
                        source.root_job_id
                    )));
                }
                CreationState::Known(target_id) if target_id != vid => {
                    return Err(QueueError::InvalidInput(format!(
                        "lineage {} already recorded video id {vid}; cannot retry with {target_id}",
                        source.root_job_id
                    )));
                }
                _ => {}
            }
        }
    }

    let effective = resolve_effective_checkpoint(source).map_err(QueueError::CorruptData)?;

    match next_creation {
        CreationState::None => {
            if !confirmed_no_video && matches!(effective, Some(Checkpoint::Unconfirmed)) {
                return Err(QueueError::UnconfirmedCreation {
                    job_id: source.id.clone(),
                });
            }
            Ok(None)
        }
        CreationState::Unconfirmed => Err(QueueError::UnconfirmedCreation {
            job_id: source.id.clone(),
        }),
        CreationState::Known(known_id) => {
            let next_cp = match effective {
                Some(Checkpoint::Video {
                    video_id,
                    next_stage,
                    ads_skipped,
                }) => {
                    if video_id != *known_id {
                        return Err(QueueError::CorruptData(format!(
                            "checkpoint video id {video_id} does not match creation id {known_id}"
                        )));
                    }
                    Checkpoint::Video {
                        video_id,
                        next_stage,
                        ads_skipped,
                    }
                }
                None | Some(Checkpoint::NoVideo) | Some(Checkpoint::Unconfirmed) => {
                    let payload: JobPayload = serde_json::from_value(source.payload.clone())?;
                    Checkpoint::Video {
                        video_id: known_id.clone(),
                        next_stage: initial_post_upload_stage(&payload),
                        ads_skipped: false,
                    }
                }
                Some(Checkpoint::Blocked { .. }) => {
                    return Err(QueueError::LineageConflict {
                        job_id: source.id.clone(),
                        root_job_id: source.root_job_id.clone(),
                        reason: "blocked job cannot be retried".to_string(),
                    });
                }
            };
            let encoded = serde_json::to_value(&next_cp)?;
            Ok(Some(encoded))
        }
    }
}

fn prepare_studio_retry_checkpoint(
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

fn initial_post_upload_stage(payload: &JobPayload) -> Stage {
    if payload.snapshots.thumbnail.is_some() {
        Stage::Thumbnail
    } else {
        Stage::Ads
    }
}

/// Validates only the source files actually required by `checkpoint`.
pub fn verify_sources_for_checkpoint(
    snapshots: &UploadSourceSnapshots,
    checkpoint: &Checkpoint,
) -> Result<(), SourceFileError> {
    match checkpoint {
        Checkpoint::NoVideo => {
            snapshots.video.verify_unchanged()?;
            if let Some(thumb) = &snapshots.thumbnail {
                thumb.verify_unchanged()?;
            }
            Ok(())
        }
        Checkpoint::Video {
            next_stage: Stage::Thumbnail,
            ..
        } => {
            if let Some(thumb) = &snapshots.thumbnail {
                thumb.verify_unchanged()?;
            }
            Ok(())
        }
        Checkpoint::Video {
            next_stage: Stage::Ads | Stage::Visibility,
            ..
        }
        | Checkpoint::Blocked { .. }
        | Checkpoint::Unconfirmed => Ok(()),
    }
}

struct QueueHooks<'r, 'p, S: JobStore> {
    store: &'r S,
    last_checkpoint: Option<Checkpoint>,
    acknowledged_bytes: u64,
    total_bytes: Option<u64>,
    creation: CreationState,
    on_progress: Option<&'p mut dyn FnMut(u64, u64)>,
}

impl<'r, 'p, S: JobStore> QueueHooks<'r, 'p, S> {
    fn new(
        store: &'r S,
        initial_cp: &Checkpoint,
        video_size_bytes: u64,
        on_progress: Option<&'p mut dyn FnMut(u64, u64)>,
    ) -> Self {
        let job = store.job();
        let last_checkpoint = match initial_cp {
            Checkpoint::NoVideo => None,
            cp => Some(cp.clone()),
        };
        Self {
            store,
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
        self.store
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

impl<S: JobStore> Hooks for QueueHooks<'_, '_, S> {
    fn progress(&mut self, acknowledged: u64, total: u64) {
        self.acknowledged_bytes = self.acknowledged_bytes.max(acknowledged);
        self.total_bytes = Some(total);
        let cp_val = self
            .last_checkpoint
            .as_ref()
            .and_then(|cp| serde_json::to_value(cp).ok());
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

    fn checkpoint(&mut self, checkpoint: &Checkpoint) -> Result<(), String> {
        self.persist_checkpoint_value(checkpoint)
    }

    fn is_cancelled(&mut self) -> bool {
        self.store.cancel_requested().unwrap_or(false)
    }
}

/// Foreground progress callback dispatched by upload route.
pub enum ProgressCallback<'p> {
    Bytes(&'p mut dyn FnMut(u64, u64)),
    Percent(&'p mut dyn FnMut(u8)),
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

/// Executes a foreground or background upload job on its persisted route (Studio or API).
///
/// Domain, snapshot, auth, browser, and upload failures return `Ok(JobOutcome::...)` so the
/// queue records an explicit terminal outcome rather than marking the job `Interrupted`.
pub fn execute_upload_job(
    running: &RunningJob,
    api_config: Option<&UploadClientConfig>,
    progress: Option<ProgressCallback<'_>>,
) -> QueueResult<JobOutcome> {
    let payload: JobPayload = match serde_json::from_value(running.job().payload.clone()) {
        Ok(p) => p,
        Err(err) => {
            return Ok(pre_run_failure_outcome(
                format!("invalid job payload: {err}"),
                &Checkpoint::NoVideo,
                &running.job().creation,
            ));
        }
    };

    match payload.route {
        UploadRoute::Studio => {
            let on_pct = match progress {
                Some(ProgressCallback::Percent(cb)) => Some(cb),
                _ => None,
            };
            execute_studio_job_with_store(running, &payload, on_pct)
        }
        UploadRoute::Api => {
            let owned_cfg;
            let cfg = match api_config {
                Some(c) => c,
                None => match UploadClientConfig::from_env() {
                    Ok(c) => {
                        owned_cfg = c;
                        &owned_cfg
                    }
                    Err(err) => {
                        return Ok(pre_run_failure_outcome(
                            err.to_string(),
                            &Checkpoint::NoVideo,
                            &running.job().creation,
                        ));
                    }
                },
            };
            let on_bytes = match progress {
                Some(ProgressCallback::Bytes(cb)) => Some(cb),
                _ => None,
            };
            execute_upload_job_with_store(running, cfg, &auth::access_token, on_bytes)
        }
    }
}

fn verify_studio_sources(
    snapshots: &UploadSourceSnapshots,
    checkpoint: &StudioCheckpoint,
    creation: &CreationState,
) -> Result<(), SourceFileError> {
    if !creation.is_none() || checkpoint.phase == StudioPhase::SubmissionUnconfirmed {
        return Ok(());
    }
    if checkpoint.draft_video_id.is_none()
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

fn execute_studio_job_with_store<S: JobStore>(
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
        } => {
            let _ = hooks.mark_known(&receipt.video_id, &checkpoint);
            JobOutcome::succeeded(Some(json!({
                "outcome": "complete",
                "route": "studio",
                "video_id": receipt.video_id,
                "studio_url": receipt.studio_url,
                "upload_percent": receipt.upload_percent,
                "scheduled_publish_at": receipt.scheduled_publish_at,
                "monetization_applied": receipt.monetization_applied,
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
        StudioOutcome::Blocked { info, checkpoint } => {
            let _ = hooks.mark_known(&info.video_id, &checkpoint);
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

pub(crate) fn execute_upload_job_with_store<S: JobStore>(
    store: &S,
    config: &UploadClientConfig,
    token_provider: &dyn Fn(&str) -> Result<String, AuthError>,
    on_progress: Option<&mut dyn FnMut(u64, u64)>,
) -> QueueResult<JobOutcome> {
    let job = store.job();
    if let Some(blocked) = extract_blocked_info(job) {
        let cp = Checkpoint::Blocked {
            video_id: blocked.video_id.clone(),
            expected_channel_id: blocked.expected_channel_id,
            actual_channel_id: blocked.actual_channel_id,
            reason: blocked.reason.clone(),
        };
        let mut hooks = QueueHooks::new(store, &cp, 0, None);
        hooks.persist_final_best_effort(&cp);
        return Ok(JobOutcome::failed(blocked.reason)
            .with_result(blocked_result_json(&blocked.video_id, &cp))
            .with_creation(CreationState::Known(blocked.video_id)));
    }

    let payload: JobPayload = match serde_json::from_value(job.payload.clone()) {
        Ok(p) => p,
        Err(err) => {
            return Ok(pre_run_failure_outcome(
                format!("invalid job payload: {err}"),
                &Checkpoint::NoVideo,
                &job.creation,
            ));
        }
    };

    if payload.platform != Platform::YouTube {
        return Ok(pre_run_failure_outcome(
            "unsupported upload platform".to_string(),
            &Checkpoint::NoVideo,
            &job.creation,
        ));
    }

    let initial_cp = match resolve_initial_checkpoint(job, &payload) {
        Ok(cp) => cp,
        Err(err) => {
            return Ok(pre_run_failure_outcome(
                err,
                &Checkpoint::NoVideo,
                &job.creation,
            ));
        }
    };

    match &initial_cp {
        Checkpoint::Blocked {
            video_id, reason, ..
        } => {
            let mut hooks =
                QueueHooks::new(store, &initial_cp, payload.snapshots.video.size_bytes, None);
            hooks.persist_final_best_effort(&initial_cp);
            return Ok(JobOutcome::failed(reason.clone())
                .with_result(blocked_result_json(video_id, &initial_cp))
                .with_creation(CreationState::Known(video_id.clone())));
        }
        Checkpoint::Unconfirmed => {
            return Ok(JobOutcome::failed(
                "upload outcome is unconfirmed; check platform before retrying",
            )
            .with_result(json!({
                "outcome": "failed",
                "checkpoint": Checkpoint::Unconfirmed,
            }))
            .with_creation(CreationState::Unconfirmed));
        }
        Checkpoint::NoVideo | Checkpoint::Video { .. } => {}
    }

    if store.cancel_requested()? {
        return Ok(cancelled_from_state(&initial_cp, None, None, job));
    }

    let mut hooks = QueueHooks::new(
        store,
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
        return Ok(pre_run_failure_outcome(
            format!("failed to persist reconciled checkpoint: {err}"),
            &initial_cp,
            &checkpoint_to_creation(&initial_cp),
        ));
    }

    if let Err(err) = verify_sources_for_checkpoint(&payload.snapshots, &initial_cp) {
        return Ok(pre_run_failure_outcome(
            err.to_string(),
            &initial_cp,
            &hooks.creation,
        ));
    }

    let token = match token_provider(&payload.channel_id) {
        Ok(tok) => tok,
        Err(err) => {
            return Ok(pre_run_failure_outcome(
                err.to_string(),
                &initial_cp,
                &hooks.creation,
            ));
        }
    };

    if store.cancel_requested()? {
        return Ok(cancelled_from_state(&initial_cp, None, None, job));
    }

    let youtube = config.build_youtube_client(token);
    let submit = payload.to_submit();
    let outcome = youtube.run(&submit, initial_cp, &mut hooks);

    let current = store.current_job().unwrap_or_else(|_| job.clone());
    Ok(map_upload_outcome(outcome, &mut hooks, &current))
}

fn map_upload_outcome<S: JobStore>(
    outcome: Outcome,
    hooks: &mut QueueHooks<'_, '_, S>,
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
                    "checkpoint": checkpoint,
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
            let mut out = JobOutcome::failed(error).with_creation(creation.clone());
            let mut result_obj = json!({
                "outcome": "failed",
                "checkpoint": checkpoint,
            });
            if let Some(id) = vid
                && let Some(map) = result_obj.as_object_mut()
            {
                map.insert("video_id".to_string(), json!(id));
                map.insert("studio_url".to_string(), json!(upload::studio_edit_url(id)));
            }
            out = out.with_result(result_obj);
            out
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

fn pre_run_failure_outcome(
    error: String,
    initial_cp: &Checkpoint,
    creation: &CreationState,
) -> JobOutcome {
    let merged_creation = merge_creation_monotonic(creation, checkpoint_to_creation(initial_cp));

    if let Checkpoint::Video {
        video_id,
        next_stage,
        ads_skipped,
    } = initial_cp
    {
        return JobOutcome::partial(
            Some(json!({
                "outcome": "partial",
                "video_id": video_id,
                "studio_url": upload::studio_edit_url(video_id),
                "next_stage": next_stage,
                "ads_skipped": ads_skipped,
                "checkpoint": initial_cp,
            })),
            Some(error),
        )
        .with_creation(CreationState::Known(video_id.clone()));
    }

    if let Some(id) = merged_creation.known_id() {
        return JobOutcome::partial(
            Some(json!({
                "outcome": "partial",
                "video_id": id,
                "studio_url": upload::studio_edit_url(id),
            })),
            Some(error),
        )
        .with_creation(CreationState::Known(id.to_string()));
    }

    let mut out = JobOutcome::failed(error).with_creation(merged_creation.clone());
    if matches!(merged_creation, CreationState::Unconfirmed) {
        out = out.with_result(json!({
            "outcome": "failed",
            "checkpoint": Checkpoint::Unconfirmed,
        }));
    }
    out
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
        "checkpoint": checkpoint,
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
