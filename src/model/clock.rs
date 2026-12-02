//! Finding a machine's clock (D53): a listing that gives the machine's local time without a
//! zone (SMB to Windows 9x, a server with its zone wrong) is converted to UTC with an offset.
//! Writing a small file and reading back the time the machine gives it measures that offset.

use std::io::Write;

use anyhow::{anyhow, Context};
use lc_core::{FileSession, RemotePath, TimePrecision, WriteMode};

/// What writing a file told about the machine's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measured {
    /// Its listings give exact UTC times: nothing to convert. `skew_secs`: its clock against ours.
    Exact { skew_secs: i64 },
    /// Its listings give its local clock, `ahead_mins` ahead of UTC (a time zone, in 15-minute
    /// steps), plus `skew_secs` its clock is off besides.
    Local { ahead_mins: i32, skew_secs: i64 },
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Split a clock difference into a time zone (15-minute steps, as zones are) and what is left.
pub fn split_offset(ahead_secs: i64) -> (i32, i64) {
    let steps = (ahead_secs as f64 / 900.0).round() as i64;
    let mins = (steps * 15) as i32;
    (mins, ahead_secs - i64::from(mins) * 60)
}

/// Write a test file in `dir`, read the time the machine gives it, and remove it again.
pub fn measure(fs: &mut dyn FileSession, dir: &RemotePath) -> anyhow::Result<Measured> {
    let file = dir.join(&format!("legcon-clock-{}.tmp", std::process::id()));
    let before = now();
    {
        let mut w = fs
            .open_write(&file, WriteMode::Overwrite)
            .with_context(|| format!("could not write a test file in {dir}"))?;
        w.write_all(b"legcon checked this machine's clock; this file can go.\r\n")?;
    }
    let after = now();
    let stat = fs.stat(&file);
    let removed = fs.remove(&file);
    let t = stat?
        .modified
        .ok_or_else(|| anyhow!("the machine gives no time for its files"))?;
    if let Err(e) = removed {
        log::warn!("the clock test file {file} is still there: {e}");
    }
    let ours = (before + after) / 2;
    Ok(match t.precision {
        TimePrecision::Exact => Measured::Exact {
            skew_secs: t.unix - ours,
        },
        _ => {
            let (ahead_mins, skew_secs) = split_offset(t.unix - ours);
            Measured::Local {
                ahead_mins,
                skew_secs,
            }
        }
    })
}

/// `UTC+05:30`, `UTC-05:00`, `UTC`.
pub fn offset_text(mins: i32) -> String {
    if mins == 0 {
        return "UTC".into();
    }
    let sign = if mins < 0 { '-' } else { '+' };
    format!("UTC{sign}{:02}:{:02}", mins.abs() / 60, mins.abs() % 60)
}

/// `+5`, `-05:00`, `UTC+5:30`, `-300` (minutes) as minutes ahead of UTC; empty is `None`.
pub fn parse_offset(text: &str) -> Result<Option<i32>, String> {
    let t = text.trim();
    let t = t
        .strip_prefix("UTC")
        .or_else(|| t.strip_prefix("utc"))
        .or_else(|| t.strip_prefix("GMT"))
        .unwrap_or(t)
        .trim();
    if t.is_empty() {
        return Ok(None);
    }
    let bad = || format!("{text} is not an offset from UTC, such as -05:00 or +5:30.");
    let (sign, rest) = match t.as_bytes()[0] {
        b'-' => (-1, &t[1..]),
        b'+' => (1, &t[1..]),
        _ => (1, t),
    };
    let mins = match rest.split_once(':') {
        Some((h, m)) => {
            let h: i32 = h.trim().parse().map_err(|_| bad())?;
            let m: i32 = m.trim().parse().map_err(|_| bad())?;
            if m >= 60 {
                return Err(bad());
            }
            h * 60 + m
        }
        // Small numbers are hours, large ones minutes (what SMB itself counts in).
        None => {
            let n: i32 = rest.trim().parse().map_err(|_| bad())?;
            if n.abs() <= 14 {
                n * 60
            } else {
                n
            }
        }
    };
    if mins > 14 * 60 {
        return Err(bad());
    }
    Ok(Some(sign * mins))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_are_read_written_and_split_into_zones() {
        assert_eq!(parse_offset(""), Ok(None));
        assert_eq!(parse_offset("-05:00"), Ok(Some(-300)));
        assert_eq!(parse_offset("UTC+5:30"), Ok(Some(330)));
        assert_eq!(parse_offset("+1"), Ok(Some(60)));
        assert_eq!(parse_offset("-300"), Ok(Some(-300)));
        assert!(parse_offset("soon").is_err());
        assert!(parse_offset("+15:00").is_err());
        assert_eq!(offset_text(-300), "UTC-05:00");
        assert_eq!(offset_text(330), "UTC+05:30");
        assert_eq!(offset_text(0), "UTC");
        // Five hours behind, its clock 40 s slow besides.
        assert_eq!(split_offset(-5 * 3600 - 40), (-300, -40));
        assert_eq!(split_offset(3 * 60), (0, 180));
    }
}
