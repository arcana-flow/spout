#![cfg(feature = "cli")]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use spout::queue::{
    CheckedCreation, CreationState, EnsureWorkerResult, JobMode, JobOutcome, JobStatus, Queue,
    QueueError, RunningJob, WorkerStartStatus,
};
use tempfile::TempDir;

fn temp_queue() -> (TempDir, Queue) {
    let dir = tempfile::tempdir().expect("create tempdir");
    let queue = Queue::open(dir.path()).expect("open queue");
    (dir, queue)
}

fn helper_command(helper_test_name: &str, queue_dir: &Path, extra_env: &[(&str, &str)]) -> Command {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", helper_test_name, "--ignored", "--nocapture"]);
    cmd.env("SPOUT_TEST_HELPER", "1");
    cmd.env("SPOUT_TEST_QUEUE_DIR", queue_dir);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd
}

fn is_helper_mode() -> bool {
    std::env::var_os("SPOUT_TEST_HELPER").is_some()
}

fn helper_queue_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("SPOUT_TEST_QUEUE_DIR").expect("SPOUT_TEST_QUEUE_DIR"))
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

#[test]
#[ignore = "child process helper for worker tests"]
fn helper_worker_process() {
    if !is_helper_mode() {
        return;
    }
    let queue = Queue::open(helper_queue_dir()).expect("helper open queue");
    if let Ok(sid_path) = std::env::var("SPOUT_TEST_SID_FILE") {
        #[cfg(unix)]
        {
            let sid = unsafe { libc::getsid(0) };
            fs::write(sid_path, sid.to_string()).expect("write sid");
        }
        #[cfg(not(unix))]
        {
            fs::write(sid_path, std::process::id().to_string()).expect("write pid");
        }
    }

    let sleep_ms: u64 = std::env::var("SPOUT_TEST_JOB_SLEEP_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let summary = queue
        .run_worker(|running| {
            let order_file = std::env::var("SPOUT_TEST_ORDER_FILE").ok();
            if let Some(path) = order_file {
                use std::io::Write;
                let mut f = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .expect("open order file");
                writeln!(f, "{}", running.id()).expect("write job id");
            }
            if sleep_ms > 0 {
                thread::sleep(Duration::from_millis(sleep_ms));
            }
            let payload = running.job().payload.clone();
            running.save(
                Some(json!({ "step": "uploaded", "payload": payload })),
                100,
                Some(100),
                CreationState::Known(format!("vid_{}", running.id())),
            )?;
            Ok(JobOutcome::succeeded(Some(json!({
                "done": true,
                "seq": running.job().seq
            }))))
        })
        .expect("run_worker");
    assert!(summary.acquired_lock || summary.jobs_processed == 0);
}

#[test]
#[ignore = "child process helper that parks after saving checkpoint until killed"]
fn helper_crashing_worker() {
    if !is_helper_mode() {
        return;
    }
    let queue = Queue::open(helper_queue_dir()).expect("helper open queue");
    let marker = PathBuf::from(std::env::var("SPOUT_TEST_MARKER_FILE").expect("marker"));
    let creation = match std::env::var("SPOUT_TEST_CRASH_CREATION").as_deref() {
        Ok("known") => CreationState::Known("vid_crash_1".to_string()),
        Ok("none") => CreationState::None,
        _ => CreationState::Unconfirmed,
    };

    let _ = queue.run_worker(|running| {
        running.save(
            Some(json!({ "chunk": 3, "session_uri": "https://upload.example/resumable" })),
            3072,
            Some(8192),
            creation.clone(),
        )?;
        fs::write(&marker, running.id()).expect("write marker");
        loop {
            thread::sleep(Duration::from_secs(10));
        }
    });
}

#[test]
#[ignore = "child process helper for live foreground lock detection"]
fn helper_foreground_park() {
    if !is_helper_mode() {
        return;
    }
    let queue = Queue::open(helper_queue_dir()).expect("helper open queue");
    let marker = PathBuf::from(std::env::var("SPOUT_TEST_MARKER_FILE").expect("marker"));
    let running = queue
        .start_foreground(json!({ "file": "fg.mp4" }))
        .expect("start_foreground");
    running
        .save(
            Some(json!({ "offset": 512 })),
            512,
            Some(2048),
            CreationState::Known("vid_fg_live".to_string()),
        )
        .expect("save foreground progress");
    fs::write(&marker, running.id()).expect("write fg marker");
    loop {
        thread::sleep(Duration::from_secs(10));
    }
}

#[test]
#[ignore = "child process helper that exits immediately without signaling readiness"]
fn helper_exit_early() {
    if !is_helper_mode() {
        return;
    }
    std::process::exit(42);
}

#[test]
#[ignore = "child process helper that sleeps without signaling readiness"]
fn helper_hang_without_ready() {
    if !is_helper_mode() {
        return;
    }
    thread::sleep(Duration::from_millis(400));
}

#[test]
#[ignore = "child process helper that writes marker if it survives past timeout"]
fn helper_hang_then_write_marker_and_run_worker() {
    if !is_helper_mode() {
        return;
    }
    let delay_ms: u64 = std::env::var("SPOUT_TEST_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    thread::sleep(Duration::from_millis(delay_ms));
    let queue = Queue::open(helper_queue_dir()).expect("helper open queue");
    if let Ok(marker) = std::env::var("SPOUT_TEST_MARKER_FILE") {
        fs::write(marker, "ran").expect("write marker");
    }
    let _ = queue.run_worker(|_| Ok(JobOutcome::succeeded(None)));
}

#[test]
#[ignore = "child process helper that delays startup before open/run_worker"]
fn helper_delayed_start_worker() {
    if !is_helper_mode() {
        return;
    }
    let delay_ms: u64 = std::env::var("SPOUT_TEST_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100);
    thread::sleep(Duration::from_millis(delay_ms));
    let queue = Queue::open(helper_queue_dir()).expect("helper open queue");
    let _ = queue.run_worker(|running| {
        if running.job().payload.get("sleep_ms").is_some() {
            thread::sleep(Duration::from_millis(
                running.job().payload["sleep_ms"].as_u64().unwrap_or(0),
            ));
        }
        Ok(JobOutcome::succeeded(Some(json!({ "ok": true }))))
    });
}

#[test]
fn enqueue_list_and_serial_submission_order() {
    let (_dir, queue) = temp_queue();
    let j1 = queue
        .enqueue(json!({ "video": "/tmp/a.mp4", "tags": ["rust"] }))
        .expect("enqueue 1");
    let j2 = queue
        .enqueue(json!({ "video": "/tmp/b.mp4", "title": "second" }))
        .expect("enqueue 2");
    let j3 = queue
        .enqueue(json!({ "video": "/tmp/c.mp4", "visibility": "unlisted" }))
        .expect("enqueue 3");

    assert_eq!(j1.mode, JobMode::Background);
    assert_eq!(j1.status, JobStatus::Queued);
    assert_eq!(j1.attempt, 1);
    assert_eq!(j1.retry_of, None);
    assert_eq!(j1.root_job_id, j1.id);
    assert!(j1.seq < j2.seq && j2.seq < j3.seq);

    let executed = Arc::new(Mutex::new(Vec::<String>::new()));
    let executed_clone = Arc::clone(&executed);
    let active_count = Arc::new(Mutex::new(0usize));
    let active_clone = Arc::clone(&active_count);

    let summary = queue
        .run_worker(move |running: &RunningJob| {
            {
                let mut count = active_clone.lock().unwrap();
                *count += 1;
                assert_eq!(*count, 1, "worker must run serially");
            }
            assert_eq!(running.job().status, JobStatus::Running);
            running.save(
                Some(json!({ "stage": "transfer", "part": 1 })),
                2048,
                Some(4096),
                CreationState::None,
            )?;
            executed_clone
                .lock()
                .unwrap()
                .push(running.id().to_string());
            {
                let mut count = active_clone.lock().unwrap();
                *count -= 1;
            }
            Ok(
                JobOutcome::succeeded(Some(json!({ "video_id": format!("yt_{}", running.id()) })))
                    .with_creation(CreationState::Known(format!("yt_{}", running.id()))),
            )
        })
        .expect("run_worker");

    assert!(summary.acquired_lock);
    assert_eq!(summary.jobs_processed, 3);
    assert_eq!(
        *executed.lock().unwrap(),
        vec![j1.id.clone(), j2.id.clone(), j3.id.clone()]
    );

    let listed = queue.list().expect("list");
    assert_eq!(listed.len(), 3);
    for (idx, job) in listed.iter().enumerate() {
        assert_eq!(job.status, JobStatus::Succeeded);
        assert_eq!(
            job.checkpoint,
            Some(json!({ "stage": "transfer", "part": 1 }))
        );
        assert_eq!(job.progress.acknowledged_bytes, 2048);
        assert_eq!(job.progress.total_bytes, Some(4096));
        assert_eq!(job.creation, CreationState::Known(format!("yt_{}", job.id)));
        assert_eq!(
            job.result,
            Some(json!({ "video_id": format!("yt_{}", job.id) }))
        );
        if idx > 0 {
            assert!(listed[idx - 1].seq < job.seq);
        }
    }
}

#[test]
fn foreground_runs_alongside_background_and_live_lock_detection() {
    let (dir, queue) = temp_queue();
    let marker = dir.path().join("fg-marker.txt");
    let mut fg_cmd = helper_command(
        "helper_foreground_park",
        dir.path(),
        &[("SPOUT_TEST_MARKER_FILE", marker.to_str().unwrap())],
    );
    let mut fg_child = fg_cmd.spawn().expect("spawn foreground child");

    assert!(
        wait_until(Duration::from_secs(5), || marker.exists()),
        "foreground helper did not write marker"
    );
    let fg_job_id = fs::read_to_string(&marker).expect("read fg id");

    // Live foreground job must stay Running across list/get and allow background queue to run.
    let fg_live = queue.get(&fg_job_id).expect("get fg").expect("fg exists");
    assert_eq!(fg_live.mode, JobMode::Foreground);
    assert_eq!(fg_live.status, JobStatus::Running);
    assert_eq!(fg_live.progress.acknowledged_bytes, 512);
    assert_eq!(
        fg_live.creation,
        CreationState::Known("vid_fg_live".to_string())
    );

    let bg_job = queue
        .enqueue(json!({ "file": "bg.mp4" }))
        .expect("enqueue bg alongside fg");
    let summary = queue
        .run_worker(|running| {
            assert_eq!(running.id(), bg_job.id);
            Ok(JobOutcome::succeeded(Some(json!({ "ok": true }))))
        })
        .expect("run bg worker alongside live fg");
    assert_eq!(summary.jobs_processed, 1);

    let fg_still_live = queue
        .get(&fg_job_id)
        .expect("get fg after bg")
        .expect("fg exists");
    assert_eq!(fg_still_live.status, JobStatus::Running);

    // Kill foreground process; recovery should mark it Interrupted while keeping saved checkpoint/creation.
    fg_child.kill().expect("kill fg child");
    let _ = fg_child.wait();

    let fg_recovered = queue
        .get(&fg_job_id)
        .expect("get fg after kill")
        .expect("fg exists");
    assert_eq!(fg_recovered.status, JobStatus::Interrupted);
    assert_eq!(fg_recovered.checkpoint, Some(json!({ "offset": 512 })));
    assert_eq!(
        fg_recovered.creation,
        CreationState::Known("vid_fg_live".to_string())
    );
    assert!(fg_recovered.finished_at.is_some());
}

#[test]
fn ensure_worker_detaches_reports_readiness_and_enforces_singleton() {
    let (dir, queue) = temp_queue();
    let sid_file = dir.path().join("worker-sid.txt");
    let order_file = dir.path().join("worker-order.txt");

    let j1 = queue.enqueue(json!({ "n": 1 })).expect("j1");
    let j2 = queue.enqueue(json!({ "n": 2 })).expect("j2");

    let mut cmd1 = helper_command(
        "helper_worker_process",
        dir.path(),
        &[
            ("SPOUT_TEST_SID_FILE", sid_file.to_str().unwrap()),
            ("SPOUT_TEST_ORDER_FILE", order_file.to_str().unwrap()),
            ("SPOUT_TEST_JOB_SLEEP_MS", "150"),
        ],
    );
    let res1: EnsureWorkerResult = queue.ensure_worker(&j1.id, &mut cmd1).expect("ensure 1");
    assert_eq!(res1.job_id, j1.id);
    assert_eq!(res1.status, WorkerStartStatus::Started);
    assert!(res1.is_ready());

    // Second ensure_worker while first worker is busy must report AlreadyRunning without spawning.
    let mut cmd2 = helper_command("helper_exit_early", dir.path(), &[]);
    let res2 = queue.ensure_worker(&j2.id, &mut cmd2).expect("ensure 2");
    assert_eq!(res2.status, WorkerStartStatus::AlreadyRunning);

    let done1 = queue
        .wait(&j1.id, Some(Duration::from_secs(5)))
        .expect("wait j1");
    let done2 = queue
        .wait(&j2.id, Some(Duration::from_secs(5)))
        .expect("wait j2");
    assert_eq!(done1.status, JobStatus::Succeeded);
    assert_eq!(done2.status, JobStatus::Succeeded);

    let order_raw = fs::read_to_string(&order_file).expect("order file");
    let lines: Vec<&str> = order_raw.lines().collect();
    assert_eq!(lines, vec![j1.id.as_str(), j2.id.as_str()]);

    #[cfg(unix)]
    {
        let parent_sid = unsafe { libc::getsid(0) };
        let child_sid: i32 = fs::read_to_string(&sid_file)
            .expect("read child sid")
            .trim()
            .parse()
            .expect("parse child sid");
        assert_ne!(child_sid, parent_sid, "worker must run in new session");
    }

    // Wait for previous worker to release worker.lock upon exit before checking AlreadyFinished.
    assert!(wait_until(Duration::from_secs(3), || {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join("locks/worker.lock"))
            .unwrap();
        lock.try_lock().is_ok()
    }));

    // After worker exits on empty queue, AlreadyFinished is reported if nothing queued,
    // and next queued job starts a fresh worker.
    let mut cmd_done = helper_command("helper_exit_early", dir.path(), &[]);
    let res_done = queue
        .ensure_worker(&j2.id, &mut cmd_done)
        .expect("ensure already finished");
    assert_eq!(res_done.status, WorkerStartStatus::AlreadyFinished);

    let j3 = queue.enqueue(json!({ "n": 3 })).expect("j3");
    let mut cmd3 = helper_command(
        "helper_worker_process",
        dir.path(),
        &[("SPOUT_TEST_ORDER_FILE", order_file.to_str().unwrap())],
    );
    let res3 = queue.ensure_worker(&j3.id, &mut cmd3).expect("ensure 3");
    assert_eq!(res3.status, WorkerStartStatus::Started);
    let done3 = queue
        .wait(&j3.id, Some(Duration::from_secs(5)))
        .expect("wait j3");
    assert_eq!(done3.status, JobStatus::Succeeded);
}

#[test]
fn ensure_worker_reports_idle_when_spawn_fails_exits_early_or_times_out() {
    let (dir, queue) = temp_queue();
    let job = queue.enqueue(json!({ "v": 1 })).expect("enqueue");

    let mut missing = Command::new("/nonexistent/spout-missing-worker-bin");
    let r_missing = queue
        .ensure_worker(&job.id, &mut missing)
        .expect("missing binary returns Ok(Idle)");
    assert!(r_missing.is_idle());
    assert!(!r_missing.is_ready());
    assert_eq!(
        queue.get(&job.id).unwrap().unwrap().status,
        JobStatus::Queued
    );

    let mut early = helper_command("helper_exit_early", dir.path(), &[]);
    let r_early = queue
        .ensure_worker(&job.id, &mut early)
        .expect("early exit returns Ok(Idle)");
    assert!(r_early.is_idle());
    assert_eq!(
        queue.get(&job.id).unwrap().unwrap().status,
        JobStatus::Queued
    );

    let mut hang = helper_command("helper_hang_without_ready", dir.path(), &[]);
    let r_timeout = queue
        .ensure_worker_with_timeout(&job.id, &mut hang, Duration::from_millis(80))
        .expect("timeout returns Ok(Idle)");
    assert!(r_timeout.is_idle());
    assert_eq!(
        queue.get(&job.id).unwrap().unwrap().status,
        JobStatus::Queued
    );
}

#[test]
fn background_crash_recovery_preserves_checkpoint_creation_and_queue_order() {
    let (dir, queue) = temp_queue();
    let j1 = queue.enqueue(json!({ "seq": 1 })).expect("j1");
    let j2 = queue.enqueue(json!({ "seq": 2 })).expect("j2");
    let j3 = queue.enqueue(json!({ "seq": 3 })).expect("j3");

    let marker = dir.path().join("crash-marker.txt");
    let mut cmd = helper_command(
        "helper_crashing_worker",
        dir.path(),
        &[
            ("SPOUT_TEST_MARKER_FILE", marker.to_str().unwrap()),
            ("SPOUT_TEST_CRASH_CREATION", "unconfirmed"),
        ],
    );
    let ready_file = dir.path().join("ready/crash-test.flag");
    cmd.env(spout::queue::WORKER_READY_ENV, &ready_file);
    let mut child = cmd.spawn().expect("spawn crashing worker");

    assert!(
        wait_until(Duration::from_secs(5), || marker.exists()),
        "crashing worker never wrote marker"
    );
    let running_id = fs::read_to_string(&marker).expect("read marker");
    assert_eq!(running_id, j1.id);

    child.kill().expect("kill worker");
    let _ = child.wait();

    // Recovery runs on inspection / reopening / next worker and preserves checkpoint + queue order.
    let recovered_j1 = queue.get(&j1.id).unwrap().unwrap();
    assert_eq!(recovered_j1.status, JobStatus::Interrupted);
    assert_eq!(
        recovered_j1.checkpoint,
        Some(json!({ "chunk": 3, "session_uri": "https://upload.example/resumable" }))
    );
    assert_eq!(recovered_j1.progress.acknowledged_bytes, 3072);
    assert_eq!(recovered_j1.progress.total_bytes, Some(8192));
    assert_eq!(recovered_j1.creation, CreationState::Unconfirmed);
    assert!(matches!(
        queue.retry(&j1.id),
        Err(QueueError::UnconfirmedCreation { .. })
    ));

    // Remaining queued jobs retain exact submission order.
    let mut processed = Vec::new();
    let summary = queue
        .run_worker(|running| {
            processed.push(running.id().to_string());
            Ok(JobOutcome::succeeded(None))
        })
        .expect("run recovery worker");
    assert_eq!(summary.jobs_processed, 2);
    assert_eq!(processed, vec![j2.id, j3.id]);
}

#[test]
fn background_handoff_no_lost_wakeup() {
    let (dir, queue) = temp_queue();
    let order_file = dir.path().join("handoff-order.txt");
    let mut job_ids = Vec::new();

    for idx in 0..12 {
        let job = queue.enqueue(json!({ "idx": idx })).expect("enqueue");
        job_ids.push(job.id.clone());
        let mut cmd = helper_command(
            "helper_worker_process",
            dir.path(),
            &[
                ("SPOUT_TEST_ORDER_FILE", order_file.to_str().unwrap()),
                ("SPOUT_TEST_JOB_SLEEP_MS", "20"),
            ],
        );
        let res = queue.ensure_worker(&job.id, &mut cmd).expect("ensure");
        assert!(res.is_ready(), "unexpected ensure result: {res:?}");
        if idx % 3 == 0 {
            thread::sleep(Duration::from_millis(35));
        }
    }

    for id in &job_ids {
        let done = queue
            .wait(id, Some(Duration::from_secs(10)))
            .expect("wait job");
        assert_eq!(done.status, JobStatus::Succeeded);
    }

    let order_raw = fs::read_to_string(&order_file).expect("read handoff order");
    let ran: Vec<&str> = order_raw.lines().collect();
    let expected: Vec<&str> = job_ids.iter().map(String::as_str).collect();
    assert_eq!(ran, expected);
}

#[test]
fn cancel_queued_and_running_preserves_creation() {
    let (_dir, queue) = temp_queue();
    let q1 = queue
        .enqueue(json!({ "name": "queued_cancel" }))
        .expect("q1");
    let cancelled_q1 = queue.cancel(&q1.id).expect("cancel queued");
    assert_eq!(cancelled_q1.status, JobStatus::Cancelled);
    assert!(cancelled_q1.cancel_requested);
    assert!(cancelled_q1.finished_at.is_some());

    // Idempotent cancel on already cancelled job.
    let cancelled_again = queue.cancel(&q1.id).expect("idempotent cancel");
    assert_eq!(cancelled_again.status, JobStatus::Cancelled);

    // Worker skips cancelled queued job.
    let q2 = queue
        .enqueue(json!({ "name": "running_cancel" }))
        .expect("q2");
    let queue_for_canceller = queue.clone();
    let q2_id = q2.id.clone();
    let q2_id_worker = q2.id.clone();
    let started = Arc::new(Barrier::new(2));
    let started_clone = Arc::clone(&started);

    let handle = thread::spawn(move || {
        started_clone.wait();
        queue_for_canceller.cancel(&q2_id).expect("cancel running");
    });

    let summary = queue
        .run_worker(move |running| {
            assert_eq!(running.id(), q2_id_worker);
            running.save(
                Some(json!({ "offset": 4096 })),
                4096,
                Some(8192),
                CreationState::Known("vid_cancel_preserve".to_string()),
            )?;
            started.wait();
            assert!(wait_until(Duration::from_secs(2), || {
                running.cancel_requested().unwrap_or(false)
            }));
            Ok(JobOutcome::cancelled(Some(json!({ "aborted_at": 4096 }))))
        })
        .expect("run worker");
    handle.join().expect("join canceller");
    assert_eq!(summary.jobs_processed, 1);

    let final_q2 = queue.get(&q2.id).unwrap().unwrap();
    assert_eq!(final_q2.status, JobStatus::Cancelled);
    assert!(final_q2.cancel_requested);
    assert_eq!(
        final_q2.creation,
        CreationState::Known("vid_cancel_preserve".to_string())
    );
    assert_eq!(final_q2.result, Some(json!({ "aborted_at": 4096 })));

    // Succeeded/Failed jobs are not cancellable.
    let q3 = queue.enqueue(json!({ "name": "done" })).expect("q3");
    queue
        .run_worker(|_| Ok(JobOutcome::succeeded(None)))
        .expect("finish q3");
    assert!(matches!(
        queue.cancel(&q3.id),
        Err(QueueError::NotCancellable {
            status: JobStatus::Succeeded,
            ..
        })
    ));
}

#[test]
fn retry_checked_retry_and_lineage() {
    let (_dir, queue) = temp_queue();

    // 1. Failed before video creation -> retry starts fresh.
    let j1 = queue.enqueue(json!({ "title": "alpha" })).expect("j1");
    queue
        .run_worker(|running| {
            running.save(
                Some(json!({ "offset": 100 })),
                100,
                Some(500),
                CreationState::None,
            )?;
            Ok(JobOutcome::failed("network reset"))
        })
        .expect("fail j1");

    let j2 = queue.retry(&j1.id).expect("retry j1");
    assert_eq!(j2.mode, JobMode::Background);
    assert_eq!(j2.status, JobStatus::Queued);
    assert_eq!(j2.retry_of.as_deref(), Some(j1.id.as_str()));
    assert_eq!(j2.root_job_id, j1.id);
    assert_eq!(j2.attempt, 2);
    assert_eq!(j2.creation, CreationState::None);
    assert_eq!(j2.checkpoint, None);
    assert_eq!(j2.progress.acknowledged_bytes, 0);

    // 2. Partial with known video ID -> retry preserves creation + checkpoint + progress.
    queue
        .run_worker(|running| {
            assert_eq!(running.id(), j2.id);
            running.save(
                Some(json!({ "thumbnail_done": false, "visibility": "public" })),
                500,
                Some(500),
                CreationState::Known("yt_vid_99".to_string()),
            )?;
            Ok(JobOutcome::partial(
                Some(json!({ "video_id": "yt_vid_99" })),
                Some("thumbnail failed".to_string()),
            ))
        })
        .expect("partial j2");

    // Contradicting known ID via retry_checked must fail BEFORE queuing j3.
    assert!(matches!(
        queue.retry_checked(&j2.id, CheckedCreation::NotCreated),
        Err(QueueError::InvalidInput(_))
    ));
    assert!(matches!(
        queue.retry_checked(&j2.id, CheckedCreation::Known("other_id".to_string())),
        Err(QueueError::InvalidInput(_))
    ));

    let j3 = queue.retry(&j2.id).expect("retry j2");
    assert_eq!(j3.retry_of.as_deref(), Some(j2.id.as_str()));
    assert_eq!(j3.root_job_id, j1.id);
    assert_eq!(j3.attempt, 3);
    assert_eq!(j3.creation, CreationState::Known("yt_vid_99".to_string()));
    assert_eq!(
        j3.checkpoint,
        Some(json!({ "thumbnail_done": false, "visibility": "public" }))
    );
    assert_eq!(j3.progress.acknowledged_bytes, 500);
    assert_eq!(j3.progress.total_bytes, Some(500));

    // Retrying j2 again once j3 is queued must return LineageConflict.
    assert!(matches!(
        queue.retry(&j2.id),
        Err(QueueError::LineageConflict { .. })
    ));

    queue
        .run_worker(|running| {
            assert_eq!(running.job().creation.known_id(), Some("yt_vid_99"));
            Ok(JobOutcome::succeeded(Some(
                json!({ "video_id": "yt_vid_99" }),
            )))
        })
        .expect("succeed j3");

    let lineage = queue.retry_lineage(&j3.id).expect("lineage from j3");
    let ids: Vec<&str> = lineage.iter().map(|j| j.id.as_str()).collect();
    assert_eq!(ids, vec![j1.id.as_str(), j2.id.as_str(), j3.id.as_str()]);
    assert!(matches!(
        queue.retry(&j3.id),
        Err(QueueError::NotRetryable {
            status: JobStatus::Succeeded,
            ..
        })
    ));

    // 3. Foreground unconfirmed outcome requires retry_checked; retry enters background queue.
    let fg = queue
        .start_foreground(json!({ "title": "fg" }))
        .expect("start_foreground");
    let fg_id = fg.id().to_string();
    let fg_done = fg
        .execute(|running| {
            running.save(
                Some(json!({ "phase": "finalize" })),
                1024,
                Some(1024),
                CreationState::Unconfirmed,
            )?;
            Ok(JobOutcome::failed("timeout after upload"))
        })
        .expect("execute fg");
    assert_eq!(fg_done.mode, JobMode::Foreground);
    assert!(matches!(
        queue.retry(&fg_id),
        Err(QueueError::UnconfirmedCreation { .. })
    ));

    let checked_known = queue
        .retry_checked(&fg_id, CheckedCreation::Known("yt_checked_1".to_string()))
        .expect("retry_checked known");
    assert_eq!(checked_known.mode, JobMode::Background);
    assert_eq!(checked_known.status, JobStatus::Queued);
    assert_eq!(
        checked_known.creation,
        CreationState::Known("yt_checked_1".to_string())
    );
    assert_eq!(
        checked_known.checkpoint,
        Some(json!({ "phase": "finalize" }))
    );

    // Second retry while checked_known is active/in lineage must be rejected.
    assert!(matches!(
        queue.retry_checked(&fg_id, CheckedCreation::NotCreated),
        Err(QueueError::LineageConflict { .. })
    ));

    // Separate unconfirmed job proved not created starts fresh.
    let fg_none = queue
        .start_foreground(json!({ "title": "fg_none" }))
        .expect("start_foreground 2");
    let fg_none_id = fg_none.id().to_string();
    fg_none
        .execute(|running| {
            running.save(
                Some(json!({ "phase": "init" })),
                256,
                Some(1024),
                CreationState::Unconfirmed,
            )?;
            Ok(JobOutcome::failed("timeout before creation"))
        })
        .expect("execute fg_none");
    let checked_none = queue
        .retry_checked(&fg_none_id, CheckedCreation::NotCreated)
        .expect("retry_checked not_created");
    assert_eq!(checked_none.creation, CreationState::None);
    assert_eq!(checked_none.checkpoint, None);
    assert_eq!(checked_none.progress.acknowledged_bytes, 0);
}

#[test]
fn wait_returns_terminal_and_times_out() {
    let (_dir, queue) = temp_queue();
    let job = queue.enqueue(json!({ "wait": true })).expect("enqueue");

    let err = queue
        .wait(&job.id, Some(Duration::from_millis(40)))
        .expect_err("wait should time out");
    assert!(matches!(
        err,
        QueueError::WaitTimeout {
            last_status: JobStatus::Queued,
            ..
        }
    ));

    let q_clone = queue.clone();
    let worker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        q_clone
            .run_worker(|_| Ok(JobOutcome::succeeded(Some(json!({ "ok": 1 })))))
            .expect("worker");
    });

    let done = queue
        .wait(&job.id, Some(Duration::from_secs(3)))
        .expect("wait succeeds");
    assert_eq!(done.status, JobStatus::Succeeded);
    worker.join().expect("join");
}

