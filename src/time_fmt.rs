use std::time::Duration;

/// Парсит длительность из строк вида `"30s"`, `"15m"`, `"2h30m"`, `"7d"`, `"1w 2d"`, `"500ms"`.
/// Чистые числа без суффикса считаются секундами.
#[must_use]
pub fn parse_duration(input: &str) -> Option<Duration> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }

    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut total_ms: u128 = 0;
    let mut parsed_any = false;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            return None;
        }
        let value: u128 = trimmed[num_start..i].parse().ok()?;

        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &trimmed[unit_start..i];
        let mult_ms: u128 = match unit.to_ascii_lowercase().as_str() {
            "ms" => 1,
            "s" | "sec" | "secs" => 1_000,
            "m" | "min" | "mins" => 60_000,
            "h" | "hr" | "hrs" => 3_600_000,
            "d" => 86_400_000,
            "w" => 604_800_000,
            _ => return None,
        };

        total_ms = total_ms.checked_add(value.checked_mul(mult_ms)?)?;
        parsed_any = true;
    }

    if !parsed_any {
        return None;
    }

    let millis = u64::try_from(total_ms).ok()?;
    Some(Duration::from_millis(millis))
}

/// Форматирует `Duration` в человекочитаемую строку (`"2d 3h 15m 10s"` или `"45s"`).
#[must_use]
pub fn format_duration(duration: Duration) -> String {
    format_duration_parts(duration, usize::MAX)
}

/// Форматирует `Duration` не более чем в 2 старшие единицы (`"2d 3h"`, `"5m 12s"`).
#[must_use]
pub fn format_duration_compact(duration: Duration) -> String {
    format_duration_parts(duration, 2)
}

/// Форматирует игровые тики (20 тиков = 1 сек) в формат `"MM:SS"` или `"HH:MM:SS"` (удобно для зелий).
#[must_use]
pub fn format_ticks_mm_ss(ticks: u32) -> String {
    let total_secs = ticks / 20;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Возвращает текущее Unix-время в секундах (0, если системные часы недоступны).
#[must_use]
pub fn unix_timestamp_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Вычисляет UTC-дату `(год, месяц, день)` из Unix-секунд без внешних зависимостей.
#[must_use]
pub const fn utc_date_ymd(unix_secs: u64) -> (i32, u8, u8) {
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u8, d as u8)
}

/// Форматирует Unix-секунды в UTC-дату `"YYYY-MM-DD"`.
#[must_use]
pub fn format_utc_date(unix_secs: u64) -> String {
    let (y, m, d) = utc_date_ymd(unix_secs);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Форматирует Unix-секунды в полную UTC-метку `"YYYY-MM-DD HH:MM:SS UTC"`.
#[must_use]
pub fn format_utc_datetime(unix_secs: u64) -> String {
    let (y, m, d) = utc_date_ymd(unix_secs);
    let secs_of_day = unix_secs % 86_400;
    let hh = secs_of_day / 3_600;
    let mm = (secs_of_day % 3_600) / 60;
    let ss = secs_of_day % 60;
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC")
}

/// Возвращает компактную разницу между двумя Unix-таймстампами (`"0s"`, `"45s"`, `"2h 15m"`),
/// удобную для подстановки в локализованные шаблоны `{time}`.
#[must_use]
pub fn format_time_diff(past_unix_secs: u64, now_unix_secs: u64) -> String {
    let diff = now_unix_secs.saturating_sub(past_unix_secs);
    format_duration_compact(Duration::from_secs(diff))
}

/// Форматирует прошедшее время с английским суффиксом (`"now"`, `"45s ago"`, `"2h 15m ago"`).
#[must_use]
pub fn format_time_ago(past_unix_secs: u64, now_unix_secs: u64) -> String {
    let diff = now_unix_secs.saturating_sub(past_unix_secs);
    if diff == 0 {
        return "now".to_owned();
    }
    format!("{} ago", format_duration_compact(Duration::from_secs(diff)))
}

fn format_duration_parts(duration: Duration, max_parts: usize) -> String {
    let mut secs = duration.as_secs();
    if secs == 0 {
        let ms = duration.subsec_millis();
        return if ms > 0 {
            format!("{ms}ms")
        } else {
            "0s".to_owned()
        };
    }

    const UNITS: [(&str, u64); 5] = [
        ("w", 604_800),
        ("d", 86_400),
        ("h", 3_600),
        ("m", 60),
        ("s", 1),
    ];

    let mut parts = Vec::new();
    for (label, unit_secs) in UNITS {
        if secs >= unit_secs {
            let count = secs / unit_secs;
            secs %= unit_secs;
            parts.push(format!("{count}{label}"));
            if parts.len() >= max_parts {
                break;
            }
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_composite_durations() {
        assert_eq!(parse_duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("2h30m"), Some(Duration::from_secs(9_000)));
        assert_eq!(parse_duration("1w 2d"), Some(Duration::from_secs(9 * 86_400)));
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("bad"), None);
    }

    #[test]
    fn formats_durations() {
        let d = Duration::from_secs(2 * 86_400 + 3 * 3_600 + 15 * 60 + 5);
        assert_eq!(format_duration(d), "2d 3h 15m 5s");
        assert_eq!(format_duration_compact(d), "2d 3h");
        assert_eq!(format_duration(Duration::ZERO), "0s");
        assert_eq!(format_ticks_mm_ss(1_800), "01:30");
        assert_eq!(format_time_diff(100, 190), "1m 30s");
        assert_eq!(format_time_ago(100, 100), "now");
        assert_eq!(format_time_ago(100, 145), "45s ago");
        assert_eq!(format_utc_date(0), "1970-01-01");
        assert_eq!(format_utc_date(1_709_164_800), "2024-02-29");
        assert_eq!(
            format_utc_datetime(1_709_164_800 + 3_665),
            "2024-02-29 01:01:05 UTC"
        );
    }
}