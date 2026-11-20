//! YouTube OAuth 2.0 authentication and encrypted local token storage.
//!
//! Implements ADRs 0002 and 0004:
//! - Desktop Google OAuth 2.0 callback with PKCE (S256), CSRF state, and timeout.
//! - YouTube channel identity discovery (paginated) and selection (`channels.list?mine=true`).
//! - Cross-process serialized access token refresh using stored refresh tokens.
//! - AES-256-GCM encrypted SQLite token storage with an owner-only local key.
//! - Foreground and detached (`_auth-worker`) login flows.

use std::collections::HashMap;
use std::env;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::blocking::Client;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

const DEFAULT_AUTH_URI: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const DEFAULT_YOUTUBE_API_BASE: &str = "https://www.googleapis.com/youtube/v3";

const SCOPE_UPLOAD: &str = "https://www.googleapis.com/auth/youtube.upload";
const SCOPE_READONLY: &str = "https://www.googleapis.com/auth/youtube.readonly";
const SCOPE_FORCE_SSL: &str = "https://www.googleapis.com/auth/youtube.force-ssl";
const SCOPE_PARTNER: &str = "https://www.googleapis.com/auth/youtubepartner";

const KEY_FILE_NAME: &str = "token.key";
const DB_FILE_NAME: &str = "tokens.db";
const CLIENT_FILE_NAME: &str = "youtube-client.json";
const REFRESH_LOCK_FILE_NAME: &str = "auth.lock";
const TOKEN_REFRESH_MARGIN_SECS: u64 = 60;
const DEFAULT_LOGIN_TIMEOUT_SECS: u64 = 300;
const HTTP_TIMEOUT_SECS: u64 = 30;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const WORKER_READY_TIMEOUT_SECS: u64 = 10;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 5_000;
const MAX_HTTP_REQUEST_BYTES: usize = 16 * 1024;
const MAX_CHANNEL_PAGES: usize = 50;
const MAX_STDERR_DIAG_BYTES: usize = 4096;
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// Errors returned by authentication and token storage operations.
#[derive(Debug, Error)]
pub enum AuthError {
    /// Failed to resolve or create the local state directory.
    #[error("failed to resolve state directory: {0}")]
    StateDir(String),

    /// Failed to read or parse the YouTube OAuth client configuration.
    #[error("failed to load YouTube OAuth client config: {0}")]
    ClientConfig(String),

    /// Local I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// SQLite database failure.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// Cryptographic key or encryption/decryption failure.
    #[error("crypto error: {0}")]
    Crypto(String),

    /// Insecure file permissions or ownership on the local key or state directory.
    #[error("insecure key or state directory permissions on {0}: expected owner-only access")]
    InsecureKeyPermissions(PathBuf),

    /// HTTP request failure.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// OAuth or YouTube API returned an error response.
    #[error("OAuth/API error: {0}")]
    Api(String),

    /// OAuth callback timed out before completion.
    #[error("OAuth login timed out")]
    Timeout,

    /// OAuth callback state did not match the expected CSRF state.
    #[error("OAuth state mismatch")]
    StateMismatch,

    /// User denied authorization or OAuth returned an error.
    #[error("OAuth authorization denied: {0}")]
    OAuthDenied(String),

    /// No YouTube channel was found for the authorized Google account.
    #[error("no YouTube channel found for the authorized account")]
    NoChannel,

    /// Multiple channels found in a non-interactive flow without an explicit channel ID.
    #[error("multiple YouTube channels found ({0}); specify channel_id explicitly")]
    AmbiguousChannel(String),

    /// Requested channel ID is not authorized locally or not owned by the account.
    #[error("channel not found: {0}")]
    ChannelNotFound(String),

    /// Identity selection failed or returned an invalid index.
    #[error("invalid channel selection")]
    InvalidSelection,

    /// Detached worker failed to start or report readiness.
    #[error("detached auth worker failed: {0}")]
    Worker(String),
}

/// Public summary of an authorized YouTube channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelInfo {
    /// Unique YouTube channel ID.
    pub id: String,
    /// Human-readable channel title.
    pub name: String,
}

/// Options controlling an OAuth login flow.
#[derive(Debug, Clone)]
pub struct LoginOptions {
    /// Request the optional `youtubepartner` scope for Content ID ad slots.
    pub partner_scope: bool,
    /// Maximum time to wait for the local OAuth callback.
    pub timeout: Duration,
    /// Optional expected YouTube channel ID to select (required in detached mode if multiple channels exist).
    pub channel_id: Option<String>,
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            partner_scope: false,
            timeout: Duration::from_secs(DEFAULT_LOGIN_TIMEOUT_SECS),
            channel_id: None,
        }
    }
}

/// Result of a completed login flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginResult {
    /// Authorized YouTube channel.
    pub channel: ChannelInfo,
    /// Scopes granted for this channel.
    pub scopes: Vec<String>,
}

/// JSON payload printed to stdout by `_auth-worker` when ready.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerReadyPayload {
    /// Authorization URL for the user to open in a browser.
    pub authorization_url: String,
}

#[derive(Clone)]
struct OAuthClientConfig {
    client_id: String,
    client_secret: Option<String>,
    auth_uri: String,
    token_uri: String,
    youtube_api_base: String,
}

impl fmt::Debug for OAuthClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthClientConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("auth_uri", &self.auth_uri)
            .field("token_uri", &self.token_uri)
            .field("youtube_api_base", &self.youtube_api_base)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawClientFile {
    Installed { installed: RawClientFields },
    Flat(RawClientFields),
}

#[derive(Deserialize)]
struct RawClientFields {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    auth_uri: Option<String>,
    #[serde(default)]
    token_uri: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    scopes: Vec<String>,
}

impl fmt::Debug for StoredToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredToken")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl Drop for StoredToken {
    fn drop(&mut self) {
        zeroize_string(&mut self.access_token);
        zeroize_string(&mut self.refresh_token);
    }
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

