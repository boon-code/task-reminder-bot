use anyhow::{Context, Result, bail};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, LocalResult, NaiveDate, NaiveDateTime,
    NaiveTime, TimeZone, Utc, Weekday,
};
use chrono_tz::Tz;

const MAX_DURATION_SECONDS: u64 = 365 * 24 * 60 * 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TimeSpec {
    Duration(u64),
    Absolute(LocalRule),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalRule {
    Daily {
        time: NaiveTime,
        day_offset: i64,
    },
    Weekly {
        weekday: Weekday,
        time: NaiveTime,
        day_offset: i64,
    },
    Monthly {
        day: u32,
        time: NaiveTime,
        day_offset: i64,
    },
    Yearly {
        month: u32,
        day: u32,
        time: NaiveTime,
        day_offset: i64,
    },
}

impl TimeSpec {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        if let Ok(seconds) = parse_duration(input) {
            return Ok(Self::Duration(seconds));
        }
        parse_local_rule(input).map(Self::Absolute)
    }

    pub(crate) fn resolve(&self, now: u64, zone: Tz) -> Result<u64> {
        match self {
            Self::Duration(seconds) => now
                .checked_add(*seconds)
                .context("that time is too far in the future"),
            Self::Absolute(rule) => next_occurrence(rule, now, zone)
                .map(|occurrence| occurrence.timestamp() as u64)
                .context("could not find the next matching time"),
        }
    }
}

pub(crate) fn parse_duration(input: &str) -> Result<u64> {
    let input = input.trim().to_ascii_lowercase();
    let split = input
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(input.len());
    let number = input[..split].trim();
    let unit = input[split..].trim();
    let amount = number
        .parse::<u64>()
        .context("enter a time such as 15m, 2 hours, or 1 day")?;
    let multiplier = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
        "d" | "day" | "days" => 86_400,
        _ => bail!("use minutes, hours, or days (for example 15m, 2h, or 1d)"),
    };
    let Some(seconds) = amount
        .checked_mul(multiplier)
        .filter(|seconds| (60..=MAX_DURATION_SECONDS).contains(seconds))
    else {
        bail!("the duration must be from 1 minute to 365 days")
    };
    Ok(seconds)
}

pub(crate) fn parse_local_rule(input: &str) -> Result<LocalRule> {
    let input = input.trim().to_ascii_lowercase();
    let (date_part, time_part) = if let Some((date, time)) = input.split_once(',') {
        (Some(date.trim()), time.trim())
    } else {
        (None, input.as_str())
    };
    let (time, day_offset) = parse_time(time_part)?;

    let Some(date_part) = date_part else {
        return Ok(LocalRule::Daily { time, day_offset });
    };
    if let Some((day, month)) = date_part.split_once('.') {
        let day = parse_number(day, "enter a day from 1 to 31")?;
        let month = parse_number(month, "enter a month from 1 to 12")?;
        if !(1..=31).contains(&day)
            || !(1..=12).contains(&month)
            || NaiveDate::from_ymd_opt(2024, month, day).is_none()
        {
            bail!("enter a valid day and month");
        }
        let (month, day, offset) = if day_offset == 0 {
            (month, day, 0)
        } else {
            // Yearless recurring dates keep their yearly rule; 24:00 advances
            // the actual occurrence by one day after selecting the date.
            (month, day, 1)
        };
        return Ok(LocalRule::Yearly {
            month,
            day,
            time,
            day_offset: offset,
        });
    }
    if let Ok(day) = date_part.parse::<u32>() {
        if !(1..=31).contains(&day) {
            bail!("enter a day from 1 to 31");
        }
        return Ok(LocalRule::Monthly {
            day,
            time,
            day_offset,
        });
    }
    let Some(weekday) = parse_weekday(date_part) else {
        bail!("use a weekday, day of the month, or day and month before the comma")
    };
    let weekday = if day_offset == 1 {
        next_weekday(weekday)
    } else {
        weekday
    };
    Ok(LocalRule::Weekly {
        weekday,
        time,
        day_offset: 0,
    })
}

fn parse_number(value: &str, error: &str) -> Result<u32> {
    value.trim().parse::<u32>().context(error.to_string())
}

