use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::validator::{StudioAction, is_valid_tab_id, sanitize_untrusted_text};
use super::{EvidenceReport, LiveStatusReport, PageObservation};

// Give Python's three-minute Studio operation deadline time to return its error.
const DEFAULT_BRIDGE_TIMEOUT: Duration = Duration::from_secs(220);
const DEFAULT_READONLY_TIMEOUT: Duration = Duration::from_secs(20);
const DETACH_TIMEOUT: Duration = Duration::from_secs(5);
const STDERR_TAIL_MAX_BYTES: usize = 4096;

/// Structured bridge error distinguishing browser disconnects from action/protocol errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    Cancelled,
    Disconnected(String),
    ActionFailed(String),
    Protocol(String),
    LaunchFailed(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(f, "Studio action cancelled"),
            Self::Disconnected(msg) => write!(f, "browser disconnected: {msg}"),
            Self::ActionFailed(msg) => write!(f, "studio action failed: {msg}"),
            Self::Protocol(msg) => write!(f, "studio bridge protocol error: {msg}"),
            Self::LaunchFailed(msg) => write!(f, "failed to launch studio bridge: {msg}"),
        }
    }
}

impl std::error::Error for BridgeError {}

/// Result returned when attaching to a running Chromium instance over CDP via Browser Use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachResult {
    pub tab_id: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub reused_tab: bool,
}

