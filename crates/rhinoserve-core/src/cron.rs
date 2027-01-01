//! Cron schedules: when a scheduled job is due.
//!
//! The usual five fields, `minute hour day-of-month month day-of-week`, with lists, ranges, steps and
//! names (`*/15 9-17 * * mon-fri`), read in a time zone of the owner's choice.
//!
//! When the clocks change, a job must not be left out or run twice:
//! * One with a fixed hour runs once a day. If its time does not exist that night it runs an hour
//!   later, and if its time comes twice it runs the first time.
//! * One that runs every hour (`*` for the hour) goes by the time that really passes.

use jiff::civil::{Date, DateTime, time};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Timestamp, ToSpan};

/// Allowed values of a field, one bit each.
type Bits = u64;

#[derive(Clone, Debug)]
pub struct Schedule {
    minutes: Bits,
    hours: Bits,
    days: Bits,
    months: Bits,
    weekdays: Bits,
    /// With both days restricted, either one is enough. That is how cron has always read it.
    either_day: bool,
    zone: TimeZone,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const EVERY_HOUR: Bits = (1 << 24) - 1;

impl Schedule {
    /// The errors continue a sentence that began with the name of the setting.
    pub fn parse(text: &str, zone: &str) -> Result<Self, String> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(format!("needs five fields: minute, hour, day of the month, month and day of the week, for example `0 3 * * *`. This has {}", fields.len()));
        };
        let schedule = Self {
            minutes: field("minute", minute, 0, 59, &[])?,
            hours: field("hour", hour, 0, 23, &[])?,
            days: field("day of the month", day, 1, 31, &[])?,
            months: field("month", month, 1, 12, &MONTHS)?,
            // Both 0 and 7 are Sunday.
            weekdays: field("day of the week", weekday, 0, 7, &WEEKDAYS).map(|b| (b | b >> 7) & 0x7f)?,
            either_day: !day.starts_with('*') && !weekday.starts_with('*'),
            zone: time_zone(zone)?,
        };
        if schedule.next_after(0).is_none() {
            return Err("names a day that does not exist".into());
        }
        Ok(schedule)
    }

    /// The first time after `ts` (both in Unix seconds) that it is due.
    pub fn next_after(&self, ts: i64) -> Option<i64> {
        let start = self.zone.to_datetime(Timestamp::from_second(ts).ok()?).date();
        // The longest wait there is: from one 29 February to the next, across a year such as 2100.
        (0..=366 * 8).find_map(|n| {
            let date = start.checked_add(i64::from(n).days()).ok()?;
            self.times_on(date).into_iter().find(|t| *t > ts)
        })
    }

    /// The last time it was due after `from`, up to and including `to`.
    pub fn last_between(&self, from: i64, to: i64) -> Option<i64> {
        let day = |ts| Some(self.zone.to_datetime(Timestamp::from_second(ts).ok()?).date());
        let (first, last) = (day(from)?, day(to)?);
        std::iter::successors(Some(last), |d| d.checked_sub(1.days()).ok())
            .take_while(|d| *d >= first)
            .find_map(|d| self.times_on(d).into_iter().rfind(|t| (from + 1..=to).contains(t)))
    }

    fn times_on(&self, date: Date) -> Vec<i64> {
        let has = |bits: Bits, n: i8| bits & 1 << n != 0;
        let day = has(self.days, date.day());
        let weekday = has(self.weekdays, date.weekday().to_sunday_zero_offset());
        if !has(self.months, date.month()) || !(if self.either_day { day || weekday } else { day && weekday }) {
            return Vec::new();
        }
        let mut times = Vec::new();
        for hour in (0..24).filter(|h| has(self.hours, *h)) {
            for minute in (0..60).filter(|m| has(self.minutes, *m)) {
                times.extend(self.moments(date.to_datetime(time(hour, minute, 0, 0))));
            }
        }
        times.sort_unstable();
        times.dedup();
        times
    }

    /// When a clock on the wall shows this, which can be never or twice on the days it is changed.
    fn moments(&self, wall: DateTime) -> Vec<i64> {
        let found = self.zone.to_ambiguous_timestamp(wall);
        let moments = match found.offset() {
            AmbiguousOffset::Gap { .. } if self.hours == EVERY_HOUR => vec![],
            AmbiguousOffset::Fold { .. } if self.hours == EVERY_HOUR => vec![found.clone().earlier(), found.later()],
            _ => vec![found.compatible()],
        };
        moments.into_iter().filter_map(|t| Some(t.ok()?.as_second())).collect()
    }
}

