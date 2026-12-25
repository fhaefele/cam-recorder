use std::time::{SystemTime, UNIX_EPOCH};

const MICROS_PER_SECOND: i128 = 1_000_000;
const SECONDS_PER_DAY: i64 = 86_400;

/// A moment as calendar date and time in UTC, cut to whole microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct UtcTime {
    /// Whole seconds since 1970-01-01 00:00 UTC, negative before that.
    pub unix_seconds: i64,
    pub year: i64,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub microsecond: u32,
}

impl From<SystemTime> for UtcTime {
    fn from(time: SystemTime) -> Self {
        let nanos = match time.duration_since(UNIX_EPOCH) {
            Ok(after) => after.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        };
        let micros = nanos.div_euclid(1000);
        // A SystemTime holds its seconds in 64 bits.
        let unix_seconds = micros.div_euclid(MICROS_PER_SECOND) as i64;
        let second_of_day = unix_seconds.rem_euclid(SECONDS_PER_DAY);
        let (year, month, day) = civil_date(unix_seconds.div_euclid(SECONDS_PER_DAY));
        Self {
            unix_seconds,
            year,
            month,
            day,
            hour: (second_of_day / 3600) as u8,
            minute: (second_of_day / 60 % 60) as u8,
            second: (second_of_day % 60) as u8,
            microsecond: micros.rem_euclid(MICROS_PER_SECOND) as u32,
        }
    }
}

/// Year, month and day of a day counted from 1970-01-01.
///
/// The calculation uses years that start in March, so that the leap day is the
/// last day of a year, and eras of 400 years, after which the calendar repeats.
fn civil_date(days_since_1970: i64) -> (i64, u8, u8) {
    const DAYS_PER_ERA: i64 = 146_097;
    const MARCH_YEAR_0_TO_1970: i64 = 719_468;

    let days = days_since_1970 + MARCH_YEAR_0_TO_1970;
    let era = days.div_euclid(DAYS_PER_ERA);
    let day_of_era = days.rem_euclid(DAYS_PER_ERA);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let months_since_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * months_since_march + 2) / 5 + 1;
    let month = (months_since_march + 2) % 12 + 1;
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    (year, month as u8, day as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn every_day_of_two_eras_follows_the_calendar_rules() {
        let (mut year, mut month, mut day) = (1970, 1, 1);
        for days in 0..2 * 146_097 {
            assert_eq!(civil_date(days), (year, month, day), "day {days}");
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let length = match month {
                2 if leap => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            day += 1;
            if day > length {
                (month, day) = (month + 1, 1);
            }
            if month > 12 {
                (year, month) = (year + 1, 1);
            }
        }
    }

    #[test]
    fn times_are_cut_to_microseconds_also_before_1970() {
        let late = UtcTime::from(UNIX_EPOCH + Duration::new(1_709_251_199, 123_456_900));
        assert_eq!(
            late,
            UtcTime {
                unix_seconds: 1_709_251_199,
                year: 2024,
                month: 2,
                day: 29,
                hour: 23,
                minute: 59,
                second: 59,
                microsecond: 123_456,
            }
        );
        // Windows counts the time in steps of 100 ns.
        let early = UtcTime::from(UNIX_EPOCH - Duration::from_nanos(100));
        assert_eq!(
            (early.year, early.month, early.day, early.microsecond),
            (1969, 12, 31, 999_999)
        );
        assert_eq!(early.unix_seconds, -1);
    }
}
