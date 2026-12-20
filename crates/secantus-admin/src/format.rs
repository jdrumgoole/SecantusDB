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