/// A time zone by its usual name, such as `Europe/Berlin`. They come from the system's own list
/// (`/usr/share/zoneinfo`), which is kept up to date with the system.
fn time_zone(name: &str) -> Result<TimeZone, String> {
    if name == "UTC" {
        return Ok(TimeZone::UTC);
    }
    TimeZone::get(name).map_err(|_| {
        format!("uses the time zone `{name}`, which this server does not know. Use a name such as Europe/Berlin or UTC, and check that the `tzdata` package is installed")
    })
}

fn field(what: &str, text: &str, min: u8, max: u8, names: &[&str]) -> Result<Bits, String> {
    let bad = || format!("has `{text}` for the {what}, which must be between {min} and {max}, such as `{min}`, `{min},{max}`, `{min}-{max}`, `*` or `*/5`");
    let value = |v: &str| -> Option<u8> {
        let named = names.iter().position(|n| v.eq_ignore_ascii_case(n)).and_then(|i| u8::try_from(i).ok()).map(|i| i + min);
        named.or_else(|| v.bytes().all(|b| b.is_ascii_digit()).then(|| v.parse().ok())?).filter(|n| (min..=max).contains(n))
    };
    let mut bits = 0;
    for part in text.split(',') {
        let (range, step) = part.split_once('/').map_or((part, None), |(r, s)| (r, Some(s)));
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => (value(from).ok_or_else(bad)?, value(to).ok_or_else(bad)?),
            // `5/10`: from 5 on, every 10.
            None => (value(range).ok_or_else(bad)?, if step.is_some() { max } else { value(range).ok_or_else(bad)? }),
        };
        let step = match step {
            Some(s) => s.parse::<u8>().ok().filter(|n| *n > 0).ok_or_else(bad)?,
            None => 1,
        };
        if from > to {
            return Err(bad());
        }
        bits |= (from..=to).step_by(step.into()).fold(0, |bits: Bits, n| bits | 1 << n);
    }
    Ok(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_second()
    }

    /// The next `n` times after `from`, in UTC.
    fn next(schedule: &str, zone: &str, from: &str, n: usize) -> Vec<String> {
        let s = Schedule::parse(schedule, zone).unwrap();
        std::iter::successors(s.next_after(at(from)), |t| s.next_after(*t))
            .take(n)
            .map(|t| Timestamp::from_second(t).unwrap().strftime("%m-%d %H:%M").to_string())
            .collect()
    }

    #[test]
    fn schedules_are_read_the_way_cron_reads_them() {
        let from = "2027-01-01T10:07:00Z"; // a Friday
        for (schedule, want) in [
            ("*/15 * * * *", ["01-01 10:15", "01-01 10:30", "01-01 10:45"]),
            ("7 10 * * *", ["01-02 10:07", "01-03 10:07", "01-04 10:07"]),
            ("0 9-17/4 * * mon-fri", ["01-01 13:00", "01-01 17:00", "01-04 09:00"]),
            ("50/5 11 * * *", ["01-01 11:50", "01-01 11:55", "01-02 11:50"]),
            ("0 0 1 JAN,jul *", ["07-01 00:00", "01-01 00:00", "07-01 00:00"]),
            ("0 0 * * 7", ["01-03 00:00", "01-10 00:00", "01-17 00:00"]),
            ("0 0 * * 0", ["01-03 00:00", "01-10 00:00", "01-17 00:00"]),
            ("0 0 29 2 *", ["02-29 00:00", "02-29 00:00", "02-29 00:00"]),
            // Both kinds of day: either one will do. With a `*` in one, only the other counts.
            ("0 0 13 * fri", ["01-08 00:00", "01-13 00:00", "01-15 00:00"]),
            ("0 0 */31 * sat", ["05-01 00:00", "01-01 00:00", "04-01 00:00"]),
        ] {
            assert_eq!(next(schedule, "UTC", from, 3), want, "{schedule}");
        }
        assert_eq!(next("0 3 * * *", "Europe/Berlin", from, 1), ["01-02 02:00"]);
        assert_eq!(next("0 3 * * *", "Asia/Kolkata", from, 1), ["01-01 21:30"]);
    }

    #[test]
    fn a_change_of_the_clocks_neither_skips_nor_repeats_a_daily_job() {
        // Berlin, 28 March 2027: after 01:59 (00:59 UTC) comes 03:00. There is no 02:30.
        assert_eq!(next("30 2 * * *", "Europe/Berlin", "2027-03-27T12:00:00Z", 2), ["03-28 01:30", "03-29 00:30"], "an hour late by the clock, once");
        // 31 October 2027: 02:00 to 02:59 come twice.
        assert_eq!(next("30 2 * * *", "Europe/Berlin", "2027-10-30T12:00:00Z", 2), ["10-31 00:30", "11-01 01:30"], "once");
        // One that runs all the time keeps its rhythm through both.
        assert_eq!(next("*/30 * * * *", "Europe/Berlin", "2027-03-28T00:20:00Z", 4), ["03-28 00:30", "03-28 01:00", "03-28 01:30", "03-28 02:00"]);
        assert_eq!(next("*/30 * * * *", "Europe/Berlin", "2027-10-30T23:50:00Z", 6), ["10-31 00:00", "10-31 00:30", "10-31 01:00", "10-31 01:30", "10-31 02:00", "10-31 02:30"]);
    }

    #[test]
    fn the_last_time_it_was_due_is_found_within_a_window() {
        let s = Schedule::parse("*/10 * * * *", "UTC").unwrap();
        let (ten, half) = (at("2027-01-01T10:00:00Z"), at("2027-01-01T10:30:00Z"));
        assert_eq!(s.last_between(ten, half + 5), Some(half), "the newest one, whatever was missed before");
        assert_eq!(s.last_between(ten, half), Some(half), "the end counts");
        assert_eq!(s.last_between(half, half + 599), None, "the start does not");
        let daily = Schedule::parse("50 23 * * *", "Europe/Berlin").unwrap();
        let midnight = at("2027-01-01T23:00:00Z"); // in Berlin
        assert_eq!(daily.last_between(midnight - 3600, midnight + 300), Some(midnight - 600), "yesterday");
    }

    #[test]
    fn a_schedule_that_makes_no_sense_is_refused_with_the_reason() {
        let bad = |text: &str| Schedule::parse(text, "UTC").unwrap_err();
        assert!(bad("0 3 * *").contains("needs five fields") && bad("0 3 * *").contains("This has 4"));
        assert!(bad("@daily").contains("needs five fields"));
        for (text, what) in [
            ("60 * * * *", "`60` for the minute"),
            ("* 24 * * *", "`24` for the hour"),
            ("* * 0 * *", "`0` for the day of the month"),
            ("* * * foo *", "`foo` for the month"),
            ("* * * * 8", "`8` for the day of the week"),
            ("*/0 * * * *", "`*/0` for the minute"),
            ("30-10 * * * *", "`30-10` for the minute"),
            ("1,,2 * * * *", "`1,,2` for the minute"),
            ("-5 * * * *", "`-5` for the minute"),
            ("+5 * * * *", "`+5` for the minute"),
            ("999999 * * * *", "`999999` for the minute"),
        ] {
            assert!(bad(text).contains(what), "{text}: {}", bad(text));
        }
        assert!(bad("0 0 31 2 *").contains("does not exist"));
        let zone = Schedule::parse("0 3 * * *", "Mars/Olympus").unwrap_err();
        assert!(zone.contains("`Mars/Olympus`") && zone.contains("tzdata"), "{zone}");
        for path in ["../../etc/passwd", "/etc/passwd", ""] {
            assert!(Schedule::parse("0 3 * * *", path).is_err(), "{path}");
        }
    }
}
