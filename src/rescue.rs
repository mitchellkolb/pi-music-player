//! Restarts the whole device when its sound system hangs.
//!
//! The sound chip of the Pi can stop answering for good. Everything that has to do with sound
//! then waits inside the system, and only a restart of the device helps. This is the last
//! resort, so it takes the sound system itself giving no answer for minutes. A speaker that is
//! missing or refuses to work is something else: there the sound system does answer.
//!
//! Restarting again and again would be worse than silence. Before it restarts, the device
//! writes down that it does. Until the music has been heard again, and 6 hours have been played,
//! it never does so again. The time isn't taken from the clock, which can be wrong after a power
//! cut, but counted while the player runs.

use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

/// How long the sound system has to be silent.
const PATIENCE: Duration = Duration::from_secs(5 * 60);
const BETWEEN_PROBES: Duration = Duration::from_secs(10);
/// Without a look for this long, nobody knows what happened in between.
const GAP: Duration = Duration::from_secs(60);
/// Whoever is using the screen isn't interrupted.
const UNTOUCHED: Duration = Duration::from_secs(2 * 60);
/// How long the screen says what is going to happen. A touch puts it off.
const NOTICE: Duration = Duration::from_secs(20);
/// Between two restarts.
const PAUSE: Duration = Duration::from_secs(6 * 60 * 60);
/// How often the time that has passed is written down, to spare the SD card.
const WRITE: Duration = Duration::from_secs(30 * 60);
/// Until the next attempt, if the device couldn't be restarted because something isn't saved.
const POSTPONED: Duration = Duration::from_secs(60 * 60);
/// If the player still runs then, the device doesn't restart.
const STOPPING: Duration = Duration::from_secs(60);

/// What the player says about its sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sound {
    /// Nothing should be heard now.
    Unneeded,
    /// There is no working output, although music should play.
    Missing,
    Works,
}

/// How the sound system reacts to a greeting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    /// Any reaction at all, even a refusal.
    Some,
    /// It is there, but it doesn't say anything.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    None,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Do {
    /// Say on the screen that the device restarts, or not any more.
    Announce(bool),
    /// Save everything, then restart.
    Restart,
}

/// What stands in the way of a restart.
#[derive(Clone, Copy, Debug, Default)]
struct Busy {
    updating: bool,
    unsaved: bool,
}

/// Decides whether to restart.
struct Watch {
    patience: Duration,
    sound: Sound,
    /// Since when there has been no answer, and when that was last seen.
    silent: Option<(Instant, Instant)>,
    touched: Option<Instant>,
    announced: Option<Instant>,
    postponed: Option<Instant>,
    /// One restart is all that this run of the player can ask for.
    done: bool,
}

impl Watch {
    fn new(patience: Duration) -> Self {
        Self {
            patience,
            sound: Sound::Unneeded,
            silent: None,
            touched: None,
            announced: None,
            postponed: None,
            done: false,
        }
    }

    fn sound(&mut self, sound: Sound) {
        self.sound = sound;
        if sound != Sound::Missing {
            self.silent = None;
        }
    }

    /// Whether it is worth asking the sound system.
    fn wants_answer(&self) -> bool {
        self.sound == Sound::Missing && !self.done
    }

    /// The sound system was greeted at `asked`, and this came back by `now`.
    fn answered(&mut self, answer: Answer, asked: Instant, now: Instant) {
        self.silent = match (answer, self.silent) {
            _ if self.sound != Sound::Missing => None,
            (Answer::Some, _) => None,
            (Answer::None, Some((since, last))) if asked <= last + GAP => Some((since, now)),
            (Answer::None, _) => Some((asked, now)),
        };
    }

    /// What became of the wish to restart: whether it was passed on to the system.
    fn restarted(&mut self, asked: bool, now: Instant) {
        self.done = asked;
        self.postponed = Some(now + POSTPONED);
    }

