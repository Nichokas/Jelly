//! Dates as .NET's `DateTime.Parse` reads them for the invariant culture. A date without a zone is
//! UTC, one without a time starts the day, and `1/8/2026` is the eighth of January.
use crate::dates;
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, DateTime, Time},
};

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
const DAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

/// The date as RFC 3339 in UTC.
pub fn parse(text: &str) -> Option<String> {
    let text = text.trim();
    let Some(colon) = text.find(':') else {
        return Some(dates::zulu_auto(dates::midnight(date(text)?)));
    };
    let hour = text[..colon]
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |at| {
            at + text[at..].chars().next().map_or(1, char::len_utf8)
        });
    let (day, clock) = text.split_at(hour);
    let day = match day.trim_end_matches([' ', ',']) {
        "" => dates::utc(Timestamp::now()).date(),
        separated if separated.len() < day.len() => date(separated)?,
        joined => date(joined.strip_suffix(['T', 't'])?)?,
    };
    let (time, offset) = time(clock)?;
    dates::zulu_auto(day.to_datetime(time).checked_sub(offset).ok()?).into()
}

/// `yyyyMMddHHmmss`, which old clients send as `datePlayed`.
pub fn compact(text: &str) -> Option<String> {
    (text.len() == 14 && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| DateTime::strptime("%Y%m%d%H%M%S", text).ok())
        .flatten()
        .map(dates::zulu_auto)
}

fn date(text: &str) -> Option<Date> {
    let (mut numbers, mut month) = (Vec::new(), None);
    for word in text
        .split([' ', ',', '/', '-', '.'])
        .filter(|w| !w.is_empty())
    {
        if word.bytes().all(|b| b.is_ascii_digit()) {
            numbers.push((word.parse::<u32>().ok()?, word.len()));
            continue;
        }
        let word = word.to_ascii_lowercase();
        let is = |name: &str| name == word || word.len() == 3 && name.starts_with(&word);
        match MONTHS.iter().position(|name| is(name)) {
            Some(index) if month.is_none() => month = Some(index as u32 + 1),
            _ if DAYS.iter().any(|name| is(name)) => {}
            _ => return None,
        }
    }
    let this_year = i32::from(dates::utc(Timestamp::now()).year());
    let is_year = |(value, digits): (u32, usize)| digits >= 3 || value > 31;
    let year = |(value, digits): (u32, usize)| match (value, digits) {
        (0..=49, 1..=2) => 2000 + value as i32,
        (_, 1..=2) => 1900 + value as i32,
        _ => value as i32,
    };
    let (y, m, d) = match (month, numbers.as_slice()) {
        (None, [y, m, d]) if is_year(*y) => (year(*y), m.0, d.0),
        (None, [m, d, y]) => (year(*y), m.0, d.0),
        (None, [y, m]) if is_year(*y) => (year(*y), m.0, 1),
        (None, [m, y]) if is_year(*y) => (year(*y), m.0, 1),
        (None, [m, d]) => (this_year, m.0, d.0),
        (Some(m), [y, d]) if is_year(*y) => (year(*y), m, d.0),
        (Some(m), [d, y]) => (year(*y), m, d.0),
        (Some(m), [y]) if is_year(*y) => (year(*y), m, 1),
        (Some(m), [d]) => (this_year, m, d.0),
        _ => return None,
    };
    (1..=9999)
        .contains(&y)
        .then(|| dates::calendar(y as u32, m, d))?
}

