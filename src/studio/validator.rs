use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::cli::{Audience, Visibility};
use crate::queue::CreationState;

use super::schedule::verify_displayed_schedule;
use super::{PageObservation, StudioIntent};

/// Bounded, typed Studio action executed by the bridge only after Rust validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StudioAction {
    OpenUploadWizard,
    ReopenDraft {
        video_id: String,
    },
    SelectVideoFile {
        path: PathBuf,
    },
    FillBasicDetails {
        title: String,
        description: String,
        audience: Audience,
    },
    UploadThumbnail {
        path: PathBuf,
    },
    ConfigureMonetization {
        enable_ads: bool,
        ad_slots: Vec<u64>,
        #[serde(default)]
        branch_id: Option<String>,
    },
    CertifyAdSuitabilityNone,
    ConfigureVisibility {
        visibility: Visibility,
    },
    ConfigureSchedule {
        publish_at: String,
        utc_rfc3339: String,
        local_date: String,
        local_time: String,
        offset_minutes: i32,
    },
    SubmitSaveOrSchedule {
        visibility: Option<Visibility>,
        schedule_utc: Option<String>,
    },
    SelectBranch {
        branch_id: String,
    },
    AdvanceWizardStep,
    DismissDialog,
    RetryCurrentStep,
    NavigateStudio {
        url: String,
    },
}

/// Returns true if `id` is a valid YouTube channel ID (`UC...`, safe ASCII characters).
pub fn is_valid_channel_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed == id
        && trimmed.starts_with("UC")
        && trimmed.len() >= 3
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Returns true if `id` is a valid YouTube video ID (safe ASCII identifier, no whitespace/paths).
pub fn is_valid_video_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed == id
        && trimmed.len() >= 4
        && trimmed.len() <= 32
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Returns true if `id` is a safe browser tab/target identifier.
pub fn is_valid_tab_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed == id
        && !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
}

/// Validates that a Studio navigation URL stays strictly on `https://studio.youtube.com`
/// and does not target a different channel ID.
pub fn is_allowed_studio_url(raw: &str, expected_channel_id: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if parsed.host_str() != Some("studio.youtube.com") {
        return false;
    }
    if parsed.port().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.collect())
        .unwrap_or_default();
    if let Some(pos) = segments.iter().position(|seg| *seg == "channel")
        && let Some(chan) = segments.get(pos + 1)
        && !chan.is_empty()
        && *chan != expected_channel_id
    {
        return false;
    }
    true
}

/// Strips control characters and caps untrusted page text before sending to logs or model roles.
pub fn sanitize_untrusted_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    for ch in raw.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        let normalized = if ch == '\n' || ch == '\t' { ' ' } else { ch };
        if normalized == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(normalized);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Validates a `StudioAction` against the immutable upload intent and current verified page state