#[test]
fn running_job_drop_and_panic_mark_interrupted_and_non_downgrade_known() {
    let (dir, queue) = temp_queue();

    // Drop without execute -> Interrupted and lock removed.
    let fg1 = queue
        .start_foreground(json!({ "drop": true }))
        .expect("fg1");
    let fg1_id = fg1.id().to_string();
    fg1.save(
        Some(json!({ "chunk": 1 })),
        10,
        Some(20),
        CreationState::Unconfirmed,
    )
    .expect("save unconfirmed");
    // Stale None save must NOT downgrade Unconfirmed.
    fg1.save(
        Some(json!({ "chunk": 1 })),
        10,
        Some(20),
        CreationState::None,
    )
    .expect("stale none ignored");
    assert_eq!(
        fg1.current_job().unwrap().creation,
        CreationState::Unconfirmed
    );
    // Intentional confirm_not_created transitions Unconfirmed -> None.
    fg1.confirm_not_created()
        .expect("intentional confirm_not_created");
    assert_eq!(fg1.current_job().unwrap().creation, CreationState::None);
    // Known cannot be downgraded to None or Unconfirmed.
    fg1.save(
        Some(json!({ "chunk": 2 })),
        20,
        Some(20),
        CreationState::Known("vid_locked".to_string()),
    )
    .expect("save known");
    fg1.save(
        Some(json!({ "chunk": 2 })),
        20,
        Some(20),
        CreationState::Unconfirmed,
    )
    .expect("downgrade attempt ignored");
    drop(fg1);

    let got1 = queue.get(&fg1_id).unwrap().unwrap();
    assert_eq!(got1.status, JobStatus::Interrupted);
    assert_eq!(
        got1.creation,
        CreationState::Known("vid_locked".to_string())
    );
    assert!(!dir.path().join(format!("locks/fg-{fg1_id}.lock")).exists());

    // Panic inside execute -> Drop marks Interrupted and removes lock.
    let fg2 = queue
        .start_foreground(json!({ "panic": true }))
        .expect("fg2");
    let fg2_id = fg2.id().to_string();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _ = fg2.execute(|_| -> spout::queue::Result<JobOutcome> {
            panic!("simulated panic");
        });
    }));
    assert!(res.is_err());
    let got2 = queue.get(&fg2_id).unwrap().unwrap();
    assert_eq!(got2.status, JobStatus::Interrupted);
    assert!(!dir.path().join(format!("locks/fg-{fg2_id}.lock")).exists());
}

