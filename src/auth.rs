//! YouTube OAuth 2.0 authentication and encrypted local token storage.
//!
//! Implements ADRs 0002 and 0004:
//! - Desktop Google OAuth 2.0 callback with PKCE (S256), CSRF state, and deadline enforcement.
//! - YouTube channel identity discovery (paginated) and selection (`channels.list?mine=true`).
//! - Per-channel cross-process serialized access token refresh using stored refresh tokens.
//! - AES-256-GCM encrypted SQLite token storage with an owner-only local key.
//! - Foreground and detached (`_auth-worker`) login flows.
//!
//! ## Filesystem Prerequisites
//! - **Unix**: `state_dir()` must reside on a POSIX filesystem supporting `0700`/`0600` modes,
//!   `O_NOFOLLOW`, hard links, and `flock`.
//! - **Windows**: `state_dir()` must reside on a filesystem supporting NTFS ACLs, reparse-point
//!   checks, and hard links (such as NTFS or ReFS; FAT32/exFAT are unsupported).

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
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;
use zeroize::{Zeroize, Zeroizing};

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
const BILIBILI_PLATFORM: &str = "bilibili";
const RATE_LIMIT_LOCK_STALE_SECS: u64 = 30 * 60;
const TOKEN_REFRESH_MARGIN_SECS: u64 = 60;
const DEFAULT_LOGIN_TIMEOUT_SECS: u64 = 300;
const CALLBACK_CONN_TIMEOUT_SECS: u64 = 5;
const HTTP_TIMEOUT_SECS: u64 = 30;
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 10;
const WORKER_READY_TIMEOUT_SECS: u64 = 10;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 5_000;
const MAX_HTTP_REQUEST_BYTES: usize = 16 * 1024;
const MAX_READY_LINE_BYTES: usize = 8 * 1024;
const MAX_CHANNEL_PAGES: usize = 50;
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

    /// Insecure file permissions, ownership, or symlink/reparse point on key or state directory.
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

#[derive(Debug, Serialize, Deserialize)]
struct WorkerErrorPayload {
    error: String,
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

impl Drop for OAuthClientConfig {
    fn drop(&mut self) {
        if let Some(ref mut secret) = self.client_secret {
            secret.zeroize();
        }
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
    #[serde(default)]
    youtube_api_base: Option<String>,
}

#[derive(Serialize, Deserialize, Zeroize)]
#[zeroize(drop)]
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

#[derive(Deserialize, Zeroize)]
#[zeroize(drop)]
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
        return Ok(normalize_dir_path(&PathBuf::from(home)));
    }

    platform_state_dir().map(|dir| normalize_dir_path(&dir))
}

fn normalize_dir_path(path: &Path) -> PathBuf {
    let normalized: PathBuf = path.components().collect();
    if normalized.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        normalized
    }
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

/// Lists all locally authorized Bilibili accounts (`id = mid`, `name = uname`).
pub fn list_bilibili_channels() -> Result<Vec<ChannelInfo>, AuthError> {
    let dir = state_dir()?;
    list_bilibili_channels_in(&dir)
}

