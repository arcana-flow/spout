use super::execution::prepare_retry_checkpoint;
use super::*;
use crate::cli::{FileTimestamp, SourceFileSnapshot};
use crate::queue::{CreationState, JobMode, JobOutcome, JobProgress};
use crate::upload::{Checkpoint, Stage};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

fn sample_channels() -> Vec<ChannelInfo> {
    vec![
        ChannelInfo {
            id: "UC_1".to_string(),
            name: "Main".to_string(),
        },
        ChannelInfo {
            id: "UC_2".to_string(),
            name: "Dup".to_string(),
        },
        ChannelInfo {
            id: "UC_3".to_string(),
            name: "Dup".to_string(),
        },
    ]
}

fn sample_payload(video_path: PathBuf, thumb_path: Option<PathBuf>) -> JobPayload {
    JobPayload {
        platform: Platform::YouTube,
        route: UploadRoute::Api,
        channel_id: "UC_1".to_string(),
        channel_name: "Main".to_string(),
        title: "Demo".to_string(),
        description: String::new(),
        category_id: None,
        visibility: crate::cli::Visibility::Public,
        audience: None,
        publish_at: None,
        cdp_url: None,
        task_token: None,
        ad_slots: vec![],
        content_owner: None,
        bilibili: None,
        snapshots: UploadSourceSnapshots {
            video: SourceFileSnapshot {
                canonical_path: video_path,
                size_bytes: 5,
                modified: Some(FileTimestamp { secs: 1, nanos: 0 }),
            },
            thumbnail: thumb_path.map(|p| SourceFileSnapshot {
                canonical_path: p,
                size_bytes: 3,
                modified: Some(FileTimestamp { secs: 1, nanos: 0 }),
            }),
        },
    }
}

#[test]
fn resolves_channel_by_id_unique_name_and_rejects_ambiguous() {
    let channels = sample_channels();
    assert_eq!(resolve_channel(Some("UC_3"), &channels).unwrap().id, "UC_3");
    assert_eq!(resolve_channel(Some("Main"), &channels).unwrap().id, "UC_1");
    let err = resolve_channel(Some("Dup"), &channels).unwrap_err();
    assert!(err.to_string().contains("ambiguous"));
    assert!(resolve_channel(None, &channels).is_err());
    assert_eq!(resolve_channel(None, &channels[..1]).unwrap().id, "UC_1");
}

#[test]
fn resolves_reconciled_video_checkpoint_to_post_upload_stage() {
    let payload = sample_payload(
        PathBuf::from("/tmp/v.mp4"),
        Some(PathBuf::from("/tmp/t.png")),
    );
    let job = Job {
        seq: 1,
        id: "job_1".to_string(),
        mode: JobMode::Background,
        status: JobStatus::Queued,
        payload: serde_json::to_value(&payload).unwrap(),
        checkpoint: Some(serde_json::to_value(Checkpoint::Unconfirmed).unwrap()),
        result: None,
        error: None,
        progress: JobProgress {
            acknowledged_bytes: 100,
            total_bytes: Some(100),
        },
        creation: CreationState::Known("vid_99".to_string()),
        cancel_requested: false,
        retry_of: Some("job_0".to_string()),
        root_job_id: "job_0".to_string(),
        attempt: 2,
        created_at: "2026-01-01T00:00:00.000Z".to_string(),
        started_at: None,
        finished_at: None,
        updated_at: "2026-01-01T00:00:00.000Z".to_string(),
    };

    let cp = execution::resolve_initial_checkpoint(&job, &payload).unwrap();
    assert_eq!(
        cp,
        Checkpoint::Video {
            video_id: "vid_99".to_string(),
            next_stage: Stage::Thumbnail,
            ads_skipped: false,
        }
    );
}

struct MockReply {
    status: u16,
    reason: &'static str,
    body: String,
}

struct MockHttp {
    base_url: String,
    _handle: thread::JoinHandle<()>,
}

impl MockHttp {
    fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));

        let handle = thread::spawn(move || {
            loop {
                let next = { queue.lock().unwrap().pop_front() };
                let Some(reply) = next else {
                    break;
                };
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(&stream);
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut discard = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut discard);
                }

                let raw = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reply.reason,
                    reply.body.len(),
                    reply.body
                );
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            base_url,
            _handle: handle,
        }
    }
}