#[test]
fn worker_continues_draining_after_executor_and_finalize_errors() {
    let (_dir, queue) = temp_queue();
    let j1 = queue.enqueue(json!({ "case": "exec_err" })).expect("j1");
    let j2 = queue
        .enqueue(json!({ "case": "finalize_err" }))
        .expect("j2");
    let j3 = queue.enqueue(json!({ "case": "ok" })).expect("j3");

    let summary = queue
        .run_worker(|running| {
            let case = running.job().payload["case"].as_str().unwrap();
            match case {
                "exec_err" => Err(QueueError::InvalidInput(
                    "simulated upload io failure".into(),
                )),
                "finalize_err" => Ok(JobOutcome::succeeded(None)
                    .with_creation(CreationState::Known("   ".to_string()))),
                "ok" => Ok(JobOutcome::succeeded(Some(json!({ "ok": true })))),
                other => panic!("unexpected case: {other}"),
            }
        })
        .expect("run_worker must drain all jobs despite per-job errors");

    assert!(summary.acquired_lock);
    assert_eq!(summary.jobs_processed, 3);

    let r1 = queue.get(&j1.id).unwrap().unwrap();
    assert_eq!(r1.status, JobStatus::Interrupted);
    assert!(r1.error.as_deref().unwrap().contains("simulated upload"));

    let r2 = queue.get(&j2.id).unwrap().unwrap();
    assert_eq!(r2.status, JobStatus::Interrupted);
    assert!(
        r2.error
            .as_deref()
            .unwrap()
            .contains("failed to finalize job outcome")
    );

    let r3 = queue.get(&j3.id).unwrap().unwrap();
    assert_eq!(r3.status, JobStatus::Succeeded);
}

