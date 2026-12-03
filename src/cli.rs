use std::fmt;
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

/// Top-level CLI definition for Spout.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "spout", version, about = "Upload videos to video platforms")]
pub struct Cli {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

/// Top-level Spout subcommands.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Manage platform channel authorizations.
    Auth(AuthArgs),

    /// Upload a video to a target platform channel.
    Upload(Box<UploadArgs>),

    /// List, inspect, wait for, cancel, or retry upload jobs.
    Jobs(JobsArgs),

    /// Query settings for the authorized Bilibili account.
    Bilibili {
        #[command(subcommand)]
        command: BilibiliCommand,
    },

    /// Internal detached OAuth callback worker.
    #[command(name = "_auth-worker", hide = true)]
    AuthWorker(AuthWorkerArgs),

    /// Internal detached background upload queue worker.
    #[command(name = "_queue-worker", hide = true)]
    QueueWorker,
    #[command(name = "_check-studio-runtime", hide = true)]
    CheckStudioRuntime,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum BilibiliCommand {
    /// List available monthly charging tiers.
    ChargingTiers {
        #[arg(long)]
        channel: Option<String>,
    },
}

/// Arguments for the internal `_auth-worker` command.
#[derive(Debug, Clone, PartialEq, Eq, Args, Default)]
pub struct AuthWorkerArgs {
    /// Request optional youtubepartner scope for Content ID ad slots.
    #[arg(long)]
    pub partner: bool,

    /// Expected channel ID when account manages multiple channels.
    #[arg(long = "channel-id", value_name = "CHANNEL_ID")]
    pub channel_id: Option<String>,

    /// OAuth callback wait timeout in milliseconds.
    #[arg(long = "timeout-ms", value_name = "MILLIS")]
    pub timeout_ms: Option<u64>,
}

/// Arguments for `spout auth`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommand,
}

/// Subcommands under `spout auth`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AuthCommand {
    /// Authorize a channel on a platform.
    Login(AuthLoginArgs),

    /// List authorized channels.
    List(AuthListArgs),
}

/// Arguments for `spout auth list`.
#[derive(Debug, Clone, PartialEq, Eq, Args, Default)]
pub struct AuthListArgs {
    /// Filter authorized channels by platform.
    #[arg(long, value_enum)]
    pub platform: Option<Platform>,
}

/// Arguments for `spout auth login`.
#[derive(Debug, Clone, PartialEq, Eq, Args, Default)]
pub struct AuthLoginArgs {
    /// Target platform (`youtube` or `bilibili`).
    #[arg(long, value_enum, default_value_t = Platform::YouTube)]
    pub platform: Platform,

    /// Import Bilibili credentials from a cookies JSON file instead of TV QR login.
    #[arg(long = "cookie-file", value_name = "PATH")]
    pub cookie_file: Option<PathBuf>,

    /// Optional HTTP/SOCKS proxy URL for Bilibili login.
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Request optional youtubepartner scope for Content ID ad slots.
    #[arg(long)]
    pub partner: bool,

    /// Expected channel ID when account manages multiple channels.
    #[arg(long = "channel-id", value_name = "CHANNEL_ID")]
    pub channel_id: Option<String>,

    /// Callback wait timeout in seconds.
    #[arg(long = "timeout-secs", value_name = "SECONDS")]
    pub timeout_secs: Option<u64>,
}

/// Supported upload platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    #[default]
    #[value(name = "youtube")]
    YouTube,
    #[value(name = "bilibili")]
    Bilibili,
}

/// Bilibili copyright type for CLI parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum BilibiliCopyrightArg {
    #[default]
    Original,
    Reprint,
}

/// Selected upload route for a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UploadRoute {
    #[default]
    Studio,
    Api,
    Upos,
}

impl UploadRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Studio => "studio",
            Self::Api => "api",
            Self::Upos => "upos",
        }
    }
}

pub use crate::studio::{Audience, Visibility};