pub fn list_bilibili_channels_in(dir: &Path) -> Result<Vec<ChannelInfo>, AuthError> {
    let db_path = dir.join(DB_FILE_NAME);
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let conn = open_db_readonly(&db_path)?;
    let mut stmt = match conn.prepare(
        "SELECT channel_id, channel_name FROM platform_channel_tokens
         WHERE platform = ?1
         ORDER BY channel_name ASC, channel_id ASC",
    ) {
        Ok(s) => s,
        Err(err) if is_no_such_table(&err) => return Ok(Vec::new()),
        Err(err) => return Err(AuthError::Database(err)),
    };
    let rows = stmt.query_map(params![BILIBILI_PLATFORM], |row| {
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

/// Encrypts and persists Bilibili account credentials in `tokens.db`.
pub fn save_bilibili_credentials(
    creds: &crate::bilibili::BilibiliCredentials,
) -> Result<(), AuthError> {
    let dir = state_dir()?;
    save_bilibili_credentials_in(&dir, creds)
}

pub fn save_bilibili_credentials_in(
    dir: &Path,
    creds: &crate::bilibili::BilibiliCredentials,
) -> Result<(), AuthError> {
    let mid = creds.mid.trim();
    if mid.is_empty() {
        return Err(AuthError::Api(
            "Bilibili credentials missing mid".to_string(),
        ));
    }
    let _lock = acquire_channel_lock(dir, &format!("{BILIBILI_PLATFORM}:{mid}"))?;
    let key = load_or_create_key(dir)?;
    let db_path = dir.join(DB_FILE_NAME);
    let mut conn = open_db_rw(&db_path)?;
    let display_name = if creds.uname.trim().is_empty() {
        mid
    } else {
        creds.uname.as_str()
    };
    save_platform_payload(
        &mut conn,
        &key,
        BILIBILI_PLATFORM,
        mid,
        display_name,
        creds,
        now_unix(),
    )
}

/// Loads decrypted Bilibili credentials for `channel_id` (`mid`) without network calls.
pub fn load_bilibili_credentials(
    channel_id: &str,
) -> Result<crate::bilibili::BilibiliCredentials, AuthError> {
    let dir = state_dir()?;
    load_bilibili_credentials_in(&dir, channel_id)
}

pub fn load_bilibili_credentials_in(
    dir: &Path,
    channel_id: &str,
) -> Result<crate::bilibili::BilibiliCredentials, AuthError> {
    let db_path = dir.join(DB_FILE_NAME);
    if !db_path.exists() {
        return Err(AuthError::ChannelNotFound(channel_id.to_string()));
    }
    let key = load_key(dir)?;
    let conn = open_db_readonly(&db_path)?;
    read_platform_payload(&conn, &key, BILIBILI_PLATFORM, channel_id)
}

/// Loads Bilibili credentials and validates/renews `access_token` + cookies if supported.
pub fn load_and_refresh_bilibili_credentials(
    channel_id: &str,
    client: &crate::bilibili::BilibiliClient,
) -> Result<crate::bilibili::BilibiliCredentials, AuthError> {
    let dir = state_dir()?;
    load_and_refresh_bilibili_credentials_in(&dir, channel_id, client)
}

pub fn load_and_refresh_bilibili_credentials_in(
    dir: &Path,
    channel_id: &str,
    client: &crate::bilibili::BilibiliClient,
) -> Result<crate::bilibili::BilibiliCredentials, AuthError> {
    let creds = load_bilibili_credentials_in(dir, channel_id)?;
    let has_refresh_pair = creds
        .access_token
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        && creds
            .refresh_token
            .as_deref()
            .is_some_and(|s| !s.is_empty());
    if !has_refresh_pair {
        return Ok(creds);
    }

    let needs_refresh = client
        .validate_tokens(&creds)
        .map_err(|e| AuthError::Api(e.to_string()))?;
    if !needs_refresh {
        return Ok(creds);
    }

    let _lock = acquire_channel_lock(dir, &format!("{BILIBILI_PLATFORM}:{channel_id}"))?;
    let latest = load_bilibili_credentials_in(dir, channel_id)?;
    let still_needs = client
        .validate_tokens(&latest)
        .map_err(|e| AuthError::Api(e.to_string()))?;
    if !still_needs {
        return Ok(latest);
    }

    let renewed = client
        .renew_tokens(&latest)
        .map_err(|e| AuthError::Api(e.to_string()))?;
    let key = load_or_create_key(dir)?;
    let mut conn = open_db_rw(&dir.join(DB_FILE_NAME))?;
    let display_name = if renewed.uname.trim().is_empty() {
        renewed.mid.as_str()
    } else {
        renewed.uname.as_str()
    };
    save_platform_payload(
        &mut conn,
        &key,
        BILIBILI_PLATFORM,
        channel_id,
        display_name,
        &renewed,
        now_unix(),
    )?;
    Ok(renewed)
}

/// Cross-process per-`mid` lock file guarding against concurrent `code: 601` rate-limit retries.
pub struct BilibiliRateLimitLock {
    lock_path: PathBuf,
    acquired: bool,
}

impl BilibiliRateLimitLock {
    pub fn for_mid(mid: &str) -> Result<Self, AuthError> {
        let dir = state_dir()?;
        Self::new_in(&dir, mid)
    }

    pub fn new_in(state_dir: &Path, mid: &str) -> Result<Self, AuthError> {
        ensure_state_dir(state_dir)?;
        let locks_dir = state_dir.join("locks");
        fs::create_dir_all(&locks_dir)?;
        let safe_mid: String = mid
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Ok(Self {
            lock_path: locks_dir.join(format!("bili-ratelimit-{safe_mid}.lock")),
            acquired: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.lock_path
    }

    pub fn is_locked(&self) -> bool {
        self.lock_path.exists() && !self.is_stale()
    }

    pub fn try_acquire(&mut self) -> Result<bool, AuthError> {
        if self.lock_path.exists() {
            if self.is_stale() {
                let _ = fs::remove_file(&self.lock_path);
            } else {
                return Ok(false);
            }
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.lock_path)
        {
            Ok(_) => {
                self.acquired = true;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(AuthError::Io(e)),
        }
    }

    pub fn release(&mut self) -> Result<(), AuthError> {
        if self.acquired && self.lock_path.exists() {
            fs::remove_file(&self.lock_path)?;
            self.acquired = false;
        }
        Ok(())
    }

    fn is_stale(&self) -> bool {
        fs::metadata(&self.lock_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|elapsed| elapsed > Duration::from_secs(RATE_LIMIT_LOCK_STALE_SECS))
    }
}

impl Drop for BilibiliRateLimitLock {
    fn drop(&mut self) {
        let _ = self.release();
    }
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
    let conn = open_db_readonly(&db_path)?;
    let mut stmt = match conn.prepare(
        "SELECT channel_id, channel_name FROM channel_tokens ORDER BY channel_name ASC, channel_id ASC",
    ) {
        Ok(s) => s,
        Err(err) if is_no_such_table(&err) => return Ok(Vec::new()),
        Err(err) => return Err(AuthError::Database(err)),
    };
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
        now_unix,
    )
}

fn access_token_with(
    dir: &Path,
    load_cfg: impl FnOnce() -> Result<OAuthClientConfig, AuthError>,
    http: &Client,
    channel_id: &str,
    now_fn: impl Fn() -> u64,
) -> Result<String, AuthError> {
    let db_path = dir.join(DB_FILE_NAME);
    if !db_path.exists() {
        return Err(AuthError::ChannelNotFound(channel_id.to_string()));
    }

    let key = load_key(dir)?;
    let ro_conn = open_db_readonly(&db_path)?;

    let (_channel_name, stored) = read_channel_token(&ro_conn, &key, channel_id)?;
    if is_token_fresh(&stored, now_fn()) {
        return Ok(stored.access_token.clone());
    }
    drop(ro_conn);

    // Serialize refresh per-channel across processes, then reread with a fresh clock.
    let _lock = acquire_channel_lock(dir, channel_id)?;
    let mut conn = open_db_rw(&db_path)?;
    let (channel_name, mut stored) = read_channel_token(&conn, &key, channel_id)?;
    if is_token_fresh(&stored, now_fn()) {
        return Ok(stored.access_token.clone());
    }

    let client_cfg = load_cfg()?;
    let refreshed = refresh_access_token(http, &client_cfg, &stored.refresh_token)?;
    if refreshed.access_token.trim().is_empty() {
        return Err(AuthError::Api(
            "token refresh returned empty access_token".to_string(),
        ));
    }

    let now_after_resp = now_fn();
    stored.access_token = refreshed.access_token.clone();
    if let Some(new_refresh) = refreshed
        .refresh_token
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        stored.refresh_token = new_refresh.to_string();
    }
    stored.expires_at = now_after_resp.saturating_add(refreshed.expires_in.unwrap_or(3600));
    if let Some(scope_str) = refreshed.scope.as_deref().filter(|s| !s.trim().is_empty()) {
        stored.scopes = scope_str.split_whitespace().map(str::to_string).collect();
    }

    save_channel_token(
        &mut conn,
        &key,
        channel_id,
        &channel_name,
        &stored,
        now_after_resp,
    )?;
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
    let row: Option<(String, Vec<u8>)> = match conn
        .query_row(
            "SELECT channel_name, encrypted_payload FROM channel_tokens WHERE channel_id = ?1",
            params![channel_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    {
        Ok(r) => r,
        Err(err) if is_no_such_table(&err) => {
            return Err(AuthError::ChannelNotFound(channel_id.to_string()));
        }
        Err(err) => return Err(AuthError::Database(err)),
    };

    let (channel_name, encrypted) =
        row.ok_or_else(|| AuthError::ChannelNotFound(channel_id.to_string()))?;
    let stored = decrypt_token(key, channel_id, &encrypted)?;
    Ok((channel_name, stored))
}

fn is_no_such_table(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(_, Some(msg)) if msg.contains("no such table")
    )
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
    // Redirect worker stderr to null so callers capturing stderr do not block for the worker lifetime.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `libc::setsid` is async-signal-safe and detaches the child into a new session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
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

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout.take(MAX_READY_LINE_BYTES as u64));
        let mut line = String::new();
        let res = reader.read_line(&mut line).map(|n| (n, line));
        let _ = tx.send(res);
    });

    let deadline = Instant::now() + ready_timeout;
    match rx.recv_timeout(ready_timeout) {
        Ok(Ok((bytes, line))) if bytes > 0 => {
            if !line.ends_with('\n') && line.len() >= MAX_READY_LINE_BYTES {
                kill_and_reap_child(&mut child);
                return Err(AuthError::Worker(
                    "worker ready line exceeded maximum size".to_string(),
                ));
            }
            let trimmed = line.trim();
            if let Ok(payload) = serde_json::from_str::<WorkerReadyPayload>(trimmed) {
                return Ok(payload.authorization_url);
            }
            if let Ok(err_payload) = serde_json::from_str::<WorkerErrorPayload>(trimmed) {
                let _ = wait_child_bounded_or_kill(
                    &mut child,
                    deadline.min(Instant::now() + Duration::from_secs(1)),
                );
                return Err(AuthError::Worker(err_payload.error));
            }
            kill_and_reap_child(&mut child);
            Err(AuthError::Worker("invalid worker ready JSON".to_string()))
        }
        Ok(Ok(_)) => {
            let status = wait_child_bounded_or_kill(&mut child, deadline);
            Err(AuthError::Worker(match status {
                Some(s) => format!("worker exited before reporting readiness (status: {s})"),
                None => "worker closed stdout before reporting readiness".to_string(),
            }))
        }
        Ok(Err(err)) => {
            kill_and_reap_child(&mut child);
            Err(AuthError::Worker(format!(
                "failed reading worker readiness: {err}"
            )))
        }
        Err(_) => {
            kill_and_reap_child(&mut child);
            Err(AuthError::Worker(
                "timed out waiting for worker readiness".to_string(),
            ))
        }
    }
}

fn wait_child_bounded_or_kill(
    child: &mut Child,
    deadline: Instant,
) -> Option<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    kill_and_reap_child(child);
                    return None;
                }
                thread::sleep(remaining.min(Duration::from_millis(20)));
            }
            Err(_) => {
                kill_and_reap_child(child);
                return None;
            }
        }
    }
}

