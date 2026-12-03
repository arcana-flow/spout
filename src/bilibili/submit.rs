//! Bilibili submission validation, cover upload, and Web/App/BCut submission APIs.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::blocking::Client;
use reqwest::header::{COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::auth::{AppKeyStore, BilibiliCredentials, now_unix, signed_pairs};
use super::line::UploadLine;
use super::{BilibiliError, Result};

const SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);
const SCHEDULE_LEAD_SECS: u64 = 4 * 3600;
const TITLE_MAX_CHARS: usize = 80;

/// Bilibili archive submission endpoint selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubmitApi {
    #[default]
    Web,
    App,
    BCut,
}

impl SubmitApi {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::App => "app",
            Self::BCut => "bcut",
        }
    }
}

impl fmt::Display for SubmitApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SubmitApi {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "web" => Ok(Self::Web),
            "app" => Ok(Self::App),
            "bcut" | "bcut_android" | "b-cut" => Ok(Self::BCut),
            other => Err(format!("unknown Bilibili submit API: {other}")),
        }
    }
}

/// Copyright declaration for a Bilibili video archive.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Copyright {
    #[default]
    Original,
    Reprint {
        source: String,
    },
}

/// Target visibility on Bilibili (`Unlisted` is unsupported on Bilibili).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Private,
    Unlisted,
    Public,
}

/// Single uploaded video part entry (v1 submits one item; `Vec` reserves v2 multi-P).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiliVideo {
    pub title: Option<String>,
    pub filename: String,
    pub desc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cid: Option<u64>,
}

/// Complete Bilibili upload & submission parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliSubmit {
    pub video_path: PathBuf,
    pub thumbnail_path: Option<PathBuf>,
    pub title: String,
    pub description: String,
    pub visibility: Visibility,
    /// Scheduled publication timestamp (10-digit Unix seconds, must be > now + 4h).
    pub publish_at: Option<u64>,
    pub tid: u16,
    pub tid_v2: Option<u32>,
    pub tags: Vec<String>,
    pub copyright: Copyright,
    pub dynamic: String,
    pub no_reprint: bool,
    pub dolby: bool,
    pub hires: bool,
    pub charging: Option<super::BilibiliCharging>,
    pub save_as_draft: bool,
    pub up_selection_reply: bool,
    pub up_close_reply: bool,
    pub up_close_danmu: bool,
    pub extra_fields: Option<HashMap<String, Value>>,
    pub chapters: Option<super::BilibiliChapters>,
    pub line: UploadLine,
    pub limit: usize,
    pub chunk_size: Option<usize>,
    pub submit_api: SubmitApi,
}

/// Result of calling the final Bilibili archive submission endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitResponse {
    Accepted { bvid: String, aid: u64 },
    Rejected { code: i64, message: String },
    Unconfirmed { error: String },
}

