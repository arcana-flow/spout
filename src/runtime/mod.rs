pub mod execution;
pub mod output;

use std::env;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, ExitCode};
use std::time::Duration;

use serde::Serialize;

use crate::auth::{self, AuthError, ChannelInfo, LoginOptions, WorkerReadyPayload};
use crate::cli::{
    AuthCommand, AuthLoginArgs, AuthWorkerArgs, Cli, Command, JobStatusArgs, JobsCommand, Platform,
    RetryArgs, RetryReconciliation, SourceFileError, UploadArgs, UploadRoute,
    UploadSourceSnapshots,
};
use crate::queue::{
    CheckedCreation, CreationState, EnsureWorkerResult, Job, JobStatus, Queue, QueueError,
};
use crate::studio::LiveStatusReport;
use crate::studio::bridge::StudioBridgeConfig;
use crate::studio::cdp::{resolve_cdp_endpoint, validate_local_cdp_url};
use crate::studio::models::ModelRolesConfig;
use crate::studio::orchestrator::{check_unconfirmed_evidence, query_studio_live_status};
use crate::studio::schedule::parse_publish_at;
use crate::studio::validator::{is_valid_channel_id, is_valid_video_id};
use crate::upload::YouTube;

use execution::{
    BlockedInfo, JobPayload, ProgressCallback, execute_upload_job, job_route,
    prepare_retry_checkpoint, resolve_studio_checkpoint, resolve_title,
};
use output::{
    AuthListOutput, ErrorOutput, JobStatusOutput, JobView, JobsListOutput, QueuedJobOutput,
    WorkerReadiness, print_auth_list_text, print_job_status_text, print_job_text,
    print_jobs_list_text, print_json, print_queued_job_text,
};

const DEFAULT_UPLOAD_BASE_URL: &str = "https://www.googleapis.com/upload/youtube/v3";
const DEFAULT_API_BASE_URL: &str = "https://www.googleapis.com/youtube/v3";
const DEFAULT_PARTNER_BASE_URL: &str = "https://www.googleapis.com/youtube/partner/v1";
const QUEUE_DIR_NAME: &str = "queue";

const MAX_AUTH_TIMEOUT_SECS: u64 = 3_600;
const MAX_AUTH_TIMEOUT_MS: u64 = MAX_AUTH_TIMEOUT_SECS * 1_000;
const MAX_WORKER_READY_TIMEOUT_MS: u64 = 300_000;
const MAX_RETRY_BASE_DELAY_MS: u64 = 30_000;
const MAX_CHUNK_SIZE_BYTES: usize = 64 * 1024 * 1024;

/// YouTube upload/post-upload client configuration loaded only when executing uploads.
#[derive(Debug, Clone)]
pub struct UploadClientConfig {
    pub upload_base_url: String,
    pub api_base_url: String,
    pub partner_base_url: String,
    pub chunk_size: Option<usize>,
    pub retry_base_delay: Option<Duration>,
}

impl UploadClientConfig {
    /// Loads upload/post-upload client settings from environment variables.
    pub fn from_env() -> Result<Self, RuntimeError> {
        let upload_base_url = non_empty_env("SPOUT_YOUTUBE_UPLOAD_BASE_URL")
            .unwrap_or_else(|| DEFAULT_UPLOAD_BASE_URL.to_string());
        let api_base_url = non_empty_env("SPOUT_YOUTUBE_API_BASE_URL")
            .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_string());
        let partner_base_url = non_empty_env("SPOUT_YOUTUBE_PARTNER_BASE_URL")
            .unwrap_or_else(|| DEFAULT_PARTNER_BASE_URL.to_string());
        let chunk_size =
            parse_bounded_usize_env("SPOUT_YOUTUBE_CHUNK_SIZE", 1, MAX_CHUNK_SIZE_BYTES)?;
        let retry_base_delay = parse_bounded_u64_env(
            "SPOUT_YOUTUBE_RETRY_BASE_DELAY_MS",
            0,
            MAX_RETRY_BASE_DELAY_MS,
        )?
        .map(Duration::from_millis);

