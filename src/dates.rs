//! Reads and writes the date formats that clients, Jellyfin and the database share.
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, DateTime},
    fmt::temporal::DateTimePrinter,
    tz::{Offset, TimeZone},
};

pub const DAY: SignedDuration = SignedDuration::from_hours(24);

/// The UTC calendar date and clock time.
pub fn utc(time: Timestamp) -> DateTime {
    Offset::UTC.to_datetime(time)
}

/// The calendar date and clock time in the server's time zone.
pub fn local(time: Timestamp) -> DateTime {
    TimeZone::system().to_datetime(time)
}

/// The timestamp of a UTC clock time. Jiff's timestamps end a day before its calendar does, so a time
/// in the last hours of 9999, such as .NET's `DateTime.MaxValue`, becomes the last timestamp.
pub fn from_utc(time: DateTime) -> Timestamp {
    Offset::UTC
        .to_timestamp(time)
        .unwrap_or(if time.year() > 0 {
            Timestamp::MAX
        } else {
            Timestamp::MIN
        })
}

pub fn from_seconds(seconds: i64) -> Timestamp {
    Timestamp::from_second(seconds).unwrap_or_default()
}

pub fn add_seconds(time: Timestamp, seconds: i64) -> Timestamp {
    time.saturating_add(SignedDuration::from_secs(seconds))
        .unwrap_or(time)
}

/// The time `days` before now, if the calendar goes back that far.
pub fn days_ago(days: i32) -> Option<Timestamp> {
    Timestamp::now()
        .checked_sub(SignedDuration::from_hours(i64::from(days) * 24))
        .ok()
}

fn print(time: DateTime, digits: u8, zone: &str) -> String {
    let mut text = DateTimePrinter::new()
        .precision(Some(digits))
        .datetime_to_string(&time);
    text.push_str(zone);
    text
}

/// The shortest of 0, 3, 6 or 9 fractional digits that loses nothing.
fn digits(time: DateTime) -> u8 {
    match time.subsec_nanosecond() {
        0 => 0,
        n if n % 1_000_000 == 0 => 3,
        n if n % 1_000 == 0 => 6,
        _ => 9,
    }
}

/// RFC 3339 with a numeric offset, `2026-12-21T16:13:24.214578400+00:00`.
pub fn rfc3339(time: Timestamp) -> String {
    let time = utc(time);
    print(time, digits(time), "+00:00")
}

/// RFC 3339 ending in `Z`, with exactly `digits` fractional digits.
pub fn zulu(time: Timestamp, digits: u8) -> String {
    print(utc(time), digits, "Z")
}

/// RFC 3339 ending in `Z`, with as many fractional digits as the UTC time needs.
pub fn zulu_auto(time: DateTime) -> String {
    print(time, digits(time), "Z")
}

/// An RFC 3339 time as its UTC clock time and its offset. Jiff's own parser takes many more
/// forms, such as times without seconds, which Jelly's clients must keep seeing refused.
pub fn parse_rfc3339(text: &str) -> Option<(DateTime, Offset)> {
    let (clock, offset) = if let Some(clock) = text.strip_suffix(['Z', 'z']) {
        (clock, 0)
    } else {
        let (clock, zone) = text.split_at_checked(text.len().checked_sub(6)?)?;
        let sign = match zone.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        if zone.as_bytes()[3] != b':' {
            return None;
        }
        let hours = number(zone.get(1..3)?)?;
        let minutes = number(zone.get(4..6)?)?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        (clock, sign * (hours * 3600 + minutes * 60))
    };
    let (date, time) = clock.split_at_checked(10)?;
    let time = time.strip_prefix(['T', 't', ' '])?;
    let (time, fraction) = match time.split_once('.') {
        Some((time, fraction)) => (time, Some(fraction)),
        None => (time, None),
    };
    let nanoseconds = match fraction {
        Some(digits) if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) => {
            return None;
        }
        Some(digits) => number(&format!("{:0<9.9}", digits))?,
        None => 0,
    };
    let (date, time) = (date.as_bytes(), time.as_bytes());
    if time.len() != 8 || [date[4], date[7]] != *b"--" || [time[2], time[5]] != *b"::" {
        return None;
    }
    let part = |bytes: &[u8]| number(std::str::from_utf8(bytes).ok()?);
    let second = part(&time[6..8])?;
    let clock = DateTime::new(
        part(&date[..4])?.try_into().ok()?,
        part(&date[5..7])?.try_into().ok()?,
        part(&date[8..10])?.try_into().ok()?,
        part(&time[..2])?.try_into().ok()?,
        part(&time[3..5])?.try_into().ok()?,
        // RFC 3339 allows leap seconds, which neither Unix time nor SQLite can hold.
        if second == 60 { 59 } else { second }.try_into().ok()?,
        nanoseconds,
    )
    .ok()?;
    let utc = clock
        .checked_sub(SignedDuration::from_secs(offset.into()))
        .ok()?;
    Some((utc, Offset::from_seconds(offset).ok()?))
}