/// BEFORE sending it to the browser bridge.
pub fn validate_action(
    action: &StudioAction,
    intent: &StudioIntent,
    state: &PageObservation,
    creation: &CreationState,
    allowed_branches: &[String],
) -> Result<(), String> {
    if state.sign_in_required {
        return Err("refused action: YouTube Studio requires user sign-in".to_string());
    }
    if state.verification_required {
        return Err("refused action: YouTube Studio requires user verification".to_string());
    }

    match state.active_channel_id.as_deref() {
        Some(active) if active == intent.channel_id => {}
        Some(other) => {
            return Err(format!(
                "refused action: active Studio channel '{other}' does not match target channel '{}'",
                intent.channel_id
            ));
        }
        None => {
            return Err(format!(
                "refused action: active Studio channel could not be verified for target '{}'",
                intent.channel_id
            ));
        }
    }

    if !state.url.is_empty() && !is_allowed_studio_url(&state.url, &intent.channel_id) {
        return Err(format!(
            "refused action: current tab URL '{}' is outside allowed YouTube Studio scope for channel '{}'",
            sanitize_untrusted_text(&state.url, 160),
            intent.channel_id
        ));
    }

    match action {
        StudioAction::OpenUploadWizard
        | StudioAction::AdvanceWizardStep
        | StudioAction::DismissDialog
        | StudioAction::RetryCurrentStep => Ok(()),
        StudioAction::ReopenDraft { video_id } => {
            if !is_valid_video_id(video_id) {
                return Err(format!(
                    "refused reopen_draft: invalid video_id '{}'",
                    sanitize_untrusted_text(video_id, 64)
                ));
            }
            match creation {
                CreationState::None => Err(
                    "refused reopen_draft: cannot reopen draft before a creation exists"
                        .to_string(),
                ),
                CreationState::Known(known_id) if known_id != video_id => Err(format!(
                    "refused reopen_draft: video_id '{video_id}' does not match bound known video '{known_id}'"
                )),
                _ => Ok(()),
            }
        }
        StudioAction::SelectVideoFile { path } => {
            if !creation.is_none() {
                return Err(
                    "refused select_video_file: creation state is already unconfirmed or known; refusing duplicate upload"
                        .to_string(),
                );
            }
            if *path != intent.video_path {
                return Err(
                    "refused select_video_file: path does not match pinned upload intent"
                        .to_string(),
                );
            }
            Ok(())
        }
        StudioAction::FillBasicDetails {
            title,
            description,
            audience,
        } => {
            if title != &intent.title
                || description != &intent.description
                || *audience != intent.audience
            {
                return Err(
                    "refused fill_basic_details: metadata does not match upload intent".to_string(),
                );
            }
            Ok(())
        }
        StudioAction::UploadThumbnail { path } => {
            if intent.thumbnail_path.as_ref() != Some(path) {
                return Err(
                    "refused upload_thumbnail: path does not match pinned upload intent"
                        .to_string(),
                );
            }
            Ok(())
        }
        StudioAction::ConfigureMonetization {
            enable_ads,
            ad_slots,
            branch_id,
        } => {
            if !state.monetization_enabled {
                return Err(
                    "refused configure_monetization: channel does not have monetization enabled"
                        .to_string(),
                );
            }
            if !*enable_ads {
                return Err(
                    "refused configure_monetization: monetized uploads must enable ads per ADR 0005"
                        .to_string(),
                );
            }
            if ad_slots != &intent.ad_slots {
                return Err(
                    "refused configure_monetization: ad_slots do not match upload intent"
                        .to_string(),
                );
            }
            if let Some(bid) = branch_id
                && !allowed_branches.iter().any(|b| b == bid)
            {
                return Err(format!(
                    "refused configure_monetization: branch '{bid}' is not in predefined allowed branches"
                ));
            }
            Ok(())
        }
        StudioAction::CertifyAdSuitabilityNone => {
            if !state.monetization_enabled && !state.ad_suitability_required {
                return Err(
                    "refused certify_ad_suitability_none: channel does not have monetization enabled"
                        .to_string(),
                );
            }
            Ok(())
        }
        StudioAction::ConfigureVisibility { visibility } => {
            if intent.publish_at.is_some() {
                return Err(
                    "refused configure_visibility: upload intent specifies scheduled publication (--publish-at)"
                        .to_string(),
                );
            }
            if *visibility != intent.visibility {
                return Err(format!(
                    "refused configure_visibility: requested {:?} does not match upload intent {:?}",
                    visibility, intent.visibility
                ));
            }
            Ok(())
        }
        StudioAction::ConfigureSchedule {
            publish_at,
            utc_rfc3339,
            ..
        } => {
            let Some(intended) = &intent.publish_at else {
                return Err(
                    "refused configure_schedule: upload intent has no scheduled publication time"
                        .to_string(),
                );
            };
            if publish_at != &intended.raw || utc_rfc3339 != &intended.utc_rfc3339 {
                return Err(
                    "refused configure_schedule: schedule timestamp does not match upload intent"
                        .to_string(),
                );
            }
            Ok(())
        }
        StudioAction::SubmitSaveOrSchedule {
            visibility,
            schedule_utc,
        } => {
            let expected_visibility = intent.publish_at.is_none().then_some(intent.visibility);
            if *visibility != expected_visibility {
                return Err(
                    "refused submit_save_or_schedule: visibility does not match upload intent"
                        .to_string(),
                );
            }
            if schedule_utc.as_deref()
                != intent
                    .publish_at
                    .as_ref()
                    .map(|plan| plan.utc_rfc3339.as_str())
            {
                return Err(
                    "refused submit_save_or_schedule: schedule does not match upload intent"
                        .to_string(),
                );
            }
            if state.receipt_confirmed {
                return Err(
                    "refused submit_save_or_schedule: submission receipt is already confirmed"
                        .to_string(),
                );
            }
            match creation {
                CreationState::None => {}
                CreationState::Unconfirmed => {
                    if !state
                        .draft_video_id
                        .as_deref()
                        .is_some_and(is_valid_video_id)
                    {
                        return Err(
                            "refused submit_save_or_schedule: creation state is unconfirmed without a verified bound draft video ID on the active tab"
                                .to_string(),
                        );
                    }
                }
                CreationState::Known(known_id) => {
                    if state.draft_video_id.as_deref() != Some(known_id.as_str()) {
                        return Err(
                            "refused submit_save_or_schedule: creation state is already known and does not match an open draft on the active tab"
                                .to_string(),
                        );
                    }
                }
            }
            if let Some(intended) = &intent.publish_at {
                verify_displayed_schedule(intended, state.displayed_schedule_rfc3339.as_deref())?;
            } else if state.displayed_visibility != Some(intent.visibility) {
                return Err(format!(
                    "refused submit_save_or_schedule: Studio displays visibility {:?} but intent is {:?}",
                    state.displayed_visibility, intent.visibility
                ));
            }
            Ok(())
        }
        StudioAction::SelectBranch { branch_id } => {
            if !allowed_branches.iter().any(|b| b == branch_id) {
                return Err(format!(
                    "refused select_branch: '{}' is not an allowed predefined branch",
                    sanitize_untrusted_text(branch_id, 64)
                ));
            }
            Ok(())
        }
        StudioAction::NavigateStudio { url } => {
            let bound = state
                .draft_video_id
                .as_deref()
                .or_else(|| creation.known_id());
            let target_path = format!("/channel/{}", intent.channel_id);
            let allowed_path = Url::parse(url.trim()).is_ok_and(|parsed| {
                let path = parsed.path();
                path == target_path
                    || path
                        .strip_prefix(&target_path)
                        .is_some_and(|suffix| suffix.starts_with('/'))
                    || bound.is_some_and(|id| path == format!("/video/{id}/edit"))
            });
            if !is_allowed_studio_url(url, &intent.channel_id) || !allowed_path {
                return Err(format!(
                    "refused navigate_studio: URL '{}' is outside allowed YouTube Studio scope",
                    sanitize_untrusted_text(url, 160)
                ));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::schedule::parse_publish_at;

    fn sample_intent(publish_at: Option<&str>) -> StudioIntent {
        StudioIntent {
            channel_id: "UC_TARGET".to_string(),
            channel_name: "Target".to_string(),
            video_path: PathBuf::from("/tmp/video.mp4"),
            video_size_bytes: 1024,
            thumbnail_path: Some(PathBuf::from("/tmp/thumb.png")),
            title: "My Title".to_string(),
            description: "My Desc".to_string(),
            visibility: Visibility::Private,
            audience: Audience::NotMadeForKids,
            publish_at: publish_at.map(|s| parse_publish_at(s).unwrap()),
            ad_slots: vec![30, 90],
            cdp_url: "http://127.0.0.1:9222".to_string(),
            task_token: "tok-1".to_string(),
        }
    }

    fn good_state() -> PageObservation {
        PageObservation {
            url: "https://studio.youtube.com/channel/UC_TARGET/videos/upload".to_string(),
            active_channel_id: Some("UC_TARGET".to_string()),
            monetization_enabled: true,
            ..PageObservation::default()
        }
    }

    #[test]
    fn rejects_mutations_on_wrong_channel_or_untrusted_intent_drift() {
        let intent = sample_intent(None);
        let mut wrong_channel = good_state();
        wrong_channel.active_channel_id = Some("UC_OTHER".to_string());
        assert!(
            validate_action(
                &StudioAction::OpenUploadWizard,
                &intent,
                &wrong_channel,
                &CreationState::None,
                &[],
            )
            .is_err()
        );

        let state = good_state();
        // Attempting to escalate visibility from Private to Public is rejected.
        assert!(
            validate_action(
                &StudioAction::ConfigureVisibility {
                    visibility: Visibility::Public,
                },
                &intent,
                &state,
                &CreationState::None,
                &[],
            )
            .is_err()
        );

        // Attempting to navigate outside studio.youtube.com or to another channel is rejected.
        assert!(
            validate_action(
                &StudioAction::NavigateStudio {
                    url: "https://evil.example/phish".to_string(),
                },
                &intent,
                &state,
                &CreationState::None,
                &[],
            )
            .is_err()
        );
        assert!(
            validate_action(
                &StudioAction::NavigateStudio {
                    url: "https://studio.youtube.com/channel/UC_OTHER/videos".to_string(),
                },
                &intent,
                &state,
                &CreationState::None,
                &[],
            )
            .is_err()
        );

        let mut bound_state = state.clone();
        bound_state.draft_video_id = Some("vid_bound".to_string());
        for (url, allowed) in [
            ("https://studio.youtube.com/channel/UC_TARGET/videos", true),
            ("https://studio.youtube.com/video/vid_bound/edit", true),
            ("https://studio.youtube.com/video/vid_other/edit", false),
            (
                "https://studio.youtube.com:444/channel/UC_TARGET/videos",
                false,
            ),
        ] {
            assert_eq!(
                validate_action(
                    &StudioAction::NavigateStudio {
                        url: url.to_string()
                    },
                    &intent,
                    &bound_state,
                    &CreationState::Unconfirmed,
                    &[],
                )
                .is_ok(),
                allowed,
                "{url}",
            );
        }

        // Selecting unlisted branch is rejected.
        assert!(
            validate_action(
                &StudioAction::SelectBranch {
                    branch_id: "delete_all_videos".to_string(),
                },
                &intent,
                &state,
                &CreationState::None,
                &["auto_midrolls".to_string()],
            )
            .is_err()
        );
    }

    #[test]
    fn submit_requires_an_observed_matching_visibility() {
        let intent = sample_intent(None);
        let mut state = good_state();
        let action = StudioAction::SubmitSaveOrSchedule {
            visibility: Some(Visibility::Private),
            schedule_utc: None,
        };
        for visible in [None, Some(Visibility::Public), Some(Visibility::Private)] {
            state.displayed_visibility = visible;
            assert_eq!(
                validate_action(&action, &intent, &state, &CreationState::None, &[]).is_ok(),
                visible == Some(Visibility::Private),
            );
        }
    }

    #[test]
    fn blocks_submit_when_schedule_instant_mismatches_or_creation_already_unconfirmed() {
        let intent = sample_intent(Some("2026-12-01T15:00:00+08:00"));
        let mut state = good_state();
        let action = StudioAction::SubmitSaveOrSchedule {
            visibility: None,
            schedule_utc: Some("2026-12-01T07:00:00Z".to_string()),
        };
        state.displayed_schedule_rfc3339 = Some("2026-12-01T08:00:00Z".to_string());
        assert!(validate_action(&action, &intent, &state, &CreationState::None, &[],).is_err());

        state.displayed_schedule_rfc3339 = Some("2026-12-01T07:00:00Z".to_string());
        assert!(validate_action(&action, &intent, &state, &CreationState::None, &[],).is_ok());

        // Unconfirmed creation blocks re-submission to prevent duplicates.
        assert!(
            validate_action(&action, &intent, &state, &CreationState::Unconfirmed, &[],).is_err()
        );
    }
}
