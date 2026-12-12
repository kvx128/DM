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
/// counter rose 5.8% more than dm's count (docs/development/plan.md section 17). Where
/// the system has no counter for the network's adapter, dm can't see the overhead, so
/// it stops this far into a cap.
pub const STOP_AT_PERCENT: u64 = 94;

/// Where the adapter's counter is read (see [`Cap::meter`]), the overhead is counted
/// too, and dm stops this far into a cap: the rest covers what the counter shows up to
/// a second late and the carrier counting a little differently.
pub const STOP_AT_PERCENT_COUNTED: u64 = 98;

/// The overhead learnt is kept between these, in thousandths: an adapter that counted
/// less than dm, or something else using the network heavily at the time, shouldn't
/// set it.
pub const OVERHEAD_MAX: u32 = 300;

/// Seconds in which dm brought in less than this over the network don't teach the
/// overhead: too little to say.
const LEARN_FROM: u64 = 256 * 1024;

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

/// Where dm stops for a cap of `limit` bytes; `counted`: the overhead is counted too.
pub fn stop_at(limit: u64, counted: bool) -> u64 {
    let pc = if counted { STOP_AT_PERCENT_COUNTED } else { STOP_AT_PERCENT };
    (u128::from(limit) * u128::from(pc) / 100) as u64
}

/// The adapter's counter and the budget, when last metered.
#[derive(Clone, Copy, Debug)]
struct Mark {
    adapter: u64,
    spent: u64,
    data: u64,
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
    /// The network adapter's counter is being read (see [`Cap::meter`]).
    pub counted: bool,
    last: Option<Mark>,
}

impl Cap {
    /// `floor`: the download chunk size (see [`Cap::floor`]).
    pub fn new(limit: u64, period: Period, key: String, used: u64, floor: u64) -> Self {
        Self { limit, period, key, budget: Arc::new(Budget::new(stop_at(limit, false), used)), floor: floor.max(1), counted: false, last: None }
    }

    /// A new limit, in bytes.
    pub fn set_limit(&mut self, limit: u64) {
        self.limit = limit;
        self.budget.set_limit(stop_at(limit, self.counted));
    }

    pub fn reached(&self) -> bool {
        self.budget.room() < self.floor
    }

    /// Once a second, with the network adapter's counter (received plus sent), or None
    /// if the system has none for it. While dm brings data in over the network, what is
    /// spent is put right to what the adapter counted in that second (the carrier
    /// counts that: headers, acknowledgements, anything else on the network then), and
    /// the overhead it shows is learnt, so it is charged as data arrives until the next
    /// second. Seconds in which dm used the network for nothing aren't counted: what
    /// other programs do with it isn't dm's.
    pub fn meter(&mut self, adapter: Option<u64>) {
        let Some(adapter) = adapter else {
            if self.counted {
                self.counted = false;
                self.budget.set_limit(stop_at(self.limit, false));
            }
            self.last = None;
            return;
        };
        if !self.counted {
            self.counted = true;
            self.budget.set_limit(stop_at(self.limit, true));
        }
        let (spent, data) = (self.budget.spent(), self.budget.data());
        let mut now = Mark { adapter, spent, data };
        // A counter that went back (the adapter came back) or a count started again (a
        // new day): start from here.
        if let Some(m) = self.last.filter(|m| adapter >= m.adapter && spent >= m.spent && data >= m.data) {
            let (seen, got, charged) = (adapter - m.adapter, data - m.data, spent - m.spent);
            if got > 0 {
                let due = seen.max(got);
                let fix = due as i64 - charged as i64;
                self.budget.adjust(fix);
                now.spent = (spent as i64 + fix).max(0) as u64;
                if got >= LEARN_FROM {
                    let o = ((seen.saturating_sub(got) * 1000 + got / 2) / got).min(u64::from(OVERHEAD_MAX)) as u32;
                    let was = self.budget.overhead();
                    // The first measure as it is, then a running average.
                    self.budget.set_overhead(if was == 0 { o } else { (was * 3 + o) / 4 });
                }
            }
        }
        self.last = Some(now);
    }

    /// Start counting again if a new period has begun. True if it had.
    pub fn roll(&mut self, today: NaiveDate) -> bool {
        let key = self.period.key(today);
        if key == self.key {
            return false;
        }
        self.key = key;
        self.budget.set_spent(0);
        self.last = None;
        true
    }

    pub fn saved(&self) -> SavedCap {
        SavedCap { limit: self.limit, period: self.period, key: self.key.clone(), used: self.budget.spent(), overhead: self.budget.overhead() }
    }

