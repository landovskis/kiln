//! UTC time text from Unix seconds, and lengths of time. No time zone data: the line records UTC.

/// A civil UTC date and time, to the minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utc {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

impl Utc {
    /// The civil time of `secs` seconds since 1970-01-01 00:00 UTC (negative is before).
    pub fn from_unix(secs: i64) -> Utc {
        let days = secs.div_euclid(86_400);
        let in_day = secs.rem_euclid(86_400);
        // Days to civil date (proleptic Gregorian), after Howard Hinnant's `civil_from_days`.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let day_of_era = z.rem_euclid(146_097);
        let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let shifted_month = (5 * day_of_year + 2) / 153;
        let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
        let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 } as u32;
        let year = year_of_era + era * 400 + i64::from(month <= 2);
        Utc { year, month, day, hour: (in_day / 3_600) as u32, minute: (in_day % 3_600 / 60) as u32 }
    }
}

/// "13:52".
pub fn hhmm(secs: i64) -> String {
    let t = Utc::from_unix(secs);
    format!("{:02}:{:02}", t.hour, t.minute)
}

/// "14:02:11".
pub fn hhmmss(secs: i64) -> String {
    format!("{}:{:02}", hhmm(secs), secs.rem_euclid(60))
}

/// "2024-02-29 13:52".
pub fn date_hhmm(secs: i64) -> String {
    let t = Utc::from_unix(secs);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute)
}

/// "2024-02-29 13:52 UTC": the one way any screen shows a moment.
pub fn utc_text(secs: i64) -> String {
    format!("{} UTC", date_hhmm(secs))
}

/// A length of time in words: "6 s", "4 min 12 s", "1 h 03 min". The units read the same in French. A negative one is
/// none.
pub fn duration(secs: i64) -> String {
    let secs = secs.max(0);
    match (secs / 3_600, secs % 3_600 / 60, secs % 60) {
        (0, 0, s) => format!("{s} s"),
        (0, m, s) => format!("{m} min {s:02} s"),
        (h, m, _) => format!("{h} h {m:02} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_is_shown_with_its_date_and_the_word_utc() {
        assert_eq!(utc_text(1_709_214_720), "2024-02-29 13:52 UTC");
        assert_eq!(utc_text(0), "1970-01-01 00:00 UTC");
    }

    #[test]
    fn a_time_of_day_to_the_second() {
        assert_eq!(hhmmss(1_709_215_331), "14:02:11");
        assert_eq!(hhmmss(0), "00:00:00");
        assert_eq!(hhmmss(-1), "23:59:59");
    }

    #[test]
    fn durations_read_as_words() {
        for (secs, text) in [
            (6, "6 s"),
            (252, "4 min 12 s"),
            (3780, "1 h 03 min"),
            (0, "0 s"),
            (59, "59 s"),
            (60, "1 min 00 s"),
            (63, "1 min 03 s"),
            (3_599, "59 min 59 s"),
            (3_600, "1 h 00 min"),
            (90_000, "25 h 00 min"),
            (-5, "0 s"),
        ] {
            assert_eq!(duration(secs), text, "{secs}");
        }
    }

    #[test]
    fn leap_day_midnight_and_the_epoch() {
        assert_eq!(date_hhmm(1_709_214_720), "2024-02-29 13:52");
        assert_eq!(date_hhmm(951_782_400), "2000-02-29 00:00");
        assert_eq!(date_hhmm(0), "1970-01-01 00:00");
        assert_eq!(hhmm(0), "00:00");
        assert_eq!(hhmm(86_400), "00:00");
        assert_eq!(hhmm(86_399), "23:59");
    }

    #[test]
    fn a_century_year_that_is_not_a_leap_year_has_no_29_february() {
        assert_eq!(date_hhmm(4_107_542_340), "2100-02-28 23:59");
        assert_eq!(date_hhmm(4_107_542_400), "2100-03-01 00:00");
    }

    #[test]
    fn negative_timestamps_count_back_from_the_epoch() {
        assert_eq!(date_hhmm(-1), "1969-12-31 23:59");
        assert_eq!(date_hhmm(-86_400), "1969-12-31 00:00");
        assert_eq!(hhmm(-3_600), "23:00");
        assert_eq!(Utc::from_unix(-1).minute, 59);
    }

    #[test]
    fn seconds_are_dropped_not_rounded() {
        assert_eq!(hhmm(59), "00:00");
        assert_eq!(hhmm(60), "00:01");
    }
}
