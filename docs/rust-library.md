# Using Spout from Rust

Use either a Git dependency or a local checkout in your application's `Cargo.toml`.

```toml
[dependencies]
spout = { git = "https://github.com/arcana-flow/spout.git", default-features = false }
# spout = { path = "../spout", default-features = false }
```

Set `rev` on the Git dependency to pin a commit that includes the library API.
Disabling default features selects the upload library without the CLI worker,
job queue, and OAuth storage. Both upload routes are blocking. Run them on a
worker thread or via `spawn_blocking` in a Tokio application.

## YouTube Data API

Supply an access token with the scopes needed for your upload. Your application
owns OAuth authorization and token refresh.

```rust
use spout::upload::{Checkpoint, Hooks, Outcome, Submit, YouTube};

fn upload_with_api(
    token: String,
    request: &Submit,
    checkpoint: Checkpoint,
    hooks: &mut impl Hooks,
) -> Outcome {
    YouTube::new(token).run(request, checkpoint, hooks)
}
```

Use `Checkpoint::NoVideo` for a new upload. Implement `Hooks` to report byte
progress, persist the latest checkpoint, and request cancellation. Resume with
the same request and its persisted checkpoint. An `Unconfirmed` checkpoint
means a video may already exist. Reconcile that upload before starting a new one.

## YouTube Studio

Deploy the complete `bridge/` directory and install its Python dependencies.
Provide absolute paths for the Python executable and `bridge/studio_bridge.py`.
Set `StudioIntent::cdp_url` to the local debugging endpoint of an existing,
signed-in Chrome or Chromium session. See [Studio setup](youtube-studio.md) for
the bridge and browser requirements.

```rust
use spout::studio::{
    CreationState, StudioCheckpoint, StudioClient, StudioHooks, StudioIntent,
    StudioOutcome, StudioRunError,
};

fn upload_with_studio(
    client: &StudioClient,
    request: &StudioIntent,
    hooks: &mut dyn StudioHooks,
) -> Result<StudioOutcome, StudioRunError> {
    let checkpoint = StudioCheckpoint::initial(
        request.cdp_url.clone(),
        request.task_token.clone(),
    );
    client.upload(request, checkpoint, CreationState::None, hooks)
}
```

Construct the client with `StudioClient::new(python, bridge_script, ModelRolesConfig::default())`.
Import `ModelRolesConfig` from `spout::studio::models` to configure optional
decision and recovery models. Use absolute paths for the video and thumbnail,
fill in the video size in bytes, and assign a unique task token per upload.
Use `spout::studio::schedule::parse_publish_at` for a scheduled publication time.

Implement `StudioHooks` to report progress, persist the checkpoint and
`CreationState` together, and request cancellation. Keep the current creation
state when `save_checkpoint` runs. Set it to `Unconfirmed` in
`mark_unconfirmed` and to `Known(video_id)` in `mark_known`. Resume with the
same request and both saved values. Inspect `StudioOutcome` before deciding
whether to resume or ask the user to take action.

After `StudioOutcome::Complete`, the receipt identifies the submitted video.
If `checkpoint_error` is present, save the returned receipt and checkpoint
with `CreationState::Known(receipt.video_id.clone())`. The video was already
submitted. A blocked result can also carry a persistence error and its confirmed
video ID.
Call `client.video_status(&receipt.cdp_url, &receipt.channel_id, &receipt.video_id,
receipt.tab_id.as_deref())` to query current status. Check `live_verified` to
determine whether Studio verified the returned status. A query that needs a
new tab closes it before returning.
