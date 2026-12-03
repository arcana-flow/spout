use serde::Serialize;

use crate::auth::ChannelInfo;
use crate::cli::UploadRoute;
use crate::queue::{Job, JobStatus, WorkerStartStatus};
use crate::studio::{LiveStatusReport, PauseReason, StudioReceipt};
use crate::upload::{self, Checkpoint, Stage};

use super::execution::{
    extract_blocked_info, job_route, parse_studio_checkpoint, parse_studio_receipt,
    resolve_effective_checkpoint,
};

#[derive(Debug, Clone, Serialize)]
pub struct AuthListOutput {
    pub channels: Vec<ChannelInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bilibili_channels: Vec<ChannelInfo>,
}

/// Worker readiness reported after persisting a background or retry job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkerReadiness {
    Started,
    AlreadyRunning,
    AlreadyFinished,
    Idle { reason: String },
    Unknown { reason: String },
}

impl From<WorkerStartStatus> for WorkerReadiness {
    fn from(status: WorkerStartStatus) -> Self {
        match status {
            WorkerStartStatus::Started => Self::Started,
            WorkerStartStatus::AlreadyRunning => Self::AlreadyRunning,
            WorkerStartStatus::AlreadyFinished => Self::AlreadyFinished,
            WorkerStartStatus::Idle { reason } => Self::Idle { reason },
        }
    }
}

