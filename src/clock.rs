//! The time of day, once it is certain.
//!
//! The Pi has no clock of its own that runs without power. After a start its time is wrong until
//! it has been set over the network, and a wrong time is never shown.

use std::{
    mem::MaybeUninit,
    path::Path,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// systemd makes this file when it has set the time. It is gone after a restart of the device.
const SYNCED: &str = "/run/systemd/timesync/synchronized";
/// The time can jump when it is set, so it is looked at more often than it changes.
const LOOK: Duration = Duration::from_secs(5);

/// `show` is told the time whenever its text changes.
pub fn start(show: impl Fn(String) + Send + 'static) {
    thread::spawn(move || {
        let mut clock = Clock::default();
        loop {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let synced = || cfg!(not(target_os = "linux")) || Path::new(SYNCED).exists();
            if let Some(text) = clock.tick(now, synced, local) {
                show(text);
            }
            thread::sleep(pause(now));
        }
    });
}

#[derive(Default)]
struct Clock {
    synced: bool,
    shown: String,
}

impl Clock {
    /// Returns what to show if that is something new. `local` gives the hour and the minute.
    fn tick(
        &mut self,
        now: Duration,
        synced: impl Fn() -> bool,
        local: impl Fn(Duration) -> Option<(u32, u32)>,
    ) -> Option<String> {
        // The clock goes on well enough without the network, so once is enough.
        self.synced = self.synced || synced();
        if !self.synced {
            return None;
        }
        let text = local(now).map_or_else(String::new, |(hour, minute)| text(hour, minute));
        if text == self.shown {
            return None;
        }
        self.shown.clone_from(&text);
        Some(text)
    }
}

/// Until just after the next full minute, but never for long.
fn pause(now: Duration) -> Duration {
    let into = Duration::new(now.as_secs() % 60, now.subsec_nanos());
    (Duration::from_secs(60) - into).min(LOOK) + Duration::from_millis(5)
}

fn text(hour: u32, minute: u32) -> String {
    let half = if hour < 12 { "AM" } else { "PM" };
    let hour = match hour % 12 {
        0 => 12,
        hour => hour,
    };
    format!("{hour}:{minute:02} {half}")
}

/// Hour and minute in the time zone that the device is set to, with daylight saving.
fn local(now: Duration) -> Option<(u32, u32)> {
    let time = libc::time_t::try_from(now.as_secs()).ok()?;
    let mut calendar = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid during the call, and the calendar is only read if the call
    // has filled it in. Nothing in this app changes the environment, which `tzset` reads.
    let calendar = unsafe {
        // Without this, a time zone that is set later would only count after a restart.
        libc::tzset();
        if libc::localtime_r(&time, calendar.as_mut_ptr()).is_null() {
            return None;
        }
        calendar.assume_init()
    };
    Some((
        calendar.tm_hour.try_into().ok()?,
        calendar.tm_min.try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A day without a time zone.
    fn plain(now: Duration) -> Option<(u32, u32)> {
        let minutes = now.as_secs() / 60 % (24 * 60);
        Some(((minutes / 60) as u32, (minutes % 60) as u32))
    }

    fn at(hour: u64, minute: u64, second: u64) -> Duration {
        Duration::from_secs((hour * 60 + minute) * 60 + second)
    }

    #[test]
    fn a_time_is_only_shown_once_it_is_certain() {
        let mut clock = Clock::default();
        assert_eq!(clock.tick(at(3, 0, 0), || false, plain), None);
        // It jumps when it is set.
        let now = Duration::from_secs(20_000 * 24 * 3600) + at(19, 5, 58);
        assert_eq!(clock.tick(now, || true, plain).unwrap(), "7:05 PM");
        // It stays without the network.
        let later = now + Duration::from_secs(1);
        assert_eq!(clock.tick(later, || false, plain), None);
        let later = now + Duration::from_secs(2);
        assert_eq!(clock.tick(later, || false, plain).unwrap(), "7:06 PM");
        // A jump backwards counts too.
        let earlier = now - Duration::from_secs(3600);
        assert_eq!(clock.tick(earlier, || false, plain).unwrap(), "6:05 PM");
    }

    #[test]
    fn it_looks_again_right_after_a_full_minute_and_never_much_later() {
        for (second, longest) in [(0, 5), (30, 5), (56, 4), (59, 1)] {
            let now = at(1, 2, second);
            let pause = pause(now);
            assert!(pause > Duration::from_secs(longest), "{second}");
            assert!(
                pause < Duration::from_millis(longest * 1000 + 50),
                "{second}"
            );
        }
        let almost = at(1, 3, 0) - Duration::from_millis(1);
        assert!(plain(almost + pause(almost)) == Some((1, 3)));
        assert!(pause(almost) < Duration::from_millis(50));
    }

    #[test]
    fn hours_are_counted_from_twelve() {
        for (hour, minute, expected) in [
            (0, 0, "12:00 AM"),
            (1, 9, "1:09 AM"),
            (11, 59, "11:59 AM"),
            (12, 0, "12:00 PM"),
            (13, 30, "1:30 PM"),
            (23, 59, "11:59 PM"),
        ] {
            assert_eq!(text(hour, minute), expected);
        }
    }

    /// The zone comes from the environment here, so the check runs in a process of its own.
    #[test]
    fn daylight_saving_counts() {
        const NAME: &str = "PI_MUSIC_TEST_TIME";
        let times = [
            // 2026-01-15 and 2026-07-15, both at 20:00 in Greenwich.
            ("America/Los_Angeles", 1_768_507_200, "12:0"),
            ("America/Los_Angeles", 1_784_145_600, "13:0"),
            ("Asia/Kolkata", 1_784_145_600, "1:30"),
        ];
        if let Ok(time) = std::env::var(NAME) {
            let (hour, minute) = local(Duration::from_secs(time.parse().unwrap())).unwrap();
            println!("local {hour}:{minute} end");
            return;
        }
        for (zone, time, expected) in times {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "clock::tests::daylight_saving_counts",
                    "--nocapture",
                ])
                .env("TZ", zone)
                .env(NAME, time.to_string())
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                output.contains(&format!("local {expected} end")),
                "{zone}: {output}"
            );
        }
    }
}
