use std::process::ExitCode;

use crate::cli::{JobStatusArgs, JobsCommand, RetryArgs, RetryReconciliation, UploadRoute};
use crate::queue::{CheckedCreation, CreationState, Queue, QueueError};
use crate::studio::LiveStatusReport;
use crate::studio::bridge::StudioBridgeConfig;
use crate::studio::cdp::validate_local_cdp_url;
use crate::studio::orchestrator::{check_unconfirmed_evidence, query_studio_live_status};
use crate::studio::validator::is_valid_video_id;

use super::execution::{
    JobPayload, job_route, prepare_retry_checkpoint, resolve_studio_checkpoint,
};
use super::output::{
    JobStatusOutput, JobView, JobsListOutput, print_job_status_text, print_job_text,
    print_jobs_list_text, print_json,
};
use super::{RuntimeError, WorkerSpawnConfig, finalize_queued_job, queue_dir};

pub(super) fn handle(command: JobsCommand, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    match command {
        JobsCommand::List => handle_jobs_list(json_mode),
        JobsCommand::Inspect(id_args) => handle_jobs_inspect(&id_args.job_id, json_mode),
        JobsCommand::Status(status_args) => handle_jobs_status(status_args, json_mode),
        JobsCommand::Wait(id_args) => handle_jobs_wait(&id_args.job_id, json_mode),
        JobsCommand::Cancel(id_args) => handle_jobs_cancel(&id_args.job_id, json_mode),
        JobsCommand::Retry(retry_args) => handle_jobs_retry(retry_args, json_mode),
    }
}

