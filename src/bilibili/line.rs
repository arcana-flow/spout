//! Bilibili UPOS upload line selection, speed probing, and `preupload` bucket acquisition.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::header::COOKIE;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::auth::BilibiliCredentials;
use super::upos::UposBucket;
use super::{BilibiliError, BilibiliHooks, Result, jittered_backoff_sleep};

const PROBE_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_LINE_TIMEOUT: Duration = Duration::from_secs(15);
const PRE_UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_PROBE_POST_MB: f64 = 0.1;
const PREUPLOAD_TRANSIENT_RETRIES: usize = 3;
const PREUPLOAD_RATELIMIT_RETRIES: usize = 5;

/// Supported Bilibili UPOS upload lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UploadLine {
    #[default]
    Auto,
    Bldsa,
    Cnbldsa,
    Andsa,
    Atdsa,
    Bda2,
    Cnbd,
    Anbd,
    Atbd,
    Tx,
    Cntx,
    Antx,
    Attx,
    Txa,
    Alia,
    Estx,
    Akbd,
}

impl UploadLine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Bldsa => "bldsa",
            Self::Cnbldsa => "cnbldsa",
            Self::Andsa => "andsa",
            Self::Atdsa => "atdsa",
            Self::Bda2 => "bda2",
            Self::Cnbd => "cnbd",
            Self::Anbd => "anbd",
            Self::Atbd => "atbd",
            Self::Tx => "tx",
            Self::Cntx => "cntx",
            Self::Antx => "antx",
            Self::Attx => "attx",
            Self::Txa => "txa",
            Self::Alia => "alia",
            Self::Estx => "estx",
            Self::Akbd => "akbd",
        }
    }

    pub fn to_line(self) -> Option<Line> {
        match self {
            Self::Auto => None,
            Self::Bldsa => Some(bldsa()),
            Self::Cnbldsa => Some(cnbldsa()),
            Self::Andsa => Some(andsa()),
            Self::Atdsa => Some(atdsa()),
            Self::Bda2 => Some(bda2()),
            Self::Cnbd => Some(cnbd()),
            Self::Anbd => Some(anbd()),
            Self::Atbd => Some(atbd()),
            Self::Tx => Some(tx()),
            Self::Cntx => Some(cntx()),
            Self::Antx => Some(antx()),
            Self::Attx => Some(attx()),
            Self::Txa => Some(txa()),
            Self::Alia => Some(alia()),
            Self::Estx => Some(estx()),
            Self::Akbd => Some(akbd()),
        }
    }
}

impl fmt::Display for UploadLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UploadLine {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "bldsa" => Ok(Self::Bldsa),
            "cnbldsa" => Ok(Self::Cnbldsa),
            "andsa" => Ok(Self::Andsa),
            "atdsa" => Ok(Self::Atdsa),
            "bda2" => Ok(Self::Bda2),
            "cnbd" => Ok(Self::Cnbd),
            "anbd" => Ok(Self::Anbd),
            "atbd" => Ok(Self::Atbd),
            "tx" => Ok(Self::Tx),
            "cntx" => Ok(Self::Cntx),
            "antx" => Ok(Self::Antx),
            "attx" => Ok(Self::Attx),
            "txa" => Ok(Self::Txa),
            "alia" => Ok(Self::Alia),
            "estx" => Ok(Self::Estx),
            "akbd" => Ok(Self::Akbd),
            other => Err(format!("unknown Bilibili upload line: {other}")),
        }
    }
}

/// Concrete UPOS CDN line definition.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Line {
    pub os: String,
    pub probe_url: String,
    pub query: String,
    #[serde(skip)]
    pub cost_ms: u128,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            cost_ms: u128::MAX,
            ..bldsa()
        }
    }
}

pub fn bldsa() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=bldsa&probe_version=20221109".into(),
        probe_url: "//upos-cs-upcdnbldsa.bilivideo.com/OK".into(),
        cost_ms: 0,
    }
}

pub fn cnbldsa() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=cnbldsa&probe_version=20221109".into(),
        probe_url: "//upos-cs-upcdnbldsa.bilivideo.cn/OK".into(),
        cost_ms: 0,
    }
}

pub fn andsa() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=andsa&probe_version=20221109".into(),
        probe_url: "//c3350892csdsa.anitama.cn/OK".into(),
        cost_ms: 0,
    }
}