fn kill_and_reap_child(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: Child was started in its own session/process group via setsid().
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Entry point for the detached `_auth-worker` background process.
///
/// Binds the local callback listener, prints `{"authorization_url": ...}` to
/// stdout and flushes it, then waits for the OAuth callback, stores the
/// encrypted token, responds in the browser, and returns.
pub fn login_worker(options: LoginOptions) -> Result<LoginResult, AuthError> {
    let mut ready_emitted = false;
    let res = (|| -> Result<LoginResult, AuthError> {
        let dir = state_dir()?;
        let client_cfg = load_client_config(&dir)?;
        let http = build_http_client()?;
        run_login_flow(
            &dir,
            &client_cfg,
            &http,
            options,
            |url| {
                ready_emitted = true;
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
    })();

    if let Err(ref err) = res
        && !ready_emitted
        && let Ok(json) = serde_json::to_string(&WorkerErrorPayload {
            error: err.to_string(),
        })
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{json}");
        let _ = out.flush();
    }

    res
}

fn run_login_flow(
    dir: &Path,
    client_cfg: &OAuthClientConfig,
    http: &Client,
    options: LoginOptions,
    on_ready: impl FnOnce(&str),
    select_identity: impl FnOnce(&[ChannelInfo]) -> Result<usize, AuthError>,
) -> Result<LoginResult, AuthError> {
    run_login_flow_with_clock(
        dir,
        client_cfg,
        http,
        options,
        on_ready,
        select_identity,
        now_unix,
    )
}

fn run_login_flow_with_clock(
    dir: &Path,
    client_cfg: &OAuthClientConfig,
    http: &Client,
    options: LoginOptions,
    on_ready: impl FnOnce(&str),
    select_identity: impl FnOnce(&[ChannelInfo]) -> Result<usize, AuthError>,
    now_fn: impl Fn() -> u64,
) -> Result<LoginResult, AuthError> {
    // Preflight local state dir, encryption key, and SQLite before user consent.
    ensure_state_dir(dir)?;
    let key = load_or_create_key(dir)?;
    let mut conn = open_db_rw(&dir.join(DB_FILE_NAME))?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let code_verifier = Zeroizing::new(random_urlsafe(32)?);
    let code_challenge = pkce_s256(&code_verifier);
    let state = random_urlsafe(24)?;
    let scopes = build_scopes(options.partner_scope);

    let auth_url =
        build_authorization_url(client_cfg, &redirect_uri, &scopes, &code_challenge, &state)?;

    on_ready(&auth_url);

    let (mut stream, code) = await_oauth_callback(listener, &state, options.timeout)?;

    let finish_result = (|| -> Result<LoginResult, AuthError> {
        let issued_at = now_fn();
        let token_resp =
            exchange_authorization_code(http, client_cfg, &code, &code_verifier, &redirect_uri)?;
        if token_resp.access_token.trim().is_empty() {
            return Err(AuthError::Api(
                "token response included empty access_token".to_string(),
            ));
        }
        let refresh_token = token_resp
            .refresh_token
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                AuthError::Api("token response did not include refresh_token".to_string())
            })?
            .to_string();

        let channels =
            fetch_my_channels(http, &client_cfg.youtube_api_base, &token_resp.access_token)?;
        let channel = choose_channel(channels, options.channel_id.as_deref(), select_identity)?;

        let granted_scopes: Vec<String> = token_resp
            .scope
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.split_whitespace().map(str::to_string).collect())
            .unwrap_or_else(|| scopes.clone());

        let stored = StoredToken {
            access_token: token_resp.access_token.clone(),
            refresh_token,
            expires_at: issued_at.saturating_add(token_resp.expires_in.unwrap_or(3600)),
            scopes: granted_scopes.clone(),
        };

        let _lock = acquire_channel_lock(dir, &channel.id)?;
        save_channel_token(
            &mut conn,
            &key,
            &channel.id,
            &channel.name,
            &stored,
            issued_at,
        )?;

        Ok(LoginResult {
            channel,
            scopes: granted_scopes,
        })
    })();

    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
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

enum CallbackReadError {
    OverallTimeout,
    ConnectionTimeout,
    Malformed,
}

fn set_clamped_write_timeout(stream: &TcpStream, deadline: Instant, max: Duration) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    let _ = stream.set_write_timeout(Some(remaining.min(max)));
    true
}

fn await_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<(TcpStream, String), AuthError> {
    await_oauth_callback_with_conn_timeout(
        listener,
        expected_state,
        timeout,
        Duration::from_secs(CALLBACK_CONN_TIMEOUT_SECS),
    )
}

fn await_oauth_callback_with_conn_timeout(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
    conn_timeout: Duration,
) -> Result<(TcpStream, String), AuthError> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;

    loop {
        if Instant::now() >= deadline {
            return Err(AuthError::Timeout);
        }

        match listener.accept() {
            Ok((mut stream, _addr)) => {
                let _ = stream.set_nonblocking(false);
                if !set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                    return Err(AuthError::Timeout);
                }

                let (method, target) = match read_http_callback_request(
                    &mut stream,
                    deadline,
                    conn_timeout,
                ) {
                    Ok(Some(parsed)) => parsed,
                    Ok(None) => continue,
                    Err(CallbackReadError::OverallTimeout) => return Err(AuthError::Timeout),
                    Err(CallbackReadError::ConnectionTimeout) => continue,
                    Err(CallbackReadError::Malformed) => {
                        if !set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                            return Err(AuthError::Timeout);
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
                    if !set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                        return Err(AuthError::Timeout);
                    }
                    let _ = write_http_response(
                        &mut stream,
                        "405 Method Not Allowed",
                        "<html><body><h1>Method Not Allowed</h1></body></html>",
                    );
                    continue;
                }

                if !is_origin_form_target(&target) {
                    if !set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                        return Err(AuthError::Timeout);
                    }
                    let _ = write_http_response(
                        &mut stream,
                        "400 Bad Request",
                        "<html><body><h1>Invalid request target</h1></body></html>",
                    );
                    continue;
                }

                let parsed = match Url::parse(&format!("http://127.0.0.1{target}")) {
                    Ok(u) => u,
                    Err(_) => {
                        if !set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                            return Err(AuthError::Timeout);
                        }
                        let _ = write_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "<html><body><h1>Invalid callback URL</h1></body></html>",
                        );
                        continue;
                    }
                };

                if parsed.path() != "/callback" {
                    if !set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                        return Err(AuthError::Timeout);
                    }
                    let _ = write_http_response(&mut stream, "404 Not Found", "Not Found");
                    continue;
                }

                let params: HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();

                if params.get("state").map(String::as_str) != Some(expected_state) {
                    if set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                        let _ = write_http_response(
                            &mut stream,
                            "400 Bad Request",
                            "<html><body><h1>Invalid OAuth state</h1></body></html>",
                        );
                    }
                    return Err(AuthError::StateMismatch);
                }
                if let Some(err) = params.get("error") {
                    if set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                        let _ = write_http_response(
                            &mut stream,
                            "400 Bad Request",
                            &format!(
                                "<html><body><h1>Authorization denied</h1><p>{}</p></body></html>",
                                html_escape(err)
                            ),
                        );
                    }
                    return Err(AuthError::OAuthDenied(err.clone()));
                }
                let code = params
                    .get("code")
                    .filter(|c| !c.trim().is_empty())
                    .cloned()
                    .ok_or_else(|| {
                        if set_clamped_write_timeout(&stream, deadline, conn_timeout) {
                            let _ = write_http_response(
                                &mut stream,
                                "400 Bad Request",
                                "<html><body><h1>Missing authorization code</h1></body></html>",
                            );
                        }
                        AuthError::Api("callback missing authorization code".to_string())
                    })?;

                // Listener is dropped here upon return, immediately releasing the ephemeral port.
                return Ok((stream, code));
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(AuthError::Timeout);
                }
                thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            Err(err) => return Err(AuthError::Io(err)),
        }
    }
}

