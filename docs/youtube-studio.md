# YouTube Studio uploads

[Back to README](../README.md)

## YouTube Studio Route Setup (Default)

By default, `spout upload` uses the YouTube Studio browser workflow ([ADR 0005](adr/0005-youtube-studio-primary-route.md)). See the [API guide](youtube-api.md) for the explicit Data API route.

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

## Upload examples

```sh
# Foreground YouTube Studio upload (default route; accepts direct UC... channel ID or authorized name)
spout upload clip.mp4 --channel UC123 --title "Demo" --visibility private \
  --thumbnail thumb.png --cdp-url http://127.0.0.1:9222

# Scheduled Studio upload (publication time MUST include timezone or UTC offset)
spout upload clip.mp4 --channel UC123 --publish-at 2026-12-01T15:30:00+08:00 \
  --ad-slot 45 --ad-slot 125
```

With Studio, `--title` and `--description` append to the existing fields. Repeat `--ad-slot <SECONDS>` to request manual mid-roll slots where Studio supports them. Automatic slots stay enabled. See [jobs and recovery](jobs.md) for resuming uploads.

## Environment variables

- `SPOUT_CDP_URL`: Default local loopback CDP endpoint URL for the Studio route.
- `SPOUT_CDP_DISCOVERY_URLS`: Comma-separated local loopback CDP endpoints to probe during discovery.
- `SPOUT_STUDIO_PYTHON`: Override the Python executable in either variant. `full` defaults to bundled Python. `slim` uses `python3` on Unix or `python` on Windows from `PATH`.
- `SPOUT_STUDIO_BRIDGE_SCRIPT` / `SPOUT_STUDIO_BRIDGE_BIN`: Override the Studio bridge script or executable path. When relocating the bundled script, copy the entire `bridge/` directory so its runtime and DOM scripts are available.
- `SPOUT_DECISION_MODEL_URL`, `SPOUT_DECISION_MODEL_API_KEY`, `SPOUT_DECISION_MODEL_NAME`: Optional Chat Completions or Google Decisions endpoint for the Studio decision role.
- `SPOUT_GENERAL_MODEL_URL`, `SPOUT_GENERAL_MODEL_API_KEY`, `SPOUT_GENERAL_MODEL_NAME`: Optional Chat Completions or native Gemini endpoint for the Studio recovery role.
