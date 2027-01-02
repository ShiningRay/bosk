//! UTC 时间格式化（仅 `std`，不引入 `chrono` / `time`）。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 把 `SystemTime` 格式化为 RFC 3339 UTC：`YYYY-MM-DDTHH:MM:SS.mmmZ`。
pub(crate) fn format_utc(time: SystemTime) -> String {
    let (year, month, day, hour, minute, second, millis) = parts(time);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// 文件名友好的 UTC 时间戳：`YYYYMMDD-HHMMSS-mmm`。
pub(crate) fn format_file_stamp(time: SystemTime) -> String {
    let (year, month, day, hour, minute, second, millis) = parts(time);
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{millis:03}")
}

fn parts(time: SystemTime) -> (i64, u32, u32, u32, u32, u32, u32) {
    // 早于 Unix epoch 的时间戳在日志/崩溃场景不具现实意义，钳到 epoch，
    // 避免出现负天数导致的格式化歧义。
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let total_secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = (total_secs % 86_400) as u32;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, minute, second, millis)
}

/// Howard Hinnant 的 `civil_from_days` 算法（days since 1970-01-01 → 公历日期）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 {
        z / 146_097
    } else {
        (z - 146_096) / 146_097
    };
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64, millis: u32) -> SystemTime {
        UNIX_EPOCH + Duration::new(secs, millis * 1_000_000)
    }

    #[test]
    fn formats_epoch_and_leap_day() {
        assert_eq!(format_utc(at(0, 0)), "1970-01-01T00:00:00.000Z");
        // 2024-02-29T12:34:56.789Z = 1709210096 s
        assert_eq!(
            format_utc(at(1_709_210_096, 789)),
            "2024-02-29T12:34:56.789Z"
        );
        assert_eq!(
            format_file_stamp(at(1_709_210_096, 789)),
            "20240229-123456-789"
        );
    }

    #[test]
    fn formats_end_of_year() {
        // 2025-12-31T23:59:59.999Z = 1767225599 s
        assert_eq!(
            format_utc(at(1_767_225_599, 999)),
            "2025-12-31T23:59:59.999Z"
        );
    }
}
