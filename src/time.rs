//! Timestamps as seconds since the epoch, for filtering and ranking by age. Transcripts carry
//! them as `2026-11-03T14:22:11.123Z`.

/// Seconds since the epoch of an ISO 8601 UTC timestamp, or of a bare `2026-11-03` (its
/// midnight). None when the text is not one, or is before 1970.
pub fn epoch_secs(iso: &str) -> Option<u64> {
    let b = iso.as_bytes();
    let num = |from: usize, to: usize| -> Option<i64> {
        let digits = b.get(from..to)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(digits).ok()?.parse().ok()
    };
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time = if b.len() == 10 {
        0
    } else {
        if b.len() < 19 || !matches!(b[10], b'T' | b' ') || b[13] != b':' || b[16] != b':' {
            return None;
        }
        let (h, m, s) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
        if h > 23 || m > 59 || s > 60 {
            return None;
        }
        h * 3600 + m * 60 + s
    };
    // Civil date to days: Howard Hinnant's algorithm, the inverse of history::iso_utc.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + time).ok()
}

/// The moment a `--since` value stands for: a date (`2026-11-03`), a timestamp, or an age
/// counted back from `now`, as a number and a unit (`12h`, `7d`, `2w`).
pub fn since(value: &str, now: u64) -> Option<u64> {
    if let Some(at) = epoch_secs(value) {
        return Some(at);
    }
    let unit = match value.chars().last()? {
        'h' => 3600,
        'd' => 86_400,
        'w' => 7 * 86_400,
        _ => return None,
    };
    let count: u64 = value[..value.len() - 1].parse().ok()?;
    Some(now.saturating_sub(count.checked_mul(unit)?))
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_timestamps_and_dates() {
        assert_eq!(epoch_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_secs("2000-02-29T00:00:00.000Z"), Some(951_782_400));
        assert_eq!(epoch_secs("2026-07-17T10:29:09Z"), Some(1_784_284_149));
        assert_eq!(epoch_secs("2026-07-17"), Some(1_784_246_400));
        assert_eq!(epoch_secs(""), None);
        assert_eq!(epoch_secs("t1"), None);
        assert_eq!(epoch_secs("2026-13-01"), None);
        assert_eq!(epoch_secs("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn since_takes_a_date_or_an_age() {
        let now = 1_784_284_149;
        assert_eq!(since("2026-07-17", now), Some(1_784_246_400));
        assert_eq!(since("12h", now), Some(now - 12 * 3600));
        assert_eq!(since("7d", now), Some(now - 7 * 86_400));
        assert_eq!(since("2w", now), Some(now - 14 * 86_400));
        assert_eq!(since("soon", now), None);
        assert_eq!(since("d", now), None);
    }
}
