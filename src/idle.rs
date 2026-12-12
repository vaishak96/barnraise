//! Owner-availability sources: user idle time (macOS HIDIdleTime) and a time-of-day schedule.

use chrono::{NaiveDateTime, NaiveTime};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static CACHE: Mutex<Option<(Instant, Option<f64>)>> = Mutex::new(None);

/// Pull `"HIDIdleTime" = <ns>` out of `ioreg -c IOHIDSystem` output, as seconds.
pub fn parse_hid_idle(out: &str) -> Option<f64> {
    let rest = out.split("\"HIDIdleTime\"").nth(1)?;
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u64>().ok().map(|ns| ns as f64 / 1e9)
}

/// Seconds since last keyboard/mouse input; `None` when unknown (non-macOS or ioreg fails).
pub fn idle_seconds() -> Option<f64> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, v)) = *cache
        && at.elapsed() < Duration::from_secs(2)
    {
        return v;
    }
    let val = std::process::Command::new("ioreg")
        .args(["-c", "IOHIDSystem"])
        .output()
        .ok()
        .and_then(|o| parse_hid_idle(&String::from_utf8_lossy(&o.stdout)));
    *cache = Some((Instant::now(), val));
    val
}

/// Parse `HH:MM-HH:MM`.
pub fn parse_schedule(spec: &str) -> Result<(NaiveTime, NaiveTime), String> {
    let err = || "schedule must look like 22:00-07:00".to_string();
    let (a, b) = spec.trim().split_once('-').ok_or_else(err)?;
    let one = |s: &str| -> Result<(u32, u32), String> {
        let (h, m) = s.trim().split_once(':').ok_or_else(err)?;
        let ok = |x: &str, max: usize| {
            (1..=max).contains(&x.len()) && x.bytes().all(|c| c.is_ascii_digit())
        };
        if !ok(h, 2) || m.len() != 2 || !ok(m, 2) {
            return Err(err());
        }
        Ok((h.parse().map_err(|_| err())?, m.parse().map_err(|_| err())?))
    };
    let (h1, m1) = one(a)?;
    let (h2, m2) = one(b)?;
    if h1 >= 24 || h2 >= 24 || m1 >= 60 || m2 >= 60 {
        return Err("schedule time out of range".into());
    }
    let t = |h, m| NaiveTime::from_hms_opt(h, m, 0).ok_or_else(err);
    Ok((t(h1, m1)?, t(h2, m2)?))
}

/// Is `now` inside the window? Windows wrap midnight when start > end.
pub fn in_schedule(spec: &str, now: NaiveDateTime) -> bool {
    let Ok((start, end)) = parse_schedule(spec) else {
        return false; // a broken schedule fails closed
    };
    let t = now.time();
    if start <= end {
        start <= t && t < end
    } else {
        t >= start || t < end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    #[test]
    fn schedule_windows() {
        assert!(in_schedule("22:00-07:00", at(23, 0)));
        assert!(in_schedule("22:00-07:00", at(3, 0)));
        assert!(!in_schedule("22:00-07:00", at(12, 0)));
        assert!(in_schedule("09:00-17:00", at(12, 0)));
        assert!(!in_schedule("09:00-17:00", at(18, 0)));
        assert!(!in_schedule("09:00-17:00", at(17, 0)), "end is exclusive");
    }

    #[test]
    fn schedule_parsing_rejects_garbage() {
        for bad in ["nonsense", "25:00-01:00", "9-17", "10:00-11:60", ""] {
            assert!(parse_schedule(bad).is_err(), "{bad}");
        }
        assert!(parse_schedule(" 9:30 - 17:00 ").is_ok());
    }

    #[test]
    fn broken_schedule_fails_closed() {
        assert!(!in_schedule("garbage", at(12, 0)));
    }

    #[test]
    fn idle_seconds_parses_ioreg() {
        let v = parse_hid_idle("  | |   \"HIDIdleTime\" = 4200000000\n").unwrap();
        assert!((v - 4.2).abs() < 1e-9);
        assert_eq!(parse_hid_idle("nothing here"), None);
    }
}
