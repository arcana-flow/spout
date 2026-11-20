pub mod execution;
pub mod output;

use std::env;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, ExitCode};
use std::time::Duration;

use serde_json::json;

use crate::auth::{self, AuthError, ChannelInfo, LoginOptions, WorkerReadyPayload};
use crate::cli::{
    AuthCommand, AuthLoginArgs, AuthWorkerArgs, Cli, Command, JobsCommand, Platform, RetryArgs,
    RetryReconciliation, SourceFileError, UploadArgs, UploadSourceSnapshots,
};
use crate::queue::{CheckedCreation, JobStatus, Queue, QueueError, WorkerStartStatus};
use crate::upload::YouTube;

use execution::{
    BlockedInfo, JobPayload, execute_upload_job, find_blocked_in_lineage, resolve_title,
};
use output::{
    AuthListOutput, ErrorOutput, JobView, JobsListOutput, QueuedJobOutput, print_auth_list_text,
    print_job_text, print_jobs_list_text, print_json, print_queued_job_text,
};

const DEFAULT_UPLOAD_BASE_URL: &str = "https://www.googleapis.com/upload/youtube/v3";
const DEFAULT_API_BASE_URL: &str = "https://www.googleapis.com/youtube/v3";
const DEFAULT_PARTNER_BASE_URL: &str = "https://www.googleapis.com/youtube/partner/v1";
const QUEUE_DIR_NAME: &str = "queue";

/// Runtime configuration loaded from local state and environment variables.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub queue_dir: PathBuf,
    pub upload_base_url: String,
    pub api_base_url: String,
    pub partner_base_url: String,
    pub default_content_owner: Option<String>,
    pub default_partner_scope: bool,
    pub chunk_size: Option<usize>,
    pub retry_base_delay: Option<Duration>,
    pub queue_worker_bin: Option<PathBuf>,
    pub queue_worker_ready_timeout: Option<Duration>,
}

impl RuntimeConfig {
    /// Resolves configuration from `auth::state_dir()` and optional environment overrides.
    pub fn from_env() -> Result<Self, RuntimeError> {
        let state_dir = auth::state_dir()?;
        let queue_dir = state_dir.join(QUEUE_DIR_NAME);

        let upload_base_url = non_empty_env("SPOUT_YOUTUBE_UPLOAD_BASE_URL")
            .unwrap_or_else(|| DEFAULT_UPLOAD_BASE_URL.to_string());
        let api_base_url = non_empty_env("SPOUT_YOUTUBE_API_BASE_URL")
            .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_string());
        let partner_base_url = non_empty_env("SPOUT_YOUTUBE_PARTNER_BASE_URL")
            .unwrap_or_else(|| DEFAULT_PARTNER_BASE_URL.to_string());
        let default_content_owner = non_empty_env("SPOUT_YOUTUBE_CONTENT_OWNER");
        let default_partner_scope = parse_bool_env("SPOUT_YOUTUBE_PARTNER_SCOPE")?;

        let chunk_size = parse_usize_env("SPOUT_YOUTUBE_CHUNK_SIZE")?;
        let retry_base_delay =
            parse_u64_env("SPOUT_YOUTUBE_RETRY_BASE_DELAY_MS")?.map(Duration::from_millis);
        let queue_worker_bin = non_empty_env("SPOUT_QUEUE_WORKER_BIN").map(PathBuf::from);
        let queue_worker_ready_timeout =
            parse_u64_env("SPOUT_QUEUE_WORKER_READY_TIMEOUT_MS")?.map(Duration::from_millis);