/// Validates Bilibili submission inputs and credential capabilities prior to upload.
pub fn validate_submit(
    submit: &BilibiliSubmit,
    creds: &BilibiliCredentials,
    now_secs: u64,
) -> Result<()> {
    if submit.submit_api != SubmitApi::Web && (submit.charging.is_some() || submit.save_as_draft) {
        return Err(BilibiliError::Validation(
            "Bilibili charging and draft mode require the Web submission API".into(),
        ));
    }
    if let Some(charging) = &submit.charging {
        charging.validate()?;
        if submit.visibility != Visibility::Public || submit.copyright != Copyright::Original {
            return Err(BilibiliError::Validation(
                "Bilibili charging requires a public original submission".into(),
            ));
        }
    }
    if let Some(chapters) = &submit.chapters {
        if submit.submit_api != SubmitApi::Web {
            return Err(BilibiliError::Validation(
                "Bilibili chapters require the Web submission API".to_string(),
            ));
        }
        chapters.validate()?;
    }
    if submit.visibility == Visibility::Unlisted {
        return Err(BilibiliError::Validation(
            "Bilibili does not support 'unlisted' visibility; use 'private' or 'public'"
                .to_string(),
        ));
    }
    if submit.tid == 0 {
        return Err(BilibiliError::Validation(
            "Bilibili upload requires a non-zero --tid partition ID".to_string(),
        ));
    }
    let clean_tags: Vec<&str> = submit
        .tags
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if clean_tags.is_empty() {
        return Err(BilibiliError::Validation(
            "Bilibili upload requires at least one non-empty --tag".to_string(),
        ));
    }
    if let Copyright::Reprint { source } = &submit.copyright
        && source.trim().is_empty()
    {
        return Err(BilibiliError::Validation(
            "Bilibili reprint uploads require a non-empty --source".to_string(),
        ));
    }
    if let Some(dtime) = submit.publish_at {
        if dtime > u64::from(u32::MAX) {
            return Err(BilibiliError::Validation(
                "Bilibili --publish-at exceeds the maximum supported Unix timestamp".to_string(),
            ));
        }
        if submit.visibility == Visibility::Private {
            return Err(BilibiliError::Validation(
                "--publish-at cannot be combined with --visibility private on Bilibili".to_string(),
            ));
        }
        if dtime <= now_secs.saturating_add(SCHEDULE_LEAD_SECS) {
            return Err(BilibiliError::Validation(
                "Bilibili --publish-at must be more than 4 hours in the future".to_string(),
            ));
        }
    }
    if let Some(extra) = &submit.extra_fields {
        let payload = archive_fields(submit, "", None, None);
        for key in extra.keys() {
            if matches!(
                key.as_str(),
                "tid_v2"
                    | "upower_level_id"
                    | "upower_mode"
                    | "preview"
                    | "csrf"
                    | "id"
                    | "has_chapter"
            ) || payload.get(key).is_some()
            {
                return Err(BilibiliError::Validation(format!(
                    "Bilibili extra field '{key}' conflicts with an archive field"
                )));
            }
        }
    }
    if !creds.has_web_cookies() {
        return Err(BilibiliError::Auth(
            "Bilibili credentials must contain SESSDATA and bili_jct".to_string(),
        ));
    }
    if matches!(submit.submit_api, SubmitApi::App | SubmitApi::BCut)
        && creds
            .access_token
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_none()
    {
        return Err(BilibiliError::Auth(format!(
            "Bilibili {} submit API requires access_token (use TV QR login)",
            submit.submit_api
        )));
    }
    Ok(())
}

/// Truncates a title to at most `max_chars` Unicode scalar values, appending `...` when truncated.
pub fn truncate_title(title: &str, max_chars: usize) -> String {
    if title.chars().count() <= max_chars {
        return title.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = title.chars().take(keep).collect();
    format!("{prefix}...")
}

/// Uploads a local cover image to Bilibili `/x/vu/web/cover/up`.
pub fn cover_up(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    image_bytes: &[u8],
) -> Result<String> {
    let csrf = creds.csrf()?;
    let encoded = STANDARD.encode(image_bytes);
    let data_uri = format!("data:image/jpeg;base64,{encoded}");
    let url = format!("{}/x/vu/web/cover/up", member_base.trim_end_matches('/'));
    let resp = client
        .post(url)
        .header(COOKIE, creds.cookie_header())
        .form(&[("cover", data_uri.as_str()), ("csrf", csrf)])
        .timeout(SUBMIT_TIMEOUT)
        .send()?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        return Err(BilibiliError::Custom(format!(
            "cover upload failed (HTTP {status}): {text}"
        )));
    }

    let body: Value = resp.json()?;
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let message = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("cover upload failed")
            .to_string();
        return Err(BilibiliError::Api { code, message });
    }
    body.get("data")
        .and_then(|d| d.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| BilibiliError::Custom("cover upload response missing url".to_string()))
}