/// Structured contract between the Rust Studio orchestrator and the local Browser Use bridge.
pub trait StudioBridge {
    fn attach(
        &mut self,
        cdp_url: &str,
        channel_id: &str,
        existing_tab_id: Option<&str>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<AttachResult, BridgeError>;

    fn inspect_state(&mut self, tab_id: &str) -> Result<PageObservation, BridgeError>;

    fn execute_action(
        &mut self,
        tab_id: &str,
        expected_channel_id: &str,
        expected_video_id: Option<&str>,
        action: &StudioAction,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PageObservation, BridgeError>;

    #[allow(clippy::too_many_arguments)]
    fn check_evidence(
        &mut self,
        cdp_url: &str,
        channel_id: &str,
        tab_id: Option<&str>,
        draft_video_id: Option<&str>,
        task_token: &str,
        video_filename: &str,
        title: &str,
    ) -> Result<EvidenceReport, BridgeError>;

    fn query_status(
        &mut self,
        cdp_url: &str,
        channel_id: &str,
        tab_id: Option<&str>,
        video_id: Option<&str>,
    ) -> Result<LiveStatusReport, BridgeError>;

    fn detach_keep_alive(&mut self) -> Result<(), BridgeError>;
}

/// Configuration for locating and spawning the local Python Browser Use bridge.
#[derive(Debug, Clone)]
pub struct StudioBridgeConfig {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl StudioBridgeConfig {
    /// Resolves the bridge command from environment overrides or the bundled `bridge/studio_bridge.py`.
    /// Never called on the `--api` route.
    pub fn from_env() -> Result<Self, BridgeError> {
        if let Ok(explicit_bin) = env::var("SPOUT_STUDIO_BRIDGE_BIN") {
            let trimmed = explicit_bin.trim();
            if !trimmed.is_empty() {
                let mut args = Vec::new();
                if let Ok(script) = env::var("SPOUT_STUDIO_BRIDGE_SCRIPT")
                    && !script.trim().is_empty()
                {
                    args.push(script.trim().to_string());
                }
                return Ok(Self {
                    program: PathBuf::from(trimmed),
                    args,
                });
            }
        }

        let exe = env::current_exe().map_err(|err| {
            BridgeError::LaunchFailed(format!("cannot locate Spout executable: {err}"))
        })?;
        let root = exe.parent().ok_or_else(|| {
            BridgeError::LaunchFailed("cannot locate Spout executable directory".to_string())
        })?;
        let bridge_dir = root.join("bridge");
        let script = match env::var("SPOUT_STUDIO_BRIDGE_SCRIPT") {
            Ok(path) if !path.trim().is_empty() => PathBuf::from(path.trim()),
            _ => bridge_dir.join("studio_bridge.py"),
        };
        if !script.is_file() {
            return Err(BridgeError::LaunchFailed(format!(
                "missing Studio bridge script {}; extract the complete archive or set SPOUT_STUDIO_BRIDGE_SCRIPT",
                script.display()
            )));
        }

        let explicit = env::var("SPOUT_STUDIO_PYTHON").ok();
        let full = bridge_dir.join("full-runtime").exists();
        let (program, mut args) = if let Some(path) = explicit
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            (PathBuf::from(path), Vec::new())
        } else if full {
            let python = root.join(if cfg!(windows) {
                "python/python.exe"
            } else {
                "python/bin/python3"
            });
            if !python.is_file() {
                return Err(BridgeError::LaunchFailed(format!(
                    "missing bundled Python at {}; extract the complete full archive",
                    python.display()
                )));
            }
            (python, vec!["-E".to_string(), "-s".to_string()])
        } else {
            (
                PathBuf::from(if cfg!(windows) { "python" } else { "python3" }),
                Vec::new(),
            )
        };
        args.push(script.to_string_lossy().into_owned());
        Ok(Self { program, args })
    }

    pub fn spawn(&self) -> Result<ProcessStudioBridge, BridgeError> {
        ProcessStudioBridge::spawn(self)
    }
}

#[derive(Debug, Deserialize)]
struct RawBridgeResponse {
    ok: bool,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    data: Value,
}

fn env_duration_ms(var: &str, default: Duration) -> Duration {
    env::var(var)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(default)
}

/// NDJSON subprocess client communicating with the pinned local Python Browser Use bridge.
pub struct ProcessStudioBridge {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: Receiver<Result<Option<String>, String>>,
    stderr_tail: Arc<Mutex<String>>,
    detached: bool,
    timed_out: bool,
}

impl ProcessStudioBridge {
    pub fn spawn(config: &StudioBridgeConfig) -> Result<Self, BridgeError> {
        let mut cmd = Command::new(&config.program);
        cmd.args(&config.args)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;

            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|err| {
            BridgeError::LaunchFailed(format!(
                "could not start studio bridge '{}': {err}",
                config.program.display()
            ))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            BridgeError::LaunchFailed("studio bridge stdin pipe unavailable".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            BridgeError::LaunchFailed("studio bridge stdout pipe unavailable".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            BridgeError::LaunchFailed("studio bridge stderr pipe unavailable".to_string())
        })?;

        // Drain stdout in a reader thread so every call can enforce a strict wall-clock timeout.
        let (tx, stdout_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Ok(None));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err.to_string()));
                        break;
                    }
                }
            }
        });

        // Always drain stderr so verbose browser-use logging can never fill the OS pipe buffer
        // and deadlock the bridge subprocess.
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let stderr_tail_writer = Arc::clone(&stderr_tail);
        thread::spawn(move || {
            let mut reader = stderr;
            let mut buf = [0u8; 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        if let Ok(mut guard) = stderr_tail_writer.lock() {
                            guard.push_str(&chunk);
                            if guard.len() > STDERR_TAIL_MAX_BYTES {
                                let trim_at = guard.len() - STDERR_TAIL_MAX_BYTES;
                                let start = guard.ceil_char_boundary(trim_at);
                                guard.drain(..start);
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout_rx,
            stderr_tail,
            detached: false,
            timed_out: false,
        })
    }

    fn stderr_snippet(&self) -> String {
        self.stderr_tail
            .lock()
            .ok()
            .map(|s| sanitize_untrusted_text(&s, 240))
            .unwrap_or_default()
    }

    fn kill_and_reap(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn wait_bounded(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        self.kill_and_reap();
                        return;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => {
                    self.kill_and_reap();
                    return;
                }
            }
        }
    }

    fn call(&mut self, request: &Value) -> Result<Value, BridgeError> {
        let timeout = env_duration_ms("SPOUT_STUDIO_BRIDGE_TIMEOUT_MS", DEFAULT_BRIDGE_TIMEOUT);
        self.call_with_timeout(request, timeout, &mut || false)
    }

    pub(crate) fn check_runtime(&mut self) -> Result<Value, BridgeError> {
        self.call_readonly(&json!({"op": "check_runtime"}))
    }

    fn call_readonly(&mut self, request: &Value) -> Result<Value, BridgeError> {
        let timeout = env_duration_ms("SPOUT_STUDIO_READONLY_TIMEOUT_MS", DEFAULT_READONLY_TIMEOUT);
        self.call_with_timeout(request, timeout, &mut || false)
    }

    fn call_with_timeout(
        &mut self,
        request: &Value,
        timeout: Duration,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Value, BridgeError> {
        if cancelled() {
            return Err(BridgeError::Cancelled);
        }
        let op = request
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            BridgeError::Disconnected("bridge session already closed".to_string())
        })?;
        let encoded = serde_json::to_string(request)
            .map_err(|e| BridgeError::Protocol(format!("failed to encode bridge request: {e}")))?;
        if let Err(err) = writeln!(stdin, "{encoded}").and_then(|()| stdin.flush()) {
            return Err(BridgeError::Disconnected(format!(
                "bridge stdin write failed: {err}"
            )));
        }

        let deadline = Instant::now() + timeout;
        let mut cancel_sent = false;
        let response = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .stdout_rx
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {
                    if !cancel_sent && cancelled() {
                        if let Err(err) = writeln!(stdin, "{}", json!({"op": "cancel_action"}))
                            .and_then(|()| stdin.flush())
                        {
                            return Err(BridgeError::Disconnected(format!(
                                "bridge cancel write failed: {err}"
                            )));
                        }
                        cancel_sent = true;
                    }
                }
                response => break response,
            }
        };
        let line = match response {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                let status_note = self
                    .child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|s| format!(" (exit {s})"))
                    .unwrap_or_default();
                let stderr_note = self.stderr_snippet();
                let suffix = if stderr_note.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr_note}")
                };
                return Err(BridgeError::Disconnected(format!(
                    "studio bridge terminated unexpectedly{status_note}{suffix}"
                )));
            }
            Ok(Err(err)) => {
                return Err(BridgeError::Disconnected(format!(
                    "bridge stdout read failed: {err}"
                )));
            }
            Err(RecvTimeoutError::Timeout) => {
                self.timed_out = true;
                self.detached = true;
                let stderr_note = self.stderr_snippet();
                self.kill_and_reap();
                let detail = if stderr_note.is_empty() {
                    String::new()
                } else {
                    format!(" (stderr: {stderr_note})")
                };
                return Err(BridgeError::Disconnected(format!(
                    "studio bridge timed out after {}ms waiting for '{op}' response; check Chrome remote debugging approval prompt or CDP connectivity{detail}",
                    timeout.as_millis()
                )));
            }
        };

        let resp: RawBridgeResponse = serde_json::from_str(line.trim()).map_err(|err| {
            BridgeError::Protocol(format!(
                "invalid JSON response from studio bridge: {err} (line: '{}')",
                sanitize_untrusted_text(&line, 160)
            ))
        })?;

        if resp.ok {
            return Ok(resp.data);
        }

        let msg = sanitize_untrusted_text(
            resp.error
                .as_deref()
                .unwrap_or("unknown studio bridge error"),
            300,
        );
        match resp.code.as_deref() {
            Some("cancelled") => Err(BridgeError::Cancelled),
            Some("disconnected") | Some("cdp_disconnected") => Err(BridgeError::Disconnected(msg)),
            Some("action_failed") => Err(BridgeError::ActionFailed(msg)),
            Some("launch_failed") => Err(BridgeError::LaunchFailed(msg)),
            _ => Err(BridgeError::Protocol(msg)),
        }
    }
}

