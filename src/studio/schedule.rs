use serde::{Deserialize, Serialize};

/// Validated RFC 3339 publication instant with explicit timezone or UTC offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledInstant {
    pub raw: String,
    pub utc_rfc3339: String,
    pub epoch_secs: i64,
    pub offset_minutes: i32,
    pub local_date: String,
    pub local_time: String,
}

/// Parses an RFC 3339 timestamp requiring an explicit timezone (`Z`) or UTC offset (`+HH:MM`/`-HH:MM`).
pub fn parse_publish_at(raw: &str) -> Result<ScheduledInstant, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--publish-at must not be empty".to_string());
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() < 19 || !trimmed.is_ascii() {
        return Err(format!(
            "invalid --publish-at '{trimmed}': expected RFC 3339 with time zone or UTC offset (e.g. 2026-12-01T15:00:00+08:00 or 2026-12-01T07:00:00Z)"
        ));
    }

    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(format!(
            "invalid --publish-at '{trimmed}': expected YYYY-MM-DDTHH:MM:SS with timezone or UTC offset"
        ));
    }

    let year = parse_u32(&trimmed[0..4], "year", trimmed)?;
    let month = parse_u32(&trimmed[5..7], "month", trimmed)?;
    let day = parse_u32(&trimmed[8..10], "day", trimmed)?;
    let hour = parse_u32(&trimmed[11..13], "hour", trimmed)?;
    let minute = parse_u32(&trimmed[14..16], "minute", trimmed)?;
    let second = parse_u32(&trimmed[17..19], "second", trimmed)?;

    if !(1..=12).contains(&month) {
        return Err(format!("invalid month in --publish-at '{trimmed}'"));
    }
    let max_day = days_in_month(i64::from(year), month);
    if day == 0 || day > max_day {
        return Err(format!("invalid day in --publish-at '{trimmed}'"));
    }
    if hour > 23 || minute > 59 || second > 59 {
        return Err(format!("invalid time in --publish-at '{trimmed}'"));
    }

    let mut rest = &trimmed[19..];
    let mut fractional_seconds = false;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return Err(format!(
                "invalid fractional seconds in --publish-at '{trimmed}'"
            ));
        }
        fractional_seconds = after_dot.as_bytes()[..frac_len].iter().any(|b| *b != b'0');
        rest = &after_dot[frac_len..];
    }

    if second != 0 || fractional_seconds {
        return Err("--publish-at supports minute precision only".to_string());
    }

    if rest.is_empty() {
        return Err(format!(
            "invalid --publish-at '{trimmed}': publication time must include a time zone (Z) or UTC offset (+/-HH:MM)"
        ));
    }

    let offset_minutes = parse_offset_minutes(rest, trimmed)?;
    let local_days = days_from_civil(i64::from(year), month, day);
    let local_secs = local_days
        .checked_mul(86_400)
        .and_then(|d| {
            d.checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))
        })
        .ok_or_else(|| format!("timestamp overflow in --publish-at '{trimmed}'"))?;
    let epoch_secs = local_secs
        .checked_sub(i64::from(offset_minutes) * 60)
        .ok_or_else(|| format!("timestamp overflow in --publish-at '{trimmed}'"))?;

    let utc_rfc3339 = format_utc_rfc3339(epoch_secs);
    let local_date = format!("{year:04}-{month:02}-{day:02}");
    let local_time = format!("{hour:02}:{minute:02}");

    Ok(ScheduledInstant {
        raw: trimmed.to_string(),
        utc_rfc3339,
        epoch_secs,
        offset_minutes,
        local_date,
        local_time,
    })
}

/// Verifies that the schedule timestamp displayed by YouTube Studio matches the intended instant.
pub fn verify_displayed_schedule(
    intended: &ScheduledInstant,
    displayed_rfc3339: Option<&str>,
) -> Result<ScheduledInstant, String> {
    let raw = displayed_rfc3339
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "YouTube Studio did not display a verifiable scheduled publication time (intended {})",
                intended.utc_rfc3339
            )
        })?;
    let displayed = parse_publish_at(raw).map_err(|err| {
        format!(
            "YouTube Studio displayed an invalid or timezone-less schedule timestamp '{raw}': {err}"
        )
    })?;
    if displayed.epoch_secs != intended.epoch_secs {
        return Err(format!(
            "YouTube Studio displayed schedule instant {} (epoch {}), which does not match intended {} (epoch {})",
            displayed.utc_rfc3339, displayed.epoch_secs, intended.utc_rfc3339, intended.epoch_secs
        ));
    }
    Ok(displayed)
}

fn parse_offset_minutes(tz: &str, full: &str) -> Result<i32, String> {
    if tz == "Z" || tz == "z" {
        return Ok(0);
    }
    let bytes = tz.as_bytes();
    if bytes.len() != 6 || !matches!(bytes[0], b'+' | b'-') || bytes[3] != b':' {
        return Err(format!(
            "invalid timezone offset '{tz}' in --publish-at '{full}': expected Z or +/-HH:MM"
        ));
    }
    let sign: i32 = if bytes[0] == b'-' { -1 } else { 1 };
    let oh = parse_u32(&tz[1..3], "offset hour", full)?;
    let om = parse_u32(&tz[4..6], "offset minute", full)?;
    if oh > 23 || om > 59 {
        return Err(format!(
            "out-of-range timezone offset '{tz}' in --publish-at '{full}'"
        ));
    }
    Ok(sign * (oh as i32 * 60 + om as i32))
}

fn parse_u32(slice: &str, field: &str, full: &str) -> Result<u32, String> {
    if !slice.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid {field} in --publish-at '{full}'"));
    }
    slice
        .parse::<u32>()
        .map_err(|_| format!("invalid {field} in --publish-at '{full}'"))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

// Howard Hinnant's days-from-civil algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

// Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

pub fn format_utc_rfc3339(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offset_and_verifies_equivalent_utc_instant() {
        let intended = parse_publish_at("2026-12-01T15:30:00+08:00").unwrap();
        assert_eq!(intended.utc_rfc3339, "2026-12-01T07:30:00Z");
        assert_eq!(intended.offset_minutes, 480);
        assert_eq!(intended.local_date, "2026-12-01");
        assert_eq!(intended.local_time, "15:30");

        // Studio displaying the same instant in UTC or another offset passes.
        verify_displayed_schedule(&intended, Some("2026-12-01T07:30:00Z")).unwrap();
        verify_displayed_schedule(&intended, Some("2026-12-01T02:30:00-05:00")).unwrap();

        // Wrong instant fails verification.
        assert!(verify_displayed_schedule(&intended, Some("2026-12-01T08:30:00Z")).is_err());
        assert!(verify_displayed_schedule(&intended, Some("2026-12-01T15:30:00")).is_err());
        assert!(verify_displayed_schedule(&intended, None).is_err());
    }

    #[test]
    fn rejects_missing_timezone_and_invalid_calendar_dates() {
        assert!(parse_publish_at("2026-12-01T15:00:00").is_err());
        assert!(parse_publish_at("2026-02-29T10:00:00Z").is_err());
        assert!(parse_publish_at("2024-02-29T10:00:00Z").is_ok());
        assert!(parse_publish_at("2026-12-01T25:00:00Z").is_err());
        assert!(parse_publish_at("2026-12-01T10:00:00+25:00").is_err());
        assert!(parse_publish_at("2026-12-01T15:30:45+08:00").is_err());
        assert!(parse_publish_at("2026-12-01T15:30:00.01Z").is_err());
        assert!(parse_publish_at("2026-12-01T15:30:00.000Z").is_ok());
    }
}