impl fmt::Debug for TokenEndpointResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenEndpointResponse")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_in", &self.expires_in)
            .field("scope", &self.scope)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelsListResponse {
    #[serde(default)]
    items: Vec<YouTubeChannelItem>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct YouTubeChannelItem {
    id: String,
    snippet: YouTubeChannelSnippet,
}

#[derive(Debug, Deserialize)]
struct YouTubeChannelSnippet {
    title: String,
}

/// Returns the Spout local state directory.
///
/// Uses `SPOUT_HOME` if set and non-empty; otherwise uses the standard
/// platform-specific application data directory.
pub fn state_dir() -> Result<PathBuf, AuthError> {
    if let Ok(home) = env::var("SPOUT_HOME")
        && !home.trim().is_empty()
    {
        return Ok(PathBuf::from(home));
    }

    platform_state_dir()
}

#[cfg(target_os = "macos")]
fn platform_state_dir() -> Result<PathBuf, AuthError> {
    let home = env::var("HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| AuthError::StateDir("HOME is not set".to_string()))?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("spout"))
}

#[cfg(target_os = "windows")]
fn platform_state_dir() -> Result<PathBuf, AuthError> {
    if let Ok(local) = env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return Ok(PathBuf::from(local).join("spout"));
    }
    if let Ok(roaming) = env::var("APPDATA")
        && !roaming.trim().is_empty()
    {
        return Ok(PathBuf::from(roaming).join("spout"));
    }
    Err(AuthError::StateDir(
        "LOCALAPPDATA and APPDATA are not set".to_string(),
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_state_dir() -> Result<PathBuf, AuthError> {
    if let Ok(xdg) = env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg).join("spout"));
    }
    let home = env::var("HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| AuthError::StateDir("HOME is not set".to_string()))?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("spout"))
}

/// Lists all locally authorized YouTube channels.
pub fn list_channels() -> Result<Vec<ChannelInfo>, AuthError> {
    let dir = state_dir()?;
    list_channels_in(&dir)
}

fn list_channels_in(dir: &Path) -> Result<Vec<ChannelInfo>, AuthError> {
    let db_path = dir.join(DB_FILE_NAME);
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = open_db(&db_path)?;
    let mut stmt = conn.prepare(
        "SELECT channel_id, channel_name FROM channel_tokens ORDER BY channel_name ASC, channel_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(ChannelInfo {
            id: row.get(0)?,
            name: row.get(1)?,
        })
    })?;
    let mut channels = Vec::new();
    for row in rows {
        channels.push(row?);
    }
    Ok(channels)
}

/// Returns a valid access token for `channel_id`, refreshing it if expired.
///
/// Valid cached tokens are returned without requiring the OAuth client JSON file.
pub fn access_token(channel_id: &str) -> Result<String, AuthError> {
    let dir = state_dir()?;
    let http = build_http_client()?;
    access_token_with(
        &dir,
        || load_client_config(&dir),
        &http,
        channel_id,
        now_unix(),
    )
}

fn access_token_with(
    dir: &Path,
    load_cfg: impl FnOnce() -> Result<OAuthClientConfig, AuthError>,
    http: &Client,
    channel_id: &str,
    now: u64,
) -> Result<String, AuthError> {
    let db_path = dir.join(DB_FILE_NAME);
    if !db_path.exists() {
        return Err(AuthError::ChannelNotFound(channel_id.to_string()));
    }

    let key = load_key(dir)?;
    let conn = open_db(&db_path)?;

    let (_channel_name, stored) = read_channel_token(&conn, &key, channel_id)?;
    if is_token_fresh(&stored, now) {
        return Ok(stored.access_token.clone());
    }

    // Serialize refresh across processes, then reread in case another process already refreshed.
    let _lock = acquire_state_lock(dir)?;
    let (channel_name, mut stored) = read_channel_token(&conn, &key, channel_id)?;
    if is_token_fresh(&stored, now) {
        return Ok(stored.access_token.clone());
    }

    let client_cfg = load_cfg()?;
    let refreshed = refresh_access_token(http, &client_cfg, &stored.refresh_token)?;
    if refreshed.access_token.trim().is_empty() {
        return Err(AuthError::Api(
            "token refresh returned empty access_token".to_string(),
        ));
    }
    stored.access_token = refreshed.access_token.clone();
    if let Some(new_refresh) = refreshed.refresh_token.filter(|s| !s.trim().is_empty()) {
        stored.refresh_token = new_refresh;
    }
    stored.expires_at = now.saturating_add(refreshed.expires_in.unwrap_or(3600));
    if let Some(scope_str) = refreshed.scope {
        stored.scopes = scope_str.split_whitespace().map(str::to_string).collect();
    }

    save_channel_token(&conn, &key, channel_id, &channel_name, &stored, now)?;
    Ok(stored.access_token.clone())
}

fn is_token_fresh(stored: &StoredToken, now: u64) -> bool {
    !stored.access_token.trim().is_empty()
        && now.saturating_add(TOKEN_REFRESH_MARGIN_SECS) < stored.expires_at
}

fn read_channel_token(
    conn: &Connection,
    key: &[u8; KEY_LEN],
    channel_id: &str,
) -> Result<(String, StoredToken), AuthError> {
    let row: Option<(String, Vec<u8>)> = conn
        .query_row(
            "SELECT channel_name, encrypted_payload FROM channel_tokens WHERE channel_id = ?1",
            params![channel_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let (channel_name, encrypted) =
        row.ok_or_else(|| AuthError::ChannelNotFound(channel_id.to_string()))?;
    let stored = decrypt_token(key, channel_id, &encrypted)?;
    Ok((channel_name, stored))
}

/// Runs an interactive foreground OAuth login flow.
///
/// Calls `on_ready` with the authorization URL as soon as the local callback
/// listener is bound. If the Google account owns multiple YouTube channels and
/// `options.channel_id` is `None`, `select_identity` chooses which channel to authorize.
pub fn login_foreground(
    options: LoginOptions,
    on_ready: impl FnOnce(&str),
    select_identity: impl FnOnce(&[ChannelInfo]) -> Result<usize, AuthError>,
) -> Result<LoginResult, AuthError> {
    let dir = state_dir()?;
    let client_cfg = load_client_config(&dir)?;
    let http = build_http_client()?;
    run_login_flow(&dir, &client_cfg, &http, options, on_ready, select_identity)
}

/// Spawns a detached `_auth-worker` process and returns the ready authorization URL.
pub fn login_detached(options: LoginOptions) -> Result<String, AuthError> {
    let exe = env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("_auth-worker");
    if options.partner_scope {
        cmd.arg("--partner");
    }
    if let Some(ref cid) = options.channel_id {
        cmd.arg("--channel-id").arg(cid);
    }
    let timeout_ms = options.timeout.as_millis().max(1);
    cmd.arg("--timeout-ms").arg(timeout_ms.to_string());

    spawn_detached_and_wait_ready(cmd, Duration::from_secs(WORKER_READY_TIMEOUT_SECS))
}

fn spawn_detached_and_wait_ready(
    mut cmd: Command,
    ready_timeout: Duration,
) -> Result<String, AuthError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }

    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AuthError::Worker("missing worker stdout".to_string()))?;
    let stderr = child.stderr.take();

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let res = reader.read_line(&mut line).map(|n| (n, line));
        let _ = tx.send(res);
    });

    match rx.recv_timeout(ready_timeout) {
        Ok(Ok((bytes, line))) if bytes > 0 => {
            if let Ok(payload) = serde_json::from_str::<WorkerReadyPayload>(line.trim()) {
                return Ok(payload.authorization_url);
            }
            let diag = kill_reap_and_diag(&mut child, stderr);
            Err(AuthError::Worker(format!(
                "invalid worker ready JSON{}",
                format_diag_suffix(&diag)
            )))
        }
        Ok(Ok(_)) => {
            let diag = wait_reap_and_diag(&mut child, stderr);
            Err(AuthError::Worker(format!(
                "worker exited before reporting readiness{}",
                format_diag_suffix(&diag)
            )))
        }
        Ok(Err(err)) => {
            let diag = kill_reap_and_diag(&mut child, stderr);
            Err(AuthError::Worker(format!(
                "failed reading worker readiness: {err}{}",
                format_diag_suffix(&diag)
            )))
        }
        Err(_) => {
            let diag = kill_reap_and_diag(&mut child, stderr);
            Err(AuthError::Worker(format!(
                "timed out waiting for worker readiness{}",
                format_diag_suffix(&diag)
            )))
        }
    }
}

