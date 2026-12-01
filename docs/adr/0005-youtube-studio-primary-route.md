# Use YouTube Studio as the primary upload route

YouTube is the first platform for the browser-based upload workflow. Upload commands use YouTube Studio by default and select the existing YouTube Data API route only with an explicit API option. Each task stays on its selected route throughout execution and recovery. This updates the YouTube route choice in [ADR 0001](0001-platform-specific-upload.md).

Each release target offers one portable `slim` archive containing the Spout executable and the complete `bridge/` directory. Windows x64, Linux x64, macOS Intel, and macOS Apple Silicon releases use the name `spout-<tag>-<platform>-slim.<extension>`.

Spout locates the bridge relative to the extracted executable. Studio uses an external Python 3.12 environment with the dependencies from `bridge/requirements.lock` and connects to a Chrome or Chromium session provided by the user. `SPOUT_STUDIO_PYTHON` selects the executable. The default is `python3` on Unix and `python` on Windows.

Release CI installs the hash-pinned bridge dependencies into a test virtual environment, extracts the archive outside the source checkout, and verifies the CLI starts the bridge from a separate working directory without uploading to YouTube.

The Studio workflow starts the video transfer and uses the upload wizard to enter basic information, title, description, and thumbnail. When the channel has monetization enabled, the workflow enables ads, sets ad placements when applicable, and selects the Studio option indicating that none of the listed ad suitability categories apply. The final step submits with the requested visibility or with an optional publication time. A publication time must include a time zone or UTC offset, and Spout verifies that Studio displays the intended instant before submission.

Spout reports Studio's file transfer percentage. Once Studio confirms the save or schedule and identifies the video, Spout returns the result. The browser stays open so any remaining transfer can continue, and YouTube handles processing and publication asynchronously. Job history retains the Studio submission receipt even if the browser later closes. A separate status query can report the video's current state when Studio can verify it.

Spout connects over CDP to a user-selected local Chrome or Chromium instance that is already running. The user manages browser startup and sign-in. Spout checks the active Studio channel against the target channel before uploading and pauses for user action when sign-in or verification is required.

The user can configure a local CDP endpoint. If discovery finds exactly one connectable instance, Spout can select it automatically. If it finds multiple instances, the user selects one explicitly. Background tasks retain the instance selected at submission. Each task opens its own Studio tab in that instance and leaves the tab open after returning.

If the browser disconnects or the active channel is incorrect, Spout pauses the task. The user restores the original connection or selects the target channel, and Spout verifies the channel before resuming. If the final submission has no receipt, Spout checks the original tab and target channel for evidence linking a video to the task. A matching title alone is insufficient. If the outcome remains unknown, the task stays pending confirmation until the user resolves it.

The orchestrator advances known steps using workflow rules. When several predefined branches are applicable, a decision model selects among them. On an unexpected failure, a general-purpose model diagnoses the problem and proposes a recovery action. The orchestrator validates that action against the upload intent before executing it and verifies the resulting state before proceeding.

## Acceptance

- Upload a private video through Studio on a user-designated test channel and verify the save receipt and video ID.
- On a monetization-enabled test channel, complete ad settings and self-certification in the Studio wizard, then verify the scheduled publication instant and video ID.
- Submit an upload with the explicit API option and verify that it uses the existing API route throughout.
- Simulate a lost submission receipt and verify that recovery checks the original task and target channel, leaves an unresolved submission pending confirmation, and creates no duplicate video.