        Ok(Self {
            queue_dir,
            upload_base_url,
            api_base_url,
            partner_base_url,
            default_content_owner,
            default_partner_scope,
            chunk_size,
            retry_base_delay,
            queue_worker_bin,
            queue_worker_ready_timeout,
        })
    }

    /// Constructs a `YouTube` upload client from this configuration.
    pub fn build_youtube_client(&self, token: impl Into<String>) -> YouTube {
        let mut yt = YouTube::with_base_urls(
            token,
            &self.upload_base_url,
            &self.api_base_url,
            &self.partner_base_url,
        );
        if let Some(chunk_size) = self.chunk_size {
            yt = yt.with_chunk_size(chunk_size);
        }
        if let Some(delay) = self.retry_base_delay {
            yt = yt.with_retry_base_delay(delay);
        }
        yt
    }
}

/// Errors produced by the Spout CLI runtime adapter.
#[derive(Debug)]
pub enum RuntimeError {
    Auth(AuthError),
    Queue(QueueError),
    Source(SourceFileError),
    InvalidInput(String),
    BlockedJob(BlockedInfo),
    Io(io::Error),
    Internal(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(err) => write!(f, "{err}"),
            Self::Queue(err) => write!(f, "{err}"),
            Self::Source(err) => write!(f, "{err}"),
            Self::InvalidInput(msg) => write!(f, "{msg}"),
            Self::BlockedJob(info) => write!(
                f,
                "cannot retry or publish blocked job (video {} belongs to channel {}, expected {}): {}",
                info.video_id, info.actual_channel_id, info.expected_channel_id, info.reason
            ),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Internal(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Auth(err) => Some(err),
            Self::Queue(err) => Some(err),
            Self::Source(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::InvalidInput(_) | Self::BlockedJob(_) | Self::Internal(_) => None,
        }
    }
}

impl From<AuthError> for RuntimeError {
    fn from(err: AuthError) -> Self {
        Self::Auth(err)
    }
}

impl From<QueueError> for RuntimeError {
    fn from(err: QueueError) -> Self {
        Self::Queue(err)
    }
}

impl From<SourceFileError> for RuntimeError {
    fn from(err: SourceFileError) -> Self {
        Self::Source(err)
    }
}

impl From<io::Error> for RuntimeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Entry point executing a parsed `Cli` command.
pub fn run_cli(cli: Cli) -> ExitCode {
    let is_auth_worker = matches!(cli.command, Command::AuthWorker(_));
    let json_mode = cli.json;

    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            if is_auth_worker {
                // `auth::login_worker` already writes structured error JSON to stdout when
                // `!ready_emitted`; avoid writing a second document to stdout.
                eprintln!("error: {err}");
            } else if json_mode {
                let msg = err.to_string();
                if let Ok(encoded) = serde_json::to_string(&ErrorOutput { error: &msg }) {
                    eprintln!("{encoded}");
                } else {
                    eprintln!("{err}");
                }
            } else {
                eprintln!("error: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> Result<ExitCode, RuntimeError> {
    let config = RuntimeConfig::from_env()?;
    let json_mode = cli.json;

    match cli.command {
        Command::Auth(auth_args) => match auth_args.command {
            AuthCommand::Login(args) => handle_auth_login(&config, args, json_mode),
            AuthCommand::List => handle_auth_list(json_mode),
        },
        Command::AuthWorker(args) => handle_auth_worker(args),
        Command::Upload(args) => handle_upload(&config, args, json_mode),
        Command::Jobs(jobs_args) => match jobs_args.command {
            JobsCommand::List => handle_jobs_list(&config, json_mode),
            JobsCommand::Inspect(id_args) => {
                handle_jobs_inspect(&config, &id_args.job_id, json_mode)
            }
            JobsCommand::Wait(id_args) => handle_jobs_wait(&config, &id_args.job_id, json_mode),
            JobsCommand::Cancel(id_args) => handle_jobs_cancel(&config, &id_args.job_id, json_mode),
            JobsCommand::Retry(retry_args) => handle_jobs_retry(&config, retry_args, json_mode),
        },
        Command::QueueWorker => handle_queue_worker(&config),
    }
}

/// Resolves an authorized channel by exact channel ID or unique channel name.
pub fn resolve_channel(
    requested: Option<&str>,
    channels: &[ChannelInfo],
) -> Result<ChannelInfo, RuntimeError> {
    if channels.is_empty() {
        return Err(RuntimeError::InvalidInput(
            "no authorized channels found; run `spout auth login` first".to_string(),
        ));
    }

    let Some(raw) = requested else {
        if channels.len() == 1 {
            return Ok(channels[0].clone());
        }
        return Err(RuntimeError::InvalidInput(format!(
            "multiple authorized channels found ({}); specify --channel <NAME_OR_ID>",
            format_channel_choices(channels)
        )));
    };

    let selector = raw.trim();
    if selector.is_empty() {
        return Err(RuntimeError::InvalidInput(
            "--channel must not be empty".to_string(),
        ));
    }

    if let Some(exact_id) = channels.iter().find(|ch| ch.id == selector) {
        return Ok(exact_id.clone());
    }

    let name_matches: Vec<&ChannelInfo> =
        channels.iter().filter(|ch| ch.name == selector).collect();
    match name_matches.len() {
        1 => Ok(name_matches[0].clone()),
        0 => Err(RuntimeError::InvalidInput(format!(
            "authorized channel '{selector}' not found (available: {})",
            format_channel_choices(channels)
        ))),
        _ => {
            let owned: Vec<ChannelInfo> = name_matches.into_iter().cloned().collect();
            Err(RuntimeError::InvalidInput(format!(
                "channel name '{selector}' is ambiguous ({}); specify the exact channel ID",
                format_channel_choices(&owned)
            )))
        }
    }
}

fn format_channel_choices(channels: &[ChannelInfo]) -> String {
    channels
        .iter()
        .map(|c| format!("{} ({})", c.name, c.id))
        .collect::<Vec<_>>()
        .join(", ")
}

fn handle_auth_login(
    config: &RuntimeConfig,
    args: AuthLoginArgs,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let options = build_login_options(
        args.partner || config.default_partner_scope,
        args.channel_id,
        args.timeout_secs.map(Duration::from_secs),
    )?;

    if json_mode {
        let authorization_url = auth::login_detached(options)?;
        print_json(&WorkerReadyPayload { authorization_url }).map_err(RuntimeError::Internal)?;
        return Ok(ExitCode::SUCCESS);
    }

    let result = auth::login_foreground(
        options,
        |url| {
            println!("Open this URL in your browser to authorize Spout:\n{url}");
            let _ = io::stdout().flush();
        },
        select_channel_interactively,
    )?;

    println!(
        "Authorized channel: {} ({})",
        result.channel.name, result.channel.id
    );
    Ok(ExitCode::SUCCESS)
}

fn handle_auth_worker(args: AuthWorkerArgs) -> Result<ExitCode, RuntimeError> {
    let options = build_login_options(
        args.partner,
        args.channel_id,
        args.timeout_ms.map(Duration::from_millis),
    )?;
    auth::login_worker(options)?;
    Ok(ExitCode::SUCCESS)
}

fn build_login_options(
    partner_scope: bool,
    channel_id: Option<String>,
    timeout: Option<Duration>,
) -> Result<LoginOptions, RuntimeError> {
    let normalized_channel = match channel_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(RuntimeError::InvalidInput(
                    "--channel-id must not be empty".to_string(),
                ));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    let mut options = LoginOptions {
        partner_scope,
        channel_id: normalized_channel,
        ..LoginOptions::default()
    };
    if let Some(t) = timeout {
        if t.is_zero() {
            return Err(RuntimeError::InvalidInput(
                "timeout must be greater than zero".to_string(),
            ));
        }
        options.timeout = t;
    }
    Ok(options)
}

fn select_channel_interactively(channels: &[ChannelInfo]) -> Result<usize, AuthError> {
    if channels.is_empty() {
        return Err(AuthError::NoChannel);
    }
    let summary = format_channel_choices(channels);
    eprintln!("Multiple YouTube channels found:");
    for (idx, ch) in channels.iter().enumerate() {
        eprintln!("  [{}] {} ({})", idx + 1, ch.name, ch.id);
    }
    eprint!("Select channel [1-{}]: ", channels.len());
    let _ = io::stderr().flush();

    let mut line = String::new();
    let read = io::stdin().lock().read_line(&mut line)?;
    if read == 0 {
        return Err(AuthError::AmbiguousChannel(summary));
    }
    let choice = line
        .trim()
        .parse::<usize>()
        .map_err(|_| AuthError::InvalidSelection)?;
    if choice == 0 || choice > channels.len() {
        return Err(AuthError::InvalidSelection);
    }
    Ok(choice - 1)
}

fn handle_auth_list(json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let channels = auth::list_channels()?;
    if json_mode {
        print_json(&AuthListOutput { channels }).map_err(RuntimeError::Internal)?;
    } else {
        print_auth_list_text(&channels);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_upload(
    config: &RuntimeConfig,
    args: UploadArgs,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    if args.platform != Platform::YouTube {
        return Err(RuntimeError::InvalidInput(
            "unsupported upload platform".to_string(),
        ));
    }

    let channels = auth::list_channels()?;
    let channel = resolve_channel(args.channel.as_deref(), &channels)?;
    let snapshots = UploadSourceSnapshots::from_upload_args(&args)?;
    let title = resolve_title(args.title, &snapshots.video.canonical_path)
        .map_err(RuntimeError::InvalidInput)?;
    let description = args.description.unwrap_or_default();
    let content_owner = match args.content_owner {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(RuntimeError::InvalidInput(
                    "--content-owner must not be empty".to_string(),
                ));
            }
            Some(trimmed.to_string())
        }
        None => config.default_content_owner.clone(),
    };

    let payload = JobPayload {
        platform: args.platform,
        channel_id: channel.id,
        channel_name: channel.name,
        title,
        description,
        category_id: None,
        visibility: args.visibility,
        ad_slots: args.ad_slots,
        content_owner,
        snapshots,
    };
    let payload_val = serde_json::to_value(&payload)
        .map_err(|e| RuntimeError::Internal(format!("failed to serialize job payload: {e}")))?;

    let queue = Queue::open(&config.queue_dir)?;

    if args.background {
        let job = queue.enqueue(payload_val)?;
        let ensure = ensure_queue_worker(&queue, &job.id, config)?;
        let latest = queue.get(&job.id)?.unwrap_or(job);
        return emit_queued_result(latest, ensure.status, None, json_mode);
    }

    let running = queue.start_foreground(payload_val)?;
    let mut progress_printer = |ack: u64, total: u64| {
        if !json_mode {
            eprintln!("Uploaded {ack}/{total} bytes");
        }
    };
    let cb: Option<&mut dyn FnMut(u64, u64)> = if json_mode {
        None
    } else {
        Some(&mut progress_printer)
    };

    let completed = running.execute(|rj| execute_upload_job(rj, config, cb))?;
    let view = JobView::from_job(completed.clone(), None);
    if json_mode {
        print_json(&view).map_err(RuntimeError::Internal)?;
    } else {
        print_job_text(&view);
    }

    if completed.status == JobStatus::Succeeded {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn handle_jobs_list(config: &RuntimeConfig, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(&config.queue_dir)?;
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

fn handle_jobs_inspect(
    config: &RuntimeConfig,
    job_id: &str,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(&config.queue_dir)?;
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

fn handle_jobs_wait(
    config: &RuntimeConfig,
    job_id: &str,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(&config.queue_dir)?;
    let job = queue.wait(job_id, None)?;
    let view = JobView::from_job(job, None);
    if json_mode {
        print_json(&view).map_err(RuntimeError::Internal)?;
    } else {
        print_job_text(&view);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_jobs_cancel(
    config: &RuntimeConfig,
    job_id: &str,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(&config.queue_dir)?;
    let job = queue.cancel(job_id)?;
    let view = JobView::from_job(job, None);
    if json_mode {
        print_json(&view).map_err(RuntimeError::Internal)?;
    } else {
        print_job_text(&view);
    }
    Ok(ExitCode::SUCCESS)
}

fn handle_jobs_retry(
    config: &RuntimeConfig,
    args: RetryArgs,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(&config.queue_dir)?;
    let _existing = queue
        .get(&args.job_id)?
        .ok_or_else(|| QueueError::JobNotFound(args.job_id.clone()))?;
    let lineage = queue.retry_lineage(&args.job_id)?;
    if let Some(blocked) = find_blocked_in_lineage(&lineage) {
        return Err(RuntimeError::BlockedJob(blocked));
    }

    let retried = match args.reconciliation_mode() {
        None => queue.retry(&args.job_id)?,
        Some(RetryReconciliation::ConfirmedNoVideo) => {
            queue.retry_checked(&args.job_id, CheckedCreation::NotCreated)?
        }
        Some(RetryReconciliation::VerifiedVideoId(video_id)) => {
            let trimmed = video_id.trim();
            if trimmed.is_empty() {
                return Err(RuntimeError::InvalidInput(
                    "--verified-video-id must not be empty".to_string(),
                ));
            }
            queue.retry_checked(&args.job_id, CheckedCreation::Known(trimmed.to_string()))?
        }
    };

    let ensure = ensure_queue_worker(&queue, &retried.id, config)?;
    let latest = queue.get(&retried.id)?.unwrap_or(retried);
    emit_queued_result(latest, ensure.status, Some(args.job_id), json_mode)
}

fn handle_queue_worker(config: &RuntimeConfig) -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(&config.queue_dir)?;
    let summary = queue.run_worker(|running| execute_upload_job(running, config, None))?;
    let _ = json!({
        "acquired_lock": summary.acquired_lock,
        "jobs_processed": summary.jobs_processed,
    });
    Ok(ExitCode::SUCCESS)
}

fn ensure_queue_worker(
    queue: &Queue,
    job_id: &str,
    config: &RuntimeConfig,
) -> Result<crate::queue::EnsureWorkerResult, RuntimeError> {
    let exe = match &config.queue_worker_bin {
        Some(path) => path.clone(),
        None => env::current_exe()?,
    };
    let mut cmd = ProcessCommand::new(exe);
    cmd.arg("_queue-worker");

    let res = match config.queue_worker_ready_timeout {
        Some(timeout) => queue.ensure_worker_with_timeout(job_id, &mut cmd, timeout)?,
        None => queue.ensure_worker(job_id, &mut cmd)?,
    };
    Ok(res)
}

fn emit_queued_result(
    job: crate::queue::Job,
    worker: WorkerStartStatus,
    retry_of: Option<String>,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let ready = matches!(
        worker,
        WorkerStartStatus::Started
            | WorkerStartStatus::AlreadyRunning
            | WorkerStartStatus::AlreadyFinished
    );
    let queue_state = if ready { "ready" } else { "idle" };
    let job_id = job.id.clone();
    let out = QueuedJobOutput {
        job_id,
        saved: true,
        queue_state,
        worker,
        retry_of,
        job: JobView::from_job(job, None),
    };

    if json_mode {
        print_json(&out).map_err(RuntimeError::Internal)?;
    } else {
        print_queued_job_text(&out);
    }

    if ready {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_bool_env(name: &str) -> Result<bool, RuntimeError> {
    let Some(raw) = non_empty_env(name) else {
        return Ok(false);
    };
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => Err(RuntimeError::InvalidInput(format!(
            "invalid boolean value for {name}: {raw}"
        ))),
    }
}

fn parse_usize_env(name: &str) -> Result<Option<usize>, RuntimeError> {
    let Some(raw) = non_empty_env(name) else {
        return Ok(None);
    };
    raw.parse::<usize>()
        .map(Some)
        .map_err(|_| RuntimeError::InvalidInput(format!("invalid integer for {name}: {raw}")))
}

fn parse_u64_env(name: &str) -> Result<Option<u64>, RuntimeError> {
    let Some(raw) = non_empty_env(name) else {
        return Ok(None);
    };
    raw.parse::<u64>()
        .map(Some)
        .map_err(|_| RuntimeError::InvalidInput(format!("invalid integer for {name}: {raw}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{FileTimestamp, SourceFileSnapshot};
    use crate::queue::{CreationState, JobMode, JobProgress};
    use crate::upload::Stage;

    fn sample_channels() -> Vec<ChannelInfo> {
        vec![
            ChannelInfo {
                id: "UC_1".to_string(),
                name: "Main".to_string(),
            },
            ChannelInfo {
                id: "UC_2".to_string(),
                name: "Dup".to_string(),
            },
            ChannelInfo {
                id: "UC_3".to_string(),
                name: "Dup".to_string(),
            },
        ]
    }

    #[test]
    fn resolves_channel_by_id_unique_name_and_rejects_ambiguous() {
        let channels = sample_channels();
        assert_eq!(resolve_channel(Some("UC_3"), &channels).unwrap().id, "UC_3");
        assert_eq!(resolve_channel(Some("Main"), &channels).unwrap().id, "UC_1");
        let err = resolve_channel(Some("Dup"), &channels).unwrap_err();
        assert!(err.to_string().contains("ambiguous"));
        assert!(resolve_channel(None, &channels).is_err());
        assert_eq!(resolve_channel(None, &channels[..1]).unwrap().id, "UC_1");
    }

    #[test]
    fn resolves_reconciled_video_checkpoint_to_post_upload_stage() {
        let payload = JobPayload {
            platform: Platform::YouTube,
            channel_id: "UC_1".to_string(),
            channel_name: "Main".to_string(),
            title: "Demo".to_string(),
            description: String::new(),
            category_id: None,
            visibility: crate::cli::Visibility::Public,
            ad_slots: vec![],
            content_owner: None,
            snapshots: UploadSourceSnapshots {
                video: SourceFileSnapshot {
                    canonical_path: PathBuf::from("/tmp/v.mp4"),
                    size_bytes: 100,
                    modified: Some(FileTimestamp { secs: 1, nanos: 0 }),
                },
                thumbnail: Some(SourceFileSnapshot {
                    canonical_path: PathBuf::from("/tmp/t.png"),
                    size_bytes: 50,
                    modified: Some(FileTimestamp { secs: 1, nanos: 0 }),
                }),
            },
        };
        let job = crate::queue::Job {
            seq: 1,
            id: "job_1".to_string(),
            mode: JobMode::Background,
            status: JobStatus::Queued,
            payload: serde_json::to_value(&payload).unwrap(),
            checkpoint: Some(serde_json::to_value(crate::upload::Checkpoint::Unconfirmed).unwrap()),
            result: None,
            error: None,
            progress: JobProgress {
                acknowledged_bytes: 100,
                total_bytes: Some(100),
            },
            creation: CreationState::Known("vid_99".to_string()),
            cancel_requested: false,
            retry_of: Some("job_0".to_string()),
            root_job_id: "job_0".to_string(),
            attempt: 2,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            started_at: None,
            finished_at: None,
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        };

        let cp = execution::resolve_initial_checkpoint(&job, &payload).unwrap();
        assert_eq!(
            cp,
            crate::upload::Checkpoint::Video {
                video_id: "vid_99".to_string(),
                next_stage: Stage::Thumbnail,
                ads_skipped: false,
            }
        );
    }
}
