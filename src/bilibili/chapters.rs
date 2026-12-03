use reqwest::blocking::Client;
use reqwest::header::COOKIE;
use serde::{Deserialize, Serialize};
use std::time::Duration;

use super::{BilibiliCredentials, BilibiliError, Result};

const MAX_CHAPTERS: usize = 10;
const MAX_TITLE_LENGTH: usize = 16;
const MIN_CHAPTER_SECONDS: u64 = 5;
const MIN_VIDEO_SECONDS: u64 = 60;

/// A titled interval on one video timeline, measured in whole seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliChapter {
    pub from: u64,
    pub to: u64,
    #[serde(rename = "content")]
    pub title: String,
}

/// Chapters and the duration of the video they describe, in whole seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliChapters {
    duration_secs: u64,
    chapters: Vec<BilibiliChapter>,
}

impl BilibiliChapters {
    pub fn new(duration_secs: u64, chapters: Vec<BilibiliChapter>) -> Result<Self> {
        let timeline = Self {
            duration_secs,
            chapters,
        };
        timeline.validate()?;
        Ok(timeline)
    }

    pub fn chapters(&self) -> &[BilibiliChapter] {
        &self.chapters
    }

    pub(super) fn validate(&self) -> Result<()> {
        if self.duration_secs < MIN_VIDEO_SECONDS {
            return Err(BilibiliError::Validation(format!(
                "Bilibili chapters require a video at least {MIN_VIDEO_SECONDS} seconds long"
            )));
        }
        if self.chapters.is_empty() {
            return Err(BilibiliError::Validation(
                "chapter timeline is empty".into(),
            ));
        }

        let mut expected_start = 0;
        for (index, chapter) in self.chapters.iter().enumerate() {
            validate_entry(index + 1, &chapter.title)?;
            if chapter.from != expected_start {
                return Err(BilibiliError::Validation(format!(
                    "chapter {} must start at {expected_start} seconds",
                    index + 1
                )));
            }
            validate_span(index + 1, chapter.from, chapter.to)?;
            expected_start = chapter.to;
        }
        if expected_start != self.duration_secs {
            return Err(BilibiliError::Validation(format!(
                "the final chapter must end at the video duration ({} seconds)",
                self.duration_secs
            )));
        }
        Ok(())
    }
}

/// Converts an MM:SS or HH:MM:SS chapter timeline using the video's duration.
pub fn parse_chapter_timeline(text: &str, duration_secs: u64) -> Result<BilibiliChapters> {
    let entries = parse_timeline_entries(text)?;
    let end_times = entries
        .iter()
        .skip(1)
        .map(|(start, _)| *start)
        .chain(std::iter::once(duration_secs));
    let chapters = entries
        .iter()
        .zip(end_times)
        .map(|(&(from, title), to)| BilibiliChapter {
            from,
            to,
            title: title.to_string(),
        })
        .collect();
    BilibiliChapters::new(duration_secs, chapters)
}

/// Checks timestamps, titles, and chapter order without requiring a video duration.
pub fn validate_chapter_timeline(text: &str) -> Result<()> {
    parse_timeline_entries(text).map(|_| ())
}

fn parse_timeline_entries(text: &str) -> Result<Vec<(u64, &str)>> {
    let mut entries = Vec::new();
    for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let invalid = || {
            BilibiliError::Validation(format!(
                "chapter timeline line {} must contain a timestamp (MM:SS or HH:MM:SS) and title",
                index + 1
            ))
        };
        let (time, title) = line.split_once(char::is_whitespace).ok_or_else(invalid)?;
        let from = parse_timestamp(time).ok_or_else(invalid)?;
        let chapter_number = entries.len() + 1;
        validate_entry(chapter_number, title.trim())?;
        if let Some((previous, _)) = entries.last() {
            validate_span(chapter_number - 1, *previous, from)?;
        } else if from != 0 {
            return Err(BilibiliError::Validation(
                "the first chapter must start at 00:00".into(),
            ));
        }
        entries.push((from, title.trim()));
    }
    if entries.is_empty() {
        return Err(BilibiliError::Validation(
            "chapter timeline is empty".into(),
        ));
    }
    Ok(entries)
}

pub(crate) fn parse_timestamp(time: &str) -> Option<u64> {
    let (prefix, seconds) = time.rsplit_once(':')?;
    let parse = |part: &str| {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        part.parse::<u64>().ok()
    };
    let seconds = parse(seconds).filter(|&value| value < 60)?;
    let minutes = if let Some((hours, minutes)) = prefix.split_once(':') {
        let minutes = parse(minutes).filter(|&value| value < 60)?;
        parse(hours)?.checked_mul(60)?.checked_add(minutes)?
    } else {
        parse(prefix)?
    };
    minutes.checked_mul(60)?.checked_add(seconds)
}

