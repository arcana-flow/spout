use std::path::PathBuf;

use super::bridge::{BridgeError, StudioBridgeConfig};
use super::cdp::validate_local_cdp_url;
use super::models::{HttpStudioModels, ModelRolesConfig};
use super::orchestrator::{query_studio_live_status, run_studio_upload};
use super::validator::{is_valid_channel_id, is_valid_tab_id, is_valid_video_id};
use super::{
    CreationState, LiveStatusReport, StudioCheckpoint, StudioHooks, StudioIntent, StudioOutcome,
};

/// Invalid inputs to a Studio operation.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StudioInputError(String);

/// A Studio operation could not be started.
#[derive(Debug, thiserror::Error)]
pub enum StudioRunError {
    #[error(transparent)]
    Input(#[from] StudioInputError),
    #[error(transparent)]
    Bridge(#[from] BridgeError),
}

/// Blocking access to Studio using a caller-provided Python bridge.
pub struct StudioClient {
    bridge: StudioBridgeConfig,
    models: HttpStudioModels,
}

impl StudioClient {
    /// Uses the given Python executable and script, with optional model endpoints.
    pub fn new(
        python: impl Into<PathBuf>,
        bridge_script: impl Into<PathBuf>,
        models: ModelRolesConfig,
    ) -> Self {
        Self {
            bridge: StudioBridgeConfig::python(python.into(), bridge_script.into()),
            models: HttpStudioModels::new(models),
        }
    }

    /// Runs or resumes one upload using the same intent and its latest saved state.
    pub fn upload(
        &self,
        intent: &StudioIntent,
        mut checkpoint: StudioCheckpoint,
        creation: CreationState,
        hooks: &mut dyn StudioHooks,
    ) -> Result<StudioOutcome, StudioRunError> {
        let cdp_url = validate_local_cdp_url(&intent.cdp_url).map_err(StudioInputError)?;
        if !is_valid_channel_id(&intent.channel_id) {
            return Err(StudioInputError("invalid Studio channel ID".into()).into());
        }
        if intent.task_token.trim().is_empty()
            || intent.task_token != checkpoint.task_token
            || validate_local_cdp_url(&checkpoint.cdp_url).map_err(StudioInputError)? != cdp_url
            || checkpoint
                .tab_id
                .as_deref()
                .is_some_and(|id| !is_valid_tab_id(id))
        {
            return Err(
                StudioInputError("Studio checkpoint does not match upload intent".into()).into(),
            );
        }
        let mut intent = intent.clone();
        intent.cdp_url = cdp_url.clone();
        checkpoint.cdp_url = cdp_url;
        let mut bridge = self.bridge.spawn()?;
        Ok(run_studio_upload(
            &intent,
            checkpoint,
            creation,
            &mut bridge,
            &self.models,
            hooks,
        ))
    }

    /// Queries one video's live state. Pass the receipt's tab ID when available.
    /// Any temporary tab opened for this query is closed before returning.
    ///
    /// A report with `live_verified == false` describes an unavailable or
    /// unverified status.
    pub fn video_status(
        &self,
        cdp_url: &str,
        channel_id: &str,
        video_id: &str,
        tab_id: Option<&str>,
    ) -> Result<LiveStatusReport, StudioRunError> {
        let cdp_url = validate_local_cdp_url(cdp_url).map_err(StudioInputError)?;
        if !is_valid_channel_id(channel_id)
            || !is_valid_video_id(video_id)
            || tab_id.is_some_and(|id| !is_valid_tab_id(id))
        {
            return Err(StudioInputError("invalid Studio channel, video, or tab ID".into()).into());
        }
        let mut bridge = self.bridge.spawn()?;
        Ok(query_studio_live_status(
            &cdp_url,
            channel_id,
            tab_id,
            Some(video_id),
            &mut bridge,
        ))
    }
}
