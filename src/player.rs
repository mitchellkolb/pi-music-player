//! Plays the songs, one after another, on a thread of its own.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    audio::Output,
    library::Change,
    marks::Found,
    playlist::{Entry, List, Playlist, Tap},
    program::{Item, Keeping, Need, Program},
    rescue::Sound,
    site::Offer,
    song::{Details, Song},
    stream::{Progress, Stream},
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
/// How long it may be silent while a song from the music site is on its way. In the middle of a
/// song that can happen once.
const PATIENCE: Duration = Duration::from_secs(5);
/// Undo is offered for 6 seconds. Only then the site hears of a dislike, because it can't take
/// that back.
const UNDO: Duration = Duration::from_secs(7);
/// Somebody who hears this much of a new song, in seconds, gets to keep it.
const LISTENED: usize = 30;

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
    /// The picture of a song, if it arrives later than the song itself.
    Artwork(PathBuf, Box<[u8]>),
    Origin(Origin),
    /// Whether there is sound. Reported again whenever it changes.
    Sound(Sound),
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

/// Where the current song comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Origin {
    Device,
    Site,
    /// It will be saved on this device.
    SiteNew,
    /// It has just been saved.
    SiteSaved,
    /// It is from the site, but the next one won't be.
    SiteEnds,
}

/// What the part that talks to the music site has to know or do.
#[derive(Debug)]
pub enum Say {
    Need(Need),
    /// A song has started. With a like, or one taken back, that the site doesn't know yet.
    Started(Arc<Offer>, Option<Tap>),
    Like(Arc<Offer>, bool),
    Dislike(Arc<Offer>),
    /// The sound of the current song didn't arrive in time, or isn't sound.
    Trouble,
    /// The sound stopped in the middle of a song, because the connection is too slow for it.
    TooSlow,
    /// A dislike was taken back. The site may still have it.
    Restore,
    Save(Box<Save>),
}

/// A new song that somebody has listened to.
#[derive(Debug)]
pub struct Save {
    pub offer: Arc<Offer>,
    pub path: PathBuf,
    pub stream: Arc<Stream>,
    pub picture: Option<Box<[u8]>>,
}

