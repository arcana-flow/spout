pub mod execution;
mod jobs;
pub mod output;

use std::env;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, ExitCode};
use std::time::Duration;

use serde::Serialize;

use crate::auth::{self, AuthError, ChannelInfo, LoginOptions, WorkerReadyPayload};
use crate::bilibili::{
    BilibiliCharging, BilibiliCredentials, BilibiliPreview, BilibiliSubmit,
    Copyright as BilibiliCopyright, SubmitApi, UploadLine, Visibility as BilibiliVisibility,
    submit::validate_submit as validate_bilibili_submit,
};
use crate::cli::{
    AuthCommand, AuthListArgs, AuthLoginArgs, AuthWorkerArgs, BilibiliCommand,
    BilibiliCopyrightArg, Cli, Command, Platform, SourceFileError, UploadArgs, UploadRoute,
    UploadSourceSnapshots, Visibility as CliVisibility,
};
use crate::queue::{EnsureWorkerResult, Job, JobStatus, Queue, QueueError};
use crate::studio::cdp::resolve_cdp_endpoint;
use crate::studio::models::ModelRolesConfig;
use crate::studio::schedule::parse_publish_at;
use crate::studio::validator::is_valid_channel_id;
use crate::upload::YouTube;

use execution::{
    BilibiliJobPayload, BlockedInfo, JobPayload, ProgressCallback, build_bilibili_client_from_env,
    execute_upload_job, resolve_title,
};
use output::{
    AuthListOutput, ErrorOutput, JobView, QueuedJobOutput, WorkerReadiness, print_auth_list_text,
    print_job_text, print_json, print_queued_job_text,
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
            AuthCommand::List(args) => handle_auth_list(args, json_mode),
        },
        Command::Bilibili {
            command: BilibiliCommand::ChargingTiers { channel },
        } => handle_bilibili_charging_tiers(channel.as_deref(), json_mode),
        Command::AuthWorker(args) => handle_auth_worker(args),
        Command::Upload(args) => handle_upload(*args, json_mode),
        Command::Jobs(jobs_args) => jobs::handle(jobs_args.command, json_mode),
        Command::QueueWorker => handle_queue_worker(),
        Command::CheckStudioRuntime => {
            use crate::studio::bridge::StudioBridgeConfig;
            let data = StudioBridgeConfig::from_env()
                .and_then(|config| config.spawn()?.check_runtime())
                .map_err(|err| RuntimeError::InvalidInput(err.to_string()))?;
            print_json(&data).map_err(RuntimeError::Internal)?;
            Ok(ExitCode::SUCCESS)
        }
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
    if args.platform == Platform::Bilibili {
        return handle_bilibili_auth_login(args, json_mode);
    }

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

fn handle_bilibili_auth_login(
    args: AuthLoginArgs,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let client = build_bilibili_client_from_env(args.proxy.as_deref())
        .map_err(RuntimeError::InvalidInput)?;

    let creds = if let Some(cookie_path) = args.cookie_file {
        let raw = std::fs::read_to_string(&cookie_path).map_err(|e| {
            RuntimeError::InvalidInput(format!(
                "failed to read Bilibili cookie file {}: {e}",
                cookie_path.display()
            ))
        })?;
        let mut creds = BilibiliCredentials::from_json_str(&raw)
            .map_err(|e| RuntimeError::InvalidInput(e.to_string()))?;
        let (mid, uname) = client
            .fetch_my_info(&creds)
            .map_err(|e| RuntimeError::InvalidInput(format!("cookie verification failed: {e}")))?;
        creds.mid = mid;
        creds.uname = uname;
        creds
    } else {
        let timeout_secs = args.timeout_secs.unwrap_or(180);
        if timeout_secs == 0 || timeout_secs > MAX_AUTH_TIMEOUT_SECS {
            return Err(RuntimeError::InvalidInput(format!(
                "--timeout-secs must be between 1 and {MAX_AUTH_TIMEOUT_SECS}"
            )));
        }
        let session = client.request_tv_qrcode().map_err(|e| {
            RuntimeError::Internal(format!("failed to request Bilibili QR code: {e}"))
        })?;
        if json_mode {
            eprintln!("Scan Bilibili QR URL to authorize: {}", session.url);
        } else {
            println!(
                "Scan this URL with the Bilibili app to authorize Spout:\n{}",
                session.url
            );
            let _ = io::stdout().flush();
        }
        client
            .poll_tv_qrcode(&session.auth_code, Duration::from_secs(timeout_secs))
            .map_err(|e| RuntimeError::InvalidInput(format!("Bilibili QR login failed: {e}")))?
    };

    auth::save_bilibili_credentials(&creds)?;
    let channel = ChannelInfo {
        id: creds.mid.clone(),
        name: creds.uname.clone(),
    };
    if json_mode {
        #[derive(Serialize)]
        struct BiliAuthOut<'a> {
            platform: &'static str,
            channel: &'a ChannelInfo,
        }
        print_json(&BiliAuthOut {
            platform: "bilibili",
            channel: &channel,
        })
        .map_err(RuntimeError::Internal)?;
    } else {
        println!(
            "Authorized Bilibili account: {} ({})",
            channel.name, channel.id
        );
    }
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