#[test]
fn foreground_execute_finalize_error_marks_interrupted_and_cleans_lock() {
    let (dir, queue) = temp_queue();
    let fg = queue
        .start_foreground(json!({ "case": "fg_fin_err" }))
        .expect("fg");
    let fg_id = fg.id().to_string();

    let err = fg
        .execute(|_| {
            Ok(JobOutcome::succeeded(None).with_creation(CreationState::Known("".to_string())))
        })
        .expect_err("invalid outcome creation id should fail execute");
    assert!(matches!(err, QueueError::InvalidInput(_)));

    assert!(!dir.path().join(format!("locks/fg-{fg_id}.lock")).exists());
    let stored = queue.get(&fg_id).unwrap().unwrap();
    assert_eq!(stored.status, JobStatus::Interrupted);
    assert!(
        stored
            .error
            .as_deref()
            .unwrap()
            .contains("failed to finalize job outcome")
    );
}

#[test]
fn ensure_worker_does_not_deadlock_with_concurrent_open_and_running_worker() {
    let (dir, queue) = temp_queue();

    // Seed a crashed background job first so child Queue::open() inside ensure_worker sees
    // background activity while a running worker / readers contend concurrently.
    let slow_job = queue.enqueue(json!({ "sleep_ms": 120 })).expect("slow_job");
    let second_job = queue.enqueue(json!({ "sleep_ms": 0 })).expect("second_job");

    let q_reader = queue.clone();
    let reader_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_stop_flag = Arc::clone(&reader_stop);
    let reader = thread::spawn(move || {
        while !reader_stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            let reopened = Queue::open(q_reader.dir()).expect("reopen");
            let _ = reopened.list().expect("list");
            thread::sleep(Duration::from_millis(5));
        }
    });

    let mut cmd = helper_command(
        "helper_delayed_start_worker",
        dir.path(),
        &[("SPOUT_TEST_DELAY_MS", "40")],
    );
    let started = Instant::now();
    let res = queue
        .ensure_worker_with_timeout(&slow_job.id, &mut cmd, Duration::from_secs(3))
        .expect("ensure_worker");
    assert_eq!(res.status, WorkerStartStatus::Started);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "startup should not stall on handoff deadlock"
    );

    let done1 = queue
        .wait(&slow_job.id, Some(Duration::from_secs(5)))
        .expect("wait slow_job");
    let done2 = queue
        .wait(&second_job.id, Some(Duration::from_secs(5)))
        .expect("wait second_job");
    reader_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    reader.join().expect("join reader");

    assert_eq!(done1.status, JobStatus::Succeeded);
    assert_eq!(done2.status, JobStatus::Succeeded);
}

