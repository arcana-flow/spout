#![cfg(feature = "cli")]
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::Url;
use reqwest::blocking::Client;
use serde_json::{Value, json};
use tempfile::TempDir;

const SPOUT_BIN: &str = env!("CARGO_BIN_EXE_spout");

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct MockReply {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockReply {
    fn json(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.into(),
        }
    }

    fn with_header(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
}

type MockHandler = Arc<dyn Fn(&RecordedReq, &str) -> MockReply + Send + Sync>;

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedReq>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(handler: MockHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let base_url = format!("http://{addr}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_ref = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let base_clone = base_url.clone();

        let handle = thread::spawn(move || {
            while !stop_ref.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&handler);
                        let reqs = Arc::clone(&reqs_ref);
                        let base = base_clone.clone();
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let req = read_http_req(&stream);
                            reqs.lock().unwrap().push(req.clone());
                            let reply = h(&req, &base);
                            write_http_reply(stream, reply);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<RecordedReq> {
        self.requests.lock().unwrap().clone()
    }

    fn clear_requests(&self) {
        self.requests.lock().unwrap().clear();
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_req(stream: &TcpStream) -> RecordedReq {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let _ = reader.read_line(&mut request_line);
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body);
    }

    RecordedReq {
        method,
        target,
        headers,
        body,
    }
}

fn write_http_reply(mut stream: TcpStream, reply: MockReply) {
    let mut raw = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.reason,
        reply.body.len()
    );
    for (k, v) in reply.headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str("\r\n");
    let _ = stream.write_all(raw.as_bytes());
    let _ = stream.write_all(reply.body.as_bytes());
    let _ = stream.flush();
}

struct TestEnv {
    home: TempDir,
    base_url: String,
    extra_env: Vec<(String, String)>,
}

impl TestEnv {
    fn new(base_url: &str) -> Self {
        let home = tempfile::tempdir().expect("create tempdir");
        let client_json = json!({
            "installed": {
                "client_id": "mock-client-id",
                "client_secret": "mock-client-secret",
                "auth_uri": format!("{base_url}/auth"),
                "token_uri": format!("{base_url}/token"),
                "youtube_api_base": format!("{base_url}/api")
            }
        });
        fs::write(
            home.path().join("youtube-client.json"),
            serde_json::to_string(&client_json).unwrap(),
        )
        .expect("write client json");

        Self {
            home,
            base_url: base_url.to_string(),
            extra_env: Vec::new(),
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(SPOUT_BIN);
        c.args(args);
        // Let Spout create its state directory with the current user's ownership.
        c.env("SPOUT_HOME", self.home.path().join("state"));
        c.env(
            "SPOUT_YOUTUBE_CLIENT_FILE",
            self.home.path().join("youtube-client.json"),
        );
        c.env(
            "SPOUT_YOUTUBE_UPLOAD_BASE_URL",
            format!("{}/upload", self.base_url),
        );
        c.env(
            "SPOUT_YOUTUBE_API_BASE_URL",
            format!("{}/api", self.base_url),
        );
        c.env(
            "SPOUT_YOUTUBE_PARTNER_BASE_URL",
            format!("{}/partner", self.base_url),
        );
        c.env("SPOUT_YOUTUBE_RETRY_BASE_DELAY_MS", "5");
        for (k, v) in &self.extra_env {
            c.env(k, v);
        }
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run spout")
    }

    fn run_with_env(&self, args: &[&str], overrides: &[(&str, &str)]) -> Output {
        let mut c = self.cmd(args);
        for (k, v) in overrides {
            c.env(k, v);
        }
        c.output().expect("run spout with overrides")
    }

    fn login_channel(&self, channel_id: Option<&str>, partner: bool) {
        let mut args = vec!["auth", "login", "--json", "--timeout-secs", "10"];
        if partner {
            args.push("--partner");
        }
        if let Some(cid) = channel_id {
            args.push("--channel-id");
            args.push(cid);
        }

        let out = self.run(&args);
        assert!(
            out.status.success(),
            "auth login --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let ready = parse_single_json(&out.stdout);
        let auth_url = ready["authorization_url"]
            .as_str()
            .expect("authorization_url");
        let parsed = Url::parse(auth_url).expect("parse authorization_url");
        let params: HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if partner {
            assert!(params["scope"].contains("youtubepartner"));
        }

        let callback_url = format!(
            "{}?code=code-for-{}&state={}",
            params["redirect_uri"],
            channel_id.unwrap_or("default"),
            params["state"]
        );
        let resp = Client::new()
            .get(&callback_url)
            .send()
            .expect("hit callback");
        assert_eq!(resp.status(), 200);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let list_out = self.run(&["auth", "list", "--json"]);
            assert!(list_out.status.success());
            let list_json = parse_single_json(&list_out.stdout);
            let channels = list_json["channels"].as_array().unwrap();
            let found = match channel_id {
                Some(cid) => channels.iter().any(|c| c["id"] == cid),
                None => !channels.is_empty(),
            };
            if found {
                break;
            }
            assert!(Instant::now() < deadline, "channel did not persist in time");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn parse_single_json(bytes: &[u8]) -> Value {
    let text = std::str::from_utf8(bytes).expect("utf-8 stdout");
    let trimmed = text.trim();
    assert!(!trimmed.is_empty(), "expected JSON document, got empty");
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    let first = stream
        .next()
        .expect("missing JSON document")
        .expect("invalid JSON document");
    assert!(
        stream.next().is_none(),
        "expected single JSON document on stdout, got multiple: {trimmed}"
    );
    first
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(&path, bytes).expect("write file");
    path
}

fn standard_oauth_reply(req: &RecordedReq, channels_json: &str) -> Option<MockReply> {
    if req.method == "POST" && req.target == "/token" {
        let body = String::from_utf8_lossy(&req.body);
        let parsed = Url::parse(&format!("http://localhost/?{body}")).unwrap();
        let code = parsed
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| "default".to_string());
        let token = format!("tok-{code}");
        return Some(MockReply::json(
            200,
            "OK",
            json!({
                "access_token": token,
                "refresh_token": format!("ref-{code}"),
                "expires_in": 3600,
                "scope": "https://www.googleapis.com/auth/youtube.upload https://www.googleapis.com/auth/youtubepartner"
            })
            .to_string(),
        ));
    }
    if req.method == "GET" && req.target.starts_with("/api/channels") {
        return Some(MockReply::json(200, "OK", channels_json));
    }
    None
}

#[test]
fn cli_version_and_help_hide_internal_workers() {
    let version = Command::new(SPOUT_BIN)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(version.status.success());
    let ver_out = String::from_utf8_lossy(&version.stdout);
    assert!(ver_out.contains("spout"));
    assert!(ver_out.contains(env!("CARGO_PKG_VERSION")));

    let help = Command::new(SPOUT_BIN)
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("auth"));
    assert!(help_out.contains("upload"));
    assert!(help_out.contains("jobs"));
    assert!(!help_out.contains("_auth-worker"));
    assert!(!help_out.contains("_queue-worker"));
}

#[test]
fn auth_login_json_detached_worker_handshake_and_auth_list() {
    let server = MockServer::start(Arc::new(|req, _| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_DETACHED_1","snippet":{"title":"Studio Main"}}]}"#,
        ) {
            return reply;
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_DETACHED_1"), true);

    let list_json_out = env.run(&["auth", "list", "--json"]);
    assert!(list_json_out.status.success());
    let list_json = parse_single_json(&list_json_out.stdout);
    assert_eq!(
        list_json,
        json!({
            "channels": [{ "id": "UC_DETACHED_1", "name": "Studio Main" }]
        })
    );

    let list_text_out = env.run(&["auth", "list"]);
    assert!(list_text_out.status.success());
    let text = String::from_utf8_lossy(&list_text_out.stdout);
    assert!(text.contains("UC_DETACHED_1\tStudio Main"));
}

#[test]
fn channel_selection_by_exact_id_unique_name_and_ambiguous_name_rejection() {
    let server = MockServer::start(Arc::new(|req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[
                {"id":"UC_DUP_1","snippet":{"title":"Shared Name"}},
                {"id":"UC_DUP_2","snippet":{"title":"Shared Name"}},
                {"id":"UC_UNIQ","snippet":{"title":"Unique One"}}
            ]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            let auth_hdr = req
                .headers
                .get("authorization")
                .cloned()
                .unwrap_or_default();
            let vid = if auth_hdr.contains("UC_DUP_2") {
                "vid_dup2"
            } else {
                "vid_uniq"
            };
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess/{vid}"));
        }
        if req.method == "PUT"
            && let Some(vid) = req.target.strip_prefix("/upload/sess/")
        {
            let cid = if vid == "vid_dup2" {
                "UC_DUP_2"
            } else {
                "UC_UNIQ"
            };
            return MockReply::json(
                200,
                "OK",
                json!({"id": vid, "snippet": {"channelId": cid}}).to_string(),
            );
        }
        if req.method == "PATCH" && req.target.starts_with("/partner/videoAdvertisingOptions/") {
            return MockReply::json(200, "OK", "{}");
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_DUP_1"), false);
    env.login_channel(Some("UC_DUP_2"), false);
    env.login_channel(Some("UC_UNIQ"), false);

    let video = write_file(env.home.path(), "clips/sample.mp4", b"video-data");
    server.clear_requests();

    // Ambiguous name must fail before touching network.
    let ambig = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--channel",
        "Shared Name",
        "--json",
    ]);
    assert!(!ambig.status.success());
    let err_json = parse_single_json(&ambig.stderr);
    assert!(err_json["error"].as_str().unwrap().contains("ambiguous"));
    assert!(server.requests().is_empty());

    // Exact ID selects UC_DUP_2.
    let by_id = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--channel",
        "UC_DUP_2",
        "--json",
    ]);
    assert!(by_id.status.success());
    let by_id_json = parse_single_json(&by_id.stdout);
    assert_eq!(by_id_json["route"], "api");
    assert_eq!(by_id_json["video_id"], "vid_dup2");

    // Unique name selects UC_UNIQ.
    let by_name = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--channel",
        "Unique One",
        "--json",
    ]);
    assert!(by_name.status.success());
    assert_eq!(parse_single_json(&by_name.stdout)["video_id"], "vid_uniq");
}

#[test]
fn foreground_upload_and_partner_content_owner_ad_slots() {
    let server = MockServer::start(Arc::new(|req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_FG","snippet":{"title":"FG Channel"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            assert!(req.target.contains("onBehalfOfContentOwner=owner-env"));
            assert!(req.target.contains("onBehalfOfContentOwnerChannel=UC_FG"));
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_fg"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_fg" {
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_fg_1","snippet":{"channelId":"UC_FG"}}"#,
            );
        }
        if req.method == "POST" && req.target.starts_with("/upload/thumbnails/set") {
            assert!(req.target.contains("videoId=vid_fg_1"));
            assert!(req.target.contains("onBehalfOfContentOwner=owner-env"));
            return MockReply::json(200, "OK", r#"{"items":[{}]}"#);
        }
        if req.method == "PATCH"
            && req.target
                == "/partner/videoAdvertisingOptions/vid_fg_1?onBehalfOfContentOwner=owner-env"
        {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["autoGeneratedBreaks"], false);
            assert_eq!(body["adBreaks"][0]["midrollSeconds"], 15);
            assert_eq!(body["adBreaks"][1]["midrollSeconds"], 90);
            return MockReply::json(
                200,
                "OK",
                r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#,
            );
        }
        if req.method == "GET"
            && req
                .target
                .starts_with("/api/videos?part=status&id=vid_fg_1")
        {
            assert!(req.target.contains("onBehalfOfContentOwner=owner-env"));
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_fg_1","status":{"privacyStatus":"private"}}]}"#,
            );
        }
        if req.method == "PUT" && req.target.starts_with("/api/videos?part=status") {
            assert!(req.target.contains("onBehalfOfContentOwner=owner-env"));
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["status"]["privacyStatus"], "unlisted");
            return MockReply::json(200, "OK", r#"{"id":"vid_fg_1"}"#);
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_FG"), true);

    let sub = env.home.path().join("nested/sub");
    fs::create_dir_all(&sub).unwrap();
    let video = write_file(env.home.path(), "nested/clip.mp4", b"fg-video-bytes");
    let thumb = write_file(env.home.path(), "nested/thumb.png", b"png-bytes");

    let mut cmd = env.cmd(&[
        "upload",
        "../clip.mp4",
        "--api",
        "--thumbnail",
        "../thumb.png",
        "--visibility",
        "unlisted",
        "--ad-slot",
        "15",
        "--ad-slot",
        "90",
        "--json",
    ]);
    cmd.current_dir(&sub);
    cmd.env("SPOUT_YOUTUBE_CONTENT_OWNER", "owner-env");
    let out = cmd.output().expect("run foreground upload");
    assert!(
        out.status.success(),
        "foreground upload failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let parsed = parse_single_json(&out.stdout);
    let fg_job_id = parsed["job_id"].as_str().unwrap().to_string();
    assert_eq!(parsed["job"]["mode"], "foreground");
    assert_eq!(parsed["job"]["status"], "succeeded");
    assert_eq!(parsed["next_stage"], Value::Null);
    assert_eq!(parsed["video_id"], "vid_fg_1");
    assert_eq!(
        parsed["studio_url"],
        "https://studio.youtube.com/video/vid_fg_1/edit"
    );
    assert_eq!(parsed["job"]["progress"]["acknowledged_bytes"], 14);
    assert_eq!(parsed["job"]["progress"]["total_bytes"], 14);
    assert_eq!(
        parsed["job"]["payload"]["snapshots"]["video"]["canonical_path"],
        fs::canonicalize(&video).unwrap().to_str().unwrap()
    );
    assert_eq!(
        parsed["job"]["payload"]["snapshots"]["thumbnail"]["canonical_path"],
        fs::canonicalize(&thumb).unwrap().to_str().unwrap()
    );

    let inspect_text = env.run(&["jobs", "inspect", &fg_job_id]);
    assert!(inspect_text.status.success());
    assert!(
        !String::from_utf8_lossy(&inspect_text.stdout).contains("Next stage:"),
        "succeeded job must not show pending Next stage in text output"
    );
}

#[test]
fn background_upload_worker_ready_progress_and_wait() {
    let chunk_size = 256 * 1024;
    let total_size = chunk_size + 1024;
    let payload_bytes = vec![0x5Au8; total_size];

    let server = MockServer::start(Arc::new(move |req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_BG","snippet":{"title":"BG Channel"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_bg"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_bg" {
            let range = req
                .headers
                .get("content-range")
                .cloned()
                .unwrap_or_default();
            if range.starts_with("bytes 0-") {
                let end = chunk_size - 1;
                return MockReply::json(308, "Resume Incomplete", "")
                    .with_header("Range", format!("bytes=0-{end}"));
            }
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_bg_1","snippet":{"channelId":"UC_BG"}}"#,
            );
        }
        if req.method == "PATCH" && req.target == "/partner/videoAdvertisingOptions/vid_bg_1" {
            return MockReply::json(
                200,
                "OK",
                r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#,
            );
        }
        if req.method == "GET" && req.target == "/api/videos?part=status&id=vid_bg_1" {
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_bg_1","status":{"privacyStatus":"private"}}]}"#,
            );
        }
        if req.method == "PUT" && req.target == "/api/videos?part=status" {
            return MockReply::json(200, "OK", r#"{"id":"vid_bg_1"}"#);
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_BG"), true);

    let video = write_file(env.home.path(), "bg.mp4", &payload_bytes);
    let submit_out = env.run_with_env(
        &[
            "upload",
            video.to_str().unwrap(),
            "--api",
            "--background",
            "--visibility",
            "public",
            "--json",
        ],
        &[("SPOUT_YOUTUBE_CHUNK_SIZE", &chunk_size.to_string())],
    );
    assert!(
        submit_out.status.success(),
        "bg submit failed: {}",
        String::from_utf8_lossy(&submit_out.stderr)
    );
    let queued = parse_single_json(&submit_out.stdout);
    let job_id = queued["job_id"].as_str().unwrap().to_string();
    assert_eq!(queued["saved"], true);
    assert_eq!(queued["queue_state"], "ready");

    let wait_out = env.run(&["jobs", "wait", &job_id, "--json"]);
    assert!(wait_out.status.success());
    let done = parse_single_json(&wait_out.stdout);
    assert_eq!(done["job"]["status"], "succeeded");
    assert_eq!(done["video_id"], "vid_bg_1");
    assert_eq!(done["job"]["progress"]["acknowledged_bytes"], total_size);
    assert_eq!(done["job"]["progress"]["total_bytes"], total_size);

    let list_out = env.run(&["jobs", "list", "--json"]);
    assert!(list_out.status.success());
    let list_json = parse_single_json(&list_out.stdout);
    assert_eq!(list_json["jobs"].as_array().unwrap().len(), 1);
}

#[test]
fn background_upload_and_retry_return_saved_id_when_worker_fails_to_start() {
    let server = MockServer::start(Arc::new(|req, _| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_IDLE","snippet":{"title":"Idle Channel"}}]}"#,
        ) {
            return reply;
        }
        MockReply::json(500, "Internal Server Error", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_IDLE"), false);
    let video = write_file(env.home.path(), "idle.mp4", b"idle-video");

    let out = env.run_with_env(
        &[
            "upload",
            video.to_str().unwrap(),
            "--api",
            "--background",
            "--json",
        ],
        &[(
            "SPOUT_QUEUE_WORKER_BIN",
            "/nonexistent/spout-missing-worker",
        )],
    );
    assert!(!out.status.success());
    let saved = parse_single_json(&out.stdout);
    let job_id = saved["job_id"].as_str().unwrap().to_string();
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["queue_state"], "idle");
    assert_eq!(saved["worker"]["status"], "idle");

    let inspect = env.run(&["jobs", "inspect", &job_id, "--json"]);
    assert!(inspect.status.success());
    assert_eq!(
        parse_single_json(&inspect.stdout)["job"]["status"],
        "queued"
    );

    // Cancel queued job, then retry with failing worker -> returns saved retry job_id.
    let cancel = env.run(&["jobs", "cancel", &job_id, "--json"]);
    assert!(cancel.status.success());
    assert_eq!(
        parse_single_json(&cancel.stdout)["job"]["status"],
        "cancelled"
    );

    let retry_idle = env.run_with_env(
        &["jobs", "retry", &job_id, "--json"],
        &[(
            "SPOUT_QUEUE_WORKER_BIN",
            "/nonexistent/spout-missing-worker",
        )],
    );
    assert!(!retry_idle.status.success());
    let retry_saved = parse_single_json(&retry_idle.stdout);
    assert_eq!(retry_saved["saved"], true);
    assert_eq!(retry_saved["queue_state"], "idle");
    assert_eq!(retry_saved["retry_of"], job_id);
    assert_ne!(retry_saved["job_id"], job_id);
}

#[test]
fn source_snapshot_verification_fails_before_execution_when_file_changes() {
    let server = MockServer::start(Arc::new(|req, _| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_SNAP","snippet":{"title":"Snap Channel"}}]}"#,
        ) {
            return reply;
        }
        MockReply::json(500, "Unexpected", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_SNAP"), false);
    let video = write_file(env.home.path(), "snap.mp4", b"original-bytes");

    let queued = env.run_with_env(
        &[
            "upload",
            video.to_str().unwrap(),
            "--api",
            "--background",
            "--json",
        ],
        &[(
            "SPOUT_QUEUE_WORKER_BIN",
            "/nonexistent/spout-missing-worker",
        )],
    );
    let job_id = parse_single_json(&queued.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    fs::write(&video, b"modified-after-submit-bytes").unwrap();
    server.clear_requests();

    // Run worker directly to execute the queued job after source modification.
    let worker = env.run(&["_queue-worker"]);
    assert!(worker.status.success());

    let done = parse_single_json(&env.run(&["jobs", "inspect", &job_id, "--json"]).stdout);
    assert_eq!(done["job"]["status"], "failed");
    assert!(
        done["job"]["error"]
            .as_str()
            .unwrap()
            .contains("changed since submission")
    );
    assert!(server.requests().is_empty());
}

#[test]
fn partial_retry_resumes_from_specific_phase_and_preserves_byte_progress() {
    let fail_ads = Arc::new(AtomicBool::new(true));
    let fail_ads_ref = Arc::clone(&fail_ads);

    let server = MockServer::start(Arc::new(move |req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_PARTIAL","snippet":{"title":"Partial Channel"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_part"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_part" {
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_part_1","snippet":{"channelId":"UC_PARTIAL"}}"#,
            );
        }
        if req.method == "POST" && req.target.starts_with("/upload/thumbnails/set") {
            return MockReply::json(200, "OK", r#"{"items":[{}]}"#);
        }
        if req.method == "PATCH" && req.target == "/partner/videoAdvertisingOptions/vid_part_1" {
            if fail_ads_ref.load(Ordering::SeqCst) {
                return MockReply::json(500, "Internal Server Error", r#"{"error":"boom"}"#);
            }
            return MockReply::json(
                200,
                "OK",
                r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#,
            );
        }
        if req.method == "GET"
            && req
                .target
                .starts_with("/api/videos?part=snippet&id=vid_part_1")
        {
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_part_1","snippet":{"channelId":"UC_PARTIAL"}}]}"#,
            );
        }
        if req.method == "GET" && req.target == "/api/videos?part=status&id=vid_part_1" {
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_part_1","status":{"privacyStatus":"private"}}]}"#,
            );
        }
        if req.method == "PUT" && req.target == "/api/videos?part=status" {
            return MockReply::json(200, "OK", r#"{"id":"vid_part_1"}"#);
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_PARTIAL"), true);

    let video = write_file(env.home.path(), "partial.mp4", b"0123456789abcdef");
    let thumb = write_file(env.home.path(), "partial.jpg", b"jpg-bytes");

    let fg = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--thumbnail",
        thumb.to_str().unwrap(),
        "--ad-slot",
        "25",
        "--visibility",
        "public",
        "--json",
    ]);
    assert!(!fg.status.success());
    let partial = parse_single_json(&fg.stdout);
    let job1_id = partial["job_id"].as_str().unwrap().to_string();
    assert_eq!(partial["job"]["status"], "partial");
    assert_eq!(partial["video_id"], "vid_part_1");
    assert_eq!(partial["next_stage"], "ads");
    assert_eq!(partial["job"]["progress"]["acknowledged_bytes"], 16);
    assert_eq!(partial["job"]["progress"]["total_bytes"], 16);

    // Retry from Ads stage; verify video upload and thumbnail are NOT re-executed.
    fail_ads.store(false, Ordering::SeqCst);
    server.clear_requests();

    let retry_out = env.run(&["jobs", "retry", &job1_id, "--json"]);
    assert!(retry_out.status.success());
    let retry_id = parse_single_json(&retry_out.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let wait_out = env.run(&["jobs", "wait", &retry_id, "--json"]);
    assert!(wait_out.status.success());
    let done = parse_single_json(&wait_out.stdout);
    assert_eq!(done["job"]["status"], "succeeded");
    assert_eq!(done["video_id"], "vid_part_1");
    assert_eq!(done["job"]["progress"]["acknowledged_bytes"], 16);
    assert_eq!(done["job"]["progress"]["total_bytes"], 16);

    let reqs = server.requests();
    assert!(!reqs.iter().any(|r| r.target.starts_with("/upload/videos")));
    assert!(
        !reqs
            .iter()
            .any(|r| r.target.starts_with("/upload/thumbnails/set"))
    );
    assert!(
        reqs.iter()
            .any(|r| r.method == "PATCH"
                && r.target == "/partner/videoAdvertisingOptions/vid_part_1")
    );
    assert!(
        reqs.iter()
            .any(|r| r.method == "PUT" && r.target == "/api/videos?part=status")
    );

    let inspect = parse_single_json(&env.run(&["jobs", "inspect", &retry_id, "--json"]).stdout);
    assert_eq!(inspect["lineage"], json!([job1_id, retry_id]));
}

#[test]
fn unconfirmed_retry_requires_checked_reconciliation_no_video_and_verified_id() {
    let return_ambiguous = Arc::new(AtomicBool::new(true));
    let ambig_ref = Arc::clone(&return_ambiguous);
    let chunk_size = 256 * 1024;
    let total_size = chunk_size + 12;
    let payload_bytes = vec![0x33u8; total_size];

    let server = MockServer::start(Arc::new(move |req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_UNCONF","snippet":{"title":"Unconf Channel"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_unc"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_unc" {
            let range = req
                .headers
                .get("content-range")
                .cloned()
                .unwrap_or_default();
            if range.starts_with("bytes 0-") {
                let end = chunk_size - 1;
                return MockReply::json(308, "Resume Incomplete", "")
                    .with_header("Range", format!("bytes=0-{end}"));
            }
            if ambig_ref.load(Ordering::SeqCst) {
                return MockReply::json(503, "Service Unavailable", "try later");
            }
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_fresh_1","snippet":{"channelId":"UC_UNCONF"}}"#,
            );
        }
        if req.method == "GET" && req.target.starts_with("/api/videos?") {
            let parsed = Url::parse(&format!("http://localhost{}", req.target)).unwrap();
            let id = parsed
                .query_pairs()
                .find(|(k, _)| k == "id")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_else(|| "vid_verified_9".to_string());
            let part = parsed
                .query_pairs()
                .find(|(k, _)| k == "part")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            if part == "snippet" {
                return MockReply::json(
                    200,
                    "OK",
                    json!({"items":[{"id": id, "snippet":{"channelId":"UC_UNCONF"}}]}).to_string(),
                );
            }
            return MockReply::json(
                200,
                "OK",
                json!({"items":[{"id": id, "status":{"privacyStatus":"private"}}]}).to_string(),
            );
        }
        if req.method == "PATCH" && req.target.starts_with("/partner/videoAdvertisingOptions/") {
            return MockReply::json(200, "OK", "{}");
        }
        if req.method == "PUT" && req.target == "/api/videos?part=status" {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            return MockReply::json(200, "OK", json!({"id": body["id"]}).to_string());
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_UNCONF"), true);
    let video = write_file(env.home.path(), "unconf.mp4", &payload_bytes);

    let run_unconfirmed = || -> String {
        let out = env.run_with_env(
            &[
                "upload",
                video.to_str().unwrap(),
                "--api",
                "--visibility",
                "unlisted",
                "--json",
            ],
            &[("SPOUT_YOUTUBE_CHUNK_SIZE", &chunk_size.to_string())],
        );
        assert!(!out.status.success());
        let parsed = parse_single_json(&out.stdout);
        assert_eq!(parsed["job"]["status"], "failed");
        assert_eq!(parsed["job"]["creation"]["state"], "unconfirmed");
        assert_eq!(parsed["job"]["progress"]["acknowledged_bytes"], chunk_size);
        parsed["job_id"].as_str().unwrap().to_string()
    };

    let job_a = run_unconfirmed();
    let job_b = run_unconfirmed();

    // Plain retry without reconciliation flags must be refused.
    let plain_retry = env.run(&["jobs", "retry", &job_a, "--json"]);
    assert!(!plain_retry.status.success());
    assert!(
        parse_single_json(&plain_retry.stderr)["error"]
            .as_str()
            .unwrap()
            .contains("unconfirmed")
    );

    // Case A: --confirmed-no-video re-uploads from scratch.
    return_ambiguous.store(false, Ordering::SeqCst);
    server.clear_requests();
    let retry_no_vid = env.run_with_env(
        &["jobs", "retry", &job_a, "--confirmed-no-video", "--json"],
        &[("SPOUT_YOUTUBE_CHUNK_SIZE", &chunk_size.to_string())],
    );
    assert!(retry_no_vid.status.success());
    let retry_a_id = parse_single_json(&retry_no_vid.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done_a = parse_single_json(&env.run(&["jobs", "wait", &retry_a_id, "--json"]).stdout);
    assert_eq!(done_a["job"]["status"], "succeeded");
    assert_eq!(done_a["video_id"], "vid_fresh_1");
    assert_eq!(done_a["job"]["progress"]["acknowledged_bytes"], total_size);
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.target.starts_with("/upload/videos"))
    );

    // Case B: --verified-video-id skips video upload, verifies channel, preserves byte progress,
    // and completes post-upload.
    server.clear_requests();
    let retry_verified = env.run(&[
        "jobs",
        "retry",
        &job_b,
        "--verified-video-id",
        "vid_verified_9",
        "--json",
    ]);
    assert!(retry_verified.status.success());
    let retry_b_id = parse_single_json(&retry_verified.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done_b = parse_single_json(&env.run(&["jobs", "wait", &retry_b_id, "--json"]).stdout);
    assert_eq!(done_b["job"]["status"], "succeeded");
    assert_eq!(done_b["video_id"], "vid_verified_9");
    assert_eq!(done_b["job"]["progress"]["acknowledged_bytes"], chunk_size);
    assert_eq!(done_b["job"]["progress"]["total_bytes"], total_size);
    assert!(
        !server
            .requests()
            .iter()
            .any(|r| r.target.starts_with("/upload/videos"))
    );
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.method == "PUT" && r.target == "/api/videos?part=status")
    );
}

#[test]
fn blocked_wrong_channel_job_preserves_video_id_and_refuses_retry_and_publish() {
    let server = MockServer::start(Arc::new(|req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_EXPECTED","snippet":{"title":"Expected"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_blk"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_blk" {
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_wrong_7","snippet":{"channelId":"UC_WRONG"}}"#,
            );
        }
        MockReply::json(500, "Must Not Publish", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_EXPECTED"), true);
    let video = write_file(env.home.path(), "blocked.mp4", b"blocked-bytes");
    let thumb = write_file(env.home.path(), "blocked.png", b"png");

    let out = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--thumbnail",
        thumb.to_str().unwrap(),
        "--visibility",
        "public",
        "--json",
    ]);
    assert!(!out.status.success());
    let blocked = parse_single_json(&out.stdout);
    let job_id = blocked["job_id"].as_str().unwrap().to_string();
    assert_eq!(blocked["job"]["status"], "failed");
    assert_eq!(blocked["blocked"], true);
    assert_eq!(blocked["video_id"], "vid_wrong_7");
    assert_eq!(
        blocked["studio_url"],
        "https://studio.youtube.com/video/vid_wrong_7/edit"
    );

    // Zero post-upload mutations allowed.
    let reqs = server.requests();
    assert!(
        !reqs
            .iter()
            .any(|r| r.target.starts_with("/upload/thumbnails/set"))
    );
    assert!(
        !reqs
            .iter()
            .any(|r| r.target.starts_with("/partner/videoAdvertisingOptions"))
    );
    assert!(
        !reqs
            .iter()
            .any(|r| r.method == "PUT" && r.target.starts_with("/api/videos"))
    );

    // Plain and checked retries must all be refused without queuing or hitting remote APIs.
    server.clear_requests();
    for (extra, expected_substr) in [
        (vec![], "blocked"),
        (
            vec!["--confirmed-no-video"],
            "already has known creation id",
        ),
        (vec!["--verified-video-id", "vid_wrong_7"], "blocked"),
    ] {
        let mut args = vec!["jobs", "retry", &job_id, "--json"];
        args.extend(extra);
        let retry = env.run(&args);
        assert!(!retry.status.success());
        let err = parse_single_json(&retry.stderr);
        let msg = err["error"].as_str().unwrap();
        assert!(
            msg.contains(expected_substr),
            "unexpected retry error: {msg}"
        );
    }
    assert!(server.requests().is_empty());
    assert_eq!(
        parse_single_json(&env.run(&["jobs", "list", "--json"]).stdout)["jobs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn subprocess_cancellation_preserves_existing_video_id_and_allows_resume() {
    let (thumb_tx, thumb_rx) = mpsc::channel::<()>();
    let thumb_tx = Mutex::new(Some(thumb_tx));
    let thumb_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let thumb_gate_srv = Arc::clone(&thumb_gate);

    let server = MockServer::start(Arc::new(move |req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_CANCEL","snippet":{"title":"Cancel Channel"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_can"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_can" {
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_can_1","snippet":{"channelId":"UC_CANCEL"}}"#,
            );
        }
        if req.method == "POST" && req.target.starts_with("/upload/thumbnails/set") {
            if let Some(tx) = thumb_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let (lock, cvar) = &*thumb_gate_srv;
            let mut open = lock.lock().unwrap();
            while !*open {
                let (next, res) = cvar
                    .wait_timeout(open, Duration::from_secs(5))
                    .expect("condvar wait");
                open = next;
                if res.timed_out() {
                    break;
                }
            }
            return MockReply::json(200, "OK", r#"{"items":[{}]}"#);
        }
        if req.method == "GET"
            && req
                .target
                .starts_with("/api/videos?part=snippet&id=vid_can_1")
        {
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_can_1","snippet":{"channelId":"UC_CANCEL"}}]}"#,
            );
        }
        if req.method == "PATCH" && req.target == "/partner/videoAdvertisingOptions/vid_can_1" {
            return MockReply::json(200, "OK", "{}");
        }
        if req.method == "GET" && req.target == "/api/videos?part=status&id=vid_can_1" {
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_can_1","status":{"privacyStatus":"private"}}]}"#,
            );
        }
        if req.method == "PUT" && req.target == "/api/videos?part=status" {
            return MockReply::json(200, "OK", r#"{"id":"vid_can_1"}"#);
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_CANCEL"), true);
    let video = write_file(env.home.path(), "cancel.mp4", b"cancel-video-bytes");
    let thumb = write_file(env.home.path(), "cancel.png", b"png-bytes");

    let submit_out = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--thumbnail",
        thumb.to_str().unwrap(),
        "--visibility",
        "unlisted",
        "--background",
        "--json",
    ]);
    assert!(submit_out.status.success());
    let job_id = parse_single_json(&submit_out.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Wait until video creation finished and worker is inside thumbnail upload.
    thumb_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker did not reach thumbnail stage");

    let cancel_out = env.run(&["jobs", "cancel", &job_id, "--json"]);
    assert!(cancel_out.status.success());

    {
        let (lock, cvar) = &*thumb_gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    let wait_cancelled = env.run(&["jobs", "wait", &job_id, "--json"]);
    assert!(wait_cancelled.status.success());
    let cancelled = parse_single_json(&wait_cancelled.stdout);
    assert_eq!(cancelled["job"]["status"], "cancelled");
    assert_eq!(cancelled["video_id"], "vid_can_1");
    assert_eq!(cancelled["next_stage"], "ads");
    assert_eq!(cancelled["job"]["progress"]["acknowledged_bytes"], 18);

    let reqs_before_retry = server.requests();
    assert!(
        !reqs_before_retry
            .iter()
            .any(|r| r.target.starts_with("/partner/videoAdvertisingOptions"))
    );
    assert!(
        !reqs_before_retry
            .iter()
            .any(|r| r.method == "PUT" && r.target == "/api/videos?part=status")
    );

    // Retrying the cancelled job finishes remaining Ads + Visibility stages without re-uploading.
    server.clear_requests();
    let retry_out = env.run(&["jobs", "retry", &job_id, "--json"]);
    assert!(retry_out.status.success());
    let retry_id = parse_single_json(&retry_out.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let done = parse_single_json(&env.run(&["jobs", "wait", &retry_id, "--json"]).stdout);
    assert_eq!(done["job"]["status"], "succeeded");
    assert_eq!(done["next_stage"], Value::Null);
    assert_eq!(done["video_id"], "vid_can_1");
    assert_eq!(done["job"]["progress"]["acknowledged_bytes"], 18);
    assert!(
        !server
            .requests()
            .iter()
            .any(|r| r.target.starts_with("/upload/"))
    );
}

#[test]
fn visibility_retry_succeeds_after_removing_video_and_thumbnail_files() {
    let fail_vis = Arc::new(AtomicBool::new(true));
    let fail_vis_ref = Arc::clone(&fail_vis);

    let server = MockServer::start(Arc::new(move |req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_VIS","snippet":{"title":"Vis Channel"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_vis"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_vis" {
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_vis_1","snippet":{"channelId":"UC_VIS"}}"#,
            );
        }
        if req.method == "POST" && req.target.starts_with("/upload/thumbnails/set") {
            return MockReply::json(200, "OK", r#"{"items":[{}]}"#);
        }
        if req.method == "PATCH" && req.target == "/partner/videoAdvertisingOptions/vid_vis_1" {
            return MockReply::json(
                200,
                "OK",
                r#"{"kind":"youtubePartner#videoAdvertisingOption"}"#,
            );
        }
        if req.method == "GET"
            && req
                .target
                .starts_with("/api/videos?part=snippet&id=vid_vis_1")
        {
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_vis_1","snippet":{"channelId":"UC_VIS"}}]}"#,
            );
        }
        if req.method == "GET" && req.target == "/api/videos?part=status&id=vid_vis_1" {
            return MockReply::json(
                200,
                "OK",
                r#"{"items":[{"id":"vid_vis_1","status":{"privacyStatus":"private"}}]}"#,
            );
        }
        if req.method == "PUT" && req.target == "/api/videos?part=status" {
            if fail_vis_ref.load(Ordering::SeqCst) {
                return MockReply::json(500, "Internal Server Error", r#"{"error":"vis boom"}"#);
            }
            return MockReply::json(200, "OK", r#"{"id":"vid_vis_1"}"#);
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_VIS"), true);
    let video = write_file(env.home.path(), "vis.mp4", b"visibility-video");
    let thumb = write_file(env.home.path(), "vis.jpg", b"visibility-thumb");

    let first = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--thumbnail",
        thumb.to_str().unwrap(),
        "--visibility",
        "public",
        "--json",
    ]);
    assert!(!first.status.success());
    let first_json = parse_single_json(&first.stdout);
    let job_id = first_json["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_json["job"]["status"], "partial");
    assert_eq!(first_json["next_stage"], "visibility");

    // Delete BOTH source files before retrying Visibility stage.
    fs::remove_file(&video).unwrap();
    fs::remove_file(&thumb).unwrap();
    fail_vis.store(false, Ordering::SeqCst);

    let retry = env.run(&["jobs", "retry", &job_id, "--json"]);
    assert!(retry.status.success());
    let retry_id = parse_single_json(&retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let done = parse_single_json(&env.run(&["jobs", "wait", &retry_id, "--json"]).stdout);
    assert_eq!(done["job"]["status"], "succeeded");
    assert_eq!(done["next_stage"], Value::Null);
    assert_eq!(done["video_id"], "vid_vis_1");
    assert_eq!(done["job"]["progress"]["acknowledged_bytes"], 16);
}

#[test]
fn thumbnail_retry_symlink_substitution_preserves_partial_and_skips_network() {
    let server = MockServer::start(Arc::new(|req, base| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_TH","snippet":{"title":"Thumb Channel"}}]}"#,
        ) {
            return reply;
        }
        if req.method == "POST" && req.target.starts_with("/upload/videos") {
            return MockReply::json(200, "OK", "")
                .with_header("Location", format!("{base}/upload/sess_th"));
        }
        if req.method == "PUT" && req.target == "/upload/sess_th" {
            return MockReply::json(
                200,
                "OK",
                r#"{"id":"vid_th_1","snippet":{"channelId":"UC_TH"}}"#,
            );
        }
        if req.method == "POST" && req.target.starts_with("/upload/thumbnails/set") {
            return MockReply::json(500, "Internal Server Error", r#"{"error":"thumb fail"}"#);
        }
        MockReply::json(500, "Unexpected", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_TH"), false);
    let video = write_file(env.home.path(), "th.mp4", b"thumb-video");
    let thumb = write_file(env.home.path(), "th.png", b"png-bytes");

    let first = env.run(&[
        "upload",
        video.to_str().unwrap(),
        "--api",
        "--thumbnail",
        thumb.to_str().unwrap(),
        "--json",
    ]);
    assert!(!first.status.success());
    let first_json = parse_single_json(&first.stdout);
    let job_id = first_json["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_json["job"]["status"], "partial");
    assert_eq!(first_json["next_stage"], "thumbnail");

    // Replace thumbnail with a symlink (or remove on non-unix) and delete video.
    fs::remove_file(&video).unwrap();
    #[cfg(unix)]
    {
        let decoy = write_file(env.home.path(), "decoy.png", b"png-bytes");
        fs::remove_file(&thumb).unwrap();
        std::os::unix::fs::symlink(&decoy, &thumb).unwrap();
    }
    #[cfg(not(unix))]
    {
        fs::remove_file(&thumb).unwrap();
    }

    server.clear_requests();
    let retry = env.run(&["jobs", "retry", &job_id, "--json"]);
    assert!(retry.status.success());
    let retry_id = parse_single_json(&retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let wait_res = parse_single_json(&env.run(&["jobs", "wait", &retry_id, "--json"]).stdout);
    assert_eq!(wait_res["job"]["status"], "partial");
    assert_eq!(wait_res["video_id"], "vid_th_1");
    assert_eq!(wait_res["next_stage"], "thumbnail");
    assert_eq!(wait_res["job"]["progress"]["acknowledged_bytes"], 11);
    assert!(server.requests().is_empty());
}

#[test]
fn auth_worker_early_failures_emit_json_and_unrelated_env_does_not_break_commands() {
    let home = tempfile::tempdir().unwrap();
    let base_cmd = |args: &[&str], extra: &[(&str, &str)]| -> Output {
        let mut c = Command::new(SPOUT_BIN);
        c.args(args);
        c.env("SPOUT_HOME", home.path());
        for (k, v) in extra {
            c.env(k, v);
        }
        c.output().expect("run spout")
    };

    // Unrelated bad upload/queue env vars must not break auth list or jobs list.
    let auth_list = base_cmd(
        &["auth", "list", "--json"],
        &[
            ("SPOUT_YOUTUBE_CHUNK_SIZE", "not-a-number"),
            ("SPOUT_QUEUE_WORKER_READY_TIMEOUT_MS", "0"),
        ],
    );
    assert!(auth_list.status.success());
    assert_eq!(
        parse_single_json(&auth_list.stdout),
        json!({"channels": []})
    );

    let jobs_list = base_cmd(
        &["jobs", "list", "--json"],
        &[("SPOUT_YOUTUBE_RETRY_BASE_DELAY_MS", "999999")],
    );
    assert!(jobs_list.status.success());
    assert_eq!(parse_single_json(&jobs_list.stdout), json!({"jobs": []}));

    // All early _auth-worker validation errors must write single JSON error document to stdout.
    for args in [
        vec!["_auth-worker", "--timeout-ms", "0"],
        vec!["_auth-worker", "--timeout-ms", "999999999"],
        vec!["_auth-worker", "--channel-id", "   "],
    ] {
        let out = base_cmd(&args, &[]);
        assert!(!out.status.success());
        let doc = parse_single_json(&out.stdout);
        assert!(doc["error"].as_str().is_some_and(|s| !s.is_empty()));
    }

    // Out-of-bounds auth login timeout is rejected before spawning/waiting.
    let bad_login = base_cmd(
        &["auth", "login", "--timeout-secs", "999999999", "--json"],
        &[],
    );
    assert!(!bad_login.status.success());
    assert!(
        parse_single_json(&bad_login.stderr)["error"]
            .as_str()
            .unwrap()
            .contains("between 1 and")
    );

    // Out-of-bounds upload chunk size / worker ready timeout are rejected before creating a job.
    let server = MockServer::start(Arc::new(|req, _| {
        if let Some(reply) = standard_oauth_reply(
            req,
            r#"{"items":[{"id":"UC_BND","snippet":{"title":"Bounds"}}]}"#,
        ) {
            return reply;
        }
        MockReply::json(500, "Unexpected", "{}")
    }));
    let env = TestEnv::new(&server.base_url);
    env.login_channel(Some("UC_BND"), false);
    let video = write_file(env.home.path(), "bounds.mp4", b"bounds");

    let bad_chunk = env.run_with_env(
        &["upload", video.to_str().unwrap(), "--api", "--json"],
        &[("SPOUT_YOUTUBE_CHUNK_SIZE", "999999999999")],
    );
    assert!(!bad_chunk.status.success());
    assert!(
        parse_single_json(&bad_chunk.stderr)["error"]
            .as_str()
            .unwrap()
            .contains("between 1 and")
    );

    let bad_ready_timeout = env.run_with_env(
        &[
            "upload",
            video.to_str().unwrap(),
            "--api",
            "--background",
            "--json",
        ],
        &[("SPOUT_QUEUE_WORKER_READY_TIMEOUT_MS", "0")],
    );
    assert!(!bad_ready_timeout.status.success());
    assert!(
        parse_single_json(&bad_ready_timeout.stderr)["error"]
            .as_str()
            .unwrap()
            .contains("between 1 and")
    );
    assert_eq!(
        parse_single_json(&env.run(&["jobs", "list", "--json"]).stdout)["jobs"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "bounds validation must fail before persisting any job"
    );
}

#[test]
fn bilibili_cookie_login_upload_cover_failure_and_retry() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let preupload_hits = Arc::new(AtomicUsize::new(0));
    let cover_hits = Arc::new(AtomicUsize::new(0));
    let draft_hits = Arc::new(AtomicUsize::new(0));
    let first_page_hits = Arc::new(AtomicUsize::new(0));
    let pre_h = Arc::clone(&preupload_hits);
    let cov_h = Arc::clone(&cover_hits);
    let draft_h = Arc::clone(&draft_hits);
    let first_page_h = Arc::clone(&first_page_hits);

    let server = MockServer::start(Arc::new(move |req, base_url| {
        if req.method == "GET" && req.target.starts_with("/x/space/myinfo") {
            return MockReply::json(
                200,
                "OK",
                r#"{"code":0,"data":{"mid":88888,"name":"BiliUploader"}}"#,
            );
        }
        if req.method == "GET" && req.target.starts_with("/x/vupre/web/archive/pre?") {
            return MockReply::json(
                200,
                "OK",
                r#"{"code":0,"message":"OK","data":{"charging_pay_info":{"upower_auth":1,"upower_level_list":[{"id":"1456895664209634232","upower_title":"Tier","upower_level_str":"Monthly","level_price":3000}]}}}"#,
            );
        }
        if req.method == "GET" && req.target.starts_with("/preupload") {
            pre_h.fetch_add(1, Ordering::SeqCst);
            return MockReply::json(
                200,
                "OK",
                format!(
                    r#"{{"chunk_size":1024,"auth":"upos-auth","endpoint":"{base_url}/upos","biz_id":11,"upos_uri":"upos://ugc/bili_obj_1.mp4"}}"#
                ),
            );
        }
        if req.method == "POST" && req.target.contains("/upos/") && req.target.contains("?uploads")
        {
            return MockReply::json(200, "OK", r#"{"upload_id":"upos-uid-1"}"#);
        }
        if req.method == "PUT" && req.target.contains("/upos/") {
            return MockReply::json(200, "OK", "");
        }
        if req.method == "POST" && req.target.contains("/upos/") && req.target.contains("uploadId=")
        {
            return MockReply::json(200, "OK", r#"{"OK":1}"#);
        }
        if req.method == "POST" && req.target.starts_with("/x/vu/web/cover/up") {
            let n = cov_h.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return MockReply::json(500, "Internal Server Error", "cover temporary failure");
            }
            return MockReply::json(
                200,
                "OK",
                r#"{"code":0,"data":{"url":"https://i0.hdslb.com/bili_cover.jpg"}}"#,
            );
        }
        if req.method == "POST" && req.target.starts_with("/x/vu/web/add/v3") {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            if body["title"] == "Fallback draft" {
                return MockReply::json(
                    400,
                    "Bad Request",
                    r#"{"code":21583,"message":"test rejection"}"#,
                );
            }
            if body["title"] == "Unconfirmed publication" {
                return MockReply::json(
                    500,
                    "Internal Server Error",
                    r#"{"code":21583,"message":"test rejection"}"#,
                );
            }
            assert_ne!(body["title"], "Explicit draft");
            return MockReply::json(
                200,
                "OK",
                r#"{"code":0,"data":{"bvid":"BV1test12345","aid":45678}}"#,
            );
        }
        if req.method == "POST" && req.target.starts_with("/x/vupre/web/draft/add") {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["videos"][0]["cid"], 11);
            assert_eq!(body["videos"][0]["filename"], "bili_obj_1");
            assert!(body["videos"][0].get("pre_command").is_none());
            if body["title"] == "Explicit draft" {
                assert_eq!(body["charging_pay"], 1);
                assert_eq!(body["upower_level_id"], "1456895664209634232");
                assert_eq!(body["preview"]["need_preview"], 0);
            }
            draft_h.fetch_add(1, Ordering::SeqCst);
            return MockReply::json(200, "OK", r#"{"code":0,"message":"OK"}"#);
        }
        if req.method == "GET" && req.target.starts_with("/x/vupre/web/draft/list") {
            if req.target.contains("pn=1") {
                let drafts = if first_page_h.fetch_add(1, Ordering::SeqCst) == 0 {
                    Vec::new()
                } else {
                    (100..120).map(|id| json!({"id":id,"cid":id})).collect()
                };
                return MockReply::json(200, "OK", json!({"code":0,"data":drafts}).to_string());
            }
            assert!(req.target.contains("pn=2"));
            return MockReply::json(
                200,
                "OK",
                r#"{"code":0,"data":[{"id":21,"cid":12},{"id":"42","cid":11}]}"#,
            );
        }
        MockReply::json(404, "Not Found", "{}")
    }));

    let env = TestEnv::new(&server.base_url);
    let cookie_path = write_file(
        env.home.path(),
        "bili-cookies.json",
        br#"{"SESSDATA":"sess-1","bili_jct":"csrf-1","DedeUserID":"88888"}"#,
    );
    let bili_env = [
        ("SPOUT_BILIBILI_MEMBER_BASE_URL", server.base_url.as_str()),
        ("SPOUT_BILIBILI_PASSPORT_BASE_URL", server.base_url.as_str()),
        ("SPOUT_BILIBILI_API_BASE_URL", server.base_url.as_str()),
        (
            "SPOUT_BILIBILI_UPOS_BASE_URL",
            &format!("{}/upos", server.base_url),
        ),
        ("SPOUT_BILIBILI_RETRY_BASE_DELAY_MS", "1"),
    ];
    let bili_env_owned: Vec<(&str, String)> = vec![
        ("SPOUT_BILIBILI_MEMBER_BASE_URL", server.base_url.clone()),
        ("SPOUT_BILIBILI_PASSPORT_BASE_URL", server.base_url.clone()),
        ("SPOUT_BILIBILI_API_BASE_URL", server.base_url.clone()),
        (
            "SPOUT_BILIBILI_UPOS_BASE_URL",
            format!("{}/upos", server.base_url),
        ),
        ("SPOUT_BILIBILI_RETRY_BASE_DELAY_MS", "1".to_string()),
    ];
    let bili_env_refs: Vec<(&str, &str)> = bili_env_owned
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    let _ = bili_env;

    let login_out = env.run_with_env(
        &[
            "auth",
            "login",
            "--platform",
            "bilibili",
            "--cookie-file",
            cookie_path.to_str().unwrap(),
            "--json",
        ],
        &bili_env_refs,
    );
    assert!(
        login_out.status.success(),
        "bilibili login failed: {}",
        String::from_utf8_lossy(&login_out.stderr)
    );
    let login_json = parse_single_json(&login_out.stdout);
    assert_eq!(login_json["channel"]["id"], "88888");
    assert_eq!(login_json["channel"]["name"], "BiliUploader");

    let list_out = env.run(&["auth", "list", "--platform", "bilibili", "--json"]);
    assert!(list_out.status.success());
    assert_eq!(
        parse_single_json(&list_out.stdout),
        json!({"channels": [{"id": "88888", "name": "BiliUploader"}]})
    );

    let video = write_file(env.home.path(), "bili_clip.mp4", b"video-payload-bytes");
    let thumb = write_file(env.home.path(), "bili_cover.jpg", b"cover-bytes");

    // Unlisted visibility is rejected before persisting any job.
    let bad_vis = env.run_with_env(
        &[
            "upload",
            video.to_str().unwrap(),
            "--platform",
            "bilibili",
            "--tid",
            "17",
            "--tag",
            "rust",
            "--visibility",
            "unlisted",
            "--json",
        ],
        &bili_env_refs,
    );
    assert!(!bad_vis.status.success());

    // First upload fails on cover upload; VideoUploaded checkpoint must be preserved.
    let first_out = env.run_with_env(
        &[
            "upload",
            video.to_str().unwrap(),
            "--platform",
            "bilibili",
            "--tid",
            "17",
            "--tag",
            "rust,spout",
            "--visibility",
            "public",
            "--line",
            "bldsa",
            "--thumbnail",
            thumb.to_str().unwrap(),
            "--json",
        ],
        &bili_env_refs,
    );
    assert!(!first_out.status.success());
    let first_view = parse_single_json(&first_out.stdout);
    let job_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["route"], "upos");
    assert_eq!(first_view["job"]["status"], "failed");
    assert_eq!(first_view["job"]["checkpoint"]["stage"], "video_uploaded");
    assert_eq!(first_view["job"]["checkpoint"]["filename"], "bili_obj_1");

    // Retry resumes from VideoUploaded (does not re-run preupload/UPOS), uploads cover, and submits!
    let retry_out = env.run_with_env(&["jobs", "retry", &job_id, "--json"], &bili_env_refs);
    assert!(
        retry_out.status.success(),
        "retry failed: {}",
        String::from_utf8_lossy(&retry_out.stderr)
    );
    let retry_json = parse_single_json(&retry_out.stdout);
    let retry_id = retry_json["job_id"].as_str().unwrap().to_string();

    let wait_out = env.run(&["jobs", "wait", &retry_id, "--json"]);
    assert!(
        wait_out.status.success(),
        "wait failed: {}",
        String::from_utf8_lossy(&wait_out.stderr)
    );
    let wait_json = parse_single_json(&wait_out.stdout);
    assert_eq!(wait_json["job"]["status"], "succeeded");
    assert_eq!(wait_json["video_id"], "BV1test12345");
    assert_eq!(preupload_hits.load(Ordering::SeqCst), 1);
    assert_eq!(cover_hits.load(Ordering::SeqCst), 2);

    let list = env.run_with_env(&["bilibili", "charging-tiers", "--json"], &bili_env_refs);
    assert!(list.status.success());
    assert_eq!(
        parse_single_json(&list.stdout)[0]["id"],
        "1456895664209634232"
    );

    let draft_args = [
        "upload",
        video.to_str().unwrap(),
        "--platform",
        "bilibili",
        "--tid",
        "17",
        "--tag",
        "rust",
        "--visibility",
        "public",
        "--line",
        "bldsa",
        "--json",
    ];
    let mut args = draft_args.to_vec();
    args.extend([
        "--draft",
        "--title",
        "Explicit draft",
        "--charging-tier",
        "999",
    ]);
    let invalid = env.run_with_env(&args, &bili_env_refs);
    assert!(!invalid.status.success());
    assert_eq!(preupload_hits.load(Ordering::SeqCst), 1);

    *args.last_mut().unwrap() = "1456895664209634232";
    let explicit = env.run_with_env(&args, &bili_env_refs);
    assert!(explicit.status.success(), "{:?}", explicit);
    let explicit = parse_single_json(&explicit.stdout);
    assert_eq!(explicit["draft_id"], "42");
    assert_eq!(explicit["job"]["creation"]["state"], "none");

    let mut args = draft_args.to_vec();
    args.extend(["--title", "Fallback draft"]);
    let fallback = env.run_with_env(&args, &bili_env_refs);
    assert!(!fallback.status.success());
    let fallback = parse_single_json(&fallback.stdout);
    assert_eq!(fallback["draft_id"], "42");
    assert_eq!(fallback["job"]["creation"]["state"], "none");
    assert!(fallback["job"]["error"].as_str().unwrap().contains("21583"));
    let id = fallback["job_id"].as_str().unwrap();
    let retry = env.run_with_env(&["jobs", "retry", id, "--json"], &bili_env_refs);
    assert!(!retry.status.success());

    let mut args = draft_args.to_vec();
    args.extend(["--title", "Unconfirmed publication"]);
    let unconfirmed = env.run_with_env(&args, &bili_env_refs);
    assert!(!unconfirmed.status.success());
    let unconfirmed = parse_single_json(&unconfirmed.stdout);
    assert_eq!(unconfirmed["job"]["creation"]["state"], "unconfirmed");
    assert!(unconfirmed.get("draft_id").is_none());
    assert_eq!(first_page_hits.load(Ordering::SeqCst), 3);
    assert_eq!(draft_hits.load(Ordering::SeqCst), 2);
}