fn handle_jobs_list(json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(queue_dir()?)?;
    let jobs = queue.list()?;
    let views: Vec<JobView> = jobs
        .into_iter()
        .map(|j| JobView::from_job(j, None))
        .collect();
    if json_mode {
        print_json(&JobsListOutput { jobs: views }).map_err(RuntimeError::Internal)?;
    } else {
        print_jobs_list_text(&views);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_jobs_inspect(job_id: &str, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(queue_dir()?)?;
    let job = queue
        .get(job_id)?
        .ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;
    let lineage_ids: Vec<String> = queue
        .retry_lineage(job_id)?
        .into_iter()
        .map(|j| j.id)
        .collect();
    let view = JobView::from_job(job, Some(lineage_ids));
    if json_mode {
        print_json(&view).map_err(RuntimeError::Internal)?;
    } else {
        print_job_text(&view);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_jobs_status(args: JobStatusArgs, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(queue_dir()?)?;
    let job = queue
        .get(&args.job_id)?
        .ok_or_else(|| QueueError::JobNotFound(args.job_id.clone()))?;
    let lineage_ids: Vec<String> = queue
        .retry_lineage(&args.job_id)?
        .into_iter()
        .map(|j| j.id)
        .collect();
    let view = JobView::from_job(job.clone(), Some(lineage_ids));
    let route = view.route;

    let live_status = match route {
        UploadRoute::Api | UploadRoute::Upos => LiveStatusReport {
            live_verified: false,
            cdp_url: None,
            tab_id: None,
            channel_id: serde_json::from_value::<JobPayload>(job.payload.clone())
                .ok()
                .map(|p| p.channel_id),
            video_id: view.video_id.clone(),
            studio_url: view.studio_url.clone(),
            upload_percent: None,
            processing_state: None,
            publish_state: Some(job.status.as_str().to_string()),
            visibility: None,
            scheduled_publish_at: None,
            checks_state: None,
            note: Some(
                if route == UploadRoute::Upos {
                    "Bilibili UPOS route job; live Studio browser query does not apply (showing persisted state)"
                } else {
                    "API route job; live Studio browser query does not apply (showing persisted state)"
                }
                .to_string(),
            ),
        },
        UploadRoute::Studio => {
            let payload = serde_json::from_value::<JobPayload>(job.payload.clone()).ok();
            let studio_cp = payload.as_ref().map(|p| resolve_studio_checkpoint(&job, p));
            let cdp_override = match args.cdp_url.as_deref() {
                Some(raw) => Some(validate_local_cdp_url(raw).map_err(RuntimeError::InvalidInput)?),
                None => None,
            };
            let target_cdp = cdp_override
                .or_else(|| payload.as_ref().and_then(|p| p.cdp_url.clone()))
                .or_else(|| studio_cp.as_ref().map(|c| c.cdp_url.clone()))
                .filter(|s| !s.is_empty());
            let channel_id = payload
                .as_ref()
                .map(|p| p.channel_id.clone())
                .unwrap_or_default();
            let tab_id = studio_cp.as_ref().and_then(|c| c.tab_id.clone());

            let target = target_cdp.map(|url| {
                (
                    url,
                    StudioBridgeConfig::from_env().and_then(|config| config.spawn()),
                )
            });
            match target {
                Some((cdp_url, Ok(mut bridge))) => query_studio_live_status(
                    &cdp_url,
                    &channel_id,
                    tab_id.as_deref(),
                    view.video_id.as_deref(),
                    &mut bridge,
                ),
                Some((cdp_url, Err(err))) => LiveStatusReport {
                    live_verified: false,
                    cdp_url: Some(cdp_url),
                    tab_id,
                    channel_id: Some(channel_id),
                    video_id: view.video_id.clone(),
                    studio_url: view.studio_url.clone(),
                    upload_percent: view.upload_percent,
                    processing_state: None,
                    publish_state: None,
                    visibility: None,
                    scheduled_publish_at: view.scheduled_publish_at.clone(),
                    checks_state: None,
                    note: Some(format!(
                        "Studio live status unavailable ({err}); persisted job history retained"
                    )),
                },
                None => LiveStatusReport {
                    live_verified: false,
                    cdp_url: None,
                    tab_id,
                    channel_id: Some(channel_id),
                    video_id: view.video_id.clone(),
                    studio_url: view.studio_url.clone(),
                    upload_percent: view.upload_percent,
                    processing_state: None,
                    publish_state: None,
                    visibility: None,
                    scheduled_publish_at: view.scheduled_publish_at.clone(),
                    checks_state: None,
                    note: Some(
                        "no CDP endpoint recorded for job; persisted job history retained"
                            .to_string(),
                    ),
                },
            }
        }
    };

    let out = JobStatusOutput {
        job_id: view.job_id.clone(),
        route,
        status: job.status,
        video_id: view.video_id.clone(),
        studio_url: view.studio_url.clone(),
        receipt: view.receipt.clone(),
        live_status,
        job: view,
    };

    if json_mode {
        print_json(&out).map_err(RuntimeError::Internal)?;
    } else {
        print_job_status_text(&out);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_jobs_wait(job_id: &str, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(queue_dir()?)?;
    let job = queue.wait(job_id, None)?;
    let view = JobView::from_job(job, None);
    if json_mode {
        print_json(&view).map_err(RuntimeError::Internal)?;
    } else {
        print_job_text(&view);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_jobs_cancel(job_id: &str, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(queue_dir()?)?;
    let job = queue.cancel(job_id)?;
    let view = JobView::from_job(job, None);
    if json_mode {
        print_json(&view).map_err(RuntimeError::Internal)?;
    } else {
        print_job_text(&view);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_jobs_retry(args: RetryArgs, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let spawn_cfg = WorkerSpawnConfig::from_env()?;
    let mut confirmed_no_video = false;
    let mut checked = match args.reconciliation_mode() {
        None => None,
        Some(RetryReconciliation::ConfirmedNoVideo) => {
            confirmed_no_video = true;
            Some(CheckedCreation::NotCreated)
        }
        Some(RetryReconciliation::VerifiedVideoId(video_id)) => {
            let trimmed = video_id.trim();
            if trimmed.is_empty() {
                return Err(RuntimeError::InvalidInput(
                    "--verified-video-id must not be empty".to_string(),
                ));
            }
            Some(CheckedCreation::Known(trimmed.to_string()))
        }
    };

    let queue = Queue::open(queue_dir()?)?;
    let mut discovered_draft_id: Option<String> = None;
    let mut submission_confirmed_override = false;

    // For unconfirmed or post-file Studio jobs retried without manual flags:
    // - If pre-submit and already bound to its original tab + draft video ID, resume that same
    //   draft without clearing `CreationState::Unconfirmed`.
    // - Otherwise run a read-only check on the original tab and target channel. A title match alone
    //   is rejected; unresolved outcomes stay pending confirmation without creating a duplicate video.
    if checked.is_none()
        && let Some(source) = queue.get(&args.job_id)?
        && job_route(&source) == UploadRoute::Studio
        && let Ok(payload) = serde_json::from_value::<JobPayload>(source.payload.clone())
    {
        let cp = resolve_studio_checkpoint(&source, &payload);
        let post_file = source.creation == CreationState::Unconfirmed
            || cp.phase.rank() >= crate::studio::StudioPhase::Transferring.rank();
        if post_file {
            if cp.phase.rank() < crate::studio::StudioPhase::SubmissionUnconfirmed.rank()
                && cp.tab_id.is_some()
                && cp.draft_video_id.is_some()
            {
                checked = Some(CheckedCreation::ResumeUnconfirmed);
            } else if !cp.cdp_url.is_empty()
                && let Ok(cfg) = StudioBridgeConfig::from_env()
                && let Ok(mut bridge) = cfg.spawn()
            {
                let filename = payload
                    .snapshots
                    .video
                    .canonical_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                match check_unconfirmed_evidence(
                    &cp.cdp_url,
                    &payload.channel_id,
                    cp.tab_id.as_deref(),
                    cp.draft_video_id.as_deref(),
                    &cp.task_token,
                    filename,
                    &payload.title,
                    &mut bridge,
                ) {
                    Ok(ev) => {
                        if ev.task_linked
                            && !ev.title_match_only
                            && ev.channel_id.as_deref() == Some(payload.channel_id.as_str())
                            && let Some(vid) =
                                ev.video_id.as_deref().filter(|v| is_valid_video_id(v))
                            && cp
                                .draft_video_id
                                .as_deref()
                                .is_none_or(|bound| bound == vid)
                        {
                            if ev.submission_confirmed {
                                checked = Some(CheckedCreation::Known(vid.to_string()));
                                submission_confirmed_override = true;
                            } else if cp.tab_id.is_some()
                                && cp.phase.rank()
                                    < crate::studio::StudioPhase::SubmissionUnconfirmed.rank()
                            {
                                checked = Some(CheckedCreation::ResumeUnconfirmed);
                                discovered_draft_id = Some(vid.to_string());
                            }
                        }
                    }
                    Err(err) => {
                        return Err(RuntimeError::InvalidInput(format!(
                            "cannot verify unconfirmed Studio job {} before retry ({err}); approve Chrome remote debugging or retry explicitly with --verified-video-id <VIDEO_ID> or --confirmed-no-video",
                            args.job_id
                        )));
                    }
                }
            }
        }
    }

    let audience_override = args.audience;
    let retried = queue.retry_with(
        &args.job_id,
        checked,
        |source, lineage, next_creation, default_cp| {
            prepare_retry_checkpoint(
                source,
                lineage,
                next_creation,
                default_cp,
                confirmed_no_video,
                audience_override,
                discovered_draft_id.as_deref(),
                submission_confirmed_override,
            )
        },
    )?;

    finalize_queued_job(&queue, retried, Some(args.job_id), &spawn_cfg, json_mode)
}
