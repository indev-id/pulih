//! Small helpers for text: sizes, durations, secrets and untrusted output.

use anyhow::{Context, Result, bail};
use std::fmt::Write;
use std::time::Duration;

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 999.5 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 || value >= 99.95 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `90` seconds as "1m 30s".
pub fn seconds(total: u64) -> String {
    let (days, hours) = (total / 86400, total / 3600 % 24);
    let (minutes, seconds) = (total / 60 % 60, total % 60);
    match total {
        0..60 => format!("{seconds}s"),
        60..3600 if seconds == 0 => format!("{minutes}m"),
        60..3600 => format!("{minutes}m {seconds}s"),
        3600..86400 if minutes == 0 => format!("{hours}h"),
        3600..86400 => format!("{hours}h {minutes}m"),
        _ if hours == 0 => format!("{days}d"),
        _ => format!("{days}d {hours}h"),
    }
}

/// Reads `90s`, `15m`, `6h`, `30d` or `2w`.
pub fn duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let factor = match unit.trim() {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 7 * 86400,
        _ => bail!("`{text}` is not a duration; write for example 15m, 6h or 30d"),
    };
    let number: u64 = number
        .parse()
        .ok()
        .with_context(|| format!("`{text}` does not start with a number"))?;
    let seconds = number
        .checked_mul(factor)
        // Longer than this and dates overflow.
        .filter(|s| *s <= 100 * 366 * 86400)
        .with_context(|| format!("`{text}` is too long"))?;
    Ok(Duration::from_secs(seconds))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Makes text from elsewhere safe to show: no secrets, no escape codes, not too long.
pub fn clean(text: &str, secrets: &[String]) -> String {
    let mut text = text.to_string();
    for secret in secrets.iter().filter(|s| s.len() >= 3) {
        text = text.replace(secret.as_str(), "***");
    }
    let text: String = text
        .trim()
        .chars()
        .map(|c| {
            if c == '\n' {
                c
            } else if c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    if text.chars().count() <= 1500 {
        return text;
    }
    // The reason is usually at the end.
    let skip = text.chars().count() - 1500;
    format!("…{}", text.chars().skip(skip).collect::<String>())
}

/// A URL without its password and options.
pub fn redact_url(text: &str) -> String {
    let Ok(mut url) = url::Url::parse(text) else {
        return "***".into();
    };
    if url.password().is_some() {
        let _ = url.set_password(Some("***"));
    }
    url.set_query(None);
    url.to_string()
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(999), "999 B");
        assert_eq!(size(1500), "1.5 KB");
        assert_eq!(size(999_999), "1.0 MB");
        assert_eq!(size(123_456_789), "123 MB");
    }

    #[test]
    fn durations() {
        assert_eq!(duration("15m").unwrap().as_secs(), 900);
        assert_eq!(duration("2w").unwrap().as_secs(), 1_209_600);
        for wrong in [
            "",
            "5",
            "h",
            "-1h",
            "5 years",
            "99999999999999999999d",
            "9999999999d",
        ] {
            assert!(duration(wrong).is_err(), "{wrong}");
        }
        assert_eq!(seconds(90), "1m 30s");
        assert_eq!(seconds(3600), "1h");
        assert_eq!(seconds(90000), "1d 1h");
    }

    #[test]
    fn nothing_secret_or_harmful() {
        let text = clean("bad password hunter2\x1b[2J", &["hunter2".into()]);
        assert_eq!(text, "bad password *** [2J");
        assert_eq!(
            redact_url("postgres://me:pw@db/shop?sslkey=x"),
            "postgres://me:***@db/shop"
        );
        assert_eq!(redact_url("pw only"), "***");
    }
}