fn is_origin_form_target(target: &str) -> bool {
    target.starts_with('/') && !target.starts_with("//")
}

fn read_http_callback_request(
    stream: &mut TcpStream,
    overall_deadline: Instant,
    conn_timeout: Duration,
) -> Result<Option<(String, String)>, CallbackReadError> {
    let now = Instant::now();
    if now >= overall_deadline {
        return Err(CallbackReadError::OverallTimeout);
    }
    let conn_deadline = (now + conn_timeout).min(overall_deadline);
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];

    loop {
        let now = Instant::now();
        if now >= overall_deadline {
            return Err(CallbackReadError::OverallTimeout);
        }
        let remaining = conn_deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return Err(CallbackReadError::ConnectionTimeout);
        }
        let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_millis(250))));

        match stream.read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return Ok(None);
                }
                break;
            }
            Ok(n) => {
                if buf.len() + n > MAX_HTTP_REQUEST_BYTES {
                    return Err(CallbackReadError::Malformed);
                }
                buf.extend_from_slice(&chunk[..n]);
                if has_http_header_terminator(&buf) {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err)
                if err.kind() == std::io::ErrorKind::TimedOut
                    || err.kind() == std::io::ErrorKind::WouldBlock =>
            {
                let now = Instant::now();
                if now >= overall_deadline {
                    return Err(CallbackReadError::OverallTimeout);
                }
                if now >= conn_deadline {
                    return Err(CallbackReadError::ConnectionTimeout);
                }
            }
            Err(_) => return Err(CallbackReadError::Malformed),
        }
    }

    let text = std::str::from_utf8(&buf).map_err(|_| CallbackReadError::Malformed)?;
    let request_line = text.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(CallbackReadError::Malformed)?
        .to_string();
    let target = parts
        .next()
        .ok_or(CallbackReadError::Malformed)?
        .to_string();
    Ok(Some((method, target)))
}

fn has_http_header_terminator(buf: &[u8]) -> bool {
    buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n")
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
    let raw_str =
        Zeroizing::new(fs::read_to_string(path).map_err(|e| {
            AuthError::ClientConfig(format!("cannot read {}: {e}", path.display()))
        })?);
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
        youtube_api_base: fields
            .youtube_api_base
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_YOUTUBE_API_BASE.to_string()),
    })
}

fn ensure_state_dir(dir: &Path) -> Result<(), AuthError> {
    let dir = normalize_dir_path(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        fs::create_dir_all(&dir)?;
        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&dir)
            .map_err(|err| {
                if err.raw_os_error() == Some(libc::ELOOP)
                    || err.raw_os_error() == Some(libc::ENOTDIR)
                {
                    AuthError::InsecureKeyPermissions(dir.clone())
                } else {
                    AuthError::Io(err)
                }
            })?;
        let meta = dir_file.metadata()?;
        if !meta.file_type().is_dir() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(AuthError::InsecureKeyPermissions(dir));
        }
        dir_file.set_permissions(fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[cfg(windows)]
    {
        windows_sec::ensure_owner_only_dir(&dir)
    }

    #[cfg(not(any(unix, windows)))]
    {
        fs::create_dir_all(&dir)?;
        Ok(())
    }
}

fn load_key(dir: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>, AuthError> {
    let key_path = dir.join(KEY_FILE_NAME);
    read_verified_key_file(&key_path)
}

fn load_or_create_key(dir: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>, AuthError> {
    ensure_state_dir(dir)?;
    let key_path = dir.join(KEY_FILE_NAME);
    if !key_path.exists() {
        let mut key = Zeroizing::new([0u8; KEY_LEN]);
        SystemRandom::new()
            .fill(&mut *key)
            .map_err(|_| AuthError::Crypto("failed to generate random key".to_string()))?;

        match publish_key_atomically(dir, &key_path, &key) {
            Ok(()) => return Ok(key),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(AuthError::Io(err)),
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
        let mut file = create_restricted_temp_key_file(&tmp_path)?;
        file.write_all(key)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        drop(file);
        fs::hard_link(&tmp_path, key_path)?;
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_path);
    write_res
}

fn create_restricted_temp_key_file(tmp_path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp_path)
    }

    #[cfg(windows)]
    {
        windows_sec::create_owner_only_file(tmp_path)
    }

    #[cfg(not(any(unix, windows)))]
    {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp_path)
    }
}

fn read_verified_key_file(key_path: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>, AuthError> {
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(key_path)
            .map_err(|err| {
                if err.raw_os_error() == Some(libc::ELOOP) {
                    AuthError::InsecureKeyPermissions(key_path.to_path_buf())
                } else {
                    AuthError::Io(err)
                }
            })?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || (meta.permissions().mode() & 0o077 != 0)
        {
            return Err(AuthError::InsecureKeyPermissions(key_path.to_path_buf()));
        }
        file
    };

    #[cfg(windows)]
    let mut file = windows_sec::open_verified_owner_only_file(key_path)?;

    #[cfg(not(any(unix, windows)))]
    let mut file = OpenOptions::new().read(true).open(key_path)?;

    let mut buf = Zeroizing::new([0u8; KEY_LEN + 1]);
    let mut total = 0usize;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(AuthError::Io(err)),
        }
    }

    if total != KEY_LEN {
        return Err(AuthError::Crypto(format!(
            "invalid key length in {}: expected {KEY_LEN} bytes, got {total}",
            key_path.display()
        )));
    }

    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    key.copy_from_slice(&buf[..KEY_LEN]);
    Ok(key)
}

