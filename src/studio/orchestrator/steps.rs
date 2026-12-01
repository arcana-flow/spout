use crate::studio::CreationState;
use crate::studio::bridge::{BridgeError, StudioBridge};
use crate::studio::models::{RecoveryAction, StudioModels};
use crate::studio::validator::{
    StudioAction, is_valid_channel_id, is_valid_video_id, sanitize_untrusted_text, validate_action,
};
use crate::studio::{
    PageObservation, PauseReason, StudioCheckpoint, StudioHooks, StudioIntent, StudioOutcome,
    StudioPhase,
};

const MAX_RECOVERY_ATTEMPTS: usize = 2;

#[allow(clippy::too_many_arguments)]
pub(super) fn run_step(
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

    // Built-in ad controls are handled by the upload intent. A model only
    // chooses among alternate page-provided routes when configured.
    if models.has_decision_model() && !matches!(action, StudioAction::AdvanceWizardStep) {
        state = inspect_and_check_gate(tab_id, intent, checkpoint, creation, bridge, hooks)?;
    }
    let alternatives: Vec<_> = state
        .available_branches
        .iter()
        .filter(|branch| {
            !matches!(
                branch.id.as_str(),
                "auto_midrolls" | "manual_midroll_editor"
            )
        })
        .cloned()
        .collect();
    if models.has_decision_model()
        && alternatives.len() > 1
        && !matches!(action, StudioAction::AdvanceWizardStep)
    {
        let choice = models
            .select_branch(step_name, intent, &state, &alternatives)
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
                &mut || hooks.is_cancelled(),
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
            &mut || hooks.is_cancelled(),
        ) {
            Ok(next_state) => {
                observe_progress_and_draft(&next_state, intent, checkpoint, hooks);
                check_gate_observation(&next_state, intent, checkpoint, hooks)?;
                return Ok(next_state);
            }
            Err(BridgeError::Cancelled) => return Err(Box::new(cancelled_outcome(checkpoint))),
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
                if !models.has_general_model()
                    && let Some(dialog) = state
                        .dialog_message
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    let clean_dialog = sanitize_untrusted_text(dialog, 200);
                    return Err(Box::new(pause_job(
                        checkpoint,
                        PauseReason::UserActionRequired {
                            detail: clean_dialog.clone(),
                        },
                        format!(
                            "Studio blocked by modal dialog at '{step_name}': {clean_dialog}; resolve it in the browser and run `spout jobs retry <JOB_ID>`"
                        ),
                        hooks,
                    )));
                }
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
                        let modal_or_navigation = matches!(
                            recovery_studio_action,
                            StudioAction::DismissDialog | StudioAction::NavigateStudio { .. }
                        );
                        let navigation_state =
                            matches!(recovery_studio_action, StudioAction::NavigateStudio { .. })
                                .then(|| PageObservation {
                                    draft_video_id: checkpoint.draft_video_id.clone(),
                                    ..state.clone()
                                });
                        validate_action(
                            &recovery_studio_action,
                            intent,
                            navigation_state.as_ref().unwrap_or(&state),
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
                                checkpoint
                                    .draft_video_id
                                    .as_deref()
                                    .filter(|_| !modal_or_navigation),
                                &recovery_studio_action,
                                &mut || hooks.is_cancelled(),
                            )
                            .map_err(|b_err| {
                                Box::new(map_bridge_step_error(b_err, step_name, checkpoint, hooks))
                            })?;

                        // Verify resulting state after recovery action BEFORE retrying the step.
                        let recovered = inspect_and_check_gate(
                            tab_id, intent, checkpoint, creation, bridge, hooks,
                        )?;

                        if recovery_studio_action == action {
                            return Ok(recovered);
                        }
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

pub(super) fn inspect_and_check_gate(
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

pub(super) fn check_gate_observation(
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

pub(super) fn observe_progress_and_draft(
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

pub(super) fn update_percent(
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

pub(super) fn pause_job(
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

pub(super) fn map_bridge_step_error(
    err: BridgeError,
    step_name: &str,
    checkpoint: &mut StudioCheckpoint,
    hooks: &mut dyn StudioHooks,
) -> StudioOutcome {
    match err {
        BridgeError::Cancelled => cancelled_outcome(checkpoint),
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

pub(super) fn cancelled_outcome(checkpoint: &StudioCheckpoint) -> StudioOutcome {
    StudioOutcome::Cancelled {
        checkpoint: checkpoint.clone(),
        video_id: checkpoint.draft_video_id.clone(),
    }
}
