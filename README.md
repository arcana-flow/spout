# Spout

Spout is a CLI tool for uploading videos and configuring post-upload settings on YouTube.

## Portable Releases

Extract the archive and run `spout` (or `spout.exe`) directly. Keep the archive contents together. Spout can run from any working directory.

- **`full`** includes the Studio bridge, Python, and its dependencies.
- **`slim`** includes the executable and `bridge/`. To use Studio, install the locked dependencies into an external Python 3.12 environment and select its Python with `SPOUT_STUDIO_PYTHON` or put it on `PATH`.

Windows x64, Linux x64, macOS Intel, and macOS Apple Silicon each have both variants.

## Build and Verify

```sh
cargo build --locked --release
./target/release/spout --version
./target/release/spout --help
```

For Studio uploads from a source build, set `SPOUT_STUDIO_BRIDGE_SCRIPT` to the absolute path to `bridge/studio_bridge.py`.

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

## YouTube Studio Route Setup (Default)

By default, `spout upload` uses the YouTube Studio browser workflow ([ADR 0005](docs/adr/0005-youtube-studio-primary-route.md)). Pass `--api` to pin the existing YouTube Data API route (which has no Python, CDP, or model provider dependency).

1. **Prepare the Python environment for `slim` or a source build**. `full` already includes it:
   ```sh
   python -m pip install --require-hashes --only-binary=:all: -r bridge/requirements.lock
   ```
2. **Enable remote debugging in a running local Chrome or Chromium** and sign in to YouTube Studio. In Chrome 144 or newer, open `chrome://inspect/#remote-debugging`, enable remote debugging, and approve the connection when prompted. For a separate Chrome instance with its own profile, use:
   ```sh
   google-chrome --remote-debugging-port=9222 --user-data-dir="$HOME/.cache/spout/chrome-profile"
   ```
   Spout leaves the browser and its Studio tab open after returning.
3. **Select the local CDP endpoint** (loopback only):
   - Pass `--cdp-url http://127.0.0.1:9222`, or set `SPOUT_CDP_URL`, or save `{"cdp_url": "http://127.0.0.1:9222"}` in `$SPOUT_HOME/studio.json`.
   - If omitted, Spout probes local running Chromium instances: auto-selects when exactly 1 is connectable, and requires explicit selection when multiple are running.
4. **Target channel binding**:
   - Pass a direct YouTube channel ID (`--channel UC...`) without OAuth, or pass an authorized channel name that resolves uniquely in `spout auth list`.
   - Before every upload/mutation, Spout verifies that the active Studio channel matches the target channel and pauses the job (`status: paused`) if sign-in, verification, or channel switching is required.
   - Studio defaults to `--audience not-made-for-kids`. Use `--audience made-for-kids` when the video is made for kids.
5. **Optional bounded model roles** (never required for `--api`):
   - Decision model (selects strictly among predefined Studio branches): `SPOUT_DECISION_MODEL_URL`, `SPOUT_DECISION_MODEL_API_KEY`, `SPOUT_DECISION_MODEL_NAME`.
   - General recovery model (diagnoses unexpected UI failures and proposes bounded recovery actions validated against upload intent before execution): `SPOUT_GENERAL_MODEL_URL`, `SPOUT_GENERAL_MODEL_API_KEY`, `SPOUT_GENERAL_MODEL_NAME`.

   Both roles accept a full Chat Completions endpoint URL. These requests use the configured model and prompt for JSON, without setting sampling or JSON-mode parameters. Built-in ad placement paths are determined by the upload parameters without a model call. When several alternate page-provided branches are available, a configured decision model can select one. Spout verifies the selected control's state before continuing.

   For **Google Decisions**, set `SPOUT_DECISION_MODEL_URL=https://generativelanguage.googleapis.com/v1beta/decisions`. The default model for this endpoint is `gemini-decision-1`. For **native Gemini recovery**, set `SPOUT_GENERAL_MODEL_URL=https://generativelanguage.googleapis.com/v1beta/models/<model>:generateContent`, replacing `<model>` with your Gemini model ID. The full URL selects the model for this endpoint. Set the corresponding role's `_API_KEY` variable to your Google API key. Both Google endpoints use the `x-goog-api-key` header.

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

# Foreground YouTube Studio upload (default route; accepts direct UC... channel ID or authorized name)
spout upload clip.mp4 --channel UC123 --title "Demo" --visibility private \
  --thumbnail thumb.png --cdp-url http://127.0.0.1:9222

# Scheduled Studio upload (publication time MUST include timezone or UTC offset)
spout upload clip.mp4 --channel UC123 --publish-at 2026-12-01T15:30:00+08:00 \
  --ad-slot 45 --ad-slot 125

