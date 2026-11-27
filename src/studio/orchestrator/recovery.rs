use crate::upload;

use super::build_receipt;
use super::steps::{pause_job, update_percent};
use crate::studio::bridge::{BridgeError, StudioBridge};
use crate::studio::schedule::verify_displayed_schedule;
use crate::studio::validator::is_valid_video_id;
use crate::studio::{
    EvidenceReport, LiveStatusReport, PauseReason, StudioBlockedInfo, StudioCheckpoint,
    StudioHooks, StudioIntent, StudioOutcome, StudioPhase,
};

/// Queries live video state from YouTube Studio without closing the browser or tab.
pub fn query_studio_live_status(
    cdp_url: &str,
    channel_id: &str,
    tab_id: Option<&str>,
    video_id: Option<&str>,
    bridge: &mut dyn StudioBridge,
) -> LiveStatusReport {
    let report = match bridge.query_status(cdp_url, channel_id, tab_id, video_id) {
        Ok(mut status) => {
            if status.cdp_url.is_none() {
                status.cdp_url = Some(cdp_url.to_string());
            }
            if status.channel_id.is_none() {
                status.channel_id = Some(channel_id.to_string());
            }
            if status.video_id.is_none() {
                status.video_id = video_id.map(str::to_string);
            }
            if status.studio_url.is_none()
                && let Some(vid) = status.video_id.as_deref()
            {
                status.studio_url = Some(upload::studio_edit_url(vid));
            }
            status
        }
        Err(err) => LiveStatusReport {
            live_verified: false,
            cdp_url: Some(cdp_url.to_string()),
            tab_id: tab_id.map(str::to_string),
            channel_id: Some(channel_id.to_string()),
            video_id: video_id.map(str::to_string),
            studio_url: video_id.map(upload::studio_edit_url),
            upload_percent: None,
            processing_state: None,
            publish_state: None,
            visibility: None,
            scheduled_publish_at: None,
            checks_state: None,
            note: Some(format!("Studio live status unavailable: {err}")),
        },
    };
    let _ = bridge.detach_keep_alive();
    report
}

/// Checks task-linked evidence on the original tab and target channel without mutating anything.
#[allow(clippy::too_many_arguments)]
pub fn check_unconfirmed_evidence(
    cdp_url: &str,
    channel_id: &str,
    tab_id: Option<&str>,
    draft_video_id: Option<&str>,
    task_token: &str,
    video_filename: &str,
    title: &str,
    bridge: &mut dyn StudioBridge,
) -> Result<EvidenceReport, BridgeError> {
    let res = bridge.check_evidence(
        cdp_url,
        channel_id,
        tab_id,
        draft_video_id,
        task_token,
        video_filename,
        title,
    );
    let _ = bridge.detach_keep_alive();
    res
}

pub(super) enum ReconcileDecision {
    Terminal(Box<StudioOutcome>),
    ResumeDraft { video_id: String },
}