#[test]
fn ensure_worker_timeout_terminates_child_and_leaves_no_ready_file() {
    let (dir, queue) = temp_queue();
    let job = queue.enqueue(json!({ "timeout": true })).expect("enqueue");
    let marker = dir.path().join("timeout-marker.txt");

    let mut cmd = helper_command(
        "helper_hang_then_write_marker_and_run_worker",
        dir.path(),
        &[
            ("SPOUT_TEST_DELAY_MS", "350"),
            ("SPOUT_TEST_MARKER_FILE", marker.to_str().unwrap()),
        ],
    );
    let res = queue
        .ensure_worker_with_timeout(&job.id, &mut cmd, Duration::from_millis(70))
        .expect("timeout returns Ok(Idle)");
    assert!(res.is_idle());

    // Wait past the child's configured delay to confirm it was actually terminated and did not
    // execute the job or drop an orphaned ready flag later.
    thread::sleep(Duration::from_millis(450));
    assert!(!marker.exists(), "timed-out child must not survive and run");
    assert_eq!(
        queue.get(&job.id).unwrap().unwrap().status,
        JobStatus::Queued
    );
    let ready_entries: Vec<_> = fs::read_dir(dir.path().join("ready"))
        .expect("read ready dir")
        .collect();
    assert!(ready_entries.is_empty(), "ready dir must stay clean");
}