fn read_bounded_stderr(stderr: Option<std::process::ChildStderr>) -> String {
    let Some(mut err_pipe) = stderr else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = err_pipe
        .by_ref()
        .take(MAX_STDERR_DIAG_BYTES as u64)
        .read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_string()
}

fn kill_reap_and_diag(child: &mut Child, stderr: Option<std::process::ChildStderr>) -> String {
    let _ = child.kill();
    let _ = child.wait();
    read_bounded_stderr(stderr)
}

fn wait_reap_and_diag(child: &mut Child, stderr: Option<std::process::ChildStderr>) -> String {
    let status = child.wait().ok();
    let err_text = read_bounded_stderr(stderr);
    match (status, err_text.is_empty()) {
        (Some(s), false) => format!("status {s}: {err_text}"),
        (Some(s), true) => format!("status {s}"),
        (None, false) => err_text,
        (None, true) => String::new(),
    }
}

fn format_diag_suffix(diag: &str) -> String {
    if diag.is_empty() {
        String::new()
    } else {
        format!(" ({diag})")
    }
}

/// Entry point for the detached `_auth-worker` background process.
///
/// Binds the local callback listener, prints `{"authorization_url": ...}` to
/// stdout and flushes it, then waits for the OAuth callback, stores the
/// encrypted token, responds in the browser, and returns.
pub fn login_worker(options: LoginOptions) -> Result<LoginResult, AuthError> {
    let dir = state_dir()?;
    let client_cfg = load_client_config(&dir)?;
    let http = build_http_client()?;
    run_login_flow(
        &dir,
        &client_cfg,
        &http,
        options,
        |url| {
            let payload = WorkerReadyPayload {
                authorization_url: url.to_string(),
            };
            if let Ok(json) = serde_json::to_string(&payload) {
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "{json}");
                let _ = out.flush();
            }
        },
        |channels| {
            let summary = channels
                .iter()
                .map(|c| format!("{} ({})", c.name, c.id))
                .collect::<Vec<_>>()
                .join(", ");
            Err(AuthError::AmbiguousChannel(summary))
        },
    )
}

fn run_login_flow(
    dir: &Path,
    client_cfg: &OAuthClientConfig,
    http: &Client,
    options: LoginOptions,
    on_ready: impl FnOnce(&str),
    select_identity: impl FnOnce(&[ChannelInfo]) -> Result<usize, AuthError>,
) -> Result<LoginResult, AuthError> {
    // Preflight local state dir, encryption key, and SQLite before user consent.
    ensure_state_dir(dir)?;
    let key = load_or_create_key(dir)?;
    let conn = open_db(&dir.join(DB_FILE_NAME))?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let code_verifier = random_urlsafe(32)?;
    let code_challenge = pkce_s256(&code_verifier);
    let state = random_urlsafe(24)?;
    let scopes = build_scopes(options.partner_scope);

    let auth_url =
        build_authorization_url(client_cfg, &redirect_uri, &scopes, &code_challenge, &state)?;

    on_ready(&auth_url);

    let (mut stream, code) = await_oauth_callback(&listener, &state, options.timeout)?;

    let finish_result = (|| -> Result<LoginResult, AuthError> {
        let token_resp =
            exchange_authorization_code(http, client_cfg, &code, &code_verifier, &redirect_uri)?;
        if token_resp.access_token.trim().is_empty() {
            return Err(AuthError::Api(
                "token response included empty access_token".to_string(),
            ));
        }
        let refresh_token = token_resp
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                AuthError::Api("token response did not include refresh_token".to_string())
            })?;

        let channels =
            fetch_my_channels(http, &client_cfg.youtube_api_base, &token_resp.access_token)?;
        let channel = choose_channel(channels, options.channel_id.as_deref(), select_identity)?;

        let granted_scopes: Vec<String> = token_resp
            .scope
            .map(|s| s.split_whitespace().map(str::to_string).collect())
            .unwrap_or_else(|| scopes.clone());

        let now = now_unix();
        let stored = StoredToken {
            access_token: token_resp.access_token,
            refresh_token,
            expires_at: now.saturating_add(token_resp.expires_in.unwrap_or(3600)),
            scopes: granted_scopes.clone(),
        };

        let _lock = acquire_state_lock(dir)?;
        save_channel_token(&conn, &key, &channel.id, &channel.name, &stored, now)?;

        Ok(LoginResult {
            channel,
            scopes: granted_scopes,
        })
    })();

    match &finish_result {
        Ok(res) => {
            let body = format!(
                "<html><body><h1>Authorization successful</h1><p>Authorized channel: {} ({})</p><p>You can close this window.</p></body></html>",
                html_escape(&res.channel.name),
                html_escape(&res.channel.id),
            );
            let _ = write_http_response(&mut stream, "200 OK", &body);
        }
        Err(err) => {
            let body = format!(
                "<html><body><h1>Authorization failed</h1><p>{}</p></body></html>",
                html_escape(&err.to_string()),
            );
            let _ = write_http_response(&mut stream, "500 Internal Server Error", &body);
        }
    }

    finish_result
}