/// What comes from the music site.
#[derive(Debug)]
pub enum FromSite {
    /// Whether it can be used now.
    Online(bool),
    /// More songs, and whether they replace the ones that were planned.
    Songs(Vec<(Arc<Offer>, Found)>, bool),
    /// This song is on its way.
    Sound(Arc<Offer>, Arc<Stream>),
    Picture(Arc<Offer>, Box<[u8]>),
    /// It can't be had.
    Gone(Arc<Offer>),
    /// Whether a song is on this device now.
    Saved(Arc<Offer>, bool),
    /// Another account.
    Forget,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Counts {
    pub liked: usize,
    pub disliked: usize,
}

#[derive(Debug)]
pub enum Command {
    Songs(Vec<Entry>, u64),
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
    OfflineOnly(bool),
    Site(FromSite),
}

/// The buttons. Every call returns at once.
#[derive(Clone)]
pub struct Controls(Sender<Command>);

impl Controls {
    /// Says which songs there are, and starts playing if nothing plays yet. `seen` is how many
    /// taps are already in there.
    pub fn songs(&self, songs: Vec<Entry>, seen: u64) {
        self.send(Command::Songs(songs, seen));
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

    /// Whether the music site isn't to be used.
    pub fn offline_only(&self, on: bool) {
        self.send(Command::OfflineOnly(on));
    }

    pub fn site(&self, news: FromSite) {
        self.send(Command::Site(news));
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
/// about everything the screen should show, `save` gets every choice, and `site` what the music
/// site has to know.
pub fn start(
    open: impl FnMut(u32) -> io::Result<Box<dyn Output>> + Send + 'static,
    report: impl FnMut(Event) + Send + 'static,
    save: Sender<Change>,
    site: impl Fn(Say) + Send + 'static,
) -> Controls {
    let (sender, commands) = mpsc::channel();
    thread::spawn(move || {
        Player {
            open,
            report,
            save,
            site,
            playlist: Playlist::default(),
            program: Program::default(),
            online: false,
            offline_only: false,
            on_site: false,
            after_site: false,
            waiting: Instant::now(),
            silent: None,
            need: None,
            origin: None,
            sound: None,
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

struct Player<O, R, S> {
    open: O,
    report: R,
    save: Sender<Change>,
    site: S,
    /// The songs on this device.
    playlist: Playlist,
    /// The songs of the music site.
    program: Program,
    /// Whether the site can be used now.
    online: bool,
    offline_only: bool,
    /// Whether the current song is the one of the program, not that of the playlist.
    on_site: bool,
    /// Whether this is the first song from the device after some from the site.
    after_site: bool,
    /// Until when to wait for a song from the site that was asked for.
    waiting: Instant,
    /// Since when a song from the site has been stuck.
    silent: Option<Instant>,
    /// What the site was last asked for.
    need: Option<Need>,
    /// What the screen shows.
    origin: Option<Origin>,
    sound: Option<Sound>,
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
    /// The song of the site, and when to tell it.
    site: Option<(Arc<Offer>, Instant)>,
}

struct Playing {
    song: Song,
    /// For one that may still be on its way.
    progress: Option<Progress>,
    /// How much has been handed to the speaker.
    samples: usize,
    heard: bool,
    ended: bool,
    /// How often it had to wait for more.
    breaks: usize,
}

impl Playing {
    fn seconds(&self) -> usize {
        self.samples / 2 / self.song.rate.max(1) as usize
    }

    /// Whether the speaker must have taken some of it, because no queue holds this much.
    fn is_heard(&self) -> bool {
        self.seconds() >= 5
    }
}

impl<O, R, S> Player<O, R, S>
where
    O: FnMut(u32) -> io::Result<Box<dyn Output>>,
    R: FnMut(Event),
    S: Fn(Say),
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
            self.keep_in_step();
        }
    }

    fn obey(&mut self, command: Command) {
        match command {
            Command::Songs(songs, seen) => {
                if songs.iter().all(|song| song.gone) && !self.playlist.is_empty() {
                    // A folder that can't be read for a moment is no reason to stop.
                    return;
                }
                let liked = self.is_liked();
                self.playlist.set_songs(songs, seen);
                self.ready = true;
                if self.is_liked() != liked {
                    // The site knew better.
                    (self.report)(Event::Liked(!liked));
                }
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
                if self.playlist.current().is_none() && !self.on_site {
                    self.failures = 0;
                    self.change_song(|player| player.playlist.next());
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
                self.change_song(Self::back);
                self.backwards = !self.on_site;
            }
            Command::Next => self.change_song(|player| player.forward(true)),
            Command::PlayPause => self.set_paused(!self.paused),
            Command::Like(song) => {
                let liked = self.tap(&song) == Some(Tap::Liked);
                self.set_tap(&song, Some(if liked { Tap::Neither } else { Tap::Liked }));
                self.leave_liked_for_good();
                // Like its own page, the site only hears of the song that is playing. Any other
                // tap reaches it when that song comes up again.
                if let Some(item) = self.site_song().filter(|item| item.path == song) {
                    (self.site)(Say::Like(item.offer.clone(), !liked));
                }
            }
            Command::Dislike(song) => {
                let tap = self.tap(&song);
                if tap == Some(Tap::Disliked) {
                    // The second half of a double tap.
                    return;
                }
                // Nobody can undo the one before any more.
                self.tell_dislike();
                self.set_tap(&song, Some(Tap::Disliked));
                let skip = self.current() == Some(&song);
                let item = self.site_song().filter(|item| item.path == song);
                let site = item.map(|item| (item.offer.clone(), Instant::now() + UNDO));
                self.undo = Some(Undo {
                    song,
                    tap,
                    left_liked: self.leave_liked_for_good(),
                    site,
                });
                (self.report)(Event::Disliked);
                if skip {
                    self.change_song(|player| player.forward(true));
                }
            }
            Command::Undo => {
                if let Some(undo) = self.undo.take() {
                    self.set_tap(&undo.song, undo.tap);
                    if undo.left_liked {
                        self.set_list(List::Liked);
                    }
                    self.change_song(|player| player.return_to(&undo.song));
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
                let fits = match self.site_song() {
                    Some(item) => list == List::All || item.is_liked(),
                    None => self.playlist.current_fits(),
                };
                if !fits {
                    self.change_song(|player| player.forward(true));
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
                if tap == Tap::Disliked && self.current() == Some(&song) {
                    // It began after it had been taken off the list. Nobody pressed a button
                    // of the player, so a pause goes on.
                    let paused = self.paused;
                    self.change_song(|player| player.forward(true));
                    if paused {
                        self.set_paused(true);
                    }
                }
            }
            Command::OfflineOnly(on) => self.offline_only = on,
            Command::Site(news) => self.hear(news),
        }
    }

    fn hear(&mut self, news: FromSite) {
        match news {
            FromSite::Online(online) => self.online = online,
            FromSite::Songs(mut songs, fresh) => {
                for (_, found) in &mut songs {
                    if let Some(tap) = self.playlist.new_tap(&found.path) {
                        (found.tap, found.own) = (tap, tap.is_some());
                    }
                }
                self.program.add(songs, fresh);
            }
            FromSite::Sound(offer, stream) => self.program.set_stream(&offer, stream),
            FromSite::Picture(offer, picture) => {
                if self.program.set_picture(&offer, picture.clone())
                    && let Some(item) = self.site_song()
                {
                    let path = item.path.clone();
                    (self.report)(Event::Artwork(path, picture));
                }
            }
            FromSite::Gone(offer) => self.program.give_up(&offer),
            FromSite::Saved(offer, saved) => {
                let keeping = if saved { Keeping::Saved } else { Keeping::No };
                self.program.set_keeping(&offer, keeping);
            }
            FromSite::Forget => {
                self.online = false;
                if let Some(undo) = &mut self.undo {
                    undo.site = None;
                }
                // What is playing goes on.
                self.on_site = false;
                self.program.clear();
                self.need = None;
            }
        }
    }

    /// What has to happen now and then, also during a pause.
    fn keep_in_step(&mut self) {
        let due = |undo: &Undo| {
            undo.site
                .as_ref()
                .is_some_and(|(_, at)| *at <= Instant::now())
        };
        if self.undo.as_ref().is_some_and(due) {
            self.tell_dislike();
        }
        self.offer_to_save();

        let nothing_to_play = self
            .notice
            .is_some_and(|notice| notice != Notice::NoSpeaker);
        let sound = if self.paused || self.song.is_none() && nothing_to_play {
            Some(Sound::Unneeded)
        } else if self.song.is_some() && self.output_missing.is_some() {
            Some(Sound::Missing)
        } else if self.song.as_ref().is_some_and(Playing::is_heard) {
            Some(Sound::Works)
        } else {
            // Between two songs or right after a start, which says nothing.
            self.sound
        };
        if self.sound != sound
            && let Some(news) = sound
        {
            self.sound = sound;
            (self.report)(Event::Sound(news));
        }

        let origin = match self.site_song() {
            None => Origin::Device,
            Some(_) if !self.online || !self.wants_site() => Origin::SiteEnds,
            Some(item) => match item.keeping {
                Keeping::New if !item.is_wanted() => Origin::Site,
                Keeping::No => Origin::Site,
                Keeping::New | Keeping::Asked => Origin::SiteNew,
                Keeping::Saved => Origin::SiteSaved,
            },
        };
        if self.origin != Some(origin) {
            self.origin = Some(origin);
            (self.report)(Event::Origin(origin));
        }
        let mut need = match self.wants_site() && self.online {
            true => self.program.need(!self.on_site || self.song.is_some()),
            // The song that is playing isn't cut.
            false => self.program.need_to_finish(),
        };
        // The next songs still arrive during a pause, but no more lists, however long it lasts.
        need.more &= !self.paused;
        if self.need.as_ref() != Some(&need) {
            self.need = Some(need.clone());
            (self.site)(Say::Need(need));
        }
    }

    /// Whether songs from the site are wanted at all.
    fn wants_site(&self) -> bool {
        // Without any songs on the device, there are no liked ones to play either.
        let fits = self.playlist.list() == List::All || self.playlist.is_empty();
        !self.offline_only && fits
    }

    /// The song of the site that is playing or about to.
    fn site_song(&self) -> Option<&Item> {
        self.program.current().filter(|_| self.on_site)
    }

    fn current(&self) -> Option<&Path> {
        match self.on_site {
            true => self.program.current().map(|item| item.path.as_path()),
            false => self.playlist.current(),
        }
    }

    fn tap(&self, song: &Path) -> Option<Tap> {
        if let Some(item) = self.site_song().filter(|item| item.path == song) {
            return item.tap;
        }
        let passed = || self.program.find(song).and_then(|n| self.program.tap(n));
        match self.playlist.new_tap(song) {
            Some(tap) => tap,
            None if self.playlist.has_file(song) => self.playlist.tap(song),
            // Its file may have been removed because of the tap.
            None => self.playlist.tap(song).or_else(passed),
        }
    }

    fn is_liked(&self) -> bool {
        let current = self.current();
        current.is_some_and(|song| self.tap(song) == Some(Tap::Liked))
    }

    /// Tells the site about a dislike that can't be undone any more.
    fn tell_dislike(&mut self) {
        if let Some((offer, _)) = self.undo.as_mut().and_then(|undo| undo.site.take()) {
            self.undo = None;
            self.program.leave_out(&offer);
            (self.site)(Say::Dislike(offer));
        }
    }

    /// Hands over a new song once somebody has really listened to it.
    fn offer_to_save(&mut self) {
        let Some(playing) = self.song.as_ref().filter(|_| self.on_site) else {
            return;
        };
        let listened = playing.seconds() >= LISTENED || playing.ended;
        let Some(item) = self.program.current_mut() else {
            return;
        };
        let wanted = listened || item.is_liked();
        let stream = item.stream.as_ref().filter(|stream| stream.is_whole());
        if item.is_wanted()
            && wanted
            && let Some(stream) = stream
        {
            let save = Save {
                offer: item.offer.clone(),
                path: item.path.clone(),
                stream: stream.clone(),
                picture: item.picture.clone(),
            };
            item.keeping = Keeping::Asked;
            (self.site)(Say::Save(Box::new(save)));
        }
    }

    /// Goes on to the next song, from the site if it has one ready. After a press it may take
    /// a moment.
    fn forward(&mut self, pressed: bool) {
        let usable = self.online && self.wants_site();
        let next = self
            .program
            .next()
            .filter(|n| usable && (self.program.is_ready(*n) || pressed && self.on_site));
        match next {
            Some(next) => self.go_to_site(next),
            None => self.go_to_device(Playlist::next),
        }
    }

    fn back(&mut self) {
        let usable = |n: &usize| self.wants_site() && (self.online || self.program.is_ready(*n));
        if self.on_site {
            match self.program.previous().filter(usable) {
                Some(previous) => self.go_to_site(previous),
                // Before the first one, the device played.
                None if self.playlist.current().is_some() => self.go_to_device(|_| {}),
                None => {}
            }
        } else {
            let last = self.program.last().filter(usable);
            match last.filter(|_| self.after_site) {
                Some(last) => self.go_to_site(last),
                None => {
                    self.after_site = false;
                    self.playlist.previous();
                }
            }
        }
    }

    /// Goes to a song after its dislike was undone.
    fn return_to(&mut self, song: &Path) {
        let site = self
            .program
            .find(song)
            .filter(|n| self.wants_site() && (self.online || self.program.is_ready(*n)));
        match site {
            Some(n) => self.go_to_site(n),
            None if self.playlist.has_file(song) => self.go_to_device(|list| list.go_to(song)),
            // It was never on this device, so whatever plays goes on from its beginning.
            None => {}
        }
    }

    fn go_to_site(&mut self, n: usize) {
        self.on_site = true;
        self.after_site = false;
        self.waiting = Instant::now() + PATIENCE;
        let open = self.undo.as_ref().and_then(|undo| undo.site.as_ref());
        let open = open.map(|(offer, _)| offer.id.as_str());
        for disliked in self.program.go_to(n, open) {
            (self.site)(Say::Dislike(disliked));
        }
    }

    fn go_to_device(&mut self, step: impl FnOnce(&mut Playlist)) {
        self.after_site = self.on_site;
        self.on_site = false;
        step(&mut self.playlist);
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
        // So that the site can be told later, whatever happens in between. But only if it is
        // certain that this is the song.
        if let Some(n) = self.program.find(song)
            && let Some(id) = self.program.id(n)
        {
            self.save(Change::SiteSong(id, song.to_owned()));
        }
        if self.tap(song) == Some(Tap::Disliked) && tap != Some(Tap::Disliked) {
            (self.site)(Say::Restore);
        }
        self.program.set_tap(song, tap);
        self.playlist.set_tap(song, tap);
        self.save(Change::Tap(song.to_owned(), tap));
        self.report_counts();
        if self.current() == Some(song) {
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
    fn change_song(&mut self, step: impl FnOnce(&mut Self)) {
        self.offer_to_save();
        step(self);
        self.backwards = false;
        self.song = None;
        self.silent = None;
        self.with_output(|output| output.clear());
        self.set_paused(false);
    }

    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if self.silent.take().is_some()
            && let Some(playing) = &mut self.song
        {
            // During a pause it is no trouble.
            playing.breaks -= 1;
        }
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
        if self.song.is_none() && self.on_site {
            if let Some(wait) = self.load_site_song() {
                return Ok(wait);
            }
        } else if self.song.is_none() && !self.load_song() {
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
            let seconds = playing.seconds();
            if let Some(progress) = &playing.progress
                && !match self.silent {
                    None => progress.can_go_on(),
                    // A little more would only be enough for the next stop.
                    Some(_) => progress.is_refilled(seconds),
                }
            {
                if !queued.is_zero() {
                    return Ok(queued.min(IDLE));
                }
                let since = *self.silent.get_or_insert_with(|| {
                    playing.breaks += 1;
                    Instant::now()
                });
                if playing.breaks > 1 || since.elapsed() >= PATIENCE {
                    println!("the rest of a song doesn't arrive in time");
                    // The next one would only do the same.
                    self.online = false;
                    self.give_up_site_song(false, Say::TooSlow);
                    return Ok(Duration::ZERO);
                }
                return Ok(IDLE);
            }
            self.silent = None;
            if let Some(samples) = playing.song.read() {
                output.push(samples);
                playing.samples += samples.len();
                if !playing.heard && self.on_site {
                    playing.heard = true;
                    self.tell_started();
                    return Ok(Duration::ZERO);
                }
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
        self.offer_to_save();
        self.song = None;
        if self.on_site {
            if heard {
                self.forward(false);
            } else {
                self.give_up_site_song(true, Say::Trouble);
            }
        } else if heard {
            self.failures = 0;
            self.backwards = false;
            self.forward(false);
        } else {
            println!("a song contains no sound, skipping it");
            self.skip_failed();
        }
        Ok(Duration::ZERO)
    }

    /// Opens the current song of the site. If it isn't there yet, returns how long to wait
    /// before looking again.
    fn load_site_song(&mut self) -> Option<Duration> {
        let late = self.waiting <= Instant::now();
        let usable = self.online && self.wants_site();
        let item = self.program.current();
        let Some(item) = item.filter(|item| item.is_ready() || usable && !late) else {
            self.give_up_site_song(false, Say::Trouble);
            return Some(Duration::ZERO);
        };
        let opened = match item.stream.as_ref().filter(|_| item.has_sound()) {
            Some(stream) => {
                Song::from_stream(stream).map(|(song, progress)| (song, Some(progress)))
            }
            None if item.has_file => match Song::open(&item.path) {
                Ok(song) => Ok((song, None)),
                Err(error) => {
                    // The site has it as well.
                    println!("downloading a song again: {error}");
                    if let Some(item) = self.program.current_mut() {
                        item.has_file = false;
                    }
                    self.waiting = Instant::now() + PATIENCE;
                    return Some(Duration::ZERO);
                }
            },
            None => return Some(IDLE),
        };
        let Ok((mut song, progress)) = opened else {
            println!("a song from the site can't be played");
            self.give_up_site_song(true, Say::Trouble);
            return Some(Duration::ZERO);
        };
        println!("playing a song from the site");
        (self.report)(Event::Song {
            path: item.path.clone(),
            details: item.offer.details.clone(),
            artwork: item.picture.clone().or_else(|| song.artwork.take()),
            liked: item.is_liked(),
        });
        self.set_notice(None);
        self.song = Some(Playing {
            song,
            progress,
            samples: 0,
            heard: false,
            ended: false,
            breaks: 0,
        });
        None
    }

    /// Leaves a song of the site that can't go on. If it is no good, it doesn't come again.
    fn give_up_site_song(&mut self, bad: bool, why: Say) {
        self.song = None;
        self.silent = None;
        if bad && let Some(offer) = self.program.current().map(|item| item.offer.clone()) {
            self.program.give_up(&offer);
        }
        (self.site)(why);
        // What is ready can still be played. Otherwise the device goes on.
        self.forward(false);
    }

    /// Reports the current song to the site, as its page does whenever it starts one.
    fn tell_started(&mut self) {
        if let Some(item) = self.site_song() {
            let tap = item.tap.filter(|_| item.own);
            (self.site)(Say::Started(item.offer.clone(), tap));
        }
    }

    /// Opens the current song. If that fails, moves on to another one and returns false.
    fn load_song(&mut self) -> bool {
        if self.playlist.current().is_none() {
            // A tap may have brought a song back, or the site has one.
            self.forward(false);
            if self.on_site {
                return false;
            }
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
                    progress: None,
                    samples: 0,
                    heard: false,
                    ended: false,
                    breaks: 0,
                });
                true
            }
            Err(error) => {
                self.after_site = false;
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
    use crate::testing::{Folder, JPEG, Mp3, TONE};

    /// Everything the player did, in order.
    #[derive(Clone, Debug, PartialEq)]
    enum Did {
        Song(String, bool),
        Playing(bool),
        Notice(Option<Notice>),
        Liked(bool),
        Artwork,
        Origin(Origin),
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
        sound: Option<Sound>,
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
        said: Receiver<Say>,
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
            let (say_to_site, said) = mpsc::channel();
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
                    let shared = &mut *reported.lock().unwrap();
                    let did = &mut shared.did;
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
                        Event::Artwork(..) => Did::Artwork,
                        Event::Origin(origin) => Did::Origin(origin),
                        Event::Sound(sound) => {
                            shared.sound = Some(sound);
                            return;
                        }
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
                move |say| {
                    let _ = say_to_site.send(say);
                },
            );
            for (name, data) in songs {
                folder.write(name, data);
            }
            let player = Self {
                controls,
                shared,
                saved,
                said,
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
            self.controls.songs(names.map(song).collect(), 0);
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
                assert!(start.elapsed() < Duration::from_secs(30), "no {what}");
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
        // Long enough that it isn't over by then.
        let player = Fixture::new("player-speaker", false, &[("a.mp3", TONE.repeat(60))]);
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
    fn it_says_whether_there_should_be_sound_and_is() {
        let player = Fixture::new("sound", true, &[("a", TONE.repeat(60))]);
        let sound = |wanted| {
            player.wait_for(&format!("{wanted:?}"), |shared| {
                shared.sound == Some(wanted)
            });
        };
        sound(Sound::Works);
        player.shared.lock().unwrap().broken = true;
        sound(Sound::Missing);
        player.controls.play_pause();
        sound(Sound::Unneeded);
        player.controls.play_pause();
        sound(Sound::Missing);
        {
            let mut shared = player.shared.lock().unwrap();
            // The queue only fills up again if the speaker takes its time.
            (shared.broken, shared.listening) = (false, false);
        }
        sound(Sound::Works);
    }

    #[test]
    fn a_song_that_gets_stuck_gives_way_to_the_device() {
        let player = Fixture::new("stuck", true, &[("a", song("a"))]);
        player.next_song();
        let offer = Offer::test("7", "Net", "Ann", false);
        let found = Found {
            path: player.path("Net.mp3"),
            on_device: false,
            tap: Some(Tap::Liked),
            own: true,
            unknown: false,
            has_file: false,
            can_wait: false,
        };
        player.controls.site(FromSite::Online(true));
        let songs = vec![(offer.clone(), found)];
        player.controls.site(FromSite::Songs(songs, true));
        // Two thirds of a song, and then nothing more.
        let stream = Arc::new(Stream::default());
        stream.push(&TONE.repeat(70));
        player
            .controls
            .site(FromSite::Sound(offer.clone(), stream.clone()));
        player.wait_for("song of the site", |shared| {
            shared.did.contains(&Did::Song("Net".into(), false))
        });
        let start = Instant::now();
        let said = |wanted: &dyn Fn(&Say) -> bool| {
            while !wanted(&player.said.recv_timeout(Duration::from_secs(10)).unwrap()) {}
        };
        // It takes the tap along that the site hasn't heard of.
        said(
            &|say| matches!(say, Say::Started(song, Some(Tap::Liked)) if Arc::ptr_eq(song, &offer)),
        );
        said(&|say| matches!(say, Say::TooSlow));
        assert!(start.elapsed() < Duration::from_secs(8));
        player.expect(&Did::Song("Net".into(), false));
        assert_eq!(player.next_song(), "a");
        // The unfinished song isn't handed over to be saved, although it is liked.
        assert!(
            !player
                .said
                .try_iter()
                .any(|say| matches!(say, Say::Save(_)))
        );
    }

    /// Songs 1, 2, … of the site, called "Net 1", "Net 2", … Each lasts a minute.
    fn site_songs(player: &Fixture, count: usize) -> Vec<Arc<Offer>> {
        let offers: Vec<_> = (1..=count)
            .map(|n| Offer::test(&n.to_string(), &format!("Net {n}"), "Ann", false))
            .collect();
        let songs = offers.iter().map(|offer| {
            let found = Found {
                path: format!("net{}.mp3", offer.id).into(),
                on_device: true,
                tap: None,
                own: false,
                unknown: false,
                has_file: false,
                can_wait: false,
            };
            (offer.clone(), found)
        });
        player.controls.site(FromSite::Online(true));
        player.controls.site(FromSite::Songs(songs.collect(), true));
        for offer in &offers {
            send_sound(player, offer);
        }
        offers
    }

    #[test]
    fn a_song_that_is_here_already_is_not_downloaded() {
        let songs = [("a", song("a")), ("here", song("here"))];
        let player = Fixture::new("here", true, &songs);
        player.next_song();
        let offers: Vec<_> = ["Here", "Lost", "New"]
            .map(|title| Offer::test(title, title, "Ann", false))
            .into();
        let found = |name: &str, has_file, can_wait| Found {
            path: player.path(name),
            on_device: has_file,
            tap: None,
            own: false,
            unknown: false,
            has_file,
            can_wait,
        };
        let found = [
            found("here", true, false),
            // The library is wrong about this one.
            found("lost", true, false),
            found("new", false, true),
        ];
        player.controls.site(FromSite::Online(true));
        let list = offers.iter().cloned().zip(found).collect();
        player.controls.site(FromSite::Songs(list, true));
        // It has the title that the site gives it, and the site hears that it plays.
        player.expect(&Did::Song("Here".into(), false));
        let asked = |wanted: &dyn Fn(&Say) -> bool| loop {
            let say = player.said.recv_timeout(Duration::from_secs(20)).unwrap();
            if let Say::Need(need) = &say {
                let here = |song| Arc::ptr_eq(song, &offers[0]);
                assert!(!need.songs.iter().any(here));
            }
            if wanted(&say) {
                break;
            }
        };
        asked(&|say| matches!(say, Say::Started(song, None) if Arc::ptr_eq(song, &offers[0])));
        // Without its file, a song is downloaded after all.
        asked(&|say| {
            let lost = |song| Arc::ptr_eq(song, &offers[1]);
            matches!(say, Say::Need(need) if need.songs.iter().any(lost))
        });
        send_sound(&player, &offers[1]);
        send_sound(&player, &offers[2]);
        player.expect(&Did::Song("Lost".into(), false));
        player.expect(&Did::Song("New".into(), false));
        player.expect(&Did::Song("a".into(), false));
        // Nobody likes the new one, and there are liked songs to download first.
        let said: Vec<_> = player.said.try_iter().collect();
        assert!(!said.iter().any(|say| matches!(say, Say::Save(_))));
    }

    #[test]
    fn a_removed_song_never_plays_but_its_dislike_can_be_taken_back() {
        let player = Fixture::new("removed", true, &[("a", song("a"))]);
        let entry = |name: &str, tap, gone| Entry {
            path: player.path(name),
            title: name.into(),
            tap,
            gone,
            ..Entry::default()
        };
        let songs = vec![
            entry("a", None, false),
            entry("b", Some(Tap::Disliked), true),
        ];
        player.controls.songs(songs, 0);
        player.controls.show(Tap::Disliked);
        player.expect(&Did::Listed(Tap::Disliked, vec!["b".into()]));
        player.said.try_iter().for_each(drop);
        player.controls.put(player.path("b"), Tap::Neither);
        player.wait_for_songs(8);
        assert!(player.titles().iter().all(|title| title == "a"));
        assert!(
            player
                .said
                .try_iter()
                .any(|say| matches!(say, Say::Restore))
        );
        assert!(
            player
                .saved()
                .iter()
                .any(|change| change.contains("Neither"))
        );
    }

    fn send_sound(player: &Fixture, offer: &Arc<Offer>) {
        let stream = Arc::new(Stream::default());
        stream.push(&TONE.repeat(60));
        stream.finish(crate::stream::End::Whole);
        player.controls.site(FromSite::Sound(offer.clone(), stream));
    }

    #[test]
    fn a_connection_that_is_too_slow_stops_the_music_only_once() {
        let player = Fixture::new("slow", true, &[("a", song("a"))]);
        player.next_song();
        let offers = site_songs(&player, 1);
        player.next_song();
        let found = Found {
            path: "slow.mp3".into(),
            on_device: true,
            tap: None,
            own: false,
            unknown: false,
            has_file: false,
            can_wait: false,
        };
        let slow = Offer::test("9", "Slow", "Ann", false);
        let songs = vec![(slow.clone(), found)];
        player.controls.site(FromSite::Songs(songs, false));
        let stream = Arc::new(Stream::default());
        stream.push(&TONE.repeat(70));
        player.controls.site(FromSite::Sound(slow, stream.clone()));
        player.wait_for("slow song", |shared| {
            shared.did.contains(&Did::Song("Slow".into(), false))
        });
        let samples = || player.shared.lock().unwrap().samples;
        let rest = || {
            let mut before = 0;
            for _ in 0..20 {
                if before == samples() {
                    return before;
                }
                before = samples();
                thread::sleep(Duration::from_millis(400));
            }
            panic!("it never stops");
        };
        let stopped = rest();
        // A little more isn't enough to go on.
        stream.push(&TONE.repeat(3));
        assert_eq!(rest(), stopped);
        stream.push(&TONE.repeat(30));
        thread::sleep(Duration::from_millis(300));
        assert!(samples() > stopped);
        // The second time it goes on with the device at once.
        player.expect(&Did::Song("Slow".into(), false));
        let start = Instant::now();
        assert_eq!(player.next_song(), "a");
        assert!(start.elapsed() < PATIENCE - Duration::from_secs(2));
        let said: Vec<_> = player.said.try_iter().collect();
        assert!(said.iter().any(|say| matches!(say, Say::TooSlow)));
        drop(offers);
    }

    #[test]
    fn a_dislike_is_not_told_while_it_can_be_undone() {
        let player = Fixture::new("dislike-back-skip", false, &[("a", song("a"))]);
        player.next_song();
        let offers = site_songs(&player, 5);
        let wait = || thread::sleep(Duration::from_millis(250));
        wait();
        player.controls.next();
        player.controls.next();
        wait();
        player.controls.dislike("net2.mp3".into());
        wait();
        player.controls.previous();
        // It isn't kept in memory so far back.
        send_sound(&player, &offers[0]);
        wait();
        player.controls.next();
        wait();
        player.controls.undo();
        send_sound(&player, &offers[1]);
        wait();
        let titles = player.titles();
        let expected = ["Net 1", "Net 2", "Net 3", "Net 1", "Net 3", "Net 2"];
        assert_eq!(titles, expected);
        let told = || {
            let said = player.said.try_iter();
            said.filter(|say| matches!(say, Say::Dislike(_))).count()
        };
        assert_eq!(told(), 0);
        // Without Undo it is told, once.
        player.controls.dislike("net2.mp3".into());
        wait();
        player.controls.previous();
        wait();
        player.controls.next();
        thread::sleep(UNDO);
        assert_eq!(told(), 1);
    }

    #[test]
    fn a_pause_asks_for_nothing_more() {
        let player = Fixture::new("pause-asks", false, &[("a", song("a"))]);
        player.next_song();
        player.controls.site(FromSite::Online(true));
        thread::sleep(Duration::from_millis(250));
        let needs = || {
            let said = player.said.try_iter();
            let needs = said.filter_map(|say| match say {
                Say::Need(need) => Some(need.more),
                _ => None,
            });
            needs.collect::<Vec<_>>()
        };
        assert_eq!(needs(), [false, true]);
        player.controls.play_pause();
        thread::sleep(Duration::from_millis(250));
        assert_eq!(needs(), [false]);
        // A list that was on its way.
        player.controls.site(FromSite::Songs(Vec::new(), true));
        thread::sleep(Duration::from_millis(250));
        assert_eq!(needs(), [false; 0]);
        player.controls.play_pause();
        thread::sleep(Duration::from_millis(250));
        assert_eq!(needs(), [true]);
    }

    #[test]
    fn a_pause_does_not_ask_for_songs_that_are_no_longer_planned() {
        let player = Fixture::new("pause-list", false, &[("a", song("a"))]);
        player.next_song();
        let needs = || {
            thread::sleep(Duration::from_millis(250));
            let ids = |need: Need| need.songs.iter().map(|song| song.id.clone()).collect();
            let said = player.said.try_iter().filter_map(|say| match say {
                Say::Need(need) => Some(ids(need)),
                _ => None,
            });
            said.last() as Option<Vec<String>>
        };
        let songs = |ids: [&str; 2]| {
            let songs = ids.map(|id| {
                let offer = Offer::test(id, id, "Ann", false);
                let found = Found::unknown(&crate::relay::wanted(&offer));
                (offer, found)
            });
            player.controls.site(FromSite::Songs(songs.to_vec(), true));
            songs.map(|(offer, _)| offer)
        };
        player.controls.site(FromSite::Online(true));
        songs(["1", "2"]);
        assert_eq!(needs().unwrap(), ["1", "2"]);
        player.controls.play_pause();
        assert_eq!(needs().unwrap(), ["1", "2"]);
        let [gone, _] = songs(["3", "4"]);
        assert_eq!(needs().unwrap(), ["3", "4"]);
        player.controls.site(FromSite::Gone(gone));
        assert_eq!(needs().unwrap(), ["4"]);
        // Then nothing at all is asked for any more.
        player.controls.site(FromSite::Online(false));
        assert_eq!(needs().unwrap(), [""; 0]);
    }

    #[test]
    fn a_tap_is_only_tied_to_a_song_of_the_site_if_its_file_is_certain() {
        let player = Fixture::new("unknown", true, &[("a", song("a"))]);
        player.next_song();
        let offers = ["1", "2"].map(|id| Offer::test(id, &format!("Net {id}"), "Ann", false));
        let mut songs = offers.each_ref().map(|offer| {
            let found = Found::unknown(&crate::relay::wanted(offer));
            (offer.clone(), found)
        });
        songs[1].1.unknown = false;
        let paths = songs.each_ref().map(|(_, found)| found.path.clone());
        player.controls.site(FromSite::Online(true));
        player.controls.site(FromSite::Songs(songs.to_vec(), true));
        offers.iter().for_each(|offer| send_sound(&player, offer));
        for (n, path) in paths.iter().enumerate() {
            // The song of the device may start once more before the site takes over.
            let mut title = player.next_song();
            while title == "a" {
                title = player.next_song();
            }
            assert_eq!(title, format!("Net {}", n + 1));
            player.controls.put(path.clone(), Tap::Liked);
        }
        thread::sleep(Duration::from_millis(250));
        let saved: Vec<_> = player.saved.try_iter().collect();
        for path in &paths {
            assert!(saved.contains(&Change::Tap(path.clone(), Some(Tap::Liked))));
        }
        let tied = saved.iter().filter_map(|change| match change {
            Change::SiteSong(id, path) => Some((id.as_str(), path)),
            _ => None,
        });
        assert_eq!(tied.collect::<Vec<_>>(), [("2", &paths[1])]);
    }

    #[test]
    fn a_dislike_that_is_taken_back_is_mentioned_to_the_site() {
        let player = Fixture::new("restore", false, &[("a", song("a")), ("b", song("b"))]);
        let restores = || {
            thread::sleep(Duration::from_millis(250));
            let said = player.said.try_iter();
            said.filter(|say| matches!(say, Say::Restore)).count()
        };
        let song = player.path("a");
        player.controls.put(song.clone(), Tap::Liked);
        player.controls.put(song.clone(), Tap::Disliked);
        assert_eq!(restores(), 0);
        player.controls.put(song.clone(), Tap::Neither);
        assert_eq!(restores(), 1);
        player.controls.put(song.clone(), Tap::Disliked);
        player.controls.put(song, Tap::Liked);
        assert_eq!(restores(), 1);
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
        player.controls.songs(songs.clone(), 0);
        player.wait_for("list", |shared| {
            shared.did.contains(&Did::List(List::Liked))
        });
        let early = player.shared.lock().unwrap().did.clone();
        assert!(!early.contains(&Did::Shuffle(true)));
        player.expect(&Did::List(List::Liked));
        assert_eq!(player.next_song(), "b");
        assert_eq!(player.saved(), ["Shuffle(false)", "List(Liked)"]);

        // The library was away for a while and says once more what it has.
        player.controls.songs(songs, 0);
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
        player.controls.songs(vec![known.clone()], 0);
        player.expect(&Did::Listed(Tap::Liked, vec!["a".into()]));
        // It isn't sent again to a page that has it.
        player.controls.songs(vec![known], 0);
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
