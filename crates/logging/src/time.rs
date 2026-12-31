use std::time::{SystemTime, UNIX_EPOCH};

const DAY_MS: i64 = 86_400_000;

/// A moment in UTC, to the millisecond.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Utc(i64);

impl Utc {
    pub fn now() -> Utc {
        Utc(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64))
    }

    pub fn from_unix_ms(ms: i64) -> Utc {
        Utc(ms)
    }

    /// Astronomers' day number, which the UDP messages use for dates.
    pub(crate) fn julian_day(self) -> i64 {
        self.0.div_euclid(DAY_MS) + 2_440_588
    }

    pub(crate) fn ms_of_day(self) -> u32 {
        self.0.rem_euclid(DAY_MS) as u32
    }

    /// yyyymmdd
    pub fn date(self) -> String {
        // Count days in 400-year cycles that start on 1 March, so leap days come last.
        let z = self.0.div_euclid(DAY_MS) + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        format!("{year:04}{month:02}{day:02}")
    }

    /// hhmmss
    pub fn time(self) -> String {
        let s = self.ms_of_day() / 1000;
        format!("{:02}{:02}{:02}", s / 3600, s / 60 % 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_dates() {
        for (secs, date, time) in [
            (0, "19700101", "000000"),
            (951_782_399, "20000228", "235959"),
            (951_782_400, "20000229", "000000"),
            (1_798_761_599, "20261231", "235959"),
        ] {
            let t = Utc::from_unix_ms(secs * 1000);
            assert_eq!((t.date().as_str(), t.time().as_str()), (date, time));
        }
        assert_eq!(Utc::from_unix_ms(0).julian_day(), 2_440_588);
    }
}