fn choose_channel(
    channels: Vec<ChannelInfo>,
    expected_id: Option<&str>,
    select_identity: impl FnOnce(&[ChannelInfo]) -> Result<usize, AuthError>,
) -> Result<ChannelInfo, AuthError> {
    if channels.is_empty() {
        return Err(AuthError::NoChannel);
    }
    if let Some(target_id) = expected_id {
        return channels
            .into_iter()
            .find(|c| c.id == target_id)
            .ok_or_else(|| AuthError::ChannelNotFound(target_id.to_string()));
    }
    if channels.len() == 1 {
        return Ok(channels.into_iter().next().unwrap());
    }
    let chosen = select_identity(&channels)?;
    if chosen >= channels.len() {
        return Err(AuthError::InvalidSelection);
    }
    Ok(channels.into_iter().nth(chosen).unwrap())
}

fn build_scopes(partner_scope: bool) -> Vec<String> {
    let mut scopes = vec![
        SCOPE_UPLOAD.to_string(),
        SCOPE_READONLY.to_string(),
        SCOPE_FORCE_SSL.to_string(),
    ];
    if partner_scope {
        scopes.push(SCOPE_PARTNER.to_string());
    }
    scopes
}

fn build_authorization_url(
    cfg: &OAuthClientConfig,
    redirect_uri: &str,
    scopes: &[String],
    code_challenge: &str,
    state: &str,
) -> Result<String, AuthError> {
    let mut url = Url::parse(&cfg.auth_uri)
        .map_err(|e| AuthError::ClientConfig(format!("invalid auth_uri: {e}")))?;
    url.query_pairs_mut()
        .append_pair("client_id", &cfg.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &scopes.join(" "))
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    Ok(url.to_string())
}

fn await_oauth_callback(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<(TcpStream, String), AuthError> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(AuthError::Timeout);
        }

        match listener.accept() {
            Ok((mut stream, _addr)) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(AuthError::Timeout);
                }
                let io_timeout = remaining.min(Duration::from_secs(5));
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(io_timeout));
                let _ = stream.set_write_timeout(Some(io_timeout));

                let (method, target) = match read_http_callback_request(&mut stream) {
                    Ok(Some(parsed)) => parsed,
                    Ok(None) => continue, // Preconnect / empty probe: ignore and keep waiting.
                    Err(err) => {
                        if Instant::now() >= deadline {
                            return Err(AuthError::Timeout);
                        }
                        if matches!(err, AuthError::Io(ref io_e) if io_e.kind() == std::io::ErrorKind::TimedOut || io_e.kind() == std::io::ErrorKind::WouldBlock)
                        {
                            continue;
                        }
                        let _ = write_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "<html><body><h1>Malformed OAuth callback request</h1></body></html>",
                        );
                        continue;
                    }
                };

                if method != "GET" {
                    let _ = write_http_response(
                        &mut stream,
                        "405 Method Not Allowed",
                        "<html><body><h1>Method Not Allowed</h1></body></html>",
                    );
                    continue;
                }

                let parsed = match Url::parse(&format!("http://127.0.0.1{target}")) {
                    Ok(u) => u,
                    Err(_) => {
                        let _ = write_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "<html><body><h1>Invalid callback URL</h1></body></html>",
                        );
                        continue;
                    }
                };

                if parsed.path() != "/callback" {
                    let _ = write_http_response(&mut stream, "404 Not Found", "Not Found");
                    continue;
                }

                let params: HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();

                if params.get("state").map(String::as_str) != Some(expected_state) {
                    let _ = write_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "<html><body><h1>Invalid OAuth state</h1></body></html>",
                    );
                    return Err(AuthError::StateMismatch);
                }
                if let Some(err) = params.get("error") {
                    let _ = write_http_response(
                        &mut stream,
                        "400 Bad Request",
                        &format!(
                            "<html><body><h1>Authorization denied</h1><p>{}</p></body></html>",
                            html_escape(err)
                        ),
                    );
                    return Err(AuthError::OAuthDenied(err.clone()));
                }
                let code = params
                    .get("code")
                    .filter(|c| !c.trim().is_empty())
                    .cloned()
                    .ok_or_else(|| {
                        let _ = write_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "<html><body><h1>Missing authorization code</h1></body></html>",
                        );
                        AuthError::Api("callback missing authorization code".to_string())
                    })?;

                return Ok((stream, code));
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(AuthError::Timeout);
                }
                let sleep_for = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(25));
                if !sleep_for.is_zero() {
                    thread::sleep(sleep_for);
                }
            }
            Err(err) => return Err(AuthError::Io(err)),
        }
    }
}

fn read_http_callback_request(
    stream: &mut TcpStream,
) -> Result<Option<(String, String)>, AuthError> {
    let limited = stream.try_clone()?.take(MAX_HTTP_REQUEST_BYTES as u64);
    let mut reader = BufReader::new(limited);
    let mut request_line = String::new();
    let n = reader.read_line(&mut request_line)?;
    if n == 0 {
        return Ok(None);
    }
    if !request_line.ends_with('\n') && request_line.len() >= MAX_HTTP_REQUEST_BYTES {
        return Err(AuthError::Api("HTTP request line too large".to_string()));
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| AuthError::Api("malformed HTTP request".to_string()))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| AuthError::Api("malformed HTTP request target".to_string()))?
        .to_string();

    // Drain headers up to the blank line within the bounded reader.
    loop {
        let mut header_line = String::new();
        let h_bytes = reader.read_line(&mut header_line)?;
        if h_bytes == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
        if !header_line.ends_with('\n') {
            return Err(AuthError::Api(
                "HTTP headers exceeded size limit".to_string(),
            ));
        }
    }

    Ok(Some((method, target)))
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn build_http_client() -> Result<Client, AuthError> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
        .build()?)
}

fn exchange_authorization_code(
    http: &Client,
    cfg: &OAuthClientConfig,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<TokenEndpointResponse, AuthError> {
    let mut form = vec![
        ("client_id", cfg.client_id.as_str()),
        ("code", code),
        ("code_verifier", code_verifier),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri),
    ];
    if let Some(secret) = cfg.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }

    let resp = http.post(&cfg.token_uri).form(&form).send()?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        return Err(AuthError::Api(format!(
            "token exchange failed ({status}): {text}"
        )));
    }
    Ok(resp.json()?)
}