pub fn atdsa() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=atdsa&probe_version=20221109".into(),
        probe_url: "//c3350892csdsa.anitama.net/OK".into(),
        cost_ms: 0,
    }
}

pub fn bda2() -> Line {
    Line {
        os: "upos".into(),
        query: "probe_version=20221109&upcdn=bda2&zone=cs".into(),
        probe_url: "//upos-cs-upcdnbda2.bilivideo.com/OK".into(),
        cost_ms: 0,
    }
}

pub fn cnbd() -> Line {
    Line {
        os: "upos".into(),
        query: "probe_version=20221109&upcdn=cnbd&zone=cs".into(),
        probe_url: "//upos-cs-upcdnbd.bilivideo.cn/OK".into(),
        cost_ms: 0,
    }
}

pub fn anbd() -> Line {
    Line {
        os: "upos".into(),
        query: "probe_version=20221109&upcdn=anbd&zone=cs".into(),
        probe_url: "//c3350892csbd.anitama.cn/OK".into(),
        cost_ms: 0,
    }
}

pub fn atbd() -> Line {
    Line {
        os: "upos".into(),
        query: "probe_version=20221109&upcdn=atbd&zone=cs".into(),
        probe_url: "//c3350892csbd.anitama.net/OK".into(),
        cost_ms: 0,
    }
}

pub fn tx() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=tx&probe_version=20221109".into(),
        probe_url: "//upos-cs-upcdntx.bilivideo.com/OK".into(),
        cost_ms: 0,
    }
}

pub fn cntx() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=cntx&probe_version=20221109".into(),
        probe_url: "//upos-cs-upcdntx.bilivideo.com/OK".into(),
        cost_ms: 0,
    }
}

pub fn antx() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=antx&probe_version=20221109".into(),
        probe_url: "//c3350892cstx.anitama.cn/OK".into(),
        cost_ms: 0,
    }
}

pub fn attx() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=attx&probe_version=20221109".into(),
        probe_url: "//c3350892cstx.anitama.net/OK".into(),
        cost_ms: 0,
    }
}

pub fn txa() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=txa&probe_version=20221109".into(),
        probe_url: "//upos-cs-upcdntxa.bilivideo.com/OK".into(),
        cost_ms: 0,
    }
}

pub fn alia() -> Line {
    Line {
        os: "upos".into(),
        query: "zone=cs&upcdn=alia&probe_version=20221109".into(),
        probe_url: "//upos-cs-upcdnalia.bilivideo.com/OK".into(),
        cost_ms: 0,
    }
}

pub fn estx() -> Line {
    Line {
        os: "upos".into(),
        query: "probe_version=20250923&upcdn=estx&zone=cs".into(),
        probe_url: "//e17962d5cstx.esheep.com/OK".into(),
        cost_ms: 0,
    }
}

pub fn akbd() -> Line {
    Line {
        os: "upos".into(),
        query: "probe_version=20250923&upcdn=akbd&zone=cs".into(),
        probe_url: "//bb27c891csbd.aikobo.cn/OK".into(),
        cost_ms: 0,
    }
}

#[derive(Debug, Deserialize)]
struct ProbeResponse {
    lines: Vec<Line>,
    #[serde(default)]
    probe: Value,
}

/// Resolves the active [`Line`] for an upload, probing if `UploadLine::Auto`.
/// Falls back to `bldsa` if all probes fail.
pub fn resolve_line(client: &Client, member_base: &str, requested: UploadLine) -> Line {
    if let Some(line) = requested.to_line() {
        return line;
    }
    probe_line(client, member_base).unwrap_or_else(|_| bldsa())
}

pub fn probe_line(client: &Client, member_base: &str) -> Result<Line> {
    let url = format!("{}/preupload?r=probe", member_base.trim_end_matches('/'));
    let res: ProbeResponse = client
        .get(url)
        .timeout(PROBE_LIST_TIMEOUT)
        .send()?
        .json()?;
    select_line(client, &res.probe, res.lines, PROBE_LINE_TIMEOUT)
}

