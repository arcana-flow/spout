use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::COOKIE;
use serde_json::Value;

use super::{BilibiliCredentials, BilibiliError, BilibiliSubmit, Result, submit};

pub(super) enum DraftResponse {
    Saved { id: String },
    Rejected { error: String },
    Unconfirmed { error: String },
}

pub(super) fn save(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    submit: &BilibiliSubmit,
    filename: &str,
    cid: u64,
    cover_url: Option<&str>,
) -> DraftResponse {
    let base = member_base.trim_end_matches('/');
    let csrf = match creds.csrf() {
        Ok(csrf) => csrf,
        Err(err) => {
            return DraftResponse::Rejected {
                error: err.to_string(),
            };
        }
    };
    let mut payload = submit::build_archive_payload(submit, filename, cover_url);
    payload["videos"][0]["cid"] = cid.into();
    payload["csrf"] = csrf.into();
    let response = client
        .post(format!("{base}/x/vupre/web/draft/add"))
        .header(COOKIE, creds.cookie_header())
        .header("Origin", "https://member.bilibili.com")
        .header(
            "Referer",
            "https://member.bilibili.com/platform/upload/video/frame",
        )
        .query(&[("csrf", csrf)])
        .json(&payload)
        .timeout(Duration::from_secs(60))
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.json::<Value>());
    let response = match response {
        Ok(response) => response,
        Err(err) => {
            return DraftResponse::Unconfirmed {
                error: err.without_url().to_string(),
            };
        }
    };
    match response["code"].as_i64() {
        Some(0) => {}
        Some(code) => {
            return DraftResponse::Rejected {
                error: format!(
                    "Bilibili rejected draft (code {code}): {}",
                    response["message"].as_str().unwrap_or("unknown error")
                ),
            };
        }
        None => {
            return DraftResponse::Unconfirmed {
                error: "draft response has no numeric code".into(),
            };
        }
    }
    let id =
        identifier(&response["data"]["id"]).or_else(|| identifier(&response["data"]["draft_id"]));
    match id.map_or_else(|| find_saved_draft(client, base, creds, cid), Ok) {
        Ok(id) => DraftResponse::Saved { id },
        Err(err) => DraftResponse::Unconfirmed {
            error: format!("Bilibili accepted the draft but its ID could not be confirmed: {err}"),
        },
    }
}

fn find_saved_draft(
    client: &Client,
    base: &str,
    creds: &BilibiliCredentials,
    cid: u64,
) -> Result<String> {
    let cid = cid.to_string();
    let response: Value = client
        .get(format!("{base}/x/vupre/web/draft/list"))
        .header(COOKIE, creds.cookie_header())
        .query(&[("pn", 1), ("ps", 20)])
        .timeout(Duration::from_secs(30))
        .send()?
        .error_for_status()?
        .json()?;
    if response["code"].as_i64() == Some(0)
        && let Some(drafts) = response["data"].as_array()
    {
        for draft in drafts {
            if identifier(&draft["cid"]).as_deref() == Some(&cid)
                && let Some(id) = identifier(&draft["id"])
            {
                return Ok(id);
            }
        }
    }
    Err(BilibiliError::Custom(format!(
        "draft list did not return a draft for CID {cid}"
    )))
}

fn identifier(value: &Value) -> Option<String> {
    if let Some(value) = value.as_u64() {
        return (value > 0).then(|| value.to_string());
    }
    let value = value.as_str()?;
    (value.parse::<u64>().ok()? > 0).then(|| value.to_string())
}
