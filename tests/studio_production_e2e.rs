//! Full-stack production-bridge end-to-end integration tests for ADR 0005.
//!
//! Unlike the offline fake-bridge tests in `tests/studio.rs`, every test in this file runs:
//!   REAL `spout` binary
//!   -> REAL `ProcessStudioBridge` (NDJSON stdio + wall-clock timeouts)
//!   -> REAL production `bridge/studio_bridge.py` (NDJSON entry point)
//!   -> REAL JavaScript from `bridge/dom/` executed in `node`
//!      against a persistent, stateful, multi-step asynchronous YouTube Studio DOM!

#![recursion_limit = "256"]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;

use serde_json::{Value, json};
use tempfile::TempDir;

type HttpHandler = Arc<dyn Fn(&str, &str, &str) -> (u16, String) + Send + Sync>;

struct LocalHttpServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LocalHttpServer {
    fn start(handler: HttpHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = vec![0u8; 65536];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req_text = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req_text.lines().next().unwrap_or("");
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let path = parts.next().unwrap_or("/");
                        let body = req_text
                            .split_once("\r\n\r\n")
                            .map(|(_, b)| b)
                            .unwrap_or("");
                        let (status, resp_body) = handler(method, path, body);
                        let reason = match status {
                            200 => "OK",
                            400 => "Bad Request",
                            404 => "Not Found",
                            _ => "Error",
                        };
                        let resp = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                            resp_body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{}", addr.port()),
            stop,
            handle: Some(handle),
        }
    }

    fn cdp_server(browser_label: &str) -> Self {
        let label = browser_label.to_string();
        Self::start(Arc::new(move |_, path, _| {
            if path == "/json/version" {
                (
                    200,
                    json!({
                        "Browser": label,
                        "Protocol-Version": "1.3",
                        "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/e2e-mock"
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        }))
    }
}

impl Drop for LocalHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Persistent Node.js DOM engine that executes the REAL JS strings sent by
/// `bridge/studio_bridge.py` against a realistic multi-step async YouTube Studio DOM.
const NODE_STUDIO_DOM_ENGINE: &str = include_str!("fixtures/studio/workflow_dom.js");

/// Python `browser_use` test shim on PYTHONPATH matching the verified `browser-use==0.13.14`
/// contract (`BrowserSession(cdp_url=..., keep_alive=True)`, `start()`, `new_page()`, `get_pages()`,
/// `get_or_create_cdp_session(target_id=..., focus=False)`, `stop()`). Delegates EVERY `evaluate()`
/// directly to `NODE_STUDIO_DOM_ENGINE` so the real JS from `bridge/dom/` executes!
const BROWSER_USE_NODE_SHIM_PY: &str = include_str!("fixtures/studio/browser_use_shim.py");

struct ProductionE2eHarness {
    dir: TempDir,
    state_file: PathBuf,
    engine_file: PathBuf,
    lifecycle_log: PathBuf,
    py_stubs_dir: PathBuf,
    bridge_script: PathBuf,
}

impl ProductionE2eHarness {
    fn new(initial_state: Value) -> Self {
        let dir = TempDir::new().expect("create temp dir");
        let state_file = dir.path().join("studio_dom_state.json");
        let engine_file = dir.path().join("node_dom_engine.js");
        let lifecycle_log = dir.path().join("lifecycle.jsonl");
        let py_stubs_dir = dir.path().join("py_stubs");
        let py_pkg = py_stubs_dir.join("browser_use");
        fs::create_dir_all(&py_pkg).unwrap();

        fs::write(
            &state_file,
            serde_json::to_string_pretty(&initial_state).unwrap(),
        )
        .unwrap();
        fs::write(&engine_file, NODE_STUDIO_DOM_ENGINE).unwrap();
        fs::write(py_pkg.join("__init__.py"), BROWSER_USE_NODE_SHIM_PY).unwrap();

        let bridge_script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("bridge")
            .join("studio_bridge.py");
        assert!(
            bridge_script.exists(),
            "production bridge/studio_bridge.py must exist"
        );

        Self {
            dir,
            state_file,
            engine_file,
            lifecycle_log,
            py_stubs_dir,
            bridge_script,
        }
    }

    fn write_asset(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    fn read_state(&self) -> Value {
        let raw = fs::read_to_string(&self.state_file).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn mutate_state(&self, mutator: impl FnOnce(&mut Value)) {
        let mut st = self.read_state();
        mutator(&mut st);
        fs::write(&self.state_file, serde_json::to_string_pretty(&st).unwrap()).unwrap();
    }

    fn lifecycle_events(&self) -> Vec<Value> {
        if !self.lifecycle_log.exists() {
            return Vec::new();
        }
        fs::read_to_string(&self.lifecycle_log)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let bin = Path::new(env!("CARGO_BIN_EXE_spout"));
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .env("SPOUT_HOME", self.dir.path().join("state"))
            .env("SPOUT_STUDIO_BRIDGE_PYTHON", "python3")
            .env("SPOUT_STUDIO_BRIDGE_SCRIPT", &self.bridge_script)
            .env("SPOUT_STUDIO_POLL_INTERVAL_MS", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONPATH", &self.py_stubs_dir)
            .env("SPOUT_E2E_STATE_FILE", &self.state_file)
            .env("SPOUT_E2E_NODE_ENGINE", &self.engine_file)
            .env("SPOUT_E2E_LIFECYCLE_LOG", &self.lifecycle_log);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute spout binary")
    }
}

fn base_state(channel_id: &str, draft_video_id: &str) -> Value {
    json!({
        "channel_id": channel_id,
        "draft_video_id": draft_video_id,
        "locale": "en",
        "monetized": false,
        "monetization_branches": false,
        "receipt_mode": "dialog",
        "disconnect_after_file": false,
        "disconnect_after_submit": false,
        "fail_next_ad_suitability": false,
        "wizard_open": false,
        "wizard_step": null,
        "create_menu_ticks": 0,
        "picker_ticks": 0,
        "details_ticks": 0,
        "pending_next_step": null,
        "step_transition_ticks": 0,
        "mon_dropdown_ticks": 0,
        "mon_done": false,
        "mon_configure_calls": 0,
        "branch_selected": null,
        "midroll_modal_ticks": 0,
        "midrolls_added": [],
        "midrolls_saved": false,
        "ad_none_checked": false,
        "ad_submit_ticks": 0,
        "ad_submitted": false,
        "sched_radio_ticks": 0,
        "sched_date": "",
        "sched_time": "",
        "sched_tz": "UTC+08:00",
        "visibility_selected": null,
        "reopen_ticks": 0,
        "reopen_initial_step": "visibility",
        "submit_ticks": 0,
        "submit_clicks": 0,
        "receipt_visible": false,
        "title": "",
        "description": "",
        "audience": null,
        "upload_percent": 0,
        "video_files": [],
        "thumbnail_files": [],
        "rows": [],
        "tabs": {}
    })
}

fn parse_json(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    serde_json::from_str(text.trim())
        .unwrap_or_else(|e| panic!("expected JSON stdout, got error {e}: {text}"))
}

#[test]
fn production_e2e_ordinary_private_save_async_wizard_and_status() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_PRIV_1", "vid_priv_async_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed"); // Real Chrome 158 private-save closes dialog -> private row!

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("ordinary_private.mp4", b"private-mp4-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_PRIV_1",
            "--title",
            "Ordinary Private Async",
            "--description",
            "Real production bridge E2E",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "ordinary private save failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["route"], "studio");
    assert_eq!(view["video_id"], "vid_priv_async_1");
    assert_eq!(view["receipt"]["channel_id"], "UC_PROD_PRIV_1");
    assert_eq!(view["receipt"]["visibility"], "private");
    assert_eq!(view["receipt"]["browser_kept_alive"], true);
    assert_eq!(view["receipt"]["tab_kept_alive"], true);

    // Verify real DOM mutations executed by production bridge JS.
    let st = harness.read_state();
    assert_eq!(st["title"], "Ordinary Private Async");
    assert_eq!(st["description"], "Real production bridge E2E");
    assert_eq!(st["audience"], "not_made_for_kids");
    assert_eq!(st["visibility_selected"], "private");
    assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["submit_clicks"], 1);

    // Verify browser-use==0.13.14 lifecycle contract (keep_alive=True, focus=False, stop(), never kill/close).
    let events = harness.lifecycle_events();
    assert!(
        events
            .iter()
            .any(|e| e["call"] == "BrowserSession.__init__" && e["keep_alive"] == true)
    );
    assert!(
        events
            .iter()
            .any(|e| e["call"] == "BrowserSession.get_or_create_cdp_session" && e["focus"] == false)
    );
    assert!(events.iter().any(|e| e["call"] == "BrowserSession.stop"));
    assert!(!events.iter().any(|e| e["call"] == "BrowserSession.kill"));

    // Follow-up `jobs status` must verify the saved private video live from the channel row.
    let job_id = view["job_id"].as_str().unwrap();
    let status_out = harness.run(&["jobs", "status", job_id, "--json"], &[]);
    assert!(status_out.status.success());
    let status_json = parse_json(&status_out.stdout);
    assert_eq!(status_json["live_status"]["live_verified"], true);
    assert_eq!(status_json["live_status"]["video_id"], "vid_priv_async_1");
    assert_eq!(status_json["live_status"]["publish_state"], "saved");
    assert_eq!(status_json["live_status"]["visibility"], "private");
    assert_eq!(status_json["live_status"]["upload_percent"], 100);
}

#[test]
fn production_e2e_monetized_scheduled_upload_with_decision_model_and_midrolls() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let decision_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let decision_calls_bg = Arc::clone(&decision_calls);
    let decision_srv = LocalHttpServer::start(Arc::new(move |_, _, body| {
        decision_calls_bg.fetch_add(1, Ordering::SeqCst);
        // Verify decision model received the real JS-detected monetization branches.
        assert!(body.contains("auto_midrolls"));
        assert!(body.contains("manual_midroll_editor"));
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"branch_id\":\"manual_midroll_editor\",\"reason\":\"manual ad slots requested\"}"
                    }
                }]
            })
            .to_string(),
        )
    }));

    let mut init = base_state("UC_PROD_MON_1", "vid_mon_sched_1");
    init["monetized"] = json!(true);
    init["monetization_branches"] = json!(true);
    init["receipt_mode"] = json!("dialog");

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("monetized_sched.mp4", b"mon-sched-bytes");
    let thumb = harness.write_asset("cover.png", b"\x89PNG\r\n\x1a\nfake-thumb");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_MON_1",
            "--title",
            "Monetized Scheduled Launch",
            "--description",
            "Full 6-step async Studio test",
            "--thumbnail",
            thumb.to_str().unwrap(),
            "--audience",
            "not-made-for-kids",
            "--ad-slot",
            "90",
            "--ad-slot",
            "305",
            "--publish-at",
            "2026-12-01T15:30:00+08:00",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[("SPOUT_DECISION_MODEL_URL", &decision_srv.base_url)],
    );
    assert!(
        out.status.success(),
        "monetized scheduled upload failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "vid_mon_sched_1");
    assert_eq!(view["scheduled_publish_at"], "2026-12-01T07:30:00Z");
    assert_eq!(view["receipt"]["visibility"], "public");
    assert_eq!(view["receipt"]["monetization_applied"], true);
    assert_eq!(view["receipt"]["ad_suitability_certified"], true);
    assert_eq!(
        view["receipt"]["scheduled_publish_at"],
        "2026-12-01T07:30:00Z"
    );
    assert_eq!(decision_calls.load(Ordering::SeqCst), 1);

    let st = harness.read_state();
    assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["thumbnail_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["mon_done"], true);
    assert_eq!(st["branch_selected"], "manual_midroll_editor");
    assert_eq!(st["midrolls_added"], json!(["00:01:30:00", "00:05:05:00"]));
    assert_eq!(st["midrolls_saved"], true);
    assert_eq!(st["ad_none_checked"], true);
    assert_eq!(st["ad_submitted"], true);
    assert_eq!(st["sched_date"], "2026-12-01");
    assert_eq!(st["sched_time"], "15:30");
    assert_eq!(st["sched_tz"], "UTC+08:00");
    assert_eq!(st["submit_clicks"], 1);
}

#[test]
fn production_e2e_interruption_at_file_selection_recovers_without_duplicate() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_FILE_INT", "vid_file_int_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed");
    init["disconnect_after_file"] = json!(true);

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("file_interrupt.mp4", b"file-int-bytes");

    // Attempt 1: disconnects immediately after DOM.setFileInputFiles -> durable Unconfirmed.
    let first = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_FILE_INT",
            "--title",
            "Recovered After File Interrupt",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!first.status.success());
    let first_view = parse_json(&first.stdout);
    let job_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["job"]["status"], "paused");
    assert_eq!(first_view["job"]["creation"]["state"], "unconfirmed");
    assert!(first_view["video_id"].is_null());
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Blind retry with zero evidence on original tab or channel list MUST be refused (no duplicate!).
    let blind_retry = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(!blind_retry.status.success());
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Studio now exposes the exact task-linked draft row (dialog closed, reopened on REVIEW step!).
    let task_token = first_view["job"]["payload"]["task_token"]
        .as_str()
        .unwrap()
        .to_string();
    harness.mutate_state(|st| {
        st["rows"] = json!([{
            "video_id": "vid_file_int_1",
            "title": "file_interrupt",
            "visibility_text": "草稿",
            "is_draft": true,
            "task_token": task_token
        }]);
        st["reopen_initial_step"] = json!("visibility");
    });

    // Retry discovers draft via task-linked evidence, reopens exact draft by ID (switches REVIEW->DETAILS),
    // completes Details -> Visibility -> Save WITHOUT ever reselecting the video file!
    let retry_out = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(
        retry_out.status.success(),
        "retry enqueue failed: stderr={}",
        String::from_utf8_lossy(&retry_out.stderr)
    );
    let retry_job_id = parse_json(&retry_out.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = parse_json(
        &harness
            .run(&["jobs", "wait", &retry_job_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(done["job"]["status"], "succeeded");
    assert_eq!(done["video_id"], "vid_file_int_1");

    let st = harness.read_state();
    assert_eq!(
        st["video_files"].as_array().unwrap().len(),
        1,
        "MUST NEVER reselect video file on post-file recovery"
    );
    assert_eq!(st["title"], "Recovered After File Interrupt");
    assert_eq!(st["audience"], "not_made_for_kids");
    assert_eq!(st["submit_clicks"], 1);
}

#[test]
fn production_e2e_interruption_at_final_submit_rejects_title_only_and_resolves_task_linked() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_SUB_INT", "vid_sub_int_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed");
    init["disconnect_after_submit"] = json!(true);

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("submit_interrupt.mp4", b"submit-int-bytes");

    // Attempt 1: runs full wizard and disconnects right on final `#done-button` click!
    let first = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_SUB_INT",
            "--title",
            "Lost Submit Receipt Video",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!first.status.success());
    let first_view = parse_json(&first.stdout);
    let job_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["job"]["status"], "pending_confirmation");
    assert_eq!(first_view["job"]["creation"]["state"], "unconfirmed");
    assert_eq!(harness.read_state()["submit_clicks"], 1);

    // Channel list has ONLY an unrelated video with the SAME title (`title_match_only`), while
    // the upload dialog closed -> retry MUST refuse (title match alone is insufficient!).
    harness.mutate_state(|st| {
        st["wizard_open"] = json!(false);
        st["picker_ticks"] = json!(0);
        st["disconnect_after_submit"] = json!(false);
        st["rows"] = json!([{
            "video_id": "vid_unrelated_same_title",
            "title": "Lost Submit Receipt Video",
            "visibility_text": "私享",
            "is_draft": false,
            "task_token": ""
        }]);
    });
    let rejected = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(!rejected.status.success());
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(harness.read_state()["submit_clicks"], 1);

    // Now the exact bound video `vid_sub_int_1` appears as saved (`私享`) on the channel list!
    harness.mutate_state(|st| {
        st["rows"] = json!([
            {
                "video_id": "vid_unrelated_same_title",
                "title": "Lost Submit Receipt Video",
                "visibility_text": "私享",
                "is_draft": false,
                "task_token": ""
            },
            {
                "video_id": "vid_sub_int_1",
                "title": "Lost Submit Receipt Video",
                "visibility_text": "私享",
                "is_draft": false,
                "task_token": ""
            }
        ]);
    });
    let resolved_retry = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
    assert!(
        resolved_retry.status.success(),
        "task-linked post-submit retry failed: stderr={}",
        String::from_utf8_lossy(&resolved_retry.stderr)
    );
    let retry_id = parse_json(&resolved_retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = parse_json(
        &harness
            .run(&["jobs", "wait", &retry_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(done["job"]["status"], "succeeded", "done={done}");
    assert_eq!(done["video_id"], "vid_sub_int_1");

    // Zero duplicate upload and zero duplicate Save click!
    let st = harness.read_state();
    assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
    assert_eq!(st["submit_clicks"], 1);
}

#[test]
fn production_e2e_resume_after_ad_settings_does_not_apply_them_twice() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    for interrupted_step in ["monetization", "ad_suitability"] {
        let mut init = base_state("UC_PROD_AD_RES", "vid_ad_resume_1");
        init["monetized"] = json!(true);
        init["monetization_branches"] = json!(false);
        init["receipt_mode"] = json!("dialog");
        init["fail_advancing_from"] = json!(interrupted_step);

        let harness = ProductionE2eHarness::new(init);
        let video = harness.write_asset("ad_resume.mp4", b"ad-resume-bytes");

        // Disconnect after applying settings, before advancing the wizard.
        let first = harness.run(
            &[
                "upload",
                video.to_str().unwrap(),
                "--channel",
                "UC_PROD_AD_RES",
                "--title",
                "Resume Ad Suitability",
                "--cdp-url",
                &cdp.base_url,
                "--json",
            ],
            &[],
        );
        assert!(!first.status.success());
        let first_view = parse_json(&first.stdout);
        let job_id = first_view["job_id"].as_str().unwrap().to_string();
        assert_eq!(first_view["job"]["status"], "paused");
        assert_eq!(harness.read_state()["mon_configure_calls"], 1);

        // Retry advances from the current step using the persisted settings.
        let retry_out = harness.run(&["jobs", "retry", &job_id, "--json"], &[]);
        assert!(
            retry_out.status.success(),
            "resume from ad_suitability failed: stderr={}",
            String::from_utf8_lossy(&retry_out.stderr)
        );
        let retry_id = parse_json(&retry_out.stdout)["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        let done = parse_json(
            &harness
                .run(&["jobs", "wait", &retry_id, "--json"], &[])
                .stdout,
        );
        assert_eq!(done["job"]["status"], "succeeded");
        assert_eq!(done["video_id"], "vid_ad_resume_1");

        let st = harness.read_state();
        assert_eq!(
            st["mon_configure_calls"], 1,
            "monetization MUST NOT be re-executed when resuming from AdSuitability"
        );
        assert_eq!(st["video_files"].as_array().unwrap().len(), 1);
        assert_eq!(st["ad_submit_calls"], 1);
    }
}

#[test]
fn production_e2e_post_submit_click_still_draft_stays_pending_and_reconciles_same_draft() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_STILL_DRAFT", "vid_post_click_draft_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("still_draft");

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("still_draft.mp4", b"still-draft-bytes");

    // 1) Attempt 1 clicks final Save (#done-button), but Studio still reports draft at 100% private
    //    with no positive receipt and no explicit rejection -> MUST return pending_confirmation!
    let first = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_STILL_DRAFT",
            "--title",
            "Post Click Still Draft",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!first.status.success());
    let first_view = parse_json(&first.stdout);
    let attempt_1_id = first_view["job_id"].as_str().unwrap().to_string();
    assert_eq!(first_view["job"]["status"], "pending_confirmation");
    assert_eq!(first_view["job"]["creation"]["state"], "unconfirmed");
    assert_eq!(
        first_view["job"]["checkpoint"]["draft_video_id"],
        "vid_post_click_draft_1"
    );
    assert!(
        first_view["job"]["error"]
            .as_str()
            .unwrap()
            .contains("vid_post_click_draft_1")
    );
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 2) `jobs status` on the latest pending attempt must honestly report live draft at 100% private.
    let status_1 = parse_json(
        &harness
            .run(&["jobs", "status", &attempt_1_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(status_1["live_status"]["live_verified"], true);
    assert_eq!(
        status_1["live_status"]["video_id"],
        "vid_post_click_draft_1"
    );
    assert_eq!(status_1["live_status"]["publish_state"], "draft");
    assert_eq!(status_1["live_status"]["visibility"], "private");
    assert_eq!(status_1["live_status"]["upload_percent"], 100);

    // 3) Blind retry without verification MUST be refused (keeps pending_confirmation, no re-click!).
    let blind = harness.run(&["jobs", "retry", &attempt_1_id, "--json"], &[]);
    assert!(!blind.status.success());
    assert_eq!(harness.read_state()["submit_clicks"], 1);

    // 4) Checked retry with the exact verified draft ID transitions to attempt 2 bound to the same
    //    known draft; because Studio STILL reports publish_state="draft", reconciler refuses false
    //    completion and pauses with user_action_required (never duplicating file or re-clicking Save).
    let checked_retry = harness.run(
        &[
            "jobs",
            "retry",
            &attempt_1_id,
            "--verified-video-id",
            "vid_post_click_draft_1",
            "--json",
        ],
        &[],
    );
    assert!(
        checked_retry.status.success(),
        "checked retry enqueue failed: stderr={}",
        String::from_utf8_lossy(&checked_retry.stderr)
    );
    let attempt_2_id = parse_json(&checked_retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let attempt_2 = parse_json(
        &harness
            .run(&["jobs", "wait", &attempt_2_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(attempt_2["job"]["status"], "paused");
    assert_eq!(attempt_2["job"]["creation"]["state"], "known");
    assert_eq!(attempt_2["video_id"], "vid_post_click_draft_1");
    assert!(
        attempt_2["job"]["error"]
            .as_str()
            .unwrap()
            .contains("still an unsubmitted draft")
    );
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 5) Retrying the SUPERSEDED attempt 1 MUST be rejected by lineage enforcement!
    let stale_retry = harness.run(
        &[
            "jobs",
            "retry",
            &attempt_1_id,
            "--verified-video-id",
            "vid_post_click_draft_1",
            "--json",
        ],
        &[],
    );
    assert!(!stale_retry.status.success());

    // 6) Once Studio actually transitions the exact same video from draft -> saved (私享), retrying
    //    the LATEST attempt (attempt 2) reconciles cleanly to succeeded with zero duplicate actions.
    harness.mutate_state(|st| {
        st["wizard_open"] = json!(false);
        st["picker_ticks"] = json!(0);
        st["rows"] = json!([{
            "video_id": "vid_post_click_draft_1",
            "title": "Post Click Still Draft",
            "visibility_text": "私享",
            "is_draft": false,
            "task_token": ""
        }]);
    });
    let final_retry = harness.run(&["jobs", "retry", &attempt_2_id, "--json"], &[]);
    assert!(
        final_retry.status.success(),
        "final reconcile retry failed: stderr={}",
        String::from_utf8_lossy(&final_retry.stderr)
    );
    let attempt_3_id = parse_json(&final_retry.stdout)["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let done = parse_json(
        &harness
            .run(&["jobs", "wait", &attempt_3_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(done["job"]["status"], "succeeded", "done={done}");
    assert_eq!(done["video_id"], "vid_post_click_draft_1");
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn production_e2e_new_tab_delayed_hydration_and_still_processing_receipt() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");

    // Part A: Fresh tab starts on about:blank for 3 polls before hydrating target channel,
    // then final Save opens real Chrome 158 `ytcp-uploads-still-processing-dialog` (no <a> links,
    // Polymer videoId + draftStatus=DRAFT_STATUS_NONE) with a 4px value="0" header loading bar.
    let mut init = base_state("UC_PROD_FIRST_RUN", "vid_still_proc_1");
    init["locale"] = json!("zh");
    init["nav_delay_ticks"] = json!(3);
    init["receipt_mode"] = json!("still_processing");

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("first_run_private.mp4", b"first-run-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_FIRST_RUN",
            "--title",
            "First Run Still Processing",
            "--description",
            "Hydrates new tab and confirms still-processing dialog",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "first-run delayed hydration + still-processing receipt failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "vid_still_proc_1");
    assert_eq!(view["upload_percent"], 100);
    assert_eq!(view["receipt"]["channel_id"], "UC_PROD_FIRST_RUN");
    assert_eq!(view["receipt"]["visibility"], "private");
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Follow-up `jobs status` must verify saved private state (NOT draft, NOT 0%) from the dialog.
    let job_id = view["job_id"].as_str().unwrap();
    let status = parse_json(
        &harness
            .run(&["jobs", "status", job_id, "--json"], &[])
            .stdout,
    );
    assert_eq!(status["live_status"]["live_verified"], true);
    assert_eq!(status["live_status"]["video_id"], "vid_still_proc_1");
    assert_eq!(status["live_status"]["publish_state"], "saved");
    assert_eq!(status["live_status"]["visibility"], "private");
    assert_eq!(status["live_status"]["upload_percent"], 100);

    // Part B: Verify new-tab readiness NEVER weakens exact channel verification — hydrating onto
    // a different channel MUST pause immediately with wrong_channel and zero file selection!
    let mut wrong_init = base_state("UC_PROD_EXPECTED", "vid_wrong_ch_1");
    wrong_init["nav_delay_ticks"] = json!(2);
    wrong_init["hydrated_channel_id"] = json!("UC_PROD_WRONG_OTHER");
    let wrong_harness = ProductionE2eHarness::new(wrong_init);
    let wrong_video = wrong_harness.write_asset("wrong_ch.mp4", b"wrong-ch-bytes");
    let wrong_out = wrong_harness.run(
        &[
            "upload",
            wrong_video.to_str().unwrap(),
            "--channel",
            "UC_PROD_EXPECTED",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!wrong_out.status.success());
    let wrong_view = parse_json(&wrong_out.stdout);
    assert_eq!(wrong_view["job"]["status"], "paused");
    assert_eq!(
        wrong_view["job"]["checkpoint"]["pause_reason"]["kind"],
        "wrong_channel"
    );
    assert_eq!(
        wrong_view["job"]["checkpoint"]["pause_reason"]["actual"],
        "UC_PROD_WRONG_OTHER"
    );
    assert_eq!(
        wrong_harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn production_e2e_async_dialog_close_delayed_channel_row_save_evidence() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");
    let mut init = base_state("UC_PROD_ROW_DELAY", "vid_row_async_1");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("row_closed");
    init["row_save_delay_ticks"] = json!(3); // Content row flips 草稿 -> 私享 3 ticks after dialog closes!

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("row_delay.mp4", b"row-delay-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_ROW_DELAY",
            "--title",
            "Delayed Channel Row Save",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "delayed channel-row save evidence failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "vid_row_async_1");
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn production_e2e_late_draft_id_after_visibility_waits_and_fails_closed_if_absent() {
    let cdp = LocalHttpServer::cdp_server("Chrome/158.0.0.0");

    // Part A: Draft video ID is NOT minted yet during transfer (100%), Details, Checks, or
    // Visibility selection; it materializes 4 pre-submit poll ticks AFTER Visibility is selected.
    // Bounded pre-submit polling binds the exact same-task draft ID, saves, and succeeds on Attempt 1.
    let mut init = base_state("UC_PROD_LATE_ID", "yEhZa6RYNIg");
    init["locale"] = json!("zh");
    init["receipt_mode"] = json!("still_processing");
    init["late_draft_id_ticks"] = json!(4);

    let harness = ProductionE2eHarness::new(init);
    let video = harness.write_asset("late_id.mp4", b"late-id-bytes");

    let out = harness.run(
        &[
            "upload",
            video.to_str().unwrap(),
            "--channel",
            "UC_PROD_LATE_ID",
            "--title",
            "Spout single-run test late ID",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "late draft ID upload failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let view = parse_json(&out.stdout);
    assert_eq!(view["job"]["status"], "succeeded");
    assert_eq!(view["video_id"], "yEhZa6RYNIg");
    assert_eq!(view["upload_percent"], 100);
    assert_eq!(harness.read_state()["submit_clicks"], 1);
    assert_eq!(
        harness.read_state()["video_files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Part B: If Studio NEVER exposes a draft video ID on the active tab within the bounded wait,
    // Spout MUST fail closed and NEVER click Save (#done-button)!
    let mut missing_init = base_state("UC_PROD_NO_ID", "vid_never_minted");
    missing_init["locale"] = json!("zh");
    missing_init["receipt_mode"] = json!("still_processing");
    missing_init["late_draft_id_ticks"] = json!(999);

    let missing_harness = ProductionE2eHarness::new(missing_init);
    let missing_video = missing_harness.write_asset("no_id.mp4", b"no-id-bytes");

    let missing_out = missing_harness.run(
        &[
            "upload",
            missing_video.to_str().unwrap(),
            "--channel",
            "UC_PROD_NO_ID",
            "--title",
            "Draft ID Never Appears",
            "--visibility",
            "private",
            "--cdp-url",
            &cdp.base_url,
            "--json",
        ],
        &[],
    );
    assert!(!missing_out.status.success());
    let missing_view = parse_json(&missing_out.stdout);
    assert_eq!(missing_view["job"]["status"], "failed");
    assert_eq!(missing_view["job"]["creation"]["state"], "unconfirmed");
    assert!(
        missing_view["job"]["error"]
            .as_str()
            .unwrap()
            .contains("without a verified bound draft video ID")
    );
    assert_eq!(
        missing_harness.read_state()["submit_clicks"],
        0,
        "MUST NEVER click Save when draft_video_id is never verified"
    );
}