/// Arguments for `spout upload`.
#[derive(Debug, Clone, PartialEq, Eq, Args, Serialize, Deserialize)]
pub struct UploadArgs {
    /// Path to the video file to upload.
    #[arg(value_name = "VIDEO")]
    pub video: PathBuf,

    /// Target platform.
    #[arg(long, value_enum, default_value_t = Platform::YouTube)]
    pub platform: Platform,

    /// Use the YouTube Data API route instead of the default YouTube Studio route.
    #[arg(long)]
    pub api: bool,

    /// Target channel name or ID.
    #[arg(long, value_name = "NAME_OR_ID")]
    pub channel: Option<String>,

    /// Video title (appended to the existing title on the Studio route).
    #[arg(long)]
    pub title: Option<String>,

    /// Video description (appended to the existing description on the Studio route).
    #[arg(long)]
    pub description: Option<String>,

    /// Target visibility after upload settings complete.
    #[arg(long, value_enum, default_value_t = Visibility::Private)]
    pub visibility: Visibility,

    /// Explicit audience classification (`made-for-kids` or `not-made-for-kids`; Studio route only).
    #[arg(long, value_enum, conflicts_with = "api")]
    pub audience: Option<Audience>,

    /// Scheduled publication time at minute precision (RFC 3339 with timezone/UTC offset).
    #[arg(long = "publish-at", value_name = "RFC3339", conflicts_with = "api")]
    pub publish_at: Option<String>,

    /// Local Chrome/Chromium CDP endpoint URL for the Studio route.
    #[arg(long = "cdp-url", value_name = "URL", conflicts_with = "api")]
    pub cdp_url: Option<String>,

    /// Path to a custom thumbnail image.
    #[arg(long)]
    pub thumbnail: Option<PathBuf>,

    /// Mid-roll ad slot timestamp in seconds (repeatable).
    #[arg(long = "ad-slot", value_name = "SECONDS")]
    pub ad_slots: Vec<u64>,

    /// Content owner ID for Content ID advertising settings (API route only).
    #[arg(long = "content-owner", requires = "api")]
    pub content_owner: Option<String>,

    /// Bilibili partition ID (required for `--platform bilibili`).
    #[arg(long)]
    pub tid: Option<u16>,

    /// Bilibili v2 partition ID (optional).
    #[arg(long = "tid-v2")]
    pub tid_v2: Option<u32>,

    /// Bilibili video tag (repeatable or comma-separated; required for `--platform bilibili`).
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,

    /// Bilibili copyright mode (`original` or `reprint`).
    #[arg(long, value_enum)]
    pub copyright: Option<BilibiliCopyrightArg>,

    /// Bilibili reprint source description/URL (required when `--copyright reprint`).
    #[arg(long)]
    pub source: Option<String>,

    /// Bilibili space dynamic message.
    #[arg(long)]
    pub dynamic: Option<String>,

    /// Bilibili disallow reprint flag (`no_reprint=1`).
    #[arg(long = "no-reprint")]
    pub no_reprint: bool,

    /// Bilibili Dolby audio flag.
    #[arg(long)]
    pub dolby: bool,

    /// Bilibili Hi-Res audio flag.
    #[arg(long)]
    pub hires: bool,

    /// Enable Bilibili charging exclusivity with this monthly tier ID.
    #[arg(long, value_name = "ID")]
    pub charging_tier: Option<String>,

    /// Enable a Bilibili preview from 00:00 to this timestamp (requires ffprobe).
    #[arg(long, value_name = "TIME", requires = "charging_tier")]
    pub preview_end: Option<String>,

    /// Save the Bilibili upload as a draft for manual review.
    #[arg(long)]
    pub draft: bool,

    /// Bilibili curated comments flag (App submit API only).
    #[arg(long = "up-selection-reply")]
    pub up_selection_reply: bool,

    /// Bilibili close comments flag (App submit API only).
    #[arg(long = "up-close-reply")]
    pub up_close_reply: bool,

    /// Bilibili close danmu flag (App submit API only).
    #[arg(long = "up-close-danmu")]
    pub up_close_danmu: bool,

