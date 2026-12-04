//! Data caps per network: at most so many bytes per day, per month, or until reset.
//!
//! A cap's [`Budget`] is shared by every download and torrent on its network. The engine
//! charges it as data arrives and drops the network from a download the moment it runs
//! out; torrents are charged each second (down and up) and move off or wait.

use chrono::{Datelike, Days, Months, NaiveDate};
use dm_core::Budget;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// dm counts the file data it receives. A carrier also counts protocol overhead (TCP/IP
/// and TLS headers, acknowledgements going up): on the phone here Windows' adapter
/// counter rose 5.8% more than dm's count (docs/development/plan.md section 13). So dm stops this far
/// into a cap.
pub const STOP_AT_PERCENT: u64 = 94;

/// How often a cap starts again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "every", rename_all = "lowercase")]
pub enum Period {
    /// Until the user resets it.
    Never,
    Day,
    /// Monthly, from this day of the month (1–28, so every month has it).
    Month { from_day: u8 },
}

impl Period {
    pub fn check(self) -> Result<Self, String> {
        match self {
            Period::Month { from_day } if !(1..=28).contains(&from_day) => {
                Err("A monthly cap starts on a day from 1 to 28".into())
            }
            p => Ok(p),
        }
    }

    /// When the period containing `today` began, or None for [`Period::Never`].
    fn start(self, today: NaiveDate) -> Option<NaiveDate> {
        match self {
            Period::Never => None,
            Period::Day => Some(today),
            Period::Month { from_day } => {
                let d = u32::from(from_day.clamp(1, 28));
                let this = today.with_day(d)?;
                Some(if today.day() >= d { this } else { this.checked_sub_months(Months::new(1))? })
            }
        }
    }

    /// Names the period containing `today`; when it changes, the count starts again.
    pub fn key(self, today: NaiveDate) -> String {
        self.start(today).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default()
    }

    /// The day the next period starts, if the cap resets by itself.
    pub fn next_reset(self, today: NaiveDate) -> Option<NaiveDate> {
        let start = self.start(today)?;
        match self {
            Period::Never => None,
            Period::Day => start.checked_add_days(Days::new(1)),
            Period::Month { .. } => start.checked_add_months(Months::new(1)),
        }
    }
}

/// Where dm stops for a cap of `limit` bytes.
pub fn stop_at(limit: u64) -> u64 {
    (u128::from(limit) * u128::from(STOP_AT_PERCENT) / 100) as u64
}

/// A network's cap, in use.
pub struct Cap {
    /// What the user set, in bytes.
    pub limit: u64,
    pub period: Period,
    /// The period the count is for (see [`Period::key`]).
    pub key: String,
    /// Limit `stop_at(limit)`, spent = data used this period.
    pub budget: Arc<Budget>,
    /// Less than this left counts as reached: downloads ask for whole chunks, and the
    /// engine sizes requests to end at the cap, so a part-chunk left is never used.
    pub floor: u64,
}

impl Cap {
    /// `floor`: the download chunk size (see [`Cap::floor`]).
    pub fn new(limit: u64, period: Period, key: String, used: u64, floor: u64) -> Self {
        Self { limit, period, key, budget: Arc::new(Budget::new(stop_at(limit), used)), floor: floor.max(1) }
    }

    pub fn reached(&self) -> bool {
        self.budget.left() < self.floor
    }

    /// Start counting again if a new period has begun. True if it had.
    pub fn roll(&mut self, today: NaiveDate) -> bool {
        let key = self.period.key(today);
        if key == self.key {
            return false;
        }
        self.key = key;
        self.budget.set_spent(0);
        true
    }

    pub fn saved(&self) -> SavedCap {
        SavedCap { limit: self.limit, period: self.period, key: self.key.clone(), used: self.budget.spent() }
    }

    pub fn view(&self, today: NaiveDate) -> CapView {
        CapView {
            limit: self.limit,
            period: self.period,
            used: self.budget.spent(),
            stop_at: self.budget.limit(),
            reached: self.reached(),
            resets: self.period.next_reset(today).map(|d| d.format("%Y-%m-%d").to_string()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedCap {
    pub limit: u64,
    pub period: Period,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub used: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct CapView {
    pub limit: u64,
    pub period: Period,
    /// Data used this period.
    pub used: u64,
    /// Where dm stops (a little short of `limit`, see [`STOP_AT_PERCENT`]).
    pub stop_at: u64,
    pub reached: bool,
    /// The day the count starts again (YYYY-MM-DD), if it does by itself.
    pub resets: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn periods_start_and_reset_on_the_right_days() {
        let m = Period::Month { from_day: 15 };
        assert_eq!(m.key(d(2026, 12, 3)), "2026-11-15");
        assert_eq!(m.key(d(2026, 12, 15)), "2026-12-15");
        assert_eq!(m.next_reset(d(2026, 12, 3)), Some(d(2026, 12, 15)));
        assert_eq!(m.next_reset(d(2026, 12, 20)), Some(d(2027, 1, 15)));
        // January, before the day: the period began in December of the year before.
        assert_eq!(m.key(d(2027, 1, 2)), "2026-12-15");
        assert_eq!(Period::Month { from_day: 1 }.key(d(2027, 3, 1)), "2027-03-01");
        assert_eq!(Period::Day.key(d(2026, 12, 3)), "2026-12-03");
        assert_eq!(Period::Day.next_reset(d(2026, 12, 31)), Some(d(2027, 1, 1)));
        assert_eq!(Period::Never.key(d(2026, 12, 3)), "");
        assert_eq!(Period::Never.next_reset(d(2026, 12, 3)), None);
        assert!(Period::Month { from_day: 29 }.check().is_err());
        assert!(Period::Month { from_day: 0 }.check().is_err());
    }

    #[test]
    fn a_new_period_starts_the_count_again() {
        let mut c = Cap::new(1000, Period::Day, Period::Day.key(d(2026, 12, 3)), 0, 1);
        assert_eq!(c.budget.limit(), 940, "dm stops 6% short of the cap");
        assert!(c.budget.spend(900), "room left after 900 of 940");
        assert!(!c.reached());
        assert!(!c.budget.spend(50), "950 passes the stop point");
        assert!(c.reached());
        assert!(!c.roll(d(2026, 12, 3)), "same day: nothing changes");
        assert!(c.roll(d(2026, 12, 4)));
        assert_eq!(c.budget.spent(), 0);
        assert!(!c.reached());
    }
}