    /// `allowed` says whether the last restart is long enough ago.
    fn step(&mut self, busy: Busy, allowed: bool, now: Instant) -> Option<Do> {
        let silent = self
            .silent
            .is_some_and(|(since, last)| last.saturating_duration_since(since) >= self.patience);
        let touched = self.touched.is_some_and(|at| now < at + UNTOUCHED);
        let postponed = self.postponed.is_some_and(|until| now < until);
        let due = silent
            && allowed
            && !(touched || postponed || busy.updating || busy.unsaved || self.done);
        match self.announced {
            None if due => {
                self.announced = Some(now);
                Some(Do::Announce(true))
            }
            Some(_) if !due => {
                self.announced = None;
                Some(Do::Announce(false))
            }
            Some(at) if at + NOTICE <= now => {
                self.announced = None;
                Some(Do::Restart)
            }
            _ => None,
        }
    }
}

/// What is written down about the last restart. Without it, a restart is allowed.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Note {
    /// How long the player still has to run before the next one.
    left: Duration,
    /// Whether there has been any sound since.
    worked: bool,
}

impl Note {
    const FRESH: Self = Self {
        left: PAUSE,
        worked: false,
    };

    fn allows(self) -> bool {
        self.left.is_zero() && self.worked
    }

    fn text(self) -> String {
        format!("{} {}\n", self.left.as_secs(), self.worked)
    }

    fn read(text: &str) -> Option<Self> {
        let (left, worked) = text.trim_end().split_once(' ')?;
        Some(Self {
            left: Duration::from_secs(left.parse().ok()?).min(PAUSE),
            worked: worked.parse().ok()?,
        })
    }
}

/// The note on the disk.
struct Book {
    file: PathBuf,
    note: Option<Note>,
    /// Up to when the time has been counted.
    counted: Instant,
}

impl Book {
    fn open(file: PathBuf, now: Instant) -> Self {
        let note = match fs::read_to_string(&file) {
            Ok(text) => Some(Note::read(&text).unwrap_or(Note::FRESH)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            // Something is there. Better too careful.
            Err(_) => Some(Note::FRESH),
        };
        Self {
            file,
            note,
            counted: now,
        }
    }

    fn allows(&self) -> bool {
        self.note.is_none_or(Note::allows)
    }

    /// Counts the time that has passed, and notes that there is sound.
    fn update(&mut self, sound: Sound, now: Instant) {
        let Some(note) = &mut self.note else { return };
        let passed = now.saturating_duration_since(self.counted);
        let news = sound == Sound::Works && !note.worked;
        let worth_it = !note.left.is_zero() && passed >= WRITE.min(note.left);
        if !news && !worth_it {
            return;
        }
        self.counted = now;
        note.left = note.left.saturating_sub(passed);
        note.worked |= news;
        let note = *note;
        // If this fails, a restart only takes longer to be allowed after the next start.
        if let Err(error) = write(&self.file, note) {
            eprintln!("sound: the time can't be written down: {error}");
        }
    }

    /// Notes a restart that is about to happen. If that fails, it must not happen.
    fn begin(&mut self, now: Instant) -> io::Result<()> {
        self.note = Some(Note::FRESH);
        self.counted = now;
        write(&self.file, Note::FRESH)?;
        match fs::read_to_string(&self.file)? {
            text if Note::read(&text) == Some(Note::FRESH) => Ok(()),
            _ => Err(io::Error::other("it isn't what was written")),
        }
    }
}

fn write(file: &Path, note: Note) -> io::Result<()> {
    let folder = file.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // Tests may run in a folder in memory. The check itself has a test of its own.
    if !cfg!(test) && !survives_restart(folder)? {
        return Err(io::Error::other("this folder is gone after a restart"));
    }
    let new = file.with_extension("new");
    let mut output = fs::File::create(&new)?;
    output.write_all(note.text().as_bytes())?;
    output.sync_all()?;
    fs::rename(&new, file)?;
    fs::File::open(folder)?.sync_all()
}

/// Whether what is written here is still there after a restart.
#[cfg(target_os = "linux")]
fn survives_restart(folder: &Path) -> io::Result<bool> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};

    /// Kept in memory, or on top of something that is.
    const FLEETING: [u32; 3] = [0x0102_1994, 0x8584_58f6, 0x794c_7630];
    let path = CString::new(folder.as_os_str().as_bytes())?;
    let mut about = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: both pointers are valid during the call, and the result is only read if the call
    // has filled it in.
    let about = unsafe {
        if libc::statfs(path.as_ptr(), about.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        about.assume_init()
    };
    Ok(!FLEETING.contains(&(about.f_type as u32)))
}