fn refresh_access_token(
    http: &Client,
    cfg: &OAuthClientConfig,
    refresh_token: &str,
) -> Result<TokenEndpointResponse, AuthError> {
    let mut form = vec![
        ("client_id", cfg.client_id.as_str()),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];
    if let Some(secret) = cfg.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }

    let resp = http.post(&cfg.token_uri).form(&form).send()?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        return Err(AuthError::Api(format!(
            "token refresh failed ({status}): {text}"
        )));
    }
    Ok(resp.json()?)
}

fn fetch_my_channels(
    http: &Client,
    youtube_api_base: &str,
    access_token: &str,
) -> Result<Vec<ChannelInfo>, AuthError> {
    let base = youtube_api_base.trim_end_matches('/');
    let mut all_channels = Vec::new();
    let mut page_token: Option<String> = None;

    for _ in 0..MAX_CHANNEL_PAGES {
        let mut url = Url::parse(&format!("{base}/channels"))
            .map_err(|e| AuthError::Api(format!("invalid YouTube API URL: {e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("part", "snippet,id")
                .append_pair("mine", "true")
                .append_pair("maxResults", "50");
            if let Some(ref token) = page_token {
                qp.append_pair("pageToken", token);
            }
        }

        let resp = http.get(url).bearer_auth(access_token).send()?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            return Err(AuthError::Api(format!(
                "channels.list failed ({status}): {text}"
            )));
        }
        let parsed: ChannelsListResponse = resp.json()?;
        for item in parsed.items {
            all_channels.push(ChannelInfo {
                id: item.id,
                name: item.snippet.title,
            });
        }
        match parsed.next_page_token.filter(|t| !t.trim().is_empty()) {
            Some(next) => page_token = Some(next),
            None => break,
        }
    }

    Ok(all_channels)
}

fn load_client_config(state_dir: &Path) -> Result<OAuthClientConfig, AuthError> {
    let path = match env::var("SPOUT_YOUTUBE_CLIENT_FILE") {
        Ok(val) if !val.trim().is_empty() => PathBuf::from(val),
        _ => state_dir.join(CLIENT_FILE_NAME),
    };
    load_client_config_from_path(&path)
}

fn load_client_config_from_path(path: &Path) -> Result<OAuthClientConfig, AuthError> {
    let raw_str = fs::read_to_string(path)
        .map_err(|e| AuthError::ClientConfig(format!("cannot read {}: {e}", path.display())))?;
    let parsed: RawClientFile = serde_json::from_str(&raw_str)
        .map_err(|e| AuthError::ClientConfig(format!("invalid JSON in {}: {e}", path.display())))?;
    let fields = match parsed {
        RawClientFile::Installed { installed } => installed,
        RawClientFile::Flat(flat) => flat,
    };
    if fields.client_id.trim().is_empty() {
        return Err(AuthError::ClientConfig(
            "client_id must not be empty".to_string(),
        ));
    }
    Ok(OAuthClientConfig {
        client_id: fields.client_id,
        client_secret: fields.client_secret.filter(|s| !s.trim().is_empty()),
        auth_uri: fields
            .auth_uri
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_AUTH_URI.to_string()),
        token_uri: fields
            .token_uri
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TOKEN_URI.to_string()),
        youtube_api_base: DEFAULT_YOUTUBE_API_BASE.to_string(),
    })
}

fn ensure_state_dir(dir: &Path) -> Result<(), AuthError> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(AuthError::InsecureKeyPermissions(dir.to_path_buf()));
        }
        if meta.uid() != current_unix_uid()? {
            return Err(AuthError::InsecureKeyPermissions(dir.to_path_buf()));
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        apply_windows_owner_only_acl(dir, true)?;
    }
    Ok(())
}

fn load_key(dir: &Path) -> Result<[u8; KEY_LEN], AuthError> {
    let key_path = dir.join(KEY_FILE_NAME);
    read_verified_key_file(&key_path)
}

fn load_or_create_key(dir: &Path) -> Result<[u8; KEY_LEN], AuthError> {
    ensure_state_dir(dir)?;
    let key_path = dir.join(KEY_FILE_NAME);
    if !key_path.exists() {
        let mut key = [0u8; KEY_LEN];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| AuthError::Crypto("failed to generate random key".to_string()))?;

        match publish_key_atomically(dir, &key_path, &key) {
            Ok(()) => return Ok(key),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                key.fill(0);
            }
            Err(err) => {
                key.fill(0);
                return Err(AuthError::Io(err));
            }
        }
    }

    read_verified_key_file(&key_path)
}

fn publish_key_atomically(dir: &Path, key_path: &Path, key: &[u8; KEY_LEN]) -> std::io::Result<()> {
    let suffix = random_urlsafe(8).unwrap_or_else(|_| std::process::id().to_string());
    let tmp_path = dir.join(format!(
        "{KEY_FILE_NAME}.tmp.{}.{suffix}",
        std::process::id()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(key)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        #[cfg(windows)]
        {
            apply_windows_owner_only_acl(&tmp_path, false)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
        }
        fs::hard_link(&tmp_path, key_path)?;
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_path);
    write_res
}

fn read_verified_key_file(key_path: &Path) -> Result<[u8; KEY_LEN], AuthError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0o400000); // O_NOFOLLOW
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0100); // O_NOFOLLOW
    }

    let mut file = opts.open(key_path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(AuthError::InsecureKeyPermissions(key_path.to_path_buf()));
        }
        if meta.uid() != current_unix_uid()? {
            return Err(AuthError::InsecureKeyPermissions(key_path.to_path_buf()));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(AuthError::InsecureKeyPermissions(key_path.to_path_buf()));
        }
    }

    #[cfg(windows)]
    {
        verify_windows_owner_only_acl(key_path)?;
    }

    let mut buf = Vec::with_capacity(KEY_LEN + 1);
    file.read_to_end(&mut buf)?;
    if buf.len() != KEY_LEN {
        buf.fill(0);
        return Err(AuthError::Crypto(format!(
            "invalid key length in {}: expected {KEY_LEN} bytes, got {}",
            key_path.display(),
            buf.len()
        )));
    }
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&buf);
    buf.fill(0);
    Ok(key)
}

#[cfg(unix)]
fn current_unix_uid() -> Result<u32, AuthError> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = fs::metadata("/proc/self") {
            return Ok(meta.uid());
        }
    }
    let out = Command::new("id").arg("-u").output()?;
    if !out.status.success() {
        return Err(AuthError::StateDir(
            "failed to determine current UID".to_string(),
        ));
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|e| AuthError::StateDir(format!("invalid UID from id -u: {e}")))
}

