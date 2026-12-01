pub mod bridge;
pub mod cdp;
mod client;
pub mod models;
pub mod orchestrator;
pub mod schedule;
pub mod validator;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::studio::schedule::ScheduledInstant;
pub use client::{StudioClient, StudioInputError, StudioRunError};

/// Target audience visibility for an uploaded video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    #[default]
    Private,
    Unlisted,
    Public,
}

/// Explicit audience classification for YouTube Studio (COPPA / Made for Kids).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    MadeForKids,
    NotMadeForKids,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", content = "id", rename_all = "snake_case")]
pub enum CreationState {
    #[default]
    None,
    Unconfirmed,
    Known(String),
}

impl CreationState {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn is_unconfirmed(&self) -> bool {
        matches!(self, Self::Unconfirmed)
    }

    pub fn known_id(&self) -> Option<&str> {
        match self {
            Self::Known(id) => Some(id.as_str()),
            _ => None,
        }
    }
}

/// Workflow phase persisted in a Studio job checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StudioPhase {
    #[default]
    Init,
    Attached,
    Transferring,
    Details,
    Monetization,
    AdSuitability,
    Checks,
    VisibilityOrSchedule,
    SubmissionUnconfirmed,
    Submitted,
}

impl StudioPhase {
    pub fn rank(self) -> u8 {
        match self {
            Self::Init => 0,
            Self::Attached => 1,
            Self::Transferring => 2,
            Self::Details => 3,
            Self::Monetization => 4,
            Self::AdSuitability => 5,
            Self::Checks => 6,
            Self::VisibilityOrSchedule => 7,
            Self::SubmissionUnconfirmed => 8,
            Self::Submitted => 9,
        }
    }
}

/// Reason a Studio upload paused for user action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PauseReason {
    BrowserDisconnected {
        detail: String,
    },
    SignInRequired,
    VerificationRequired {
        detail: Option<String>,
    },
    WrongChannel {
        expected: String,
        actual: Option<String>,
    },
    UserActionRequired {
        detail: String,
    },
}

/// Non-resumable wrong-channel block recorded for a confirmed Studio video ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioBlockedInfo {
    pub video_id: String,
    pub expected_channel_id: String,
    pub actual_channel_id: String,
    pub reason: String,
}

/// Durable checkpoint persisted for a Studio route job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioCheckpoint {
    pub route: String,
    pub cdp_url: String,
    pub task_token: String,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(default)]
    pub draft_video_id: Option<String>,
    #[serde(default)]
    pub phase: StudioPhase,
    #[serde(default)]
    pub upload_percent: u8,
    #[serde(default)]
    pub monetization_applied: bool,
    #[serde(default)]
    pub midrolls_skipped: bool,
    #[serde(default)]
    pub ad_suitability_certified: bool,
    #[serde(default)]
    pub verified_schedule_utc: Option<String>,
    #[serde(default)]
    pub audience: Option<Audience>,
    #[serde(default)]
    pub pause_reason: Option<PauseReason>,
    #[serde(default)]
    pub blocked: Option<StudioBlockedInfo>,
}

impl StudioCheckpoint {
    pub fn initial(cdp_url: String, task_token: String) -> Self {
        Self {
            route: "studio".to_string(),
            cdp_url,
            task_token,
            tab_id: None,
            draft_video_id: None,
            phase: StudioPhase::Init,
            upload_percent: 0,
            monetization_applied: false,
            midrolls_skipped: false,
            ad_suitability_certified: false,
            verified_schedule_utc: None,
            audience: None,
            pause_reason: None,
            blocked: None,
        }
    }
}

/// Durable Studio submission receipt retained in job history even after the browser closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioReceipt {
    pub route: String,
    pub video_id: String,
    pub studio_url: String,
    pub channel_id: String,
    pub cdp_url: String,
    #[serde(default)]
    pub tab_id: Option<String>,
    pub upload_percent: u8,
    pub visibility: Visibility,
    #[serde(default)]
    pub scheduled_publish_at: Option<String>,
    pub monetization_applied: bool,
    pub ad_suitability_certified: bool,
    pub receipt_confirmed: bool,
    pub browser_kept_alive: bool,
    pub tab_kept_alive: bool,
    pub submitted_at: String,
}

