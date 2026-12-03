//! Multi-threaded blocking UPOS chunked uploader.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::CONTENT_LENGTH;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{BilibiliError, BilibiliHooks, Result, jittered_backoff_sleep};

const CHUNK_RETRY_LIMIT: usize = 3;
const UPOS_CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
const COMPLETE_RETRIES: usize = 2;

/// Bucket metadata returned by Bilibili `/preupload`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UposBucket {
    pub chunk_size: usize,
    pub auth: String,
    pub endpoint: String,
    pub biz_id: usize,
    pub upos_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UposPart {
    pub part_number: usize,
    pub e_tag: String,
}

/// Computes PUT timeout for a chunk: 240s for `<= 10 MiB`, scaled proportionally above.
pub fn chunk_timeout(chunk_size: usize) -> Duration {
    const BASE_SECS: u64 = 240;
    const BASE_CHUNK: u64 = 10 * 1024 * 1024;
    let secs = (chunk_size as u64)
        .saturating_mul(BASE_SECS)
        .div_ceil(BASE_CHUNK);
    Duration::from_secs(secs.max(BASE_SECS))
}

fn resolve_upos_url(bucket: &UposBucket, url_override: Option<&str>) -> String {
    if let Some(override_base) = url_override {
        return format!(
            "{}/{}",
            override_base.trim_end_matches('/'),
            bucket.upos_uri.trim_start_matches("upos://")
        );
    }
    let ep = bucket.endpoint.trim_end_matches('/');
    let path = bucket.upos_uri.trim_start_matches("upos://");
    if ep.starts_with("http://") || ep.starts_with("https://") {
        format!("{ep}/{path}")
    } else {
        format!("https:{ep}/{path}")
    }
}

enum WorkerEvent {
    Confirmed { part: UposPart, bytes: u64 },
    Failed(BilibiliError),
    Cancelled,
}

/// Uploads a local video file to UPOS using `limit` concurrent worker threads (clamped to `>= 1`).
pub fn upload_file_upos(
    client: &Client,
    bucket: &UposBucket,
    video_path: &Path,
    limit: usize,
    upos_url_override: Option<&str>,
    retry_base_delay: Duration,
    hooks: &mut dyn BilibiliHooks,
) -> Result<String> {
    if bucket.chunk_size == 0 {
        return Err(BilibiliError::Custom(
            "UPOS chunk_size must be greater than zero".to_string(),
        ));
    }
    let file = File::open(video_path)?;
    let total_size = file.metadata()?.len();
    if total_size == 0 {
        return Err(BilibiliError::Validation("video file is empty".to_string()));
    }

    let url = resolve_upos_url(bucket, upos_url_override);
    let upload_id = init_upload(client, &url, &bucket.auth)?;
    let parts = upload_chunks_blocking(
        client,
        &url,
        &bucket.auth,
        &upload_id,
        video_path,
        total_size,
        bucket.chunk_size,
        limit,
        retry_base_delay,
        hooks,
    )?;

    complete_upload(
        client,
        &url,
        &bucket.auth,
        &upload_id,
        bucket.biz_id,
        &parts,
        video_path,
        retry_base_delay,
    )?;

    extract_video_filename(&bucket.upos_uri)
}

fn init_upload(client: &Client, url: &str, auth: &str) -> Result<String> {
    let resp: Value = client
        .post(format!("{url}?uploads&output=json"))
        .header("X-Upos-Auth", auth)
        .timeout(UPOS_CONTROL_TIMEOUT)
        .send()?
        .error_for_status()?
        .json()?;
    resp.get("upload_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            BilibiliError::Custom(format!("UPOS init response missing upload_id: {resp}"))
        })
}