/// The time of day and its distance from UTC.
fn time(text: &str) -> Option<(Time, SignedDuration)> {
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || c == ':' || c == '.'))
        .unwrap_or(text.len());
    let (clock, rest) = text.split_at(end);
    let mut fields = clock.split(':');
    let two = |field: &str| -> Option<u32> {
        (matches!(field.len(), 1 | 2)).then(|| field.parse().ok())?
    };
    let mut hour = two(fields.next()?)?;
    let minute = two(fields.next()?)?;
    let (second, nanos) = match fields.next() {
        None => (0, 0),
        Some(field) => {
            let (second, fraction) = field.split_once('.').unwrap_or((field, "0"));
            let digits: String = format!("{fraction:0<9}").chars().take(9).collect();
            (two(second)?, digits.parse().ok()?)
        }
    };
    if fields.next().is_some() {
        return None;
    }
    let mut zone = rest.trim();
    for (mark, afternoon) in [("am", false), ("pm", true)] {
        let Some(found) = zone.get(..2).filter(|word| word.eq_ignore_ascii_case(mark)) else {
            continue;
        };
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if afternoon { 12 } else { 0 };
        zone = zone[found.len()..].trim_start();
    }
    let time = Time::new(
        hour.try_into().ok()?,
        minute.try_into().ok()?,
        second.try_into().ok()?,
        nanos,
    )
    .ok()?;
    Some((time, offset(zone)?))
}

/// `Z`, `GMT` or a signed offset such as `+02:00`, `+0200` and `-2`. Nothing is UTC.
fn offset(zone: &str) -> Option<SignedDuration> {
    if zone.is_empty() || zone.eq_ignore_ascii_case("Z") || zone.eq_ignore_ascii_case("GMT") {
        return Some(SignedDuration::ZERO);
    }
    let digits = zone
        .strip_prefix(['+', '-'])
        .filter(|text| text.is_ascii())?;
    let (hours, minutes) = match (digits.split_once(':'), digits.len()) {
        (Some(pair), _) => pair,
        (None, 4) => digits.split_at(2),
        (None, _) => (digits, "0"),
    };
    let number = |text: &str| {
        (text.len() <= 2 && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<i64>().ok())?
    };
    let (hours, minutes) = (number(hours)?, number(minutes)?);
    if hours > 14 || minutes > 59 {
        return None;
    }
    let distance = SignedDuration::from_mins(hours * 60 + minutes);
    Some(if zone.starts_with('-') {
        -distance
    } else {
        distance
    })
}

/// A date in the form `parse` and Jelly's handlers exchange.
#[cfg(test)]
fn instant(text: &str) -> Option<Timestamp> {
    dates::timestamp(&parse(text)?)
}

#[cfg(test)]
#[test]
fn reads_the_forms_dotnet_reads() {
    let day = dates::timestamp("2026-01-08T00:00:00Z").unwrap();
    for text in [
        "2026-01-08",
        "2026-1-8",
        "2026/01/08",
        "1/8/2026",
        "1-8-2026",
        "1.8.2026",
        "1/8/26",
        "Jan 8, 2026",
        "8 January 2026",
        "Thu, 08 Jan 2026 00:00:00 GMT",
        "2026-01-08T00:00",
        "2026-01-08T00:00:00z",
        "2026-01-08T02:00:00+0200",
        "2026-01-07T22:00:00-02",
        "2026-01-08 00:00:00.000",
        "1/8/2026 12:00 AM",
    ] {
        assert_eq!(instant(text), Some(day), "{text}");
    }
    assert_eq!(parse("2026-01").as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(
        parse("1/8/2026 3:04 PM").as_deref(),
        Some("2026-01-08T15:04:00Z")
    );
    assert_eq!(
        parse("0001-01-01T00:00:00Z").as_deref(),
        Some("0001-01-01T00:00:00Z")
    );
    assert_eq!(
        compact("20260108030405").as_deref(),
        Some("2026-01-08T03:04:05Z")
    );
    for text in [
        "x",
        "2026",
        "20260108",
        "1736294400000",
        "2026-01-08T00",
        "2026-01-08T00:00:00 02:00",
        "13/1/2026",
        "2026-02-30",
        "2026-01-08T24:00:00",
    ] {
        assert_eq!(parse(text), None, "{text}");
    }
}