#[test]
fn run_worker_does_not_mistake_recovery_lock_for_live_worker() {
    let (dir, queue) = temp_queue();

    // Seed a queued job and simulate a reader transiently holding handoff.lock + worker.lock
    // for crash recovery right as a worker starts up.
    let job = queue
        .enqueue(json!({ "race": "recovery" }))
        .expect("enqueue");

    let handoff_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.path().join("locks/handoff.lock"))
        .unwrap();
    let worker_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.path().join("locks/worker.lock"))
        .unwrap();
    handoff_file.lock().unwrap();
    worker_lock.try_lock().unwrap();

    let q_worker = queue.clone();
    let worker_handle = thread::spawn(move || {
        q_worker
            .run_worker(|running| {
                assert_eq!(running.id(), job.id);
                Ok(JobOutcome::succeeded(Some(
                    json!({ "recovered_race": true }),
                )))
            })
            .expect("run_worker")
    });

    // Hold transient recovery lock briefly, then release it cleanly.
    thread::sleep(Duration::from_millis(60));
    drop(worker_lock);
    drop(handoff_file);

    let summary = worker_handle.join().expect("join worker");
    assert!(
        summary.acquired_lock,
        "worker must wait on handoff.lock and acquire worker.lock rather than falsely exiting"
    );
    assert_eq!(summary.jobs_processed, 1);
}

