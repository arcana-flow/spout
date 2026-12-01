use std::time::{SystemTime, UNIX_EPOCH};

use crate::studio::CreationState;
use crate::studio::Visibility;
use crate::upload;

use super::bridge::{BridgeError, StudioBridge};
use super::models::StudioModels;
use super::schedule::{format_utc_rfc3339, verify_displayed_schedule};
use super::validator::{StudioAction, sanitize_untrusted_text, validate_action};
use super::{
    PauseReason, StudioCheckpoint, StudioHooks, StudioIntent, StudioOutcome, StudioPhase,
    StudioReceipt,
};

mod recovery;
mod steps;
mod submit;

use recovery::{ReconcileDecision, reconcile_known_video, reconcile_unconfirmed};
pub use recovery::{check_unconfirmed_evidence, query_studio_live_status};
use steps::{
    cancelled_outcome, check_gate_observation, inspect_and_check_gate, map_bridge_step_error,
    observe_progress_and_draft, pause_job, run_step,
};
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
            checkpoint_error: None,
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
        &mut || hooks.is_cancelled(),
    ) {
        Ok(res) => res,
        Err(BridgeError::Cancelled) => {
            let _ = bridge.detach_keep_alive();
            return cancelled_outcome(&checkpoint);
        }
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
                    match bridge.execute_action(
                        &tab_id,
                        &intent.channel_id,
                        None,
                        &reopen_action,
                        &mut || hooks.is_cancelled(),
                    ) {
                        Err(BridgeError::Cancelled) => {
                            let _ = bridge.detach_keep_alive();
                            return cancelled_outcome(&checkpoint);
                        }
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
                            &mut || hooks.is_cancelled(),
                        ) {
                            Err(BridgeError::Cancelled) => {
                                let _ = bridge.detach_keep_alive();
                                return cancelled_outcome(&checkpoint);
                            }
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
                match bridge.execute_action(
                    &tab_id,
                    &intent.channel_id,
                    None,
                    &reopen_action,
                    &mut || hooks.is_cancelled(),
                ) {
                    Err(BridgeError::Cancelled) => {
                        let _ = bridge.detach_keep_alive();
                        return cancelled_outcome(&checkpoint);
                    }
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
        if state
            .dialog_message
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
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
            if let Some(dialog) = state
                .dialog_message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let clean_dialog = sanitize_untrusted_text(dialog, 200);
                let outcome = pause_job(
                    &mut checkpoint,
                    PauseReason::UserActionRequired {
                        detail: clean_dialog.clone(),
                    },
                    format!(
                        "Studio blocked by modal dialog before selecting video file: {clean_dialog}; resolve it in the browser and run `spout jobs retry <JOB_ID>`"
                    ),
                    hooks,
                );
                let _ = bridge.detach_keep_alive();
                return outcome;
            }
        }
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

        state = match bridge.execute_action(
            &tab_id,
            &intent.channel_id,
            None,
            &select_action,
            &mut || hooks.is_cancelled(),
        ) {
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
    if checkpoint.phase.rank() < StudioPhase::Checks.rank()
        || state.wizard_step.as_deref() == Some("ad_suitability")
    {
        if checkpoint.phase.rank() < StudioPhase::AdSuitability.rank()
            && !checkpoint.monetization_applied
            && state.monetization_enabled
            && state.wizard_step.as_deref() != Some("ad_suitability")
        {
            state = match run_step(
                "configure_monetization",
                StudioAction::ConfigureMonetization {
                    enable_ads: true,
                    ad_slots: intent.ad_slots.clone(),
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
            checkpoint.midrolls_skipped = state.midrolls_skipped;
            if let Err(err) = hooks.save_checkpoint(&checkpoint) {
                let _ = bridge.detach_keep_alive();
                return StudioOutcome::Failed {
                    checkpoint,
                    error: format!("failed to save monetization checkpoint: {err}"),
                };
            }
        }

        if checkpoint.phase.rank() < StudioPhase::AdSuitability.rank()
            && checkpoint.monetization_applied
        {
            if state.wizard_step.as_deref() == Some("monetization") {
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
            }

            checkpoint.phase = StudioPhase::AdSuitability;
            if let Err(err) = hooks.save_checkpoint(&checkpoint) {
                let _ = bridge.detach_keep_alive();
                return StudioOutcome::Failed {
                    checkpoint,
                    error: format!("failed to save monetization checkpoint: {err}"),
                };
            }
        }

        if state.wizard_step.as_deref() == Some("ad_suitability")
            || !checkpoint.ad_suitability_certified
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
        }

        if checkpoint.ad_suitability_certified
            && state.wizard_step.as_deref() == Some("ad_suitability")
        {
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

    submit::finish_upload(intent, checkpoint, creation, &tab_id, bridge, hooks)
}

fn complete_upload(
    video_id: &str,
    intent: &StudioIntent,
    mut checkpoint: StudioCheckpoint,
    hooks: &mut dyn StudioHooks,
) -> StudioOutcome {
    checkpoint.draft_video_id = Some(video_id.to_string());
    checkpoint.phase = StudioPhase::Submitted;
    checkpoint.pause_reason = None;
    let checkpoint_error = hooks.mark_known(video_id, &checkpoint).err();
    StudioOutcome::Complete {
        receipt: build_receipt(video_id, intent, &checkpoint),
        checkpoint,
        checkpoint_error,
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
        visibility: if intent.publish_at.is_some() {
            Visibility::Public
        } else {
            intent.visibility
        },
        scheduled_publish_at: checkpoint.verified_schedule_utc.clone(),
        monetization_applied: checkpoint.monetization_applied,
        ad_suitability_certified: checkpoint.ad_suitability_certified,
        receipt_confirmed: true,
        browser_kept_alive: true,
        tab_kept_alive: true,
        submitted_at: format_utc_rfc3339(now_secs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::Audience;

    struct FailingCheckpoint;

    impl StudioHooks for FailingCheckpoint {
        fn progress_percent(&mut self, _: u8, _: u64) {}
        fn save_checkpoint(&mut self, _: &StudioCheckpoint) -> Result<(), String> {
            Ok(())
        }
        fn mark_unconfirmed(&mut self, _: &StudioCheckpoint) -> Result<(), String> {
            Ok(())
        }
        fn mark_known(
            &mut self,
            video_id: &str,
            checkpoint: &StudioCheckpoint,
        ) -> Result<(), String> {
            assert_eq!(checkpoint.phase, StudioPhase::Submitted);
            assert_eq!(checkpoint.draft_video_id.as_deref(), Some(video_id));
            Err("storage unavailable".into())
        }
        fn is_cancelled(&mut self) -> bool {
            false
        }
    }

    #[test]
    fn confirmed_video_survives_checkpoint_write_failure() {
        let intent = StudioIntent {
            channel_id: "UCtest".into(),
            channel_name: "Test".into(),
            video_path: "clip.mp4".into(),
            video_size_bytes: 10,
            thumbnail_path: None,
            title: "Test".into(),
            description: String::new(),
            visibility: Visibility::Private,
            audience: Audience::NotMadeForKids,
            publish_at: None,
            ad_slots: vec![],
            cdp_url: "http://127.0.0.1:9222".into(),
            task_token: "task".into(),
        };
        let checkpoint =
            StudioCheckpoint::initial(intent.cdp_url.clone(), intent.task_token.clone());
        let StudioOutcome::Complete {
            receipt,
            checkpoint,
            checkpoint_error,
        } = complete_upload("video123", &intent, checkpoint, &mut FailingCheckpoint)
        else {
            panic!("expected confirmed upload");
        };
        assert_eq!(receipt.video_id, "video123");
        assert_eq!(checkpoint.phase, StudioPhase::Submitted);
        assert_eq!(checkpoint_error.as_deref(), Some("storage unavailable"));
    }
}
