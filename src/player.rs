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
    library::Change,
    playlist::{Entry, List, Playlist, Tap},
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
    AllDisliked,
    CannotPlay,
    NoSpeaker,
}

#[derive(Debug)]
pub enum Event {
    Song {
        path: PathBuf,
        details: Details,
        artwork: Option<Box<[u8]>>,
        liked: bool,
    },
    Playing(bool),
    Notice(Option<Notice>),
    /// Whether the current song is liked.
    Liked(bool),
    /// A song was disliked, and `undo` can take that back.
    Disliked,
    List(List),
    Shuffle(bool),
    /// Liked songs was chosen or is still chosen, but there are none.
    NoLikedSongs,
    /// How many songs are liked and disliked. `None` if there are no songs at all.
    Counts(Option<Counts>),
    /// The songs that are liked or disliked, the latest first.
    Listed(Tap, Vec<Entry>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Counts {
    pub liked: usize,
    pub disliked: usize,
}

#[derive(Debug)]
pub enum Command {
    Songs(Vec<Entry>),
    Start(List, bool),
    Previous,
    PlayPause,
    Next,
    Like(PathBuf),
    Dislike(PathBuf),
    Undo,
    List(List),
    Shuffle(bool),
    Show(Tap),
    Put(PathBuf, Tap),
}

/// The buttons. Every call returns at once.
#[derive(Clone)]
pub struct Controls(Sender<Command>);

impl Controls {
    /// Says which songs there are, and starts playing if nothing plays yet.
    pub fn songs(&self, songs: Vec<Entry>) {
        self.send(Command::Songs(songs));
    }

    /// Uses the list and shuffle setting from last time.
    pub fn start_with(&self, list: List, shuffle: bool) {
        self.send(Command::Start(list, shuffle));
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

    /// Likes a song or takes the like back. The song is named, because the next one may have
    /// started just before the tap.
    pub fn like(&self, song: PathBuf) {
        self.send(Command::Like(song));
    }

    /// Dislikes a song, which also skips it if it is playing.
    pub fn dislike(&self, song: PathBuf) {
        self.send(Command::Dislike(song));
    }

    /// Takes back the last dislike and returns to that song.
    pub fn undo(&self) {
        self.send(Command::Undo);
    }

    pub fn list(&self, list: List) {
        self.send(Command::List(list));
    }

    pub fn shuffle(&self, shuffle: bool) {
        self.send(Command::Shuffle(shuffle));
    }

    /// Asks for the songs that are liked or disliked.
    pub fn show(&self, tap: Tap) {
        self.send(Command::Show(tap));
    }

    /// Takes a song off the list of liked or disliked songs, or puts it back.
    pub fn put(&self, song: PathBuf, tap: Tap) {
        self.send(Command::Put(song, tap));
    }

    /// Buttons without a player. What they do can be read.
    #[cfg(test)]
    pub fn recorded() -> (Self, Receiver<Command>) {
        let (sender, commands) = mpsc::channel();
        (Self(sender), commands)
    }

    fn send(&self, command: Command) {
        // The player only stops when the whole app does.
        let _ = self.0.send(command);
    }
}

/// Starts the player. `open` connects to the speaker for a sample rate, `report` is told
/// about everything the screen should show, and `save` gets every choice.
pub fn start(
    open: impl FnMut(u32) -> io::Result<Box<dyn Output>> + Send + 'static,
    report: impl FnMut(Event) + Send + 'static,
    save: Sender<Change>,
) -> Controls {
    let (sender, commands) = mpsc::channel();
    thread::spawn(move || {
        Player {
            open,
            report,
            save,
            playlist: Playlist::default(),
            undo: None,
            asked: None,
            emptied_liked: false,
            early_list: None,
            list_chosen: false,
            shuffle_chosen: false,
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
    save: Sender<Change>,
    playlist: Playlist,
    undo: Option<Undo>,
    /// Whether taking the last song off the liked ones has just ended that list. Putting one
    /// back returns to it.
    emptied_liked: bool,
    /// The songs somebody wanted to see before there were any.
    asked: Option<Tap>,
    /// A list that was chosen before it was known which songs there are.
    early_list: Option<List>,
    /// What somebody chose since the start is newer than anything the library says.
    list_chosen: bool,
    shuffle_chosen: bool,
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

/// What `undo` restores.
struct Undo {
    song: PathBuf,
    tap: Option<Tap>,
    /// Whether it was the last liked song, so that the list changed too.
    left_liked: bool,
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
                if songs.is_empty() && !self.playlist.is_empty() {
                    // A folder that can't be read for a moment is no reason to stop.
                    return;
                }
                self.playlist.set_songs(songs);
                self.ready = true;
                self.report_counts();
                if let Some(tap) = self.asked.take() {
                    self.obey(Command::Show(tap));
                }
                if !self.playlist.is_empty()
                    && let Some(list) = self.early_list.take()
                {
                    self.obey(Command::List(list));
                }
                // Not saved. The liked songs may only be missing for now.
                self.leave_empty_liked();
                if self.playlist.current().is_none() {
                    self.failures = 0;
                    self.change_song(Playlist::next);
                }
            }
            Command::Start(list, shuffle) => {
                if !self.list_chosen {
                    self.playlist.set_list(list);
                    (self.report)(Event::List(list));
                    self.leave_empty_liked();
                }
                if !self.shuffle_chosen {
                    self.playlist.set_shuffle(shuffle);
                    (self.report)(Event::Shuffle(shuffle));
                }
            }
            Command::Previous => {
                self.change_song(Playlist::previous);
                self.backwards = true;
            }
            Command::Next => self.change_song(Playlist::next),
            Command::PlayPause => self.set_paused(!self.paused),
            Command::Like(song) => {
                let liked = self.playlist.tap(&song) == Some(Tap::Liked);
                self.set_tap(&song, Some(if liked { Tap::Neither } else { Tap::Liked }));
                self.leave_liked_for_good();
            }
            Command::Dislike(song) => {
                let tap = self.playlist.tap(&song);
                if tap == Some(Tap::Disliked) {
                    // The second half of a double tap.
                    return;
                }
                self.set_tap(&song, Some(Tap::Disliked));
                let skip = self.playlist.current() == Some(&song);
                self.undo = Some(Undo {
                    song,
                    tap,
                    left_liked: self.leave_liked_for_good(),
                });
                (self.report)(Event::Disliked);
                if skip {
                    self.change_song(Playlist::next);
                }
            }
            Command::Undo => {
                if let Some(undo) = self.undo.take() {
                    self.set_tap(&undo.song, undo.tap);
                    if undo.left_liked {
                        self.set_list(List::Liked);
                    }
                    self.change_song(|playlist| playlist.go_to(&undo.song));
                }
            }
            Command::List(list) => {
                self.emptied_liked = false;
                if self.playlist.is_empty() {
                    self.early_list = Some(list);
                    return;
                }
                if list == List::Liked && !self.playlist.has_liked_songs() {
                    (self.report)(Event::NoLikedSongs);
                    return;
                }
                self.set_list(list);
                if !self.playlist.current_fits() {
                    self.change_song(Playlist::next);
                }
            }
            Command::Shuffle(shuffle) => {
                self.shuffle_chosen = true;
                self.playlist.set_shuffle(shuffle);
                self.save(Change::Shuffle(shuffle));
                (self.report)(Event::Shuffle(shuffle));
            }
            Command::Show(tap) => {
                self.emptied_liked = false;
                // Answered again when the library says which songs there are.
                self.asked = self.playlist.is_empty().then_some(tap);
                if !self.ready {
                    return;
                }
                let songs = self.playlist.tapped(tap).into_iter().cloned().collect();
                (self.report)(Event::Listed(tap, songs));
            }
            Command::Put(song, tap) => {
                if self.playlist.tap(&song) == Some(tap) {
                    return;
                }
                self.set_tap(&song, Some(tap));
                if tap == Tap::Liked && self.emptied_liked {
                    self.emptied_liked = false;
                    self.set_list(List::Liked);
                }
                self.emptied_liked |= self.leave_liked_for_good();
                if tap == Tap::Disliked && self.playlist.current() == Some(&song) {
                    // It began after it had been taken off the list. Nobody pressed a button
                    // of the player, so a pause goes on.
                    let paused = self.paused;
                    self.change_song(Playlist::next);
                    if paused {
                        self.set_paused(true);
                    }
                }
            }
        }
    }

    fn report_counts(&mut self) {
        let counts = (!self.playlist.is_empty()).then(|| Counts {
            liked: self.playlist.count(Tap::Liked),
            disliked: self.playlist.count(Tap::Disliked),
        });
        (self.report)(Event::Counts(counts));
    }

    fn save(&self, change: Change) {
        // The other end only stops when the whole app does.
        let _ = self.save.send(change);
    }

    fn set_tap(&mut self, song: &Path, tap: Option<Tap>) {
        self.playlist.set_tap(song, tap);
        self.save(Change::Tap(song.to_owned(), tap));
        self.report_counts();
        if self.playlist.current() == Some(song) {
            (self.report)(Event::Liked(tap == Some(Tap::Liked)));
        }
    }

    fn set_list(&mut self, list: List) {
        self.list_chosen = true;
        self.playlist.set_list(list);
        self.save(Change::List(list));
        (self.report)(Event::List(list));
    }

    /// Goes to All songs if Liked songs is chosen but has none, and returns whether it did.
    fn leave_empty_liked(&mut self) -> bool {
        let empty = self.playlist.list() == List::Liked
            && !self.playlist.is_empty()
            && !self.playlist.has_liked_songs();
        if empty {
            self.playlist.set_list(List::All);
            (self.report)(Event::List(List::All));
            (self.report)(Event::NoLikedSongs);
        }
        empty
    }

    /// The same after a tap, where it is remembered.
    fn leave_liked_for_good(&mut self) -> bool {
        let left = self.leave_empty_liked();
        if left {
            self.list_chosen = true;
            self.save(Change::List(List::All));
        }
        left
    }

    /// Stops the current song at once and moves on. Pressing Back or Skip also ends a pause.
    fn change_song(&mut self, step: impl FnOnce(&mut Playlist)) {
        step(&mut self.playlist);
        self.backwards = false;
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
            } else if self.playlist.current().is_none() {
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
        if self.playlist.current().is_none() {
            // A tap may have brought a song back.
            self.playlist.next();
        }
        let Some(path) = self.playlist.current().map(Path::to_owned) else {
            self.set_notice(Some(if self.playlist.is_empty() {
                Notice::NoSongs
            } else {
                Notice::AllDisliked
            }));
            return false;
        };
        match Song::open(&path) {
            Ok(mut song) => {
                println!("playing {} by {}", song.details.title, song.details.artist);
                (self.report)(Event::Song {
                    details: song.details.clone(),
                    artwork: song.artwork.take(),
                    liked: self.playlist.tap(&path) == Some(Tap::Liked),
                    path,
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
        Liked(bool),
        Disliked,
        List(List),
        Shuffle(bool),
        NoLikedSongs,
        Counts(Option<Counts>),
        Listed(Tap, Vec<String>),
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
        saved: Receiver<Change>,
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
            let (save, saved) = mpsc::channel();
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
                    let did = &mut reported.lock().unwrap().did;
                    let done = match event {
                        Event::Song {
                            details,
                            artwork,
                            liked,
                            ..
                        } => {
                            did.push(Did::Song(details.title, artwork.is_some()));
                            Did::Liked(liked)
                        }
                        Event::Playing(playing) => Did::Playing(playing),
                        Event::Notice(notice) => Did::Notice(notice),
                        Event::Liked(liked) => Did::Liked(liked),
                        Event::Disliked => Did::Disliked,
                        Event::List(list) => Did::List(list),
                        Event::NoLikedSongs => Did::NoLikedSongs,
                        Event::Shuffle(shuffle) => Did::Shuffle(shuffle),
                        Event::Counts(counts) => Did::Counts(counts),
                        Event::Listed(tap, songs) => {
                            let titles = songs.into_iter().map(|song| song.title);
                            Did::Listed(tap, titles.collect())
                        }
                    };
                    did.push(done);
                },
                save,
            );
            for (name, data) in songs {
                folder.write(name, data);
            }
            let player = Self {
                controls,
                shared,
                saved,
                folder,
            };
            player.songs(songs.iter().map(|(name, _)| *name));
            player
        }

        fn songs<'a>(&self, names: impl Iterator<Item = &'a str>) {
            let song = |name| Entry {
                path: self.path(name),
                title: name.into(),
                ..Entry::default()
            };
            self.controls.songs(names.map(song).collect());
        }

        fn path(&self, name: &str) -> PathBuf {
            self.folder.path().join(name)
        }

        /// Waits until the player has done this, and forgets everything up to there.
        fn expect(&self, did: &Did) {
            self.wait_for(&format!("{did:?}"), |shared| shared.did.contains(did));
            let mut shared = self.shared.lock().unwrap();
            let place = shared.did.iter().position(|done| done == did).unwrap();
            shared.did.drain(..=place);
        }

        /// Waits for the next song. In these tests its title is also its file name.
        fn next_song(&self) -> String {
            self.wait_for_songs(1);
            let title = self.titles().remove(0);
            self.expect(&Did::Song(title.clone(), false));
            title
        }

        fn saved(&self) -> Vec<String> {
            let changes = self.saved.try_iter();
            changes.map(|change| format!("{change:?}")).collect()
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
        empty.songs(["a.mp3"].into_iter());
        empty.wait_for_songs(1);

        let damaged = [("a.mp3", vec![7; 9000]), ("b.mp3", vec![])];
        let damaged = Fixture::new("player-damaged", true, &damaged);
        damaged.wait_for("notice", |shared| {
            shared.did.contains(&Did::Notice(Some(Notice::CannotPlay)))
        });
    }

    #[test]
    fn a_dislike_skips_and_undo_returns_to_the_song_as_it_was() {
        let songs = ["a", "b", "c"].map(|name| (name, song(name)));
        let player = Fixture::new("player-dislike", false, &songs);
        let title = player.next_song();
        let path = player.path(&title);
        player.controls.like(path.clone());
        player.expect(&Did::Liked(true));
        player.controls.dislike(path.clone());
        // Tapping twice by accident doesn't matter.
        player.controls.dislike(path.clone());
        player.expect(&Did::Disliked);
        assert_ne!(player.next_song(), title);
        player.controls.previous();
        assert_ne!(player.next_song(), title);

        player.controls.undo();
        assert_eq!(player.next_song(), title);
        player.expect(&Did::Liked(true));
        let tap = |tap| format!("{:?}", Change::Tap(path.clone(), Some(tap)));
        let expected = [Tap::Liked, Tap::Disliked, Tap::Liked].map(tap);
        assert_eq!(player.saved(), expected);

        // The song that started just before the tap is not the one that was meant.
        player.controls.next();
        let playing = player.next_song();
        player.controls.dislike(path);
        player.expect(&Did::Disliked);
        thread::sleep(IDLE);
        assert_eq!(player.titles(), [""; 0], "{playing} should go on");
    }

    #[test]
    fn without_liked_songs_all_songs_play_on() {
        let songs = ["a", "b"].map(|name| (name, song(name)));
        let player = Fixture::new("player-liked", false, &songs);
        let title = player.next_song();
        player.controls.list(List::Liked);
        player.expect(&Did::NoLikedSongs);
        assert_eq!(player.saved(), [""; 0]);

        player.controls.like(player.path(&title));
        player.controls.list(List::Liked);
        player.expect(&Did::List(List::Liked));
        // It is in the list, so it plays on, and it is the only one.
        assert_eq!(player.titles(), [""; 0]);
        player.controls.next();
        assert_eq!(player.next_song(), title);

        // Undo also returns to the list that the dislike emptied.
        player.controls.dislike(player.path(&title));
        player.expect(&Did::List(List::All));
        player.expect(&Did::NoLikedSongs);
        assert_ne!(player.next_song(), title);
        player.controls.undo();
        player.expect(&Did::List(List::Liked));
        assert_eq!(player.next_song(), title);

        player.saved();
        player.controls.like(player.path(&title));
        player.expect(&Did::Liked(false));
        player.expect(&Did::List(List::All));
        assert_eq!(player.titles(), [""; 0]);
        assert_eq!(player.saved().last().unwrap(), "List(All)");
    }

    #[test]
    fn when_every_song_is_disliked_it_says_so() {
        let player = Fixture::new("player-none", false, &[("a", song("a"))]);
        player.next_song();
        player.controls.dislike(player.path("a"));
        player.expect(&Did::Notice(Some(Notice::AllDisliked)));
        player.controls.undo();
        player.next_song();

        // The screen still shows the song, so it can also be liked.
        player.controls.dislike(player.path("a"));
        player.expect(&Did::Disliked);
        player.controls.like(player.path("a"));
        player.next_song();

        // Back has nowhere to go then, which is no reason to stop working.
        player.controls.dislike(player.path("a"));
        player.expect(&Did::Disliked);
        player.controls.previous();
        player.controls.undo();
        player.next_song();
    }

    #[test]
    fn skip_goes_forwards_past_a_damaged_song_after_back() {
        let mut songs = ["a", "b", "c"].map(|name| (name, song(name))).to_vec();
        songs.push(("d", vec![7; 9000]));
        let player = Fixture::new("player-forwards", false, &songs);
        player.controls.shuffle(false);
        let skip_to = |title: &str| {
            while player.next_song() != title {
                player.controls.next();
            }
        };
        skip_to("c");
        player.controls.previous();
        assert_eq!(player.next_song(), "b");
        player.controls.next();
        assert_eq!(player.next_song(), "c");
        player.controls.next();
        assert_eq!(player.next_song(), "a");
    }

    #[test]
    fn what_is_tapped_before_the_songs_are_known_counts() {
        let player = Fixture::new("player-early", false, &[]);
        player.controls.shuffle(false);
        player.controls.list(List::Liked);
        // The settings from last time arrive later than the taps.
        player.controls.start_with(List::All, true);
        player.expect(&Did::List(List::All));
        let entry = |name: &str, tap| {
            player.folder.write(name, &song(name));
            Entry {
                path: player.path(name),
                tap,
                ..Entry::default()
            }
        };
        let songs = vec![entry("a", None), entry("b", Some(Tap::Liked))];
        player.controls.songs(songs.clone());
        player.wait_for("list", |shared| {
            shared.did.contains(&Did::List(List::Liked))
        });
        let early = player.shared.lock().unwrap().did.clone();
        assert!(!early.contains(&Did::Shuffle(true)));
        player.expect(&Did::List(List::Liked));
        assert_eq!(player.next_song(), "b");
        assert_eq!(player.saved(), ["Shuffle(false)", "List(Liked)"]);

        // The library was away for a while and says once more what it has.
        player.controls.songs(songs);
        player.controls.start_with(List::All, true);
        player.controls.next();
        assert_eq!(player.next_song(), "b");
        let shared = player.shared.lock().unwrap();
        assert!(!shared.did.contains(&Did::NoLikedSongs));
        assert!(!shared.did.contains(&Did::List(List::All)));
    }

    fn counts(liked: usize, disliked: usize) -> Did {
        Did::Counts(Some(Counts { liked, disliked }))
    }

    #[test]
    fn a_list_opened_too_early_is_filled_when_the_songs_are_known() {
        let player = Fixture::new("player-early-list", false, &[]);
        // Nothing was found at first.
        player.controls.show(Tap::Liked);
        player.expect(&Did::Listed(Tap::Liked, vec![]));
        player.folder.write("a", &song("a"));
        let known = Entry {
            path: player.path("a"),
            title: "a".into(),
            tap: Some(Tap::Liked),
            turn: 1,
            ..Entry::default()
        };
        player.controls.songs(vec![known.clone()]);
        player.expect(&Did::Listed(Tap::Liked, vec!["a".into()]));
        // It isn't sent again to a page that has it.
        player.controls.songs(vec![known]);
        player.controls.show(Tap::Disliked);
        player.expect(&Did::Listed(Tap::Disliked, vec![]));
        let listed = |did: &Did| matches!(did, Did::Listed(Tap::Liked, _));
        assert!(!player.shared.lock().unwrap().did.iter().any(listed));
    }

    #[test]
    fn the_last_liked_song_can_be_taken_off_and_put_back() {
        let songs = ["a", "b"].map(|name| (name, song(name)));
        let player = Fixture::new("player-put-liked", false, &songs);
        let title = player.next_song();
        let path = player.path(&title);
        player.controls.like(path.clone());
        player.controls.list(List::Liked);
        player.expect(&Did::List(List::Liked));
        player.saved();

        player.controls.show(Tap::Liked);
        player.expect(&Did::Listed(Tap::Liked, vec![title.clone()]));
        player.controls.put(path.clone(), Tap::Neither);
        player.expect(&counts(0, 0));
        // The button on the player goes out too.
        player.expect(&Did::Liked(false));
        player.expect(&Did::List(List::All));
        player.expect(&Did::NoLikedSongs);
        player.controls.put(path.clone(), Tap::Liked);
        player.expect(&counts(1, 0));
        player.expect(&Did::Liked(true));
        player.expect(&Did::List(List::Liked));
        // A tap that comes twice changes nothing.
        player.controls.put(path.clone(), Tap::Liked);
        player.controls.show(Tap::Disliked);
        player.expect(&Did::Listed(Tap::Disliked, vec![]));
        let tap = |tap| format!("{:?}", Change::Tap(path.clone(), Some(tap)));
        let expected = [
            tap(Tap::Neither),
            "List(All)".into(),
            tap(Tap::Liked),
            "List(Liked)".into(),
        ];
        assert_eq!(player.saved(), expected);
        // The music has gone on all the time.
        let shared = player.shared.lock().unwrap();
        assert!(!shared.did.contains(&Did::Cleared));
        drop(shared);
        assert_eq!(player.titles(), [""; 0]);

        // Whoever chooses a list meanwhile gets that one.
        player.controls.put(path.clone(), Tap::Neither);
        player.controls.list(List::All);
        player.controls.put(path.clone(), Tap::Liked);
        thread::sleep(IDLE);
        assert_eq!(player.saved().last().unwrap(), &tap(Tap::Liked));
    }

    #[test]
    fn a_disliked_song_plays_again_and_can_be_put_back() {
        let songs = ["a", "b"].map(|name| (name, song(name)));
        let player = Fixture::new("player-put-disliked", false, &songs);
        let title = player.next_song();
        let path = player.path(&title);
        player.controls.dislike(path.clone());
        let other = player.next_song();
        assert_ne!(other, title);
        player.controls.show(Tap::Disliked);
        player.expect(&Did::Listed(Tap::Disliked, vec![title.clone()]));

        player.controls.put(path.clone(), Tap::Neither);
        player.expect(&counts(0, 0));
        assert_eq!(player.titles(), [""; 0], "{other} should go on");
        player.controls.next();
        assert_eq!(player.next_song(), title);

        // Now it is playing, so it ends. A pause doesn't.
        player.controls.play_pause();
        player.expect(&Did::Playing(false));
        player.controls.put(path, Tap::Disliked);
        player.expect(&counts(0, 1));
        player.expect(&Did::Playing(false));
        thread::sleep(2 * IDLE);
        assert_eq!(player.titles(), [""; 0]);
        player.controls.play_pause();
        assert_eq!(player.next_song(), other);
    }
}
