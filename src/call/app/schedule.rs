//! One weekly schedule model for every time-of-day rule in the PBX.
//!
//! Before this module the IVR business hours and the contact-center ACD
//! schedule each carried their own evaluator (weekday windows with a
//! three-letter day list on one side, a single daily window on the other),
//! with the same inclusive-boundary semantics written twice. Both now build
//! a [`Schedule`] and ask it one question: *is this instant inside a
//! window?* The consumers keep the rules that are theirs — which dates
//! count as holidays, what to do when closed, and whether "no windows at
//! all" means always open or always closed.
//!
//! ## Semantics (the two legacy evaluators, written once)
//!
//! - A window is **inclusive on both ends**: `09:00`–`18:00` contains the
//!   `18:00:00` instant itself and nothing after it (`18:00:01` is outside),
//!  as both legacy evaluators compared `HH:MM` values.
//! - A window whose `end` is before its `start` **wraps midnight**
//!   (`22:00`–`06:00`): the part after midnight belongs to the weekday
//!   *after* the listed day(s). (The ACD night window already relied on this
//!   reading; the IVR never produced such a window.)
//! - A window is **open on the listed weekdays only**; a window with no
//!   weekdays listed matches no day (the IVR's `days` list is mandatory, so
//!   an empty list there was already "never").
//! - Time strings that do not parse as `HH:MM` make the window **never
//!   match**, and an unparsable timezone falls back to UTC — both legacy
//!   evaluators skipped bad entries rather than failing the call.
//! - Day names are the IVR's three-letter lowercase forms (`mon` … `sun`),
//!   matched case-insensitively; full English names are accepted too.
//!
//! Times are compared in the schedule's own timezone; callers either pass an
//! instant already expressed there ([`Schedule::contains`]) or a UTC instant
//! ([`Schedule::contains_utc`]). Nothing here reads the system clock, so
//! every decision is reproducible in tests.

use chrono::{DateTime, Datelike, Duration, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use std::str::FromStr;

/// `HH:MM` (seconds optional). `None` for anything else.
pub fn parse_hhmm(value: &str) -> Option<NaiveTime> {
    let value = value.trim();
    NaiveTime::parse_from_str(value, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(value, "%H:%M:%S"))
        .ok()
}

/// The three-letter day name the IVR schedule format uses.
pub fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "mon",
        Weekday::Tue => "tue",
        Weekday::Wed => "wed",
        Weekday::Thu => "thu",
        Weekday::Fri => "fri",
        Weekday::Sat => "sat",
        Weekday::Sun => "sun",
    }
}

/// Parse one day name (`mon` / `Monday` / `MON` …). `None` for anything else.
pub fn parse_weekday(value: &str) -> Option<Weekday> {
    const DAYS: [(&str, &str, Weekday); 7] = [
        ("mon", "monday", Weekday::Mon),
        ("tue", "tuesday", Weekday::Tue),
        ("wed", "wednesday", Weekday::Wed),
        ("thu", "thursday", Weekday::Thu),
        ("fri", "friday", Weekday::Fri),
        ("sat", "saturday", Weekday::Sat),
        ("sun", "sunday", Weekday::Sun),
    ];
    let value = value.trim();
    DAYS.iter().find_map(|(short, full, day)| {
        (value.eq_ignore_ascii_case(short) || value.eq_ignore_ascii_case(full))
            .then_some(*day)
    })
}

/// One weekly window: the weekdays it covers and the time range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeeklyWindow {
    pub days: Vec<Weekday>,
    pub start: NaiveTime,
    pub end: NaiveTime,
}

impl WeeklyWindow {
    /// `true` when `end` is before `start`: the window crosses midnight.
    pub fn wraps_midnight(&self) -> bool {
        self.end < self.start
    }

