# Use UPOS and Web-default submission for Bilibili uploads

This decision fulfills the placeholder in [ADR 0001](0001-platform-specific-upload.md) for adding Bilibili support to Spout.

## Upload Route and Submission API

Bilibili uses a single unified upload route (`upos`) that transfers video chunks directly to Bilibili UPOS object storage before submitting archive metadata.

Submission defaults to the Web endpoint (`/x/vu/web/add/v3`), using session cookies and `bili_jct` CSRF verification. Callers may optionally select `app` (`/x/vu/app/add`) or `bcut` (`/x/vu/mvp/add`) when the authorized channel's credentials include an `access_token`. Web is the default because the App submission endpoint automatically joins activities using the first tag (rejecting reprint submissions) and triggers stricter anti-abuse checks.

## Blocking Concurrency Model

Spout remains a synchronous blocking Rust library without a `tokio` runtime dependency. UPOS multi-part uploads run concurrently across a bounded worker pool using `std::thread::scope` and a shared `reqwest::blocking::Client`. Each worker reads chunks lazily from its own cloned file handle rather than loading the video into memory.

- Default concurrency is `3` (clamped to `>= 1`), configurable via `--limit`.
- Server-recommended `chunk_size` is used by default and can be overridden via `--chunk-size`.
- Per-chunk PUT timeout is 240 seconds for chunks up to 10 MiB and scales proportionally above 10 MiB.
- Line selection (`auto` by default) probes `member.bilibili.com/preupload?r=probe` with a 0.1 MiB POST body (or GET as directed by the server) and a 15-second per-line timeout, falling back to `bldsa` if all probes fail.

## Authentication and Channel Mapping

Each Bilibili account maps 1-to-1 to an `Authorized Channel`, where `channel_id` is the account `mid` and the channel display name is `uname`.

The CLI supports Bilibili TV QR login (default, yielding both Web cookies and `access_token`/`refresh_token`) as well as `--cookie-file` import. Credentials are encrypted using the local key from [ADR 0004](0004-local-token-encryption.md) and stored in `tokens.db` keyed by `(platform, channel_id)`. When `access_token` and `refresh_token` are present, Spout validates and renews credentials before execution. The library API accepts in-memory `BilibiliCredentials` directly.

## Single-Video Scope and Strict Validation

Consistent with [GLOSSARY.md](../../GLOSSARY.md) and [ADR 0003](0003-local-background-queue.md), Bilibili v1 submits one video per upload job, while the internal submission payload retains a `videos` array to allow future multi-part and append support.

Spout validates Bilibili constraints before starting network transfer:

- `unlisted` visibility is rejected immediately (Bilibili has no unlisted visibility; `private` maps to `is_only_self = 1`, `public` omits it).
- Scheduled publication (`--publish-at`) maps to `dtime` (10-digit Unix timestamp), must be more than 4 hours in the future, and cannot be combined with `private`.
- `--tid` and at least one `--tag` are required.
- `--copyright` defaults to `original` (`1`); `reprint` (`2`) requires `--source`.

## Verified Chapter API Behavior

The Bilibili web uploader uses the ordinary UPOS `/preupload` response's `biz_id` as the video part's CID. Its chapter editor can save chapters for that CID before archive submission.

A live test using an authenticated creator session confirmed that `POST /x/web/card/pre/chapter/submit` accepts the CID before the first video chunk is sent. The form body used `cid`, `chapters` (a JSON string containing `from` and `to` in seconds and `content` for each title), `permanent=true`, and `csrf` from the `bili_jct` cookie. The response returned `code: 0`, and `GET /x/web/allcards?cid=<cid>` returned a chapter record in `data.catalog` with `type: 2`. The test transferred no video data and submitted no archive.

The CLI accepts a chapter timeline through `--chapters-file`. Each line provides a timestamp and title. A chapter ends at the next chapter's start, and the final chapter ends at the video duration. Spout uses `ffprobe` to obtain that duration before starting the upload when the caller supplies a chapter file.

The Rust library accepts chapter intervals and the caller's video duration through `BilibiliSubmit::chapters`. Both entry points require the Web submission API and validate the chapter editor's count, title length, and duration limits before transferring media.

Spout saves the uploaded filename and CID after UPOS completes, then writes any requested chapters before submitting the archive. A trace of the Bilibili Web form confirmed that the submission includes the same CID in `videos[0].cid` and a top-level `has_chapter: true` when chapters were saved. A chapter write failure stops the job before archive submission. Retrying uses the saved CID and completed UPOS object.

## Checkpoints, Cover Failure, and Rate Limiting

Bilibili uploads do not create an archive until the final `submit` call, so Bilibili does not produce `Partial` success. Instead, `BilibiliCheckpoint` tracks:

- `NoUpload`: No UPOS object has been completed.
- `VideoUploaded { filename, cid, cover_url }`: UPOS `complete` succeeded. The checkpoint records the server object key, CID, and optional uploaded cover URL.
- `Unconfirmed { filename, cid, cover_url }`: Final submission was dispatched but its outcome could not be confirmed due to transport failure or timeout.

If cover upload (`cover_up`) fails, Spout returns a failure and preserves `VideoUploaded { filename, cid, cover_url: None }`. Retries resume from `VideoUploaded` without re-uploading the video. Explicit API rejection on `submit` reverts the checkpoint from `Unconfirmed` back to `VideoUploaded` so metadata can be corrected and retried, whereas unconfirmed network outcomes remain `Unconfirmed` to prevent duplicate submissions.

For `code: 601` rate-limit responses during `preupload`, the library performs stateless exponential jitter backoff (up to 5 retries) before returning a rate-limit error, while the CLI and background queue enforce a cross-process per-`mid` lock file under the local state directory with 30-minute stale-lock cleanup.

## Charging, Preview, and Drafts

The Web upload flow gets monthly tiers and preview rules from `GET /x/vupre/web/archive/pre`. For charging, the user selects an account tier by its string ID. An optional preview starts at zero and must end inside the video and within the platform's duration limits. CLI preview and chapter inputs share a single duration probe.

Explicit draft mode and fallback after a definite archive rejection use `POST /x/vupre/web/draft/add` with the completed video filename and CID. The service may acknowledge without an ID. In that case Spout looks up the draft by CID through `GET /x/vupre/web/draft/list`. A confirmed fallback preserves the publication error and returns the review URL. Draft and archive requests with uncertain results retain the durable `Unconfirmed` checkpoint to guard against duplicate writes.