fn parse_time(input: &str) -> Result<(NaiveTime, i64)> {
    let Some((hour, minute)) = input.trim().split_once(':') else {
        bail!("enter a time such as 8:30");
    };
    let hour = hour
        .parse::<u32>()
        .context("enter a valid hour and minute")?;
    let minute = minute
        .parse::<u32>()
        .context("enter a valid hour and minute")?;
    if minute > 59 || hour > 24 || (hour == 24 && minute != 0) {
        bail!("use a time from 00:00 through 24:00");
    }
    if hour == 24 {
        return Ok((NaiveTime::MIN, 1));
    }
    NaiveTime::from_hms_opt(hour, minute, 0)
        .map(|time| (time, 0))
        .context("enter a valid hour and minute")
}

fn parse_weekday(value: &str) -> Option<Weekday> {
    match value.trim_end_matches('s') {
        "mo" | "mon" | "monday" => Some(Weekday::Mon),
        "tu" | "tue" | "tues" | "tuesday" => Some(Weekday::Tue),
        "we" | "wed" | "wednesday" => Some(Weekday::Wed),
        "th" | "thu" | "thur" | "thurs" | "thursday" => Some(Weekday::Thu),
        "fr" | "fri" | "friday" => Some(Weekday::Fri),
        "sa" | "sat" | "saturday" => Some(Weekday::Sat),
        "su" | "sun" | "sunday" => Some(Weekday::Sun),
        _ => None,
    }
}

fn next_weekday(weekday: Weekday) -> Weekday {
    match weekday {
        Weekday::Mon => Weekday::Tue,
        Weekday::Tue => Weekday::Wed,
        Weekday::Wed => Weekday::Thu,
        Weekday::Thu => Weekday::Fri,
        Weekday::Fri => Weekday::Sat,
        Weekday::Sat => Weekday::Sun,
        Weekday::Sun => Weekday::Mon,
    }
}

pub(crate) fn parse_zone(input: &str) -> Result<Tz> {
    input
        .trim()
        .parse::<Tz>()
        .context("enter a valid IANA time zone, such as Europe/London or UTC")
}