#[test]
fn creation_state_monotonic_stable_known_id_and_confirm_not_created() {
    let (_dir, queue) = temp_queue();
    let fg = queue
        .start_foreground(json!({ "test": "monotonic" }))
        .expect("fg");

    // 1. None -> Unconfirmed -> stale None ignored -> confirm_not_created -> None.
    fg.save(None, 10, Some(100), CreationState::Unconfirmed)
        .expect("save unconfirmed");
    assert_eq!(fg.job().creation, CreationState::None); // initial snapshot unchanged
    assert_eq!(
        fg.current_job().unwrap().creation,
        CreationState::Unconfirmed
    );

    fg.save(Some(json!({ "p": 1 })), 20, Some(100), CreationState::None)
        .expect("stale none must not downgrade unconfirmed");
    assert_eq!(
        fg.current_job().unwrap().creation,
        CreationState::Unconfirmed
    );

    fg.confirm_not_created().expect("confirm_not_created");
    assert_eq!(fg.current_job().unwrap().creation, CreationState::None);

    // 2. Known id cannot be changed to another Known id or downgraded.
    fg.save(
        Some(json!({ "p": 2 })),
        50,
        Some(100),
        CreationState::Known("vid_A".to_string()),
    )
    .expect("save known vid_A");
    assert!(matches!(
        fg.save(
            None,
            60,
            Some(100),
            CreationState::Known("vid_B".to_string())
        ),
        Err(QueueError::InvalidInput(_))
    ));
    assert!(matches!(
        fg.confirm_not_created(),
        Err(QueueError::InvalidInput(_))
    ));

    let done = fg
        .execute(|_| {
            Ok(
                JobOutcome::succeeded(None)
                    .with_creation(CreationState::Known("vid_A".to_string())),
            )
        })
        .expect("execute ok");
    assert_eq!(done.creation, CreationState::Known("vid_A".to_string()));
}

