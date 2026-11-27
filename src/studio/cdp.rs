use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use url::Url;

const STUDIO_CONFIG_FILENAME: &str = "studio.json";
const DEFAULT_CDP_PORTS: &[u16] = &[9222, 9223, 9224, 9225, 9229];
const PROBE_TIMEOUT: Duration = Duration::from_millis(400);

/// Local Studio configuration persisted under `$SPOUT_HOME/studio.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StudioConfigFile {
    #[serde(default)]
    pub cdp_url: Option<String>,
}

/// A reachable local Chrome/Chromium CDP instance discovered on loopback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdpInstance {
    pub endpoint: String,
    #[serde(default)]
    pub browser: Option<String>,
    #[serde(default)]
    pub websocket_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CdpVersionResponse {
    #[serde(rename = "Browser", default)]
    browser: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    web_socket_debugger_url: Option<String>,
}

/// Validates that `raw` is a local loopback CDP URL (`http://` or `ws://`, loopback host only).
pub fn validate_local_cdp_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("CDP URL must not be empty".to_string());
    }
    let parsed =
        Url::parse(trimmed).map_err(|err| format!("invalid CDP URL '{trimmed}': {err}"))?;
    if !matches!(parsed.scheme(), "http" | "ws") {
        return Err(format!(
            "invalid CDP URL '{trimmed}': only local http:// or ws:// schemes are allowed"
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "invalid CDP URL '{trimmed}': userinfo is not allowed"
        ));
    }
    if parsed.fragment().is_some() {
        return Err(format!(
            "invalid CDP URL '{trimmed}': URL fragments are not allowed"
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("invalid CDP URL '{trimmed}': missing host"))?;
    if !is_loopback_host(host) {
        return Err(format!(
            "invalid CDP URL '{trimmed}': only local loopback Chrome/Chromium endpoints (127.0.0.1, localhost, ::1) are allowed"
        ));
    }
    let port = parsed
        .port()
        .ok_or_else(|| format!("invalid CDP URL '{trimmed}': explicit port is required"))?;

    if parsed.scheme() == "http" {
        if parsed.query().is_some() || (parsed.path() != "/" && !parsed.path().is_empty()) {
            return Err(format!(
                "invalid CDP URL '{trimmed}': HTTP CDP endpoint must not contain a path or query"
            ));
        }
        return Ok(format!("http://{}:{port}", format_host(host)));
    }

    Ok(parsed.to_string())
}

/// Converts a validated local `http://` or `ws://` CDP URL to its `/json/version` probe URL.
pub fn cdp_version_url(validated_cdp_url: &str) -> Result<String, String> {
    let parsed = Url::parse(validated_cdp_url)
        .map_err(|err| format!("invalid CDP URL '{validated_cdp_url}': {err}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "missing host in CDP URL".to_string())?;
    let port = parsed
        .port()
        .ok_or_else(|| "missing port in CDP URL".to_string())?;
    Ok(format!("http://{}:{port}/json/version", format_host(host)))
}

/// Loads `$SPOUT_HOME/studio.json` if present.
pub fn load_studio_config(state_dir: &Path) -> Result<Option<StudioConfigFile>, String> {
    let path = state_dir.join(STUDIO_CONFIG_FILENAME);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let cfg: StudioConfigFile =
        serde_json::from_str(&raw).map_err(|err| format!("invalid {}: {err}", path.display()))?;
    Ok(Some(cfg))
}

/// Resolves the local CDP endpoint for a Studio upload at submission time.
///
/// Order:
/// 1. Explicit `--cdp-url`
/// 2. `SPOUT_CDP_URL` environment variable
/// 3. `$SPOUT_HOME/studio.json` configured `cdp_url`
/// 4. Local discovery of already-running Chrome/Chromium instances (auto-selects iff exactly 1)
pub fn resolve_cdp_endpoint(explicit: Option<&str>, state_dir: &Path) -> Result<String, String> {
    if let Some(raw) = explicit {
        return validate_local_cdp_url(raw);
    }
    if let Ok(env_val) = env::var("SPOUT_CDP_URL") {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return validate_local_cdp_url(trimmed);
        }
    }
    if let Some(cfg) = load_studio_config(state_dir)?
        && let Some(raw) = cfg.cdp_url.as_deref()
        && !raw.trim().is_empty()
    {
        return validate_local_cdp_url(raw);
    }

    let discovered = discover_local_cdp_instances();
    match discovered.len() {
        0 => Err(
            "no running local Chrome/Chromium CDP instance found; start Chrome with --remote-debugging-port=9222 or configure --cdp-url / SPOUT_CDP_URL".to_string(),
        ),
        1 => Ok(discovered[0].endpoint.clone()),
        _ => {
            let listing = discovered
                .iter()
                .map(|inst| match &inst.browser {
                    Some(b) => format!("{} ({b})", inst.endpoint),
                    None => inst.endpoint.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "multiple running local Chrome/Chromium CDP instances found ({listing}); select one explicitly with --cdp-url or SPOUT_CDP_URL"
            ))
        }
    }
}

/// Parses a Chrome/Chromium `DevToolsActivePort` file into a validated loopback CDP URL.
///
/// Format written by Chrome:
/// - Line 1: non-zero TCP port
/// - Line 2 (optional): WebSocket browser path (`/devtools/browser/<id>`)
///
/// Returns `ws://127.0.0.1:<port><ws_path>` when a valid browser WS path is present,
/// `http://127.0.0.1:<port>` for port-only files, and `None` when malformed or unsafe.
pub fn parse_devtools_active_port(contents: &str) -> Option<String> {
    let mut lines = contents.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    if port == 0 {
        return None;
    }
    let raw_ws_path = lines.next().map(str::trim).unwrap_or("");
    if raw_ws_path.is_empty() {
        return Some(format!("http://127.0.0.1:{port}"));
    }
    if !is_valid_devtools_browser_ws_path(raw_ws_path) {
        return None;
    }
    let candidate = format!("ws://127.0.0.1:{port}{raw_ws_path}");
    validate_local_cdp_url(&candidate).ok()
}

/// Probes candidate local loopback CDP endpoints without ever launching a browser.
pub fn discover_local_cdp_instances() -> Vec<CdpInstance> {
    discover_local_cdp_instances_from(discovery_candidates())
}

fn discover_local_cdp_instances_from(candidates: Vec<String>) -> Vec<CdpInstance> {
    let Ok(client) = Client::builder()
        .timeout(PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return Vec::new();
    };

    let mut seen_ws = BTreeSet::new();
    let mut seen_endpoints = BTreeSet::new();
    let mut instances = Vec::new();

    for candidate in candidates {
        let Ok(valid) = validate_local_cdp_url(&candidate) else {
            continue;
        };
        if let Some(inst) = probe_cdp_endpoint(&client, &valid) {
            let ws_new = inst
                .websocket_url
                .as_ref()
                .map(|w| seen_ws.insert(w.clone()))
                .unwrap_or(true);
            let ep_new = seen_endpoints.insert(inst.endpoint.clone());
            if ws_new && ep_new {
                instances.push(inst);
            }
        }
    }
    instances
}

/// Probes a single local CDP endpoint via `GET /json/version`.
///
/// Classic `--remote-debugging-port` Chrome responds `200 OK` with JSON containing
/// `webSocketDebuggerUrl`. Newer Chrome/Chromium native remote debugging
/// (`chrome://inspect/#remote-debugging`, e.g. Chrome 136+/158) writes `DevToolsActivePort`
/// with a `/devtools/browser/<id>` WebSocket path and responds `404 Not Found` with an empty body
/// to `/json/version`; for validated loopback `ws://.../devtools/browser/<id>` URLs we recognize
/// that live listener without opening a WebSocket handshake (avoiding interactive prompts during
/// passive discovery).
pub fn probe_cdp_endpoint(client: &Client, validated_cdp_url: &str) -> Option<CdpInstance> {
    let version_url = cdp_version_url(validated_cdp_url).ok()?;
    let resp = client.get(&version_url).send().ok()?;
    if resp.status().is_success() {
        let body: CdpVersionResponse = resp.json().ok()?;
        let ws = body.web_socket_debugger_url?;
        let valid_ws = validate_local_cdp_url(&ws).ok()?;
        if !valid_ws.starts_with("ws://") {
            return None;
        }
        let endpoint = if validated_cdp_url.starts_with("ws://") {
            valid_ws.clone()
        } else {
            validated_cdp_url.to_string()
        };
        return Some(CdpInstance {
            endpoint,
            browser: body.browser,
            websocket_url: Some(valid_ws),
        });
    }
    if resp.status() == reqwest::StatusCode::NOT_FOUND
        && is_devtools_browser_ws_url(validated_cdp_url)
        && resp.text().is_ok_and(|body| body.is_empty())
    {
        return Some(CdpInstance {
            endpoint: validated_cdp_url.to_string(),
            browser: Some("Chrome/Chromium (DevToolsActivePort)".to_string()),
            websocket_url: Some(validated_cdp_url.to_string()),
        });
    }
    None
}

fn discovery_candidates() -> Vec<String> {
    if let Ok(raw) = env::var("SPOUT_CDP_DISCOVERY_URLS") {
        return raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }

    let mut urls = devtools_active_port_candidates_from_paths(&devtools_active_port_paths());
    for port in DEFAULT_CDP_PORTS {
        urls.push(format!("http://127.0.0.1:{port}"));
    }
    urls
}

fn devtools_active_port_candidates_from_paths(paths: &[PathBuf]) -> Vec<String> {
    let mut urls = Vec::new();
    for path in paths {
        if let Ok(contents) = fs::read_to_string(path)
            && let Some(candidate) = parse_devtools_active_port(&contents)
        {
            urls.push(candidate);
        }
    }
    urls
}

fn is_valid_devtools_browser_ws_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/devtools/browser/") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_devtools_browser_ws_url(validated_cdp_url: &str) -> bool {
    let Ok(parsed) = Url::parse(validated_cdp_url) else {
        return false;
    };
    parsed.scheme() == "ws"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && is_valid_devtools_browser_ws_path(parsed.path())
}

fn devtools_active_port_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    #[cfg(target_os = "linux")]
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let cfg = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        for dir in ["google-chrome", "chromium", "BraveSoftware/Brave-Browser"] {
            paths.push(cfg.join(dir).join("DevToolsActivePort"));
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let base = home.join("Library/Application Support");
        for dir in ["Google/Chrome", "Chromium", "BraveSoftware/Brave-Browser"] {
            paths.push(base.join(dir).join("DevToolsActivePort"));
        }
    }
    #[cfg(windows)]
    if let Some(local) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        for dir in [
            "Google/Chrome/User Data",
            "Chromium/User Data",
            "BraveSoftware/Brave-Browser/User Data",
        ] {
            paths.push(local.join(dir).join("DevToolsActivePort"));
        }
    }
    paths
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_matches(['[', ']']);
    trimmed.eq_ignore_ascii_case("localhost") || trimmed == "127.0.0.1" || trimmed == "::1"
}