    /// Bilibili chapter timeline file, one timestamp and title per line (requires ffprobe).
    #[arg(long, value_name = "PATH")]
    pub chapters_file: Option<PathBuf>,

    /// Extra JSON fields merged into Bilibili submission payload.
    #[arg(long = "extra-fields", value_name = "JSON")]
    pub extra_fields: Option<String>,

    /// Bilibili UPOS upload line (`auto`, `bldsa`, `bda2`, `tx`, `txa`, `alia`, `estx`, `akbd`, etc.).
    #[arg(long)]
    pub line: Option<String>,

    /// Bilibili concurrent chunk upload workers (default: 3).
    #[arg(long, default_value_t = 3)]
    pub limit: usize,

    /// Bilibili UPOS chunk size override in bytes.
    #[arg(long = "chunk-size")]
    pub chunk_size: Option<usize>,

    /// Bilibili archive submission endpoint (`web`, `app`, or `bcut`; default: `web`).
    #[arg(long = "submit-api")]
    pub submit_api: Option<String>,

    /// Optional HTTP/SOCKS proxy URL for Bilibili uploads.
    #[arg(long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Queue the upload to run in the background.
    #[arg(long)]
    pub background: bool,
}

impl UploadArgs {
    /// Returns the selected upload route for the target platform.
    pub fn route(&self) -> UploadRoute {
        match self.platform {
            Platform::YouTube => {
                if self.api {
                    UploadRoute::Api
                } else {
                    UploadRoute::Studio
                }
            }
            Platform::Bilibili => UploadRoute::Upos,
        }
    }
}

/// Arguments for `spout jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct JobsArgs {
    #[command(subcommand)]
    pub command: JobsCommand,
}

/// Subcommands under `spout jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum JobsCommand {
    /// List recorded upload jobs.
    List,

    /// Inspect a specific job.
    Inspect(JobIdArgs),

    /// Query the video's current platform/Studio state for a job.
    Status(JobStatusArgs),

    /// Wait for a job to finish.
    Wait(JobIdArgs),

    /// Cancel a running, queued, paused, or pending-confirmation job.
    Cancel(JobIdArgs),

    /// Retry or recover a paused, pending-confirmation, failed, interrupted, or partial job.
    Retry(RetryArgs),
}

/// Positional job ID argument.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct JobIdArgs {
    /// Job identifier.
    #[arg(value_name = "JOB_ID")]
    pub job_id: String,
}

/// Arguments for `spout jobs status`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct JobStatusArgs {
    /// Job identifier.
    #[arg(value_name = "JOB_ID")]
    pub job_id: String,

    /// Optional local CDP endpoint override for live Studio verification.
    #[arg(long = "cdp-url", value_name = "URL")]
    pub cdp_url: Option<String>,
}

/// Arguments for `spout jobs retry`.
#[derive(Debug, Clone, PartialEq, Eq, Args, Serialize, Deserialize)]
pub struct RetryArgs {
    /// Job identifier to retry.
    #[arg(value_name = "JOB_ID")]
    pub job_id: String,

    /// Manual reconciliation flags for unconfirmed outcomes.
    #[command(flatten)]
    pub reconciliation: RetryReconciliationArgs,

    /// Explicit audience classification (`made-for-kids` or `not-made-for-kids`; Studio route only).
    #[arg(long, value_enum)]
    pub audience: Option<Audience>,
}

/// Mutually exclusive manual reconciliation flags for `spout jobs retry`.
#[derive(Debug, Clone, PartialEq, Eq, Args, Default, Serialize, Deserialize)]
#[group(required = false, multiple = false)]
pub struct RetryReconciliationArgs {
    /// Confirm that the platform did not create a video.
    #[arg(long = "confirmed-no-video")]
    pub confirmed_no_video: bool,

    /// Provide the verified platform video ID created by the original job.
    #[arg(long = "verified-video-id", value_name = "VIDEO_ID")]
    pub verified_video_id: Option<String>,
}

/// Parsed manual reconciliation choice for a retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetryReconciliation {
    ConfirmedNoVideo,
    VerifiedVideoId(String),
}

