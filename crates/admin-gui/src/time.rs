//! The medal times, as the users type them.

/// Formats a time in milliseconds as `m:ss.mmm`, or `ss.mmm` under a minute.
pub fn format(ms: i32) -> String {
    let sign = if ms < 0 { "-" } else { "" };
    let ms = ms.unsigned_abs();
    let (minutes, rest) = (ms / 60_000, ms % 60_000);
    let (seconds, millis) = (rest / 1000, rest % 1000);
    if minutes > 0 {
        format!("{sign}{minutes}:{seconds:02}.{millis:03}")
    } else {
        format!("{sign}{seconds}.{millis:03}")
    }
}

/// Parses a time typed as `m:ss.mmm`, `ss.mmm` or `ss`, into milliseconds.
pub fn parse(s: &str) -> Option<i32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (minutes, rest) = match s.split_once(':') {
        Some((m, rest)) => (m.parse::<u32>().ok()?, rest),
        None => (0, s),
    };
    let (seconds, millis) = match rest.split_once('.') {
        Some((sec, frac)) => {
            if frac.is_empty() || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // "1.5" is 1.500 s.
            let millis = frac.parse::<u32>().ok()? * 10u32.pow(3 - frac.len() as u32);
            (sec.parse::<u32>().ok()?, millis)
        }
        None => (rest.parse::<u32>().ok()?, 0),
    };
    if minutes > 0 && seconds >= 60 {
        return None;
    }
    let total = u64::from(minutes) * 60_000 + u64::from(seconds) * 1000 + u64::from(millis);
    i32::try_from(total).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for ms in [0, 999, 1_000, 59_999, 60_000, 83_456, 3_600_000] {
            assert_eq!(parse(&format(ms)), Some(ms), "{}", format(ms));
        }
    }

    #[test]
    fn accepted_inputs() {
        assert_eq!(parse("1:23.456"), Some(83_456));
        assert_eq!(parse("83.456"), Some(83_456));
        assert_eq!(parse("83"), Some(83_000));
        assert_eq!(parse("1.5"), Some(1_500));
        assert_eq!(parse(" 2:00 "), Some(120_000));
        for invalid in ["", "abc", "1:60", "1.2345", "1.", ":5", "-3"] {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
    }
}