fn select_line(
    client: &Client,
    probe: &Value,
    lines: Vec<Line>,
    per_line_timeout: Duration,
) -> Result<Line> {
    let mut best = Line {
        cost_ms: u128::MAX,
        ..bldsa()
    };
    let use_get = !probe["get"].is_null();
    let post_len = probe_post_bytes(probe);

    for mut line in lines {
        let target = normalize_probe_url(&line.probe_url);
        let started = Instant::now();
        let req = if use_get {
            client.get(&target)
        } else {
            client.post(&target).body(vec![0u8; post_len])
        };
        if let Ok(resp) = req.timeout(per_line_timeout).send()
            && resp.status().is_success()
        {
            line.cost_ms = started.elapsed().as_millis();
            if line.cost_ms < best.cost_ms {
                best = line;
            }
        }
    }

    if best.cost_ms == u128::MAX {
        return Err(BilibiliError::Custom(
            "all Bilibili upload line probes failed".to_string(),
        ));
    }
    Ok(best)
}

fn normalize_probe_url(raw: &str) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else {
        format!("https:{raw}")
    }
}

fn probe_post_bytes(probe: &Value) -> usize {
    let mb = probe["post"]
        .as_f64()
        .filter(|mb| mb.is_finite() && *mb > 0.0)
        .unwrap_or(DEFAULT_PROBE_POST_MB);
    (mb * 1024.0 * 1024.0) as usize
}

