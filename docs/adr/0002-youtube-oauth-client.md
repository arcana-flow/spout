# Use a locally configured YouTube OAuth client

Spout v1 implements browser-based authorization with a single locally configured Google Cloud desktop OAuth client for an External audience. This lets one Spout user authorize channels managed through multiple Google accounts. Each channel is authorized separately, and its tokens are stored locally by channel ID.

During development, add the relevant Google accounts to the test user list. Move to a production configuration for ongoing personal use. Decide whether to ship a shared client when public distribution is planned.

In text mode, the login command prints an authorization link for the user to open and waits for the local OAuth callback. In JSON mode, `spout auth login --json` starts a short-lived background process, waits until it is listening on a local address, prints one JSON document containing `authorization_url` to stdout, and exits immediately. A successful exit means the link is ready.

The background process receives the callback, saves the channel tokens after successful authorization, displays the result in the browser, and exits. It also exits if the callback times out. Callers can check authorized channels with `spout auth list --json`.