#[cfg(windows)]
mod windows_sec {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, SE_FILE_OBJECT, SetEntriesInAclW,
        SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
        GetLengthSid, GetSecurityDescriptorControl, GetTokenInformation,
        InitializeSecurityDescriptor, NO_INHERITANCE, OBJECT_INHERIT_ACE,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
        SECURITY_DESCRIPTOR_CONTROL, SetSecurityDescriptorControl, SetSecurityDescriptorDacl,
        SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        OPEN_EXISTING, READ_CONTROL, WRITE_DAC,
    };
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

    struct WinHandle(HANDLE);
    impl Drop for WinHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalAllocGuard(*mut core::ffi::c_void);
    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn to_wide(path: &Path) -> Vec<u16> {
        OsStr::new(path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn current_user_sid() -> Result<Vec<u32>, AuthError> {
        let mut token: HANDLE = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        let _token_guard = WinHandle(token);

        let mut needed: u32 = 0;
        unsafe {
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
            return Err(AuthError::StateDir(
                "truncated Windows token user buffer".to_string(),
            ));
        }

        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }

        let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
        let sid_len = unsafe { GetLengthSid(token_user.User.Sid) };
        if sid_len == 0 {
            return Err(AuthError::StateDir("invalid Windows user SID".to_string()));
        }
        let sid_words = (sid_len as usize).div_ceil(std::mem::size_of::<u32>());
        let mut sid = vec![0u32; sid_words];
        unsafe {
            std::ptr::copy_nonoverlapping(
                token_user.User.Sid.cast::<u8>(),
                sid.as_mut_ptr().cast::<u8>(),
                sid_len as usize,
            );
        }
        Ok(sid)
    }

    fn build_owner_only_acl(
        user_sid: PSID,
        is_dir: bool,
    ) -> Result<(*mut ACL, LocalAllocGuard), AuthError> {
        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: if is_dir {
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
            } else {
                NO_INHERITANCE
            },
            Trustee: TRUSTEE_W {
                pMultipleTrustee: null_mut(),
                MultipleTrusteeOperation: 0,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: user_sid.cast(),
            },
        };

        let mut acl: *mut ACL = null_mut();
        let rc = unsafe { SetEntriesInAclW(1, &ea, null(), &mut acl) };
        if rc != 0 {
            return Err(AuthError::Io(std::io::Error::from_raw_os_error(rc as i32)));
        }
        Ok((acl, LocalAllocGuard(acl.cast())))
    }

    fn with_owner_only_sa<T>(
        is_dir: bool,
        f: impl FnOnce(&mut SECURITY_ATTRIBUTES, *const ACL, PSID) -> T,
    ) -> Result<T, AuthError> {
        let mut sid = current_user_sid()?;
        let user_sid: PSID = sid.as_mut_ptr().cast();
        let (acl, _acl_guard) = build_owner_only_acl(user_sid, is_dir)?;

        let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let sd_ptr: PSECURITY_DESCRIPTOR = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        if unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) } == 0 {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        if unsafe { SetSecurityDescriptorOwner(sd_ptr, user_sid, 0) } == 0 {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        if unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl, 0) } == 0 {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        if unsafe { SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) }
            == 0
        {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }

        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        };
        Ok(f(&mut sa, acl, user_sid))
    }

    pub fn create_owner_only_file(path: &Path) -> std::io::Result<File> {
        let wide = to_wide(path);
        with_owner_only_sa(false, |sa, acl, _user_sid| {
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    FILE_ALL_ACCESS,
                    0,
                    sa,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                    null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error());
            }
            let file = unsafe { File::from_raw_handle(handle as RawHandle) };
            let rc = unsafe {
                SetSecurityInfo(
                    file.as_raw_handle() as HANDLE,
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    acl,
                    null(),
                )
            };
            if rc != 0 {
                return Err(std::io::Error::from_raw_os_error(rc as i32));
            }
            Ok(file)
        })
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?
    }

    pub fn ensure_owner_only_dir(dir: &Path) -> Result<(), AuthError> {
        let dir = normalize_dir_path(dir);
        if let Some(parent) = dir.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let wide = to_wide(&dir);
        with_owner_only_sa(true, |sa, acl, user_sid| {
            if unsafe { CreateDirectoryW(wide.as_ptr(), sa) } == 0 {
                let err = unsafe { GetLastError() };
                if err != ERROR_ALREADY_EXISTS {
                    return Err(AuthError::Io(std::io::Error::from_raw_os_error(err as i32)));
                }
            }

            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    READ_CONTROL | WRITE_DAC,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(AuthError::Io(std::io::Error::last_os_error()));
            }
            let _guard = WinHandle(handle);
            verify_handle_type_and_owner(handle, &dir, true, user_sid)?;

            let rc = unsafe {
                SetSecurityInfo(
                    handle,
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    acl,
                    null(),
                )
            };
            if rc != 0 {
                return Err(AuthError::Io(std::io::Error::from_raw_os_error(rc as i32)));
            }
            verify_handle_security(handle, &dir, true)
        })?
    }

    pub fn open_verified_owner_only_file(path: &Path) -> Result<File, AuthError> {
        let wide = to_wide(path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ | READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_handle(handle as RawHandle) };
        verify_handle_security(file.as_raw_handle() as HANDLE, path, false)?;
        Ok(file)
    }

    fn verify_handle_type_and_owner(
        handle: HANDLE,
        path: &Path,
        expect_dir: bool,
        expected_owner_sid: PSID,
    ) -> Result<(), AuthError> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
        }
        let is_dir = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
        if is_dir != expect_dir {
            return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
        }

        let mut owner_sid: PSID = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner_sid,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(AuthError::Io(std::io::Error::from_raw_os_error(rc as i32)));
        }
        let _sd_guard = LocalAllocGuard(sd);

        if owner_sid.is_null() || unsafe { EqualSid(owner_sid, expected_owner_sid) } == 0 {
            return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
        }

        Ok(())
    }

    fn verify_handle_security(
        handle: HANDLE,
        path: &Path,
        expect_dir: bool,
    ) -> Result<(), AuthError> {
        let mut user_sid = current_user_sid()?;
        let expected_sid: PSID = user_sid.as_mut_ptr().cast();
        verify_handle_type_and_owner(handle, path, expect_dir, expected_sid)?;

        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(AuthError::Io(std::io::Error::from_raw_os_error(rc as i32)));
        }
        let _sd_guard = LocalAllocGuard(sd);

        let mut control: SECURITY_DESCRIPTOR_CONTROL = 0;
        let mut rev: u32 = 0;
        if unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut rev) } == 0 {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        if (control & SE_DACL_PROTECTED) == 0 || dacl.is_null() {
            return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
        }

        let mut acl_info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe {
            GetAclInformation(
                dacl,
                (&mut acl_info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(AuthError::Io(std::io::Error::last_os_error()));
        }
        if acl_info.AceCount == 0 {
            return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
        }

        for i in 0..acl_info.AceCount {
            let mut ace_ptr: *mut core::ffi::c_void = null_mut();
            if unsafe { GetAce(dacl, i, &mut ace_ptr) } == 0 {
                return Err(AuthError::Io(std::io::Error::last_os_error()));
            }
            let header = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
            if header.AceType != ACCESS_ALLOWED_ACE_TYPE as u8 {
                return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
            }
            let allowed = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
            let ace_sid: PSID = (&allowed.SidStart as *const u32).cast_mut().cast();
            if unsafe { EqualSid(ace_sid, expected_sid) } == 0 {
                return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
            }
        }

        Ok(())
    }
}

struct ChannelLock {
    file: File,
}

impl Drop for ChannelLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn acquire_channel_lock(dir: &Path, channel_id: &str) -> Result<ChannelLock, AuthError> {
    ensure_state_dir(dir)?;
    let hash = digest(&SHA256, channel_id.as_bytes());
    let suffix = URL_SAFE_NO_PAD.encode(&hash.as_ref()[..12]);
    let lock_path = dir.join(format!("channel-{suffix}.lock"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    file.lock()?;
    Ok(ChannelLock { file })
}

fn open_db_readonly(db_path: &Path) -> Result<Connection, AuthError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
    Ok(conn)
}

fn open_db_rw(db_path: &Path) -> Result<Connection, AuthError> {
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS channel_tokens (
            channel_id TEXT PRIMARY KEY,
            channel_name TEXT NOT NULL,
            encrypted_payload BLOB NOT NULL,
            updated_at INTEGER NOT NULL
        );
         CREATE TABLE IF NOT EXISTS platform_channel_tokens (
            platform TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            channel_name TEXT NOT NULL,
            encrypted_payload BLOB NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (platform, channel_id)
        );",
    )?;
    Ok(conn)
}

fn save_platform_payload<T: Serialize>(
    conn: &mut Connection,
    key: &[u8; KEY_LEN],
    platform: &str,
    channel_id: &str,
    channel_name: &str,
    payload_value: &T,
    now: u64,
) -> Result<(), AuthError> {
    let aad = format!("{platform}:{channel_id}");
    let encrypted = encrypt_serializable(key, &aad, payload_value)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO platform_channel_tokens (platform, channel_id, channel_name, encrypted_payload, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(platform, channel_id) DO UPDATE SET
            channel_name = excluded.channel_name,
            encrypted_payload = excluded.encrypted_payload,
            updated_at = excluded.updated_at",
        params![platform, channel_id, channel_name, encrypted, now as i64],
    )?;
    tx.commit()?;
    Ok(())
}

fn read_platform_payload<T: for<'de> Deserialize<'de>>(
    conn: &Connection,
    key: &[u8; KEY_LEN],
    platform: &str,
    channel_id: &str,
) -> Result<T, AuthError> {
    let row: Option<Vec<u8>> = match conn
        .query_row(
            "SELECT encrypted_payload FROM platform_channel_tokens WHERE platform = ?1 AND channel_id = ?2",
            params![platform, channel_id],
            |r| r.get(0),
        )
        .optional()
    {
        Ok(r) => r,
        Err(err) if is_no_such_table(&err) => {
            return Err(AuthError::ChannelNotFound(channel_id.to_string()));
        }
        Err(err) => return Err(AuthError::Database(err)),
    };
    let encrypted = row.ok_or_else(|| AuthError::ChannelNotFound(channel_id.to_string()))?;
    let aad = format!("{platform}:{channel_id}");
    decrypt_serializable(key, &aad, &encrypted)
}

fn save_channel_token(
    conn: &mut Connection,
    key: &[u8; KEY_LEN],
    channel_id: &str,
    channel_name: &str,
    token: &StoredToken,
    now: u64,
) -> Result<(), AuthError> {
    let encrypted = encrypt_token(key, channel_id, token)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO channel_tokens (channel_id, channel_name, encrypted_payload, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(channel_id) DO UPDATE SET
            channel_name = excluded.channel_name,
            encrypted_payload = excluded.encrypted_payload,
            updated_at = excluded.updated_at",
        params![channel_id, channel_name, encrypted, now as i64],
    )?;
    tx.commit()?;
    Ok(())
}

fn encrypt_token(
    key_bytes: &[u8; KEY_LEN],
    channel_id: &str,
    token: &StoredToken,
) -> Result<Vec<u8>, AuthError> {
    encrypt_serializable(key_bytes, channel_id, token)
}

fn encrypt_serializable<T: Serialize>(
    key_bytes: &[u8; KEY_LEN],
    aad: &str,
    value: &T,
) -> Result<Vec<u8>, AuthError> {
    let mut plaintext = Zeroizing::new(
        serde_json::to_vec(value)
            .map_err(|e| AuthError::Crypto(format!("serialize token: {e}")))?,
    );

    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| AuthError::Crypto("failed to generate nonce".to_string()))?;

    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| AuthError::Crypto("invalid AES-256-GCM key".to_string()))?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);

    key.seal_in_place_append_tag(nonce, Aad::from(aad.as_bytes()), &mut *plaintext)
        .map_err(|_| AuthError::Crypto("encryption failed".to_string()))?;

    let mut payload = Vec::with_capacity(NONCE_LEN + plaintext.len());
    payload.extend_from_slice(&nonce_bytes);
    payload.extend_from_slice(&plaintext);
    Ok(payload)
}