/// Builds the JSON archive payload sent to Bilibili's add endpoints.
pub fn build_archive_payload(
    submit: &BilibiliSubmit,
    video_filename: &str,
    cid: Option<u64>,
    cover_url: Option<&str>,
) -> Value {
    let mut payload = archive_fields(submit, video_filename, cid, cover_url);
    if let Some(extra) = &submit.extra_fields {
        let fields = payload
            .as_object_mut()
            .expect("archive fields are an object");
        for (key, value) in extra {
            if key != "tid_v2" {
                fields.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    payload
}

fn archive_fields(
    submit: &BilibiliSubmit,
    video_filename: &str,
    cid: Option<u64>,
    cover_url: Option<&str>,
) -> Value {
    let (copyright, source) = match &submit.copyright {
        Copyright::Original => (1u8, String::new()),
        Copyright::Reprint { source } => (2u8, source.clone()),
    };
    let clean_tags: Vec<&str> = submit
        .tags
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let tag = clean_tags.join(",");
    let title = truncate_title(&submit.title, TITLE_MAX_CHARS);
    let part_title = submit
        .video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| truncate_title(s, TITLE_MAX_CHARS));
    let videos = vec![BiliVideo {
        title: part_title,
        filename: video_filename.to_string(),
        desc: String::new(),
        cid,
    }];
    let is_only_self = match submit.visibility {
        Visibility::Private => Some(1u8),
        Visibility::Public | Visibility::Unlisted => None,
    };
    let mut payload = json!({
        "copyright": copyright,
        "source": source,
        "tid": submit.tid,
        "cover": cover_url.unwrap_or(""),
        "title": title,
        "desc_format_id": 0,
        "desc": submit.description,
        "dynamic": submit.dynamic,
        "subtitle": { "open": 0, "lan": "" },
        "tag": tag,
        "videos": videos,
        "dtime": submit.publish_at,
        "open_subtitle": false,
        "interactive": 0,
        "dolby": u8::from(submit.dolby),
        "lossless_music": u8::from(submit.hires),
        "no_reprint": u8::from(submit.no_reprint),
        "is_only_self": is_only_self,
        "charging_pay": u8::from(submit.charging.is_some()),
        "up_selection_reply": submit.up_selection_reply,
        "up_close_reply": submit.up_close_reply,
        "up_close_danmu": submit.up_close_danmu,
    });

    if submit.chapters.is_some() {
        payload["has_chapter"] = json!(true);
    }
    if let Some(charging) = &submit.charging {
        payload["upower_level_id"] = json!(charging.tier_id);
        payload["upower_mode"] = json!(0);
        payload["preview"] = match charging.preview {
            Some(preview) => {
                json!({"need_preview": 1, "start_time": 0, "end_time": preview.end_secs})
            }
            None => json!({"need_preview": 0, "start_time": 0, "end_time": 0}),
        };
    }
    if let Some(tid_v2) = submit.tid_v2 {
        payload["tid_v2"] = json!(tid_v2);
    }

    payload
}

/// Submits an uploaded video archive using Web, App, or BCut endpoint.
pub fn submit_archive(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    submit: &BilibiliSubmit,
    video_filename: &str,
    cid: u64,
    cover_url: Option<&str>,
) -> SubmitResponse {
    let cid = (submit.submit_api == SubmitApi::Web).then_some(cid);
    let payload = build_archive_payload(submit, video_filename, cid, cover_url);
    let send_res = match submit.submit_api {
        SubmitApi::Web => send_web_submit(client, member_base, creds, &payload),
        SubmitApi::App => send_app_submit(client, member_base, creds, &payload),
        SubmitApi::BCut => send_bcut_submit(client, member_base, creds, &payload),
    };

    match send_res {
        Err(err) => SubmitResponse::Unconfirmed { error: err },
        Ok(val) => parse_submit_response(&val),
    }
}

fn send_web_submit(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    payload: &Value,
) -> std::result::Result<Value, String> {
    let csrf = creds.csrf().map_err(|e| e.to_string())?;
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let url = format!("{}/x/vu/web/add/v3", member_base.trim_end_matches('/'));
    let resp = client
        .post(url)
        .header(COOKIE, creds.cookie_header())
        .header(
            USER_AGENT,
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
        )
        .query(&[("t", ts_ms.to_string()), ("csrf", csrf.to_string())])
        .json(payload)
        .timeout(SUBMIT_TIMEOUT)
        .send()
        .map_err(|e| e.to_string())?;

    read_submit_response(resp)
}

fn send_app_submit(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    payload: &Value,
) -> std::result::Result<Value, String> {
    let access_key = creds
        .access_token
        .as_deref()
        .ok_or_else(|| "missing access_token for App submit".to_string())?;
    let mut query = BTreeMap::new();
    query.insert("access_key", access_key.to_string());
    query.insert("appkey", AppKeyStore::BiliTV.app_key().to_string());
    query.insert("build", "7800300".to_string());
    query.insert("c_locale", "zh-Hans_CN".to_string());
    query.insert("channel", "bili".to_string());
    query.insert("disable_rcmd", "0".to_string());
    query.insert("mobi_app", "android".to_string());
    query.insert("platform", "android".to_string());
    query.insert("s_locale", "zh-Hans_CN".to_string());
    query.insert(
        "statistics",
        "\"appId\":1,\"platform\":3,\"version\":\"7.80.0\",\"abtest\":\"\"".to_string(),
    );
    query.insert("ts", now_unix().to_string());
    let signed = signed_pairs(&query, AppKeyStore::BiliTV.appsec());

    let url = format!("{}/x/vu/app/add", member_base.trim_end_matches('/'));
    let resp = client
        .post(url)
        .header(
            USER_AGENT,
            "Mozilla/5.0 BiliDroid/7.80.0 (bbcallen@gmail.com) os/android model/MI 6 mobi_app/android build/7800300 channel/bili innerVer/7800310 osVer/13 network/2",
        )
        .query(&signed)
        .json(payload)
        .timeout(SUBMIT_TIMEOUT)
        .send()
        .map_err(|e| e.to_string())?;

    read_submit_response(resp)
}

fn send_bcut_submit(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    payload: &Value,
) -> std::result::Result<Value, String> {
    let access_key = creds
        .access_token
        .as_deref()
        .ok_or_else(|| "missing access_token for BCut submit".to_string())?;
    let mut query = BTreeMap::new();
    query.insert("access_key", access_key.to_string());
    query.insert("appkey", AppKeyStore::BCutAndroid.app_key().to_string());
    query.insert("aurora_version", "2.39.0".to_string());
    query.insert("build", "2800030".to_string());
    query.insert("c_locale", "zh-Hans_CN".to_string());
    query.insert("channel", "master".to_string());
    query.insert("mobi_app", "android_bbs".to_string());
    query.insert("montage_version", "1.42.1.0".to_string());
    query.insert("platform", "android".to_string());
    query.insert("s_locale", "zh-Hans_CN".to_string());
    query.insert("sdk_type", "mon".to_string());
    query.insert("ts", now_unix().to_string());
    let signed = signed_pairs(&query, AppKeyStore::BCutAndroid.appsec());

    let url = format!("{}/x/vu/mvp/add", member_base.trim_end_matches('/'));
    let resp = client
        .post(url)
        .header(
            USER_AGENT,
            "Mozilla/5.0 os/android model/Mi 10 Pro mobi_app/android_bbs build/2800030 channel/master osVer/13 kernel_version/V14.0.4.0.TJACNXM BiliDroid/5.6.0 (bbcallen@gmail.com)",
        )
        .query(&signed)
        .json(payload)
        .timeout(SUBMIT_TIMEOUT)
        .send()
        .map_err(|e| e.to_string())?;

    read_submit_response(resp)
}

pub(super) fn read_submit_response(
    resp: reqwest::blocking::Response,
) -> std::result::Result<Value, String> {
    let status = resp.status();
    if status.is_success() {
        return resp.json().map_err(|err| err.without_url().to_string());
    }
    // A structured client error can definitively reject the write. A timeout
    // or server error can occur after Bilibili has already accepted it.
    if status.is_client_error()
        && status != reqwest::StatusCode::REQUEST_TIMEOUT
        && let Ok(body) = resp.json::<Value>()
        && body["code"].as_i64().is_some_and(|code| code != 0)
        && body["message"].is_string()
    {
        return Ok(body);
    }
    Err(format!("unexpected HTTP status {status}"))
}

fn parse_submit_response(val: &Value) -> SubmitResponse {
    let Some(code) = val.get("code").and_then(Value::as_i64) else {
        return SubmitResponse::Unconfirmed {
            error: format!("submit response missing numeric code: {val}"),
        };
    };
    if code != 0 {
        let message = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("submission rejected")
            .to_string();
        return SubmitResponse::Rejected { code, message };
    }

    let data = val.get("data");
    let bvid = data
        .and_then(|d| d.get("bvid"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let aid = data.and_then(|d| d.get("aid")).and_then(Value::as_u64);

    match (bvid, aid) {
        (Some(bvid), Some(aid)) => SubmitResponse::Accepted { bvid, aid },
        _ => SubmitResponse::Unconfirmed {
            error: format!("submit returned code 0 without bvid/aid: {val}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bilibili::auth::BiliCookie;

    fn sample_creds(with_token: bool) -> BilibiliCredentials {
        BilibiliCredentials {
            mid: "100".into(),
            uname: "up".into(),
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
            access_token: with_token.then(|| "acc".into()),
            refresh_token: None,
            platform: None,
            expires_at: None,
        }
    }

    fn sample_submit() -> BilibiliSubmit {
        BilibiliSubmit {
            video_path: PathBuf::from("demo.mp4"),
            thumbnail_path: None,
            title: "My Title".into(),
            description: "Desc".into(),
            visibility: Visibility::Public,
            publish_at: None,
            tid: 17,
            tid_v2: None,
            tags: vec!["gaming".into()],
            copyright: Copyright::Original,
            dynamic: String::new(),
            no_reprint: false,
            dolby: false,
            hires: false,
            charging: None,
            save_as_draft: false,
            up_selection_reply: false,
            up_close_reply: false,
            up_close_danmu: false,
            extra_fields: None,
            chapters: None,
            line: UploadLine::Auto,
            limit: 3,
            chunk_size: None,
            submit_api: SubmitApi::Web,
        }
    }

    #[test]
    fn validation_rejects_invalid_bilibili_combinations() {
        let now = 1_700_000_000;
        let creds = sample_creds(false);

        let mut s = sample_submit();
        s.visibility = Visibility::Unlisted;
        assert!(validate_submit(&s, &creds, now).is_err());

        let mut s = sample_submit();
        s.tid = 0;
        assert!(validate_submit(&s, &creds, now).is_err());

        let mut s = sample_submit();
        s.tags = vec!["   ".into()];
        assert!(validate_submit(&s, &creds, now).is_err());

        let mut s = sample_submit();
        s.copyright = Copyright::Reprint {
            source: "  ".into(),
        };
        assert!(validate_submit(&s, &creds, now).is_err());

        let mut s = sample_submit();
        s.publish_at = Some(now + 3 * 3600);
        assert!(validate_submit(&s, &creds, now).is_err());

        let mut s = sample_submit();
        s.visibility = Visibility::Private;
        s.publish_at = Some(now + 5 * 3600);
        assert!(validate_submit(&s, &creds, now).is_err());

        let mut s = sample_submit();
        s.submit_api = SubmitApi::App;
        assert!(validate_submit(&s, &creds, now).is_err());
        assert!(validate_submit(&s, &sample_creds(true), now).is_ok());

        let mut s = sample_submit();
        s.publish_at = Some(now + 5 * 3600);
        assert!(validate_submit(&s, &creds, now).is_ok());
    }

    #[test]
    fn rejects_extra_fields_that_override_archive_fields() {
        let mut submit = sample_submit();
        submit.visibility = Visibility::Private;
        submit.extra_fields = Some(HashMap::from([("is_only_self".into(), json!(0))]));

        assert!(validate_submit(&submit, &sample_creds(false), 1_700_000_000).is_err());
        assert_eq!(
            build_archive_payload(&submit, "video", None, None)["is_only_self"],
            1
        );

        submit.extra_fields = Some(HashMap::from([("custom".into(), json!(true))]));
        assert!(validate_submit(&submit, &sample_creds(false), 1_700_000_000).is_ok());
        assert_eq!(
            build_archive_payload(&submit, "video", None, None)["custom"],
            true
        );
    }

    #[test]
    fn charging_payload_keeps_tier_id_exact_and_serializes_preview_in_seconds() {
        let mut submit = sample_submit();
        submit.visibility = Visibility::Public;
        submit.charging = Some(crate::bilibili::BilibiliCharging {
            tier_id: "1456895664209634232".into(),
            preview: Some(crate::bilibili::BilibiliPreview {
                end_secs: 20,
                video_duration_secs: 60,
            }),
        });
        let payload = build_archive_payload(&submit, "video", None, None);
        assert_eq!(payload["charging_pay"], 1);
        assert_eq!(payload["upower_level_id"], "1456895664209634232");
        assert_eq!(payload["upower_mode"], 0);
        assert_eq!(
            payload["preview"],
            json!({"need_preview": 1, "start_time": 0, "end_time": 20})
        );
    }

    #[test]
    fn validates_scheduled_timestamp_upper_bound() {
        let mut submit = sample_submit();
        let creds = sample_creds(false);
        let now = 1_700_000_000;
        let max = u64::from(u32::MAX);
        submit.publish_at = Some(max);
        assert!(validate_submit(&submit, &creds, now).is_ok());
        assert_eq!(
            build_archive_payload(&submit, "video", None, None)["dtime"],
            max
        );

        submit.publish_at = Some(max + 1);
        assert!(validate_submit(&submit, &creds, now).is_err());
    }

    #[test]
    fn truncate_title_respects_char_count() {
        let long = "啊".repeat(85);
        let truncated = truncate_title(&long, 80);
        assert_eq!(truncated.chars().count(), 80);
        assert!(truncated.ends_with("..."));
    }
}