impl WorkerReadiness {
    pub fn queue_state(&self) -> &'static str {
        match self {
            Self::Started | Self::AlreadyRunning | Self::AlreadyFinished => "ready",
            Self::Idle { .. } => "idle",
            Self::Unknown { .. } => "unknown",
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(
            self,
            Self::Started | Self::AlreadyRunning | Self::AlreadyFinished
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub job_id: String,
    pub route: UploadRoute,
    pub video_id: Option<String>,
    pub studio_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_url: Option<String>,
    pub blocked: bool,
    pub next_stage: Option<Stage>,
    pub ads_skipped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_publish_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<PauseReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<StudioReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lineage: Option<Vec<String>>,
    pub job: Job,
}

impl JobView {
    pub fn from_job(job: Job, lineage: Option<Vec<String>>) -> Self {
        let route = job_route(&job);
        let blocked_info = extract_blocked_info(&job);
        let studio_cp = parse_studio_checkpoint(job.checkpoint.as_ref()).or_else(|| {
            job.result
                .as_ref()
                .and_then(|r| parse_studio_checkpoint(r.get("checkpoint")))
        });
        let receipt = parse_studio_receipt(job.result.as_ref());

        let effective_cp = if route == UploadRoute::Api {
            resolve_effective_checkpoint(&job).ok().flatten()
        } else {
            None
        };

        let (cp_video_id, cp_blocked, cp_next_stage, cp_ads_skipped) = match effective_cp {
            Some(Checkpoint::Video {
                video_id,
                next_stage,
                ads_skipped,
            }) => (Some(video_id), false, Some(next_stage), Some(ads_skipped)),
            Some(Checkpoint::Blocked { video_id, .. }) => (Some(video_id), true, None, None),
            _ => (None, false, None, None),
        };

        let blocked = blocked_info.is_some() || cp_blocked;
        let blocked_video_id = blocked_info.map(|b| b.video_id);

        let result_video_id = job
            .result
            .as_ref()
            .and_then(|r| r.get("video_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let receipt_video_id = receipt.as_ref().map(|r| r.video_id.clone());
        let video_id = job
            .creation
            .known_id()
            .map(str::to_string)
            .or(blocked_video_id)
            .or(receipt_video_id)
            .or(cp_video_id)
            .or(result_video_id);

        let result_studio_url = job
            .result
            .as_ref()
            .and_then(|r| r.get("studio_url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let studio_url = result_studio_url
            .or_else(|| receipt.as_ref().map(|r| r.studio_url.clone()))
            .or_else(|| {
                if route == UploadRoute::Upos {
                    video_id.as_ref().map(|_| {
                        "https://member.bilibili.com/platform/upload-manager/article".to_string()
                    })
                } else {
                    video_id.as_deref().map(upload::studio_edit_url)
                }
            });

        let result_ads_skipped = job
            .result
            .as_ref()
            .and_then(|r| r.get("ads_skipped"))
            .and_then(|v| v.as_bool());

        let next_stage = if job.status == JobStatus::Succeeded || blocked {
            None
        } else {
            cp_next_stage
        };

        let upload_percent = if route == UploadRoute::Studio {
            receipt
                .as_ref()
                .map(|r| r.upload_percent)
                .or_else(|| {
                    job.result
                        .as_ref()
                        .and_then(|r| r.get("upload_percent"))
                        .and_then(|v| v.as_u64())
                        .map(|n| n.min(100) as u8)
                })
                .or_else(|| studio_cp.as_ref().map(|c| c.upload_percent))
        } else {
            None
        };

        let scheduled_publish_at = receipt
            .as_ref()
            .and_then(|r| r.scheduled_publish_at.clone())
            .or_else(|| {
                job.result
                    .as_ref()
                    .and_then(|r| r.get("scheduled_publish_at"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            });

        let pause_reason = if job.status == JobStatus::Paused {
            studio_cp.and_then(|c| c.pause_reason)
        } else {
            None
        };

        let draft_field = |key| job.result.as_ref()?.get(key)?.as_str().map(str::to_owned);
        Self {
            job_id: job.id.clone(),
            route,
            video_id,
            studio_url,
            draft_id: draft_field("draft_id"),
            draft_url: draft_field("draft_url"),
            blocked,
            next_stage,
            ads_skipped: result_ads_skipped.or(cp_ads_skipped),
            upload_percent,
            scheduled_publish_at,
            pause_reason,
            receipt,
            lineage,
            job,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JobsListOutput {
    pub jobs: Vec<JobView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobStatusOutput {
    pub job_id: String,
    pub route: UploadRoute,
    pub status: JobStatus,
    pub video_id: Option<String>,
    pub studio_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<StudioReceipt>,
    pub live_status: LiveStatusReport,
    pub job: JobView,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueuedJobOutput {
    pub job_id: String,
    pub saved: bool,
    pub queue_state: &'static str,
    pub worker: WorkerReadiness,
    pub retry_of: Option<String>,
    pub job: JobView,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorOutput<'a> {
    pub error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<&'a str>,
}

pub fn print_json<T: Serialize>(value: &T) -> Result<(), String> {
    let encoded = serde_json::to_string(value).map_err(|e| format!("JSON encode error: {e}"))?;
    println!("{encoded}");
    Ok(())
}

pub fn print_auth_list_text(youtube: &[ChannelInfo], bilibili: &[ChannelInfo]) {
    if youtube.is_empty() && bilibili.is_empty() {
        println!("No authorized channels.");
        return;
    }
    for ch in youtube {
        println!("{}\t{}", ch.id, ch.name);
    }
    for ch in bilibili {
        println!("{}\t{}\t[bilibili]", ch.id, ch.name);
    }
}

pub fn print_job_text(view: &JobView) {
    let job = &view.job;
    println!("Job: {}", view.job_id);
    println!("Route: {}", view.route.as_str());
    println!("Mode: {}", job.mode.as_str());
    println!("Status: {}", job.status.as_str());
    println!("Attempt: {} (root: {})", job.attempt, job.root_job_id);
    if let Some(ref retry_of) = job.retry_of {
        println!("Retry of: {retry_of}");
    }
    if let Some(pct) = view.upload_percent {
        println!("Upload progress: {pct}%");
    } else {
        match job.progress.total_bytes {
            Some(total) => println!(
                "Progress: {}/{} bytes",
                job.progress.acknowledged_bytes, total
            ),
            None => println!("Progress: {} bytes", job.progress.acknowledged_bytes),
        }
    }
    match &job.creation {
        crate::queue::CreationState::None => println!("Creation: none"),
        crate::queue::CreationState::Unconfirmed => println!("Creation: unconfirmed"),
        crate::queue::CreationState::Known(id) => println!("Creation: known ({id})"),
    }
    if let Some(ref url) = view.studio_url {
        println!("Studio URL: {url}");
    }
    if let Some(ref url) = view.draft_url {
        println!("Bilibili draft: {url}");
    }
    if let Some(ref sched) = view.scheduled_publish_at {
        println!("Scheduled publish at: {sched}");
    }
    if let Some(ref reason) = view.pause_reason {
        println!("Pause reason: {reason:?}");
    }
    if view.blocked {
        println!("Blocked: true (wrong channel; retry/publish refused)");
    }
    if let Some(stage) = view.next_stage {
        println!("Next stage: {stage:?}");
    }
    if let Some(true) = view.ads_skipped {
        println!("Ads: skipped (permission unavailable)");
    }
    if job
        .checkpoint
        .as_ref()
        .and_then(|checkpoint| checkpoint.get("midrolls_skipped"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        println!("Mid-roll ads: skipped (video ineligible in YouTube Studio)");
    }
    if let Some(ref err) = job.error {
        println!("Error: {err}");
    }
    if let Some(ref lineage) = view.lineage
        && lineage.len() > 1
    {
        println!("Lineage: {}", lineage.join(" -> "));
    }
}

pub fn print_job_status_text(out: &JobStatusOutput) {
    print_job_text(&out.job);
    println!("Live verified: {}", out.live_status.live_verified);
    if let Some(pct) = out.live_status.upload_percent {
        println!("Live transfer: {pct}%");
    }
    if let Some(ref proc_state) = out.live_status.processing_state {
        println!("Processing: {proc_state}");
    }
    if let Some(ref pub_state) = out.live_status.publish_state {
        println!("Publish state: {pub_state}");
    }
    if let Some(ref sched) = out.live_status.scheduled_publish_at {
        println!("Live scheduled publish at: {sched}");
    }
    if let Some(ref note) = out.live_status.note {
        println!("Note: {note}");
    }
}

pub fn print_jobs_list_text(views: &[JobView]) {
    if views.is_empty() {
        println!("No jobs recorded.");
        return;
    }
    for view in views {
        let j = &view.job;
        let vid = view.video_id.as_deref().unwrap_or("-");
        let total = j
            .progress
            .total_bytes
            .map(|t| t.to_string())
            .unwrap_or_else(|| "?".to_string());
        println!(
            "{}\t{}\t{}\t{}\t{}/{}\t{}",
            view.job_id,
            view.route.as_str(),
            j.status.as_str(),
            j.mode.as_str(),
            j.progress.acknowledged_bytes,
            total,
            vid
        );
    }
}

pub fn print_queued_job_text(out: &QueuedJobOutput) {
    println!("Job ID: {}", out.job_id);
    println!("Route: {}", out.job.route.as_str());
    println!("Queue state: {}", out.queue_state);
    match &out.worker {
        WorkerReadiness::Idle { reason } => {
            println!("Job saved; queue is idle: {reason}");
        }
        WorkerReadiness::Unknown { reason } => {
            println!("Job saved; queue readiness unknown: {reason}");
        }
        WorkerReadiness::Started
        | WorkerReadiness::AlreadyRunning
        | WorkerReadiness::AlreadyFinished => {}
    }
    if let Some(ref retry_of) = out.retry_of {
        println!("Retry of: {retry_of}");
    }
}
