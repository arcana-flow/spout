# Spout

Spout is a CLI tool for uploading videos and configuring post-upload settings on YouTube.

## Build and Verify

```sh
cargo build --locked --release
./target/release/spout --version
./target/release/spout --help
```

## Local State Directory

By default Spout stores state under the platform user data directory (`~/.local/share/spout` on Linux, `~/Library/Application Support/spout` on macOS, `%LOCALAPPDATA%\spout` on Windows). Set `SPOUT_HOME` to override the state directory:

```text
$SPOUT_HOME/
  youtube-client.json   # Google Cloud desktop OAuth client config
  token.key             # Owner-only 256-bit local encryption key (auto-created)
  tokens.db             # AES-256-GCM encrypted OAuth tokens keyed by channel ID
  queue/                # SQLite job queue, locks, and worker readiness state
```

## Google OAuth Client Setup

Create a Google Cloud Desktop OAuth client for an **External** audience, add your test Google accounts during development, and save the client JSON to `$SPOUT_HOME/youtube-client.json` (or point `SPOUT_YOUTUBE_CLIENT_FILE` at the file). Both Google's `{"installed": {...}}` format and flat `{"client_id": ..., "client_secret": ...}` JSON are supported.

Browser login, YouTube channel discovery during login, and token refresh use the endpoints configured in the client JSON file. `spout auth list` reads the saved channel records from the local database.

## Optional Partner Configuration

Mid-roll ad slot configuration uses the YouTube Content ID API. Partner authorization and content owner context are optional:

- Pass `--partner` to `spout auth login` (or set `SPOUT_YOUTUBE_PARTNER_SCOPE=1`) to include `https://www.googleapis.com/auth/youtubepartner`.
- Pass `--content-owner <OWNER_ID>` to `spout upload` (or set `SPOUT_YOUTUBE_CONTENT_OWNER=<OWNER_ID>`) when operating on behalf of a content owner.
- Pass repeatable `--ad-slot <SECONDS>` flags to `spout upload` for manual mid-roll timestamps; omit them to enable automatic mid-roll breaks.
- If the authorized account lacks Content ID ad permissions, Spout skips ad configuration and proceeds with visibility updates, returning the YouTube Studio edit URL.

## CLI Usage

```sh
# Interactive foreground OAuth login (text mode)
spout auth login
spout auth login --partner

# Detached background OAuth login (JSON mode prints {"authorization_url": ...} and exits)
spout auth login --json
spout auth login --json --channel-id UC123

# List authorized channels
spout auth list
spout auth list --json

# Foreground upload (persists job record and streams progress to stderr)
spout upload clip.mp4 --channel "My Channel" --title "Demo" --visibility unlisted \
  --thumbnail thumb.png --ad-slot 30 --ad-slot 90

# Background upload via detached serial queue worker
spout upload clip.mp4 --channel UC123 --background --json

# Inspect and manage jobs
spout jobs list --json
spout jobs inspect <JOB_ID> --json
spout jobs wait <JOB_ID> --json
spout jobs cancel <JOB_ID> --json
spout jobs retry <JOB_ID> --json

# Checked reconciliation for unconfirmed outcomes
spout jobs retry <JOB_ID> --confirmed-no-video --json
spout jobs retry <JOB_ID> --verified-video-id <VIDEO_ID> --json
```

## Runtime Environment Variables

- `SPOUT_HOME`: Override local state directory.
- `SPOUT_YOUTUBE_CLIENT_FILE`: Override OAuth client JSON path.
- `SPOUT_YOUTUBE_PARTNER_SCOPE`: Default `--partner` (`1`/`true`/`yes`) for `auth login`.
- `SPOUT_YOUTUBE_CONTENT_OWNER`: Default `--content-owner` for `upload`.
- `SPOUT_YOUTUBE_UPLOAD_BASE_URL`, `SPOUT_YOUTUBE_API_BASE_URL`, `SPOUT_YOUTUBE_PARTNER_BASE_URL`: Override YouTube upload/post-upload API base URLs (`https`, or `http` for loopback hosts only; no userinfo, query strings, or fragments). OAuth endpoints continue to come from `youtube-client.json`.
- `SPOUT_YOUTUBE_CHUNK_SIZE`: Override resumable upload chunk size in bytes (`1`..`67108864`, rounded up to 256 KiB multiples).
- `SPOUT_YOUTUBE_RETRY_BASE_DELAY_MS`: Override upload retry base delay in milliseconds (`0`..`30000`).
- `SPOUT_QUEUE_WORKER_BIN`: Override the detached `_queue-worker` executable path.
- `SPOUT_QUEUE_WORKER_READY_TIMEOUT_MS`: Override detached worker readiness timeout in milliseconds (`1`..`300000`).

## Known v1 Runtime Limits

- **Platform scope**: Only YouTube is supported in v1; YouTube Shorts-specific compatibility and verification are out of scope.
- **Reboots.** Job history and checkpoints persist across reboots. Unfinished running jobs are marked `interrupted`, and in-flight HTTP upload sessions do not resume across process restarts. Retrying a job uploads the file again if Spout confirmed that no video was created, or resumes pending post-upload settings if the video ID is known. If creation is unconfirmed, check YouTube Studio first, then retry with `--confirmed-no-video` or `--verified-video-id <VIDEO_ID>` based on what you find.
- **Queue concurrency**: Background jobs execute serially in submission order on a single host; foreground uploads can run concurrently alongside the background queue.
- **Local key security**: Anyone with access to both `tokens.db` and `token.key` can decrypt stored OAuth tokens.
- **Wrong-channel blocks**: If a created or resumed video belongs to a different channel than the job's bound channel ID, the job is recorded with queue status `failed`, preserves `video_id` (`creation.state = "known"`), marks `blocked: true` (and `Checkpoint::Blocked`) in CLI output/results, and refuses all further retries or post-upload mutations.