#[cfg(not(target_os = "linux"))]
fn survives_restart(_: &Path) -> io::Result<bool> {
    Ok(true)
}

enum Message {
    Sound(Sound),
    Touched,
    Updating(bool),
}

/// Takes in what the rest of the app knows. Every call returns at once.
#[derive(Clone)]
pub struct Rescue(Sender<Message>);

impl Rescue {
    pub fn sound(&self, sound: Sound) {
        self.send(Message::Sound(sound));
    }

    /// Somebody is using the screen.
    pub fn touched(&self) {
        self.send(Message::Touched);
    }

    pub fn updating(&self, updating: bool) {
        self.send(Message::Updating(updating));
    }

    fn send(&self, message: Message) {
        // The other end only stops when the whole app does.
        let _ = self.0.send(message);
    }
}

/// The parts of the system that this needs.
pub struct Tools<P, S, U, A, R> {
    /// Greets the sound system.
    pub probe: P,
    /// Saves everything. Returns whether that worked.
    pub save: S,
    /// Whether a choice isn't saved yet.
    pub unsaved: U,
    /// Shows or hides the message.
    pub announce: A,
    pub restart: R,
}

/// Starts watching. The note about restarts is kept in this folder.
pub fn start<P, S, U, A, R>(folder: &Path, tools: Tools<P, S, U, A, R>) -> Rescue
where
    P: Fn() -> Answer + Send + 'static,
    S: Fn() -> bool + Send + 'static,
    U: Fn() -> bool + Send + 'static,
    A: Fn(bool) + Send + 'static,
    R: Fn() -> io::Result<()> + Send + 'static,
{
    let (sender, messages) = mpsc::channel();
    // For trying this out without waiting so long.
    let patience = env::var("PI_MUSIC_SOUND_PATIENCE").ok();
    let patience = patience.and_then(|seconds| seconds.parse().ok());
    let watch = Watch::new(patience.map_or(PATIENCE, Duration::from_secs));
    let file = folder.join("sound-restart");
    thread::spawn(move || run(&messages, watch, Book::open(file, Instant::now()), &tools));
    Rescue(sender)
}

