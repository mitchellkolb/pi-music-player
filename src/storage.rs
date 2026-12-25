//! How full the card is that the songs are on.

use std::{
    ffi::CString,
    io,
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
    thread,
    time::{Duration, Instant},
};

/// Below this there may soon be no room for new songs.
pub const NEARLY_FULL: u64 = 5_000_000_000;

/// How long nobody hears of it again after pressing OK.
const REMIND: Duration = Duration::from_secs(24 * 60 * 60);

/// In bytes. Like the "Used" and "Avail" of `df`, these leave out what is kept back for the
/// system.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Space {
    pub used: u64,
    pub free: u64,
}

impl Space {
    pub fn is_nearly_full(self) -> bool {
        self.free < NEARLY_FULL
    }

    /// From 0 to 1.
    pub fn used_share(self) -> f32 {
        self.used as f32 / (self.used + self.free).max(1) as f32
    }
}

/// Decides when to say that there is no room for new songs.
///
/// Somebody who has read it can't do anything about it at once, so it comes back a day later.
/// It stays until it is read, however long nobody is there.
#[derive(Default)]
pub struct Reminder {
    full: bool,
    read: Option<Instant>,
}

impl Reminder {
    /// Whether to show it, now that this is known about the card.
    pub fn heard(&mut self, full: bool, now: Instant) -> bool {
        self.full = full;
        if !full {
            self.read = None;
        }
        full && self.read.is_none_or(|read| read + REMIND <= now)
    }

    pub fn read(&mut self, now: Instant) {
        self.read = Some(now);
    }

    /// Whether to look again, because it would be shown again now.
    pub fn is_due(&self, now: Instant) -> bool {
        self.full && self.read.is_some_and(|read| read + REMIND <= now)
    }
}

/// Asks for a new look. Returns at once.
#[derive(Clone)]
pub struct Storage(Sender<()>);

impl Storage {
    pub fn look(&self) {
        // The other end only stops when the whole app does.
        let _ = self.0.send(());
    }
}

/// Looks on a thread of its own, because a failing card can take long to answer. `show` gets
/// `None` if nobody can tell.
pub fn start(folder: PathBuf, show: impl Fn(Option<Space>) + Send + 'static) -> Storage {
    let (sender, requests) = mpsc::channel();
    thread::spawn(move || {
        while requests.recv().is_ok() {
            // One look answers everybody who has asked so far.
            while requests.try_recv().is_ok() {}
            let space = space(&folder)
                .inspect_err(|error| eprintln!("storage: {error}"))
                .ok();
            show(space);
        }
    });
    Storage(sender)
}

/// The system keeps these numbers ready, so this doesn't read any file.
pub fn space(folder: &Path) -> io::Result<Space> {
    let path = CString::new(folder.as_os_str().as_bytes())?;
    let mut about = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: both pointers are valid during the call, and the result is only read if the call
    // has filled it in.
    let about = unsafe {
        if libc::statvfs(path.as_ptr(), about.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        about.assume_init()
    };
    Ok(Space {
        used: bytes(about.f_blocks - about.f_bfree, about.f_frsize),
        free: bytes(about.f_bavail, about.f_frsize),
    })
}

/// The types of these numbers depend on the system.
fn bytes(blocks: impl Into<u64>, size: impl Into<u64>) -> u64 {
    blocks.into() * size.into()
}

/// In the units that are printed on cards, where 1 GB is 1,000 MB.
pub fn size(bytes: u64) -> String {
    let megabytes = (bytes as f64 / 1e6).round();
    if megabytes < 1000.0 {
        format!("{megabytes} MB")
    } else {
        format!("{:.1} GB", bytes as f64 / 1e9)
    }
}

/// Such as "1 song" and "2,345 songs".
pub fn songs(count: usize) -> String {
    let digits = count.to_string();
    let mut text = String::new();
    for (n, digit) in digits.chars().enumerate() {
        if n > 0 && (digits.len() - n).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text + if count == 1 { " song" } else { " songs" }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn a_full_card_is_mentioned_once_a_day_until_there_is_room() {
        let now = Instant::now();
        let mut reminder = Reminder::default();
        assert!(!reminder.heard(false, now));
        // It stays until somebody reads it.
        assert!(reminder.heard(true, now));
        assert!(reminder.heard(true, now + 3 * REMIND));
        reminder.read(now);
        assert!(!reminder.heard(true, now + REMIND / 2));
        assert!(!reminder.is_due(now + REMIND / 2));
        assert!(reminder.is_due(now + REMIND));
        assert!(reminder.heard(true, now + REMIND));
        reminder.read(now + REMIND);
        // With room again, the next time counts as new.
        assert!(!reminder.heard(false, now + 2 * REMIND));
        assert!(!reminder.is_due(now + 3 * REMIND));
        assert!(reminder.heard(true, now + 2 * REMIND));
    }

    #[test]
    fn numbers_are_easy_to_read() {
        let sizes = [0, 999_400_000, 999_600_000, 1_250_000_000, 63_900_000_000];
        let expected = ["0 MB", "999 MB", "1.0 GB", "1.2 GB", "63.9 GB"];
        assert_eq!(sizes.map(size), expected);
        let counts = [0, 1, 999, 1000, 1_234_567];
        let expected = [
            "0 songs",
            "1 song",
            "999 songs",
            "1,000 songs",
            "1,234,567 songs",
        ];
        assert_eq!(counts.map(songs), expected);
    }

    #[test]
    fn space_is_what_df_says() {
        let folder = std::env::temp_dir();
        // Something else may be writing meanwhile, so it gets a few attempts.
        let agrees = (0..5).any(|_| {
            let output = Command::new("df").arg("-Pk").arg(&folder).output().unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            let line = text.lines().last().unwrap();
            // The name of a disk can contain spaces, so the columns count from the first number.
            let numbers: Vec<u64> = line.split(' ').filter_map(|n| n.parse().ok()).collect();
            let found = space(&folder).unwrap();
            let near = |ours: u64, theirs: u64| ours.abs_diff(theirs * 1024) < 50_000_000;
            // On a Mac, `df` leaves out what the other volumes on the same disk use.
            let used = cfg!(target_os = "macos") || near(found.used, numbers[1]);
            used && near(found.free, numbers[2])
        });
        assert!(agrees);
        assert!(space(Path::new("/no/such/folder")).is_err());
    }

    #[test]
    fn the_warning_comes_before_the_card_is_full() {
        let space = |free| Space {
            used: 60_000_000_000 - free,
            free,
        };
        assert!(!space(6_000_000_000).is_nearly_full());
        assert!(space(4_900_000_000).is_nearly_full());
        assert!((space(15_000_000_000).used_share() - 0.75).abs() < 0.001);
        let nothing = Space { used: 0, free: 0 };
        assert_eq!(nothing.used_share(), 0.0);
    }
}