fn decrypt_token(
    key_bytes: &[u8; KEY_LEN],
    channel_id: &str,
    payload: &[u8],
) -> Result<StoredToken, AuthError> {
    decrypt_serializable(key_bytes, channel_id, payload)
}

fn decrypt_serializable<T: for<'de> Deserialize<'de>>(
    key_bytes: &[u8; KEY_LEN],
    aad: &str,
    payload: &[u8],
) -> Result<T, AuthError> {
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

    let mut buf = Zeroizing::new(ciphertext.to_vec());
    let plaintext = key
        .open_in_place(nonce, Aad::from(aad.as_bytes()), &mut buf)
        .map_err(|_| AuthError::Crypto("decryption failed".to_string()))?;
    serde_json::from_slice(plaintext)
        .map_err(|e| AuthError::Crypto(format!("deserialize token: {e}")))
}

fn random_urlsafe(num_bytes: usize) -> Result<String, AuthError> {
    let mut bytes = Zeroizing::new(vec![0u8; num_bytes]);
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| AuthError::Crypto("random generation failed".to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(&*bytes))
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
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("spout-auth-test-{name}-{nanos}"));
        ensure_state_dir(&dir).unwrap();
        dir
    }

    fn spawn_mock_oauth_server(
        expected_code_verifier: Arc<Mutex<Option<String>>>,
        token_calls: Arc<AtomicUsize>,
        pages: Vec<String>,
        max_requests: usize,
        empty_refresh_scope: bool,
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
                        r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":3600,"scope":"https://www.googleapis.com/auth/youtube.upload"}"#.to_string()
                    } else {
                        thread::sleep(Duration::from_millis(40));
                        if empty_refresh_scope {
                            r#"{"access_token":"access-refreshed","expires_in":3600,"scope":"   "}"#
                                .to_string()
                        } else {
                            r#"{"access_token":"access-refreshed","expires_in":3600}"#.to_string()
                        }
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
        unsafe { env::set_var("SPOUT_HOME", format!("{custom}/")) };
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
    fn encrypted_storage_and_read_key_enforce_exact_size_and_security() {
        let dir = temp_dir("crypto");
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

        let mut conn = open_db_rw(&dir.join(DB_FILE_NAME)).unwrap();
        let token = StoredToken {
            access_token: "secret-access-token".to_string(),
            refresh_token: "secret-refresh-token".to_string(),
            expires_at: 9999999999,
            scopes: vec![SCOPE_UPLOAD.to_string()],
        };
        assert!(!format!("{token:?}").contains("secret-access-token"));
        save_channel_token(&mut conn, &key, "UC123", "My Channel", &token, 1000).unwrap();

        let assert_no_plaintext = |path: &Path| {
            if let Ok(raw) = fs::read(path) {
                assert!(!raw.windows(19).any(|w| w == b"secret-access-token"));
                assert!(!raw.windows(20).any(|w| w == b"secret-refresh-token"));
            }
        };
        assert_no_plaintext(&dir.join(DB_FILE_NAME));
        assert_no_plaintext(&dir.join(format!("{DB_FILE_NAME}-wal")));

        // Valid cached token must be readable without client JSON and without write-opening DB.
        let tok = access_token_with(
            &dir,
            || Err(AuthError::ClientConfig("missing client file".to_string())),
            &build_http_client().unwrap(),
            "UC123",
            || 1000,
        )
        .unwrap();
        assert_eq!(tok, "secret-access-token");

        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        drop(conn);
        let raw_db = fs::read(dir.join(DB_FILE_NAME)).unwrap();
        assert!(raw_db.windows(10).any(|w| w == b"My Channel"));
        assert_no_plaintext(&dir.join(DB_FILE_NAME));
        assert_no_plaintext(&dir.join(format!("{DB_FILE_NAME}-wal")));

        // Key file with extra byte must be rejected cleanly.
        let bad_dir = temp_dir("bad-key-len");
        let bad_key = bad_dir.join(KEY_FILE_NAME);
        let mut bad_file = create_restricted_temp_key_file(&bad_key).unwrap();
        bad_file.write_all(&[9u8; KEY_LEN + 1]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            bad_file
                .set_permissions(fs::Permissions::from_mode(0o600))
                .unwrap();
        }
        drop(bad_file);
        assert!(matches!(load_key(&bad_dir), Err(AuthError::Crypto(_))));
        let _ = fs::remove_dir_all(&bad_dir);

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let link_dir = temp_dir("crypto-symlink");
            let real_dir = link_dir.join("real-state");
            fs::create_dir_all(&real_dir).unwrap();
            let dir_symlink = link_dir.join("state-link");
            symlink(&real_dir, &dir_symlink).unwrap();
            assert!(matches!(
                ensure_state_dir(&PathBuf::from(format!("{}/", dir_symlink.display()))),
                Err(AuthError::InsecureKeyPermissions(_))
            ));
            assert!(matches!(
                ensure_state_dir(&dir_symlink.join(".")),
                Err(AuthError::InsecureKeyPermissions(_))
            ));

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
    fn login_foreground_paginates_verifies_pkce_and_preserves_scopes_on_refresh() {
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
            true,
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

                    // Non-origin-form target must be rejected while listener stays alive.
                    let mut raw = TcpStream::connect(addr).unwrap();
                    let _ = raw.write_all(
                        b"GET http://evil.example/callback?code=x&state=y HTTP/1.1\r\nHost: localhost\r\n\r\n",
                    );
                    let mut resp_buf = [0u8; 256];
                    let n = raw.read(&mut resp_buf).unwrap_or(0);
                    assert!(String::from_utf8_lossy(&resp_buf[..n]).contains("400 Bad Request"));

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

        // Concurrent expired refresh must serialize, reread with fresh clock, and preserve scopes.
        let clock = Arc::new(AtomicU64::new(now_unix() + 4000));
        let dir1 = dir.clone();
        let dir2 = dir.clone();
        let cfg1 = client_cfg.clone();
        let cfg2 = client_cfg.clone();
        let c1 = Arc::clone(&clock);
        let c2 = Arc::clone(&clock);
        let h1 = thread::spawn(move || {
            let c = build_http_client().unwrap();
            access_token_with(
                &dir1,
                || Ok(cfg1),
                &c,
                "UC_B",
                move || c1.fetch_add(1, Ordering::SeqCst),
            )
            .unwrap()
        });
        let h2 = thread::spawn(move || {
            let c = build_http_client().unwrap();
            access_token_with(
                &dir2,
                || Ok(cfg2),
                &c,
                "UC_B",
                move || c2.fetch_add(1, Ordering::SeqCst),
            )
            .unwrap()
        });
        assert_eq!(h1.join().unwrap(), "access-refreshed");
        assert_eq!(h2.join().unwrap(), "access-refreshed");
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);

        let key = load_key(&dir).unwrap();
        let conn = open_db_readonly(&dir.join(DB_FILE_NAME)).unwrap();
        let (_, stored) = read_channel_token(&conn, &key, "UC_B").unwrap();
        assert_eq!(stored.scopes, vec![SCOPE_UPLOAD.to_string()]);

        drop(server_handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn callback_enforces_deadline_on_trickled_input_and_rejects_empty_code() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // Trickled partial request must still respect the absolute deadline.
        let trickler = thread::spawn(move || {
            if let Ok(mut stream) = TcpStream::connect(format!("127.0.0.1:{port}")) {
                for b in b"GET /callback?code=abc" {
                    if stream.write_all(&[*b]).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(30));
                }
            }
        });
        let start = Instant::now();
        let timeout_err =
            await_oauth_callback(listener, "expected-state", Duration::from_millis(120));
        assert!(matches!(timeout_err, Err(AuthError::Timeout)));
        assert!(start.elapsed() < Duration::from_millis(700));
        let _ = trickler.join();

        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        thread::spawn(move || {
            let _ = Client::new()
                .get(format!(
                    "http://127.0.0.1:{port2}/callback?code=&state=expected-state"
                ))
                .send();
        });
        let empty_err = await_oauth_callback(listener2, "expected-state", Duration::from_secs(2));
        assert!(matches!(empty_err, Err(AuthError::Api(_))));
    }

    #[test]
    fn login_flow_samples_issued_at_before_interactive_selection() {
        let dir = temp_dir("login-clock");
        let captured_verifier = Arc::new(Mutex::new(None));
        let token_calls = Arc::new(AtomicUsize::new(0));
        let pages = vec![
            r#"{"items":[{"id":"UC_1","snippet":{"title":"One"}},{"id":"UC_2","snippet":{"title":"Two"}}]}"#
                .to_string(),
        ];
        let (base_url, server_handle) =
            spawn_mock_oauth_server(captured_verifier, token_calls, pages, 3, false);

        let client_cfg = OAuthClientConfig {
            client_id: "test-client".to_string(),
            client_secret: Some("test-secret".to_string()),
            auth_uri: format!("{base_url}/auth"),
            token_uri: format!("{base_url}/token"),
            youtube_api_base: format!("{base_url}/youtube/v3"),
        };
        let http = build_http_client().unwrap();
        let clock = Arc::new(AtomicU64::new(1000));
        let select_clock = Arc::clone(&clock);

        let result = run_login_flow_with_clock(
            &dir,
            &client_cfg,
            &http,
            LoginOptions {
                partner_scope: false,
                timeout: Duration::from_secs(5),
                channel_id: None,
            },
            move |auth_url| {
                let parsed = Url::parse(auth_url).unwrap();
                let params: HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                let redirect_uri = params["redirect_uri"].clone();
                let state = params["state"].clone();
                thread::spawn(move || {
                    let _ = Client::new()
                        .get(format!("{redirect_uri}?code=c&state={state}"))
                        .send();
                });
            },
            move |_channels| {
                select_clock.store(6000, Ordering::SeqCst);
                Ok(0)
            },
            move || clock.load(Ordering::SeqCst),
        )
        .unwrap();

        assert_eq!(result.channel.id, "UC_1");
        let key = load_key(&dir).unwrap();
        let conn = open_db_readonly(&dir.join(DB_FILE_NAME)).unwrap();
        let (_, stored) = read_channel_token(&conn, &key, "UC_1").unwrap();
        assert_eq!(stored.expires_at, 1000 + 3600);

        drop(server_handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn callback_drops_idle_connection_without_starving_valid_callback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let _idle = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            Client::new()
                .get(format!(
                    "http://127.0.0.1:{port}/callback?code=ok&state=expected-state"
                ))
                .send()
                .unwrap()
                .status()
        });

        let start = Instant::now();
        let (mut stream, code) = await_oauth_callback_with_conn_timeout(
            listener,
            "expected-state",
            Duration::from_secs(3),
            Duration::from_millis(120),
        )
        .unwrap();
        assert_eq!(code, "ok");
        assert!(start.elapsed() < Duration::from_millis(1500));
        write_http_response(&mut stream, "200 OK", "ok").unwrap();
        drop(stream);
        assert_eq!(sender.join().unwrap(), 200);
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
    fn detached_worker_ready_timeout_kills_and_reaps_cross_platform() {
        #[cfg(unix)]
        let cmd = {
            let mut c = Command::new("sleep");
            c.arg("10");
            c
        };
        #[cfg(windows)]
        let cmd = {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 10"]);
            c
        };
        let start = Instant::now();
        let err = spawn_detached_and_wait_ready(cmd, Duration::from_millis(150)).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(
            err.to_string()
                .contains("timed out waiting for worker readiness")
        );
    }

    // The real auth login subprocess is exercised on every platform in tests/runtime.rs.
    #[cfg(unix)]
    #[test]
    fn spawn_detached_returns_ready_url_without_leaking_stderr_and_handles_errors() {
        let dir = temp_dir("detached-stderr");
        let stop_file = dir.join("stop-worker");
        let exe = env::current_exe().unwrap();

        let start = Instant::now();
        let output = Command::new(&exe)
            .args([
                "--exact",
                "auth::tests::detached_parent_no_stderr_hang_helper",
                "--ignored",
                "--nocapture",
            ])
            .env("SPOUT_TEST_STOP_FILE", &stop_file)
            .output()
            .unwrap();
        let elapsed = start.elapsed();
        let _ = fs::write(&stop_file, b"stop");

        assert!(
            output.status.success(),
            "helper failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "Command::output() blocked on inherited stderr ({elapsed:?})"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("READY_URL=http://127.0.0.1:1/auth?state=s"));

        // Pre-ready error payload must surface cleanly.
        {
            let mut err_cmd = Command::new("sh");
            err_cmd
                .arg("-c")
                .arg(r#"printf '{"error":"missing youtube-client.json"}\n'"#);
            let err = spawn_detached_and_wait_ready(err_cmd, Duration::from_secs(2)).unwrap_err();
            assert!(err.to_string().contains("missing youtube-client.json"));

            // Child closing stdout without exiting must be bounded and killed cleanly.
            let mut eof_cmd = Command::new("sh");
            eof_cmd.arg("-c").arg("exec 1>&-; sleep 10");
            let eof_start = Instant::now();
            let eof_err =
                spawn_detached_and_wait_ready(eof_cmd, Duration::from_millis(150)).unwrap_err();
            assert!(eof_start.elapsed() < Duration::from_millis(1500));
            assert!(eof_err.to_string().contains("before reporting readiness"));
        }

        thread::sleep(Duration::from_millis(100));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detached_worker_roundtrip_persists_channel_via_mock_server() {
        let dir = temp_dir("detached-worker");
        let client_file = dir.join(CLIENT_FILE_NAME);
        let captured_verifier = Arc::new(Mutex::new(None));
        let token_calls = Arc::new(AtomicUsize::new(0));
        let (base_url, server_handle) = spawn_mock_oauth_server(
            captured_verifier,
            token_calls,
            vec![r#"{"items":[{"id":"UC_DETACHED","snippet":{"title":"Detached"}}]}"#.to_string()],
            4,
            false,
        );
        fs::write(
            &client_file,
            format!(
                r#"{{"client_id":"cid","auth_uri":"{base_url}/auth","token_uri":"{base_url}/token","youtube_api_base":"{base_url}/youtube/v3"}}"#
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
            .stderr(Stdio::inherit())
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

        let parsed = Url::parse(&url).unwrap();
        let params: HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let resp = Client::new()
            .get(format!(
                "{}?code=detached-code&state={}",
                params["redirect_uri"], params["state"]
            ))
            .send()
            .unwrap();
        assert_eq!(resp.status(), 200);

        let status = child.wait().unwrap();
        assert!(status.success());

        let channels = list_channels_in(&dir).unwrap();
        assert_eq!(
            channels,
            vec![ChannelInfo {
                id: "UC_DETACHED".to_string(),
                name: "Detached".to_string(),
            }]
        );

        drop(server_handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn detached_worker_test_helper() {
        login_worker(LoginOptions {
            partner_scope: false,
            timeout: Duration::from_secs(5),
            channel_id: None,
        })
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore]
    fn detached_parent_no_stderr_hang_helper() {
        let stop_file = env::var("SPOUT_TEST_STOP_FILE").unwrap();
        let cmd = {
            let mut c = Command::new("sh");
            c.arg("-c").arg(
                r#"printf '{"authorization_url":"http://127.0.0.1:1/auth?state=s"}\n'; echo "worker stderr noise" >&2; i=0; while [ $i -lt 100 ] && [ ! -f "$SPOUT_TEST_STOP_FILE" ]; do sleep 0.05; i=$((i+1)); done"#,
            );
            c.env("SPOUT_TEST_STOP_FILE", &stop_file);
            c
        };
        let url = spawn_detached_and_wait_ready(cmd, Duration::from_secs(3)).unwrap();
        println!("READY_URL={url}");
    }

    #[test]
    fn bilibili_credentials_encrypt_list_and_refresh() {
        use crate::bilibili::{BiliCookie, BilibiliClient, BilibiliCredentials};

        let dir = env::temp_dir().join(format!(
            "spout-bili-auth-{}",
            random_urlsafe(8).unwrap()
        ));
        let creds = BilibiliCredentials {
            mid: "777888".into(),
            uname: "BiliTester".into(),
            cookies: vec![
                BiliCookie {
                    name: "SESSDATA".into(),
                    value: "old-sess".into(),
                    domain: None,
                    expires: None,
                },
                BiliCookie {
                    name: "bili_jct".into(),
                    value: "old-csrf".into(),
                    domain: None,
                    expires: None,
                },
            ],
            access_token: Some("old-acc".into()),
            refresh_token: Some("old-ref".into()),
            platform: Some("BiliTV".into()),
            expires_at: Some(9999999999),
        };
        save_bilibili_credentials_in(&dir, &creds).unwrap();
        assert_eq!(
            list_bilibili_channels_in(&dir).unwrap(),
            vec![ChannelInfo {
                id: "777888".into(),
                name: "BiliTester".into()
            }]
        );
        // YouTube channel list remains completely isolated
        assert!(list_channels_in(&dir).unwrap().is_empty());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let replies = [
                r#"{"code":0,"data":{"refresh":true}}"#,
                r#"{"code":0,"data":{"refresh":true}}"#,
                r#"{
                    "code":0,
                    "data":{
                        "token_info":{"mid":777888,"access_token":"new-acc","refresh_token":"new-ref","expires_in":7200},
                        "cookie_info":{"cookies":[{"name":"SESSDATA","value":"new-sess"},{"name":"bili_jct","value":"new-csrf"}]}
                    }
                }"#,
            ];
            for body in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let client = BilibiliClient::with_base_urls(None, &base_url, &base_url, &base_url).unwrap();
        let refreshed = load_and_refresh_bilibili_credentials_in(&dir, "777888", &client).unwrap();
        handle.join().unwrap();

        assert_eq!(refreshed.access_token.as_deref(), Some("new-acc"));
        assert_eq!(refreshed.csrf().unwrap(), "new-csrf");
        let reloaded = load_bilibili_credentials_in(&dir, "777888").unwrap();
        assert_eq!(reloaded.access_token.as_deref(), Some("new-acc"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bilibili_rate_limit_lock_enforces_mutual_exclusion_and_cleans_up() {
        let dir = env::temp_dir().join(format!(
            "spout-bili-lock-{}",
            random_urlsafe(8).unwrap()
        ));
        let mut lock1 = BilibiliRateLimitLock::new_in(&dir, "12345").unwrap();
        assert!(!lock1.is_locked());
        assert!(lock1.try_acquire().unwrap());
        assert!(lock1.is_locked());

        let mut lock2 = BilibiliRateLimitLock::new_in(&dir, "12345").unwrap();
        assert!(lock2.is_locked());
        assert!(!lock2.try_acquire().unwrap());

        lock1.release().unwrap();
        assert!(!lock2.is_locked());
        assert!(lock2.try_acquire().unwrap());
        drop(lock2);
        assert!(!BilibiliRateLimitLock::new_in(&dir, "12345").unwrap().is_locked());

        let _ = fs::remove_dir_all(&dir);
    }
}