fn run<P, S, U, A, R>(
    messages: &Receiver<Message>,
    mut watch: Watch,
    mut book: Book,
    tools: &Tools<P, S, U, A, R>,
) where
    P: Fn() -> Answer,
    S: Fn() -> bool,
    U: Fn() -> bool,
    A: Fn(bool),
    R: Fn() -> io::Result<()>,
{
    let mut updating = false;
    let mut probe_at = Instant::now();
    loop {
        let now = Instant::now();
        let wait = if watch.announced.is_some() {
            Duration::from_secs(1)
        } else if watch.wants_answer() {
            probe_at.saturating_duration_since(now)
        } else if book.note.is_some() {
            WRITE
        } else {
            Duration::MAX
        };
        match messages.recv_timeout(wait) {
            Ok(Message::Sound(sound)) => watch.sound(sound),
            Ok(Message::Touched) => watch.touched = Some(Instant::now()),
            Ok(Message::Updating(now)) => updating = now,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        if watch.wants_answer() && probe_at <= now {
            let answer = (tools.probe)();
            watch.answered(answer, now, Instant::now());
            probe_at = Instant::now() + BETWEEN_PROBES;
        }
        book.update(watch.sound, Instant::now());
        let busy = Busy {
            updating,
            unsaved: (tools.unsaved)(),
        };
        match watch.step(busy, book.allows(), Instant::now()) {
            None => {}
            Some(Do::Announce(on)) => {
                if on {
                    println!("sound: the sound system doesn't answer, so the device restarts");
                }
                (tools.announce)(on);
            }
            Some(Do::Restart) => {
                let asked = restart(&mut book, tools);
                watch.restarted(asked, Instant::now());
                (tools.announce)(false);
            }
        }
    }
}

/// Saves everything and restarts the device. Returns whether it got as far as asking for that.
fn restart<P, S, U, A, R>(book: &mut Book, tools: &Tools<P, S, U, A, R>) -> bool
where
    S: Fn() -> bool,
    U: Fn() -> bool,
    R: Fn() -> io::Result<()>,
{
    if !(tools.save)() || (tools.unsaved)() {
        eprintln!("sound: not everything is saved, so the device doesn't restart");
        return false;
    }
    if let Err(error) = book.begin(Instant::now()) {
        eprintln!("sound: it can't be written down, so the device doesn't restart: {error}");
        return false;
    }
    match (tools.restart)() {
        Ok(()) => {
            println!("sound: the device restarts");
            thread::sleep(STOPPING);
            eprintln!("sound: the device didn't restart");
        }
        Err(error) => eprintln!("sound: the device doesn't restart: {error}"),
    }
    true
}

/// Asks the system to restart. Whoever is logged in at the screen may do that.
#[cfg(target_os = "linux")]
pub fn restart_device() -> io::Result<()> {
    use zbus::blocking::connection::Builder;

    if env::var_os("PI_MUSIC_PRETEND_RESTART").is_some() {
        return Err(io::Error::other("this is only a test"));
    }
    Builder::system()
        .and_then(|builder| builder.method_timeout(Duration::from_secs(10)).build())
        .and_then(|connection| {
            connection.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "Reboot",
                // Nobody is there to be asked for a password.
                &(false,),
            )
        })
        .map(|_| ())
        .map_err(|error| io::Error::other(error.to_string()))
}

#[cfg(not(target_os = "linux"))]
pub fn restart_device() -> io::Result<()> {
    Err(io::Error::other("only the player itself does that"))
}

#[cfg(target_os = "linux")]
pub use crate::pulse::probe;