#[cfg(windows)]
fn windows_current_user_sid() -> Result<String, AuthError> {
    let out = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()?;
    if !out.status.success() {
        return Err(AuthError::StateDir(
            "failed to query current Windows user SID via whoami".to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let sid = text
        .trim()
        .rsplit(',')
        .next()
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| s.starts_with("S-1-"))
        .ok_or_else(|| AuthError::StateDir("unexpected whoami /user output".to_string()))?;
    Ok(sid)
}

#[cfg(windows)]
fn apply_windows_owner_only_acl(path: &Path, is_dir: bool) -> Result<(), AuthError> {
    let sid = windows_current_user_sid()?;
    let grant = if is_dir {
        format!("*{sid}:(OI)(CI)(F)")
    } else {
        format!("*{sid}:(F)")
    };
    let status = Command::new("icacls")
        .arg(path)
        .args(["/inheritance:r", "/grant:r", &grant])
        .status()?;
    if !status.success() {
        return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
    }
    Ok(())
}

#[cfg(windows)]
fn verify_windows_owner_only_acl(path: &Path) -> Result<(), AuthError> {
    let out = Command::new("icacls").arg(path).output()?;
    if !out.status.success() {
        return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let sid = windows_current_user_sid()?;
    let user_name = env::var("USERNAME")
        .unwrap_or_default()
        .to_ascii_lowercase();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Successfully processed") {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let is_owner =
            trimmed.contains(&sid) || (!user_name.is_empty() && lower.contains(&user_name));
        if trimmed.contains(':') && !is_owner {
            return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
        }
    }
    Ok(())
}

struct StateLock {
    file: File,
}

impl Drop for StateLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_state_lock(dir: &Path) -> Result<StateLock, AuthError> {
    ensure_state_dir(dir)?;
    let lock_path = dir.join(REFRESH_LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    file.lock()?;
    Ok(StateLock { file })
}

fn open_db(db_path: &Path) -> Result<Connection, AuthError> {
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS channel_tokens (
            channel_id TEXT PRIMARY KEY,
            channel_name TEXT NOT NULL,
            encrypted_payload BLOB NOT NULL,
            updated_at INTEGER NOT NULL
        );",
    )?;
    Ok(conn)
}

fn save_channel_token(
    conn: &Connection,
    key: &[u8; KEY_LEN],
    channel_id: &str,
    channel_name: &str,
    token: &StoredToken,
    now: u64,
) -> Result<(), AuthError> {
    let encrypted = encrypt_token(key, channel_id, token)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let res = conn.execute(
        "INSERT INTO channel_tokens (channel_id, channel_name, encrypted_payload, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(channel_id) DO UPDATE SET
            channel_name = excluded.channel_name,
            encrypted_payload = excluded.encrypted_payload,
            updated_at = excluded.updated_at",
        params![channel_id, channel_name, encrypted, now as i64],
    );
    match res {
        Ok(_) => {
            conn.execute_batch("COMMIT;")?;
            Ok(())
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(AuthError::Database(err))
        }
    }
}

fn encrypt_token(
    key_bytes: &[u8; KEY_LEN],
    channel_id: &str,
    token: &StoredToken,
) -> Result<Vec<u8>, AuthError> {
    let mut plaintext = serde_json::to_vec(token)
        .map_err(|e| AuthError::Crypto(format!("serialize token: {e}")))?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    if SystemRandom::new().fill(&mut nonce_bytes).is_err() {
        plaintext.fill(0);
        return Err(AuthError::Crypto("failed to generate nonce".to_string()));
    }

    let unbound = match UnboundKey::new(&AES_256_GCM, key_bytes) {
        Ok(k) => k,
        Err(_) => {
            plaintext.fill(0);
            return Err(AuthError::Crypto("invalid AES-256-GCM key".to_string()));
        }
    };
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);

    let seal_res =
        key.seal_in_place_append_tag(nonce, Aad::from(channel_id.as_bytes()), &mut plaintext);
    if seal_res.is_err() {
        plaintext.fill(0);
        return Err(AuthError::Crypto("encryption failed".to_string()));
    }

    let mut payload = Vec::with_capacity(NONCE_LEN + plaintext.len());
    payload.extend_from_slice(&nonce_bytes);
    payload.extend_from_slice(&plaintext);
    plaintext.fill(0);
    Ok(payload)
}

fn decrypt_token(
    key_bytes: &[u8; KEY_LEN],
    channel_id: &str,
    payload: &[u8],
) -> Result<StoredToken, AuthError> {
    if payload.len() < NONCE_LEN + AES_256_GCM.tag_len() {
        return Err(AuthError::Crypto("encrypted payload too short".to_string()));
    }
    let (nonce_slice, ciphertext) = payload.split_at(NONCE_LEN);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(nonce_slice);

    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| AuthError::Crypto("invalid AES-256-GCM key".to_string()))?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);

    let mut buf = ciphertext.to_vec();
    let res = {
        let plaintext = key
            .open_in_place(nonce, Aad::from(channel_id.as_bytes()), &mut buf)
            .map_err(|_| AuthError::Crypto("decryption failed".to_string()))?;
        serde_json::from_slice(plaintext)
            .map_err(|e| AuthError::Crypto(format!("deserialize token: {e}")))
    };
    buf.fill(0);
    res
}