fn format_host(host: &str) -> String {
    let trimmed = host.trim_matches(['[', ']']);
    if trimmed.contains(':') {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_only_loopback_cdp_urls() {
        assert_eq!(
            validate_local_cdp_url("http://127.0.0.1:9222/").unwrap(),
            "http://127.0.0.1:9222"
        );
        assert_eq!(
            validate_local_cdp_url("http://localhost:9222").unwrap(),
            "http://localhost:9222"
        );
        assert!(validate_local_cdp_url("ws://127.0.0.1:9222/devtools/browser/abc").is_ok());

        // Reject remote hosts, https, userinfo, missing port, and non-root HTTP paths.
        assert!(validate_local_cdp_url("http://192.168.1.5:9222").is_err());
        assert!(validate_local_cdp_url("https://127.0.0.1:9222").is_err());
        assert!(validate_local_cdp_url("http://user:pass@127.0.0.1:9222").is_err());
        assert!(validate_local_cdp_url("http://127.0.0.1").is_err());
        assert!(validate_local_cdp_url("http://127.0.0.1:9222/evil").is_err());
    }

    #[test]
    fn parses_devtools_active_port_ws_and_rejects_malformed_paths() {
        assert_eq!(
            parse_devtools_active_port(
                "9222\n/devtools/browser/c8727609-e84c-4928-9674-5991fac96d96\n"
            )
            .as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/c8727609-e84c-4928-9674-5991fac96d96")
        );
        assert_eq!(
            parse_devtools_active_port("9223\n").as_deref(),
            Some("http://127.0.0.1:9223")
        );
        // Reject port 0, traversal, query strings, non-browser paths, and remote URLs.
        assert_eq!(parse_devtools_active_port("0\n/devtools/browser/abc"), None);
        assert_eq!(
            parse_devtools_active_port("9222\n/devtools/browser/../secret"),
            None
        );
        assert_eq!(
            parse_devtools_active_port("9222\n/devtools/browser/abc?x=1"),
            None
        );
        assert_eq!(parse_devtools_active_port("9222\n/devtools/page/abc"), None);
        assert_eq!(
            parse_devtools_active_port("9222\nws://evil.example/devtools/browser/abc"),
            None
        );
    }

    fn spawn_mock_http_server(status_line: &'static str, body: String, max_reqs: usize) -> u16 {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for _ in 0..max_reqs {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        port
    }

    #[test]
    fn discovers_chrome_ws_only_404_devtools_active_port_and_ignores_stale_or_non_chrome_404() {
        // 1) Chrome 136+/158 native remote debugging: DevToolsActivePort WS URL + 404 empty body on /json/version.
        let ws_only_port = spawn_mock_http_server("404 Not Found", String::new(), 2);
        let dir = tempfile::tempdir().expect("tempdir");
        let active_port_file = dir.path().join("DevToolsActivePort");
        fs::write(
            &active_port_file,
            format!("{ws_only_port}\n/devtools/browser/c8727609-e84c-4928-9674-5991fac96d96\n"),
        )
        .unwrap();

        let mut candidates = devtools_active_port_candidates_from_paths(&[active_port_file]);
        // Also simulate default HTTP probe on the same port — must NOT duplicate or fail.
        candidates.push(format!("http://127.0.0.1:{ws_only_port}"));

        let discovered = discover_local_cdp_instances_from(candidates);
        assert_eq!(discovered.len(), 1);
        assert_eq!(
            discovered[0].endpoint,
            format!(
                "ws://127.0.0.1:{ws_only_port}/devtools/browser/c8727609-e84c-4928-9674-5991fac96d96"
            )
        );
        assert_eq!(
            discovered[0].websocket_url.as_deref(),
            Some(discovered[0].endpoint.as_str())
        );

        // 2) Non-Chrome HTTP server returning a non-empty 404 body must NOT be mistaken for Chrome.
        let web_404_port =
            spawn_mock_http_server("404 Not Found", "<html>Not Found</html>".to_string(), 1);
        let non_chrome = discover_local_cdp_instances_from(vec![format!(
            "ws://127.0.0.1:{web_404_port}/devtools/browser/fake-id"
        )]);
        assert!(non_chrome.is_empty());

        // 3) Stale DevToolsActivePort pointing to a closed port must be ignored cleanly.
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let stale = discover_local_cdp_instances_from(vec![format!(
            "ws://127.0.0.1:{closed_port}/devtools/browser/stale-id"
        )]);
        assert!(stale.is_empty());
    }

    #[test]
    fn deduplicates_classic_200_ok_devtools_active_port_with_default_http_probe() {
        let port = {
            use std::io::{Read, Write};
            use std::net::TcpListener;
            use std::thread;

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let port = listener.local_addr().unwrap().port();
            thread::spawn(move || {
                let body = format!(
                    r#"{{"Browser":"Chrome/158.0","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/live-uuid"}}"#
                );
                for _ in 0..2 {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            });
            port
        };

        let discovered = discover_local_cdp_instances_from(vec![
            format!("ws://127.0.0.1:{port}/devtools/browser/stale-uuid"),
            format!("http://127.0.0.1:{port}"),
        ]);
        assert_eq!(discovered.len(), 1);
        // Live /json/version WS URL wins over stale DevToolsActivePort UUID.
        assert_eq!(
            discovered[0].endpoint,
            format!("ws://127.0.0.1:{port}/devtools/browser/live-uuid")
        );
    }
}