#[allow(clippy::too_many_arguments)]
fn upload_chunks_blocking(
    client: &Client,
    url: &str,
    auth: &str,
    upload_id: &str,
    video_path: &Path,
    total_size: u64,
    chunk_size: usize,
    limit: usize,
    retry_base_delay: Duration,
    hooks: &mut dyn BilibiliHooks,
) -> Result<Vec<UposPart>> {
    let chunks_num = total_size.div_ceil(chunk_size as u64) as usize;
    let worker_count = limit.max(1).min(chunks_num.max(1));
    let timeout = chunk_timeout(chunk_size);

    let next_idx = AtomicUsize::new(0);
    let abort = AtomicBool::new(false);
    let acknowledged = AtomicU64::new(0);
    let (tx, rx) = mpsc::channel::<WorkerEvent>();

    let mut parts = Vec::with_capacity(chunks_num);
    let mut final_err: Option<BilibiliError> = None;
    let parts_mutex = Mutex::new(&mut parts);
    let next_idx_ref = &next_idx;
    let abort_ref = &abort;

    thread::scope(|scope| {
        for _ in 0..worker_count {
            let tx = tx.clone();
            scope.spawn(move || {
                let mut f = match File::open(video_path) {
                    Ok(f) => f,
                    Err(e) => {
                        abort_ref.store(true, Ordering::SeqCst);
                        let _ = tx.send(WorkerEvent::Failed(BilibiliError::Io(e)));
                        return;
                    }
                };
                let mut buf = vec![0u8; chunk_size];
                loop {
                    if abort_ref.load(Ordering::SeqCst) {
                        let _ = tx.send(WorkerEvent::Cancelled);
                        return;
                    }
                    let i = next_idx_ref.fetch_add(1, Ordering::SeqCst);
                    if i >= chunks_num {
                        return;
                    }
                    let start = (i as u64) * (chunk_size as u64);
                    let len = (total_size - start).min(chunk_size as u64) as usize;
                    let end = start + (len as u64);

                    if let Err(e) = f.seek(SeekFrom::Start(start)) {
                        abort_ref.store(true, Ordering::SeqCst);
                        let _ = tx.send(WorkerEvent::Failed(BilibiliError::Io(e)));
                        return;
                    }
                    if let Err(e) = f.read_exact(&mut buf[..len]) {
                        abort_ref.store(true, Ordering::SeqCst);
                        let _ = tx.send(WorkerEvent::Failed(BilibiliError::Io(e)));
                        return;
                    }

                    let mut attempts = 0usize;
                    loop {
                        if abort_ref.load(Ordering::SeqCst) {
                            let _ = tx.send(WorkerEvent::Cancelled);
                            return;
                        }
                        let send_res = client
                            .put(url)
                            .header("X-Upos-Auth", auth)
                            .query(&[
                                ("uploadId", upload_id.to_string()),
                                ("chunks", chunks_num.to_string()),
                                ("total", total_size.to_string()),
                                ("chunk", i.to_string()),
                                ("size", len.to_string()),
                                ("partNumber", (i + 1).to_string()),
                                ("start", start.to_string()),
                                ("end", end.to_string()),
                            ])
                            .timeout(timeout)
                            .header(CONTENT_LENGTH, len)
                            .body(buf[..len].to_vec())
                            .send();

                        let put_ok = match send_res {
                            Ok(resp) => resp.error_for_status().map(|_| ()),
                            Err(e) => Err(e),
                        };

                        match put_ok {
                            Ok(()) => {
                                let part = UposPart {
                                    part_number: i + 1,
                                    e_tag: "etag".to_string(),
                                };
                                let _ = tx.send(WorkerEvent::Confirmed {
                                    part,
                                    bytes: len as u64,
                                });
                                break;
                            }
                            Err(err) => {
                                if attempts < CHUNK_RETRY_LIMIT && !abort_ref.load(Ordering::SeqCst)
                                {
                                    attempts += 1;
                                    jittered_backoff_sleep(retry_base_delay, attempts);
                                    continue;
                                }
                                abort_ref.store(true, Ordering::SeqCst);
                                let _ = tx.send(WorkerEvent::Failed(BilibiliError::Http(err)));
                                return;
                            }
                        }
                    }
                }
            });
        }
        drop(tx);

        loop {
            if hooks.is_cancelled() {
                abort.store(true, Ordering::SeqCst);
                if final_err.is_none() {
                    final_err = Some(BilibiliError::Cancelled);
                }
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(WorkerEvent::Confirmed { part, bytes }) => {
                    let ack = acknowledged.fetch_add(bytes, Ordering::SeqCst) + bytes;
                    parts_mutex.lock().unwrap().push(part);
                    hooks.progress(ack, total_size);
                }
                Ok(WorkerEvent::Failed(err)) => {
                    abort.store(true, Ordering::SeqCst);
                    if final_err.is_none() {
                        final_err = Some(err);
                    }
                }
                Ok(WorkerEvent::Cancelled) => {
                    if final_err.is_none() {
                        final_err = Some(BilibiliError::Cancelled);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    if let Some(err) = final_err {
        return Err(err);
    }

    sorted_parts(&parts)
}

#[allow(clippy::too_many_arguments)]
fn complete_upload(
    client: &Client,
    url: &str,
    auth: &str,
    upload_id: &str,
    biz_id: usize,
    parts: &[UposPart],
    video_path: &Path,
    retry_base_delay: Duration,
) -> Result<()> {
    let parts = sorted_parts(parts)?;
    let name = video_path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("video.mp4");
    let biz_id_str = biz_id.to_string();
    let body = json!({ "parts": parts });

    let mut attempts = 0usize;
    loop {
        let res = client
            .post(url)
            .header("X-Upos-Auth", auth)
            .query(&[
                ("name", name),
                ("uploadId", upload_id),
                ("biz_id", biz_id_str.as_str()),
                ("output", "json"),
                ("profile", "ugcupos/bup"),
            ])
            .json(&body)
            .timeout(UPOS_CONTROL_TIMEOUT)
            .send();

        let parsed: Result<Value> = match res {
            Ok(resp) => match resp.error_for_status() {
                Ok(ok_resp) => ok_resp.json().map_err(BilibiliError::Http),
                Err(e) => Err(BilibiliError::Http(e)),
            },
            Err(e) => Err(BilibiliError::Http(e)),
        };

        match parsed {
            Ok(val) if val.get("OK").and_then(Value::as_i64) == Some(1) => return Ok(()),
            Ok(val) => {
                let err = BilibiliError::Custom(format!("UPOS complete returned error: {val}"));
                if attempts < COMPLETE_RETRIES {
                    attempts += 1;
                    jittered_backoff_sleep(retry_base_delay, attempts);
                    continue;
                }
                return Err(err);
            }
            Err(err) => {
                if attempts < COMPLETE_RETRIES {
                    attempts += 1;
                    jittered_backoff_sleep(retry_base_delay, attempts);
                    continue;
                }
                return Err(err);
            }
        }
    }
}

pub fn sorted_parts(parts: &[UposPart]) -> Result<Vec<UposPart>> {
    let mut parts = parts.to_vec();
    parts.sort_by_key(|p| p.part_number);
    for (index, part) in parts.iter().enumerate() {
        if part.part_number != index + 1 {
            return Err(BilibiliError::Custom(format!(
                "UPOS parts are not contiguous: expected partNumber={}, got {}",
                index + 1,
                part.part_number
            )));
        }
    }
    Ok(parts)
}

pub fn extract_video_filename(upos_uri: &str) -> Result<String> {
    Path::new(upos_uri)
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            BilibiliError::Custom("UPOS URI contains no valid video filename".to_string())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bilibili::BilibiliCheckpoint;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex as StdMutex};

    struct RecordingHooks {
        progress_events: Vec<(u64, u64)>,
        cancel_after_chunks: Option<usize>,
    }

    impl BilibiliHooks for RecordingHooks {
        fn progress(&mut self, acknowledged: u64, total: u64) {
            self.progress_events.push((acknowledged, total));
        }

        fn checkpoint(&mut self, _cp: &BilibiliCheckpoint) -> std::result::Result<(), String> {
            Ok(())
        }

        fn is_cancelled(&self) -> bool {
            self.cancel_after_chunks
                .is_some_and(|n| self.progress_events.len() >= n)
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> (String, String, Vec<u8>) {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end;
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                header_end = raw.len();
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let header_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let first_line = header_str.lines().next().unwrap_or("").to_string();
        let mut parts = first_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let content_len = header_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut body = raw[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        body.truncate(content_len);
        (method, target, body)
    }

    #[test]
    fn chunk_timeout_scales_above_ten_mib() {
        assert_eq!(chunk_timeout(4 * 1024 * 1024), Duration::from_secs(240));
        assert_eq!(chunk_timeout(10 * 1024 * 1024), Duration::from_secs(240));
        assert_eq!(chunk_timeout(100 * 1024 * 1024), Duration::from_secs(2400));
    }

    #[test]
    fn sorted_parts_rejects_gaps() {
        let p = |n| UposPart {
            part_number: n,
            e_tag: "etag".into(),
        };
        assert!(sorted_parts(&[p(3), p(1), p(2)]).is_ok());
        assert!(sorted_parts(&[p(1), p(3)]).is_err());
    }

    #[test]
    fn concurrent_upos_upload_sorts_parts_and_reports_confirmed_progress() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let put_requests = Arc::new(StdMutex::new(Vec::new()));
        let complete_body = Arc::new(StdMutex::new(Option::<Value>::None));

        let put_requests_srv = Arc::clone(&put_requests);
        let complete_body_srv = Arc::clone(&complete_body);
        let srv = thread::spawn(move || {
            // 1 init + 3 PUT + 1 complete = 5 requests
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, target, body) = read_http_request(&mut stream);
                if method == "POST" && target.contains("?uploads") {
                    let resp = r#"{"upload_id":"uid-1"}"#;
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    );
                    stream.write_all(http.as_bytes()).unwrap();
                } else if method == "PUT" {
                    put_requests_srv.lock().unwrap().push((target, body));
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                } else if method == "POST" {
                    *complete_body_srv.lock().unwrap() =
                        Some(serde_json::from_slice(&body).unwrap());
                    let resp = r#"{"OK":1}"#;
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    );
                    stream.write_all(http.as_bytes()).unwrap();
                }
            }
        });

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), b"abcdefghij").unwrap(); // 10 bytes, chunk_size=4 => 3 chunks

        let bucket = UposBucket {
            chunk_size: 4,
            auth: "auth-tok".into(),
            endpoint: format!("http://{addr}"),
            biz_id: 42,
            upos_uri: "upos://ugc/video_key_123.mp4".into(),
        };
        let client = Client::builder().no_proxy().build().unwrap();
        let mut hooks = RecordingHooks {
            progress_events: Vec::new(),
            cancel_after_chunks: None,
        };
        let filename = upload_file_upos(
            &client,
            &bucket,
            tmp.path(),
            3,
            None,
            Duration::from_millis(1),
            &mut hooks,
        )
        .unwrap();
        srv.join().unwrap();

        assert_eq!(filename, "video_key_123");
        assert_eq!(hooks.progress_events.len(), 3);
        assert_eq!(hooks.progress_events.last(), Some(&(10, 10)));
        let requests = put_requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for (part, expected) in [b"abcd".as_slice(), b"efgh", b"ij"].into_iter().enumerate() {
            let query = format!("partNumber={}", part + 1);
            let (_, body) = requests
                .iter()
                .find(|(target, _)| target.split(['?', '&']).any(|param| param == query))
                .unwrap();
            assert_eq!(body.as_slice(), expected);
        }
        let completed = complete_body.lock().unwrap().clone().unwrap();
        assert_eq!(
            completed["parts"],
            json!([
                {"partNumber": 1, "eTag": "etag"},
                {"partNumber": 2, "eTag": "etag"},
                {"partNumber": 3, "eTag": "etag"}
            ])
        );
    }

    #[test]
    fn cancellation_stops_remaining_chunks() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let (method, target, _) = read_http_request(&mut stream);
                if method == "POST" && target.contains("?uploads") {
                    let resp = r#"{"upload_id":"uid-cancel"}"#;
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    );
                    let _ = stream.write_all(http.as_bytes());
                } else if method == "PUT" {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), vec![b'x'; 20]).unwrap(); // 5 chunks of 4 bytes

        let bucket = UposBucket {
            chunk_size: 4,
            auth: "auth-tok".into(),
            endpoint: format!("http://{addr}"),
            biz_id: 1,
            upos_uri: "upos://ugc/v.mp4".into(),
        };
        let client = Client::builder().no_proxy().build().unwrap();
        let mut hooks = RecordingHooks {
            progress_events: Vec::new(),
            cancel_after_chunks: Some(1),
        };
        let err = upload_file_upos(
            &client,
            &bucket,
            tmp.path(),
            1,
            None,
            Duration::from_millis(1),
            &mut hooks,
        )
        .unwrap_err();
        drop(srv);
        assert!(matches!(err, BilibiliError::Cancelled));
    }
}
