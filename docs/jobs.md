# Jobs and recovery

[Back to README](../README.md)

## Commands

```sh
# Background upload via detached serial queue worker (retains selected route & CDP instance)
spout upload clip.mp4 --channel UC123 --background --json

# Inspect, query live Studio status, and manage jobs
spout jobs list --json
spout jobs inspect <JOB_ID> --json
spout jobs status <JOB_ID> --json
spout jobs wait <JOB_ID> --json
spout jobs cancel <JOB_ID> --json
spout jobs retry <JOB_ID> --json

# Checked reconciliation for unconfirmed / pending_confirmation outcomes (stays on original route)
spout jobs retry <JOB_ID> --confirmed-no-video --json
spout jobs retry <JOB_ID> --verified-video-id <VIDEO_ID> --json
```

## Local State Directory

By default Spout stores state under the platform user data directory (`~/.local/share/spout` on Linux, `~/Library/Application Support/spout` on macOS, `%LOCALAPPDATA%\spout` on Windows). Set `SPOUT_HOME` to override the state directory:

```text
$SPOUT_HOME/
  studio.json           # Optional local CDP endpoint config: {"cdp_url":"http://127.0.0.1:9222"}
  youtube-client.json   # Google Cloud desktop OAuth client config (API route / channel lookup)
  token.key             # Owner-only 256-bit local encryption key (auto-created)
  tokens.db             # AES-256-GCM encrypted OAuth tokens keyed by channel ID
  queue/                # SQLite job queue, locks, and worker readiness state
```

## Environment variables

- `SPOUT_HOME`: Override local state directory.
- `SPOUT_QUEUE_WORKER_BIN`: Override the detached `_queue-worker` executable path.
- `SPOUT_QUEUE_WORKER_READY_TIMEOUT_MS`: Override detached worker readiness timeout in milliseconds (`1`..`300000`).

## Known v1 Runtime Limits

- **Platform scope**: Only YouTube is supported in v1; YouTube Shorts-specific compatibility and verification are out of scope.
- **Live YouTube Studio DOM selectors**: `bridge/dom/` contains the selectors and actions exercised against offline DOM fixtures. Studio changes can require updates to these scripts, particularly for capabilities that still need live verification on a test channel.
- **Reboots.** Job history and checkpoints persist across reboots. Unfinished running jobs are marked `interrupted`, and in-flight HTTP upload sessions do not resume across process restarts. Retrying a job uploads the file again if Spout confirmed that no video was created, or resumes pending post-upload settings if the video ID is known. If creation is unconfirmed, check YouTube Studio first, then retry with `--confirmed-no-video` or `--verified-video-id <VIDEO_ID>` based on what you find.
- **Queue concurrency**: Background jobs execute serially in submission order on a single host; foreground uploads can run concurrently alongside the background queue.
- **Local key security**: Anyone with access to both `tokens.db` and `token.key` can decrypt stored OAuth tokens.
- **Wrong-channel blocks**: If a created or resumed video belongs to a different channel than the job's bound channel ID, the job is recorded with queue status `failed`, preserves `video_id` (`creation.state = "known"`), marks `blocked: true` (and `Checkpoint::Blocked`) in CLI output/results, and refuses all further retries or post-upload mutations.