#[cfg(not(target_os = "linux"))]
pub fn probe() -> Answer {
    Answer::Some
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::testing::Folder;

    const SECOND: Duration = Duration::from_secs(1);
    const MINUTE: Duration = Duration::from_secs(60);
    const HOUR: Duration = Duration::from_secs(60 * 60);

    /// The player on a device whose time passes as fast as a test wants.
    struct Device {
        watch: Watch,
        book: Book,
        now: Instant,
        busy: Busy,
        restarts: usize,
        announced: bool,
        /// Whether nothing can be saved, and how often that was noticed.
        full: bool,
        failed: usize,
    }

    impl Device {
        fn new(folder: &Folder) -> Self {
            let now = Instant::now();
            Self {
                watch: Watch::new(PATIENCE),
                book: Book::open(folder.path().join("sound-restart"), now),
                now,
                busy: Busy::default(),
                restarts: 0,
                announced: false,
                full: false,
                failed: 0,
            }
        }

        /// The app starts again, or the whole device.
        fn start_again(&mut self) {
            let file = self.book.file.clone();
            self.watch = Watch::new(PATIENCE);
            self.book = Book::open(file, self.now);
        }

        fn pass(&mut self, time: Duration, sound: Sound, answer: Answer) {
            let end = self.now + time;
            self.watch.sound(sound);
            while self.now < end {
                if self.watch.wants_answer() {
                    self.watch.answered(answer, self.now, self.now + SECOND);
                }
                self.now += 10 * SECOND;
                self.book.update(sound, self.now);
                match self.watch.step(self.busy, self.book.allows(), self.now) {
                    Some(Do::Announce(on)) => self.announced = on,
                    Some(Do::Restart) => {
                        self.announced = false;
                        if self.full {
                            self.failed += 1;
                        } else {
                            self.book.begin(self.now).unwrap();
                            self.restarts += 1;
                        }
                        self.watch.restarted(!self.full, self.now);
                    }
                    None => {}
                }
            }
        }

        fn hang(&mut self, time: Duration) {
            self.pass(time, Sound::Missing, Answer::None);
        }

        fn play(&mut self, time: Duration) {
            self.pass(time, Sound::Works, Answer::Some);
        }
    }

    #[test]
    fn only_a_sound_system_that_is_silent_for_minutes_leads_to_a_restart() {
        let folder = Folder::new("rescue-silent");
        let mut device = Device::new(&folder);
        device.play(MINUTE);
        device.hang(PATIENCE - 20 * SECOND);
        assert!(!device.announced);
        // One answer in between, and it begins again.
        device.pass(10 * SECOND, Sound::Missing, Answer::Some);
        device.hang(PATIENCE - 20 * SECOND);
        device.pass(10 * SECOND, Sound::Works, Answer::None);
        device.hang(PATIENCE - 20 * SECOND);
        device.pass(10 * SECOND, Sound::Unneeded, Answer::None);
        device.hang(PATIENCE - 20 * SECOND);
        assert!(!device.announced && device.restarts == 0);
        device.hang(30 * SECOND);
        assert!(device.announced && device.restarts == 0);
        device.hang(NOTICE);
        assert_eq!(device.restarts, 1);
        assert!(!device.announced);
    }

    #[test]
    fn a_missing_speaker_or_a_pause_never_leads_to_a_restart() {
        let folder = Folder::new("rescue-speaker");
        let mut device = Device::new(&folder);
        device.pass(48 * HOUR, Sound::Missing, Answer::Some);
        device.pass(48 * HOUR, Sound::Unneeded, Answer::None);
        assert!(!device.announced && device.restarts == 0);
    }

    #[test]
    fn time_that_nobody_saw_does_not_count() {
        let folder = Folder::new("rescue-gap");
        let mut device = Device::new(&folder);
        device.hang(MINUTE);
        // The whole device was busy with something else.
        device.now += HOUR;
        device.hang(MINUTE);
        assert!(!device.announced);
    }

    #[test]
    fn somebody_at_the_screen_an_update_and_unsaved_choices_come_first() {
        let folder = Folder::new("rescue-busy");
        let mut device = Device::new(&folder);
        device.hang(PATIENCE - MINUTE);
        device.watch.touched = Some(device.now);
        device.hang(UNTOUCHED - 10 * SECOND);
        assert!(!device.announced);
        device.hang(20 * SECOND);
        assert!(device.announced);
        // Touching the message puts it off.
        device.watch.touched = Some(device.now);
        device.hang(20 * SECOND);
        assert!(!device.announced);
        for busy in [
            Busy {
                updating: true,
                unsaved: false,
            },
            Busy {
                updating: false,
                unsaved: true,
            },
        ] {
            device.busy = busy;
            device.hang(HOUR);
            assert!(!device.announced && device.restarts == 0, "{busy:?}");
        }
        device.busy = Busy::default();
        device.hang(MINUTE);
        assert_eq!(device.restarts, 1);
    }

    #[test]
    fn a_broken_sound_chip_restarts_the_device_once_and_never_again() {
        let folder = Folder::new("rescue-broken");
        let mut device = Device::new(&folder);
        // Weeks, and somebody pulls the plug now and then.
        for _ in 0..100 {
            device.hang(7 * HOUR);
            device.start_again();
        }
        assert_eq!(device.restarts, 1);
    }

    #[test]
    fn two_restarts_are_at_least_six_hours_apart() {
        let folder = Folder::new("rescue-twice");
        let mut device = Device::new(&folder);
        device.hang(HOUR);
        assert_eq!(device.restarts, 1);
        device.start_again();
        let restarted = device.now;
        // It works for a while after every start and then hangs again.
        while device.restarts == 1 {
            device.play(20 * MINUTE);
            device.hang(20 * MINUTE);
            // Two in three times, the time since the last note is lost.
            device.start_again();
            assert!(device.now < restarted + 1000 * HOUR, "never again");
            if device.now > restarted + 50 * HOUR {
                device.play(PAUSE);
            }
        }
        assert!(device.now >= restarted + PAUSE);
        // The clock isn't involved, so a wrong one doesn't matter.
        assert_eq!(device.restarts, 2);
    }

    #[test]
    fn six_hours_of_music_make_the_next_restart_possible() {
        let folder = Folder::new("rescue-again");
        let mut device = Device::new(&folder);
        device.hang(HOUR);
        device.start_again();
        device.play(PAUSE - HOUR);
        device.start_again();
        device.hang(HOUR - 2 * MINUTE);
        assert_eq!(device.restarts, 1);
        device.play(WRITE);
        device.hang(HOUR);
        assert_eq!(device.restarts, 2);
    }

    #[test]
    fn a_note_that_makes_no_sense_counts_as_a_restart_just_now() {
        let folder = Folder::new("rescue-note");
        for (text, allowed) in [
            ("0 true\n", true),
            ("0 false\n", false),
            ("1 true\n", false),
            ("", false),
            ("0", false),
            ("-5 true", false),
            ("99999999999999999999 true", false),
        ] {
            folder.write("sound-restart", text.as_bytes());
            let device = Device::new(&folder);
            assert_eq!(device.book.allows(), allowed, "{text:?}");
        }
        // It can't even be read.
        fs::remove_file(folder.path().join("sound-restart")).unwrap();
        fs::create_dir(folder.path().join("sound-restart")).unwrap();
        assert!(!Device::new(&folder).book.allows());
    }

    /// What `restart` does with a device where some things don't work.
    fn attempt(folder: &Path, saved: bool, unsaved: bool) -> Vec<&'static str> {
        let did = RefCell::new(Vec::new());
        let tools = Tools {
            probe: || Answer::None,
            save: || {
                did.borrow_mut().push("save");
                saved
            },
            unsaved: || unsaved,
            announce: |_: bool| {},
            restart: || {
                did.borrow_mut().push("restart");
                Err(io::Error::other("refused"))
            },
        };
        let mut book = Book::open(folder.join("sound-restart"), Instant::now());
        restart(&mut book, &tools);
        did.into_inner()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_folder_in_memory_does_not_survive_a_restart() {
        assert!(!survives_restart(Path::new("/dev/shm")).unwrap());
        assert!(survives_restart(Path::new("/there/is/no/such/folder")).is_err());
    }

    #[test]
    fn nothing_restarts_unless_everything_is_saved_and_written_down() {
        let folder = Folder::new("rescue-order");
        assert_eq!(attempt(folder.path(), false, false), ["save"]);
        assert_eq!(attempt(folder.path(), true, true), ["save"]);
        assert_eq!(attempt(&folder.path().join("gone"), true, false), ["save"]);
        assert!(!folder.path().join("sound-restart").exists());
        assert_eq!(attempt(folder.path(), true, false), ["save", "restart"]);
        // Even if it was refused, it isn't tried again.
        assert!(!Book::open(folder.path().join("sound-restart"), Instant::now()).allows());
    }

    #[test]
    fn a_failed_save_puts_the_restart_off_but_not_for_ever() {
        let folder = Folder::new("rescue-full");
        let mut device = Device::new(&folder);
        device.full = true;
        device.hang(10 * HOUR);
        assert_eq!(device.restarts, 0);
        assert!((8..=10).contains(&device.failed), "{}", device.failed);
        device.full = false;
        device.hang(2 * HOUR);
        assert_eq!(device.restarts, 1);
    }

    #[test]
    fn one_run_of_the_player_asks_only_once() {
        let folder = Folder::new("rescue-once");
        let mut device = Device::new(&folder);
        device.hang(HOUR);
        // Even with a note that got lost.
        device.book.note = None;
        device.hang(10 * HOUR);
        assert_eq!(device.restarts, 1);
    }
}