pub(super) fn reconcile_unconfirmed(
    intent: &StudioIntent,
    checkpoint: &mut StudioCheckpoint,
    tab_id: &str,
    bridge: &mut dyn StudioBridge,
    hooks: &mut dyn StudioHooks,
    reason: &str,
) -> ReconcileDecision {
    let video_filename = intent
        .video_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let evidence = match bridge.check_evidence(
        &intent.cdp_url,
        &intent.channel_id,
        Some(tab_id),
        checkpoint.draft_video_id.as_deref(),
        &intent.task_token,
        video_filename,
        &intent.title,
    ) {
        Ok(ev) => ev,
        Err(err) => {
            return ReconcileDecision::Terminal(Box::new(StudioOutcome::PendingConfirmation {
                checkpoint: checkpoint.clone(),
                message: format!(
                    "{reason}; could not verify original tab/channel ({err}); task stays pending confirmation to prevent duplicate upload"
                ),
            }));
        }
    };

    if let Some(pct) = evidence.upload_percent {
        update_percent(pct, intent.video_size_bytes, checkpoint, hooks);
    }

    // ADR 0005: A matching title alone is insufficient!
    if evidence.title_match_only || !evidence.task_linked {
        return ReconcileDecision::Terminal(Box::new(StudioOutcome::PendingConfirmation {
            checkpoint: checkpoint.clone(),
            message: format!(
                "{reason}; no task-linked video evidence found (title match alone is insufficient); task stays pending confirmation until resolved with --verified-video-id or --confirmed-no-video"
            ),
        }));
    }

    let Some(vid) = evidence
        .video_id
        .as_deref()
        .filter(|v| is_valid_video_id(v))
    else {
        return ReconcileDecision::Terminal(Box::new(StudioOutcome::PendingConfirmation {
            checkpoint: checkpoint.clone(),
            message: format!(
                "{reason}; evidence did not identify a valid video ID; task stays pending confirmation"
            ),
        }));
    };

    // Refuse reconciliation if evidence video ID conflicts with the task's bound draft video ID.
    if let Some(bound_draft) = checkpoint.draft_video_id.as_deref()
        && bound_draft != vid
    {
        return ReconcileDecision::Terminal(Box::new(StudioOutcome::PendingConfirmation {
            checkpoint: checkpoint.clone(),
            message: format!(
                "{reason}; evidence video ID '{vid}' conflicts with bound draft video ID '{bound_draft}'; task stays pending confirmation"
            ),
        }));
    }

    match evidence.channel_id.as_deref() {
        Some(ch) if ch != intent.channel_id => {
            let info = StudioBlockedInfo {
                video_id: vid.to_string(),
                expected_channel_id: intent.channel_id.clone(),
                actual_channel_id: ch.to_string(),
                reason: format!(
                    "recovered video {vid} belongs to channel {ch}, expected {}",
                    intent.channel_id
                ),
            };
            checkpoint.blocked = Some(info.clone());
            let _ = hooks.mark_known(vid, checkpoint);
            return ReconcileDecision::Terminal(Box::new(StudioOutcome::Blocked {
                info,
                checkpoint: checkpoint.clone(),
            }));
        }
        Some(_) => {}
        None => {
            return ReconcileDecision::Terminal(Box::new(StudioOutcome::PendingConfirmation {
                checkpoint: checkpoint.clone(),
                message: format!(
                    "{reason}; evidence found video {vid} without verified channel ID; task stays pending confirmation"
                ),
            }));
        }
    }

    if evidence.submission_confirmed {
        let Some(tab_id) = checkpoint.tab_id.clone() else {
            return ReconcileDecision::Terminal(Box::new(StudioOutcome::PendingConfirmation {
                checkpoint: checkpoint.clone(),
                message: format!("{reason}; no task tab is available to verify the submission"),
            }));
        };
        return ReconcileDecision::Terminal(Box::new(reconcile_known_video(
            vid, intent, checkpoint, &tab_id, bridge, hooks,
        )));
    }

    ReconcileDecision::ResumeDraft {
        video_id: vid.to_string(),
    }
}