/// An RFC 3339 time as a timestamp.
pub fn timestamp(text: &str) -> Option<Timestamp> {
    parse_rfc3339(text).map(|(time, _)| from_utc(time))
}

/// RFC 3339 in the offset the time was written with.
pub fn with_offset(time: DateTime, offset: Offset) -> Option<(DateTime, String)> {
    let seconds = offset.seconds();
    let clock = time
        .checked_add(SignedDuration::from_secs(seconds.into()))
        .ok()?;
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.abs() / 60;
    let zone = format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60);
    Some((clock, print(clock, digits(clock), &zone)))
}

fn number(text: &str) -> Option<i32> {
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse().ok())?
}

/// A `YYYY-MM-DD` date.
pub fn day(text: &str) -> Option<Date> {
    Date::strptime("%Y-%m-%d", text).ok()
}

/// The date with these numbers, if the calendar has it.
pub fn calendar(year: u32, month: u32, day: u32) -> Option<Date> {
    Date::new(
        year.try_into().ok()?,
        month.try_into().ok()?,
        day.try_into().ok()?,
    )
    .ok()
}

pub fn midnight(date: Date) -> DateTime {
    date.at(0, 0, 0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_digits_and_zone_of_each_format() {
        let at = |text: &str| timestamp(text).unwrap();
        for (time, fraction) in [
            ("2026-12-20T10:11:12Z", ""),
            ("2026-12-20T10:11:12.5Z", ".500"),
            ("2026-12-20T10:11:12.0005Z", ".000500"),
            ("2026-12-20T10:11:12.2145784Z", ".214578400"),
        ] {
            let clock = format!("2026-12-20T10:11:12{fraction}");
            assert_eq!(rfc3339(at(time)), format!("{clock}+00:00"));
            assert_eq!(zulu_auto(utc(at(time))), format!("{clock}Z"));
        }
        let time = at("2026-12-20T10:11:12.9999999Z");
        assert_eq!(zulu(time, 0), "2026-12-20T10:11:12Z");
        assert_eq!(zulu(time, 7), "2026-12-20T10:11:12.9999999Z");
    }

    #[test]
    fn reads_only_complete_rfc_3339_times() {
        let read = |text| timestamp(text).map(|time| zulu_auto(utc(time)));
        for text in [
            "2026-12-20T10:11:12Z",
            "2026-12-20t10:11:12z",
            "2026-12-20 12:41:12+02:30",
            "2026-12-20T09:11:12.0000000001-01:00",
        ] {
            assert_eq!(
                read(text).as_deref(),
                Some("2026-12-20T10:11:12Z"),
                "{text}"
            );
        }
        for text in [
            "",
            "Z",
            "ñ",
            "2026-12-20",
            "2026-12-20T10:11:12",
            "2026-12-20T10:11Z",
            "2026-12-20T10:11:12.Z",
            "2026-12-20T10:11:12+0000",
            "2026-12-20T10:11:12+24:00",
            "2026-12-20T1é:11:12Z",
            "2026-02-29T10:11:12Z",
            "2026-12-20T24:00:00Z",
        ] {
            assert_eq!(read(text), None, "{text}");
        }
        // .NET's `DateTime.MaxValue` is a valid bound for a date filter.
        assert_eq!(
            timestamp("9999-12-31T23:59:59.9999999Z"),
            Some(Timestamp::MAX)
        );
    }

    #[test]
    fn keeps_the_offset_a_time_was_written_with() {
        let (date, offset) = parse_rfc3339("2026-01-01T00:30:00-08:00").unwrap();
        assert_eq!(date.to_string(), "2026-01-01T08:30:00");
        let (date, text) = with_offset(date, offset).unwrap();
        assert_eq!(
            (date.year(), text.as_str()),
            (2026, "2026-01-01T00:30:00-08:00")
        );
    }
}