#[test]
fn retry_lineage_rules_and_concurrent_retry_safety() {
    let (_dir, queue) = temp_queue();

    // 1. Failed J1 -> retry J2 (Queued). Retrying J1 again while J2 is active must fail.
    let j1 = queue.enqueue(json!({ "name": "lineage" })).expect("j1");
    queue
        .run_worker(|_| Ok(JobOutcome::failed("err1")))
        .expect("fail j1");
    let j2 = queue.retry(&j1.id).expect("retry j1 -> j2");
    assert_eq!(j2.attempt, 2);
    assert!(matches!(
        queue.retry(&j1.id),
        Err(QueueError::LineageConflict { .. })
    ));

    // 2. J2 fails with Known("vid_1") -> retrying superseded J1 must fail, must retry J2.
    queue
        .run_worker(|running| {
            running.save(
                Some(json!({ "step": "thumb" })),
                100,
                Some(100),
                CreationState::Known("vid_1".to_string()),
            )?;
            Ok(JobOutcome::failed("thumb error"))
        })
        .expect("fail j2");
    assert!(matches!(
        queue.retry(&j1.id),
        Err(QueueError::LineageConflict { .. })
    ));

    // 3. Concurrent retry storm on J2: exactly 1 succeeds, others get LineageConflict,
    //    and attempt numbers are strictly monotonic/unique.
    let n_threads = 8;
    let barrier = Arc::new(Barrier::new(n_threads));
    let mut handles = Vec::new();
    for _ in 0..n_threads {
        let q = queue.clone();
        let id = j2.id.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            q.retry(&id)
        }));
    }

    let mut successes = Vec::new();
    let mut conflicts = 0usize;
    for h in handles {
        match h.join().expect("join") {
            Ok(job) => successes.push(job),
            Err(QueueError::LineageConflict { .. }) => conflicts += 1,
            Err(other) => panic!("unexpected concurrent retry error: {other:?}"),
        }
    }
    assert_eq!(successes.len(), 1);
    assert_eq!(conflicts, n_threads - 1);
    let j3 = &successes[0];
    assert_eq!(j3.attempt, 3);
    assert_eq!(j3.creation, CreationState::Known("vid_1".to_string()));

    // 4. J3 succeeds -> any further retry on J2 or J3 fails.
    queue
        .run_worker(|_| Ok(JobOutcome::succeeded(None)))
        .expect("succeed j3");
    assert!(matches!(
        queue.retry(&j2.id),
        Err(QueueError::LineageConflict { .. })
    ));
    assert!(matches!(
        queue.retry(&j3.id),
        Err(QueueError::NotRetryable {
            status: JobStatus::Succeeded,
            ..
        })
    ));

    let lineage = queue.retry_lineage(&j1.id).expect("lineage");
    let attempts: Vec<u32> = lineage.iter().map(|j| j.attempt).collect();
    assert_eq!(attempts, vec![1, 2, 3]);
}

#[test]
fn concurrent_foreground_recovery_never_misclassifies_dead_job() {
    let (dir, queue) = temp_queue();
    let marker = dir.path().join("fg-storm-marker.txt");
    let mut fg_cmd = helper_command(
        "helper_foreground_park",
        dir.path(),
        &[("SPOUT_TEST_MARKER_FILE", marker.to_str().unwrap())],
    );
    let mut fg_child = fg_cmd.spawn().expect("spawn fg child");
    assert!(wait_until(Duration::from_secs(5), || marker.exists()));
    let fg_id = fs::read_to_string(&marker).expect("read fg id");

    fg_child.kill().expect("kill fg child");
    let _ = fg_child.wait();

    // Barrier storm of concurrent get / list / retry / cancel immediately after death:
    // none may see Running, retry must never get NotRetryable{Running}, cancel must get NotCancellable.
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for idx in 0..threads {
        let q = queue.clone();
        let id = fg_id.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> bool {
            b.wait();
            match idx % 4 {
                0 => {
                    let job = q.get(&id).expect("get").expect("exists");
                    assert_eq!(job.status, JobStatus::Interrupted);
                    false
                }
                1 => {
                    let jobs = q.list().expect("list");
                    let found = jobs.into_iter().find(|j| j.id == id).expect("in list");
                    assert_eq!(found.status, JobStatus::Interrupted);
                    false
                }
                2 => match q.retry(&id) {
                    Ok(_) => true,
                    Err(QueueError::LineageConflict { .. }) => false,
                    Err(other) => {
                        panic!("unexpected retry result during recovery storm: {other:?}")
                    }
                },
                _ => {
                    let res = q.cancel(&id);
                    assert!(matches!(
                        res,
                        Err(QueueError::NotCancellable {
                            status: JobStatus::Interrupted,
                            ..
                        })
                    ));
                    false
                }
            }
        }));
    }

    let retried_count: usize = handles
        .into_iter()
        .map(|h| usize::from(h.join().expect("join")))
        .sum();
    assert_eq!(retried_count, 1);
}
