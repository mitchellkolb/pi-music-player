//! Plays the songs, one after another, on a thread of its own.

use std::{
    io,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use crate::{
    audio::Output,
    playlist::Playlist,
    song::{Details, Song},
};

/// Decoded sound kept ready, in case the SD card is slow for a moment.
const AHEAD: Duration = Duration::from_millis(1500);
/// How often to look again while there is nothing to do.
const IDLE: Duration = Duration::from_millis(100);
const RETRY_OUTPUT: Duration = Duration::from_secs(2);
/// Speakers need a moment after switching on, so a short absence is not worth a message.
const MENTION_OUTPUT: Duration = Duration::from_secs(10);
/// After this many songs in a row that can't be played, the trouble is not the songs.
const TOO_MANY_FAILURES: usize = 20;
const RETRY_SONGS: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Notice {
    NoSongs,
    CannotPlay,
    NoSpeaker,
}

#[derive(Debug)]
pub enum Event {
    Song {
        details: Details,
        artwork: Option<Box<[u8]>>,
    },
    Playing(bool),
    Notice(Option<Notice>),
}

enum Command {
    Songs(Vec<PathBuf>),
    Previous,
    PlayPause,
    Next,
}

/// The buttons. Every call returns at once.
#[derive(Clone)]
pub struct Controls(Sender<Command>);

impl Controls {
    /// Starts playing these songs in random order.
    pub fn play_songs(&self, songs: Vec<PathBuf>) {
        self.send(Command::Songs(songs));
    }

    pub fn previous(&self) {
        self.send(Command::Previous);
    }

    pub fn play_pause(&self) {
        self.send(Command::PlayPause);
    }

    pub fn next(&self) {
        self.send(Command::Next);
    }

    fn send(&self, command: Command) {
        // The player only stops when the whole app does.
        let _ = self.0.send(command);
    }
}

/// Starts the player. `open` connects to the speaker for a sample rate, and `report` is told
/// about everything the screen should show.
pub fn start(
    open: impl FnMut(u32) -> io::Result<Box<dyn Output>> + Send + 'static,
    report: impl FnMut(Event) + Send + 'static,
) -> Controls {
    let (sender, commands) = mpsc::channel();
    thread::spawn(move || {
        Player {
            open,
            report,
            playlist: Playlist::default(),
            ready: false,
            paused: false,
            song: None,
            output: None,
            output_missing: None,
            retry_output: Instant::now(),
            backwards: false,
            failures: 0,
            notice: None,
        }
        .run(&commands);
    });
    Controls(sender)
}

struct Player<O, R> {
    open: O,
    report: R,
    playlist: Playlist,
    /// Whether the library has said which songs there are.
    ready: bool,
    paused: bool,
    song: Option<Playing>,
    output: Option<Box<dyn Output>>,
    /// Since when there has been no working output.
    output_missing: Option<Instant>,
    retry_output: Instant,
    /// The way to continue if a song can't be played.
    backwards: bool,
    failures: usize,
    notice: Option<Notice>,
}

struct Playing {
    song: Song,
    heard: bool,
    ended: bool,
}

impl<O, R> Player<O, R>
where
    O: FnMut(u32) -> io::Result<Box<dyn Output>>,
    R: FnMut(Event),
{
    fn run(mut self, commands: &Receiver<Command>) {
        let mut wait = Duration::ZERO;
        loop {
            match commands.recv_timeout(wait) {
                Ok(command) => self.obey(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            wait = self.step().unwrap_or_else(|error| {
                println!("no sound output: {error}");
                self.output = None;
                self.retry_output = Instant::now() + RETRY_OUTPUT;
                self.output_missing.get_or_insert_with(Instant::now);
                IDLE
            });
        }
    }

    fn obey(&mut self, command: Command) {
        match command {
            Command::Songs(songs) => {
                self.playlist = Playlist::shuffled(songs);
                self.ready = true;
                self.failures = 0;
                self.change_song(|_| {});
            }
            Command::Previous => {
                self.backwards = true;
                self.change_song(Playlist::previous);
            }
            Command::Next => self.change_song(Playlist::next),
            Command::PlayPause => self.set_paused(!self.paused),
        }
    }

    /// Stops the current song at once and moves on. Pressing Back or Skip also ends a pause.
    fn change_song(&mut self, step: impl FnOnce(&mut Playlist)) {
        step(&mut self.playlist);
        self.song = None;
        self.with_output(|output| output.clear());
        self.set_paused(false);
    }

    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        self.with_output(|output| output.set_paused(paused));
        (self.report)(Event::Playing(!paused));
    }

    /// An output that doesn't obey is dropped, and `step` opens a new one.
    fn with_output(&mut self, action: impl FnOnce(&mut dyn Output) -> io::Result<()>) {
        if let Some(output) = &mut self.output
            && let Err(error) = action(output.as_mut())
        {
            println!("sound output: {error}");
            self.output = None;
        }
    }

    /// Does the next small piece of work and returns how long to wait before the next one.
    /// An error means the output failed. The song itself continues where it was.
    fn step(&mut self) -> io::Result<Duration> {
        if self.paused || !self.ready {
            return Ok(IDLE);
        }
        if self.song.is_none() && !self.load_song() {
            return Ok(if self.failures >= TOO_MANY_FAILURES {
                self.failures = 0;
                RETRY_SONGS
            } else if self.playlist.len() == 0 {
                IDLE
            } else {
                Duration::ZERO
            });
        }
        let Some(playing) = &mut self.song else {
            return Ok(IDLE);
        };

        if let Some(output) = &mut self.output
            && output.rate() != playing.song.rate
        {
            output.drain()?;
            self.output = None;
        }
        let output = match &mut self.output {
            Some(output) => output,
            None => {
                if Instant::now() < self.retry_output {
                    if self
                        .output_missing
                        .is_some_and(|since| since.elapsed() > MENTION_OUTPUT)
                    {
                        self.set_notice(Some(Notice::NoSpeaker));
                    }
                    return Ok(IDLE);
                }
                let opened = (self.open)(playing.song.rate)?;
                self.output.insert(opened)
            }
        };

        let queued = output.queued()?;
        if queued > AHEAD {
            // Sound is really being taken by the speaker now.
            self.output_missing = None;
            self.set_notice(None);
            return Ok(IDLE);
        }
        if !playing.ended {
            if let Some(samples) = playing.song.read() {
                output.push(samples);
                playing.heard = true;
            } else {
                playing.ended = true;
            }
            return Ok(Duration::ZERO);
        }
        // Wait until the end has been handed over, so the next song doesn't show too early.
        if !queued.is_zero() {
            return Ok(queued.min(IDLE));
        }
        let heard = playing.heard;
        self.song = None;
        if heard {
            self.failures = 0;
            self.backwards = false;
            self.playlist.next();
        } else {
            println!("a song contains no sound, skipping it");
            self.skip_failed();
        }
        Ok(Duration::ZERO)
    }

    /// Opens the current song. If that fails, moves on to another one and returns false.
    fn load_song(&mut self) -> bool {
        let Some(path) = self.playlist.current().map(Path::to_owned) else {
            self.set_notice(Some(Notice::NoSongs));
            return false;
        };
        match Song::open(&path) {
            Ok(mut song) => {
                println!("playing {} by {}", song.details.title, song.details.artist);
                (self.report)(Event::Song {
                    details: song.details.clone(),
                    artwork: song.artwork.take(),
                });
                self.song = Some(Playing {
                    song,
                    heard: false,
                    ended: false,
                });
                true
            }
            Err(error) => {
                println!("skipping {}: {error}", path.display());
                self.skip_failed();
                false
            }
        }
    }

    fn skip_failed(&mut self) {
        self.failures += 1;
        if self.failures >= TOO_MANY_FAILURES {
            self.set_notice(Some(Notice::CannotPlay));
        }
        let before = self.playlist.current().map(Path::to_owned);
        if self.backwards {
            self.playlist.previous();
        }
        // Forwards, or already at the very first song.
        if self.playlist.current() == before.as_deref() {
            self.backwards = false;
            self.playlist.next();
        }
    }

    fn set_notice(&mut self, notice: Option<Notice>) {
        if self.notice != notice {
            self.notice = notice;
            (self.report)(Event::Notice(notice));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::testing::{Folder, JPEG, Mp3};

    /// Everything the player did, in order.
    #[derive(Clone, Debug, PartialEq)]
    enum Did {
        Song(String, bool),
        Playing(bool),
        Notice(Option<Notice>),
        Opened(u32),
        Cleared,
        Paused(bool),
    }

    #[derive(Default)]
    struct Shared {
        did: Vec<Did>,
        /// Whether the speaker takes sound. If not, the queue stays full.
        listening: bool,
        broken: bool,
        samples: usize,
    }

    struct Fake {
        shared: Arc<Mutex<Shared>>,
        rate: u32,
        queued: usize,
    }

    impl Output for Fake {
        fn rate(&self) -> u32 {
            self.rate
        }
        fn push(&mut self, samples: &[f32]) {
            self.queued += samples.len();
            self.shared.lock().unwrap().samples += samples.len();
        }
        fn queued(&mut self) -> io::Result<Duration> {
            let shared = self.shared.lock().unwrap();
            if shared.broken {
                return Err(io::Error::other("speaker gone"));
            }
            if shared.listening {
                self.queued = 0;
            }
            Ok(Duration::from_secs_f64(
                self.queued as f64 / 2.0 / f64::from(self.rate),
            ))
        }
        fn set_paused(&mut self, paused: bool) -> io::Result<()> {
            self.shared.lock().unwrap().did.push(Did::Paused(paused));
            Ok(())
        }
        fn clear(&mut self) -> io::Result<()> {
            self.queued = 0;
            self.shared.lock().unwrap().did.push(Did::Cleared);
            Ok(())
        }
        fn drain(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Fixture {
        controls: Controls,
        shared: Arc<Mutex<Shared>>,
        folder: Folder,
    }

    impl Fixture {
        /// A player with these songs. With `listening`, playback runs as fast as it can.
        fn new(name: &str, listening: bool, songs: &[(&str, Vec<u8>)]) -> Self {
            let folder = Folder::new(name);
            let shared = Arc::new(Mutex::new(Shared {
                listening,
                ..Default::default()
            }));
            let (opened, reported) = (shared.clone(), shared.clone());
            let controls = start(
                move |rate| {
                    let shared = opened.clone();
                    if shared.lock().unwrap().broken {
                        return Err(io::Error::other("no speaker"));
                    }
                    shared.lock().unwrap().did.push(Did::Opened(rate));
                    Ok(Box::new(Fake {
                        shared,
                        rate,
                        queued: 0,
                    }))
                },
                move |event| {
                    reported.lock().unwrap().did.push(match event {
                        Event::Song { details, artwork } => {
                            Did::Song(details.title, artwork.is_some())
                        }
                        Event::Playing(playing) => Did::Playing(playing),
                        Event::Notice(notice) => Did::Notice(notice),
                    });
                },
            );
            let mut paths = Vec::new();
            for (name, data) in songs {
                folder.write(name, data);
                paths.push(folder.path().join(name));
            }
            controls.play_songs(paths);
            Self {
                controls,
                shared,
                folder,
            }
        }

        fn titles(&self) -> Vec<String> {
            let shared = self.shared.lock().unwrap();
            shared
                .did
                .iter()
                .filter_map(|did| match did {
                    Did::Song(title, _) => Some(title.clone()),
                    _ => None,
                })
                .collect()
        }

        fn wait_for(&self, what: &str, done: impl Fn(&Shared) -> bool) {
            let start = Instant::now();
            while !done(&self.shared.lock().unwrap()) {
                assert!(start.elapsed() < Duration::from_secs(10), "no {what}");
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn wait_for_songs(&self, count: usize) {
            self.wait_for("song", |shared| {
                let songs = shared.did.iter().filter(|did| matches!(did, Did::Song(..)));
                songs.count() >= count
            });
        }
    }

    fn song(title: &str) -> Vec<u8> {
        Mp3::new().tags(title, "Ann", "First").build()
    }

    #[test]
    fn songs_follow_each_other_and_damaged_ones_are_skipped() {
        let with_cover = Mp3::new().tags("cover", "Ann", "").artwork(JPEG).build();
        let player = Fixture::new(
            "player-follow",
            true,
            &[
                ("a.mp3", song("plain")),
                ("b.mp3", with_cover),
                ("c.mp3", vec![7; 30_000]),
            ],
        );
        player.wait_for_songs(6);
        let shared = player.shared.lock().unwrap();
        assert!(shared.did.contains(&Did::Song("plain".into(), false)));
        assert!(shared.did.contains(&Did::Song("cover".into(), true)));
        assert!(!shared.did.contains(&Did::Notice(Some(Notice::CannotPlay))));
        // All of it goes to one output, so there is no gap between songs.
        let opened = shared.did.iter().filter(|did| **did == Did::Opened(44100));
        assert_eq!(opened.count(), 1);
        assert!(shared.samples > 4 * 2 * 40_000);
    }

    #[test]
    fn back_and_skip_change_the_song_and_end_a_pause() {
        let songs = ["a", "b", "c"].map(|name| (name, song(name)));
        // Nobody takes the sound, so songs only change when a button is pressed.
        let player = Fixture::new("player-buttons", false, &songs);
        player.wait_for_songs(1);
        player.controls.play_pause();
        player.wait_for("pause", |shared| {
            shared.did.ends_with(&[Did::Playing(false)])
        });
        player.controls.next();
        player.wait_for_songs(2);
        player.controls.previous();
        player.wait_for_songs(3);

        let titles = player.titles();
        assert_ne!(titles[0], titles[1]);
        assert_eq!(titles[0], titles[2]);
        let shared = player.shared.lock().unwrap();
        let after_pause = shared.did.iter().position(|did| *did == Did::Paused(true));
        let rest = &shared.did[after_pause.unwrap()..];
        assert_eq!(
            rest[..4],
            [
                Did::Paused(true),
                Did::Playing(false),
                Did::Cleared,
                Did::Paused(false)
            ]
        );
        assert_eq!(rest[4], Did::Playing(true));
    }

    #[test]
    fn a_lost_speaker_is_opened_again_and_the_song_goes_on() {
        let player = Fixture::new("player-speaker", false, &[("a.mp3", song("a"))]);
        player.wait_for("sound", |shared| shared.samples > 0);
        player.shared.lock().unwrap().broken = true;
        thread::sleep(Duration::from_millis(300));
        player.shared.lock().unwrap().broken = false;
        player.wait_for("second output", |shared| {
            let opened = shared.did.iter().filter(|did| **did == Did::Opened(44100));
            opened.count() == 2
        });
        assert_eq!(player.titles().len(), 1);
    }

    #[test]
    fn trouble_is_explained() {
        let empty = Fixture::new("player-empty", true, &[]);
        empty.wait_for("notice", |shared| {
            shared.did.contains(&Did::Notice(Some(Notice::NoSongs)))
        });
        // Songs that turn up later start by themselves.
        empty.folder.write("a.mp3", &song("late"));
        empty
            .controls
            .play_songs(vec![empty.folder.path().join("a.mp3")]);
        empty.wait_for_songs(1);

        let damaged = [("a.mp3", vec![7; 9000]), ("b.mp3", vec![])];
        let damaged = Fixture::new("player-damaged", true, &damaged);
        damaged.wait_for("notice", |shared| {
            shared.did.contains(&Did::Notice(Some(Notice::CannotPlay)))
        });
    }
}