fn validate_entry(number: usize, title: &str) -> Result<()> {
    if number > MAX_CHAPTERS {
        return Err(BilibiliError::Validation(format!(
            "Bilibili supports at most {MAX_CHAPTERS} chapters"
        )));
    }
    // The web editor measures length with JavaScript String.length.
    if title.trim().is_empty() || title.encode_utf16().count() > MAX_TITLE_LENGTH {
        return Err(BilibiliError::Validation(format!(
            "chapter {number} must have a title of at most {MAX_TITLE_LENGTH} characters"
        )));
    }
    Ok(())
}

fn validate_span(number: usize, from: u64, to: u64) -> Result<()> {
    if to.saturating_sub(from) < MIN_CHAPTER_SECONDS {
        return Err(BilibiliError::Validation(format!(
            "chapter {number} must last at least {MIN_CHAPTER_SECONDS} seconds"
        )));
    }
    Ok(())
}

pub(super) fn save_chapters(
    client: &Client,
    member_base: &str,
    creds: &BilibiliCredentials,
    cid: u64,
    chapters: &[BilibiliChapter],
) -> Result<()> {
    let body = serde_json::to_string(chapters)
        .map_err(|err| BilibiliError::Custom(format!("encode chapters: {err}")))?;
    let response: serde_json::Value = client
        .post(format!(
            "{}/x/web/card/pre/chapter/submit",
            member_base.trim_end_matches('/')
        ))
        .header(COOKIE, creds.cookie_header())
        .header("Origin", "https://www.bilibili.com")
        .header("Referer", "https://www.bilibili.com/")
        .form(&[
            ("cid", cid.to_string()),
            ("chapters", body),
            ("permanent", "true".to_string()),
            ("csrf", creds.csrf()?.to_string()),
        ])
        .timeout(Duration::from_secs(60))
        .send()?
        .error_for_status()?
        .json()?;
    match response.get("code").and_then(serde_json::Value::as_i64) {
        Some(0) => Ok(()),
        Some(code) => Err(BilibiliError::Api {
            code,
            message: response["message"]
                .as_str()
                .unwrap_or("chapter submission rejected")
                .to_string(),
        }),
        None => Err(BilibiliError::Custom(
            "chapter submission response has no numeric code".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_timeline_format_without_video_duration() {
        assert!(validate_chapter_timeline("00:00 开场\n02:30 正文").is_ok());
        assert!(validate_chapter_timeline("00:00 开场\n00:00 重复").is_err());
        assert!(validate_chapter_timeline("00:01 开场").is_err());
        assert!(validate_chapter_timeline("00:00 开场\n02:30").is_err());
        assert!(parse_chapter_timeline("00:00 开场\n02:30 正文", 100).is_err());
    }

    #[test]
    fn preflight_checks_bilibili_count_title_and_spacing_limits() {
        let timeline = (0..11)
            .map(|index| format!("00:{:02} 章节", index * 5))
            .collect::<Vec<_>>();
        assert!(validate_chapter_timeline(&timeline[..10].join("\n")).is_ok());
        assert!(validate_chapter_timeline(&timeline.join("\n")).is_err());
        assert!(validate_chapter_timeline(&format!("00:00 {}", "章".repeat(16))).is_ok());
        assert!(validate_chapter_timeline(&format!("00:00 {}", "章".repeat(17))).is_err());
        assert!(validate_chapter_timeline("00:00 开场\n00:04 正文").is_err());
    }

    #[test]
    fn text_and_structured_inputs_enforce_video_duration() {
        assert!(parse_chapter_timeline("00:00 开场", 59).is_err());
        assert!(parse_chapter_timeline("00:00 开场\n00:56 正文", 60).is_err());
        assert!(parse_chapter_timeline("00:00 开场\n00:55 正文", 60).is_ok());

        let chapter = |to| BilibiliChapter {
            from: 0,
            to,
            title: "开场".into(),
        };
        assert!(BilibiliChapters::new(60, vec![chapter(59)]).is_err());
        assert!(BilibiliChapters::new(60, vec![chapter(61)]).is_err());
        assert!(BilibiliChapters::new(60, vec![chapter(60)]).is_ok());
    }

    #[test]
    fn timeline_uses_next_start_and_video_duration_as_ends() {
        let chapters =
            parse_chapter_timeline("\u{feff}00:00 开场\r\n\r\n01:02:03 正文\r\n", 4000).unwrap();
        let chapters = chapters.chapters();
        assert_eq!((chapters[0].from, chapters[0].to), (0, 3723));
        assert_eq!((chapters[1].from, chapters[1].to), (3723, 4000));
        assert_eq!(chapters[1].title, "正文");
    }

    #[test]
    fn timeline_rejects_invalid_chapter_boundaries() {
        for text in [
            "",
            "00:01 开场",
            "00:00",
            "00:00 开场\n00:00 重复",
            "00:00 开场\n01:00 正文",
            "00:00 开场\n00:60 时间无效",
        ] {
            assert!(parse_chapter_timeline(text, 60).is_err(), "{text:?}");
        }
    }
}
