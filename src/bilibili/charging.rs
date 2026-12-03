use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::COOKIE;
use serde::{Deserialize, Serialize};

use super::{BilibiliCredentials, BilibiliError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliChargingTier {
    pub id: String,
    #[serde(rename(deserialize = "upower_title"))]
    pub title: String,
    #[serde(rename(deserialize = "upower_level_str"))]
    pub label: String,
    #[serde(rename(deserialize = "level_price"))]
    pub price_fen: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliCharging {
    pub tier_id: String,
    pub preview: Option<BilibiliPreview>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliPreview {
    pub end_secs: u64,
    pub video_duration_secs: u64,
}

impl BilibiliCharging {
    pub(super) fn validate(&self) -> Result<()> {
        if self.tier_id.is_empty() || !self.tier_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(BilibiliError::Validation("invalid charging tier ID".into()));
        }
        if let Some(preview) = self.preview
            && (preview.end_secs == 0 || preview.end_secs >= preview.video_duration_secs)
        {
            return Err(BilibiliError::Validation(
                "preview must end after 00:00 and before the end of the video".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    code: i64,
    message: String,
    data: Option<T>,
}

#[derive(Deserialize)]
pub(super) struct ChargingPolicy {
    charging_pay_info: ChargingInfo,
    preview: Option<PreviewPolicy>,
}

#[derive(Deserialize)]
struct ChargingInfo {
    upower_auth: u8,
    #[serde(default)]
    upower_level_list: Option<Vec<Option<BilibiliChargingTier>>>,
}

#[derive(Deserialize)]
struct PreviewPolicy {
    preview_duration: PreviewDuration,
}

#[derive(Deserialize)]
struct PreviewDuration {
    known_duration: Vec<KnownDuration>,
    unknown_duration: PreviewBounds,
}

#[derive(Deserialize)]
struct KnownDuration {
    min_duration: u64,
    max_duration: i64,
    #[serde(flatten)]
    bounds: PreviewBounds,
}

#[derive(Deserialize)]
struct PreviewBounds {
    min_preview_duration: u64,
    max_preview_duration: i64,
}

impl ChargingPolicy {
    pub(super) fn tiers(&self) -> impl Iterator<Item = &BilibiliChargingTier> {
        self.charging_pay_info
            .upower_level_list
            .iter()
            .flatten()
            .flatten()
            .filter(|_| self.charging_pay_info.upower_auth == 1)
    }

    pub(super) fn validate(&self, charging: &BilibiliCharging) -> Result<()> {
        if !self.tiers().any(|tier| tier.id == charging.tier_id) {
            return Err(BilibiliError::Validation(format!(
                "charging tier {} is unavailable for the authorized Bilibili account",
                charging.tier_id
            )));
        }
        if let Some(preview) = charging.preview {
            let policy = self.preview.as_ref().ok_or_else(|| {
                BilibiliError::Validation("Bilibili did not return preview duration rules".into())
            })?;
            let duration = preview.video_duration_secs;
            let ranges = &policy.preview_duration;
            let bounds = ranges
                .known_duration
                .iter()
                .find(|rule| {
                    rule.min_duration <= duration
                        && (rule.max_duration == -1
                            || u64::try_from(rule.max_duration).is_ok_and(|max| duration < max))
                })
                .map_or(&ranges.unknown_duration, |rule| &rule.bounds);
            let max = if bounds.max_preview_duration == -2 {
                duration
            } else {
                u64::try_from(bounds.max_preview_duration)
                    .map_err(|_| BilibiliError::Custom("invalid Bilibili preview limit".into()))?
            };
            if preview.end_secs < bounds.min_preview_duration || preview.end_secs > max {
                return Err(BilibiliError::Validation(format!(
                    "Bilibili preview duration must be between {} and {} seconds",
                    bounds.min_preview_duration, max
                )));
            }
        }
        Ok(())
    }
}

pub(super) fn fetch_policy(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
) -> Result<ChargingPolicy> {
    let response: Envelope<ChargingPolicy> = client
        .get(format!(
            "{}/x/vupre/web/archive/pre",
            member_base.trim_end_matches('/')
        ))
        .query(&[("lang", "ch")])
        .header(COOKIE, creds.cookie_header())
        .timeout(Duration::from_secs(30))
        .send()?
        .error_for_status()?
        .json()?;
    if response.code != 0 {
        return Err(BilibiliError::Api {
            code: response.code,
            message: response.message,
        });
    }
    response
        .data
        .ok_or_else(|| BilibiliError::Custom("missing Bilibili charging policy".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_must_fit_account_rules_and_the_video() {
        let policy: ChargingPolicy = serde_json::from_value(serde_json::json!({
            "charging_pay_info": {
                "upower_auth": 1,
                "upower_level_list": [{
                    "id": "1456895664209634232", "upower_title": "Tier",
                    "upower_level_str": "Monthly", "level_price": 3000
                }]
            },
            "preview": { "preview_duration": {
                "known_duration": [
                    {"min_duration": 0, "max_duration": 60, "min_preview_duration": 5, "max_preview_duration": 15},
                    {"min_duration": 60, "max_duration": -1, "min_preview_duration": 5, "max_preview_duration": -2}
                ],
                "unknown_duration": {"min_preview_duration": 5, "max_preview_duration": 3600}
            }}
        })).unwrap();
        let mut charging = BilibiliCharging {
            tier_id: "1456895664209634232".into(),
            preview: Some(BilibiliPreview {
                end_secs: 20,
                video_duration_secs: 59,
            }),
        };
        assert!(charging.validate().is_ok());
        assert!(policy.validate(&charging).is_err());
        charging.preview.as_mut().unwrap().video_duration_secs = 60;
        assert!(policy.validate(&charging).is_ok());
        charging.preview.as_mut().unwrap().end_secs = 4;
        assert!(policy.validate(&charging).is_err());
        charging.preview.as_mut().unwrap().end_secs = 60;
        assert!(charging.validate().is_err());
    }
}
