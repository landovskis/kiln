//! Browser-local times from Unix seconds, and lengths of time.

use chrono::{DateTime, FixedOffset};

/// JavaScript reports minutes west of UTC for the supplied instant, including daylight saving.
#[cfg(target_arch = "wasm32")]
fn minutes_west(secs: i64) -> i32 {
    js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(secs as f64 * 1000.0)).get_timezone_offset() as i32
}

// Native rendering is for tests and has no browser timezone.
#[cfg(not(target_arch = "wasm32"))]
fn minutes_west(_: i64) -> i32 {
    0
}

fn format_at(secs: i64, format: &str, west: i32) -> String {
    let Some(time) = DateTime::from_timestamp(secs, 0) else { return secs.to_string() };
    let Some(zone) = FixedOffset::west_opt(west * 60) else { return secs.to_string() };
    time.with_timezone(&zone).format(format).to_string()
}

fn formatted(secs: i64, format: &str) -> String {
    format_at(secs, format, minutes_west(secs))
}

/// HTML datetime values describe the original instant independently of the visible label.
pub fn machine_time(secs: i64) -> String {
    format_at(secs, "%Y-%m-%dT%H:%M:%SZ", 0)
}

/// "13:52".
pub fn hhmm(secs: i64) -> String {
    formatted(secs, "%H:%M")
}

/// "14:02:11".
pub fn hhmmss(secs: i64) -> String {
    formatted(secs, "%H:%M:%S")
}

/// Calendar date and time in the browser's timezone.
pub fn date_hhmm(secs: i64) -> String {
    formatted(secs, "%Y-%m-%d %H:%M")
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
    fn local_offsets_can_cross_midnight_and_include_partial_hours() {
        assert_eq!(format_at(0, "%Y-%m-%d %H:%M", 300), "1969-12-31 19:00");
        assert_eq!(format_at(0, "%H:%M:%S", -345), "05:45:00");
        assert_eq!(machine_time(1), "1970-01-01T00:00:01Z");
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
    }

    #[test]
    fn seconds_are_dropped_not_rounded() {
        assert_eq!(hhmm(59), "00:00");
        assert_eq!(hhmm(60), "00:01");
    }
}
