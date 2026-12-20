//! Presentation helpers the templates use as filters (`format.py`).

const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

/// A byte count as a short string (`"4.2 MB"`). Nothing, zero and a negative
/// count are all `"0 B"`.
pub fn humanize_bytes(n: f64) -> String {
    if n.is_nan() || n <= 0.0 {
        return "0 B".to_string();
    }
    let mut value = n;
    for (i, unit) in UNITS.iter().enumerate() {
        if value < 1024.0 || i == UNITS.len() - 1 {
            if *unit == "B" {
                return format!("{} {unit}", value as i64);
            }
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    unreachable!("the last unit always returns")
}

/// An integer with comma-separated thousands.
pub fn format_count(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if n < 0 {
        out.push('-');
    }
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Milliseconds since 1970 as `2026-12-20 14:03:09 UTC`.
pub fn utc_timestamp(millis: i64) -> String {
    let seconds = millis.div_euclid(1000);
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Days since 1970-01-01 to a date of the proleptic Gregorian calendar
    // (Howard Hinnant's `civil_from_days`).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

/// Seconds as `"42s"`, `"3m 5s"`, `"2h 10m"` or `"4d 6h"`.
pub fn format_uptime_seconds(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let (minutes, s) = (seconds / 60, seconds % 60);
    if minutes < 60 {
        return format!("{minutes}m {s}s");
    }
    let (hours, minutes) = (minutes / 60, minutes % 60);
    if hours < 24 {
        return format!("{hours}h {minutes}m");
    }
    format!("{}d {}h", hours / 24, hours % 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_in_utc() {
        assert_eq!(utc_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_timestamp(951_782_399_999), "2000-02-28 23:59:59 UTC");
        assert_eq!(utc_timestamp(951_782_400_000), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_timestamp(1_797_784_595_123), "2026-12-20 16:36:35 UTC");
        assert_eq!(utc_timestamp(-1), "1969-12-31 23:59:59 UTC");
    }

    #[test]
    fn bytes_are_humanized_as_the_python_console_did() {
        assert_eq!(humanize_bytes(0.0), "0 B");
        assert_eq!(humanize_bytes(-5.0), "0 B");
        assert_eq!(humanize_bytes(512.0), "512 B");
        assert_eq!(humanize_bytes(1024.0), "1.0 KB");
        assert_eq!(humanize_bytes(4.2 * 1024.0 * 1024.0), "4.2 MB");
        assert_eq!(humanize_bytes(1024f64.powi(5) * 3.0), "3072.0 TB");
    }

    #[test]
    fn counts_get_thousands_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1,000");
        assert_eq!(format_count(1234567), "1,234,567");
        assert_eq!(format_count(-1234), "-1,234");
        assert_eq!(format_count(i64::MIN), "-9,223,372,036,854,775,808");
    }

    #[test]
    fn uptime_reads_in_its_two_largest_units() {
        assert_eq!(format_uptime_seconds(42), "42s");
        assert_eq!(format_uptime_seconds(185), "3m 5s");
        assert_eq!(format_uptime_seconds(7800), "2h 10m");
        assert_eq!(format_uptime_seconds(4 * 86400 + 6 * 3600 + 5), "4d 6h");
    }
}