    /// Whether `time` on `day` falls inside this window.
    pub fn contains(&self, day: Weekday, time: NaiveTime) -> bool {
        let listed = |day: Weekday| self.days.contains(&day);
        if self.wraps_midnight() {
            // Before midnight: today must be listed and the time past the
            // start. After midnight: yesterday must be listed and the time
            // not past the end.
            (listed(day) && time >= self.start)
                || (listed(day.pred()) && time <= self.end)
        } else {
            listed(day) && time >= self.start && time <= self.end
        }
    }
}

/// A weekly schedule evaluated in one timezone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schedule {
    pub timezone: Tz,
    pub windows: Vec<WeeklyWindow>,
}

/// A window definition that failed to parse, kept so callers can log it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowError {
    pub days: Vec<String>,
    pub start: String,
    pub end: String,
    pub reason: &'static str,
}

/// A window as written in configuration: day names and `HH:MM` strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowSpec<'a> {
    pub days: &'a [String],
    pub start: &'a str,
    pub end: &'a str,
}

impl Schedule {
    /// An empty schedule in `timezone` (UTC when the name does not parse).
    pub fn in_timezone(timezone: &str) -> (Self, bool) {
        match Tz::from_str(timezone.trim()) {
            Ok(timezone) => (
                Self {
                    timezone,
                    windows: Vec::new(),
                },
                true,
            ),
            Err(_) => (Self::default(), false),
        }
    }

    /// Add a window from its configured form. Unparsable days are dropped,
    /// and an unparsable time makes the whole window a no-op (returned as a
    /// [`WindowError`] for the caller to log) — the legacy evaluators
    /// skipped such entries instead of failing the call.
    pub fn push_window(&mut self, spec: WindowSpec<'_>) -> Result<(), WindowError> {
        let days: Vec<Weekday> = spec.days.iter().filter_map(|d| parse_weekday(d)).collect();
        let start = parse_hhmm(spec.start);
        let end = parse_hhmm(spec.end);
        match (start, end) {
            (Some(start), Some(end)) => {
                self.windows.push(WeeklyWindow { days, start, end });
                Ok(())
            }
            (None, _) => Err(WindowError {
                days: spec.days.to_vec(),
                start: spec.start.to_string(),
                end: spec.end.to_string(),
                reason: "start is not HH:MM",
            }),
            (_, None) => Err(WindowError {
                days: spec.days.to_vec(),
                start: spec.start.to_string(),
                end: spec.end.to_string(),
                reason: "end is not HH:MM",
            }),
        }
    }

    /// `true` when `now` (already expressed in the schedule's timezone)
    /// falls inside any window. No windows → never.
    pub fn contains(&self, now: DateTime<Tz>) -> bool {
        let day = now.weekday();
        let time = now.time();
        self.windows.iter().any(|window| window.contains(day, time))
    }

    /// [`Self::contains`] for a UTC instant.
    pub fn contains_utc(&self, now: DateTime<Utc>) -> bool {
        self.contains(now.with_timezone(&self.timezone))
    }