pub(super) fn reconcile_known_video(
    known_id: &str,
    intent: &StudioIntent,
    checkpoint: &mut StudioCheckpoint,
    tab_id: &str,
    bridge: &mut dyn StudioBridge,
    hooks: &mut dyn StudioHooks,
) -> StudioOutcome {
    if !is_valid_video_id(known_id) {
        return StudioOutcome::Failed {
            checkpoint: checkpoint.clone(),
            error: format!("invalid verified video ID '{known_id}'"),
        };
    }

    let status = match bridge.query_status(
        &intent.cdp_url,
        &intent.channel_id,
        Some(tab_id),
        Some(known_id),
    ) {
        Ok(s) => s,
        Err(BridgeError::Disconnected(detail)) => {
            return pause_job(
                checkpoint,
                PauseReason::BrowserDisconnected {
                    detail: detail.clone(),
                },
                format!("browser disconnected while verifying video {known_id}: {detail}"),
                hooks,
            );
        }
        Err(err) => {
            return StudioOutcome::Failed {
                checkpoint: checkpoint.clone(),
                error: format!("failed to verify Studio video {known_id}: {err}"),
            };
        }
    };

    match status.channel_id.as_deref() {
        Some(actual_ch) if actual_ch == intent.channel_id => {}
        Some(actual_ch) => {
            let info = StudioBlockedInfo {
                video_id: known_id.to_string(),
                expected_channel_id: intent.channel_id.clone(),
                actual_channel_id: actual_ch.to_string(),
                reason: format!(
                    "verified video {known_id} belongs to channel {actual_ch}, expected {}",
                    intent.channel_id
                ),
            };
            checkpoint.blocked = Some(info.clone());
            let _ = hooks.mark_known(known_id, checkpoint);
            return StudioOutcome::Blocked {
                info,
                checkpoint: checkpoint.clone(),
            };
        }
        None => {
            return pause_job(
                checkpoint,
                PauseReason::WrongChannel {
                    expected: intent.channel_id.clone(),
                    actual: None,
                },
                format!(
                    "could not verify target channel {} for existing video {known_id}; refusing unverified completion",
                    intent.channel_id
                ),
                hooks,
            );
        }
    }

    if !status.live_verified || status.video_id.as_deref() != Some(known_id) {
        return pause_job(
            checkpoint,
            PauseReason::UserActionRequired {
                detail: status
                    .note
                    .unwrap_or_else(|| format!("Studio could not verify video {known_id}")),
            },
            format!(
                "could not verify existing video {known_id} in Studio; refusing to create a duplicate"
            ),
            hooks,
        );
    }

    if status.publish_state.as_deref() == Some("draft") {
        return pause_job(
            checkpoint,
            PauseReason::UserActionRequired {
                detail: format!(
                    "Studio video {known_id} is still an unsubmitted draft; complete it on the original Studio tab before marking complete"
                ),
            },
            format!(
                "existing Studio video {known_id} is still an unsubmitted draft; refusing to mark upload complete"
            ),
            hooks,
        );
    }

    let result = if let Some(sched) = &intent.publish_at {
        if status.publish_state.as_deref() != Some("scheduled") {
            Err("Studio has not confirmed scheduled publication".to_string())
        } else if status.scheduled_publish_at.is_some() {
            verify_displayed_schedule(sched, status.scheduled_publish_at.as_deref()).map(
                |verified| {
                    checkpoint.verified_schedule_utc = Some(verified.utc_rfc3339);
                },
            )
        } else if checkpoint.verified_schedule_utc.as_deref() == Some(sched.utc_rfc3339.as_str()) {
            Ok(())
        } else {
            Err("Studio has not confirmed the requested publication time".to_string())
        }
    } else if !matches!(status.publish_state.as_deref(), Some("saved" | "published"))
        || status.visibility != Some(intent.visibility)
    {
        Err("Studio has not confirmed a save with the requested visibility".to_string())
    } else {
        Ok(())
    };
    if let Err(detail) = result {
        return pause_job(
            checkpoint,
            PauseReason::UserActionRequired {
                detail: detail.clone(),
            },
            format!("could not verify submission of Studio video {known_id}: {detail}"),
            hooks,
        );
    }

    if let Some(pct) = status.upload_percent {
        update_percent(pct, intent.video_size_bytes, checkpoint, hooks);
    }
    checkpoint.draft_video_id = Some(known_id.to_string());
    checkpoint.phase = StudioPhase::Submitted;
    checkpoint.pause_reason = None;
    let _ = hooks.mark_known(known_id, checkpoint);
    let receipt = build_receipt(known_id, intent, checkpoint);
    StudioOutcome::Complete {
        receipt,
        checkpoint: checkpoint.clone(),
    }
}
