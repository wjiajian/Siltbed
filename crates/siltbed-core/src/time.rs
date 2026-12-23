//! Calendar conversions between Unix milliseconds and UTC text. Nothing here reads the clock.

const MS_PER_DAY: i64 = 86_400_000;
/// Days from 0000-03-01, where the calculations start counting, to 1970-01-01.
const EPOCH_DAYS: i64 = 719_468;
/// The years 0000 to 9999, all that fits in four digits.
const FOUR_DIGIT_YEARS: std::ops::RangeInclusive<i64> = -62_167_219_200_000..=253_402_300_799_999;

/// `YYYY-MM-DD`.
pub fn format_utc_date(ms: i64) -> String {
    // Years start in March, so that a leap day is the last day of its year.
    let days = ms.div_euclid(MS_PER_DAY) + EPOCH_DAYS;
    let (era, day_of_era) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = (march_month + 2) % 12 + 1;
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ`. Times outside the years 0000 to 9999 become the nearest one inside,
/// so that comparing two results as text is the same as comparing the times.
pub fn format_utc_ms(ms: i64) -> String {
    let ms = ms.clamp(*FOUR_DIGIT_YEARS.start(), *FOUR_DIGIT_YEARS.end());
    let of_day = ms.rem_euclid(MS_PER_DAY);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        format_utc_date(ms),
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1000 % 60,
        of_day % 1000
    )
}

/// Parse an RFC 3339 timestamp into Unix milliseconds. Digits past milliseconds are dropped.
pub fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    let number = |from: usize, to: usize| -> Option<i64> {
        let digits = raw.get(from..to)?;
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse().ok())?
    };
    let sep = |at: usize, allowed: &[u8]| bytes.get(at).is_some_and(|b| allowed.contains(b));
    if !(sep(4, b"-") && sep(7, b"-") && sep(10, b"Tt ") && sep(13, b":") && sep(16, b":")) {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        _ => return None,
    };
    if !(1..=month_days).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let mut rest = raw.get(19..)?;
    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let len = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            return None;
        }
        let digits = fraction.get(..len.min(3))?;
        millis = digits.parse::<i64>().ok()? * [100, 10, 1].get(digits.len() - 1)?;
        rest = fraction.get(len..)?;
    }
    let offset_minutes = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let at = raw.len() - rest.len();
            if rest.len() != 6 || !sep(at + 3, b":") {
                return None;
            }
            let (h, m) = (number(at + 1, at + 3)?, number(at + 4, at + 6)?);
            if h > 23 || m > 59 {
                return None;
            }
            sign * (h * 60 + m)
        }
    };

    // Days since 1970-01-01 in the proleptic Gregorian calendar, counting years from March.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days =
        365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day
            - 1
            - EPOCH_DAYS;
    Some((((days * 24 + hour) * 60 + minute - offset_minutes) * 60 + second) * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_follows_the_calendar() {
        for (raw, want) in [
            ("1970-01-01T00:00:00Z", Some(0)),
            ("2024-02-29T12:34:56.789Z", Some(1_709_210_096_789)),
            ("2026-12-23T08:00:00.123456+08:00", Some(1_797_984_000_123)),
            ("2000-03-01T00:00:00Z", Some(951_868_800_000)),
            ("1969-12-31T23:59:59.5Z", Some(-500)),
            ("2026-12-23T00:30:00-05:30", Some(1_798_005_600_000)),
            ("2023-02-29T00:00:00Z", None),
            ("2026-13-01T00:00:00Z", None),
            ("2026-12-23T00:00:00", None),
            ("2026-12-23T00:00:00.Z", None),
            ("2026-12-23T00:00:00+0800", None),
            ("二〇二六-12-23T00:00:00Z", None),
            ("", None),
        ] {
            assert_eq!(parse_rfc3339_ms(raw), want, "{raw}");
        }
    }

    #[test]
    fn formatting_and_parsing_undo_each_other() {
        // A step that is no multiple of a day passes through every month and time of day.
        let step = 40 * MS_PER_DAY + 12_345_678;
        let mut previous = String::new();
        for ms in (*FOUR_DIGIT_YEARS.start()..=*FOUR_DIGIT_YEARS.end())
            .step_by(usize::try_from(step).unwrap())
            .chain([*FOUR_DIGIT_YEARS.end()])
        {
            let text = format_utc_ms(ms);
            assert_eq!(parse_rfc3339_ms(&text), Some(ms), "{text}");
            assert!(previous < text, "{previous} {text}");
            previous = text;
        }
        assert_eq!(previous, "9999-12-31T23:59:59.999Z");
        assert_eq!(format_utc_ms(i64::MAX), previous);
        assert_eq!(format_utc_ms(i64::MIN), "0000-01-01T00:00:00.000Z");
        assert_eq!(format_utc_ms(-500), "1969-12-31T23:59:59.500Z");
    }

    #[test]
    fn dates_have_no_limits() {
        assert_eq!(format_utc_date(0), "1970-01-01");
        assert_eq!(format_utc_date(951_782_400_000), "2000-02-29");
        assert_eq!(format_utc_date(1_700_000_000_000), "2023-11-14");
        for ms in [i64::MIN, i64::MAX] {
            assert!(format_utc_date(ms).len() > "2023-11-14".len());
        }
    }
}