pub(crate) fn next_occurrence(rule: &LocalRule, after: u64, zone: Tz) -> Option<DateTime<Utc>> {
    let now = DateTime::from_timestamp(after as i64, 0)?;
    let local_date = now.with_timezone(&zone).date_naive();
    for offset in 0..=800 {
        let base_date = local_date.checked_add_signed(ChronoDuration::days(offset))?;
        if !matches_rule_date(rule, base_date) {
            continue;
        }
        let (time, day_offset) = rule_time_and_offset(rule);
        let date = base_date.checked_add_signed(ChronoDuration::days(day_offset))?;
        let local = NaiveDateTime::new(date, time);
        let candidate = resolve_local(local, zone);
        if candidate.timestamp() > after as i64 {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn previous_occurrence(
    rule: &LocalRule,
    before: u64,
    zone: Tz,
) -> Option<DateTime<Utc>> {
    let now = DateTime::from_timestamp(before as i64, 0)?;
    let local_date = now.with_timezone(&zone).date_naive();
    for offset in 0..=800 {
        let base_date = local_date.checked_sub_signed(ChronoDuration::days(offset))?;
        if !matches_rule_date(rule, base_date) {
            continue;
        }
        let (time, day_offset) = rule_time_and_offset(rule);
        let date = base_date.checked_add_signed(ChronoDuration::days(day_offset))?;
        let candidate = resolve_local(NaiveDateTime::new(date, time), zone);
        if candidate.timestamp() <= before as i64 {
            return Some(candidate);
        }
    }
    None
}

fn matches_rule_date(rule: &LocalRule, date: NaiveDate) -> bool {
    match rule {
        LocalRule::Daily { .. } => true,
        LocalRule::Weekly { weekday, .. } => date.weekday() == *weekday,
        LocalRule::Monthly { day, .. } => date.day() == *day,
        LocalRule::Yearly { month, day, .. } => date.month() == *month && date.day() == *day,
    }
}

fn rule_time_and_offset(rule: &LocalRule) -> (NaiveTime, i64) {
    match rule {
        LocalRule::Daily { time, day_offset }
        | LocalRule::Weekly {
            time, day_offset, ..
        }
        | LocalRule::Monthly {
            time, day_offset, ..
        }
        | LocalRule::Yearly {
            time, day_offset, ..
        } => (*time, *day_offset),
    }
}

fn resolve_local(local: NaiveDateTime, zone: Tz) -> DateTime<Utc> {
    match zone.from_local_datetime(&local) {
        LocalResult::Single(value) => value.with_timezone(&Utc),
        LocalResult::Ambiguous(first, second) => first.min(second).with_timezone(&Utc),
        LocalResult::None => {
            let mut candidate = local;
            for _ in 0..=2_880 {
                candidate += ChronoDuration::minutes(1);
                match zone.from_local_datetime(&candidate) {
                    LocalResult::Single(value) => return value.with_timezone(&Utc),
                    LocalResult::Ambiguous(first, second) => {
                        return first.min(second).with_timezone(&Utc);
                    }
                    LocalResult::None => {}
                }
            }
            zone.from_utc_datetime(&local).with_timezone(&Utc)
        }
    }
}

pub(crate) fn silent_until(now: u64, spans: &[(String, String)], zone: Tz) -> Result<Option<u64>> {
    let parsed = spans
        .iter()
        .map(|(from, until)| {
            let from = parse_local_rule(from)?;
            let mut until = parse_local_rule(until)?;
            extend_same_period_overnight(&from, &mut until);
            Ok((from, until))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut cursor = now;
    for _ in 0..parsed.len().saturating_add(1) {
        let mut latest_end = cursor;
        for (from, until) in &parsed {
            let Some(start) = previous_occurrence(from, cursor, zone) else {
                continue;
            };
            let Some(end) = next_occurrence(until, start.timestamp().max(0) as u64, zone) else {
                continue;
            };
            if start.timestamp() <= cursor as i64 && cursor < end.timestamp() as u64 {
                latest_end = latest_end.max(end.timestamp() as u64);
            }
        }
        if latest_end == cursor {
            return Ok((cursor != now).then_some(cursor));
        }
        cursor = latest_end;
    }
    Ok(Some(cursor))
}

fn extend_same_period_overnight(from: &LocalRule, until: &mut LocalRule) {
    let same_period = matches!(
        (from, &*until),
        (
            LocalRule::Weekly {
                weekday: from_weekday,
                ..
            },
            LocalRule::Weekly {
                weekday: until_weekday,
                ..
            }
        ) if from_weekday == until_weekday
    ) || matches!(
        (from, &*until),
        (
            LocalRule::Monthly { day: from_day, .. },
            LocalRule::Monthly { day: until_day, .. }
        ) if from_day == until_day
    ) || matches!(
        (from, &*until),
        (
            LocalRule::Yearly {
                month: from_month,
                day: from_day,
                ..
            },
            LocalRule::Yearly {
                month: until_month,
                day: until_day,
                ..
            }
        ) if from_month == until_month && from_day == until_day
    );
    if !same_period {
        return;
    }

    let (from_time, from_day_offset) = rule_time_and_offset(from);
    let (until_time, until_day_offset) = rule_time_and_offset(until);
    if (until_day_offset, until_time) >= (from_day_offset, from_time) {
        return;
    }

    match until {
        LocalRule::Weekly { day_offset, .. }
        | LocalRule::Monthly { day_offset, .. }
        | LocalRule::Yearly { day_offset, .. } => *day_offset += 1,
        LocalRule::Daily { .. } => {}
    }
}

pub(crate) fn format_local(timestamp: u64, zone: Tz) -> Result<String> {
    let timestamp = i64::try_from(timestamp).context("timestamp is outside the supported range")?;
    let instant = DateTime::from_timestamp(timestamp, 0)
        .context("timestamp is outside the supported range")?;
    Ok(instant
        .with_timezone(&zone)
        .format("%Y-%m-%d %H:%M %Z")
        .to_string())
}

pub(crate) fn local_today(timestamp: u64, zone: Tz) -> Result<NaiveDate> {
    let timestamp = i64::try_from(timestamp).context("timestamp is outside the supported range")?;
    Ok(DateTime::from_timestamp(timestamp, 0)
        .context("timestamp is outside the supported range")?
        .with_timezone(&zone)
        .date_naive())
}

pub(crate) fn at_local_time(date: NaiveDate, time: NaiveTime, zone: Tz) -> u64 {
    resolve_local(NaiveDateTime::new(date, time), zone).timestamp() as u64
}

pub(crate) fn parse_clock(input: &str) -> Result<NaiveTime> {
    let (time, offset) = parse_time(input)?;
    if offset != 0 {
        bail!("use a cleanup time between 00:00 and 23:59");
    }
    Ok(time)
}

#[cfg(test)]
mod tests {
    use super::{
        LocalRule, TimeSpec, next_occurrence, parse_duration, parse_local_rule, parse_zone,
        silent_until,
    };
    use chrono::{NaiveTime, Weekday};

    #[test]
    fn parses_duration_spellings() {
        assert_eq!(parse_duration("1m").unwrap(), 60);
        assert_eq!(parse_duration("2 hours").unwrap(), 7_200);
        assert_eq!(parse_duration("1 day").unwrap(), 86_400);
        assert!(parse_duration("90s").is_err());
    }

    #[test]
    fn parses_supported_local_rules() {
        assert!(matches!(
            parse_local_rule("monday, 08:30").unwrap(),
            LocalRule::Weekly {
                weekday: Weekday::Mon,
                ..
            }
        ));
        assert!(matches!(
            parse_local_rule("22, 8:30").unwrap(),
            LocalRule::Monthly { day: 22, .. }
        ));
        assert!(matches!(
            parse_local_rule("22.10, 8:30").unwrap(),
            LocalRule::Yearly {
                month: 10,
                day: 22,
                ..
            }
        ));
        assert!(parse_local_rule("wednesday, 24:00").is_ok());
        assert!(parse_local_rule("25:00").is_err());
    }

    #[test]
    fn resolves_next_local_occurrence_and_dst_gap() {
        let utc = parse_zone("UTC").unwrap();
        let rule = TimeSpec::parse("8:30").unwrap();
        assert_eq!(rule.resolve(1_735_689_600, utc).unwrap(), 1_735_720_200);
        let london = parse_zone("Europe/London").unwrap();
        let dst = parse_local_rule("sunday, 1:30").unwrap();
        let occurrence = next_occurrence(&dst, 1_711_845_600, london).unwrap();
        assert_eq!(
            occurrence.with_timezone(&london).time(),
            NaiveTime::from_hms_opt(2, 0, 0).unwrap()
        );
    }

    #[test]
    fn resolves_ambiguous_dst_time_to_earlier_instant() {
        let london = parse_zone("Europe/London").unwrap();
        let before = chrono::DateTime::parse_from_rfc3339("2024-10-27T00:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let rule = parse_local_rule("sunday, 1:30").unwrap();
        let occurrence = next_occurrence(&rule, before, london).unwrap();
        assert_eq!(occurrence.to_rfc3339(), "2024-10-27T00:30:00+00:00");
    }

    #[test]
    fn silent_spans_cover_overnight_and_union_adjacent_ranges() {
        let utc = parse_zone("UTC").unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2024-01-02T02:00:00Z")
            .unwrap()
            .timestamp() as u64;
        let spans = vec![
            ("22:00".into(), "03:00".into()),
            ("03:00".into(), "07:00".into()),
        ];
        let until = silent_until(now, &spans, utc).unwrap().unwrap();
        assert_eq!(
            chrono::DateTime::from_timestamp(until as i64, 0)
                .unwrap()
                .to_rfc3339(),
            "2024-01-02T07:00:00+00:00"
        );
    }

    #[test]
    fn same_weekday_weekly_silent_spans_end_the_next_morning() {
        let vienna = parse_zone("Europe/Vienna").unwrap();
        let spans = vec![
            ("21:00".into(), "7:00".into()),
            ("saturday, 21:00".into(), "saturday, 9:00".into()),
            ("sunday, 21:00".into(), "sunday, 9:00".into()),
        ];

        let wednesday = chrono::DateTime::parse_from_rfc3339("2026-12-23T20:30:00+01:00")
            .unwrap()
            .timestamp() as u64;
        assert_eq!(silent_until(wednesday, &spans, vienna).unwrap(), None);

        let saturday_night = chrono::DateTime::parse_from_rfc3339("2026-12-26T22:00:00+01:00")
            .unwrap()
            .timestamp() as u64;
        let sunday_morning = chrono::DateTime::parse_from_rfc3339("2026-12-27T09:00:00+01:00")
            .unwrap()
            .timestamp() as u64;
        assert_eq!(
            silent_until(saturday_night, &spans, vienna).unwrap(),
            Some(sunday_morning)
        );

        let sunday_night = chrono::DateTime::parse_from_rfc3339("2026-12-27T22:00:00+01:00")
            .unwrap()
            .timestamp() as u64;
        let monday_morning = chrono::DateTime::parse_from_rfc3339("2026-12-28T09:00:00+01:00")
            .unwrap()
            .timestamp() as u64;
        assert_eq!(
            silent_until(sunday_night, &spans, vienna).unwrap(),
            Some(monday_morning)
        );
    }

    #[test]
    fn parses_weekday_silent_spans_and_rejects_invalid_dates() {
        let rule = parse_local_rule("sundays, 22:00").unwrap();
        assert!(matches!(
            rule,
            LocalRule::Weekly {
                weekday: Weekday::Sun,
                ..
            }
        ));
        assert!(parse_local_rule("31.02, 8:00").is_err());
        assert!(parse_duration("1 d").is_ok());
    }
}
