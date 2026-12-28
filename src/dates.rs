//! The little calendar work nullconvert needs, in UTC.

/// Days since 1970, after Howard Hinnant's `days_from_civil`.
fn days(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

pub fn year_of(unix: u64) -> u16 {
    let day = (unix / 86_400) as i64;
    let mut year = 1970 + day / 366;
    while days(year + 1, 1, 1) <= day {
        year += 1;
    }
    year as u16
}

/// "2024-05-01T12:00:00Z", or just the date.
pub fn moment(text: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let seconds = |at: usize| number(at..at + 2).unwrap_or(0);
    u64::try_from(days(year, month, day) * 86_400 + seconds(11) * 3600 + seconds(14) * 60 + seconds(17)).ok()
}

/// The year at the start of a date. Services write 0000 for "no idea".
pub fn year(text: &str) -> Option<u16> {
    text.get(..4)?.parse().ok().filter(|y| (1860..=2200).contains(y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(moment("1970-01-02"), Some(86_400));
        assert_eq!(moment("2024-02-29T12:34:56Z"), Some(1_709_210_096));
        assert_eq!(moment("2024-13-01"), None);
        assert_eq!(moment("kaas"), None);
        for (text, y) in [("2023-12-31T23:59:59Z", 2023), ("2024-01-01T00:00:00Z", 2024), ("2000-12-31", 2000), ("1970-01-01", 1970)] {
            assert_eq!(year_of(moment(text).unwrap()), y);
        }
        assert_eq!(year("1997"), Some(1997));
        assert_eq!(year("0000-00-00"), None);
        assert_eq!(year("é"), None);
    }
}