/// Immutable upload intent enforced by the Studio orchestrator and pre-execution validator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioIntent {
    pub channel_id: String,
    pub channel_name: String,
    pub video_path: PathBuf,
    pub video_size_bytes: u64,
    pub thumbnail_path: Option<PathBuf>,
    pub title: String,
    pub description: String,
    pub visibility: Visibility,
    pub audience: Audience,
    pub publish_at: Option<ScheduledInstant>,
    pub ad_slots: Vec<u64>,
    pub cdp_url: String,
    pub task_token: String,
}

/// One predefined workflow branch offered by the Studio UI at a branch point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchOption {
    pub id: String,
    pub label: String,
}

/// Raw page state observed from the Studio tab (untrusted until validated).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PageObservation {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub active_channel_id: Option<String>,
    #[serde(default)]
    pub sign_in_required: bool,
    #[serde(default)]
    pub verification_required: bool,
    #[serde(default)]
    pub verification_detail: Option<String>,
    #[serde(default)]
    pub wizard_step: Option<String>,
    #[serde(default)]
    pub upload_percent: Option<u8>,
    #[serde(default)]
    pub monetization_enabled: bool,
    #[serde(default)]
    pub midrolls_skipped: bool,
    #[serde(default)]
    pub ad_suitability_required: bool,
    #[serde(default)]
    pub draft_video_id: Option<String>,
    #[serde(default)]
    pub confirmed_video_id: Option<String>,
    #[serde(default)]
    pub receipt_confirmed: bool,
    #[serde(default)]
    pub displayed_visibility: Option<Visibility>,
    #[serde(default)]
    pub audience_required: bool,
    #[serde(default)]
    pub displayed_audience: Option<Audience>,
    #[serde(default)]
    pub displayed_schedule_rfc3339: Option<String>,
    #[serde(default)]
    pub available_branches: Vec<BranchOption>,
    #[serde(default)]
    pub dialog_message: Option<String>,
    #[serde(default)]
    pub page_summary: Option<String>,
}

/// Evidence returned when checking the original tab and target channel for an unconfirmed submission.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EvidenceReport {
    #[serde(default)]
    pub original_tab_checked: bool,
    #[serde(default)]
    pub channel_list_checked: bool,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub video_id: Option<String>,
    /// True only when evidence proves task linkage beyond a title match
    /// (e.g. same Studio tab session, draft video ID match, or task correlation/file match).
    #[serde(default)]
    pub task_linked: bool,
    /// True if only a title match was seen (explicitly insufficient per ADR 0005).
    #[serde(default)]
    pub title_match_only: bool,
    /// True if Studio shows the linked video is already saved or scheduled.
    #[serde(default)]
    pub submission_confirmed: bool,
    #[serde(default)]
    pub upload_percent: Option<u8>,
    #[serde(default)]
    pub displayed_schedule_rfc3339: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Live Studio status report returned by `spout jobs status <JOB_ID>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStatusReport {
    pub live_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdp_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub studio_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_percent: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processing_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publish_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<Visibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_publish_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Terminal outcome of executing a Studio upload attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StudioOutcome {
    Complete {
        receipt: StudioReceipt,
        checkpoint: StudioCheckpoint,
        /// The video was confirmed, but saving its checkpoint failed.
        checkpoint_error: Option<String>,
    },
    Paused {
        reason: PauseReason,
        checkpoint: StudioCheckpoint,
        message: String,
    },
    PendingConfirmation {
        checkpoint: StudioCheckpoint,
        message: String,
    },
    Blocked {
        info: StudioBlockedInfo,
        checkpoint: StudioCheckpoint,
        /// Saving the confirmed wrong-channel video checkpoint failed.
        checkpoint_error: Option<String>,
    },
    Failed {
        checkpoint: StudioCheckpoint,
        error: String,
    },
    Cancelled {
        checkpoint: StudioCheckpoint,
        video_id: Option<String>,
    },
}

/// Progress, checkpoint persistence, and cancellation for a blocking upload.
///
/// Persist the checkpoint and creation state together. `save_checkpoint`
/// retains the last creation state, while `mark_unconfirmed` and `mark_known`
/// change it. Pass both saved values back when resuming the same upload.
pub trait StudioHooks {
    fn progress_percent(&mut self, percent: u8, total_bytes: u64);
    fn save_checkpoint(&mut self, checkpoint: &StudioCheckpoint) -> Result<(), String>;
    fn mark_unconfirmed(&mut self, checkpoint: &StudioCheckpoint) -> Result<(), String>;
    fn mark_known(&mut self, video_id: &str, checkpoint: &StudioCheckpoint) -> Result<(), String>;
    fn is_cancelled(&mut self) -> bool;
}