fn random_urlsafe(num_bytes: usize) -> Result<String, AuthError> {
    let mut bytes = vec![0u8; num_bytes];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| AuthError::Crypto("random generation failed".to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn pkce_s256(verifier: &str) -> String {
    let hash = digest(&SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash.as_ref())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn zeroize_string(s: &mut String) {
    // SAFETY: Overwriting the backing UTF-8 buffer with ASCII NUL bytes keeps it valid UTF-8.
    unsafe {
        s.as_bytes_mut().fill(0);
    }
    s.clear();
}

fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("spout-auth-test-{name}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spawn_mock_oauth_server(
        expected_code_verifier: Arc<Mutex<Option<String>>>,
        token_calls: Arc<AtomicUsize>,
        pages: Vec<String>,
        max_requests: usize,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let handle = thread::spawn(move || {
            for stream in listener.incoming().take(max_requests) {
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                if first_line.starts_with("POST /token") {
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    token_calls.fetch_add(1, Ordering::SeqCst);

                    let json_body = if body.contains("grant_type=authorization_code") {
                        let parsed = Url::parse(&format!("http://localhost/?{body}")).unwrap();
                        let verifier = parsed
                            .query_pairs()
                            .find(|(k, _)| k == "code_verifier")
                            .map(|(_, v)| v.into_owned());
                        *expected_code_verifier.lock().unwrap() = verifier;
                        r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":3600,"scope":"https://www.googleapis.com/auth/youtube.upload"}"#
                    } else {
                        thread::sleep(Duration::from_millis(40));
                        r#"{"access_token":"access-refreshed","expires_in":3600}"#
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /youtube/v3/channels") {
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let parsed = Url::parse(&format!("http://localhost{target}")).unwrap();
                    let page_idx = parsed
                        .query_pairs()
                        .find(|(k, _)| k == "pageToken")
                        .and_then(|(_, v)| {
                            v.strip_prefix("page-")
                                .and_then(|n| n.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    let body = pages
                        .get(page_idx)
                        .cloned()
                        .unwrap_or_else(|| r#"{"items":[]}"#.to_string());
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let _ =
                        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                }
            }
        });

        (base_url, handle)
    }

    #[test]
    fn state_dir_respects_spout_home_override() {
        let _guard = ENV_LOCK.lock().unwrap();
        let custom = "/tmp/spout-custom-home-test";
        unsafe { env::set_var("SPOUT_HOME", custom) };
        let resolved = state_dir().unwrap();
        unsafe { env::remove_var("SPOUT_HOME") };
        assert_eq!(resolved, PathBuf::from(custom));
    }

    #[test]
    fn client_json_loads_from_env_and_default_path() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("client-json");
        let default_file = dir.join(CLIENT_FILE_NAME);
        fs::write(
            &default_file,
            r#"{"installed":{"client_id":"cid-default","client_secret":"sec-default"}}"#,
        )
        .unwrap();

        let cfg = load_client_config(&dir).unwrap();
        assert_eq!(cfg.client_id, "cid-default");
        assert_eq!(cfg.client_secret.as_deref(), Some("sec-default"));
        assert!(format!("{cfg:?}").contains("[REDACTED]"));
        assert!(!format!("{cfg:?}").contains("sec-default"));

        let override_file = dir.join("custom-client.json");
        fs::write(
            &override_file,
            r#"{"client_id":"cid-override","token_uri":"http://127.0.0.1:9999/token"}"#,
        )
        .unwrap();
        unsafe { env::set_var("SPOUT_YOUTUBE_CLIENT_FILE", &override_file) };
        let cfg2 = load_client_config(&dir).unwrap();
        unsafe { env::remove_var("SPOUT_YOUTUBE_CLIENT_FILE") };

        assert_eq!(cfg2.client_id, "cid-override");
        assert_eq!(cfg2.client_secret, None);
        assert_eq!(cfg2.token_uri, "http://127.0.0.1:9999/token");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypted_storage_and_read_key_do_not_create_or_follow_symlinks() {
        let dir = temp_dir("crypto");
        // load_key must fail rather than create a new key when missing.
        assert!(load_key(&dir).is_err());
        assert!(!dir.join(KEY_FILE_NAME).exists());

        let key = load_or_create_key(&dir).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(KEY_FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }

        let conn = open_db(&dir.join(DB_FILE_NAME)).unwrap();
        let token = StoredToken {
            access_token: "secret-access-token".to_string(),
            refresh_token: "secret-refresh-token".to_string(),
            expires_at: 9999999999,
            scopes: vec![SCOPE_UPLOAD.to_string()],
        };
        assert!(!format!("{token:?}").contains("secret-access-token"));
        save_channel_token(&conn, &key, "UC123", "My Channel", &token, 1000).unwrap();

        // Valid cached token must be readable without any client JSON file present.
        let tok = access_token_with(
            &dir,
            || Err(AuthError::ClientConfig("missing client file".to_string())),
            &build_http_client().unwrap(),
            "UC123",
            1000,
        )
        .unwrap();
        assert_eq!(tok, "secret-access-token");

        let raw_db = fs::read(dir.join(DB_FILE_NAME)).unwrap();
        assert!(!raw_db.windows(19).any(|w| w == b"secret-access-token"));
        assert!(!raw_db.windows(20).any(|w| w == b"secret-refresh-token"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let link_dir = temp_dir("crypto-symlink");
            let real_key = link_dir.join("real.key");
            fs::write(&real_key, [7u8; KEY_LEN]).unwrap();
            fs::set_permissions(&real_key, fs::Permissions::from_mode(0o600)).unwrap();
            symlink(&real_key, link_dir.join(KEY_FILE_NAME)).unwrap();
            assert!(load_key(&link_dir).is_err());
            let _ = fs::remove_dir_all(&link_dir);

            fs::set_permissions(dir.join(KEY_FILE_NAME), fs::Permissions::from_mode(0o644))
                .unwrap();
            assert!(matches!(
                load_key(&dir),
                Err(AuthError::InsecureKeyPermissions(_))
            ));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_foreground_paginates_verifies_pkce_and_serializes_refresh() {
        let dir = temp_dir("login-flow");
        let captured_verifier = Arc::new(Mutex::new(None));
        let token_calls = Arc::new(AtomicUsize::new(0));
        let pages = vec![
            r#"{"items":[{"id":"UC_A","snippet":{"title":"Alpha"}}],"nextPageToken":"page-1"}"#
                .to_string(),
            r#"{"items":[{"id":"UC_B","snippet":{"title":"Beta"}}]}"#.to_string(),
        ];

        let (base_url, server_handle) = spawn_mock_oauth_server(
            Arc::clone(&captured_verifier),
            Arc::clone(&token_calls),
            pages,
            5,
        );

        let client_cfg = OAuthClientConfig {
            client_id: "test-client".to_string(),
            client_secret: Some("test-secret".to_string()),
            auth_uri: format!("{base_url}/auth"),
            token_uri: format!("{base_url}/token"),
            youtube_api_base: format!("{base_url}/youtube/v3"),
        };
        let http = build_http_client().unwrap();

        let captured_challenge = Arc::new(Mutex::new(String::new()));
        let challenge_ref = Arc::clone(&captured_challenge);

        let result = run_login_flow(
            &dir,
            &client_cfg,
            &http,
            LoginOptions {
                partner_scope: true,
                timeout: Duration::from_secs(5),
                channel_id: None,
            },
            move |auth_url| {
                let parsed = Url::parse(auth_url).unwrap();
                let params: HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                assert!(params["scope"].contains(SCOPE_PARTNER));
                assert_eq!(params["code_challenge_method"], "S256");
                *challenge_ref.lock().unwrap() = params["code_challenge"].clone();

                let redirect_uri = params["redirect_uri"].clone();
                let state = params["state"].clone();

                thread::spawn(move || {
                    let client = Client::new();
                    // Send a preconnect EOF probe and favicon probe before the real callback.
                    let addr = redirect_uri
                        .strip_prefix("http://")
                        .unwrap()
                        .split('/')
                        .next()
                        .unwrap();
                    let _ = TcpStream::connect(addr);
                    let base = format!("http://{addr}");
                    let fav = client.get(format!("{base}/favicon.ico")).send().unwrap();
                    assert_eq!(fav.status(), 404);

                    let callback_url = format!("{redirect_uri}?code=mock-code&state={state}");
                    let resp = client.get(callback_url).send().unwrap();
                    assert_eq!(resp.status(), 200);
                });
            },
            |channels| {
                assert_eq!(channels.len(), 2);
                Ok(1)
            },
        )
        .unwrap();

        assert_eq!(result.channel.id, "UC_B");
        assert_eq!(result.channel.name, "Beta");
        let verifier = captured_verifier.lock().unwrap().clone().unwrap();
        assert_eq!(pkce_s256(&verifier), *captured_challenge.lock().unwrap());

        // Concurrent expired refresh must serialize and reread, calling /token only once.
        let now = now_unix() + 4000;
        let dir1 = dir.clone();
        let dir2 = dir.clone();
        let cfg1 = client_cfg.clone();
        let cfg2 = client_cfg.clone();
        let h1 = thread::spawn(move || {
            let c = build_http_client().unwrap();
            access_token_with(&dir1, || Ok(cfg1), &c, "UC_B", now).unwrap()
        });
        let h2 = thread::spawn(move || {
            let c = build_http_client().unwrap();
            access_token_with(&dir2, || Ok(cfg2), &c, "UC_B", now).unwrap()
        });
        assert_eq!(h1.join().unwrap(), "access-refreshed");
        assert_eq!(h2.join().unwrap(), "access-refreshed");
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);

        drop(server_handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn callback_enforces_deadline_rejects_empty_code_and_bounded_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // Slowloris connection must not extend past absolute deadline.
        let _slow = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        let start = Instant::now();
        let timeout_err =
            await_oauth_callback(&listener, "expected-state", Duration::from_millis(120));
        assert!(matches!(timeout_err, Err(AuthError::Timeout)));
        assert!(start.elapsed() < Duration::from_millis(600));

        // Empty code must be rejected.
        thread::spawn(move || {
            let _ = Client::new()
                .get(format!(
                    "http://127.0.0.1:{port}/callback?code=&state=expected-state"
                ))
                .send();
        });
        let empty_err = await_oauth_callback(&listener, "expected-state", Duration::from_secs(2));
        assert!(matches!(empty_err, Err(AuthError::Api(_))));
    }

    #[test]
    fn choose_channel_fails_on_worker_ambiguity_and_supports_explicit_id() {
        let channels = vec![
            ChannelInfo {
                id: "UC1".to_string(),
                name: "One".to_string(),
            },
            ChannelInfo {
                id: "UC2".to_string(),
                name: "Two".to_string(),
            },
        ];

        let err = choose_channel(channels.clone(), None, |_| {
            Err(AuthError::AmbiguousChannel("UC1, UC2".to_string()))
        });
        assert!(matches!(err, Err(AuthError::AmbiguousChannel(_))));

        let picked = choose_channel(channels, Some("UC2"), |_| unreachable!()).unwrap();
        assert_eq!(picked.id, "UC2");
    }

    #[test]
    fn detached_worker_ready_timeout_kills_and_surfaces_stderr() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("echo 'missing youtube-client.json' >&2; exec sleep 10");
        let start = Instant::now();
        let err = spawn_detached_and_wait_ready(cmd, Duration::from_millis(150)).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        let msg = err.to_string();
        assert!(msg.contains("timed out waiting for worker readiness"));
        assert!(msg.contains("missing youtube-client.json"));
    }

    #[test]
    fn detached_worker_roundtrip_via_test_helper_binary() {
        // 1. Verify spawn_detached_and_wait_ready parses ready JSON and detaches immediately.
        let mut mock_cmd = Command::new("sh");
        mock_cmd.arg("-c").arg(
            r#"printf '{"authorization_url":"http://127.0.0.1:1/auth?state=s"}\n'; exec sleep 1"#,
        );
        let ready_url = spawn_detached_and_wait_ready(mock_cmd, Duration::from_secs(2)).unwrap();
        assert_eq!(ready_url, "http://127.0.0.1:1/auth?state=s");

        // 2. Verify login_worker in a real child process via the test binary.
        let dir = temp_dir("detached-worker");
        let client_file = dir.join(CLIENT_FILE_NAME);
        let (base_url, _server_handle) = spawn_mock_oauth_server(
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicUsize::new(0)),
            vec![r#"{"items":[{"id":"UC_DETACHED","snippet":{"title":"Detached"}}]}"#.to_string()],
            2,
        );
        fs::write(
            &client_file,
            format!(
                r#"{{"client_id":"cid","auth_uri":"{base_url}/auth","token_uri":"{base_url}/token"}}"#
            ),
        )
        .unwrap();

        let exe = env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "auth::tests::detached_worker_test_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("SPOUT_HOME", &dir)
            .env("SPOUT_YOUTUBE_CLIENT_FILE", &client_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut auth_url = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut line = String::new();
        while Instant::now() < deadline {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            if let Ok(payload) = serde_json::from_str::<WorkerReadyPayload>(line.trim()) {
                auth_url = Some(payload.authorization_url);
                break;
            }
        }
        let url = auth_url.expect("worker did not emit WorkerReadyPayload");
        assert!(url.starts_with(&format!("{base_url}/auth?")));

        // Complete the OAuth callback with a mismatched state so the worker processes
        // the callback, responds over HTTP without hitting live YouTube APIs, and exits.
        let parsed = Url::parse(&url).unwrap();
        let redirect_uri = parsed
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .unwrap()
            .1
            .into_owned();
        let resp = Client::new()
            .get(format!("{redirect_uri}?code=c&state=wrong"))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 400);

        let status = child.wait().unwrap();
        assert!(status.success());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn detached_worker_test_helper() {
        let _ = login_worker(LoginOptions {
            partner_scope: false,
            timeout: Duration::from_secs(5),
            channel_id: None,
        });
    }
}