impl RetryArgs {
    /// Returns the selected manual reconciliation mode, if any.
    pub fn reconciliation_mode(&self) -> Option<RetryReconciliation> {
        if self.reconciliation.confirmed_no_video {
            Some(RetryReconciliation::ConfirmedNoVideo)
        } else {
            self.reconciliation
                .verified_video_id
                .clone()
                .map(RetryReconciliation::VerifiedVideoId)
        }
    }
}

/// Lossless serializable timestamp relative to the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTimestamp {
    pub secs: u64,
    pub nanos: u32,
}

/// Canonical absolute path and file metadata snapshot for change detection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFileSnapshot {
    pub canonical_path: PathBuf,
    pub size_bytes: u64,
    pub modified: Option<FileTimestamp>,
}

/// Captured snapshots for an upload's source files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSourceSnapshots {
    pub video: SourceFileSnapshot,
    pub thumbnail: Option<SourceFileSnapshot>,
}

/// Errors returned when capturing or verifying source file snapshots.
#[derive(Debug)]
pub enum SourceFileError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    NotAFile {
        path: PathBuf,
    },
    Changed {
        path: PathBuf,
    },
    InvalidPath {
        path: PathBuf,
        reason: String,
    },
}

impl fmt::Display for SourceFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(
                    f,
                    "failed to access source file {}: {source}",
                    path.display()
                )
            }
            Self::NotAFile { path } => {
                write!(f, "source path is not a regular file: {}", path.display())
            }
            Self::Changed { path } => {
                write!(
                    f,
                    "source file changed since submission: {}",
                    path.display()
                )
            }
            Self::InvalidPath { path, reason } => {
                write!(f, "invalid source file path {}: {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for SourceFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::NotAFile { .. } | Self::Changed { .. } | Self::InvalidPath { .. } => None,
        }
    }
}

impl SourceFileSnapshot {
    /// Resolves `path` to a canonical absolute path and records its metadata.
    pub fn capture(path: &Path) -> Result<Self, SourceFileError> {
        let canonical_path = fs::canonicalize(path).map_err(|source| SourceFileError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let metadata = read_file_metadata(&canonical_path)?;
        Ok(Self {
            canonical_path,
            size_bytes: metadata.len(),
            modified: extract_modified(&metadata),
        })
    }

    /// Validates that the recorded snapshot path is strictly canonical and safe.
    pub fn verify_path_syntax(&self) -> Result<(), SourceFileError> {
        if self.canonical_path.as_os_str().is_empty() || !self.canonical_path.is_absolute() {
            return Err(SourceFileError::InvalidPath {
                path: self.canonical_path.clone(),
                reason: "source path must be absolute".to_string(),
            });
        }
        if self
            .canonical_path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        {
            return Err(SourceFileError::InvalidPath {
                path: self.canonical_path.clone(),
                reason: "source path must not contain '.' or '..' components".to_string(),
            });
        }
        Ok(())
    }

    /// Verifies that the path remains canonical without symlinks and its size/mtime match.
    pub fn verify_unchanged(&self) -> Result<(), SourceFileError> {
        self.verify_path_syntax()?;
        let lmeta =
            fs::symlink_metadata(&self.canonical_path).map_err(|source| SourceFileError::Io {
                path: self.canonical_path.clone(),
                source,
            })?;
        if lmeta.file_type().is_symlink() {
            return Err(SourceFileError::InvalidPath {
                path: self.canonical_path.clone(),
                reason: "source path was replaced by a symlink".to_string(),
            });
        }
        if !lmeta.is_file() {
            return Err(SourceFileError::NotAFile {
                path: self.canonical_path.clone(),
            });
        }
        let recanonical =
            fs::canonicalize(&self.canonical_path).map_err(|source| SourceFileError::Io {
                path: self.canonical_path.clone(),
                source,
            })?;
        if recanonical != self.canonical_path {
            return Err(SourceFileError::InvalidPath {
                path: self.canonical_path.clone(),
                reason: "source path is no longer canonical (possible symlink substitution)"
                    .to_string(),
            });
        }
        let size_matches = lmeta.len() == self.size_bytes;
        let modified_matches = extract_modified(&lmeta) == self.modified;
        if !size_matches || !modified_matches {
            return Err(SourceFileError::Changed {
                path: self.canonical_path.clone(),
            });
        }
        Ok(())
    }
}

impl UploadSourceSnapshots {
    /// Captures snapshots for the video and optional thumbnail paths.
    pub fn capture(video: &Path, thumbnail: Option<&Path>) -> Result<Self, SourceFileError> {
        let video = SourceFileSnapshot::capture(video)?;
        let thumbnail = thumbnail.map(SourceFileSnapshot::capture).transpose()?;
        Ok(Self { video, thumbnail })
    }