    pub fn view(&self, today: NaiveDate) -> CapView {
        CapView {
            limit: self.limit,
            period: self.period,
            used: self.budget.spent(),
            stop_at: self.budget.limit(),
            stop_percent: if self.counted { STOP_AT_PERCENT_COUNTED } else { STOP_AT_PERCENT },
            counted: self.counted,
            overhead: self.budget.overhead(),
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
    /// The overhead learnt (see [`Cap::meter`]), in thousandths.
    #[serde(default)]
    pub overhead: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct CapView {
    pub limit: u64,
    pub period: Period,
    /// Data used this period.
    pub used: u64,
    /// Where dm stops (a little short of `limit`, see [`STOP_AT_PERCENT`]).
    pub stop_at: u64,
    /// `stop_at` as a percentage of `limit`.
    pub stop_percent: u64,
    /// The overhead is counted, from the network adapter's counter.
    pub counted: bool,
    /// The overhead learnt, in thousandths.
    pub overhead: u32,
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
        assert_eq!(c.budget.limit(), 940, "dm stops 6% short of the cap without a counter");
        assert!(c.budget.spend(900), "room left after 900 of 940");
        assert!(!c.reached());
        assert!(!c.budget.spend(50), "950 passes the stop point");
        assert!(c.reached());
        assert!(!c.roll(d(2026, 12, 3)), "same day: nothing changes");
        assert!(c.roll(d(2026, 12, 4)));
        assert_eq!(c.budget.spent(), 0);
        assert!(!c.reached());
    }

    const MIB: u64 = 1024 * 1024;

    fn cap() -> Cap {
        Cap::new(100 * MIB, Period::Never, String::new(), 0, 1)
    }

    #[test]
    fn with_the_adapters_counter_dm_counts_what_it_counts_and_stops_at_98_percent() {
        let mut c = cap();
        c.meter(Some(5_000));
        assert!(c.counted);
        assert_eq!(c.budget.limit(), 98 * MIB);
        // A second in which dm brought in 1 MiB and the adapter counted 6% more.
        c.budget.spend(MIB);
        c.meter(Some(5_000 + MIB * 106 / 100));
        assert_eq!(c.budget.spent(), MIB * 106 / 100, "spent is what the adapter counted");
        assert_eq!(c.budget.overhead(), 60, "and the overhead is learnt");
        // From now on each byte is charged with it as it arrives.
        c.budget.spend(MIB);
        assert_eq!(c.budget.spent(), MIB * 106 / 100 + MIB * 106 / 100);
        // The next second the adapter counted 4%: put right, the overhead averaged.
        c.meter(Some(5_000 + MIB * 106 / 100 + MIB * 104 / 100));
        assert_eq!(c.budget.spent(), MIB * 106 / 100 + MIB * 104 / 100);
        assert_eq!(c.budget.overhead(), (60 * 3 + 40) / 4);
        let v = c.view(NaiveDate::from_ymd_opt(2026, 12, 12).unwrap());
        assert!(v.counted);
        assert_eq!(v.stop_percent, 98);
    }

    #[test]
    fn what_others_do_with_the_network_while_dm_is_idle_isnt_counted() {
        let mut c = cap();
        c.meter(Some(0));
        c.meter(Some(50 * MIB));
        assert_eq!(c.budget.spent(), 0);
        // And the next second dm works, only that second counts.
        c.budget.spend(MIB);
        c.meter(Some(50 * MIB + MIB + 1000));
        assert_eq!(c.budget.spent(), MIB + 1000);
    }

    #[test]
    fn an_adapter_counting_less_than_dm_brought_doesnt_take_data_away() {
        let mut c = cap();
        c.meter(Some(0));
        c.budget.spend(MIB);
        c.meter(Some(MIB / 2));
        assert_eq!(c.budget.spent(), MIB);
        assert_eq!(c.budget.overhead(), 0);
    }

    #[test]
    fn a_counter_that_goes_back_or_a_new_period_starts_the_measure_again() {
        let mut c = cap();
        c.meter(Some(10 * MIB));
        c.budget.spend(MIB);
        // The adapter came back: its counter starts again from 0.
        c.meter(Some(1000));
        assert_eq!(c.budget.spent(), MIB, "nothing charged for that second");
        c.budget.spend(MIB);
        c.meter(Some(1000 + MIB + 500));
        assert_eq!(c.budget.spent(), 2 * MIB + 500);
        // A new day: the count is 0 again, and so is the measure.
        let mut c = Cap::new(100 * MIB, Period::Day, Period::Day.key(d(2026, 12, 3)), 0, 1);
        c.meter(Some(0));
        c.budget.spend(MIB);
        assert!(c.roll(d(2026, 12, 4)));
        c.meter(Some(20 * MIB));
        assert_eq!(c.budget.spent(), 0);
    }

    #[test]
    fn the_overhead_is_learnt_only_from_enough_data_and_within_bounds() {
        let mut c = cap();
        c.meter(Some(0));
        // 100 KiB with 50% more counted: put right, but too little to learn from.
        c.budget.spend(100 * 1024);
        c.meter(Some(150 * 1024));
        assert_eq!(c.budget.spent(), 150 * 1024);
        assert_eq!(c.budget.overhead(), 0);
        // Something else busy on the network at the same time: counted, but the
        // overhead learnt stops at 30%.
        c.budget.spend(MIB);
        c.meter(Some(150 * 1024 + 5 * MIB));
        assert_eq!(c.budget.overhead(), OVERHEAD_MAX);
        assert_eq!(c.saved().overhead, OVERHEAD_MAX);
    }

    #[test]
    fn without_a_counter_dm_stops_at_94_percent_again() {
        let mut c = cap();
        assert!(!c.counted);
        c.meter(Some(0));
        assert_eq!(c.budget.limit(), 98 * MIB);
        c.meter(None);
        assert!(!c.counted);
        assert_eq!(c.budget.limit(), stop_at(100 * MIB, false));
        c.set_limit(200 * MIB);
        assert_eq!(c.budget.limit(), stop_at(200 * MIB, false));
    }

    #[test]
    fn a_cap_is_reached_when_a_chunk_and_its_overhead_no_longer_fit() {
        let mut c = Cap::new(100 * MIB, Period::Never, String::new(), 0, MIB);
        c.meter(Some(0));
        c.budget.set_overhead(100);
        c.budget.set_spent(98 * MIB - MIB * 11 / 10 - 1);
        assert!(!c.reached(), "1 MiB and its 10% just fit");
        c.budget.set_spent(98 * MIB - MIB);
        assert!(c.reached(), "1 MiB left, but not with its overhead");
    }
}

