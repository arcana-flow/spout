use std::env;
use std::thread;
use std::time::{Duration, Instant};

use crate::queue::CreationState;
use crate::studio::bridge::{BridgeError, StudioBridge};
use crate::studio::validator::{StudioAction, is_valid_video_id, validate_action};
use crate::studio::{
    StudioBlockedInfo, StudioCheckpoint, StudioHooks, StudioIntent, StudioOutcome, StudioPhase,
};

use super::build_receipt;
use super::recovery::{ReconcileDecision, reconcile_known_video, reconcile_unconfirmed};
use super::steps::{inspect_and_check_gate, observe_progress_and_draft};

const PRE_SUBMIT_DRAFT_ID_MAX_POLLS: usize = 40;
const DEFAULT_PRE_SUBMIT_DRAFT_POLL_MS: u64 = 250;
const PRE_SUBMIT_DRAFT_TIMEOUT: Duration = Duration::from_secs(600);

fn pre_submit_draft_poll_interval() -> Duration {
    let ms = env::var("SPOUT_STUDIO_POLL_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.min(2_000))
        .unwrap_or(DEFAULT_PRE_SUBMIT_DRAFT_POLL_MS);
    Duration::from_millis(ms)
}

pub(super) fn finish_upload(
    intent: &StudioIntent,
    mut checkpoint: StudioCheckpoint,
    creation: CreationState,
    tab_id: &str,
    bridge: &mut dyn StudioBridge,
    hooks: &mut dyn StudioHooks,
) -> StudioOutcome {
    // 10) Step F: Final submission -> persist Unconfirmed BEFORE clicking Save/Schedule!
    if hooks.is_cancelled() {
        let _ = bridge.detach_keep_alive();
        return StudioOutcome::Cancelled {
            video_id: checkpoint.draft_video_id.clone(),
            checkpoint,
        };
    }

    // Re-verify active Studio channel and sign-in gate immediately before final submit!
    let mut state =
        match inspect_and_check_gate(tab_id, intent, &mut checkpoint, &creation, bridge, hooks) {
            Ok(obs) => obs,
            Err(outcome) => {
                let _ = bridge.detach_keep_alive();
                return *outcome;
            }
        };

    // If file transfer/visibility completed before YouTube Studio finished minting the same-task
    // draft video ID on the open upload wizard, poll read-only within a strict bound while
    // re-checking channel/auth gates and cancellation on every tick. Never submits without a
    // verified draft video ID on the active tab.
    if creation.is_unconfirmed()
        && state.draft_video_id.is_none()
        && state.wizard_step.is_some()
        && !state.receipt_confirmed
    {
        let mut interval = pre_submit_draft_poll_interval();
        let deadline = Instant::now() + PRE_SUBMIT_DRAFT_TIMEOUT;
        let mut attempts = 0;
        loop {
            if hooks.is_cancelled() {
                let _ = bridge.detach_keep_alive();
                return StudioOutcome::Cancelled {
                    video_id: checkpoint.draft_video_id.clone(),
                    checkpoint,
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || (interval.is_zero() && attempts >= PRE_SUBMIT_DRAFT_ID_MAX_POLLS)
            {
                break;
            }
            thread::sleep(interval.min(remaining));
            if Instant::now() >= deadline {
                break;
            }
            interval = (interval * 2).min(Duration::from_secs(5));
            attempts += 1;
            state = match inspect_and_check_gate(
                tab_id,
                intent,
                &mut checkpoint,
                &creation,
                bridge,
                hooks,
            ) {
                Ok(obs) => obs,
                Err(outcome) => {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
            };
            if state
                .draft_video_id
                .as_deref()
                .is_some_and(is_valid_video_id)
                || state.wizard_step.is_none()
                || state.receipt_confirmed
            {
                break;
            }
        }
    }

    if let (Some(bound), Some(live)) = (
        checkpoint.draft_video_id.as_deref(),
        state.draft_video_id.as_deref(),
    ) && bound != live
    {
        let error = format!(
            "refused submit_save_or_schedule: active tab draft video ID '{live}' conflicts with bound draft video ID '{bound}'"
        );
        let _ = bridge.detach_keep_alive();
        return StudioOutcome::Failed { checkpoint, error };
    }

    let submit = StudioAction::SubmitSaveOrSchedule {
        visibility: intent.publish_at.is_none().then_some(intent.visibility),
        schedule_utc: intent
            .publish_at
            .as_ref()
            .map(|plan| plan.utc_rfc3339.clone()),
    };
    let allowed_branch_ids: Vec<String> = state
        .available_branches
        .iter()
        .map(|b| b.id.clone())
        .collect();
    if let Err(err) = validate_action(&submit, intent, &state, &creation, &allowed_branch_ids) {
        let _ = bridge.detach_keep_alive();
        return StudioOutcome::Failed {
            checkpoint,
            error: err,
        };
    }

    let prior_phase = checkpoint.phase;
    checkpoint.phase = StudioPhase::SubmissionUnconfirmed;
    if let Err(err) = hooks.mark_unconfirmed(&checkpoint) {
        let _ = bridge.detach_keep_alive();
        return StudioOutcome::Failed {
            checkpoint,
            error: format!("failed to persist pre-submit Unconfirmed checkpoint: {err}"),
        };
    }

    match bridge.execute_action(
        tab_id,
        &intent.channel_id,
        checkpoint.draft_video_id.as_deref(),
        &submit,
        &mut || hooks.is_cancelled(),
    ) {
        Ok(obs) => {
            observe_progress_and_draft(&obs, intent, &mut checkpoint, hooks);
            if obs.receipt_confirmed
                && let Some(raw_vid) = obs.confirmed_video_id.as_deref()
                && is_valid_video_id(raw_vid)
            {
                // Refuse direct success if the receipt video ID conflicts with the task's bound draft ID.
                if let Some(bound_draft) = checkpoint.draft_video_id.as_deref()
                    && bound_draft != raw_vid
                {
                    let message = format!(
                        "Studio receipt video ID '{raw_vid}' conflicts with bound draft video ID '{bound_draft}'; refusing to bind mismatched video"
                    );
                    let _ = bridge.detach_keep_alive();
                    return StudioOutcome::PendingConfirmation {
                        checkpoint,
                        message,
                    };
                }

                // Require verified target channel on the post-submit receipt (reject missing or mismatched).
                match obs.active_channel_id.as_deref() {
                    Some(actual_ch) if actual_ch == intent.channel_id => {}
                    Some(actual_ch) => {
                        let info = StudioBlockedInfo {
                            video_id: raw_vid.to_string(),
                            expected_channel_id: intent.channel_id.clone(),
                            actual_channel_id: actual_ch.to_string(),
                            reason: format!(
                                "confirmed Studio video {raw_vid} belongs to channel {actual_ch}, expected {}",
                                intent.channel_id
                            ),
                        };
                        checkpoint.blocked = Some(info.clone());
                        let _ = hooks.mark_known(raw_vid, &checkpoint);
                        let _ = bridge.detach_keep_alive();
                        return StudioOutcome::Blocked { info, checkpoint };
                    }
                    None => {
                        let _ = bridge.detach_keep_alive();
                        return StudioOutcome::PendingConfirmation {
                            checkpoint,
                            message: format!(
                                "Studio receipt for video {raw_vid} lacked a verified active channel ID; refusing unverified completion"
                            ),
                        };
                    }
                }

                if intent.publish_at.is_some()
                    || obs.displayed_visibility != Some(intent.visibility)
                {
                    let outcome = reconcile_known_video(
                        raw_vid,
                        intent,
                        &mut checkpoint,
                        tab_id,
                        bridge,
                        hooks,
                    );
                    let _ = bridge.detach_keep_alive();
                    return outcome;
                }

                let vid = raw_vid.to_string();
                checkpoint.draft_video_id = Some(vid.clone());
                checkpoint.phase = StudioPhase::Submitted;
                checkpoint.pause_reason = None;
                let _ = hooks.mark_known(&vid, &checkpoint);
                let receipt = build_receipt(&vid, intent, &checkpoint);
                let _ = bridge.detach_keep_alive();
                return StudioOutcome::Complete {
                    receipt,
                    checkpoint,
                };
            }

            // Submit returned without a confirmed receipt -> check task-linked evidence.
            let outcome = match reconcile_unconfirmed(
                intent,
                &mut checkpoint,
                tab_id,
                bridge,
                hooks,
                "Studio submission completed without a server receipt",
            ) {
                ReconcileDecision::Terminal(term) => *term,
                ReconcileDecision::ResumeDraft { video_id } => {
                    if checkpoint.draft_video_id.is_none() {
                        checkpoint.draft_video_id = Some(video_id.clone());
                    }
                    StudioOutcome::PendingConfirmation {
                        checkpoint: checkpoint.clone(),
                        message: format!(
                            "Studio still reports video '{video_id}' as an unsubmitted draft after submit without an explicit save rejection; outcome remains pending confirmation to avoid duplicate submission — inspect in Studio and retry latest attempt with --verified-video-id {video_id} or --confirmed-no-video"
                        ),
                    }
                }
            };
            let _ = bridge.detach_keep_alive();
            outcome
        }
        Err(BridgeError::Cancelled) => {
            checkpoint.phase = prior_phase;
            let _ = bridge.detach_keep_alive();
            super::steps::cancelled_outcome(&checkpoint)
        }
        Err(err) => {
            let reason = format!("submission receipt lost ({err})");
            let outcome = match reconcile_unconfirmed(
                intent,
                &mut checkpoint,
                tab_id,
                bridge,
                hooks,
                &reason,
            ) {
                ReconcileDecision::Terminal(term) => *term,
                ReconcileDecision::ResumeDraft { video_id } => {
                    if checkpoint.draft_video_id.is_none() {
                        checkpoint.draft_video_id = Some(video_id.clone());
                    }
                    StudioOutcome::PendingConfirmation {
                        checkpoint: checkpoint.clone(),
                        message: format!(
                            "{reason}; Studio still reports video '{video_id}' as a draft without an explicit save rejection; outcome remains pending confirmation until resolved"
                        ),
                    }
                }
            };
            let _ = bridge.detach_keep_alive();
            outcome
        }
    }
}