    /// Captures snapshots from parsed `UploadArgs`.
    pub fn from_upload_args(args: &UploadArgs) -> Result<Self, SourceFileError> {
        Self::capture(&args.video, args.thumbnail.as_deref())
    }

    /// Verifies that all captured source files are still available and unchanged.
    pub fn verify_unchanged(&self) -> Result<(), SourceFileError> {
        self.video.verify_unchanged()?;
        if let Some(thumbnail) = &self.thumbnail {
            thumbnail.verify_unchanged()?;
        }
        Ok(())
    }
}

fn read_file_metadata(path: &Path) -> Result<Metadata, SourceFileError> {
    let metadata = fs::metadata(path).map_err(|source| SourceFileError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(SourceFileError::NotAFile {
            path: path.to_path_buf(),
        });
    }
    Ok(metadata)
}

fn extract_modified(metadata: &Metadata) -> Option<FileTimestamp> {
    let modified = metadata.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;
    Some(FileTimestamp {
        secs: duration.as_secs(),
        nanos: duration.subsec_nanos(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "spout_cli_test_{label}_{}_{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn clap_debug_assert_passes() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_global_json_and_auth_commands() {
        let login = Cli::try_parse_from(["spout", "auth", "login", "--json"]).unwrap();
        assert!(login.json);
        assert_eq!(
            login.command,
            Command::Auth(AuthArgs {
                command: AuthCommand::Login(AuthLoginArgs::default()),
            })
        );

        let login_opts = Cli::try_parse_from([
            "spout",
            "auth",
            "login",
            "--partner",
            "--channel-id",
            "UC_99",
            "--timeout-secs",
            "45",
        ])
        .unwrap();
        assert_eq!(
            login_opts.command,
            Command::Auth(AuthArgs {
                command: AuthCommand::Login(AuthLoginArgs {
                    platform: Platform::YouTube,
                    cookie_file: None,
                    proxy: None,
                    partner: true,
                    channel_id: Some("UC_99".to_string()),
                    timeout_secs: Some(45),
                }),
            })
        );

        let list = Cli::try_parse_from(["spout", "--json", "auth", "list"]).unwrap();
        assert!(list.json);
        assert_eq!(
            list.command,
            Command::Auth(AuthArgs {
                command: AuthCommand::List(AuthListArgs::default()),
            })
        );

        let bili_login = Cli::try_parse_from([
            "spout",
            "auth",
            "login",
            "--platform",
            "bilibili",
            "--cookie-file",
            "cookies.json",
        ])
        .unwrap();
        assert_eq!(
            bili_login.command,
            Command::Auth(AuthArgs {
                command: AuthCommand::Login(AuthLoginArgs {
                    platform: Platform::Bilibili,
                    cookie_file: Some(PathBuf::from("cookies.json")),
                    ..AuthLoginArgs::default()
                }),
            })
        );
    }

    #[test]
    fn parses_upload_defaults_and_all_flags() {
        let minimal = Cli::try_parse_from(["spout", "upload", "video.mp4"]).unwrap();
        assert!(!minimal.json);
        assert_eq!(
            minimal.command,
            Command::Upload(Box::new(UploadArgs {
                video: PathBuf::from("video.mp4"),
                platform: Platform::YouTube,
                api: false,
                channel: None,
                title: None,
                description: None,
                visibility: Visibility::Private,
                audience: None,
                publish_at: None,
                cdp_url: None,
                thumbnail: None,
                ad_slots: Vec::new(),
                content_owner: None,
                tid: None,
                tid_v2: None,
                tags: Vec::new(),
                copyright: None,
                source: None,
                dynamic: None,
                no_reprint: false,
                dolby: false,
                hires: false,
                charging_tier: None,
                preview_end: None,
                draft: false,
                up_selection_reply: false,
                up_close_reply: false,
                up_close_danmu: false,
                extra_fields: None,
                chapters_file: None,
                line: None,
                limit: 3,
                chunk_size: None,
                submit_api: None,
                proxy: None,
                background: false,
            }))
        );

        let studio_full = Cli::try_parse_from([
            "spout",
            "--json",
            "upload",
            "clip.mp4",
            "--platform",
            "youtube",
            "--channel",
            "UC123",
            "--title",
            "Demo",
            "--description",
            "Desc",
            "--visibility",
            "unlisted",
            "--publish-at",
            "2026-12-01T15:00:00+08:00",
            "--cdp-url",
            "http://127.0.0.1:9222",
            "--thumbnail",
            "thumb.png",
            "--ad-slot",
            "15",
            "--ad-slot",
            "90",
            "--background",
        ])
        .unwrap();
        assert!(studio_full.json);
        assert_eq!(
            studio_full.command,
            Command::Upload(Box::new(UploadArgs {
                video: PathBuf::from("clip.mp4"),
                platform: Platform::YouTube,
                api: false,
                channel: Some("UC123".to_string()),
                title: Some("Demo".to_string()),
                description: Some("Desc".to_string()),
                visibility: Visibility::Unlisted,
                audience: None,
                publish_at: Some("2026-12-01T15:00:00+08:00".to_string()),
                cdp_url: Some("http://127.0.0.1:9222".to_string()),
                thumbnail: Some(PathBuf::from("thumb.png")),
                ad_slots: vec![15, 90],
                content_owner: None,
                tid: None,
                tid_v2: None,
                tags: Vec::new(),
                copyright: None,
                source: None,
                dynamic: None,
                no_reprint: false,
                dolby: false,
                hires: false,
                charging_tier: None,
                preview_end: None,
                draft: false,
                up_selection_reply: false,
                up_close_reply: false,
                up_close_danmu: false,
                extra_fields: None,
                chapters_file: None,
                line: None,
                limit: 3,
                chunk_size: None,
                submit_api: None,
                proxy: None,
                background: true,
            }))
        );

        let bili_full = Cli::try_parse_from([
            "spout",
            "upload",
            "clip.mp4",
            "--platform",
            "bilibili",
            "--tid",
            "17",
            "--tag",
            "gaming,rust",
            "--visibility",
            "public",
            "--line",
            "bda2",
            "--limit",
            "4",
            "--submit-api",
            "web",
        ])
        .unwrap();
        match bili_full.command {
            Command::Upload(args) => {
                assert_eq!(args.route(), UploadRoute::Upos);
                assert_eq!(args.tid, Some(17));
                assert_eq!(args.limit, 4);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let api_full = Cli::try_parse_from([
            "spout",
            "--json",
            "upload",
            "clip.mp4",
            "--api",
            "--channel",
            "UC123",
            "--content-owner",
            "owner-1",
            "--ad-slot",
            "30",
        ])
        .unwrap();
        match api_full.command {
            Command::Upload(args) => {
                assert_eq!(args.route(), UploadRoute::Api);
                assert_eq!(args.content_owner.as_deref(), Some("owner-1"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Incompatible flag combinations must be rejected.
        assert!(
            Cli::try_parse_from([
                "spout",
                "upload",
                "clip.mp4",
                "--api",
                "--publish-at",
                "2026-12-01T15:00:00Z",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "spout",
                "upload",
                "clip.mp4",
                "--api",
                "--cdp-url",
                "http://127.0.0.1:9222",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from(["spout", "upload", "clip.mp4", "--content-owner", "owner-1",])
                .is_err()
        );
    }

    #[test]
    fn parses_jobs_and_mutually_exclusive_retry_flags() {
        assert_eq!(
            Cli::try_parse_from(["spout", "jobs", "list"])
                .unwrap()
                .command,
            Command::Jobs(JobsArgs {
                command: JobsCommand::List,
            })
        );

        assert_eq!(
            Cli::try_parse_from(["spout", "jobs", "inspect", "job-1"])
                .unwrap()
                .command,
            Command::Jobs(JobsArgs {
                command: JobsCommand::Inspect(JobIdArgs {
                    job_id: "job-1".to_string(),
                }),
            })
        );

        assert_eq!(
            Cli::try_parse_from([
                "spout",
                "jobs",
                "status",
                "job-1",
                "--cdp-url",
                "http://127.0.0.1:9222",
            ])
            .unwrap()
            .command,
            Command::Jobs(JobsArgs {
                command: JobsCommand::Status(JobStatusArgs {
                    job_id: "job-1".to_string(),
                    cdp_url: Some("http://127.0.0.1:9222".to_string()),
                }),
            })
        );

        assert_eq!(
            Cli::try_parse_from(["spout", "jobs", "wait", "job-2"])
                .unwrap()
                .command,
            Command::Jobs(JobsArgs {
                command: JobsCommand::Wait(JobIdArgs {
                    job_id: "job-2".to_string(),
                }),
            })
        );

        assert_eq!(
            Cli::try_parse_from(["spout", "jobs", "cancel", "job-3"])
                .unwrap()
                .command,
            Command::Jobs(JobsArgs {
                command: JobsCommand::Cancel(JobIdArgs {
                    job_id: "job-3".to_string(),
                }),
            })
        );

        let retry_no_video =
            Cli::try_parse_from(["spout", "jobs", "retry", "job-4", "--confirmed-no-video"])
                .unwrap();
        match retry_no_video.command {
            Command::Jobs(JobsArgs {
                command: JobsCommand::Retry(args),
            }) => {
                assert_eq!(
                    args.reconciliation_mode(),
                    Some(RetryReconciliation::ConfirmedNoVideo)
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let retry_verified = Cli::try_parse_from([
            "spout",
            "jobs",
            "retry",
            "job-4",
            "--verified-video-id",
            "vid-99",
        ])
        .unwrap();
        match retry_verified.command {
            Command::Jobs(JobsArgs {
                command: JobsCommand::Retry(args),
            }) => {
                assert_eq!(
                    args.reconciliation_mode(),
                    Some(RetryReconciliation::VerifiedVideoId("vid-99".to_string()))
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let conflict = Cli::try_parse_from([
            "spout",
            "jobs",
            "retry",
            "job-4",
            "--confirmed-no-video",
            "--verified-video-id",
            "vid-99",
        ]);
        assert!(conflict.is_err());
    }

    #[test]
    fn parses_hidden_workers_and_hides_them_from_help() {
        let cmd = Cli::command();
        assert_eq!(cmd.get_version(), Some(env!("CARGO_PKG_VERSION")));
        let help = Cli::command().render_help().to_string();
        assert!(!help.contains("_auth-worker"));
        assert!(!help.contains("_queue-worker"));

        assert_eq!(
            Cli::try_parse_from(["spout", "_auth-worker"])
                .unwrap()
                .command,
            Command::AuthWorker(AuthWorkerArgs::default())
        );
        assert_eq!(
            Cli::try_parse_from([
                "spout",
                "_auth-worker",
                "--partner",
                "--channel-id",
                "UC_W",
                "--timeout-ms",
                "5000",
            ])
            .unwrap()
            .command,
            Command::AuthWorker(AuthWorkerArgs {
                partner: true,
                channel_id: Some("UC_W".to_string()),
                timeout_ms: Some(5000),
            })
        );
        assert_eq!(
            Cli::try_parse_from(["spout", "_queue-worker"])
                .unwrap()
                .command,
            Command::QueueWorker
        );
    }

    #[test]
    fn captures_serializes_and_verifies_source_file_snapshots() {
        let dir = TempDir::new("snapshot");
        let nested = dir.path.join("sub");
        fs::create_dir_all(&nested).unwrap();

        let video_path = dir.path.join("video.mp4");
        let thumb_path = dir.path.join("thumb.jpg");
        fs::write(&video_path, b"video-bytes").unwrap();
        fs::write(&thumb_path, b"thumb-bytes").unwrap();

        let rel_video = nested.join("../video.mp4");
        let snapshots = UploadSourceSnapshots::capture(&rel_video, Some(&thumb_path)).unwrap();

        assert!(snapshots.video.canonical_path.is_absolute());
        assert_eq!(
            snapshots.video.canonical_path,
            fs::canonicalize(&video_path).unwrap()
        );
        assert_eq!(snapshots.video.size_bytes, 11);

        let serialized = serde_json::to_string(&snapshots).unwrap();
        let deserialized: UploadSourceSnapshots = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, snapshots);
        deserialized.verify_unchanged().unwrap();

        fs::write(&video_path, b"video-bytes-modified").unwrap();
        let err = deserialized.verify_unchanged().unwrap_err();
        assert!(matches!(err, SourceFileError::Changed { .. }));
    }

    #[test]
    fn rejects_directory_and_missing_source_paths() {
        let dir = TempDir::new("errors");
        let dir_err = SourceFileSnapshot::capture(&dir.path).unwrap_err();
        assert!(matches!(dir_err, SourceFileError::NotAFile { .. }));

        let missing_err = SourceFileSnapshot::capture(&dir.path.join("missing.mp4")).unwrap_err();
        assert!(matches!(missing_err, SourceFileError::Io { .. }));
    }

    #[test]
    fn rejects_unsafe_deserialized_paths_and_symlink_substitutions() {
        let relative = SourceFileSnapshot {
            canonical_path: PathBuf::from("relative/video.mp4"),
            size_bytes: 5,
            modified: None,
        };
        assert!(matches!(
            relative.verify_unchanged().unwrap_err(),
            SourceFileError::InvalidPath { .. }
        ));

        let traversal = SourceFileSnapshot {
            canonical_path: std::env::temp_dir().join("foo/../video.mp4"),
            size_bytes: 5,
            modified: None,
        };
        assert!(matches!(
            traversal.verify_unchanged().unwrap_err(),
            SourceFileError::InvalidPath { .. }
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let dir = TempDir::new("symlink");
            let real_file = dir.path.join("real.mp4");
            let decoy_file = dir.path.join("decoy.mp4");
            fs::write(&real_file, b"hello").unwrap();
            fs::write(&decoy_file, b"hello").unwrap();
            let snap = SourceFileSnapshot::capture(&real_file).unwrap();

            // Replace leaf with symlink to decoy.
            fs::remove_file(&real_file).unwrap();
            symlink(&decoy_file, &real_file).unwrap();
            assert!(matches!(
                snap.verify_unchanged().unwrap_err(),
                SourceFileError::InvalidPath { .. }
            ));

            // Replace ancestor dir with symlink.
            let sub_dir = dir.path.join("sub");
            fs::create_dir_all(&sub_dir).unwrap();
            let nested = sub_dir.join("clip.mp4");
            fs::write(&nested, b"hello").unwrap();
            let nested_snap = SourceFileSnapshot::capture(&nested).unwrap();

            let alt_dir = dir.path.join("alt");
            fs::create_dir_all(&alt_dir).unwrap();
            fs::write(alt_dir.join("clip.mp4"), b"hello").unwrap();
            fs::remove_dir_all(&sub_dir).unwrap();
            symlink(&alt_dir, &sub_dir).unwrap();
            assert!(matches!(
                nested_snap.verify_unchanged().unwrap_err(),
                SourceFileError::InvalidPath { .. }
            ));
        }
    }
}