    /// The first instant strictly after `now` (in the schedule's timezone)
    /// at which the open/closed state flips. `None` when no window ever
    /// opens. Bounded by eight days so callers cannot loop forever.
    ///
    /// The `end` instant itself is inside, so a window is reported as
    /// closing one second after its `end`.
    pub fn next_change(&self, now: DateTime<Tz>) -> Option<DateTime<Tz>> {
        if self.windows.is_empty() {
            return None;
        }
        let open_now = self.contains(now);
        let horizon = now + Duration::days(8);
        let mut candidates: Vec<DateTime<Tz>> = Vec::new();
        // Every window boundary on each of the next eight days is a
        // candidate; the state can only flip at one of them.
        for offset in 0..8 {
            let day = now.date_naive() + Duration::days(offset);
            for window in &self.windows {
                let close = window.end + Duration::seconds(1);
                for edge in [window.start, close] {
                    if let Some(at) = self
                        .timezone
                        .from_local_datetime(&day.and_time(edge))
                        .earliest()
                        && at > now
                        && at < horizon
                    {
                        candidates.push(at);
                    }
                }
            }
        }
        candidates.sort();
        candidates
            .into_iter()
            .find(|at| self.contains(*at) != open_now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn schedule(tz: &str, windows: &[(&[&str], &str, &str)]) -> Schedule {
        let (mut schedule, ok) = Schedule::in_timezone(tz);
        assert!(ok, "timezone {tz} must parse");
        for (days, start, end) in windows {
            let owned: Vec<String> = days.iter().map(|d| d.to_string()).collect();
            schedule
                .push_window(WindowSpec {
                    days: &owned,
                    start,
                    end,
                })
                .expect("window parses");
        }
        schedule
    }

    fn at(tz: Tz, y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Tz> {
        // Test instants are never DST-ambiguous.
        tz.with_ymd_and_hms(y, mo, d, h, mi, s).single().unwrap()
    }

    #[test]
    fn window_is_inclusive_on_both_ends_and_limited_to_listed_days() {
        // 2030-06-17 is a Monday.
        let s = schedule("Asia/Shanghai", &[(&["mon", "fri"], "09:00", "18:00")]);
        let sh = chrono_tz::Asia::Shanghai;
        assert!(s.contains(at(sh, 2030, 6, 17, 9, 0, 0)), "start inclusive");
        assert!(s.contains(at(sh, 2030, 6, 17, 18, 0, 0)), "the end instant itself is inside");
        assert!(!s.contains(at(sh, 2030, 6, 17, 8, 59, 59)));
        assert!(!s.contains(at(sh, 2030, 6, 17, 18, 0, 1)), "one second past the end is outside");
        assert!(s.contains(at(sh, 2030, 6, 21, 12, 0, 0)), "Friday open");
        assert!(!s.contains(at(sh, 2030, 6, 19, 12, 0, 0)), "Wednesday not listed");
    }

    #[test]
    fn day_names_are_case_insensitive_and_full_names_accepted() {
        let s = schedule("UTC", &[(&["MON", "Sunday"], "00:00", "23:59")]);
        // 2030-06-17 Monday, 2030-06-23 Sunday, 2030-06-18 Tuesday.
        assert!(s.contains(at(chrono_tz::UTC, 2030, 6, 17, 12, 0, 0)));
        assert!(s.contains(at(chrono_tz::UTC, 2030, 6, 23, 12, 0, 0)));
        assert!(!s.contains(at(chrono_tz::UTC, 2030, 6, 18, 12, 0, 0)));
        assert_eq!(parse_weekday("thursday"), Some(Weekday::Thu));
        assert_eq!(parse_weekday("funday"), None);
        assert_eq!(weekday_name(Weekday::Sun), "sun");
    }

    #[test]
    fn wrap_around_window_belongs_to_the_listed_day_before_midnight() {
        let s = schedule("UTC", &[(&["fri"], "22:00", "06:00")]);
        let utc = chrono_tz::UTC;
        // Friday 22:00 – Saturday 06:00.
        assert!(s.contains(at(utc, 2030, 6, 21, 23, 30, 0)), "Friday night");
        assert!(s.contains(at(utc, 2030, 6, 22, 5, 59, 0)), "Saturday early");
        assert!(!s.contains(at(utc, 2030, 6, 22, 6, 0, 1)), "after the end");
        assert!(!s.contains(at(utc, 2030, 6, 21, 21, 59, 0)), "before the start");
        // Thursday night is not Friday's window.
        assert!(!s.contains(at(utc, 2030, 6, 20, 23, 30, 0)));
    }

    #[test]
    fn bad_entries_are_skipped_and_reported_not_fatal() {
        let (mut s, ok) = Schedule::in_timezone("Mars/Olympus");
        assert!(!ok, "unparsable timezone falls back to UTC");
        assert_eq!(s.timezone, chrono_tz::UTC);
        let days = vec!["mon".to_string()];
        assert!(s.push_window(WindowSpec { days: &days, start: "9am", end: "18:00" }).is_err());
        assert!(s.push_window(WindowSpec { days: &days, start: "09:00", end: "6pm" }).is_err());
        assert!(s.windows.is_empty(), "a window with a bad time never matches");
        // A window whose days are all unknown matches no day but is kept.
        s.push_window(WindowSpec { days: &["funday".to_string()], start: "09:00", end: "10:00" })
            .unwrap();
        assert!(!s.contains(at(chrono_tz::UTC, 2030, 6, 17, 9, 30, 0)));
        assert!(parse_hhmm(" 09:05 ") == Some(NaiveTime::from_hms_opt(9, 5, 0).unwrap()));
        assert!(parse_hhmm("09:05:30") == Some(NaiveTime::from_hms_opt(9, 5, 30).unwrap()));
    }

    #[test]
    fn no_windows_means_never_and_next_change_is_bounded() {
        let s = schedule("UTC", &[]);
        assert!(!s.contains(at(chrono_tz::UTC, 2030, 6, 17, 12, 0, 0)));
        assert!(s.next_change(at(chrono_tz::UTC, 2030, 6, 17, 12, 0, 0)).is_none());

        let s = schedule("UTC", &[(&["mon"], "09:00", "17:00")]);
        let utc = chrono_tz::UTC;
        // Closed on Sunday 2030-06-16 at noon → opens Monday 09:00.
        assert_eq!(
            s.next_change(at(utc, 2030, 6, 16, 12, 0, 0)),
            Some(at(utc, 2030, 6, 17, 9, 0, 0))
        );
        // Open on Monday at noon → closes one second after `end` (the
        // 17:00:00 instant itself is still inside).
        assert_eq!(
            s.next_change(at(utc, 2030, 6, 17, 12, 0, 0)),
            Some(at(utc, 2030, 6, 17, 17, 0, 1))
        );
        // At the end instant: still inside, same flip.
        assert_eq!(
            s.next_change(at(utc, 2030, 6, 17, 17, 0, 0)),
            Some(at(utc, 2030, 6, 17, 17, 0, 1))
        );
        // One second past the end: closed, next flip is Tuesday's... no —
        // Monday-only window, so the next open is the following Monday.
        assert_eq!(
            s.next_change(at(utc, 2030, 6, 17, 17, 0, 1)),
            Some(at(utc, 2030, 6, 24, 9, 0, 0))
        );
    }

    #[test]
    fn next_change_across_a_wrap_around_window() {
        let s = schedule("UTC", &[(&["fri"], "22:00", "06:00")]);
        let utc = chrono_tz::UTC;
        // Friday 10:00 (closed) → opens Friday 22:00.
        assert_eq!(
            s.next_change(at(utc, 2030, 6, 21, 10, 0, 0)),
            Some(at(utc, 2030, 6, 21, 22, 0, 0))
        );
        // Friday 23:00 (open) → closes Saturday one second after 06:00.
        assert_eq!(
            s.next_change(at(utc, 2030, 6, 21, 23, 0, 0)),
            Some(at(utc, 2030, 6, 22, 6, 0, 1))
        );
    }

    #[test]
    fn contains_utc_converts_into_the_schedule_timezone() {
        let s = schedule("Asia/Shanghai", &[(&["mon"], "09:00", "18:00")]);
        // 2030-06-17 01:30 UTC = 09:30 Shanghai (Monday) → open.
        let utc = Utc.with_ymd_and_hms(2030, 6, 17, 1, 30, 0).unwrap();
        assert!(s.contains_utc(utc));
        // 2030-06-17 10:30 UTC = 18:30 Shanghai → closed.
        let utc = Utc.with_ymd_and_hms(2030, 6, 17, 10, 30, 0).unwrap();
        assert!(!s.contains_utc(utc));
    }
}