fn handle_auth_list(args: AuthListArgs, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    let (youtube_channels, bilibili_channels) = match args.platform {
        None => (auth::list_channels()?, auth::list_bilibili_channels()?),
        Some(Platform::YouTube) => (auth::list_channels()?, Vec::new()),
        Some(Platform::Bilibili) => (auth::list_bilibili_channels()?, Vec::new()),
    };

    if json_mode {
        let output = match args.platform {
            None => AuthListOutput {
                channels: youtube_channels,
                bilibili_channels,
            },
            Some(Platform::YouTube) => AuthListOutput {
                channels: youtube_channels,
                bilibili_channels: Vec::new(),
            },
            Some(Platform::Bilibili) => AuthListOutput {
                channels: youtube_channels,
                bilibili_channels: Vec::new(),
            },
        };
        print_json(&output).map_err(RuntimeError::Internal)?;
    } else if args.platform == Some(Platform::Bilibili) {
        print_auth_list_text(&[], &youtube_channels);
    } else {
        print_auth_list_text(&youtube_channels, &bilibili_channels);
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
    if args.platform == Platform::Bilibili {
        return handle_bilibili_upload(args, json_mode);
    }
    if args.draft || args.charging_tier.is_some() || args.preview_end.is_some() {
        return Err(RuntimeError::InvalidInput(
            "--draft, --charging-tier and --preview-end require --platform bilibili".into(),
        ));
    }
    if args.chapters_file.is_some() {
        return Err(RuntimeError::InvalidInput(
            "--chapters-file requires --platform bilibili".into(),
        ));
    }
    if args.platform != Platform::YouTube {
        return Err(RuntimeError::InvalidInput(
            "unsupported upload platform".to_string(),
        ));
    }

    let route = args.route();
    let snapshots = UploadSourceSnapshots::from_upload_args(&args)?;
    let title = if route == UploadRoute::Studio && args.title.is_none() {
        String::new()
    } else {
        resolve_title(args.title, &snapshots.video.canonical_path)
            .map_err(RuntimeError::InvalidInput)?
    };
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
        UploadRoute::Upos => {
            unreachable!("Bilibili uploads are dispatched in handle_bilibili_upload")
        }
    };

    let persisted_audience = match route {
        UploadRoute::Studio => Some(
            args.audience
                .unwrap_or(crate::cli::Audience::NotMadeForKids),
        ),
        UploadRoute::Api | UploadRoute::Upos => None,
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
        bilibili: None,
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
            UploadRoute::Api | UploadRoute::Upos => {
                Some(ProgressCallback::Bytes(&mut bytes_printer))
            }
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

fn handle_bilibili_charging_tiers(
    channel: Option<&str>,
    json_mode: bool,
) -> Result<ExitCode, RuntimeError> {
    let channel = resolve_channel(channel, &auth::list_bilibili_channels()?)?;
    let client = build_bilibili_client_from_env(None).map_err(RuntimeError::Internal)?;
    let creds = auth::load_and_refresh_bilibili_credentials(&channel.id, &client)?;
    let tiers = client
        .charging_tiers(&creds)
        .map_err(|err| RuntimeError::Internal(err.to_string()))?;
    if json_mode {
        print_json(&tiers).map_err(RuntimeError::Internal)?;
    } else if tiers.is_empty() {
        println!("No available Bilibili monthly charging tiers.");
    } else {
        for tier in tiers {
            println!("{}\t{}\t{}", tier.id, tier.label, tier.title);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn probe_bilibili_video_duration(video: &std::path::Path) -> Result<u64, RuntimeError> {
    let probe = ProcessCommand::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "-i",
        ])
        .arg(video)
        .output()
        .map_err(|err| {
            RuntimeError::InvalidInput(format!(
                "Bilibili chapters and preview require ffprobe: {err}"
            ))
        })?;
    let duration = String::from_utf8_lossy(&probe.stdout)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|duration| duration.is_finite() && *duration > 0.0 && *duration < u64::MAX as f64)
        .filter(|_| probe.status.success())
        .ok_or_else(|| {
            RuntimeError::InvalidInput(format!(
                "ffprobe could not determine video duration: {}",
                String::from_utf8_lossy(&probe.stderr).trim()
            ))
        })?;
    Ok(duration.floor() as u64)
}

fn handle_bilibili_upload(args: UploadArgs, json_mode: bool) -> Result<ExitCode, RuntimeError> {
    if args.api {
        return Err(RuntimeError::InvalidInput(
            "--api is only supported for YouTube uploads".to_string(),
        ));
    }
    let snapshots = UploadSourceSnapshots::from_upload_args(&args)?;
    let title = resolve_title(args.title, &snapshots.video.canonical_path)
        .map_err(RuntimeError::InvalidInput)?;
    let description = args.description.unwrap_or_default();

    let tid = args.tid.ok_or_else(|| {
        RuntimeError::InvalidInput("Bilibili upload requires --tid <PARTITION_ID>".to_string())
    })?;

    let mut clean_tags = Vec::new();
    for raw in &args.tags {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                clean_tags.push(trimmed.to_string());
            }
        }
    }
    if clean_tags.is_empty() {
        return Err(RuntimeError::InvalidInput(
            "Bilibili upload requires at least one non-empty --tag".to_string(),
        ));
    }

    let copyright = match args.copyright.unwrap_or_default() {
        BilibiliCopyrightArg::Original => BilibiliCopyright::Original,
        BilibiliCopyrightArg::Reprint => BilibiliCopyright::Reprint {
            source: args.source.clone().unwrap_or_default(),
        },
    };

    let publish_at_unix = match &args.publish_at {
        Some(raw) => {
            let parsed = parse_publish_at(raw).map_err(RuntimeError::InvalidInput)?;
            u64::try_from(parsed.epoch_secs).map_err(|_| {
                RuntimeError::InvalidInput("--publish-at must be after Unix epoch".to_string())
            })?
        }
        None => 0,
    };
    let publish_at_opt = args.publish_at.as_ref().map(|_| publish_at_unix);

    let line = match args.line.as_deref() {
        Some(raw) => raw
            .parse::<UploadLine>()
            .map_err(RuntimeError::InvalidInput)?,
        None => UploadLine::Auto,
    };
    let submit_api = match args.submit_api.as_deref() {
        Some(raw) => raw
            .parse::<SubmitApi>()
            .map_err(RuntimeError::InvalidInput)?,
        None => SubmitApi::Web,
    };
    if submit_api != SubmitApi::Web
        && (args.chapters_file.is_some() || args.charging_tier.is_some() || args.draft)
    {
        return Err(RuntimeError::InvalidInput(
            "Bilibili chapters, charging and draft mode require --submit-api web".into(),
        ));
    }
    let duration = if args.chapters_file.is_some() || args.preview_end.is_some() {
        probe_bilibili_video_duration(&snapshots.video.canonical_path)?
    } else {
        0
    };
    let chapters = match &args.chapters_file {
        Some(path) => {
            let timeline = std::fs::read_to_string(path).map_err(|err| {
                RuntimeError::InvalidInput(format!(
                    "could not read chapter timeline {}: {err}",
                    path.display()
                ))
            })?;
            Some(
                crate::bilibili::parse_chapter_timeline(&timeline, duration)
                    .map_err(|err| RuntimeError::InvalidInput(err.to_string()))?,
            )
        }
        None => None,
    };
    let preview = args
        .preview_end
        .as_deref()
        .map(|end| {
            crate::bilibili::chapters::parse_timestamp(end)
                .map(|end_secs| BilibiliPreview {
                    end_secs,
                    video_duration_secs: duration,
                })
                .ok_or_else(|| {
                    RuntimeError::InvalidInput("--preview-end requires MM:SS or HH:MM:SS".into())
                })
        })
        .transpose()?;
    let charging = args
        .charging_tier
        .map(|tier_id| BilibiliCharging { tier_id, preview });
    let extra_fields = match args.extra_fields.as_deref() {
        Some(raw) => Some(serde_json::from_str(raw).map_err(|e| {
            RuntimeError::InvalidInput(format!("invalid JSON for --extra-fields: {e}"))
        })?),
        None => None,
    };

    let channels = auth::list_bilibili_channels()?;
    let channel = resolve_channel(args.channel.as_deref(), &channels)?;
    let creds = auth::load_bilibili_credentials(&channel.id)?;

    let bili_vis = match args.visibility {
        CliVisibility::Private => BilibiliVisibility::Private,
        CliVisibility::Unlisted => BilibiliVisibility::Unlisted,
        CliVisibility::Public => BilibiliVisibility::Public,
    };
    let submit_preview = BilibiliSubmit {
        video_path: snapshots.video.canonical_path.clone(),
        thumbnail_path: snapshots
            .thumbnail
            .as_ref()
            .map(|t| t.canonical_path.clone()),
        title: title.clone(),
        description: description.clone(),
        visibility: bili_vis,
        publish_at: publish_at_opt,
        tid,
        tid_v2: args.tid_v2,
        tags: clean_tags.clone(),
        copyright: copyright.clone(),
        dynamic: args.dynamic.clone().unwrap_or_default(),
        no_reprint: args.no_reprint,
        dolby: args.dolby,
        hires: args.hires,
        charging: charging.clone(),
        save_as_draft: args.draft,
        up_selection_reply: args.up_selection_reply,
        up_close_reply: args.up_close_reply,
        up_close_danmu: args.up_close_danmu,
        extra_fields: extra_fields.clone(),
        chapters: chapters.clone(),
        line,
        limit: args.limit,
        chunk_size: args.chunk_size,
        submit_api,
    };
    validate_bilibili_submit(&submit_preview, &creds, crate::bilibili::auth::now_unix())
        .map_err(|e| RuntimeError::InvalidInput(e.to_string()))?;

    let payload = JobPayload {
        platform: Platform::Bilibili,
        route: UploadRoute::Upos,
        channel_id: channel.id,
        channel_name: channel.name,
        title,
        description,
        category_id: None,
        visibility: args.visibility,
        audience: None,
        publish_at: args.publish_at,
        cdp_url: None,
        task_token: None,
        ad_slots: Vec::new(),
        content_owner: None,
        bilibili: Some(BilibiliJobPayload {
            tid,
            tid_v2: args.tid_v2,
            tags: clean_tags,
            copyright,
            dynamic: args.dynamic.unwrap_or_default(),
            no_reprint: args.no_reprint,
            dolby: args.dolby,
            hires: args.hires,
            charging,
            save_as_draft: args.draft,
            up_selection_reply: args.up_selection_reply,
            up_close_reply: args.up_close_reply,
            up_close_danmu: args.up_close_danmu,
            extra_fields,
            chapters,
            line,
            limit: args.limit,
            chunk_size: args.chunk_size,
            submit_api,
            proxy: args.proxy,
            publish_at_unix: publish_at_opt,
        }),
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
    let progress_cb = if json_mode {
        None
    } else {
        Some(ProgressCallback::Bytes(&mut bytes_printer))
    };

    let completed = running
        .execute(|rj| execute_upload_job(rj, None, progress_cb))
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
mod tests;
