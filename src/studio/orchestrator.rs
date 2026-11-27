use std::env;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::queue::CreationState;
use crate::upload;

use super::bridge::{BridgeError, StudioBridge};
use super::models::{RecoveryAction, StudioModels};
use super::schedule::{format_utc_rfc3339, verify_displayed_schedule};
use super::validator::{
    StudioAction, is_valid_channel_id, is_valid_video_id, sanitize_untrusted_text, validate_action,
};
use super::{
    EvidenceReport, LiveStatusReport, PageObservation, PauseReason, StudioBlockedInfo,
    StudioCheckpoint, StudioHooks, StudioIntent, StudioOutcome, StudioPhase, StudioReceipt,
};

const MAX_RECOVERY_ATTEMPTS: usize = 2;
const PRE_SUBMIT_DRAFT_ID_MAX_POLLS: usize = 40;
const DEFAULT_PRE_SUBMIT_DRAFT_POLL_MS: u64 = 250;

fn pre_submit_draft_poll_interval() -> Duration {
    let ms = env::var("SPOUT_STUDIO_POLL_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.min(2_000))
        .unwrap_or(DEFAULT_PRE_SUBMIT_DRAFT_POLL_MS);
    Duration::from_millis(ms)
}

/// Runs a YouTube Studio upload attempt using deterministic workflow rules,
/// bounded decision/general model roles, and strict pre-execution action validation.
pub fn run_studio_upload(
    intent: &StudioIntent,
    mut checkpoint: StudioCheckpoint,
    mut creation: CreationState,
    bridge: &mut dyn StudioBridge,
    models: &dyn StudioModels,
    hooks: &mut dyn StudioHooks,
) -> StudioOutcome {
    if let Some(blocked) = checkpoint.blocked.clone() {
        return StudioOutcome::Blocked {
            info: blocked,
            checkpoint,
        };
    }

    if hooks.is_cancelled() {
        return StudioOutcome::Cancelled {
            video_id: creation
                .known_id()
                .map(str::to_string)
                .or_else(|| checkpoint.draft_video_id.clone()),
            checkpoint,
        };
    }

    // 1) Attach to the selected already-running local Chromium over CDP via Browser Use.
    let attached = match bridge.attach(
        &intent.cdp_url,
        &intent.channel_id,
        checkpoint.tab_id.as_deref(),
    ) {
        Ok(res) => res,
        Err(BridgeError::Disconnected(detail)) => {
            if checkpoint.phase == StudioPhase::SubmissionUnconfirmed
                || (creation.is_unconfirmed()
                    && checkpoint.phase == StudioPhase::Transferring
                    && checkpoint.draft_video_id.is_none())
            {
                return StudioOutcome::PendingConfirmation {
                    checkpoint,
                    message: format!(
                        "browser disconnected while upload/submission state is unconfirmed ({detail}); restore connection and retry or reconcile"
                    ),
                };
            }
            return pause_job(
                &mut checkpoint,
                PauseReason::BrowserDisconnected {
                    detail: detail.clone(),
                },
                format!(
                    "browser disconnected while attaching to {}: {detail}",
                    intent.cdp_url
                ),
                hooks,
            );
        }
        Err(err) => {
            return StudioOutcome::Failed {
                checkpoint,
                error: err.to_string(),
            };
        }
    };

    checkpoint.tab_id = Some(attached.tab_id.clone());
    checkpoint.pause_reason = None;
    if checkpoint.phase == StudioPhase::Init {
        checkpoint.phase = StudioPhase::Attached;
    }
    if let Err(err) = hooks.save_checkpoint(&checkpoint) {
        let _ = bridge.detach_keep_alive();
        return StudioOutcome::Failed {
            checkpoint,
            error: format!("failed to persist Studio tab checkpoint: {err}"),
        };
    }
    let tab_id = attached.tab_id;

    // 2) If retrying with a manually verified video ID (CreationState::Known), never duplicate upload.
    //    - Post-submit (`SubmissionUnconfirmed` / `Submitted`): verify existing video directly via `query_status`.
    //    - Pre-submit (e.g. `--verified-video-id` on an open draft): verify the attached tab matches `known_id`
    //      and continue the remaining wizard steps without reselecting the file; if no open wizard exists,
    //      verify live Studio state (refusing to falsely complete an unsubmitted draft).
    let mut state = if let CreationState::Known(known_id) = &creation {
        if checkpoint.phase == StudioPhase::SubmissionUnconfirmed
            || checkpoint.phase == StudioPhase::Submitted
        {
            let outcome =
                reconcile_known_video(known_id, intent, &mut checkpoint, &tab_id, bridge, hooks);
            let _ = bridge.detach_keep_alive();
            return outcome;
        }
        let obs = match inspect_and_check_gate(
            &tab_id,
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
        if obs.receipt_confirmed && obs.confirmed_video_id.as_deref() == Some(known_id.as_str()) {
            let outcome =
                reconcile_known_video(known_id, intent, &mut checkpoint, &tab_id, bridge, hooks);
            let _ = bridge.detach_keep_alive();
            return outcome;
        }
        match obs.draft_video_id.as_deref() {
            Some(live_id) if live_id == known_id.as_str() => {
                checkpoint.draft_video_id = Some(known_id.clone());
                if checkpoint.phase.rank() < StudioPhase::Details.rank() {
                    checkpoint.phase = StudioPhase::Details;
                }
                if let Err(err) = hooks.save_checkpoint(&checkpoint) {
                    let _ = bridge.detach_keep_alive();
                    return StudioOutcome::Failed {
                        checkpoint,
                        error: format!("failed to persist verified draft checkpoint: {err}"),
                    };
                }
                obs
            }
            Some(other_id) => {
                let outcome = pause_job(
                    &mut checkpoint,
                    PauseReason::UserActionRequired {
                        detail: format!(
                            "attached Studio tab shows draft '{other_id}', which does not match verified video ID '{known_id}'"
                        ),
                    },
                    format!(
                        "refused to resume on mismatched draft '{other_id}' (expected verified video ID '{known_id}')"
                    ),
                    hooks,
                );
                let _ = bridge.detach_keep_alive();
                return outcome;
            }
            None => {
                // Dialog is currently closed on the attached tab: try reopening the exact verified
                // draft row by video_id (never by title, never reselecting the file).
                let reopen_action = StudioAction::ReopenDraft {
                    video_id: known_id.clone(),
                };
                if validate_action(&reopen_action, intent, &obs, &creation, &[]).is_ok() {
                    match bridge.execute_action(&tab_id, &intent.channel_id, None, &reopen_action) {
                        Ok(reopened) => {
                            observe_progress_and_draft(&reopened, intent, &mut checkpoint, hooks);
                            if let Err(outcome) =
                                check_gate_observation(&reopened, intent, &mut checkpoint, hooks)
                            {
                                let _ = bridge.detach_keep_alive();
                                return *outcome;
                            }
                            if reopened.draft_video_id.as_deref() == Some(known_id.as_str()) {
                                checkpoint.draft_video_id = Some(known_id.clone());
                                if checkpoint.phase.rank() < StudioPhase::Details.rank() {
                                    checkpoint.phase = StudioPhase::Details;
                                }
                                if let Err(err) = hooks.save_checkpoint(&checkpoint) {
                                    let _ = bridge.detach_keep_alive();
                                    return StudioOutcome::Failed {
                                        checkpoint,
                                        error: format!(
                                            "failed to persist reopened draft checkpoint: {err}"
                                        ),
                                    };
                                }
                                reopened
                            } else {
                                let outcome = reconcile_known_video(
                                    known_id,
                                    intent,
                                    &mut checkpoint,
                                    &tab_id,
                                    bridge,
                                    hooks,
                                );
                                let _ = bridge.detach_keep_alive();
                                return outcome;
                            }
                        }
                        Err(BridgeError::Disconnected(detail)) => {
                            let outcome = pause_job(
                                &mut checkpoint,
                                PauseReason::BrowserDisconnected {
                                    detail: detail.clone(),
                                },
                                format!(
                                    "browser disconnected while reopening Studio draft {known_id}: {detail}"
                                ),
                                hooks,
                            );
                            let _ = bridge.detach_keep_alive();
                            return outcome;
                        }
                        Err(_) => {
                            let outcome = reconcile_known_video(
                                known_id,
                                intent,
                                &mut checkpoint,
                                &tab_id,
                                bridge,
                                hooks,
                            );
                            let _ = bridge.detach_keep_alive();
                            return outcome;
                        }
                    }
                } else {
                    let outcome = reconcile_known_video(
                        known_id,
                        intent,
                        &mut checkpoint,
                        &tab_id,
                        bridge,
                        hooks,
                    );
                    let _ = bridge.detach_keep_alive();
                    return outcome;
                }
            }
        }
    } else {
        // 3) Inspect initial Studio state & verify sign-in/channel BEFORE any mutation.
        match inspect_and_check_gate(&tab_id, intent, &mut checkpoint, &creation, bridge, hooks) {
            Ok(obs) => obs,
            Err(outcome) => {
                let _ = bridge.detach_keep_alive();
                return *outcome;
            }
        }
    };

    // 4) Post-submit unconfirmed reconciliation: check task-linked evidence before proceeding.
    if checkpoint.phase == StudioPhase::SubmissionUnconfirmed {
        let outcome = reconcile_unconfirmed(
            intent,
            &mut checkpoint,
            &tab_id,
            bridge,
            hooks,
            "previous submission has no confirmed receipt",
        );
        match outcome {
            ReconcileDecision::Terminal(term) => {
                let _ = bridge.detach_keep_alive();
                return *term;
            }
            ReconcileDecision::ResumeDraft { video_id } => {
                checkpoint.draft_video_id = Some(video_id.clone());
                checkpoint.phase = StudioPhase::Details;
                if creation.is_none() {
                    creation = CreationState::Unconfirmed;
                    let _ = hooks.mark_unconfirmed(&checkpoint);
                } else if let Err(err) = hooks.save_checkpoint(&checkpoint) {
                    let _ = bridge.detach_keep_alive();
                    return StudioOutcome::Failed {
                        checkpoint,
                        error: format!("failed to save resumed draft checkpoint: {err}"),
                    };
                }
                state = match inspect_and_check_gate(
                    &tab_id,
                    intent,
                    &mut checkpoint,
                    &creation,
                    bridge,
                    hooks,
                ) {
                    Ok(obs) => obs,
                    Err(out) => {
                        let _ = bridge.detach_keep_alive();
                        return *out;
                    }
                };
                if state.draft_video_id.is_none() {
                    let reopen_action = StudioAction::ReopenDraft {
                        video_id: video_id.clone(),
                    };
                    if validate_action(&reopen_action, intent, &state, &creation, &[]).is_ok() {
                        match bridge.execute_action(
                            &tab_id,
                            &intent.channel_id,
                            None,
                            &reopen_action,
                        ) {
                            Ok(reopened) => {
                                observe_progress_and_draft(
                                    &reopened,
                                    intent,
                                    &mut checkpoint,
                                    hooks,
                                );
                                if let Err(out) = check_gate_observation(
                                    &reopened,
                                    intent,
                                    &mut checkpoint,
                                    hooks,
                                ) {
                                    let _ = bridge.detach_keep_alive();
                                    return *out;
                                }
                                if reopened.draft_video_id.as_deref() == Some(video_id.as_str()) {
                                    state = reopened;
                                }
                            }
                            Err(BridgeError::Disconnected(detail)) => {
                                let outcome = pause_job(
                                    &mut checkpoint,
                                    PauseReason::BrowserDisconnected {
                                        detail: detail.clone(),
                                    },
                                    format!(
                                        "browser disconnected while reopening Studio draft {video_id}: {detail}"
                                    ),
                                    hooks,
                                );
                                let _ = bridge.detach_keep_alive();
                                return outcome;
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        }
    } else if creation.is_unconfirmed()
        || checkpoint.phase.rank() >= StudioPhase::Transferring.rank()
    {
        // Pre-submit post-file resume: file selection already happened in a prior attempt.
        // Never reselect the video file; bind/verify draft identity on the same tab first.
        if creation.is_none() {
            if let Err(err) = hooks.mark_unconfirmed(&checkpoint) {
                let _ = bridge.detach_keep_alive();
                return StudioOutcome::Failed {
                    checkpoint,
                    error: format!("failed to persist post-file unconfirmed creation state: {err}"),
                };
            }
            creation = CreationState::Unconfirmed;
        }
        if let (Some(bound), Some(live)) = (
            checkpoint.draft_video_id.clone(),
            state.draft_video_id.clone(),
        ) && bound != live
        {
            let outcome = pause_job(
                &mut checkpoint,
                PauseReason::UserActionRequired {
                    detail: format!(
                        "attached Studio tab shows draft '{live}', which conflicts with bound draft '{bound}'"
                    ),
                },
                format!(
                    "refused to resume on conflicting Studio draft '{live}' (expected '{bound}')"
                ),
                hooks,
            );
            let _ = bridge.detach_keep_alive();
            return outcome;
        }
        if checkpoint.draft_video_id.is_none() {
            match reconcile_unconfirmed(
                intent,
                &mut checkpoint,
                &tab_id,
                bridge,
                hooks,
                "post-file upload has pending video identity",
            ) {
                ReconcileDecision::Terminal(term) => {
                    let _ = bridge.detach_keep_alive();
                    return *term;
                }
                ReconcileDecision::ResumeDraft { video_id } => {
                    checkpoint.draft_video_id = Some(video_id);
                    if checkpoint.phase.rank() < StudioPhase::Details.rank() {
                        checkpoint.phase = StudioPhase::Details;
                    }
                    if let Err(err) = hooks.save_checkpoint(&checkpoint) {
                        let _ = bridge.detach_keep_alive();
                        return StudioOutcome::Failed {
                            checkpoint,
                            error: format!("failed to persist recovered draft checkpoint: {err}"),
                        };
                    }
                    state = match inspect_and_check_gate(
                        &tab_id,
                        intent,
                        &mut checkpoint,
                        &creation,
                        bridge,
                        hooks,
                    ) {
                        Ok(obs) => obs,
                        Err(out) => {
                            let _ = bridge.detach_keep_alive();
                            return *out;
                        }
                    };
                }
            }
        } else if checkpoint.phase.rank() < StudioPhase::Details.rank() {
            checkpoint.phase = StudioPhase::Details;
            let _ = hooks.save_checkpoint(&checkpoint);
        }

        // If bound to a known draft ID on the attached tab but the upload dialog is currently
        // closed, reopen that exact draft row by ID (never title-only, never reselecting file).
        if let Some(bound_id) = checkpoint.draft_video_id.clone()
            && state.draft_video_id.is_none()
        {
            let reopen_action = StudioAction::ReopenDraft {
                video_id: bound_id.clone(),
            };
            if validate_action(&reopen_action, intent, &state, &creation, &[]).is_ok() {
                match bridge.execute_action(&tab_id, &intent.channel_id, None, &reopen_action) {
                    Ok(reopened) => {
                        observe_progress_and_draft(&reopened, intent, &mut checkpoint, hooks);
                        if let Err(out) =
                            check_gate_observation(&reopened, intent, &mut checkpoint, hooks)
                        {
                            let _ = bridge.detach_keep_alive();
                            return *out;
                        }
                        if reopened.draft_video_id.as_deref() == Some(bound_id.as_str()) {
                            state = reopened;
                        }
                    }
                    Err(BridgeError::Disconnected(detail)) => {
                        let outcome = pause_job(
                            &mut checkpoint,
                            PauseReason::BrowserDisconnected {
                                detail: detail.clone(),
                            },
                            format!(
                                "browser disconnected while reopening Studio draft {bound_id}: {detail}"
                            ),
                            hooks,
                        );
                        let _ = bridge.detach_keep_alive();
                        return outcome;
                    }
                    Err(_) => {}
                }
            }
        }
    }

    // 5) Step A: Open upload wizard & start video file transfer (strictly before any file selection).
    if checkpoint.phase.rank() < StudioPhase::Transferring.rank()
        && checkpoint.draft_video_id.is_none()
        && creation.is_none()
    {
        let _ = match run_step(
            "open_upload_wizard",
            StudioAction::OpenUploadWizard,
            &tab_id,
            intent,
            state,
            &mut checkpoint,
            &creation,
            bridge,
            models,
            hooks,
        ) {
            Ok(obs) => obs,
            Err(outcome) => {
                let _ = bridge.detach_keep_alive();
                return *outcome;
            }
        };

        if hooks.is_cancelled() {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Cancelled {
                video_id: checkpoint.draft_video_id.clone(),
                checkpoint,
            };
        }

        // Re-verify live channel/gate and validate select_video_file BEFORE persisting Unconfirmed.
        state = match inspect_and_check_gate(
            &tab_id,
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
        let select_action = StudioAction::SelectVideoFile {
            path: intent.video_path.clone(),
        };
        let allowed_ids: Vec<String> = state
            .available_branches
            .iter()
            .map(|b| b.id.clone())
            .collect();
        if let Err(err) = validate_action(&select_action, intent, &state, &creation, &allowed_ids) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: err,
            };
        }

        // Persist durable Unconfirmed creation state BEFORE triggering file upload so a premature
        // observation, crash, or failure after file selection can never lose creation or trigger a
        // duplicate file upload on retry.
        checkpoint.phase = StudioPhase::Transferring;
        if let Err(err) = hooks.mark_unconfirmed(&checkpoint) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: format!("failed to persist pre-file Unconfirmed checkpoint: {err}"),
            };
        }
        creation = CreationState::Unconfirmed;

        state = match bridge.execute_action(&tab_id, &intent.channel_id, None, &select_action) {
            Ok(next_state) => {
                observe_progress_and_draft(&next_state, intent, &mut checkpoint, hooks);
                if let Err(outcome) =
                    check_gate_observation(&next_state, intent, &mut checkpoint, hooks)
                {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
                next_state
            }
            Err(err) => {
                let outcome =
                    map_bridge_step_error(err, "select_video_file", &mut checkpoint, hooks);
                let _ = bridge.detach_keep_alive();
                return outcome;
            }
        };

        checkpoint.phase = StudioPhase::Details;
        if let Err(err) = hooks.save_checkpoint(&checkpoint) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: format!("failed to save transfer checkpoint: {err}"),
            };
        }
    }

    // 6) Step B: Basic information (title, description, explicit audience if provided) and optional thumbnail.
    if checkpoint.phase.rank() < StudioPhase::Monetization.rank() {
        state = match run_step(
            "fill_basic_details",
            StudioAction::FillBasicDetails {
                title: intent.title.clone(),
                description: intent.description.clone(),
                audience: intent.audience,
            },
            &tab_id,
            intent,
            state,
            &mut checkpoint,
            &creation,
            bridge,
            models,
            hooks,
        ) {
            Ok(obs) => obs,
            Err(outcome) => {
                let _ = bridge.detach_keep_alive();
                return *outcome;
            }
        };

        // Verify YouTube Studio displays the exact intended COPPA / Made for Kids selection.
        if state.audience_required && state.displayed_audience != Some(intent.audience) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: format!(
                    "Studio audience selection ({:?}) does not match intended audience ({:?})",
                    state.displayed_audience, intent.audience
                ),
            };
        }

        if let Some(thumb) = &intent.thumbnail_path {
            state = match run_step(
                "upload_thumbnail",
                StudioAction::UploadThumbnail {
                    path: thumb.clone(),
                },
                &tab_id,
                intent,
                state,
                &mut checkpoint,
                &creation,
                bridge,
                models,
                hooks,
            ) {
                Ok(obs) => obs,
                Err(outcome) => {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
            };
        }

        state = match run_step(
            "advance_from_details",
            StudioAction::AdvanceWizardStep,
            &tab_id,
            intent,
            state,
            &mut checkpoint,
            &creation,
            bridge,
            models,
            hooks,
        ) {
            Ok(obs) => obs,
            Err(outcome) => {
                let _ = bridge.detach_keep_alive();
                return *outcome;
            }
        };

        checkpoint.phase = StudioPhase::Monetization;
        if let Err(err) = hooks.save_checkpoint(&checkpoint) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: format!("failed to save details checkpoint: {err}"),
            };
        }
    }

    // 7) Step C: Monetization & Ad Suitability (only when channel has monetization enabled).
    if checkpoint.phase.rank() < StudioPhase::Checks.rank() {
        if checkpoint.phase.rank() < StudioPhase::AdSuitability.rank()
            && !checkpoint.monetization_applied
            && state.monetization_enabled
        {
            let selected_branch = if state.available_branches.len() > 1 {
                match models.select_branch(
                    "monetization",
                    intent,
                    &state,
                    &state.available_branches,
                ) {
                    Ok(choice) => Some(choice.branch_id),
                    Err(err) => {
                        let _ = bridge.detach_keep_alive();
                        return StudioOutcome::Failed {
                            checkpoint,
                            error: err,
                        };
                    }
                }
            } else {
                None
            };

            state = match run_step(
                "configure_monetization",
                StudioAction::ConfigureMonetization {
                    enable_ads: true,
                    ad_slots: intent.ad_slots.clone(),
                    branch_id: selected_branch,
                },
                &tab_id,
                intent,
                state,
                &mut checkpoint,
                &creation,
                bridge,
                models,
                hooks,
            ) {
                Ok(obs) => obs,
                Err(outcome) => {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
            };
            checkpoint.monetization_applied = true;

            state = match run_step(
                "advance_to_ad_suitability",
                StudioAction::AdvanceWizardStep,
                &tab_id,
                intent,
                state,
                &mut checkpoint,
                &creation,
                bridge,
                models,
                hooks,
            ) {
                Ok(obs) => obs,
                Err(outcome) => {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
            };

            checkpoint.phase = StudioPhase::AdSuitability;
            if let Err(err) = hooks.save_checkpoint(&checkpoint) {
                let _ = bridge.detach_keep_alive();
                return StudioOutcome::Failed {
                    checkpoint,
                    error: format!("failed to save monetization checkpoint: {err}"),
                };
            }
        }

        if !checkpoint.ad_suitability_certified
            && (state.monetization_enabled || state.ad_suitability_required)
        {
            state = match run_step(
                "certify_ad_suitability_none",
                StudioAction::CertifyAdSuitabilityNone,
                &tab_id,
                intent,
                state,
                &mut checkpoint,
                &creation,
                bridge,
                models,
                hooks,
            ) {
                Ok(obs) => obs,
                Err(outcome) => {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
            };
            checkpoint.ad_suitability_certified = true;

            state = match run_step(
                "advance_to_checks",
                StudioAction::AdvanceWizardStep,
                &tab_id,
                intent,
                state,
                &mut checkpoint,
                &creation,
                bridge,
                models,
                hooks,
            ) {
                Ok(obs) => obs,
                Err(outcome) => {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
            };
        }

        checkpoint.phase = StudioPhase::Checks;
        if let Err(err) = hooks.save_checkpoint(&checkpoint) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: format!("failed to save ad suitability checkpoint: {err}"),
            };
        }
    }

    // 8) Step D: Video Elements / Checks -> advance through intermediate steps to Visibility / Schedule.
    if checkpoint.phase.rank() < StudioPhase::VisibilityOrSchedule.rank() {
        for _ in 0..3 {
            if state.wizard_step.as_deref() == Some("visibility") {
                break;
            }
            let prev_step = state.wizard_step.clone();
            state = match run_step(
                "advance_to_visibility",
                StudioAction::AdvanceWizardStep,
                &tab_id,
                intent,
                state,
                &mut checkpoint,
                &creation,
                bridge,
                models,
                hooks,
            ) {
                Ok(obs) => obs,
                Err(outcome) => {
                    let _ = bridge.detach_keep_alive();
                    return *outcome;
                }
            };
            if prev_step.is_none() || state.wizard_step.as_deref() == Some("visibility") {
                break;
            }
            if state.wizard_step == prev_step {
                break;
            }
        }
        checkpoint.phase = StudioPhase::VisibilityOrSchedule;
        if let Err(err) = hooks.save_checkpoint(&checkpoint) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: format!("failed to save visibility phase checkpoint: {err}"),
            };
        }
    }

    // 9) Step E: Configure requested visibility OR scheduled publication time (and verify displayed instant!).
    if let Some(sched) = &intent.publish_at {
        let _ = match run_step(
            "configure_schedule",
            StudioAction::ConfigureSchedule {
                publish_at: sched.raw.clone(),
                utc_rfc3339: sched.utc_rfc3339.clone(),
                local_date: sched.local_date.clone(),
                local_time: sched.local_time.clone(),
                offset_minutes: sched.offset_minutes,
            },
            &tab_id,
            intent,
            state,
            &mut checkpoint,
            &creation,
            bridge,
            models,
            hooks,
        ) {
            Ok(obs) => obs,
            Err(outcome) => {
                let _ = bridge.detach_keep_alive();
                return *outcome;
            }
        };

        // Re-inspect and verify Studio displays the exact intended instant BEFORE submitting.
        state = match inspect_and_check_gate(
            &tab_id,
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

        let verified =
            match verify_displayed_schedule(sched, state.displayed_schedule_rfc3339.as_deref()) {
                Ok(v) => v,
                Err(err) => {
                    let _ = bridge.detach_keep_alive();
                    return StudioOutcome::Failed {
                        checkpoint,
                        error: err,
                    };
                }
            };
        checkpoint.verified_schedule_utc = Some(verified.utc_rfc3339);
        if let Err(err) = hooks.save_checkpoint(&checkpoint) {
            let _ = bridge.detach_keep_alive();
            return StudioOutcome::Failed {
                checkpoint,
                error: format!("failed to persist verified schedule checkpoint: {err}"),
            };
        }
    } else {
        let _ = match run_step(
            "configure_visibility",
            StudioAction::ConfigureVisibility {
                visibility: intent.visibility,
            },
            &tab_id,
            intent,
            state,
            &mut checkpoint,
            &creation,
            bridge,
            models,
            hooks,
        ) {
            Ok(obs) => obs,
            Err(outcome) => {
                let _ = bridge.detach_keep_alive();
                return *outcome;
            }
        };
    }

    // 10) Step F: Final submission -> persist Unconfirmed BEFORE clicking Save/Schedule!
    if hooks.is_cancelled() {
        let _ = bridge.detach_keep_alive();
        return StudioOutcome::Cancelled {
            video_id: checkpoint.draft_video_id.clone(),
            checkpoint,
        };
    }

    // Re-verify active Studio channel and sign-in gate immediately before final submit!
    state = match inspect_and_check_gate(&tab_id, intent, &mut checkpoint, &creation, bridge, hooks)
    {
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
        let interval = pre_submit_draft_poll_interval();
        for attempt in 0..PRE_SUBMIT_DRAFT_ID_MAX_POLLS {
            if hooks.is_cancelled() {
                let _ = bridge.detach_keep_alive();
                return StudioOutcome::Cancelled {
                    video_id: checkpoint.draft_video_id.clone(),
                    checkpoint,
                };
            }
            if !interval.is_zero() {
                thread::sleep(interval);
            }
            state = match inspect_and_check_gate(
                &tab_id,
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
                || attempt + 1 >= PRE_SUBMIT_DRAFT_ID_MAX_POLLS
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

    checkpoint.phase = StudioPhase::SubmissionUnconfirmed;
    if let Err(err) = hooks.mark_unconfirmed(&checkpoint) {
        let _ = bridge.detach_keep_alive();
        return StudioOutcome::Failed {
            checkpoint,
            error: format!("failed to persist pre-submit Unconfirmed checkpoint: {err}"),
        };
    }

    match bridge.execute_action(
        &tab_id,
        &intent.channel_id,
        checkpoint.draft_video_id.as_deref(),
        &submit,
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
                        &tab_id,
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
                &tab_id,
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
        Err(err) => {
            let reason = format!("submission receipt lost ({err})");
            let outcome = match reconcile_unconfirmed(
                intent,
                &mut checkpoint,
                &tab_id,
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

enum ReconcileDecision {
    Terminal(Box<StudioOutcome>),
    ResumeDraft { video_id: String },
}

fn reconcile_unconfirmed(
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

fn reconcile_known_video(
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

#[allow(clippy::too_many_arguments)]
fn run_step(
    step_name: &str,
    action: StudioAction,
    tab_id: &str,
    intent: &StudioIntent,
    mut state: PageObservation,
    checkpoint: &mut StudioCheckpoint,
    creation: &CreationState,
    bridge: &mut dyn StudioBridge,
    models: &dyn StudioModels,
    hooks: &mut dyn StudioHooks,
) -> Result<PageObservation, Box<StudioOutcome>> {
    if hooks.is_cancelled() {
        return Err(Box::new(StudioOutcome::Cancelled {
            video_id: checkpoint.draft_video_id.clone(),
            checkpoint: checkpoint.clone(),
        }));
    }

    // If multiple predefined branches apply at this step (and action itself isn't already carrying one
    // or merely advancing to the next wizard step), invoke the bounded decision model to choose
    // strictly among the enumerated branches.
    if state.available_branches.len() > 1
        && !matches!(
            action,
            StudioAction::ConfigureMonetization {
                branch_id: Some(_),
                ..
            } | StudioAction::AdvanceWizardStep
        )
    {
        let choice = models
            .select_branch(step_name, intent, &state, &state.available_branches)
            .map_err(|err| {
                Box::new(StudioOutcome::Failed {
                    checkpoint: checkpoint.clone(),
                    error: err,
                })
            })?;
        let allowed_ids: Vec<String> = state
            .available_branches
            .iter()
            .map(|b| b.id.clone())
            .collect();
        let branch_action = StudioAction::SelectBranch {
            branch_id: choice.branch_id,
        };
        validate_action(&branch_action, intent, &state, creation, &allowed_ids).map_err(|err| {
            Box::new(StudioOutcome::Failed {
                checkpoint: checkpoint.clone(),
                error: err,
            })
        })?;
        state = bridge
            .execute_action(
                tab_id,
                &intent.channel_id,
                checkpoint.draft_video_id.as_deref(),
                &branch_action,
            )
            .map_err(|err| Box::new(map_bridge_step_error(err, step_name, checkpoint, hooks)))?;
        observe_progress_and_draft(&state, intent, checkpoint, hooks);
        check_gate_observation(&state, intent, checkpoint, hooks)?;
    }

    let mut attempts = 0usize;
    loop {
        // Re-verify live channel/gate before executing each mutation.
        state = inspect_and_check_gate(tab_id, intent, checkpoint, creation, bridge, hooks)?;
        let allowed_ids: Vec<String> = state
            .available_branches
            .iter()
            .map(|b| b.id.clone())
            .collect();
        validate_action(&action, intent, &state, creation, &allowed_ids).map_err(|err| {
            Box::new(StudioOutcome::Failed {
                checkpoint: checkpoint.clone(),
                error: err,
            })
        })?;

        match bridge.execute_action(
            tab_id,
            &intent.channel_id,
            checkpoint.draft_video_id.as_deref(),
            &action,
        ) {
            Ok(next_state) => {
                observe_progress_and_draft(&next_state, intent, checkpoint, hooks);
                check_gate_observation(&next_state, intent, checkpoint, hooks)?;
                return Ok(next_state);
            }
            Err(BridgeError::Disconnected(detail)) => {
                return Err(Box::new(pause_job(
                    checkpoint,
                    PauseReason::BrowserDisconnected {
                        detail: detail.clone(),
                    },
                    format!("browser disconnected during {step_name}: {detail}"),
                    hooks,
                )));
            }
            Err(BridgeError::ActionFailed(err_msg)) => {
                if attempts >= MAX_RECOVERY_ATTEMPTS {
                    return Err(Box::new(StudioOutcome::Failed {
                        checkpoint: checkpoint.clone(),
                        error: format!(
                            "Studio step '{step_name}' failed after {MAX_RECOVERY_ATTEMPTS} recovery attempts: {err_msg}"
                        ),
                    }));
                }
                attempts += 1;

                // Refresh state before invoking general-purpose recovery model.
                state =
                    inspect_and_check_gate(tab_id, intent, checkpoint, creation, bridge, hooks)?;
                let proposal = models
                    .propose_recovery(
                        step_name,
                        &err_msg,
                        intent,
                        &state,
                        &state.available_branches,
                    )
                    .map_err(|model_err| {
                        Box::new(StudioOutcome::Failed {
                            checkpoint: checkpoint.clone(),
                            error: format!(
                                "Studio step '{step_name}' failed ({err_msg}); recovery diagnosis failed: {model_err}"
                            ),
                        })
                    })?;

                match proposal.action {
                    RecoveryAction::PauseForUser { reason } => {
                        let clean_reason = sanitize_untrusted_text(&reason, 200);
                        return Err(Box::new(pause_job(
                            checkpoint,
                            PauseReason::UserActionRequired {
                                detail: clean_reason.clone(),
                            },
                            format!(
                                "Studio paused at '{step_name}' for user action: {clean_reason}"
                            ),
                            hooks,
                        )));
                    }
                    other => {
                        let recovery_studio_action =
                            other.to_studio_action().expect("non-pause recovery action");
                        let allowed_ids: Vec<String> = state
                            .available_branches
                            .iter()
                            .map(|b| b.id.clone())
                            .collect();
                        // Strictly validate proposed recovery action against upload intent BEFORE executing!
                        validate_action(
                            &recovery_studio_action,
                            intent,
                            &state,
                            creation,
                            &allowed_ids,
                        )
                        .map_err(|val_err| {
                            Box::new(StudioOutcome::Failed {
                                checkpoint: checkpoint.clone(),
                                error: format!(
                                    "rejected unsafe recovery action proposed for '{step_name}': {val_err}"
                                ),
                            })
                        })?;

                        bridge
                            .execute_action(
                                tab_id,
                                &intent.channel_id,
                                checkpoint.draft_video_id.as_deref(),
                                &recovery_studio_action,
                            )
                            .map_err(|b_err| {
                                Box::new(map_bridge_step_error(b_err, step_name, checkpoint, hooks))
                            })?;

                        // Verify resulting state after recovery action BEFORE retrying the step.
                        let _ = inspect_and_check_gate(
                            tab_id, intent, checkpoint, creation, bridge, hooks,
                        )?;
                    }
                }
            }
            Err(err) => {
                return Err(Box::new(StudioOutcome::Failed {
                    checkpoint: checkpoint.clone(),
                    error: format!("Studio step '{step_name}' error: {err}"),
                }));
            }
        }
    }
}

fn inspect_and_check_gate(
    tab_id: &str,
    intent: &StudioIntent,
    checkpoint: &mut StudioCheckpoint,
    creation: &CreationState,
    bridge: &mut dyn StudioBridge,
    hooks: &mut dyn StudioHooks,
) -> Result<PageObservation, Box<StudioOutcome>> {
    let obs = match bridge.inspect_state(tab_id) {
        Ok(o) => o,
        Err(BridgeError::Disconnected(detail)) => {
            if checkpoint.phase == StudioPhase::SubmissionUnconfirmed
                || (creation.is_unconfirmed()
                    && checkpoint.phase == StudioPhase::Transferring
                    && checkpoint.draft_video_id.is_none())
            {
                return Err(Box::new(StudioOutcome::PendingConfirmation {
                    checkpoint: checkpoint.clone(),
                    message: format!(
                        "browser disconnected while upload/submission state is unconfirmed: {detail}"
                    ),
                }));
            }
            return Err(Box::new(pause_job(
                checkpoint,
                PauseReason::BrowserDisconnected {
                    detail: detail.clone(),
                },
                format!("browser disconnected while inspecting Studio state: {detail}"),
                hooks,
            )));
        }
        Err(err) => {
            return Err(Box::new(StudioOutcome::Failed {
                checkpoint: checkpoint.clone(),
                error: err.to_string(),
            }));
        }
    };

    observe_progress_and_draft(&obs, intent, checkpoint, hooks);
    check_gate_observation(&obs, intent, checkpoint, hooks)?;
    Ok(obs)
}

fn check_gate_observation(
    obs: &PageObservation,
    intent: &StudioIntent,
    checkpoint: &mut StudioCheckpoint,
    hooks: &mut dyn StudioHooks,
) -> Result<(), Box<StudioOutcome>> {
    if obs.sign_in_required {
        return Err(Box::new(pause_job(
            checkpoint,
            PauseReason::SignInRequired,
            "YouTube Studio requires sign-in in the selected Chrome/Chromium instance; sign in and run `spout jobs retry <JOB_ID>`".to_string(),
            hooks,
        )));
    }
    if obs.verification_required {
        let detail = obs
            .verification_detail
            .as_deref()
            .map(|d| sanitize_untrusted_text(d, 200));
        return Err(Box::new(pause_job(
            checkpoint,
            PauseReason::VerificationRequired {
                detail: detail.clone(),
            },
            format!(
                "YouTube Studio requires user verification{}; complete verification and run `spout jobs retry <JOB_ID>`",
                detail.map(|d| format!(" ({d})")).unwrap_or_default()
            ),
            hooks,
        )));
    }

    match obs.active_channel_id.as_deref() {
        Some(active) if is_valid_channel_id(active) && active == intent.channel_id => Ok(()),
        other => {
            let actual = other.map(|s| sanitize_untrusted_text(s, 64));
            Err(Box::new(pause_job(
                checkpoint,
                PauseReason::WrongChannel {
                    expected: intent.channel_id.clone(),
                    actual: actual.clone(),
                },
                format!(
                    "active YouTube Studio channel ({}) does not match target channel {}; switch channel in the selected browser and run `spout jobs retry <JOB_ID>`",
                    actual.as_deref().unwrap_or("none"),
                    intent.channel_id
                ),
                hooks,
            )))
        }
    }
}

fn observe_progress_and_draft(
    obs: &PageObservation,
    intent: &StudioIntent,
    checkpoint: &mut StudioCheckpoint,
    hooks: &mut dyn StudioHooks,
) {
    if let Some(pct) = obs.upload_percent {
        update_percent(pct, intent.video_size_bytes, checkpoint, hooks);
    }
    // Only bind a draft video ID when the active Studio channel matches the target channel,
    // and persist immediately so subsequent crashes/failures never lose draft identity.
    if obs.active_channel_id.as_deref() == Some(intent.channel_id.as_str())
        && let Some(vid) = obs
            .draft_video_id
            .as_deref()
            .filter(|v| is_valid_video_id(v))
        && checkpoint.draft_video_id.is_none()
    {
        checkpoint.draft_video_id = Some(vid.to_string());
        let _ = hooks.save_checkpoint(checkpoint);
    }
}

fn update_percent(
    raw_pct: u8,
    total_bytes: u64,
    checkpoint: &mut StudioCheckpoint,
    hooks: &mut dyn StudioHooks,
) {
    let clamped = raw_pct.min(100);
    if clamped > checkpoint.upload_percent {
        checkpoint.upload_percent = clamped;
        hooks.progress_percent(clamped, total_bytes);
    }
}

fn pause_job(
    checkpoint: &mut StudioCheckpoint,
    reason: PauseReason,
    message: String,
    hooks: &mut dyn StudioHooks,
) -> StudioOutcome {
    checkpoint.pause_reason = Some(reason.clone());
    let _ = hooks.save_checkpoint(checkpoint);
    StudioOutcome::Paused {
        reason,
        checkpoint: checkpoint.clone(),
        message,
    }
}

fn map_bridge_step_error(
    err: BridgeError,
    step_name: &str,
    checkpoint: &mut StudioCheckpoint,
    hooks: &mut dyn StudioHooks,
) -> StudioOutcome {
    match err {
        BridgeError::Disconnected(detail) => pause_job(
            checkpoint,
            PauseReason::BrowserDisconnected {
                detail: detail.clone(),
            },
            format!("browser disconnected during {step_name}: {detail}"),
            hooks,
        ),
        other => StudioOutcome::Failed {
            checkpoint: checkpoint.clone(),
            error: format!("Studio step '{step_name}' failed: {other}"),
        },
    }
}

fn build_receipt(
    video_id: &str,
    intent: &StudioIntent,
    checkpoint: &StudioCheckpoint,
) -> StudioReceipt {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    StudioReceipt {
        route: "studio".to_string(),
        video_id: video_id.to_string(),
        studio_url: upload::studio_edit_url(video_id),
        channel_id: intent.channel_id.clone(),
        cdp_url: intent.cdp_url.clone(),
        tab_id: checkpoint.tab_id.clone(),
        upload_percent: checkpoint.upload_percent,
        visibility: intent.visibility,
        scheduled_publish_at: checkpoint.verified_schedule_utc.clone(),
        monetization_applied: checkpoint.monetization_applied,
        ad_suitability_certified: checkpoint.ad_suitability_certified,
        receipt_confirmed: true,
        browser_kept_alive: true,
        tab_kept_alive: true,
        submitted_at: format_utc_rfc3339(now_secs),
    }
}
