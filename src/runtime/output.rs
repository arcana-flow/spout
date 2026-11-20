use serde::Serialize;

use crate::auth::ChannelInfo;
use crate::queue::{Job, WorkerStartStatus};
use crate::upload::{self, Checkpoint, Stage};

use super::execution::parse_checkpoint;

#[derive(Debug, Clone, Serialize)]
pub struct AuthListOutput {
    pub channels: Vec<ChannelInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub job_id: String,
    pub video_id: Option<String>,
    pub studio_url: Option<String>,
    pub blocked: bool,
    pub next_stage: Option<Stage>,
    pub ads_skipped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lineage: Option<Vec<String>>,
    pub job: Job,
}

impl JobView {
    pub fn from_job(job: Job, lineage: Option<Vec<String>>) -> Self {
        let parsed_cp = parse_checkpoint(job.checkpoint.as_ref()).ok().flatten();
        let (cp_video_id, blocked, next_stage, ads_skipped) = match parsed_cp {
            Some(Checkpoint::Video {
                video_id,
                next_stage,
                ads_skipped,
            }) => (Some(video_id), false, Some(next_stage), Some(ads_skipped)),
            Some(Checkpoint::Blocked { video_id, .. }) => (Some(video_id), true, None, None),
            _ => (None, false, None, None),
        };

        let result_video_id = job
            .result
            .as_ref()
            .and_then(|r| r.get("video_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let video_id = job
            .creation
            .known_id()
            .map(str::to_string)
            .or(cp_video_id)
            .or(result_video_id);

        let result_studio_url = job
            .result
            .as_ref()
            .and_then(|r| r.get("studio_url"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let studio_url =
            result_studio_url.or_else(|| video_id.as_deref().map(upload::studio_edit_url));

        let result_ads_skipped = job
            .result
            .as_ref()
            .and_then(|r| r.get("ads_skipped"))
            .and_then(|v| v.as_bool());

        Self {
            job_id: job.id.clone(),
            video_id,
            studio_url,
            blocked,
            next_stage,
            ads_skipped: result_ads_skipped.or(ads_skipped),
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
pub struct QueuedJobOutput {
    pub job_id: String,
    pub saved: bool,
    pub queue_state: &'static str,
    pub worker: WorkerStartStatus,
    pub retry_of: Option<String>,
    pub job: JobView,
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorOutput<'a> {
    pub error: &'a str,
}

pub fn print_json<T: Serialize>(value: &T) -> Result<(), String> {
    let encoded = serde_json::to_string(value).map_err(|e| format!("JSON encode error: {e}"))?;
    println!("{encoded}");
    Ok(())
}

pub fn print_auth_list_text(channels: &[ChannelInfo]) {
    if channels.is_empty() {
        println!("No authorized channels.");
        return;
    }
    for ch in channels {
        println!("{}\t{}", ch.id, ch.name);
    }
}

pub fn print_job_text(view: &JobView) {
    let job = &view.job;
    println!("Job: {}", view.job_id);
    println!("Mode: {}", job.mode.as_str());
    println!("Status: {}", job.status.as_str());
    println!("Attempt: {} (root: {})", job.attempt, job.root_job_id);
    if let Some(ref retry_of) = job.retry_of {
        println!("Retry of: {retry_of}");
    }
    match job.progress.total_bytes {
        Some(total) => println!(
            "Progress: {}/{} bytes",
            job.progress.acknowledged_bytes, total
        ),
        None => println!("Progress: {} bytes", job.progress.acknowledged_bytes),
    }
    match &job.creation {
        crate::queue::CreationState::None => println!("Creation: none"),
        crate::queue::CreationState::Unconfirmed => println!("Creation: unconfirmed"),
        crate::queue::CreationState::Known(id) => println!("Creation: known ({id})"),
    }
    if let Some(ref url) = view.studio_url {
        println!("Studio URL: {url}");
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
    if let Some(ref err) = job.error {
        println!("Error: {err}");
    }
    if let Some(ref lineage) = view.lineage
        && lineage.len() > 1
    {
        println!("Lineage: {}", lineage.join(" -> "));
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
            "{}\t{}\t{}\t{}/{}\t{}",
            view.job_id,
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
    println!("Queue state: {}", out.queue_state);
    if let WorkerStartStatus::Idle { ref reason } = out.worker {
        println!("Job saved; queue is idle: {reason}");
    }
    if let Some(ref retry_of) = out.retry_of {
        println!("Retry of: {retry_of}");
    }
}
