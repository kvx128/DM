//! Slow mode: a second set of speed limits (web downloads together, torrents each way),
//! turned on by hand or at set times. While it is on, its limits stand in for the usual
//! ones (an empty one is no limit). A download's own limit still holds.
//!
//! With set times, slow mode turns on when the window opens and off when it closes;
//! turned on or off by hand in between, it stays so until the next of those.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowLimits {
    /// Web downloads together, bytes/s.
    pub web: Option<u32>,
    /// Torrents together, bytes/s.
    pub down: Option<u32>,
    pub up: Option<u32>,
}

impl Default for SlowLimits {
    fn default() -> Self {
        SlowLimits { web: Some(512 * 1024), down: Some(512 * 1024), up: Some(128 * 1024) }
    }
}

impl SlowLimits {
    fn check(self) -> Result<Self, String> {
        check_limit(self.web)?;
        SpeedLimits { down: self.down, up: self.up }.check()?;
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SavedSlow {
    #[serde(default)]
    pub(super) on: bool,
    #[serde(default)]
    pub(super) limits: SlowLimits,
    /// Its window, when `schedule.on`.
    #[serde(default)]
    pub(super) schedule: Schedule,
}

impl SavedSlow {
    pub(super) fn checked(self) -> Self {
        SavedSlow {
            on: self.on,
            limits: self.limits.check().unwrap_or_default(),
            schedule: self.schedule.check().unwrap_or_default(),
        }
    }

    /// Inside its window now (never, without set times).
    pub(super) fn in_window(&self, now: NaiveDateTime) -> bool {
        self.schedule.on && self.schedule.open(now)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SlowView {
    pub on: bool,
    pub limits: SlowLimits,
    pub schedule: Schedule,
    /// When the set times next turn it on or off: "07:00", "Tue 23:00".
    pub next: Option<String>,
}

impl Manager {
    pub(super) fn slow_view(&self, g: &Inner, now: NaiveDateTime) -> SlowView {
        let s = &g.slow;
        let next = s.schedule.on.then(|| next_edge(s.schedule, now)).flatten().map(|t| Schedule::when(now, t));
        SlowView { on: s.on, limits: s.limits, schedule: s.schedule, next }
    }

    /// The web limit in force (0: none).
    pub(super) fn web_rate(g: &Inner) -> u64 {
        if g.slow.on { g.slow.limits.web } else { g.web_limit }.unwrap_or(0).into()
    }

    /// The torrents' limits in force.
    pub(super) fn torrent_rate(g: &Inner) -> SpeedLimits {
        if g.slow.on { SpeedLimits { down: g.slow.limits.down, up: g.slow.limits.up } } else { g.torrent_limits }
    }

    /// Put the limits in force to work: web downloads at once, torrents as soon as the
    /// session is free.
    pub(super) fn apply_limits(&self) {
        self.web_limiter.set_rate(Self::web_rate(&self.lock()));
        let me = self.me.clone();
        self.rt.spawn(async move {
            let Some(m) = me.upgrade() else { return };
            if let Some((_, s)) = &*m.swarm.lock().await {
                // The newest setting, should two changes cross.
                Self::torrent_rate(&m.lock()).apply(s);
            }
        });
    }

    /// Slow mode on or off by hand (until the set times next switch it).
    pub fn set_slow(&self, on: bool) {
        let mut g = self.lock();
        if g.slow.on == on {
            return;
        }
        g.slow.on = on;
        self.save(&mut g);
        drop(g);
        self.apply_limits();
    }

    /// Slow mode's limits and its set times. Set times that hold now turn it on, and set
    /// times that don't, off.
    pub fn set_slow_settings(&self, limits: SlowLimits, schedule: Schedule) -> Result<(), String> {
        let limits = limits.check()?;
        let schedule = schedule.check()?;
        let now = self.now();
        let mut g = self.lock();
        let turned = schedule.on && schedule != g.slow.schedule;
        g.slow.limits = limits;
        g.slow.schedule = schedule;
        g.slow_in = g.slow.in_window(now);
        if turned {
            g.slow.on = g.slow_in;
        }
        self.save(&mut g);
        drop(g);
        self.apply_limits();
        Ok(())
    }

    /// The set times opened or closed: slow mode follows.
    pub(super) fn check_slow(&self) {
        let now = self.now();
        let mut g = self.lock();
        let inside = g.slow.in_window(now);
        if inside == g.slow_in {
            return;
        }
        g.slow_in = inside;
        if g.slow.on == inside {
            return;
        }
        g.slow.on = inside;
        self.save(&mut g);
        drop(g);
        self.apply_limits();
    }
}

/// When the window next opens or closes after `now`, within a week: at one of its
/// times, or at midnight (a whole day's window).
fn next_edge(s: Schedule, now: NaiveDateTime) -> Option<NaiveDateTime> {
    let inside = s.open(now);
    let times = [s.start, s.stop, 0].map(|m| chrono::NaiveTime::from_hms_opt(u32::from(m / 60), u32::from(m % 60), 0));
    (0..8)
        .filter_map(|d| now.date().checked_add_days(chrono::Days::new(d)))
        .flat_map(|day| {
            let mut ts: Vec<NaiveDateTime> = times.iter().flatten().map(|t| day.and_time(*t)).collect();
            ts.sort();
            ts
        })
        .filter(|&t| t > now)
        .find(|&t| s.open(t) != inside)
}