impl StudioBridge for ProcessStudioBridge {
    fn attach(
        &mut self,
        cdp_url: &str,
        channel_id: &str,
        existing_tab_id: Option<&str>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<AttachResult, BridgeError> {
        let timeout = env_duration_ms("SPOUT_STUDIO_BRIDGE_TIMEOUT_MS", DEFAULT_BRIDGE_TIMEOUT);
        let data = self.call_with_timeout(
            &json!({
                "op": "attach",
                "cdp_url": cdp_url,
                "channel_id": channel_id,
                "tab_id": existing_tab_id,
                "keep_alive": true,
            }),
            timeout,
            cancelled,
        )?;
        let res: AttachResult = serde_json::from_value(data)
            .map_err(|e| BridgeError::Protocol(format!("invalid attach response: {e}")))?;
        if !is_valid_tab_id(&res.tab_id) {
            return Err(BridgeError::Protocol(format!(
                "bridge returned unsafe tab_id '{}'",
                sanitize_untrusted_text(&res.tab_id, 64)
            )));
        }
        Ok(res)
    }

    fn inspect_state(&mut self, tab_id: &str) -> Result<PageObservation, BridgeError> {
        let data = self.call(&json!({
            "op": "inspect_state",
            "tab_id": tab_id,
        }))?;
        serde_json::from_value(data)
            .map_err(|e| BridgeError::Protocol(format!("invalid inspect_state response: {e}")))
    }

    fn execute_action(
        &mut self,
        tab_id: &str,
        expected_channel_id: &str,
        expected_video_id: Option<&str>,
        action: &StudioAction,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<PageObservation, BridgeError> {
        let timeout = env_duration_ms("SPOUT_STUDIO_BRIDGE_TIMEOUT_MS", DEFAULT_BRIDGE_TIMEOUT);
        let data = self.call_with_timeout(
            &json!({
                "op": "execute_action",
                "tab_id": tab_id,
                "expected_channel_id": expected_channel_id,
                "expected_video_id": expected_video_id,
                "action": action,
            }),
            timeout,
            cancelled,
        )?;
        serde_json::from_value(data)
            .map_err(|e| BridgeError::Protocol(format!("invalid execute_action response: {e}")))
    }

    fn check_evidence(
        &mut self,
        cdp_url: &str,
        channel_id: &str,
        tab_id: Option<&str>,
        draft_video_id: Option<&str>,
        task_token: &str,
        video_filename: &str,
        title: &str,
    ) -> Result<EvidenceReport, BridgeError> {
        let data = self.call_readonly(&json!({
            "op": "check_evidence",
            "cdp_url": cdp_url,
            "channel_id": channel_id,
            "tab_id": tab_id,
            "draft_video_id": draft_video_id,
            "task_token": task_token,
            "video_filename": video_filename,
            "title": title,
        }))?;
        serde_json::from_value(data)
            .map_err(|e| BridgeError::Protocol(format!("invalid check_evidence response: {e}")))
    }

    fn query_status(
        &mut self,
        cdp_url: &str,
        channel_id: &str,
        tab_id: Option<&str>,
        video_id: Option<&str>,
    ) -> Result<LiveStatusReport, BridgeError> {
        let data = self.call_readonly(&json!({
            "op": "query_status",
            "cdp_url": cdp_url,
            "channel_id": channel_id,
            "tab_id": tab_id,
            "video_id": video_id,
            "keep_alive": true,
        }))?;
        serde_json::from_value(data)
            .map_err(|e| BridgeError::Protocol(format!("invalid query_status response: {e}")))
    }

    fn detach_keep_alive(&mut self) -> Result<(), BridgeError> {
        if self.detached {
            return Ok(());
        }
        self.detached = true;
        let res = self.call_with_timeout(
            &json!({
                "op": "detach",
                "keep_alive": true,
            }),
            DETACH_TIMEOUT,
            &mut || false,
        );
        drop(self.stdin.take());
        self.wait_bounded(Duration::from_secs(2));
        res.map(|_| ())
    }
}

impl Drop for ProcessStudioBridge {
    fn drop(&mut self) {
        if self.timed_out {
            self.kill_and_reap();
        } else if !self.detached {
            let _ = self.detach_keep_alive();
        } else {
            drop(self.stdin.take());
            self.wait_bounded(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_cancel_while_waiting_for_action_response() {
        let cfg = StudioBridgeConfig {
            program: env::var_os("SPOUT_STUDIO_PYTHON")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "python" } else { "python3" })),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                "import json, sys; assert json.loads(sys.stdin.readline())['op'] == 'execute_action'; assert json.loads(sys.stdin.readline())['op'] == 'cancel_action'; print(json.dumps({'ok': False, 'code': 'cancelled'}))".to_string(),
            ],
        };
        let mut bridge = cfg.spawn().expect("spawn cancellable bridge stub");
        let mut polls = 0;
        let result = bridge.call_with_timeout(
            &json!({"op": "execute_action"}),
            Duration::from_secs(3),
            &mut || {
                polls += 1;
                polls > 1
            },
        );
        assert_eq!(result, Err(BridgeError::Cancelled));
    }

    #[test]
    fn readonly_call_times_out_and_reaps_hung_bridge_with_stderr_context() {
        let cfg = StudioBridgeConfig {
            program: PathBuf::from(if cfg!(windows) { "python" } else { "python3" }),
            args: vec![
                "-u".to_string(),
                "-c".to_string(),
                "import sys, time; sys.stdin.readline(); sys.stderr.write('waiting for Chrome approval\\n'); sys.stderr.flush(); time.sleep(30)".to_string(),
            ],
        };
        let mut bridge = cfg.spawn().expect("spawn hung python stub");
        let start = Instant::now();
        let err = bridge
            .call_with_timeout(
                &json!({"op": "check_evidence"}),
                Duration::from_millis(200),
                &mut || false,
            )
            .expect_err("hung bridge must time out");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout must return promptly without blocking Drop/wait"
        );
        match err {
            BridgeError::Disconnected(msg) => {
                assert!(msg.contains("timed out"), "unexpected error: {msg}");
                assert!(msg.contains("check_evidence"), "unexpected error: {msg}");
            }
            other => panic!("expected Disconnected timeout error, got {other:?}"),
        }
    }
}
