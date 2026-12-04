//! Download only at set times: a daily window on chosen days of the week (night-time
//! data offers, or keeping the line free in the day).
//!
//! Outside the window, waiting downloads stay queued and running ones go back to the
//! queue (they resume from their journal when it opens). Finished torrents keep sharing.

use chrono::{Datelike, Days, NaiveDateTime, NaiveTime, Timelike, Weekday};
use serde::{Deserialize, Serialize};

const DAY_MINUTES: u16 = 24 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub on: bool,
    /// Days the window starts on: bit 0 Monday … bit 6 Sunday.
    pub days: u8,
    /// Minutes after midnight. `start == stop` means the whole day; `stop < start`
    /// runs past midnight into the next day.
    pub start: u16,
    pub stop: u16,
}

impl Default for Schedule {
    /// Off; when turned on, every night from midnight to 6:00.
    fn default() -> Self {
        Self { on: false, days: 0x7f, start: 0, stop: 6 * 60 }
    }
}

impl Schedule {
    pub fn check(self) -> Result<Self, String> {
        if self.start >= DAY_MINUTES || self.stop >= DAY_MINUTES {
            return Err("A time must be between 00:00 and 23:59".into());
        }
        if self.on && self.days & 0x7f == 0 {
            return Err("Pick at least one day".into());
        }
        Ok(Self { days: self.days & 0x7f, ..self })
    }

    fn day_on(self, d: Weekday) -> bool {
        self.days & (1 << d.num_days_from_monday()) != 0
    }

    /// Downloads may run at `now`.
    pub fn open(self, now: NaiveDateTime) -> bool {
        if !self.on {
            return true;
        }
        let t = (now.hour() * 60 + now.minute()) as u16;
        let today = now.weekday();
        if self.start == self.stop {
            self.day_on(today)
        } else if self.start < self.stop {
            self.day_on(today) && (self.start..self.stop).contains(&t)
        } else {
            (self.day_on(today) && t >= self.start) || (self.day_on(today.pred()) && t < self.stop)
        }
    }

    /// When the window next opens, if it is closed at `now`.
    pub fn next_open(self, now: NaiveDateTime) -> Option<NaiveDateTime> {
        if self.open(now) {
            return None;
        }
        let at = NaiveTime::from_hms_opt(u32::from(self.start / 60), u32::from(self.start % 60), 0)?;
        (0..8)
            .filter_map(|d| now.date().checked_add_days(Days::new(d)))
            .filter(|day| self.day_on(day.weekday()))
            .map(|day| day.and_time(at))
            .find(|&t| t > now)
    }

    /// "23:00" if `at` is today, else "Tue 23:00".
    pub fn when(now: NaiveDateTime, at: NaiveDateTime) -> String {
        if at.date() == now.date() { at.format("%H:%M").to_string() } else { at.format("%a %H:%M").to_string() }
    }
}

/// What dm does once the queue has nothing left to download. Once only: it goes back
/// to [`WhenDone::Nothing`] after it has happened, and isn't kept across restarts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WhenDone {
    #[default]
    Nothing,
    /// Quit dm (journals and the queue are saved first).
    Quit,
    /// Put the computer to sleep (after a minute's warning that can be cancelled).
    Sleep,
    /// Shut the computer down (after a minute's warning that can be cancelled; dm
    /// saves and quits first).
    #[serde(rename = "shutdown")]
    ShutDown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    /// 2026-12-07 is a Monday.
    fn at(day: u32, h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, day).unwrap().and_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn a_window_past_midnight_belongs_to_the_day_it_starts() {
        // Weekdays 23:00 to 06:00.
        let s = Schedule { on: true, days: 0b0001_1111, start: 23 * 60, stop: 6 * 60 };
        assert!(!s.open(at(7, 22, 59)));
        assert!(s.open(at(7, 23, 0)), "Monday night");
        assert!(s.open(at(8, 5, 59)), "...into Tuesday morning");
        assert!(!s.open(at(8, 6, 0)));
        assert!(s.open(at(12, 2, 0)), "Friday night runs into Saturday");
        assert!(!s.open(at(12, 23, 30)), "no window starts on Saturday");
        assert!(!s.open(at(14, 2, 0)), "or Sunday");
        assert_eq!(s.next_open(at(7, 12, 0)), Some(at(7, 23, 0)));
        assert_eq!(s.next_open(at(12, 23, 30)), Some(at(14, 23, 0)), "Saturday: next on Monday");
        assert_eq!(s.next_open(at(8, 1, 0)), None, "open now");
        assert_eq!(Schedule::when(at(7, 12, 0), at(7, 23, 0)), "23:00");
        assert_eq!(Schedule::when(at(12, 23, 30), at(14, 23, 0)), "Mon 23:00");
    }

    #[test]
    fn same_day_windows_and_whole_days() {
        let s = Schedule { on: true, days: 0x7f, start: 9 * 60, stop: 17 * 60 };
        assert!(!s.open(at(9, 8, 59)));
        assert!(s.open(at(9, 9, 0)));
        assert!(!s.open(at(9, 17, 0)));
        assert_eq!(s.next_open(at(9, 18, 0)), Some(at(10, 9, 0)));
        // Same start and stop: the whole of each chosen day (weekends here).
        let w = Schedule { on: true, days: 0b0110_0000, start: 0, stop: 0 };
        assert!(w.open(at(13, 15, 0)));
        assert!(!w.open(at(11, 15, 0)));
        assert_eq!(w.next_open(at(11, 15, 0)), Some(at(12, 0, 0)));
        // Off: always open.
        assert!(Schedule::default().open(at(9, 12, 0)));
        assert!(Schedule { start: 1440, ..s }.check().is_err());
        assert!(Schedule { days: 0, ..s }.check().is_err());
        assert!(Schedule { days: 0, on: false, ..s }.check().is_ok());
    }
}
