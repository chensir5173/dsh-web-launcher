//! RFC3339 (UTC) 时间格式化：不引入 chrono，用 std 手写。

use std::time::{SystemTime, UNIX_EPOCH};

/// 当前 UNIX 秒（UTC）。
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 当前时间的 RFC3339 UTC 字符串，例如 `2026-12-15T01:20:00Z`。
pub fn now_rfc3339() -> String {
    format_unix_rfc3339(now_unix())
}

/// 把 UNIX 秒（UTC）格式化成 RFC3339 字符串。
pub fn format_unix_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, mo, d, h, m, s)
}

/// Howard Hinnant 的 civil_from_days 算法（days 为 1970-01-01 起的天数）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_is_rfc3339() {
        assert_eq!(format_unix_rfc3339(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn known_timestamps() {
        // 2000-01-01T00:00:00Z
        assert_eq!(format_unix_rfc3339(946_684_800), "2000-01-01T00:00:00Z");
        // 2026-12-15T01:20:00+08:00 == 2026-12-14T17:20:00Z
        assert_eq!(format_unix_rfc3339(1_797_268_800), "2026-12-14T17:20:00Z");
        // 2024-02-29T23:59:59Z (闰年)
        assert_eq!(format_unix_rfc3339(1_709_251_199), "2024-02-29T23:59:59Z");
    }

    #[test]
    fn now_has_expected_shape() {
        let s = now_rfc3339();
        assert_eq!(s.len(), 20);
        assert!(s.ends_with('Z'));
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[10..11], "T");
    }
}