# Explicit YouTube Data API route (pins API route; no Python/CDP/model dependency)
spout upload clip.mp4 --api --channel "My Channel" --title "Demo" --visibility unlisted \
  --thumbnail thumb.png --ad-slot 30 --ad-slot 90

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

## Runtime Environment Variables

- `SPOUT_HOME`: Override local state directory.
- `SPOUT_CDP_URL`: Default local loopback CDP endpoint URL for the Studio route.
- `SPOUT_CDP_DISCOVERY_URLS`: Comma-separated local loopback CDP endpoints to probe during discovery.
- `SPOUT_STUDIO_PYTHON`: Override the Python executable in either variant. `full` defaults to bundled Python. `slim` uses `python3` on Unix or `python` on Windows from `PATH`.
- `SPOUT_STUDIO_BRIDGE_SCRIPT` / `SPOUT_STUDIO_BRIDGE_BIN`: Override the Studio bridge script or executable path. When relocating the bundled script, copy the entire `bridge/` directory so its runtime and DOM scripts are available.
- `SPOUT_DECISION_MODEL_URL`, `SPOUT_DECISION_MODEL_API_KEY`, `SPOUT_DECISION_MODEL_NAME`: Optional Chat Completions or Google Decisions endpoint for the Studio decision role.
- `SPOUT_GENERAL_MODEL_URL`, `SPOUT_GENERAL_MODEL_API_KEY`, `SPOUT_GENERAL_MODEL_NAME`: Optional Chat Completions or native Gemini endpoint for the Studio recovery role.
- `SPOUT_YOUTUBE_CLIENT_FILE`: Override OAuth client JSON path.
- `SPOUT_YOUTUBE_PARTNER_SCOPE`: Default `--partner` (`1`/`true`/`yes`) for `auth login`.
- `SPOUT_YOUTUBE_CONTENT_OWNER`: Default `--content-owner` for `--api` uploads.
- `SPOUT_YOUTUBE_UPLOAD_BASE_URL`, `SPOUT_YOUTUBE_API_BASE_URL`, `SPOUT_YOUTUBE_PARTNER_BASE_URL`: Override YouTube upload/post-upload API base URLs (`https`, or `http` for loopback hosts only; no userinfo, query strings, or fragments). OAuth endpoints continue to come from `youtube-client.json`.
- `SPOUT_YOUTUBE_CHUNK_SIZE`: Override resumable upload chunk size in bytes (`1`..`67108864`, rounded up to 256 KiB multiples).
- `SPOUT_YOUTUBE_RETRY_BASE_DELAY_MS`: Override upload retry base delay in milliseconds (`0`..`30000`).
- `SPOUT_QUEUE_WORKER_BIN`: Override the detached `_queue-worker` executable path.
- `SPOUT_QUEUE_WORKER_READY_TIMEOUT_MS`: Override detached worker readiness timeout in milliseconds (`1`..`300000`).

## Known v1 Runtime Limits

- **Platform scope**: Only YouTube is supported in v1; YouTube Shorts-specific compatibility and verification are out of scope.
- **Live YouTube Studio DOM selectors**: `bridge/dom/` contains the selectors and actions exercised against offline DOM fixtures. Studio changes can require updates to these scripts, particularly for capabilities that still need live verification on a test channel.
- **Reboots.** Job history and checkpoints persist across reboots. Unfinished running jobs are marked `interrupted`, and in-flight HTTP upload sessions do not resume across process restarts. Retrying a job uploads the file again if Spout confirmed that no video was created, or resumes pending post-upload settings if the video ID is known. If creation is unconfirmed, check YouTube Studio first, then retry with `--confirmed-no-video` or `--verified-video-id <VIDEO_ID>` based on what you find.
- **Queue concurrency**: Background jobs execute serially in submission order on a single host; foreground uploads can run concurrently alongside the background queue.
- **Local key security**: Anyone with access to both `tokens.db` and `token.key` can decrypt stored OAuth tokens.
- **Wrong-channel blocks**: If a created or resumed video belongs to a different channel than the job's bound channel ID, the job is recorded with queue status `failed`, preserves `video_id` (`creation.state = "known"`), marks `blocked: true` (and `Checkpoint::Blocked`) in CLI output/results, and refuses all further retries or post-upload mutations.

## Project Layout

- `src/runtime/jobs.rs` implements the `jobs` commands. `src/runtime/execution/studio.rs` adapts Studio upload attempts and checkpoints to the queue.
- `src/studio/orchestrator.rs` sequences the Studio wizard. `src/studio/orchestrator/` contains step execution, final submission, and recovery.
- `bridge/studio_bridge.py` is the JSON subprocess entry point. `bridge/studio_runtime.py` manages the Browser Use session and invokes the DOM scripts in `bridge/dom/`.
- `tests/fixtures/studio/` contains the simulated Studio pages and Browser Use shim used by production-bridge tests.
