//! Small local-time helpers (no date crate): snapshot tools print local
//! wall-clock times, and the age picker works in local calendar days.

/// Seconds since the Unix epoch, now.
pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Unix time of a local wall-clock moment (DST resolved by the C library).
pub fn local_ts(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Option<i64> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    // SAFETY: zeroed `tm` is a valid value; mktime only reads/normalizes it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = y - 1900;
    tm.tm_mon = mo as i32 - 1;
    tm.tm_mday = d as i32;
    tm.tm_hour = h as i32;
    tm.tm_min = mi as i32;
    tm.tm_sec = s as i32;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    // mktime normalizes out-of-range days (Feb 31 -> Mar 3): reject those.
    if t == -1 || tm.tm_mday != d as i32 || tm.tm_mon != mo as i32 - 1 {
        return None;
    }
    Some(t as i64)
}

/// Unix time of a UTC calendar moment.
pub fn utc_ts(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
    days_from_civil(y, mo, d) * 86_400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn local_tm(ts: i64) -> libc::tm {
    // SAFETY: localtime_r writes into our zeroed struct; nothing is retained.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = ts as libc::time_t;
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

/// `2026-11-04`
pub fn fmt_date(ts: i64) -> String {
    let tm = local_tm(ts);
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

/// `2026-11-04 13:05`
pub fn fmt_datetime(ts: i64) -> String {
    let tm = local_tm(ts);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}


/// Parse a local date/time written with any separators:
/// `2026-11-04`, `2026-11-04 13:05:00`, `2026-11-04_13-05-00` (Timeshift).
pub fn parse_local(s: &str) -> Option<i64> {
    let nums: Vec<u32> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    if nums.len() < 3 || nums[0] < 1970 {
        return None;
    }
    let get = |i: usize| nums.get(i).copied().unwrap_or(0);
    local_ts(nums[0] as i32, get(1), get(2), get(3), get(4), get(5))
}

/// Compact age: `45m`, `6h`, `12d`, `3mo`, `2y`.
pub fn age(ts: i64, now: i64) -> String {
    let secs = (now - ts).max(0);
    let days = secs / 86_400;
    if secs < 3600 {
        format!("{}m", secs / 60)
    } else if days < 1 {
        format!("{}h", secs / 3600)
    } else if days < 60 {
        format!("{days}d")
    } else if days < 730 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_epoch_math() {
        assert_eq!(utc_ts(1970, 1, 1, 0, 0, 0), 0);
        assert_eq!(utc_ts(2000, 3, 1, 0, 0, 0), 951_868_800);
        assert_eq!(utc_ts(2024, 2, 29, 12, 0, 0), 1_709_208_000);
    }

    #[test]
    fn parses_tool_formats() {
        let a = parse_local("2026-11-04 13:05:00").unwrap();
        assert_eq!(parse_local("2026-11-04_13-05-00"), Some(a));
        assert_eq!(fmt_datetime(a), "2026-11-04 13:05");
        assert_eq!(fmt_date(parse_local("2026-01-31").unwrap()), "2026-01-31");
        assert!(parse_local("2026-02-31").is_none());
        assert!(parse_local("current").is_none());
        assert!(parse_local("").is_none());
    }

    #[test]
    fn ages() {
        assert_eq!(age(0, 30 * 60), "30m");
        assert_eq!(age(0, 5 * 3600), "5h");
        assert_eq!(age(0, 10 * 86_400), "10d");
        assert_eq!(age(0, 100 * 86_400), "3mo");
    }
}
