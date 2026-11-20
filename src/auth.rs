//! YouTube OAuth 2.0 authentication and encrypted local token storage.
//!
//! Implements ADRs 0002 and 0004:
//! - Desktop Google OAuth 2.0 callback with PKCE (S256), CSRF state, and timeout.
//! - YouTube channel identity discovery and selection (`channels.list?mine=true`).
//! - Automatic access token refresh using stored refresh tokens.
//! - AES-256-GCM encrypted SQLite token storage with an owner-only local key.
//! - Foreground and detached (`_auth-worker`) login flows.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
const TOKEN_REFRESH_MARGIN_SECS: u64 = 60;
const DEFAULT_LOGIN_TIMEOUT_SECS: u64 = 300;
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

    /// Insecure file permissions on the local encryption key.
    #[error("insecure key file permissions on {0}: expected owner-only access")]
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

    /// Requested channel ID is not authorized locally.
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
}

impl Default for LoginOptions {
    fn default() -> Self {
        Self {
            partner_scope: false,
            timeout: Duration::from_secs(DEFAULT_LOGIN_TIMEOUT_SECS),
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

#[derive(Debug, Clone)]
struct OAuthClientConfig {
    client_id: String,
    client_secret: Option<String>,
    auth_uri: String,
    token_uri: String,
    youtube_api_base: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawClientFile {
    Installed { installed: RawClientFields },
    Flat(RawClientFields),
}

#[derive(Debug, Deserialize)]
struct RawClientFields {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    auth_uri: Option<String>,
    #[serde(default)]
    token_uri: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    scopes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChannelsListResponse {
    #[serde(default)]
    items: Vec<YouTubeChannelItem>,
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
pub fn access_token(channel_id: &str) -> Result<String, AuthError> {
    let dir = state_dir()?;
    let client_cfg = load_client_config(&dir)?;
    let http = Client::new();
    access_token_with(&dir, &client_cfg, &http, channel_id, now_unix())
}

fn access_token_with(
    dir: &Path,
    client_cfg: &OAuthClientConfig,
    http: &Client,
    channel_id: &str,
    now: u64,
) -> Result<String, AuthError> {
    let db_path = dir.join(DB_FILE_NAME);
    if !db_path.exists() {
        return Err(AuthError::ChannelNotFound(channel_id.to_string()));
    }
    let key = load_or_create_key(dir)?;
    let conn = open_db(&db_path)?;

    let row: Option<(String, Vec<u8>)> = conn
        .query_row(
            "SELECT channel_name, encrypted_payload FROM channel_tokens WHERE channel_id = ?1",
            params![channel_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let (channel_name, encrypted) =
        row.ok_or_else(|| AuthError::ChannelNotFound(channel_id.to_string()))?;

    let mut stored = decrypt_token(&key, channel_id, &encrypted)?;
    if now.saturating_add(TOKEN_REFRESH_MARGIN_SECS) < stored.expires_at {
        return Ok(stored.access_token);
    }

    let refreshed = refresh_access_token(http, client_cfg, &stored.refresh_token)?;
    stored.access_token = refreshed.access_token.clone();
    if let Some(new_refresh) = refreshed.refresh_token {
        stored.refresh_token = new_refresh;
    }
    stored.expires_at = now.saturating_add(refreshed.expires_in.unwrap_or(3600));
    if let Some(scope_str) = refreshed.scope {
        stored.scopes = scope_str.split_whitespace().map(str::to_string).collect();
    }

    save_channel_token(&conn, &key, channel_id, &channel_name, &stored, now)?;
    Ok(stored.access_token)
}

/// Runs an interactive foreground OAuth login flow.
///
/// Calls `on_ready` with the authorization URL as soon as the local callback
/// listener is bound. If the Google account owns multiple YouTube channels,
/// `select_identity` chooses which channel to authorize.
pub fn login_foreground(
    options: LoginOptions,
    on_ready: impl FnOnce(&str),
    select_identity: impl FnOnce(&[ChannelInfo]) -> Result<usize, AuthError>,
) -> Result<LoginResult, AuthError> {
    let dir = state_dir()?;
    let client_cfg = load_client_config(&dir)?;
    let http = Client::new();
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
    cmd.arg("--timeout-secs")
        .arg(options.timeout.as_secs().to_string());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AuthError::Worker("missing worker stdout".to_string()))?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        let status = child.wait()?;
        return Err(AuthError::Worker(format!(
            "worker exited before reporting readiness (status: {status})"
        )));
    }

    let payload: WorkerReadyPayload = serde_json::from_str(line.trim())
        .map_err(|e| AuthError::Worker(format!("invalid worker ready JSON: {e}")))?;
    Ok(payload.authorization_url)
}

/// Entry point for the detached `_auth-worker` background process.
///
/// Binds the local callback listener, prints `{"authorization_url": ...}` to
/// stdout and flushes it, then waits for the OAuth callback, stores the
/// encrypted token, responds in the browser, and returns.
pub fn login_worker(options: LoginOptions) -> Result<LoginResult, AuthError> {
    let dir = state_dir()?;
    let client_cfg = load_client_config(&dir)?;
    let http = Client::new();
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
        |_channels| Ok(0),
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
        let refresh_token = token_resp.refresh_token.ok_or_else(|| {
            AuthError::Api("token response did not include refresh_token".to_string())
        })?;

        let channels =
            fetch_my_channels(http, &client_cfg.youtube_api_base, &token_resp.access_token)?;
        if channels.is_empty() {
            return Err(AuthError::NoChannel);
        }
        let idx = if channels.len() == 1 {
            0
        } else {
            let chosen = select_identity(&channels)?;
            if chosen >= channels.len() {
                return Err(AuthError::InvalidSelection);
            }
            chosen
        };
        let channel = channels.into_iter().nth(idx).ok_or(AuthError::NoChannel)?;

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

        ensure_state_dir(dir)?;
        let key = load_or_create_key(dir)?;
        let conn = open_db(&dir.join(DB_FILE_NAME))?;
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
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let target = read_http_request_target(&mut stream)?;
                if target.starts_with("/favicon.ico") {
                    let _ = write_http_response(&mut stream, "404 Not Found", "Not Found");
                    continue;
                }
                let parsed = Url::parse(&format!("http://127.0.0.1{target}"))
                    .map_err(|e| AuthError::Api(format!("invalid callback URL: {e}")))?;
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
                let code = params.get("code").cloned().ok_or_else(|| {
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
                thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(AuthError::Io(err)),
        }
    }
}

fn read_http_request_target(stream: &mut TcpStream) -> Result<String, AuthError> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let _method = parts.next();
    let target = parts
        .next()
        .ok_or_else(|| AuthError::Api("malformed HTTP callback request".to_string()))?;
    Ok(target.to_string())
}

fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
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
    let url = format!("{base}/channels?part=snippet,id&mine=true");
    let resp = http.get(url).bearer_auth(access_token).send()?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        return Err(AuthError::Api(format!(
            "channels.list failed ({status}): {text}"
        )));
    }
    let parsed: ChannelsListResponse = resp.json()?;
    Ok(parsed
        .items
        .into_iter()
        .map(|item| ChannelInfo {
            id: item.id,
            name: item.snippet.title,
        })
        .collect())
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
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn load_or_create_key(dir: &Path) -> Result<[u8; KEY_LEN], AuthError> {
    ensure_state_dir(dir)?;
    let key_path = dir.join(KEY_FILE_NAME);
    if !key_path.exists() {
        let mut key = [0u8; KEY_LEN];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| AuthError::Crypto("failed to generate random key".to_string()))?;

        match create_owner_only_file(&key_path, &key) {
            Ok(()) => return Ok(key),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(AuthError::Io(err)),
        }
    }

    verify_owner_only_permissions(&key_path)?;
    let mut file = File::open(&key_path)?;
    let mut buf = Vec::with_capacity(KEY_LEN);
    file.read_to_end(&mut buf)?;
    if buf.len() != KEY_LEN {
        return Err(AuthError::Crypto(format!(
            "invalid key length in {}: expected {KEY_LEN} bytes, got {}",
            key_path.display(),
            buf.len()
        )));
    }
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&buf);
    Ok(key)
}

fn create_owner_only_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn verify_owner_only_permissions(path: &Path) -> Result<(), AuthError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(AuthError::InsecureKeyPermissions(path.to_path_buf()));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn open_db(db_path: &Path) -> Result<Connection, AuthError> {
    let conn = Connection::open(db_path)?;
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
    conn.execute(
        "INSERT INTO channel_tokens (channel_id, channel_name, encrypted_payload, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(channel_id) DO UPDATE SET
            channel_name = excluded.channel_name,
            encrypted_payload = excluded.encrypted_payload,
            updated_at = excluded.updated_at",
        params![channel_id, channel_name, encrypted, now as i64],
    )?;
    Ok(())
}

fn encrypt_token(
    key_bytes: &[u8; KEY_LEN],
    channel_id: &str,
    token: &StoredToken,
) -> Result<Vec<u8>, AuthError> {
    let plaintext = serde_json::to_vec(token)
        .map_err(|e| AuthError::Crypto(format!("serialize token: {e}")))?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| AuthError::Crypto("failed to generate nonce".to_string()))?;

    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| AuthError::Crypto("invalid AES-256-GCM key".to_string()))?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);

    let mut in_out = plaintext;
    key.seal_in_place_append_tag(nonce, Aad::from(channel_id.as_bytes()), &mut in_out)
        .map_err(|_| AuthError::Crypto("encryption failed".to_string()))?;

    let mut payload = Vec::with_capacity(NONCE_LEN + in_out.len());
    payload.extend_from_slice(&nonce_bytes);
    payload.extend_from_slice(&in_out);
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
    let plaintext = key
        .open_in_place(nonce, Aad::from(channel_id.as_bytes()), &mut buf)
        .map_err(|_| AuthError::Crypto("decryption failed".to_string()))?;

    serde_json::from_slice(plaintext)
        .map_err(|e| AuthError::Crypto(format!("deserialize token: {e}")))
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
        token_calls: Arc<Mutex<usize>>,
        channels_json: String,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let handle = thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                if first_line.starts_with("POST /token") {
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let mut calls = token_calls.lock().unwrap();
                    *calls += 1;
                    drop(calls);

                    let json_body = if body.contains("grant_type=authorization_code") {
                        let parsed = Url::parse(&format!("http://localhost/?{body}")).unwrap();
                        let verifier = parsed
                            .query_pairs()
                            .find(|(k, _)| k == "code_verifier")
                            .map(|(_, v)| v.into_owned());
                        *expected_code_verifier.lock().unwrap() = verifier;
                        r#"{"access_token":"access-1","refresh_token":"refresh-1","expires_in":3600,"scope":"https://www.googleapis.com/auth/youtube.upload"}"#
                    } else {
                        r#"{"access_token":"access-refreshed","expires_in":3600}"#
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /youtube/v3/channels") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{channels_json}",
                        channels_json.len()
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
        assert_eq!(cfg.auth_uri, DEFAULT_AUTH_URI);
        assert_eq!(cfg.token_uri, DEFAULT_TOKEN_URI);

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
    fn encrypted_storage_protects_tokens_and_enforces_key_permissions() {
        let dir = temp_dir("crypto");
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
        save_channel_token(&conn, &key, "UC123", "My Channel", &token, 1000).unwrap();

        let raw_db = fs::read(dir.join(DB_FILE_NAME)).unwrap();
        assert!(!raw_db.windows(19).any(|w| w == b"secret-access-token"));
        assert!(!raw_db.windows(20).any(|w| w == b"secret-refresh-token"));

        let channels = list_channels_in(&dir).unwrap();
        assert_eq!(
            channels,
            vec![ChannelInfo {
                id: "UC123".to_string(),
                name: "My Channel".to_string(),
            }]
        );

        let blob: Vec<u8> = conn
            .query_row(
                "SELECT encrypted_payload FROM channel_tokens WHERE channel_id = 'UC123'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let decrypted = decrypt_token(&key, "UC123", &blob).unwrap();
        assert_eq!(decrypted.access_token, "secret-access-token");
        assert!(decrypt_token(&key, "UC-OTHER", &blob).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.join(KEY_FILE_NAME), fs::Permissions::from_mode(0o644))
                .unwrap();
            assert!(matches!(
                load_or_create_key(&dir),
                Err(AuthError::InsecureKeyPermissions(_))
            ));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_foreground_and_token_refresh_work_with_mock_server() {
        let dir = temp_dir("login-flow");
        let captured_verifier = Arc::new(Mutex::new(None));
        let token_calls = Arc::new(Mutex::new(0));
        let channels_json = r#"{"items":[{"id":"UC_A","snippet":{"title":"Alpha"}},{"id":"UC_B","snippet":{"title":"Beta"}}]}"#.to_string();

        let (base_url, server_handle) = spawn_mock_oauth_server(
            Arc::clone(&captured_verifier),
            Arc::clone(&token_calls),
            channels_json,
        );

        let client_cfg = OAuthClientConfig {
            client_id: "test-client".to_string(),
            client_secret: Some("test-secret".to_string()),
            auth_uri: format!("{base_url}/auth"),
            token_uri: format!("{base_url}/token"),
            youtube_api_base: format!("{base_url}/youtube/v3"),
        };
        let http = Client::new();

        let result = run_login_flow(
            &dir,
            &client_cfg,
            &http,
            LoginOptions {
                partner_scope: true,
                timeout: Duration::from_secs(5),
            },
            |auth_url| {
                let parsed = Url::parse(auth_url).unwrap();
                let params: HashMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                assert!(params["scope"].contains(SCOPE_PARTNER));
                assert_eq!(params["code_challenge_method"], "S256");

                let redirect_uri = params["redirect_uri"].clone();
                let state = params["state"].clone();

                thread::spawn(move || {
                    let callback_url = format!("{redirect_uri}?code=mock-code&state={state}");
                    let resp = Client::new().get(callback_url).send().unwrap();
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
        assert!(captured_verifier.lock().unwrap().is_some());

        // Valid cached token should not hit /token again.
        let tok1 = access_token_with(&dir, &client_cfg, &http, "UC_B", now_unix()).unwrap();
        assert_eq!(tok1, "access-1");
        assert_eq!(*token_calls.lock().unwrap(), 1);

        // Expired token should trigger refresh against /token.
        let tok2 = access_token_with(&dir, &client_cfg, &http, "UC_B", now_unix() + 4000).unwrap();
        assert_eq!(tok2, "access-refreshed");
        assert_eq!(*token_calls.lock().unwrap(), 2);

        drop(server_handle);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn callback_times_out_and_rejects_state_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let timeout_err =
            await_oauth_callback(&listener, "expected-state", Duration::from_millis(80));
        assert!(matches!(timeout_err, Err(AuthError::Timeout)));

        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let _ = Client::new()
                .get(format!(
                    "http://127.0.0.1:{port}/callback?code=abc&state=wrong"
                ))
                .send();
        });
        let mismatch_err =
            await_oauth_callback(&listener, "expected-state", Duration::from_secs(2));
        assert!(matches!(mismatch_err, Err(AuthError::StateMismatch)));
    }
}