        Ok(Self {
            upload_base_url,
            api_base_url,
            partner_base_url,
            chunk_size,
            retry_base_delay,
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

/// Background worker spawn configuration loaded only when starting background/retry jobs.
#[derive(Debug, Clone, Default)]
pub struct WorkerSpawnConfig {
    pub queue_worker_bin: Option<PathBuf>,
    pub queue_worker_ready_timeout: Option<Duration>,
}

impl WorkerSpawnConfig {
    /// Loads background worker spawn overrides from environment variables.
    pub fn from_env() -> Result<Self, RuntimeError> {
        let queue_worker_bin = non_empty_env("SPOUT_QUEUE_WORKER_BIN").map(PathBuf::from);
        let queue_worker_ready_timeout = parse_bounded_u64_env(
            "SPOUT_QUEUE_WORKER_READY_TIMEOUT_MS",
            1,
            MAX_WORKER_READY_TIMEOUT_MS,
        )?
        .map(Duration::from_millis);

        Ok(Self {
            queue_worker_bin,
            queue_worker_ready_timeout,
        })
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
    PostPersist { job_id: String, message: String },
    Io(io::Error),
    Internal(String),
}

impl RuntimeError {
    /// Returns the persisted job ID if the failure occurred after persisting a job record.
    pub fn persisted_job_id(&self) -> Option<&str> {
        match self {
            Self::PostPersist { job_id, .. } => Some(job_id.as_str()),
            _ => None,
        }
    }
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
            Self::PostPersist { job_id, message } => {
                write!(f, "job {job_id}: {message}")
            }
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
            Self::InvalidInput(_)
            | Self::BlockedJob(_)
            | Self::PostPersist { .. }
            | Self::Internal(_) => None,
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

#[derive(Serialize)]
struct AuthWorkerErrorJson<'a> {
    error: &'a str,
}

/// Entry point executing a parsed `Cli` command.
pub fn run_cli(cli: Cli) -> ExitCode {
    let is_auth_worker = matches!(cli.command, Command::AuthWorker(_));
    let json_mode = cli.json;

    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            if is_auth_worker {
                emit_auth_worker_error(&err.to_string());
            } else if json_mode {
                let msg = err.to_string();
                let payload = ErrorOutput {
                    error: &msg,
                    job_id: err.persisted_job_id(),
                };
                if let Ok(encoded) = serde_json::to_string(&payload) {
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

fn emit_auth_worker_error(msg: &str) {
    if let Ok(encoded) = serde_json::to_string(&AuthWorkerErrorJson { error: msg }) {
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{encoded}");
        let _ = out.flush();
    }
    eprintln!("error: {msg}");
}

fn dispatch(cli: Cli) -> Result<ExitCode, RuntimeError> {
    let json_mode = cli.json;

    match cli.command {
        Command::Auth(auth_args) => match auth_args.command {
            AuthCommand::Login(args) => handle_auth_login(args, json_mode),
            AuthCommand::List => handle_auth_list(json_mode),
        },
        Command::AuthWorker(args) => handle_auth_worker(args),
        Command::Upload(args) => handle_upload(args, json_mode),
        Command::Jobs(jobs_args) => match jobs_args.command {
            JobsCommand::List => handle_jobs_list(json_mode),
            JobsCommand::Inspect(id_args) => handle_jobs_inspect(&id_args.job_id, json_mode),
            JobsCommand::Status(status_args) => handle_jobs_status(status_args, json_mode),
            JobsCommand::Wait(id_args) => handle_jobs_wait(&id_args.job_id, json_mode),
            JobsCommand::Cancel(id_args) => handle_jobs_cancel(&id_args.job_id, json_mode),
            JobsCommand::Retry(retry_args) => handle_jobs_retry(retry_args, json_mode),
        },
        Command::QueueWorker => handle_queue_worker(),
    }
}

fn queue_dir() -> Result<PathBuf, RuntimeError> {
    Ok(auth::state_dir()?.join(QUEUE_DIR_NAME))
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

/// Resolves a target channel for the YouTube Studio route.
///
/// Accepts a direct channel ID (`UC...`) without requiring OAuth login. Channel names must
/// resolve uniquely to a locally authorized channel ID.
pub fn resolve_studio_channel(
    requested: Option<&str>,
    channels: &[ChannelInfo],
) -> Result<ChannelInfo, RuntimeError> {
    let Some(raw) = requested else {
        if channels.len() == 1 {
            return Ok(channels[0].clone());
        }
        if channels.is_empty() {
            return Err(RuntimeError::InvalidInput(
                "specify --channel <CHANNEL_ID_OR_NAME> (Studio accepts a direct YouTube channel ID starting with UC or an authorized channel name)".to_string(),
            ));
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
        0 => {
            if is_valid_channel_id(selector) {
                Ok(ChannelInfo {
                    id: selector.to_string(),
                    name: selector.to_string(),
                })
            } else {
                Err(RuntimeError::InvalidInput(format!(
                    "channel name '{selector}' does not resolve uniquely to a trusted channel ID; authorize the channel with `spout auth login` or pass a direct channel ID starting with UC"
                )))
            }
        }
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

fn handle_auth_login(args: AuthLoginArgs, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let default_partner_scope = parse_bool_env("SPOUT_YOUTUBE_PARTNER_SCOPE")?;
    let timeout = match args.timeout_secs {
        Some(secs) => {
            if secs == 0 || secs > MAX_AUTH_TIMEOUT_SECS {
                return Err(RuntimeError::InvalidInput(format!(
                    "--timeout-secs must be between 1 and {MAX_AUTH_TIMEOUT_SECS}"
                )));
            }
            Some(Duration::from_secs(secs))
        }
        None => None,
    };
    let options = build_login_options(
        args.partner || default_partner_scope,
        args.channel_id,
        timeout,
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
    let timeout = match args.timeout_ms {
        Some(ms) => {
            if ms == 0 || ms > MAX_AUTH_TIMEOUT_MS {
                let err = RuntimeError::InvalidInput(format!(
                    "--timeout-ms must be between 1 and {MAX_AUTH_TIMEOUT_MS}"
                ));
                emit_auth_worker_error(&err.to_string());
                return Ok(ExitCode::FAILURE);
            }
            Some(Duration::from_millis(ms))
        }
        None => None,
    };
    let options = match build_login_options(args.partner, args.channel_id, timeout) {
        Ok(opts) => opts,
        Err(err) => {
            emit_auth_worker_error(&err.to_string());
            return Ok(ExitCode::FAILURE);
        }
    };

    if let Err(err) = auth::login_worker(options) {
        // `auth::login_worker` already writes structured JSON to stdout if `!ready_emitted`.
        eprintln!("error: {err}");
        return Ok(ExitCode::FAILURE);
    }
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

fn generate_task_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u128(nanos);
    format!("st_{nanos:x}_{:016x}", hasher.finish())
}

fn handle_upload(args: UploadArgs, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    if args.platform != Platform::YouTube {
        return Err(RuntimeError::InvalidInput(
            "unsupported upload platform".to_string(),
        ));
    }

    let route = args.route();
    let snapshots = UploadSourceSnapshots::from_upload_args(&args)?;
    let title = resolve_title(args.title, &snapshots.video.canonical_path)
        .map_err(RuntimeError::InvalidInput)?;
    let description = args.description.unwrap_or_default();

    let (channel, publish_at, cdp_url, task_token, content_owner, api_client_cfg) = match route {
        UploadRoute::Api => {
            if args.publish_at.is_some() {
                return Err(RuntimeError::InvalidInput(
                    "--publish-at is only supported on the default YouTube Studio route (omit --api)".to_string(),
                ));
            }
            if args.cdp_url.is_some() {
                return Err(RuntimeError::InvalidInput(
                    "--cdp-url is only supported on the default YouTube Studio route (omit --api)"
                        .to_string(),
                ));
            }
            let channels = auth::list_channels()?;
            let channel = resolve_channel(args.channel.as_deref(), &channels)?;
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
                None => non_empty_env("SPOUT_YOUTUBE_CONTENT_OWNER"),
            };
            let cfg = if args.background {
                None
            } else {
                Some(UploadClientConfig::from_env()?)
            };
            (channel, None, None, None, content_owner, cfg)
        }
        UploadRoute::Studio => {
            if args.content_owner.is_some() {
                return Err(RuntimeError::InvalidInput(
                    "--content-owner is only supported with --api".to_string(),
                ));
            }
            let validated_publish_at = match args.publish_at {
                Some(raw) => {
                    let parsed = parse_publish_at(&raw).map_err(RuntimeError::InvalidInput)?;
                    Some(parsed.raw)
                }
                None => None,
            };
            let channels = auth::list_channels().unwrap_or_default();
            let channel = resolve_studio_channel(args.channel.as_deref(), &channels)?;
            let state_dir = auth::state_dir()?;
            let selected_cdp = resolve_cdp_endpoint(args.cdp_url.as_deref(), &state_dir)
                .map_err(RuntimeError::InvalidInput)?;
            // Validate optional model role URLs before persisting any job.
            let _ = ModelRolesConfig::from_env().map_err(RuntimeError::InvalidInput)?;
            (
                channel,
                validated_publish_at,
                Some(selected_cdp),
                Some(generate_task_token()),
                None,
                None,
            )
        }
    };

    let persisted_audience = match route {
        UploadRoute::Studio => Some(
            args.audience
                .unwrap_or(crate::cli::Audience::NotMadeForKids),
        ),
        UploadRoute::Api => None,
    };

    let payload = JobPayload {
        platform: args.platform,
        route,
        channel_id: channel.id,
        channel_name: channel.name,
        title,
        description,
        category_id: None,
        visibility: args.visibility,
        audience: persisted_audience,
        publish_at,
        cdp_url,
        task_token,
        ad_slots: args.ad_slots,
        content_owner,
        snapshots,
    };
    let payload_val = serde_json::to_value(&payload)
        .map_err(|e| RuntimeError::Internal(format!("failed to serialize job payload: {e}")))?;

    if args.background {
        let spawn_cfg = WorkerSpawnConfig::from_env()?;
        let queue = Queue::open(queue_dir()?)?;
        let job = queue.enqueue(payload_val)?;
        return finalize_queued_job(&queue, job, None, &spawn_cfg, json_mode);
    }

    let queue = Queue::open(queue_dir()?)?;
    let running = queue.start_foreground(payload_val)?;
    let job_id = running.id().to_string();

    let mut bytes_printer = |ack: u64, total: u64| {
        if !json_mode {
            eprintln!("Uploaded {ack}/{total} bytes");
        }
    };
    let mut percent_printer = |pct: u8| {
        if !json_mode {
            eprintln!("Studio upload progress: {pct}%");
        }
    };
    let progress_cb = if json_mode {
        None
    } else {
        match route {
            UploadRoute::Api => Some(ProgressCallback::Bytes(&mut bytes_printer)),
            UploadRoute::Studio => Some(ProgressCallback::Percent(&mut percent_printer)),
        }
    };

    let completed = running
        .execute(|rj| execute_upload_job(rj, api_client_cfg.as_ref(), progress_cb))
        .map_err(|err| RuntimeError::PostPersist {
            job_id: job_id.clone(),
            message: err.to_string(),
        })?;

    let view = JobView::from_job(completed.clone(), None);
    if json_mode {
        print_json(&view).map_err(|msg| RuntimeError::PostPersist {
            job_id,
            message: msg,
        })?;
    } else {
        print_job_text(&view);
    }

    if completed.status == JobStatus::Succeeded {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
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
        UploadRoute::Api => LiveStatusReport {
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
                "API route job; live Studio browser query does not apply (showing persisted state)"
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

            match (
                target_cdp,
                StudioBridgeConfig::from_env().and_then(|c| c.spawn()),
            ) {
                (Some(cdp_url), Ok(mut bridge)) => query_studio_live_status(
                    &cdp_url,
                    &channel_id,
                    tab_id.as_deref(),
                    view.video_id.as_deref(),
                    &mut bridge,
                ),
                (cdp_opt, Err(err)) => LiveStatusReport {
                    live_verified: false,
                    cdp_url: cdp_opt,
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
                (None, Ok(_)) => LiveStatusReport {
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

fn handle_queue_worker() -> Result<ExitCode, RuntimeError> {
    let queue = Queue::open(queue_dir()?)?;
    queue.run_worker(|running| execute_upload_job(running, None, None))?;
    Ok(ExitCode::SUCCESS)
}

fn finalize_queued_job(
    queue: &Queue,
    job: Job,
    retry_of: Option<String>,
    spawn_cfg: &WorkerSpawnConfig,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let out = prepare_queued_output(queue, job, retry_of, |q, id| {
        ensure_queue_worker(q, id, spawn_cfg)
    });
    emit_queued_result(out, json_mode)
}

fn prepare_queued_output(
    queue: &Queue,
    job: Job,
    retry_of: Option<String>,
    starter: impl FnOnce(&Queue, &str) -> Result<EnsureWorkerResult, RuntimeError>,
) -> QueuedJobOutput {
    let job_id = job.id.clone();
    let readiness = match starter(queue, &job_id) {
        Ok(res) => WorkerReadiness::from(res.status),
        Err(err) => WorkerReadiness::Unknown {
            reason: err.to_string(),
        },
    };
    let latest = queue.get(&job_id).ok().flatten().unwrap_or(job);
    let queue_state = readiness.queue_state();
    QueuedJobOutput {
        job_id,
        saved: true,
        queue_state,
        worker: readiness,
        retry_of,
        job: JobView::from_job(latest, None),
    }
}

fn ensure_queue_worker(
    queue: &Queue,
    job_id: &str,
    config: &WorkerSpawnConfig,
) -> Result<EnsureWorkerResult, RuntimeError> {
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

fn emit_queued_result(out: QueuedJobOutput, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let ready = out.worker.is_ready();
    let job_id = out.job_id.clone();

    if json_mode {
        print_json(&out).map_err(|msg| RuntimeError::PostPersist {
            job_id,
            message: msg,
        })?;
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

fn parse_bounded_usize_env(
    name: &str,
    min: usize,
    max: usize,
) -> Result<Option<usize>, RuntimeError> {
    let Some(raw) = non_empty_env(name) else {
        return Ok(None);
    };
    let val = raw
        .parse::<usize>()
        .map_err(|_| RuntimeError::InvalidInput(format!("invalid integer for {name}: {raw}")))?;
    if val < min || val > max {
        return Err(RuntimeError::InvalidInput(format!(
            "{name} must be between {min} and {max} (got {val})"
        )));
    }
    Ok(Some(val))
}

fn parse_bounded_u64_env(name: &str, min: u64, max: u64) -> Result<Option<u64>, RuntimeError> {
    let Some(raw) = non_empty_env(name) else {
        return Ok(None);
    };
    let val = raw
        .parse::<u64>()
        .map_err(|_| RuntimeError::InvalidInput(format!("invalid integer for {name}: {raw}")))?;
    if val < min || val > max {
        return Err(RuntimeError::InvalidInput(format!(
            "{name} must be between {min} and {max} (got {val})"
        )));
    }
    Ok(Some(val))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{FileTimestamp, SourceFileSnapshot};
    use crate::queue::{CreationState, JobMode, JobOutcome, JobProgress};
    use crate::upload::{Checkpoint, Stage};
    use serde_json::{Value, json};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;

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

    fn sample_payload(video_path: PathBuf, thumb_path: Option<PathBuf>) -> JobPayload {
        JobPayload {
            platform: Platform::YouTube,
            route: UploadRoute::Api,
            channel_id: "UC_1".to_string(),
            channel_name: "Main".to_string(),
            title: "Demo".to_string(),
            description: String::new(),
            category_id: None,
            visibility: crate::cli::Visibility::Public,
            audience: None,
            publish_at: None,
            cdp_url: None,
            task_token: None,
            ad_slots: vec![],
            content_owner: None,
            snapshots: UploadSourceSnapshots {
                video: SourceFileSnapshot {
                    canonical_path: video_path,
                    size_bytes: 5,
                    modified: Some(FileTimestamp { secs: 1, nanos: 0 }),
                },
                thumbnail: thumb_path.map(|p| SourceFileSnapshot {
                    canonical_path: p,
                    size_bytes: 3,
                    modified: Some(FileTimestamp { secs: 1, nanos: 0 }),
                }),
            },
        }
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
        let payload = sample_payload(
            PathBuf::from("/tmp/v.mp4"),
            Some(PathBuf::from("/tmp/t.png")),
        );
        let job = Job {
            seq: 1,
            id: "job_1".to_string(),
            mode: JobMode::Background,
            status: JobStatus::Queued,
            payload: serde_json::to_value(&payload).unwrap(),
            checkpoint: Some(serde_json::to_value(Checkpoint::Unconfirmed).unwrap()),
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
            Checkpoint::Video {
                video_id: "vid_99".to_string(),
                next_stage: Stage::Thumbnail,
                ads_skipped: false,
            }
        );
    }

    struct MockReply {
        status: u16,
        reason: &'static str,
        body: String,
    }

    struct MockHttp {
        base_url: String,
        _handle: thread::JoinHandle<()>,
    }

    impl MockHttp {
        fn start(replies: Vec<MockReply>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let queue = Arc::new(Mutex::new(VecDeque::from(replies)));

            let handle = thread::spawn(move || {
                loop {
                    let next = { queue.lock().unwrap().pop_front() };
                    let Some(reply) = next else {
                        break;
                    };
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let mut reader = BufReader::new(&stream);
                    let mut first = String::new();
                    let _ = reader.read_line(&mut first);
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    if content_len > 0 {
                        let mut discard = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut discard);
                    }

                    let raw = format!(
                        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status,
                        reply.reason,
                        reply.body.len(),
                        reply.body
                    );
                    let _ = stream.write_all(raw.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                base_url,
                _handle: handle,
            }
        }
    }

    struct FailingSaveStore {
        initial: Job,
        fail_after_saves: usize,
        saves: RefCell<usize>,
        saved_checkpoint: RefCell<Option<Value>>,
        saved_ack: RefCell<u64>,
        saved_total: RefCell<Option<u64>>,
        saved_creation: RefCell<CreationState>,
    }

    impl FailingSaveStore {
        fn new(initial: Job, fail_after_saves: usize) -> Self {
            Self {
                saved_checkpoint: RefCell::new(initial.checkpoint.clone()),
                saved_ack: RefCell::new(initial.progress.acknowledged_bytes),
                saved_total: RefCell::new(initial.progress.total_bytes),
                saved_creation: RefCell::new(initial.creation.clone()),
                initial,
                fail_after_saves,
                saves: RefCell::new(0),
            }
        }
    }

    impl execution::JobStore for FailingSaveStore {
        fn job(&self) -> &Job {
            &self.initial
        }

        fn current_job(&self) -> crate::queue::Result<Job> {
            let mut j = self.initial.clone();
            j.checkpoint = self.saved_checkpoint.borrow().clone();
            j.progress.acknowledged_bytes = *self.saved_ack.borrow();
            j.progress.total_bytes = *self.saved_total.borrow();
            j.creation = self.saved_creation.borrow().clone();
            Ok(j)
        }

        fn cancel_requested(&self) -> crate::queue::Result<bool> {
            Ok(false)
        }

        fn save(
            &self,
            checkpoint: Option<Value>,
            acknowledged: u64,
            total: Option<u64>,
            creation: CreationState,
        ) -> crate::queue::Result<()> {
            let mut count = self.saves.borrow_mut();
            *count += 1;
            if *count > self.fail_after_saves {
                return Err(QueueError::Io(io::Error::other(
                    "simulated checkpoint disk error",
                )));
            }
            *self.saved_checkpoint.borrow_mut() = checkpoint;
            *self.saved_ack.borrow_mut() = acknowledged;
            *self.saved_total.borrow_mut() = total;
            *self.saved_creation.borrow_mut() = creation;
            Ok(())
        }
    }

    #[test]
    fn save_failures_preserve_blocked_partial_and_unconfirmed_without_remote_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("clip.mp4");
        let thumb = dir.path().join("thumb.png");
        fs::write(&video, b"hello").unwrap();
        fs::write(&thumb, b"png").unwrap();
        let snap_video = SourceFileSnapshot::capture(&video).unwrap();
        let snap_thumb = SourceFileSnapshot::capture(&thumb).unwrap();

        let mut payload = sample_payload(
            snap_video.canonical_path.clone(),
            Some(snap_thumb.canonical_path.clone()),
        );
        payload.snapshots = UploadSourceSnapshots {
            video: snap_video,
            thumbnail: Some(snap_thumb),
        };
        let payload_val = serde_json::to_value(&payload).unwrap();

        // 1) Blocked wrong-channel when hooks.checkpoint(&Blocked) fails -> JobView & atomic retry
        //    resolve Blocked from finalized job.result and make zero remote calls.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let base_url_srv = base_url.clone();
        let srv_handle = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let resp = if idx == 0 {
                    format!(
                        "HTTP/1.1 200 OK\r\nLocation: {base_url_srv}/upload/s1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    let body = r#"{"id":"vid_blk_save","snippet":{"channelId":"UC_OTHER"}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let listener_addr = base_url;

        let queue = Queue::open(dir.path().join("q")).unwrap();
        let j_blk = queue.enqueue(payload_val.clone()).unwrap();
        // Fail every save after Unconfirmed (init progress=1, Unconfirmed=2, Blocked=3 fails!).
        let store_blk = FailingSaveStore::new(j_blk.clone(), 2);
        let cfg = UploadClientConfig {
            upload_base_url: format!("{listener_addr}/upload"),
            api_base_url: format!("{listener_addr}/api"),
            partner_base_url: format!("{listener_addr}/partner"),
            chunk_size: None,
            retry_base_delay: Some(Duration::from_millis(1)),
        };
        let outcome_blk = execution::execute_upload_job_with_store(
            &store_blk,
            &cfg,
            &|_| Ok("tok".to_string()),
            None,
        )
        .unwrap();
        srv_handle.join().unwrap();

        // Simulate running->finalize persistence on a separate RunningJob so DB reflects finalized outcome
        // while job.checkpoint remains stale (Checkpoint::Unconfirmed).
        let fg_blk = queue.start_foreground(payload_val.clone()).unwrap();
        let fg_blk_id = fg_blk.id().to_string();
        fg_blk
            .save(
                Some(serde_json::to_value(Checkpoint::Unconfirmed).unwrap()),
                5,
                Some(5),
                CreationState::Unconfirmed,
            )
            .unwrap();
        let finalized_blk = fg_blk.execute(|_| Ok(outcome_blk)).unwrap();

        // Stale checkpoint column has Unconfirmed, but finalized result has Blocked!
        let view_blk = JobView::from_job(finalized_blk.clone(), None);
        assert!(view_blk.blocked);
        assert_eq!(view_blk.video_id.as_deref(), Some("vid_blk_save"));
        assert_eq!(view_blk.next_stage, None);

        // Atomic retry_with refuses Blocked even with stale checkpoint column.
        let retry_err = queue
            .retry_with(
                &fg_blk_id,
                None,
                |source, lineage, next_creation, default_cp| {
                    prepare_retry_checkpoint(
                        source,
                        lineage,
                        next_creation,
                        default_cp,
                        false,
                        None,
                        None,
                        false,
                    )
                },
            )
            .unwrap_err();
        assert!(matches!(retry_err, QueueError::LineageConflict { .. }));

        // Executing blocked job directly makes ZERO remote calls and stays Failed/Blocked.
        let fg_blk_direct = FailingSaveStore::new(finalized_blk, 0);
        let dead_cfg = UploadClientConfig {
            upload_base_url: "http://127.0.0.1:1/upload".to_string(),
            api_base_url: "http://127.0.0.1:1/api".to_string(),
            partner_base_url: "http://127.0.0.1:1/partner".to_string(),
            chunk_size: None,
            retry_base_delay: Some(Duration::from_millis(1)),
        };
        let blocked_noop = execution::execute_upload_job_with_store(
            &fg_blk_direct,
            &dead_cfg,
            &|_| panic!("must not request token for blocked job"),
            None,
        )
        .unwrap();
        assert_eq!(
            blocked_noop
                .clone()
                .with_creation(CreationState::Known("vid_blk_save".to_string())),
            blocked_noop
        );

        // 2) Partial where Thumbnail succeeds, Ads is skipped (403 PERMISSION_DENIED), and
        //    hooks.checkpoint(&Visibility) fails -> result carries Visibility + ads_skipped=true,
        //    so JobView and atomic retry advance to Visibility with ads_skipped=true!
        let mock_partial = MockHttp::start(vec![
            MockReply {
                status: 200,
                reason: "OK",
                body: r#"{"items":[{"id":"vid_p","snippet":{"channelId":"UC_1"}}]}"#.to_string(),
            },
            MockReply {
                status: 200,
                reason: "OK",
                body: r#"{"items":[{}]}"#.to_string(),
            },
            MockReply {
                status: 403,
                reason: "Forbidden",
                body:
                    r#"{"error":{"status":"PERMISSION_DENIED","errors":[{"reason":"forbidden"}]}}"#
                        .to_string(),
            },
        ]);
        let fg_part = queue.start_foreground(payload_val.clone()).unwrap();
        let fg_part_id = fg_part.id().to_string();
        fg_part
            .save(
                Some(
                    serde_json::to_value(Checkpoint::Video {
                        video_id: "vid_p".to_string(),
                        next_stage: Stage::Thumbnail,
                        ads_skipped: false,
                    })
                    .unwrap(),
                ),
                5,
                Some(5),
                CreationState::Known("vid_p".to_string()),
            )
            .unwrap();
        let store_part = FailingSaveStore::new(fg_part.current_job().unwrap(), 1);
        let partial_cfg = UploadClientConfig {
            upload_base_url: format!("{}/upload", mock_partial.base_url),
            api_base_url: format!("{}/api", mock_partial.base_url),
            partner_base_url: format!("{}/partner", mock_partial.base_url),
            chunk_size: None,
            retry_base_delay: Some(Duration::from_millis(1)),
        };
        let outcome_part = execution::execute_upload_job_with_store(
            &store_part,
            &partial_cfg,
            &|_| Ok("tok".to_string()),
            None,
        )
        .unwrap();
        let finalized_part = fg_part.execute(|_| Ok(outcome_part)).unwrap();
        assert_eq!(finalized_part.status, JobStatus::Partial);

        let view_part = JobView::from_job(finalized_part, None);
        assert_eq!(view_part.next_stage, Some(Stage::Visibility));
        assert_eq!(view_part.ads_skipped, Some(true));

        let retried_part = queue
            .retry_with(
                &fg_part_id,
                None,
                |source, lineage, next_creation, default_cp| {
                    prepare_retry_checkpoint(
                        source,
                        lineage,
                        next_creation,
                        default_cp,
                        false,
                        None,
                        None,
                        false,
                    )
                },
            )
            .unwrap();
        let retried_cp = execution::parse_checkpoint(retried_part.checkpoint.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(
            retried_cp,
            Checkpoint::Video {
                video_id: "vid_p".to_string(),
                next_stage: Stage::Visibility,
                ads_skipped: true,
            }
        );

        // 3) Unconfirmed save failure -> ambiguity preserved on finalized job & plain retry refused.
        let big_video = dir.path().join("big_unc.mp4");
        let chunk_sz = 256 * 1024;
        let big_len = chunk_sz + 5;
        fs::write(&big_video, vec![0x11u8; big_len]).unwrap();
        let big_snap = SourceFileSnapshot::capture(&big_video).unwrap();
        let mut unc_payload = sample_payload(big_snap.canonical_path.clone(), None);
        unc_payload.snapshots = UploadSourceSnapshots {
            video: big_snap,
            thumbnail: None,
        };
        let unc_payload_val = serde_json::to_value(&unc_payload).unwrap();

        let unc_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let unc_base = format!("http://{}", unc_listener.local_addr().unwrap());
        let unc_base_srv = unc_base.clone();
        let unc_srv = thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = unc_listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let t = line.trim_end_matches(['\r', '\n']);
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut discard = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut discard);
                }
                let resp = if idx == 0 {
                    format!(
                        "HTTP/1.1 200 OK\r\nLocation: {unc_base_srv}/upload/s_unc\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    let end = big_len - 1;
                    format!(
                        "HTTP/1.1 308 Resume Incomplete\r\nRange: bytes=0-{end}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let fg_unc = queue.start_foreground(unc_payload_val).unwrap();
        let fg_unc_id = fg_unc.id().to_string();
        // Progress(0, total) succeeds (#1), then Checkpoint::Unconfirmed (#2) fails to save.
        let store_unc = FailingSaveStore::new(fg_unc.current_job().unwrap(), 1);
        let unc_cfg = UploadClientConfig {
            upload_base_url: format!("{unc_base}/upload"),
            api_base_url: format!("{unc_base}/api"),
            partner_base_url: format!("{unc_base}/partner"),
            chunk_size: Some(chunk_sz),
            retry_base_delay: Some(Duration::from_millis(1)),
        };
        let outcome_unc = execution::execute_upload_job_with_store(
            &store_unc,
            &unc_cfg,
            &|_| Ok("tok".to_string()),
            None,
        )
        .unwrap();
        unc_srv.join().unwrap();

        let finalized_unc = fg_unc.execute(|_| Ok(outcome_unc)).unwrap();
        assert_eq!(finalized_unc.creation, CreationState::Unconfirmed);
        assert_eq!(finalized_unc.checkpoint, None);
        let unc_err = queue
            .retry_with(
                &fg_unc_id,
                None,
                |source, lineage, next_creation, default_cp| {
                    prepare_retry_checkpoint(
                        source,
                        lineage,
                        next_creation,
                        default_cp,
                        false,
                        None,
                        None,
                        false,
                    )
                },
            )
            .unwrap_err();
        assert!(matches!(unc_err, QueueError::UnconfirmedCreation { .. }));
    }

    #[test]
    fn concurrent_blocked_transition_and_atomic_retry_insert_zero_retries() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::open(dir.path()).unwrap();
        let payload = json!({"dummy": true});

        for attempt in 0..8 {
            let fg = queue.start_foreground(payload.clone()).unwrap();
            let job_id = fg.id().to_string();
            let barrier = Arc::new(Barrier::new(9));

            let mut handles = Vec::new();
            for _ in 0..8 {
                let q = queue.clone();
                let id = job_id.clone();
                let b = Arc::clone(&barrier);
                handles.push(thread::spawn(move || {
                    b.wait();
                    q.retry_with(&id, None, |source, lineage, next_creation, default_cp| {
                        prepare_retry_checkpoint(
                            source,
                            lineage,
                            next_creation,
                            default_cp,
                            false,
                            None,
                            None,
                            false,
                        )
                    })
                }));
            }

            let blocked_cp = Checkpoint::Blocked {
                video_id: format!("vid_conc_{attempt}"),
                expected_channel_id: "UC_1".to_string(),
                actual_channel_id: "UC_2".to_string(),
                reason: "wrong channel".to_string(),
            };
            barrier.wait();
            // Even when checkpoint column stays None (simulated save failure), result carries Blocked.
            fg.execute(|_| {
                Ok(JobOutcome::failed("wrong channel")
                    .with_result(json!({
                        "outcome": "blocked",
                        "video_id": format!("vid_conc_{attempt}"),
                        "checkpoint": blocked_cp,
                    }))
                    .with_creation(CreationState::Known(format!("vid_conc_{attempt}"))))
            })
            .unwrap();

            for h in handles {
                let res = h.join().unwrap();
                assert!(
                    res.is_err(),
                    "concurrent retry must never succeed for Running->Blocked job"
                );
            }
            assert_eq!(queue.retry_lineage(&job_id).unwrap().len(), 1);
        }
    }

    #[test]
    fn finalize_queued_job_distinguishes_unknown_readiness_from_idle() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::open(dir.path()).unwrap();
        let job = queue.enqueue(json!({"test": true})).unwrap();
        let job_id = job.id.clone();

        let unknown_out = prepare_queued_output(&queue, job, None, |_, _| {
            Err(RuntimeError::Queue(QueueError::Io(io::Error::other(
                "lock probe failed",
            ))))
        });
        assert_eq!(unknown_out.job_id, job_id);
        assert!(unknown_out.saved);
        assert_eq!(unknown_out.queue_state, "unknown");
        assert!(!unknown_out.worker.is_ready());
        assert!(matches!(
            unknown_out.worker,
            WorkerReadiness::Unknown { .. }
        ));

        let idle_job = queue.enqueue(json!({"test": "idle"})).unwrap();
        let idle_id = idle_job.id.clone();
        let idle_out = prepare_queued_output(&queue, idle_job, None, |_, id| {
            Ok(EnsureWorkerResult {
                job_id: id.to_string(),
                status: crate::queue::WorkerStartStatus::Idle {
                    reason: "missing binary".to_string(),
                },
            })
        });
        assert_eq!(idle_out.job_id, idle_id);
        assert!(idle_out.saved);
        assert_eq!(idle_out.queue_state, "idle");
        assert!(!idle_out.worker.is_ready());
        assert!(matches!(idle_out.worker, WorkerReadiness::Idle { .. }));

        let post_err = RuntimeError::PostPersist {
            job_id: job_id.clone(),
            message: "disk full".to_string(),
        };
        assert_eq!(post_err.persisted_job_id(), Some(job_id.as_str()));
        assert!(post_err.to_string().contains(&job_id));
        let json_err = serde_json::to_value(ErrorOutput {
            error: &post_err.to_string(),
            job_id: post_err.persisted_job_id(),
        })
        .unwrap();
        assert_eq!(json_err["job_id"], job_id);
    }

    #[test]
    fn pre_run_failure_with_known_video_preserves_partial_status() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("v.mp4");
        let thumb = dir.path().join("t.png");
        fs::write(&video, b"12345").unwrap();
        fs::write(&thumb, b"123").unwrap();
        let snap_v = SourceFileSnapshot::capture(&video).unwrap();
        let snap_t = SourceFileSnapshot::capture(&thumb).unwrap();

        let mut payload = sample_payload(
            snap_v.canonical_path.clone(),
            Some(snap_t.canonical_path.clone()),
        );
        payload.snapshots = UploadSourceSnapshots {
            video: snap_v,
            thumbnail: Some(snap_t),
        };
        let queue = Queue::open(dir.path().join("q")).unwrap();
        let fg = queue
            .start_foreground(serde_json::to_value(&payload).unwrap())
            .unwrap();
        let cp = Checkpoint::Video {
            video_id: "vid_keep".to_string(),
            next_stage: Stage::Thumbnail,
            ads_skipped: false,
        };
        fg.save(
            Some(serde_json::to_value(&cp).unwrap()),
            5,
            Some(5),
            CreationState::Known("vid_keep".to_string()),
        )
        .unwrap();
        let first_done = fg
            .execute(|_| {
                Ok(JobOutcome::partial(
                    Some(json!({
                        "outcome": "partial",
                        "video_id": "vid_keep",
                        "next_stage": Stage::Thumbnail,
                        "ads_skipped": false,
                        "checkpoint": cp,
                    })),
                    Some("initial thumb error".to_string()),
                )
                .with_creation(CreationState::Known("vid_keep".to_string())))
            })
            .unwrap();

        let retry1 = queue
            .retry_with(
                &first_done.id,
                None,
                |source, lineage, next_creation, default_cp| {
                    prepare_retry_checkpoint(
                        source,
                        lineage,
                        next_creation,
                        default_cp,
                        false,
                        None,
                        None,
                        false,
                    )
                },
            )
            .unwrap();

        // Remove thumbnail before Thumbnail stage retry -> must stay Partial with Known video ID.
        fs::remove_file(&thumb).unwrap();
        let cfg = UploadClientConfig {
            upload_base_url: "http://127.0.0.1:1/upload".to_string(),
            api_base_url: "http://127.0.0.1:1/api".to_string(),
            partner_base_url: "http://127.0.0.1:1/partner".to_string(),
            chunk_size: None,
            retry_base_delay: None,
        };
        queue
            .run_worker(|rj| {
                execution::execute_upload_job_with_store(rj, &cfg, &|_| Ok("tok".to_string()), None)
            })
            .unwrap();
        let done = queue.get(&retry1.id).unwrap().unwrap();
        assert_eq!(done.status, JobStatus::Partial);
        assert_eq!(done.creation, CreationState::Known("vid_keep".to_string()));
        assert_eq!(done.progress.acknowledged_bytes, 5);
        let view = JobView::from_job(done, None);
        assert_eq!(view.next_stage, Some(Stage::Thumbnail));

        // Auth failure before Ads retry also stays Partial with Known video ID and preserved stage.
        let retry2 = queue
            .retry_with(&retry1.id, None, |source, lineage, next_creation, _| {
                let cp_ads = Checkpoint::Video {
                    video_id: "vid_keep".to_string(),
                    next_stage: Stage::Ads,
                    ads_skipped: false,
                };
                let _ = (source, lineage, next_creation);
                Ok(Some(serde_json::to_value(cp_ads).unwrap()))
            })
            .unwrap();
        queue
            .run_worker(|rj| {
                execution::execute_upload_job_with_store(
                    rj,
                    &cfg,
                    &|_| Err(AuthError::ChannelNotFound("UC_1".to_string())),
                    None,
                )
            })
            .unwrap();
        let done2 = queue.get(&retry2.id).unwrap().unwrap();
        assert_eq!(done2.status, JobStatus::Partial);
        assert_eq!(done2.creation, CreationState::Known("vid_keep".to_string()));
        assert_eq!(done2.progress.acknowledged_bytes, 5);
        assert_eq!(JobView::from_job(done2, None).next_stage, Some(Stage::Ads));
    }
}