struct FailingSaveStore {
    initial: Job,
    fail_after_saves: usize,
    saves: RefCell<usize>,
    saved_checkpoint: RefCell<Option<Value>>,
    saved_ack: RefCell<u64>,
    saved_total: RefCell<Option<u64>>,
    saved_creation: RefCell<CreationState>,
}

impl FailingSaveStore {
    fn new(initial: Job, fail_after_saves: usize) -> Self {
        Self {
            saved_checkpoint: RefCell::new(initial.checkpoint.clone()),
            saved_ack: RefCell::new(initial.progress.acknowledged_bytes),
            saved_total: RefCell::new(initial.progress.total_bytes),
            saved_creation: RefCell::new(initial.creation.clone()),
            initial,
            fail_after_saves,
            saves: RefCell::new(0),
        }
    }
}

impl execution::JobStore for FailingSaveStore {
    fn job(&self) -> &Job {
        &self.initial
    }

    fn current_job(&self) -> crate::queue::Result<Job> {
        let mut j = self.initial.clone();
        j.checkpoint = self.saved_checkpoint.borrow().clone();
        j.progress.acknowledged_bytes = *self.saved_ack.borrow();
        j.progress.total_bytes = *self.saved_total.borrow();
        j.creation = self.saved_creation.borrow().clone();
        Ok(j)
    }

    fn cancel_requested(&self) -> crate::queue::Result<bool> {
        Ok(false)
    }

    fn confirm_not_created(&self) -> crate::queue::Result<()> {
        *self.saved_creation.borrow_mut() = CreationState::None;
        Ok(())
    }

    fn save(
        &self,
        checkpoint: Option<Value>,
        acknowledged: u64,
        total: Option<u64>,
        creation: CreationState,
    ) -> crate::queue::Result<()> {
        let mut count = self.saves.borrow_mut();
        *count += 1;
        if *count > self.fail_after_saves {
            return Err(QueueError::Io(io::Error::other(
                "simulated checkpoint disk error",
            )));
        }
        *self.saved_checkpoint.borrow_mut() = checkpoint;
        *self.saved_ack.borrow_mut() = acknowledged;
        *self.saved_total.borrow_mut() = total;
        *self.saved_creation.borrow_mut() = creation;
        Ok(())
    }
}

