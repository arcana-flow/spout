# YouTube Data API uploads

[Back to README](../README.md)

Use `--api` to select the Data API route. This route runs with Google OAuth and does not require Chrome remote debugging, Python, or a model endpoint.

## Google OAuth Client Setup

Create a Google Cloud Desktop OAuth client for an **External** audience, add your test Google accounts during development, and save the client JSON to `$SPOUT_HOME/youtube-client.json` (or point `SPOUT_YOUTUBE_CLIENT_FILE` at the file). Both Google's `{"installed": {...}}` format and flat `{"client_id": ..., "client_secret": ...}` JSON are supported.

Browser login, YouTube channel discovery during login, and token refresh use the endpoints configured in the client JSON file. `spout auth list` reads the saved channel records from the local database.

## OAuth commands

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
```

## Optional Partner Configuration

Mid-roll ad slot configuration uses the YouTube Content ID API. Partner authorization and content owner context are optional:

- Pass `--partner` to `spout auth login` (or set `SPOUT_YOUTUBE_PARTNER_SCOPE=1`) to include `https://www.googleapis.com/auth/youtubepartner`.
- Pass `--content-owner <OWNER_ID>` to `spout upload --api` (or set `SPOUT_YOUTUBE_CONTENT_OWNER=<OWNER_ID>`) when operating on behalf of a content owner.
- Pass repeatable `--ad-slot <SECONDS>` flags to `spout upload --api` for manual mid-roll timestamps; omit them to enable automatic mid-roll breaks.
- If the authorized account lacks Content ID ad permissions, Spout skips ad configuration and proceeds with visibility updates, returning the YouTube Studio edit URL.

## Upload example

```sh
# Explicit YouTube Data API route (pins API route; no Python/CDP/model dependency)
spout upload clip.mp4 --api --channel "My Channel" --title "Demo" --visibility unlisted \
  --thumbnail thumb.png --ad-slot 30 --ad-slot 90
```

## Environment variables

- `SPOUT_YOUTUBE_CLIENT_FILE`: Override OAuth client JSON path.
- `SPOUT_YOUTUBE_PARTNER_SCOPE`: Default `--partner` (`1`/`true`/`yes`) for `auth login`.
- `SPOUT_YOUTUBE_CONTENT_OWNER`: Default `--content-owner` for `--api` uploads.
- `SPOUT_YOUTUBE_UPLOAD_BASE_URL`, `SPOUT_YOUTUBE_API_BASE_URL`, `SPOUT_YOUTUBE_PARTNER_BASE_URL`: Override YouTube upload/post-upload API base URLs (`https`, or `http` for loopback hosts only; no userinfo, query strings, or fragments). OAuth endpoints continue to come from `youtube-client.json`.
- `SPOUT_YOUTUBE_CHUNK_SIZE`: Override resumable upload chunk size in bytes (`1`..`67108864`, rounded up to 256 KiB multiples).
- `SPOUT_YOUTUBE_RETRY_BASE_DELAY_MS`: Override upload retry base delay in milliseconds (`0`..`30000`).