/// Calls Bilibili `/preupload` to obtain a UPOS bucket, retrying transient errors and `code: 601` rate limits.
#[allow(clippy::too_many_arguments)]
pub fn preupload(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    line: &Line,
    file_name: &str,
    total_size: u64,
    chunk_size_override: Option<usize>,
    retry_base_delay: Duration,
    mut hooks: Option<&mut dyn BilibiliHooks>,
) -> Result<UposBucket> {
    let url = format!(
        "{}/preupload?{}",
        member_base.trim_end_matches('/'),
        line.query
    );
    let size_str = total_size.to_string();
    let query_params = [
        ("name", file_name),
        ("r", "upos"),
        ("profile", "ugcupos/bup"),
        ("ssl", "0"),
        ("version", "2.14.0"),
        ("build", "2140000"),
        ("size", size_str.as_str()),
    ];

    let mut transient_left = PREUPLOAD_TRANSIENT_RETRIES;
    let mut ratelimit_left = PREUPLOAD_RATELIMIT_RETRIES;
    let mut transient_attempt = 0usize;
    let mut ratelimit_attempt = 0usize;

    loop {
        let send_res = client
            .get(&url)
            .header(COOKIE, creds.cookie_header())
            .query(&query_params)
            .timeout(PRE_UPLOAD_TIMEOUT)
            .send();

        match send_res {
            Err(err) => {
                if transient_left > 0 {
                    transient_left -= 1;
                    transient_attempt += 1;
                    jittered_backoff_sleep(retry_base_delay, transient_attempt);
                    continue;
                }
                return Err(BilibiliError::Http(err));
            }
            Ok(resp) if resp.status().is_server_error() => {
                let status = resp.status();
                if transient_left > 0 {
                    transient_left -= 1;
                    transient_attempt += 1;
                    jittered_backoff_sleep(retry_base_delay, transient_attempt);
                    continue;
                }
                return Err(BilibiliError::Custom(format!(
                    "preupload failed with HTTP {status}"
                )));
            }
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text()?;
                if !status.is_success() {
                    if let Ok(json) = serde_json::from_str::<Value>(&body)
                        && let Some(code) = json.get("code").and_then(Value::as_i64)
                        && code == 601
                    {
                        let message = json
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("upload rate limited")
                            .to_string();
                        if ratelimit_left > 0 {
                            if let Some(h) = hooks.as_deref_mut()
                                && let Err(reason) = h.on_rate_limit()
                            {
                                return Err(BilibiliError::RateLimited {
                                    code,
                                    message: reason,
                                });
                            }
                            ratelimit_left -= 1;
                            ratelimit_attempt += 1;
                            jittered_backoff_sleep(retry_base_delay, ratelimit_attempt);
                            continue;
                        }
                        return Err(BilibiliError::RateLimited { code, message });
                    }
                    return Err(BilibiliError::Custom(format!(
                        "preupload failed (HTTP {status}): {body}"
                    )));
                }

                // Some Bilibili responses return HTTP 200 with code=601 in JSON
                if let Ok(json) = serde_json::from_str::<Value>(&body)
                    && let Some(code) = json.get("code").and_then(Value::as_i64)
                    && code != 0
                {
                    let message = json
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("preupload error")
                        .to_string();
                    if code == 601 {
                        if ratelimit_left > 0 {
                            if let Some(h) = hooks.as_deref_mut()
                                && let Err(reason) = h.on_rate_limit()
                            {
                                return Err(BilibiliError::RateLimited {
                                    code,
                                    message: reason,
                                });
                            }
                            ratelimit_left -= 1;
                            ratelimit_attempt += 1;
                            jittered_backoff_sleep(retry_base_delay, ratelimit_attempt);
                            continue;
                        }
                        return Err(BilibiliError::RateLimited { code, message });
                    }
                    return Err(BilibiliError::Api { code, message });
                }

                let mut bucket: UposBucket = serde_json::from_str(&body).map_err(|e| {
                    BilibiliError::Custom(format!("failed to parse preupload bucket: {e}"))
                })?;
                if let Some(override_size) = chunk_size_override {
                    bucket.chunk_size = override_size;
                }
                if bucket.chunk_size == 0 {
                    return Err(BilibiliError::Custom(
                        "UPOS chunk_size must be greater than zero".to_string(),
                    ));
                }
                return Ok(bucket);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bilibili::auth::BiliCookie;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    fn test_creds() -> BilibiliCredentials {
        BilibiliCredentials {
            mid: "123".into(),
            uname: "tester".into(),
            cookies: vec![
                BiliCookie {
                    name: "SESSDATA".into(),
                    value: "sess".into(),
                    domain: None,
                    expires: None,
                },
                BiliCookie {
                    name: "bili_jct".into(),
                    value: "csrf".into(),
                    domain: None,
                    expires: None,
                },
            ],
            access_token: None,
            refresh_token: None,
            platform: None,
            expires_at: None,
        }
    }

    fn spawn_scripted_server(
        responses: Vec<(&'static str, String)>,
    ) -> (String, Arc<AtomicUsize>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let handle = thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    #[test]
    fn preupload_retries_5xx_then_succeeds() {
        let bucket_json = r#"{"chunk_size":1048576,"auth":"a","endpoint":"//127.0.0.1:1","biz_id":9,"upos_uri":"upos://b/obj.mp4"}"#.to_string();
        let (base, hits, handle) = spawn_scripted_server(vec![
            ("503 Service Unavailable", "temporary".to_string()),
            ("200 OK", bucket_json),
        ]);
        let client = Client::builder().no_proxy().build().unwrap();
        let bucket = preupload(
            &client,
            &base,
            &test_creds(),
            &bldsa(),
            "video.mp4",
            100,
            None,
            Duration::from_millis(1),
            None,
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(bucket.chunk_size, 1_048_576);
        assert_eq!(bucket.upos_uri, "upos://b/obj.mp4");
    }

    #[test]
    fn preupload_retries_601_rate_limit_up_to_five_times() {
        let limited = r#"{"code":601,"message":"too fast"}"#.to_string();
        let responses = vec![("403 Forbidden", limited); 6];
        let (base, hits, handle) = spawn_scripted_server(responses);
        let client = Client::builder().no_proxy().build().unwrap();
        let err = preupload(
            &client,
            &base,
            &test_creds(),
            &bldsa(),
            "video.mp4",
            100,
            None,
            Duration::from_millis(1),
            None,
        )
        .unwrap_err();
        handle.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 6);
        assert!(matches!(err, BilibiliError::RateLimited { code: 601, .. }));
    }

    #[test]
    fn probe_line_skips_failing_and_picks_fastest() {
        let fast_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fast_addr = fast_listener.local_addr().unwrap();
        let fast_srv = thread::spawn(move || {
            let (mut s, _) = fast_listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
        });

        let probe_json = serde_json::json!({
            "OK": 1,
            "probe": {"get": {}},
            "lines": [
                {"os": "upos", "probe_url": "http://127.0.0.1:1/OK", "query": "upcdn=bad"},
                {"os": "upos", "probe_url": format!("http://{fast_addr}/OK"), "query": "upcdn=fast"}
            ]
        })
        .to_string();
        let (base, _, probe_srv) = spawn_scripted_server(vec![("200 OK", probe_json)]);

        let client = Client::builder().no_proxy().build().unwrap();
        let line = probe_line(&client, &base).unwrap();
        probe_srv.join().unwrap();
        fast_srv.join().unwrap();
        assert_eq!(line.query, "upcdn=fast");
    }
}