#[test]
fn save_failures_preserve_blocked_partial_and_unconfirmed_without_remote_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let video = dir.path().join("clip.mp4");
    let thumb = dir.path().join("thumb.png");
    fs::write(&video, b"hello").unwrap();
    fs::write(&thumb, b"png").unwrap();
    let snap_video = SourceFileSnapshot::capture(&video).unwrap();
    let snap_thumb = SourceFileSnapshot::capture(&thumb).unwrap();

    let mut payload = sample_payload(
        snap_video.canonical_path.clone(),
        Some(snap_thumb.canonical_path.clone()),
    );
    payload.snapshots = UploadSourceSnapshots {
        video: snap_video,
        thumbnail: Some(snap_thumb),
    };
    let payload_val = serde_json::to_value(&payload).unwrap();

    // 1) Blocked wrong-channel when hooks.checkpoint(&Blocked) fails -> JobView & atomic retry
    //    resolve Blocked from finalized job.result and make zero remote calls.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let base_url_srv = base_url.clone();
    let srv_handle = thread::spawn(move || {
        for idx in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = if idx == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nLocation: {base_url_srv}/upload/s1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                let body = r#"{"id":"vid_blk_save","snippet":{"channelId":"UC_OTHER"}}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let listener_addr = base_url;

    let queue = Queue::open(dir.path().join("q")).unwrap();
    let j_blk = queue.enqueue(payload_val.clone()).unwrap();
    // Fail every save after Unconfirmed (init progress=1, Unconfirmed=2, Blocked=3 fails!).
    let store_blk = FailingSaveStore::new(j_blk.clone(), 2);
    let cfg = UploadClientConfig {
        upload_base_url: format!("{listener_addr}/upload"),
        api_base_url: format!("{listener_addr}/api"),
        partner_base_url: format!("{listener_addr}/partner"),
        chunk_size: None,
        retry_base_delay: Some(Duration::from_millis(1)),
    };
    let outcome_blk = execution::execute_upload_job_with_store(
        &store_blk,
        &cfg,
        &|_| Ok("tok".to_string()),
        None,
    )
    .unwrap();
    srv_handle.join().unwrap();

    // Simulate running->finalize persistence on a separate RunningJob so DB reflects finalized outcome
    // while job.checkpoint remains stale (Checkpoint::Unconfirmed).
    let fg_blk = queue.start_foreground(payload_val.clone()).unwrap();
    let fg_blk_id = fg_blk.id().to_string();
    fg_blk
        .save(
            Some(serde_json::to_value(Checkpoint::Unconfirmed).unwrap()),
            5,
            Some(5),
            CreationState::Unconfirmed,
        )
        .unwrap();
    let finalized_blk = fg_blk.execute(|_| Ok(outcome_blk)).unwrap();

    // Stale checkpoint column has Unconfirmed, but finalized result has Blocked!
    let view_blk = JobView::from_job(finalized_blk.clone(), None);
    assert!(view_blk.blocked);
    assert_eq!(view_blk.video_id.as_deref(), Some("vid_blk_save"));
    assert_eq!(view_blk.next_stage, None);

    // Atomic retry_with refuses Blocked even with stale checkpoint column.
    let retry_err = queue
        .retry_with(
            &fg_blk_id,
            None,
            |source, lineage, next_creation, default_cp| {
                prepare_retry_checkpoint(
                    source,
                    lineage,
                    next_creation,
                    default_cp,
                    false,
                    None,
                    None,
                    false,
                )
            },
        )
        .unwrap_err();
    assert!(matches!(retry_err, QueueError::LineageConflict { .. }));

    // Executing blocked job directly makes ZERO remote calls and stays Failed/Blocked.
    let fg_blk_direct = FailingSaveStore::new(finalized_blk, 0);
    let dead_cfg = UploadClientConfig {
        upload_base_url: "http://127.0.0.1:1/upload".to_string(),
        api_base_url: "http://127.0.0.1:1/api".to_string(),
        partner_base_url: "http://127.0.0.1:1/partner".to_string(),
        chunk_size: None,
        retry_base_delay: Some(Duration::from_millis(1)),
    };
    let blocked_noop = execution::execute_upload_job_with_store(
        &fg_blk_direct,
        &dead_cfg,
        &|_| panic!("must not request token for blocked job"),
        None,
    )
    .unwrap();
    assert_eq!(
        blocked_noop
            .clone()
            .with_creation(CreationState::Known("vid_blk_save".to_string())),
        blocked_noop
    );

    // 2) Partial where Thumbnail succeeds, Ads is skipped (403 PERMISSION_DENIED), and
    //    hooks.checkpoint(&Visibility) fails -> result carries Visibility + ads_skipped=true,
    //    so JobView and atomic retry advance to Visibility with ads_skipped=true!
    let mock_partial = MockHttp::start(vec![
        MockReply {
            status: 200,
            reason: "OK",
            body: r#"{"items":[{"id":"vid_p","snippet":{"channelId":"UC_1"}}]}"#.to_string(),
        },
        MockReply {
            status: 200,
            reason: "OK",
            body: r#"{"items":[{}]}"#.to_string(),
        },
        MockReply {
            status: 403,
            reason: "Forbidden",
            body: r#"{"error":{"status":"PERMISSION_DENIED","errors":[{"reason":"forbidden"}]}}"#
                .to_string(),
        },
    ]);
    let fg_part = queue.start_foreground(payload_val.clone()).unwrap();
    let fg_part_id = fg_part.id().to_string();
    fg_part
        .save(
            Some(
                serde_json::to_value(Checkpoint::Video {
                    video_id: "vid_p".to_string(),
                    next_stage: Stage::Thumbnail,
                    ads_skipped: false,
                })
                .unwrap(),
            ),
            5,
            Some(5),
            CreationState::Known("vid_p".to_string()),
        )
        .unwrap();
    let store_part = FailingSaveStore::new(fg_part.current_job().unwrap(), 1);
    let partial_cfg = UploadClientConfig {
        upload_base_url: format!("{}/upload", mock_partial.base_url),
        api_base_url: format!("{}/api", mock_partial.base_url),
        partner_base_url: format!("{}/partner", mock_partial.base_url),
        chunk_size: None,
        retry_base_delay: Some(Duration::from_millis(1)),
    };
    let outcome_part = execution::execute_upload_job_with_store(
        &store_part,
        &partial_cfg,
        &|_| Ok("tok".to_string()),
        None,
    )
    .unwrap();
    let finalized_part = fg_part.execute(|_| Ok(outcome_part)).unwrap();
    assert_eq!(finalized_part.status, JobStatus::Partial);

    let view_part = JobView::from_job(finalized_part, None);
    assert_eq!(view_part.next_stage, Some(Stage::Visibility));
    assert_eq!(view_part.ads_skipped, Some(true));

    let retried_part = queue
        .retry_with(
            &fg_part_id,
            None,
            |source, lineage, next_creation, default_cp| {
                prepare_retry_checkpoint(
                    source,
                    lineage,
                    next_creation,
                    default_cp,
                    false,
                    None,
                    None,
                    false,
                )
            },
        )
        .unwrap();
    let retried_cp = execution::parse_checkpoint(retried_part.checkpoint.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(
        retried_cp,
        Checkpoint::Video {
            video_id: "vid_p".to_string(),
            next_stage: Stage::Visibility,
            ads_skipped: true,
        }
    );

    // 3) Unconfirmed save failure -> ambiguity preserved on finalized job & plain retry refused.
    let big_video = dir.path().join("big_unc.mp4");
    let chunk_sz = 256 * 1024;
    let big_len = chunk_sz + 5;
    fs::write(&big_video, vec![0x11u8; big_len]).unwrap();
    let big_snap = SourceFileSnapshot::capture(&big_video).unwrap();
    let mut unc_payload = sample_payload(big_snap.canonical_path.clone(), None);
    unc_payload.snapshots = UploadSourceSnapshots {
        video: big_snap,
        thumbnail: None,
    };
    let unc_payload_val = serde_json::to_value(&unc_payload).unwrap();

    let unc_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let unc_base = format!("http://{}", unc_listener.local_addr().unwrap());
    let unc_base_srv = unc_base.clone();
    let unc_srv = thread::spawn(move || {
        for idx in 0..2 {
            let (mut stream, _) = unc_listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let t = line.trim_end_matches(['\r', '\n']);
                if t.is_empty() {
                    break;
                }
                if let Some((k, v)) = t.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut discard = vec![0u8; content_len];
                let _ = reader.read_exact(&mut discard);
            }
            let resp = if idx == 0 {
                format!(
                    "HTTP/1.1 200 OK\r\nLocation: {unc_base_srv}/upload/s_unc\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                let end = big_len - 1;
                format!(
                    "HTTP/1.1 308 Resume Incomplete\r\nRange: bytes=0-{end}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let fg_unc = queue.start_foreground(unc_payload_val).unwrap();
    let fg_unc_id = fg_unc.id().to_string();
    // Progress(0, total) succeeds (#1), then Checkpoint::Unconfirmed (#2) fails to save.
    let store_unc = FailingSaveStore::new(fg_unc.current_job().unwrap(), 1);
    let unc_cfg = UploadClientConfig {
        upload_base_url: format!("{unc_base}/upload"),
        api_base_url: format!("{unc_base}/api"),
        partner_base_url: format!("{unc_base}/partner"),
        chunk_size: Some(chunk_sz),
        retry_base_delay: Some(Duration::from_millis(1)),
    };
    let outcome_unc = execution::execute_upload_job_with_store(
        &store_unc,
        &unc_cfg,
        &|_| Ok("tok".to_string()),
        None,
    )
    .unwrap();
    unc_srv.join().unwrap();

    let finalized_unc = fg_unc.execute(|_| Ok(outcome_unc)).unwrap();
    assert_eq!(finalized_unc.creation, CreationState::Unconfirmed);
    assert_eq!(finalized_unc.checkpoint, None);
    let unc_err = queue
        .retry_with(
            &fg_unc_id,
            None,
            |source, lineage, next_creation, default_cp| {
                prepare_retry_checkpoint(
                    source,
                    lineage,
                    next_creation,
                    default_cp,
                    false,
                    None,
                    None,
                    false,
                )
            },
        )
        .unwrap_err();
    assert!(matches!(unc_err, QueueError::UnconfirmedCreation { .. }));
}

#[test]
fn concurrent_blocked_transition_and_atomic_retry_insert_zero_retries() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    let payload = json!({"dummy": true});

    for attempt in 0..8 {
        let fg = queue.start_foreground(payload.clone()).unwrap();
        let job_id = fg.id().to_string();
        let barrier = Arc::new(Barrier::new(9));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let q = queue.clone();
            let id = job_id.clone();
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                q.retry_with(&id, None, |source, lineage, next_creation, default_cp| {
                    prepare_retry_checkpoint(
                        source,
                        lineage,
                        next_creation,
                        default_cp,
                        false,
                        None,
                        None,
                        false,
                    )
                })
            }));
        }

        let blocked_cp = Checkpoint::Blocked {
            video_id: format!("vid_conc_{attempt}"),
            expected_channel_id: "UC_1".to_string(),
            actual_channel_id: "UC_2".to_string(),
            reason: "wrong channel".to_string(),
        };
        barrier.wait();
        // Even when checkpoint column stays None (simulated save failure), result carries Blocked.
        fg.execute(|_| {
            Ok(JobOutcome::failed("wrong channel")
                .with_result(json!({
                    "outcome": "blocked",
                    "video_id": format!("vid_conc_{attempt}"),
                    "checkpoint": blocked_cp,
                }))
                .with_creation(CreationState::Known(format!("vid_conc_{attempt}"))))
        })
        .unwrap();

        for h in handles {
            let res = h.join().unwrap();
            assert!(
                res.is_err(),
                "concurrent retry must never succeed for Running->Blocked job"
            );
        }
        assert_eq!(queue.retry_lineage(&job_id).unwrap().len(), 1);
    }
}

#[test]
fn finalize_queued_job_distinguishes_unknown_readiness_from_idle() {
    let dir = tempfile::tempdir().unwrap();
    let queue = Queue::open(dir.path()).unwrap();
    let job = queue.enqueue(json!({"test": true})).unwrap();
    let job_id = job.id.clone();

    let unknown_out = prepare_queued_output(&queue, job, None, |_, _| {
        Err(RuntimeError::Queue(QueueError::Io(io::Error::other(
            "lock probe failed",
        ))))
    });
    assert_eq!(unknown_out.job_id, job_id);
    assert!(unknown_out.saved);
    assert_eq!(unknown_out.queue_state, "unknown");
    assert!(!unknown_out.worker.is_ready());
    assert!(matches!(
        unknown_out.worker,
        WorkerReadiness::Unknown { .. }
    ));

    let idle_job = queue.enqueue(json!({"test": "idle"})).unwrap();
    let idle_id = idle_job.id.clone();
    let idle_out = prepare_queued_output(&queue, idle_job, None, |_, id| {
        Ok(EnsureWorkerResult {
            job_id: id.to_string(),
            status: crate::queue::WorkerStartStatus::Idle {
                reason: "missing binary".to_string(),
            },
        })
    });
    assert_eq!(idle_out.job_id, idle_id);
    assert!(idle_out.saved);
    assert_eq!(idle_out.queue_state, "idle");
    assert!(!idle_out.worker.is_ready());
    assert!(matches!(idle_out.worker, WorkerReadiness::Idle { .. }));

    let post_err = RuntimeError::PostPersist {
        job_id: job_id.clone(),
        message: "disk full".to_string(),
    };
    assert_eq!(post_err.persisted_job_id(), Some(job_id.as_str()));
    assert!(post_err.to_string().contains(&job_id));
    let json_err = serde_json::to_value(ErrorOutput {
        error: &post_err.to_string(),
        job_id: post_err.persisted_job_id(),
    })
    .unwrap();
    assert_eq!(json_err["job_id"], job_id);
}

#[test]
fn pre_run_failure_with_known_video_preserves_partial_status() {
    let dir = tempfile::tempdir().unwrap();
    let video = dir.path().join("v.mp4");
    let thumb = dir.path().join("t.png");
    fs::write(&video, b"12345").unwrap();
    fs::write(&thumb, b"123").unwrap();
    let snap_v = SourceFileSnapshot::capture(&video).unwrap();
    let snap_t = SourceFileSnapshot::capture(&thumb).unwrap();

    let mut payload = sample_payload(
        snap_v.canonical_path.clone(),
        Some(snap_t.canonical_path.clone()),
    );
    payload.snapshots = UploadSourceSnapshots {
        video: snap_v,
        thumbnail: Some(snap_t),
    };
    let queue = Queue::open(dir.path().join("q")).unwrap();
    let fg = queue
        .start_foreground(serde_json::to_value(&payload).unwrap())
        .unwrap();
    let cp = Checkpoint::Video {
        video_id: "vid_keep".to_string(),
        next_stage: Stage::Thumbnail,
        ads_skipped: false,
    };
    fg.save(
        Some(serde_json::to_value(&cp).unwrap()),
        5,
        Some(5),
        CreationState::Known("vid_keep".to_string()),
    )
    .unwrap();
    let first_done = fg
        .execute(|_| {
            Ok(JobOutcome::partial(
                Some(json!({
                    "outcome": "partial",
                    "video_id": "vid_keep",
                    "next_stage": Stage::Thumbnail,
                    "ads_skipped": false,
                    "checkpoint": cp,
                })),
                Some("initial thumb error".to_string()),
            )
            .with_creation(CreationState::Known("vid_keep".to_string())))
        })
        .unwrap();

    let retry1 = queue
        .retry_with(
            &first_done.id,
            None,
            |source, lineage, next_creation, default_cp| {
                prepare_retry_checkpoint(
                    source,
                    lineage,
                    next_creation,
                    default_cp,
                    false,
                    None,
                    None,
                    false,
                )
            },
        )
        .unwrap();

    // Remove thumbnail before Thumbnail stage retry -> must stay Partial with Known video ID.
    fs::remove_file(&thumb).unwrap();
    let cfg = UploadClientConfig {
        upload_base_url: "http://127.0.0.1:1/upload".to_string(),
        api_base_url: "http://127.0.0.1:1/api".to_string(),
        partner_base_url: "http://127.0.0.1:1/partner".to_string(),
        chunk_size: None,
        retry_base_delay: None,
    };
    queue
        .run_worker(|rj| {
            execution::execute_upload_job_with_store(rj, &cfg, &|_| Ok("tok".to_string()), None)
        })
        .unwrap();
    let done = queue.get(&retry1.id).unwrap().unwrap();
    assert_eq!(done.status, JobStatus::Partial);
    assert_eq!(done.creation, CreationState::Known("vid_keep".to_string()));
    assert_eq!(done.progress.acknowledged_bytes, 5);
    let view = JobView::from_job(done, None);
    assert_eq!(view.next_stage, Some(Stage::Thumbnail));

    // Auth failure before Ads retry also stays Partial with Known video ID and preserved stage.
    let retry2 = queue
        .retry_with(&retry1.id, None, |source, lineage, next_creation, _| {
            let cp_ads = Checkpoint::Video {
                video_id: "vid_keep".to_string(),
                next_stage: Stage::Ads,
                ads_skipped: false,
            };
            let _ = (source, lineage, next_creation);
            Ok(Some(serde_json::to_value(cp_ads).unwrap()))
        })
        .unwrap();
    queue
        .run_worker(|rj| {
            execution::execute_upload_job_with_store(
                rj,
                &cfg,
                &|_| Err(AuthError::ChannelNotFound("UC_1".to_string())),
                None,
            )
        })
        .unwrap();
    let done2 = queue.get(&retry2.id).unwrap().unwrap();
    assert_eq!(done2.status, JobStatus::Partial);
    assert_eq!(done2.creation, CreationState::Known("vid_keep".to_string()));
    assert_eq!(done2.progress.acknowledged_bytes, 5);
    assert_eq!(JobView::from_job(done2, None).next_stage, Some(Stage::Ads));
}
