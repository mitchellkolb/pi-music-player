//! Connects the player with the music site, on threads of its own.
//!
//! `relay` decides everything. Here is only what takes time: requests, downloads and files.
//! Every kind of work has one thread, so none of it can pile up or hold up the rest.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    account::{Attempts, Login, Private},
    library::Change,
    marks::{Found, Wanted},
    missing::Missing,
    player::{Controls, FromSite, Save, Say},
    relay::{self, Do, Event, Relay, State, Talk},
    shelf,
    site::{Client, Offer, Trouble},
    storage,
    stream::Stream,
};

/// What the screen shows about the site.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    /// Whether this device knows a site at all.
    pub available: bool,
    /// Enough of the email to recognize it. Empty without a login.
    pub email: String,
    /// Whether the login was typed on the screen and there is another one to go back to.
    pub has_original: bool,
    pub state: State,
    /// The login that was typed on the screen can't be read. No other one is used instead.
    pub unreadable: bool,
    /// The last change couldn't be saved.
    pub unsaved: bool,
}

#[derive(Debug)]
pub enum Show {
    Account(View),
    /// Whether there is too little room for new songs.
    Full(bool),
}

#[derive(Debug)]
pub enum Press {
    OfflineOnly(bool),
    Enter(Login),
    UseOriginal,
    /// Somebody allows one try, although the login may have been refused before.
    TryOnce,
    LookForRoom,
}

enum Message {
    Press(Press),
    Say(Say),
    Found(u64, Vec<Found>),
    Restorable(u64, Option<Wanted>),
    Missing(u64, Option<Missing>),
    /// From one of the threads here. The number says for which login it was working.
    Done(u64, Event),
    Saved(Arc<Offer>, bool),
    Full(bool),
}

/// Sends messages to the part that uses the site. Every call returns at once.
#[derive(Clone)]
pub struct Online(Sender<Message>);

impl Online {
    pub fn press(&self, press: Press) {
        self.send(Message::Press(press));
    }

    pub fn say(&self, say: Say) {
        self.send(Message::Say(say));
    }

    /// The answer of the library to the question with this number.
    pub fn found(&self, number: u64, songs: Vec<Found>) {
        self.send(Message::Found(number, songs));
    }

    pub fn restorable(&self, number: u64, song: Option<Wanted>) {
        self.send(Message::Restorable(number, song));
    }

    pub fn missing(&self, number: u64, song: Option<Missing>) {
        self.send(Message::Missing(number, song));
    }

    fn send(&self, message: Message) {
        // The other end only stops when the whole app does.
        let _ = self.0.send(message);
    }
}

/// Everything that is waiting to be heard. Needed before the player exists, which `start` uses.
pub struct Inbox(Receiver<Message>);

#[cfg(test)]
impl Inbox {
    /// What was pressed on the account pages, for the tests of the screen.
    pub fn pressed(&self) -> Vec<String> {
        let pressed = self.0.try_iter().filter_map(|message| match message {
            Message::Press(Press::Enter(login)) => {
                Some(format!("enter {} {}", login.email, login.password))
            }
            Message::Press(Press::UseOriginal) => Some("original".into()),
            Message::Press(Press::TryOnce) => Some("try".into()),
            _ => None,
        });
        pressed.collect()
    }
}

pub fn prepare() -> (Online, Inbox) {
    let (sender, inbox) = mpsc::channel();
    (Online(sender), Inbox(inbox))
}

pub struct Setup {
    /// Holds the site description and the login.
    pub private: Option<Private>,
    /// Where new songs are saved.
    pub songs: PathBuf,
    /// So many bytes always stay free on that disk.
    pub keep_free: u64,
    pub controls: Controls,
    pub save: Sender<Change>,
}

/// Starts using the site, if there is one.
pub fn start(online: &Online, inbox: Inbox, setup: Setup, show: impl FnMut(Show) + Send + 'static) {
    let online = online.clone();
    thread::spawn(move || run(&online, &inbox.0, setup, show));
}

/// A piece of work, for which login it is, and with whose session.
struct Job<T> {
    number: u64,
    client: Arc<Client>,
    work: T,
}

enum Shelf {
    Save(Box<Save>),
    LookForRoom,
}

/// The threads that do the work, one for each kind.
struct Lanes {
    talk: Sender<Job<(Talk, Login)>>,
    sound: Sender<Job<(Arc<Offer>, Arc<Stream>)>>,
    pictures: Sender<Job<Arc<Offer>>>,
    /// Liked songs that aren't here yet.
    looks: Sender<Job<(Missing, Arc<Stream>)>>,
    /// Reads the page with the favorites, or takes back this dislike there.
    favorites: Sender<Job<Option<Wanted>>>,
    shelf: Sender<Shelf>,
}

fn lane<T: Send + 'static>(mut work: impl FnMut(T) + Send + 'static) -> Sender<T> {
    let (sender, jobs) = mpsc::channel();
    thread::spawn(move || jobs.iter().for_each(&mut work));
    sender
}

impl Lanes {
    fn start(online: &Online, setup: &Setup, private: &Private) -> Self {
        let done = |online: &Online| {
            let online = online.clone();
            move |number, event| online.send(Message::Done(number, event))
        };
        let private = private.clone();
        let talked = done(online);
        let talk = lane(move |job: Job<(Talk, Login)>| {
            let (talk, login) = job.work;
            talked(
                job.number,
                talk_to_site(&job.client, &private, talk, &login),
            );
        });
        let fetched = done(online);
        let sound = lane(move |job: Job<(Arc<Offer>, Arc<Stream>)>| {
            let (offer, stream) = job.work;
            let result = job.client.audio(&offer, &stream);
            fetched(job.number, Event::Fetched(offer, result));
        });
        let looked = done(online);
        let shelf_too = online.clone();
        let looks = lane(move |job: Job<(Missing, Arc<Stream>)>| {
            let (missing, stream) = job.work;
            let path = missing.path.clone();
            let result = job.client.missing(&missing, &stream);
            let found = result.as_ref().ok().cloned().flatten();
            looked(job.number, Event::Looked(missing, result));
            if let Some(offer) = found {
                let save = Save {
                    offer,
                    path,
                    stream,
                    picture: None,
                };
                shelf_too.say(Say::Save(Box::new(save)));
            }
        });
        let controls = setup.controls.clone();
        let pictures = lane(move |job: Job<Arc<Offer>>| {
            if let Some(picture) = job.client.artwork(&job.work) {
                controls.site(FromSite::Picture(job.work, picture));
            }
        });
        let read = done(online);
        let favorites = lane(move |job: Job<Option<Wanted>>| {
            let event = match job.work {
                None => Event::Favorites(job.client.favorites()),
                Some(song) => {
                    let result = job.client.restore(&song.id);
                    Event::Restored(song, result)
                }
            };
            read(job.number, event);
        });
        let (folder, keep_free) = (setup.songs.clone(), setup.keep_free);
        let (save, online) = (setup.save.clone(), online.clone());
        let mut clean = false;
        let shelf = lane(move |work: Shelf| {
            if !clean {
                shelf::clean_up(&folder);
                clean = true;
            }
            let free = storage::space(&folder).map(|space| space.free);
            let is_full = |more| free.as_ref().is_ok_and(|free| *free < keep_free + more);
            match work {
                Shelf::LookForRoom => online.send(Message::Full(is_full(0))),
                Shelf::Save(song) => {
                    let full = is_full(song.stream.len() as u64);
                    online.send(Message::Full(full));
                    let saved = !full && put_on_shelf(&song, &folder, &save);
                    online.send(Message::Saved(song.offer, saved));
                }
            }
        });
        Self {
            talk,
            sound,
            pictures,
            looks,
            favorites,
            shelf,
        }
    }
}

fn put_on_shelf(song: &Save, folder: &Path, save: &Sender<Change>) -> bool {
    let offer = &song.offer;
    let new = shelf::New {
        id: &offer.id,
        details: &offer.details,
        seconds: offer.seconds,
        artwork: song.picture.as_deref(),
        stream: &song.stream,
    };
    let path = shelf::inside(folder, &song.path);
    let result = path.ok_or_else(|| io::Error::other("the name is no good"));
    match result.and_then(|path| shelf::save(&new, &path)) {
        Ok(()) => {
            println!("songs: a new one is saved");
            let wanted = relay::wanted(offer);
            let album = offer.details.album.clone();
            let _ = save.send(Change::NewSong(wanted, album, song.path.clone()));
            true
        }
        Err(error) => {
            println!("songs: a new one can't be saved: {}", error.kind());
            false
        }
    }
}

fn talk_to_site(client: &Client, private: &Private, talk: Talk, login: &Login) -> Event {
    let nothing = |result: Result<(), Trouble>| Event::Said(result.map(|()| Vec::new()));
    let like = |offer: &Offer, like| {
        client
            .like(offer, like)
            .inspect(|()| offer.liked.store(like, Ordering::Relaxed))
    };
    match talk {
        Talk::SignIn(attempts) => {
            let mut sent = false;
            // On the disk first. Otherwise a wrong password could be sent again and again by an
            // app that keeps being killed.
            let result = client.sign_in(login, || {
                sent = private.remember(login, attempts).is_ok();
                sent
            });
            Event::Signed(result, sent)
        }
        Talk::Alive => nothing(client.alive()),
        Talk::Songs => Event::Said(client.songs()),
        Talk::Started(offer) => nothing(client.started(&offer)),
        Talk::Like(offer, on) => nothing(like(&offer, on)),
        Talk::Dislike(offer) => {
            // A dislike only takes back the like on this site, so that has to go first.
            let first = match offer.is_liked() {
                true => like(&offer, false),
                false => Ok(()),
            };
            nothing(first.and_then(|()| client.dislike(&offer)))
        }
    }
}

fn run(online: &Online, inbox: &Receiver<Message>, setup: Setup, mut show: impl FnMut(Show)) {
    let private = setup.private.clone();
    let about = private.as_ref().and_then(Private::site).map(Arc::new);
    let (Some(private), Some(about)) = (private, about) else {
        println!("online: no site is set up on this device");
        show(Show::Account(View::default()));
        // Nobody has to know that nobody listens.
        inbox.iter().for_each(drop);
        return;
    };
    let lanes = Lanes::start(online, &setup, &private);
    let mut relay = Relay::new(Instant::now());
    relay.can_restore = about.can_restore();
    relay.can_look = about.missing.is_some();
    if cfg!(test) {
        relay.played = Duration::from_secs(3);
    }
    let mut number = 0;
    let mut client = Arc::new(Client::new(about.clone()));
    let mut login = None;
    let mut view = View {
        available: true,
        ..View::default()
    };
    let mut full = None;
    // The switch is known a moment later, and nothing may be sent before that.
    let mut known = false;
    loop {
        let wait = match relay.wake() {
            Some(at) => at.saturating_duration_since(Instant::now()),
            None => Duration::MAX,
        };
        let message = match inbox.recv_timeout(wait) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut read_login = false;
        let event = match message {
            None => None,
            // Whoever is signed in, the song is here now.
            Some(Message::Saved(offer, saved)) => Some(Event::Saved(offer, saved)),
            Some(Message::Say(say)) => Some(Event::Player(say)),
            Some(Message::Found(number, songs)) => Some(Event::Found(number, songs)),
            Some(Message::Restorable(number, song)) => Some(Event::Restorable(number, song)),
            Some(Message::Missing(number, song)) => Some(Event::Missing(number, song)),
            // The rest belongs to a login that isn't used any more.
            Some(Message::Done(of, event)) => (of == number).then_some(event),
            Some(Message::Full(now)) => {
                if full != Some(now) || now {
                    full = Some(now);
                    show(Show::Full(now));
                }
                Some(Event::Full(now))
            }
            Some(Message::Press(Press::LookForRoom)) => {
                let _ = lanes.shelf.send(Shelf::LookForRoom);
                None
            }
            Some(Message::Press(Press::OfflineOnly(on))) => {
                read_login = !known;
                known = true;
                Some(Event::OfflineOnly(on))
            }
            // The second of two quick taps would be another try.
            Some(Message::Press(Press::TryOnce)) if view.state != State::Lost => None,
            Some(Message::Press(press)) => {
                let result = match press {
                    // Somebody wants this one to be tried, even if it was refused before. But
                    // only if it is the one from now on.
                    Press::Enter(login) => private.enter(&login).inspect(|()| {
                        if let Err(error) = private.remember(&login, Attempts::default()) {
                            eprintln!("online: {error}");
                        }
                    }),
                    Press::TryOnce => login
                        .as_ref()
                        .map_or(Ok(()), |login| private.remember(login, Attempts::default())),
                    _ => private.use_original(),
                };
                if let Err(error) = &result {
                    eprintln!("online: the account can't be saved: {error}");
                }
                view.unsaved = result.is_err();
                read_login = known;
                None
            }
        };
        let mut todo = relay.step(event, Instant::now());
        if read_login {
            number += 1;
            client.retire();
            client = Arc::new(Client::new(about.clone()));
            let found = private.login();
            view.unreadable = found.is_err();
            let found = found.unwrap_or_else(|error| {
                let kind = error.kind();
                eprintln!("online: the account that was entered can't be read: {kind}");
                None
            });
            view.email = found
                .as_ref()
                .map_or_else(String::new, |(login, _)| login.hint());
            let entered = view.unreadable || found.as_ref().is_some_and(|(_, entered)| *entered);
            view.has_original = entered && private.has_original();
            login = found.map(|(login, _)| login);
            let known = login
                .as_ref()
                .map(|login: &Login| (login.owner(), private.attempts(login)));
            todo.extend(relay.step(Some(Event::Login(known)), Instant::now()));
            show(Show::Account(view.clone()));
        }
        for work in todo {
            let client = client.clone();
            // The threads only stop when the whole app does.
            match work {
                Do::Talk(talk) => {
                    if let Some(login) = login.clone() {
                        let work = (talk, login);
                        let _ = lanes.talk.send(Job {
                            number,
                            client,
                            work,
                        });
                    }
                }
                Do::Fetch(offer, stream) => {
                    let work = (offer, stream);
                    let _ = lanes.sound.send(Job {
                        number,
                        client,
                        work,
                    });
                }
                Do::Picture(work) => {
                    let _ = lanes.pictures.send(Job {
                        number,
                        client,
                        work,
                    });
                }
                Do::Look(missing, stream) => {
                    let work = (missing, stream);
                    let _ = lanes.looks.send(Job {
                        number,
                        client,
                        work,
                    });
                }
                Do::Favorites => {
                    let work = None;
                    let _ = lanes.favorites.send(Job {
                        number,
                        client,
                        work,
                    });
                }
                Do::Restore(song) => {
                    let work = Some(song);
                    let _ = lanes.favorites.send(Job {
                        number,
                        client,
                        work,
                    });
                }
                Do::Save(song) => {
                    let _ = lanes.shelf.send(Shelf::Save(song));
                }
                Do::LookForRoom => {
                    let _ = lanes.shelf.send(Shelf::LookForRoom);
                }
                Do::Tell(news) => setup.controls.site(news),
                Do::Keep(change) => {
                    let _ = setup.save.send(change);
                }
                Do::Remember(attempts) => {
                    if let Some(login) = &login
                        && let Err(error) = private.remember(login, attempts)
                    {
                        eprintln!("online: {error}");
                    }
                }
                Do::Show(state) => {
                    view.state = state;
                    show(Show::Account(view.clone()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        process::{Command, Stdio},
        sync::{Mutex, MutexGuard},
    };

    use super::*;
    use crate::{
        account::Verdict,
        audio::Output,
        fake_site::{EMAIL, FakeSite, Mood, PASSWORD, song},
        keeper::{self, News},
        library::Library,
        player::{self, Event as Played, Origin},
        playlist::{Entry, List, Tap},
        relay::BETWEEN_LISTS,
        testing::{Folder, Mp3, TONE},
    };

    const CHILD: &str = "PI_MUSIC_TEST_ONLINE";

    /// A speaker that takes as long as a real one, and notices when it runs dry.
    struct Speaker {
        rate: u32,
        left: Duration,
        paused: bool,
        updated: Instant,
        seen: Arc<Mutex<Seen>>,
    }

    impl Output for Speaker {
        fn rate(&self) -> u32 {
            self.rate
        }

        fn push(&mut self, samples: &[f32]) {
            self.left += Duration::from_secs_f64(samples.len() as f64 / 2.0 / 44_100.0);
        }

        fn queued(&mut self) -> io::Result<Duration> {
            let passed = self.updated.elapsed();
            self.updated = Instant::now();
            if !self.paused {
                if passed > self.left {
                    let mut seen = self.seen.lock().unwrap();
                    seen.silence += passed - self.left;
                    seen.longest += passed - self.left;
                } else {
                    self.seen.lock().unwrap().longest = Duration::ZERO;
                }
                self.left = self.left.saturating_sub(passed);
            }
            Ok(self.left)
        }

        fn set_paused(&mut self, paused: bool) -> io::Result<()> {
            self.queued()?;
            self.paused = paused;
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            self.left = Duration::ZERO;
            Ok(())
        }

        fn drain(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What the screen and the speaker have got.
    #[derive(Default)]
    struct Seen {
        titles: Vec<String>,
        song: PathBuf,
        liked: bool,
        artwork: bool,
        origins: Vec<Origin>,
        songs: Vec<Entry>,
        view: View,
        full: Vec<bool>,
        silence: Duration,
        /// The silence that isn't over yet.
        longest: Duration,
    }

    /// The whole player without its screen.
    struct Radio {
        controls: Controls,
        online: Online,
        save: Sender<Change>,
        seen: Arc<Mutex<Seen>>,
    }

    impl Radio {
        fn start(folder: &Path, keep_free: u64) -> Self {
            let seen = Arc::new(Mutex::new(Seen::default()));
            let (online, inbox) = prepare();
            let (save, changes) = mpsc::channel();
            let (speaker, screen, say) = (seen.clone(), seen.clone(), online.clone());
            let controls = player::start(
                move |rate| {
                    Ok(Box::new(Speaker {
                        rate,
                        left: Duration::ZERO,
                        paused: false,
                        updated: Instant::now(),
                        seen: speaker.clone(),
                    }))
                },
                move |event| {
                    let mut seen = screen.lock().unwrap();
                    match event {
                        Played::Song {
                            path,
                            details,
                            artwork,
                            liked,
                        } => {
                            seen.titles.push(details.title);
                            seen.song = path;
                            seen.liked = liked;
                            seen.artwork = artwork.is_some();
                        }
                        Played::Artwork(..) => seen.artwork = true,
                        Played::Liked(liked) => seen.liked = liked,
                        Played::Origin(origin) => seen.origins.push(origin),
                        _ => {}
                    }
                },
                save.clone(),
                move |news| say.say(news),
            );
            let setup = Setup {
                private: Some(Private::test(&folder.join("private"))),
                songs: folder.join("songs"),
                keep_free,
                controls: controls.clone(),
                save: save.clone(),
            };
            let screen = seen.clone();
            super::start(&online, inbox, setup, move |show| {
                let mut seen = screen.lock().unwrap();
                match show {
                    Show::Account(view) => seen.view = view,
                    Show::Full(full) => seen.full.push(full),
                }
            });
            let (buttons, site, library) = (controls.clone(), online.clone(), seen.clone());
            let folder = folder.to_owned();
            thread::spawn(move || {
                let file = folder.join("library.db");
                keeper::run(folder.join("songs"), file, &changes, |news| match news {
                    News::Settings(settings) => {
                        buttons.start_with(settings.list, settings.shuffle);
                        buttons.offline_only(settings.offline_only);
                        site.press(Press::OfflineOnly(settings.offline_only));
                    }
                    News::Songs(songs, taps) => {
                        library.lock().unwrap().songs = songs.clone();
                        buttons.songs(songs, taps);
                    }
                    News::Found(number, songs) => site.found(number, songs),
                    News::Restorable(number, song) => site.restorable(number, song),
                    News::Missing(number, song) => site.missing(number, song),
                    _ => {}
                })
            });
            Self {
                controls,
                online,
                save,
                seen,
            }
        }

        fn seen(&self) -> MutexGuard<'_, Seen> {
            self.seen.lock().unwrap()
        }

        fn wait_for(&self, what: &str, seconds: u64, done: impl Fn(&Seen) -> bool) {
            let start = Instant::now();
            while !done(&self.seen()) {
                let time = start.elapsed();
                assert!(time < Duration::from_secs(seconds), "no {what}");
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn wait_for_title(&self, title: &str) {
            self.wait_for(title, 20, |seen| {
                seen.titles.last().is_some_and(|last| last == title)
            });
        }

        fn tap(&self, title: &str) -> Option<Tap> {
            let seen = self.seen();
            let song = seen.songs.iter().find(|song| song.title == title);
            song.and_then(|song| song.tap)
        }
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A device with two songs and an account.
    fn device(name: &str, site: &FakeSite) -> Folder {
        let folder = Folder::new(name);
        for part in ["songs", "private"] {
            std::fs::create_dir(folder.path().join(part)).unwrap();
        }
        for name in ["songs/one.mp3", "songs/two.mp3"] {
            let sound = Mp3::new().tags(&name[6..9], "Device", "").build();
            folder.write(name, &[sound, TONE.repeat(2)].concat());
        }
        folder.write("private/site.json", site.description().as_bytes());
        let login = format!("SITE_USER={EMAIL}\nSITE_PASSWORD='{PASSWORD}'\n");
        folder.write("private/online.env", login.as_bytes());
        folder
    }

    #[test]
    fn a_missing_liked_song_is_found_by_the_name_of_its_file() {
        let site = FakeSite::new();
        site.offer(&program(&[2, 40, 60]));
        site.state().favorites = "<h2>Your best songs</h2>
            <a href='http://localhost/x?album=One%3A+Two+-+EP'>Rain / Snow by Ann</a>
            <a href='x:takeoff(\"70\")'>x</a><br>
            <h2>Your worst songs</h2>Nothing here</html>"
            .into();
        // Not in the first folder.
        let file = "all/Winter/Ann-One%20Two%20-%20EP-Rain%20Snow.mp3";
        site.state().sounds.insert(file.into(), TONE.repeat(5));
        let folder = device("online-missing", &site);
        folder.write(
            "private/missing.json",
            crate::missing::tests::example().as_bytes(),
        );
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 2");
        let name = shelf::file_name("70", "Rain / Snow", "Ann");
        let path = folder.path().join("songs").join(name);
        let start = Instant::now();
        while radio.tap("Rain / Snow") != Some(Tap::Liked) {
            assert!(start.elapsed() < Duration::from_secs(25), "it never came");
            thread::sleep(Duration::from_millis(50));
        }
        let song = crate::song::Song::open(&path).unwrap();
        assert_eq!(song.id.as_deref(), Some("70"));
        assert_eq!(song.details.album, "One: Two - EP");
        assert_eq!(site.count("name=all/"), 2);
        // The site redirects to the file itself.
        assert_eq!(site.count(file), 2);
    }

    /// Songs 1, 2, … of the site, called "Net 1", "Net 2", …
    fn program(seconds: &[usize]) -> Vec<(String, Vec<u8>)> {
        let songs = seconds.iter().enumerate().map(|(n, seconds)| {
            let song = song(n + 1, &format!("Net {}", n + 1), false);
            let length = format!("\"length\":\"{}\"", seconds * 1000);
            (
                song.replace("\"length\":\"1000\"", &length),
                TONE.repeat(*seconds),
            )
        });
        songs.collect()
    }

    #[test]
    fn the_site_takes_over_between_two_songs_and_new_ones_are_saved() {
        let site = FakeSite::new();
        site.offer(&program(&[2, 2, 2, 60]));
        let folder = device("online-whole", &site);
        // One of them is on the device already.
        let known = Mp3::new().tags("net 2!", "ANN and Bob", "").build();
        folder.write("songs/known.mp3", &known);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 4");
        let titles = radio.seen().titles.clone();
        let first = titles.iter().position(|title| title == "Net 1").unwrap();
        assert!(first > 0, "it begins offline");
        assert_eq!(titles[first..], ["Net 1", "Net 2", "Net 3", "Net 4"]);
        assert!(radio.seen().silence < Duration::from_millis(300));
        assert!(radio.seen().artwork);
        assert_eq!(radio.seen().origins[..2], [Origin::Device, Origin::SiteNew]);
        for number in 1..5 {
            // The title shows a moment before the report.
            let started = format!("started.php?number={number}");
            wait_until(&started, || site.count(&started) > 0);
            assert_eq!(site.count(&started), 1);
        }
        assert_eq!(radio.seen().view.email, "a•••••@example.com");
        assert_eq!(radio.seen().view.state, State::Online);

        // The new ones are on the device without a restart, and the known one isn't there twice.
        radio.wait_for("saved songs", 10, |seen| {
            let new = seen.songs.iter().filter(|song| song.artist == "Ann & Bob");
            new.count() == 2
        });
        assert_eq!(radio.seen().songs.len(), 5);
        let new = folder.path().join("songs/Net 1 by Ann & Bob (1).mp3");
        let new = crate::song::Song::open(&new).unwrap();
        assert_eq!(new.id.as_deref(), Some("1"));
        assert!(new.artwork.is_some());

        // Offline only lets the song play on.
        let count = site.state().asked.len();
        radio.controls.offline_only(true);
        radio.online.press(Press::OfflineOnly(true));
        radio.wait_for("switch", 5, |seen| {
            seen.origins.last() == Some(&Origin::SiteEnds)
        });
        assert_eq!(radio.seen().titles.len(), titles.len());
        thread::sleep(Duration::from_millis(500));
        assert_eq!(radio.seen().titles.len(), titles.len());
        radio.controls.next();
        radio.wait_for("device", 5, |seen| {
            seen.origins.last() == Some(&Origin::Device)
        });
        thread::sleep(Duration::from_secs(1));
        assert!(site.state().asked.len() <= count + 1);
    }

    #[test]
    fn a_connection_lost_in_the_middle_of_a_song_leads_back_to_the_device() {
        for mood in [Mood::Silent, Mood::Broken] {
            let site = FakeSite::new();
            // The first song is so long that it is still on its way, and nothing of the next
            // one is here.
            site.offer(&program(&[3000, 300, 300]));
            site.state().slow = Duration::from_millis(15);
            let folder = device(&format!("online-lost-{mood:?}"), &site);
            let radio = Radio::start(folder.path(), 0);
            radio.wait_for_title("Net 1");
            site.state().mood = mood;
            radio.controls.next();
            radio.wait_for("device", 15, |seen| {
                seen.origins.last() == Some(&Origin::Device)
            });
            assert!(radio.seen().silence < Duration::from_secs(7), "{mood:?}");
            thread::sleep(Duration::from_secs(1));
            assert_eq!(radio.seen().longest, Duration::ZERO);
        }
    }

    #[test]
    fn an_expired_session_is_renewed_without_a_gap() {
        let site = FakeSite::new();
        site.offer(&program(&[2, 2, 2, 2, 2, 60]));
        let folder = device("online-expired", &site);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 1");
        site.end_sessions();
        radio.wait_for_title("Net 6");
        let titles = radio.seen().titles.clone();
        assert!(
            titles.ends_with(
                &["Net 1", "Net 2", "Net 3", "Net 4", "Net 5", "Net 6"].map(String::from)
            )
        );
        assert_eq!(site.count("POST /door.php"), 2);
        // The report that was refused is made again.
        for number in 1..6 {
            assert!(site.count(&format!("started.php?number={number}")) >= 1);
        }
        assert!(radio.seen().silence < Duration::from_millis(300));
    }

    #[test]
    fn a_wrong_password_is_sent_once_even_across_restarts() {
        let site = FakeSite::new();
        site.offer(&program(&[2, 2, 2]));
        let folder = device("online-refused", &site);
        folder.write(
            "private/online.env",
            b"SITE_USER=ann@example.com\nSITE_PASSWORD=wrong",
        );
        for _ in 0..3 {
            let radio = Radio::start(folder.path(), 0);
            radio.wait_for("refusal", 10, |seen| seen.view.state == State::Refused);
            thread::sleep(Duration::from_millis(500));
            assert_eq!(site.count("POST /door.php"), 1);
            assert!(!radio.seen().titles.is_empty());
        }
        // Somebody enters the right one, which wins over the file.
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for("refusal", 10, |seen| seen.view.state == State::Refused);
        radio
            .online
            .press(Press::Enter(Login::test(EMAIL, PASSWORD)));
        radio.wait_for("sign in", 10, |seen| seen.view.state == State::Online);
        assert!(radio.seen().view.has_original);
        assert_eq!(site.count("POST /door.php"), 2);
        radio.online.press(Press::UseOriginal);
        radio.wait_for("refusal", 10, |seen| seen.view.state == State::Refused);
        thread::sleep(Duration::from_millis(500));
        // It is still known that this one is refused.
        assert_eq!(site.count("POST /door.php"), 2);
        let state = || radio.seen().view.clone();
        assert!(!state().has_original);

        // If another one can't be saved, the refused one isn't sent instead either.
        let file = folder.path().join("private/account.json");
        std::fs::create_dir(&file).unwrap();
        let bob = Login::test("bob@example.com", "x");
        radio.online.press(Press::Enter(bob));
        radio.wait_for("message", 10, |seen| seen.view.unsaved);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(site.count("POST /door.php"), 2);
        assert!(state().unreadable && state().has_original);
        assert_eq!(state().state, State::NoLogin);
    }

    #[test]
    fn a_login_whose_past_is_lost_is_tried_once_when_somebody_allows_it() {
        let site = FakeSite::new();
        site.offer(&program(&[2, 2, 2]));
        let folder = device("online-lost", &site);
        folder.write(
            "private/online.env",
            b"SITE_USER=ann@example.com\nSITE_PASSWORD=wrong",
        );
        folder.write("private/signin.json", b"[{\"login\":");
        for _ in 0..2 {
            let radio = Radio::start(folder.path(), 0);
            radio.wait_for("question", 10, |seen| seen.view.state == State::Lost);
            thread::sleep(Duration::from_millis(500));
            assert_eq!(site.count("POST /door.php"), 0);
        }
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for("question", 10, |seen| seen.view.state == State::Lost);
        // A quick finger is still only one try.
        radio.online.press(Press::TryOnce);
        radio.online.press(Press::TryOnce);
        radio.wait_for("refusal", 10, |seen| seen.view.state == State::Refused);
        radio.online.press(Press::TryOnce);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(site.count("POST /door.php"), 1);
        assert_eq!(radio.seen().view.state, State::Refused);
    }

    #[test]
    fn a_typed_account_that_cannot_be_read_is_not_replaced_and_costs_no_likes() {
        let site = FakeSite::new();
        site.offer(&program(&[60, 60, 60]));
        let folder = device("online-unreadable", &site);
        let radio = Radio::start(folder.path(), 0);
        let bob = Login::test("bob@example.com", PASSWORD);
        wait_until("songs", || !radio.seen().titles.is_empty());
        radio.online.press(Press::Enter(bob));
        radio.wait_for("sign in", 10, |seen| seen.view.state == State::Online);
        let one = folder.path().join("songs/one.mp3");
        radio.controls.put(one, Tap::Liked);
        thread::sleep(Duration::from_millis(500));
        radio.controls.play_pause();
        let count = site.count("POST /door.php");

        folder.write("private/account.json", b"");
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for("message", 10, |seen| seen.view.unreadable);
        radio.wait_for("songs", 10, |seen| seen.songs.len() >= 2);
        thread::sleep(Duration::from_secs(1));
        assert_eq!(site.count("POST /door.php"), count);
        assert_eq!(radio.tap("one"), Some(Tap::Liked));
        assert_eq!(radio.seen().view.state, State::NoLogin);
        radio.controls.play_pause();
    }

    #[test]
    fn without_songs_on_the_device_the_site_plays() {
        let site = FakeSite::new();
        site.offer(&program(&[2, 60]));
        let folder = device("online-empty", &site);
        for name in ["songs/one.mp3", "songs/two.mp3"] {
            std::fs::remove_file(folder.path().join(name)).unwrap();
        }
        // Chosen when there were some.
        let file = folder.path().join("library.db");
        let mut library = Library::open(folder.path().join("songs"), file).unwrap();
        library.save(&[Change::List(List::Liked)]).unwrap();
        drop(library);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 2");
        // The first one is here now.
        radio.wait_for("saved song", 10, |seen| seen.songs.len() == 1);
    }

    #[test]
    fn a_pause_does_not_ask_the_site_for_more_and_more_songs() {
        let site = FakeSite::new();
        site.offer(&program(&[60, 60]));
        let folder = device("online-pause", &site);
        let radio = Radio::start(folder.path(), 0);
        wait_until("songs", || site.count("songs.php") > 0);
        radio.controls.play_pause();
        let before = site.count("songs.php");
        thread::sleep(BETWEEN_LISTS * 2 + Duration::from_secs(4));
        assert!(site.count("songs.php") <= before + 1);
        radio.controls.play_pause();
        radio.wait_for_title("Net 1");
    }

    #[test]
    fn a_song_that_is_gone_is_asked_for_once_even_during_a_pause() {
        let site = FakeSite::new();
        site.offer(&program(&[90, 90, 90, 90]));
        site.state().sounds.remove("3");
        site.state().slow = Duration::from_millis(20);
        let folder = device("online-gone", &site);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 1");
        radio.controls.play_pause();
        wait_until("next songs", || site.count("/files/4") == 1);
        thread::sleep(Duration::from_secs(8));
        let files: Vec<_> = (1..5).map(|n| site.count(&format!("/files/{n}"))).collect();
        assert_eq!(files, [1, 1, 1, 1]);
    }

    #[test]
    fn a_new_list_during_a_pause_does_not_cause_a_storm() {
        let site = FakeSite::new();
        site.offer(&program(&[90, 90, 90, 90]));
        let folder = device("online-fresh", &site);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 1");
        wait_until("next songs", || site.count("/files/3") == 1);
        site.end_sessions();
        site.state().list_delay = Duration::from_secs(3);
        site.state().slow = Duration::from_millis(400);
        site.state().asked.clear();
        radio.controls.next();
        radio.wait_for_title("Net 2");
        // The list of the new session drops the song that is on its way.
        wait_until("list", || site.count("songs.php") > 0);
        radio.controls.play_pause();
        thread::sleep(Duration::from_secs(15));
        let files = site.count("/files/");
        assert!(files <= 3, "{files}");
        // Its first song takes longer than this to arrive, so nothing else is asked for.
        let asked = site.state().asked.len();
        thread::sleep(Duration::from_secs(5));
        assert_eq!(site.state().asked.len(), asked);
    }

    #[test]
    fn a_connection_slower_than_the_music_does_not_stutter() {
        let site = FakeSite::new();
        let mut songs = program(&[60, 60, 60]);
        for (_, sound) in &mut songs {
            // Silence with 320 kbit/s, which are 40 KB in a second.
            let frame = [&[0xff, 0xfb, 0xe0, 0x44][..], &[0; 1040]].concat();
            *sound = frame.repeat(60 * 44_100 / 1152);
        }
        site.offer(&songs);
        site.state().slow = Duration::from_millis(300);
        let folder = device("online-slow", &site);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 1");
        // From here on, only 4 KB arrive in a second.
        site.state().slow = Duration::from_secs(4);
        radio.wait_for("stop", 25, |seen| seen.longest > Duration::from_secs(1));
        radio.wait_for("device", 7, |seen| {
            seen.origins.last() == Some(&Origin::Device)
        });
        assert_eq!(radio.seen().view.state, State::Away);
        thread::sleep(Duration::from_secs(3));
        let silence = radio.seen().silence;
        assert!(silence < Duration::from_secs(7), "{silence:?}");
        assert_eq!(radio.seen().longest, Duration::ZERO);
    }

    #[test]
    fn a_dislike_that_is_taken_off_the_list_is_taken_back_on_the_site() {
        let site = FakeSite::new();
        site.offer(&program(&[60, 60, 60]));
        let page = |worst: &str| {
            format!(
                "<html><h2>Your best songs</h2>Nothing here<h2>Your worst songs</h2>{worst}</html>"
            )
        };
        let line = "One by Device <a href='x:takeback(\"77\")'>bring back</a>";
        site.state().favorites = page(line);
        site.state().restored = Some(page("Nothing here"));
        let folder = device("online-restore", &site);
        let radio = Radio::start(folder.path(), 0);
        wait_until("dislike", || radio.tap("one") == Some(Tap::Disliked));
        radio.wait_for_title("Net 1");
        assert_eq!(site.count("what=back"), 0);
        let one = folder.path().join("songs/one.mp3");
        radio.controls.put(one, Tap::Liked);
        wait_until("restore", || {
            site.count("number=77&ticket=t%22ick&what=back") == 1
        });
        thread::sleep(Duration::from_secs(12));
        assert_eq!(site.count("what=back"), 1);
        assert_eq!(site.count("like.php"), 0);
    }

    #[test]
    fn a_dislike_reaches_the_site_after_undo_and_even_after_a_kill() {
        let site = FakeSite::new();
        site.offer(&program(&[60, 60, 60, 60]));
        let folder = device("online-dislike", &site);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 1");
        let song = radio.seen().song.clone();
        radio.controls.like(song.clone());
        wait_until("like", || site.count("like.php?number=1") == 1);
        radio.controls.dislike(song.clone());
        radio.wait_for_title("Net 2");
        thread::sleep(Duration::from_secs(2));
        radio.controls.undo();
        radio.wait_for_title("Net 1");
        assert!(radio.seen().liked);
        thread::sleep(Duration::from_secs(7));
        assert_eq!(site.count("dislike.php"), 0);

        // The site takes back the like first.
        radio.controls.dislike(song);
        radio.wait_for_title("Net 2");
        thread::sleep(Duration::from_secs(5));
        assert_eq!(site.count("dislike.php"), 0);
        wait_until("dislike", || site.count("dislike.php?number=1") == 1);
        let asked = site.state().asked.clone();
        let place = |what| asked.iter().rposition(|line| line.contains(what)).unwrap();
        assert!(place("&on=0") < place("dislike.php"));
        assert!(place("&on=0") > place("&on=1"));

        // This one is only on the disk when the app is gone. `Radio` can't be killed, so the
        // connection goes first and another one starts with the same files.
        let song = radio.seen().song.clone();
        site.state().mood = Mood::Broken;
        radio.controls.dislike(song);
        thread::sleep(Duration::from_secs(9));
        assert_eq!(site.count("dislike.php"), 1);
        radio.controls.offline_only(true);
        radio.online.press(Press::OfflineOnly(true));
        site.state().mood = Mood::Fine;
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 3");
        wait_until("dislike", || site.count("dislike.php?number=2") == 1);
        assert_eq!(site.count("dislike.php"), 2);
        assert!(!radio.seen().titles.contains(&"Net 2".into()));
    }

    #[test]
    fn favorites_come_down_and_another_account_starts_afresh() {
        let site = FakeSite::new();
        site.offer(&program(&[60, 60, 60]));
        site.state().favorites = "<html><h2>Your best songs</h2>ONE by Device<br>
            <h2>Your worst songs</h2>Two by Device</html>"
            .into();
        let folder = device("online-account", &site);
        let radio = Radio::start(folder.path(), 0);
        wait_until("likes", || radio.tap("one") == Some(Tap::Liked));
        assert_eq!(radio.tap("two"), Some(Tap::Disliked));

        site.state().favorites = crate::fake_site::NO_FAVORITES.into();
        site.state().password = "changed".into();
        let bob = Login::test("bob@example.com", PASSWORD);
        radio.online.press(Press::Enter(bob.clone()));
        radio.wait_for("refusal", 10, |seen| seen.view.state == State::Refused);
        // A mistake costs nobody their likes.
        assert_eq!(radio.tap("one"), Some(Tap::Liked));
        site.state().password = PASSWORD.into();
        radio.online.press(Press::Enter(bob));
        wait_until("clear lists", || {
            radio.tap("one").is_none() && radio.tap("two").is_none()
        });
        radio.wait_for("sign in", 10, |seen| seen.view.state == State::Online);
        let private = Private::test(&folder.path().join("private"));
        let (login, entered) = private.login().unwrap().unwrap();
        assert!(entered);
        assert_eq!(private.attempts(&login).verdict, Verdict::Works);
    }

    #[test]
    fn a_full_card_is_reported_and_the_music_goes_on() {
        let site = FakeSite::new();
        site.offer(&program(&[2, 2, 60]));
        let folder = device("online-full", &site);
        let radio = Radio::start(folder.path(), u64::MAX / 2);
        radio.wait_for_title("Net 3");
        radio.wait_for("message", 5, |seen| seen.full.contains(&true));
        thread::sleep(Duration::from_millis(500));
        assert_eq!(radio.seen().songs.len(), 2);
        let files = std::fs::read_dir(folder.path().join("songs")).unwrap();
        assert_eq!(files.count(), 2);
        assert!(radio.seen().origins.contains(&Origin::Site));
    }

    #[test]
    fn liked_songs_play_from_the_device_and_all_songs_return_to_the_site() {
        let site = FakeSite::new();
        site.offer(&program(&[60, 60, 60]));
        let folder = device("online-lists", &site);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 1");
        let one = folder.path().join("songs/one.mp3");
        radio.controls.put(one, Tap::Liked);
        radio.controls.list(List::Liked);
        radio.wait_for_title("one");
        thread::sleep(Duration::from_secs(4));
        assert_eq!(radio.seen().titles.last().unwrap(), "one");
        radio.controls.list(List::All);
        radio.wait_for("site", 10, |seen| {
            seen.titles
                .last()
                .is_some_and(|title| title.starts_with("Net"))
        });
    }

    #[test]
    fn without_a_description_or_a_login_nothing_is_different() {
        let site = FakeSite::new();
        for (name, text) in [
            ("site.json", None),
            ("site.json", Some("{}")),
            ("online.env", None),
            ("online.env", Some("SITE_USER=\n")),
        ] {
            let folder = device("online-without", &site);
            let file = folder.path().join("private").join(name);
            match text {
                Some(text) => std::fs::write(file, text).unwrap(),
                None => std::fs::remove_file(file).unwrap(),
            }
            let radio = Radio::start(folder.path(), 0);
            radio.wait_for("songs", 15, |seen| seen.titles.len() == 3);
            assert_eq!(radio.seen().origins, [Origin::Device]);
            assert_eq!(radio.seen().full, [false; 0]);
            // The last player would go on in this folder.
            radio.controls.play_pause();
        }
        assert_eq!(site.state().asked, [""; 0]);
    }

    /// Not a test: the program whose output the next test reads.
    #[test]
    fn child_that_must_keep_secrets() {
        if env::var_os(CHILD).is_none() {
            return;
        }
        let site = FakeSite::new();
        site.offer(&program(&[2, 2, 2, 2, 2, 2]));
        let folder = device("online-secrets", &site);
        println!("port {}", site.port);
        let radio = Radio::start(folder.path(), 0);
        radio.wait_for_title("Net 2");
        for mood in [Mood::Garbage, Mood::Repair, Mood::Broken, Mood::Fine] {
            site.state().mood = mood;
            let song = radio.seen().song.clone();
            radio.controls.next();
            radio.controls.like(song);
            thread::sleep(Duration::from_secs(3));
            // The site is asked in every mood, not only until the first trouble.
            let login = Login::test(EMAIL, PASSWORD);
            radio.online.press(Press::Enter(login));
            thread::sleep(Duration::from_secs(1));
        }
        site.end_sessions();
        radio
            .online
            .press(Press::Enter(Login::test(EMAIL, "wrong-secret")));
        radio.wait_for("refusal", 20, |seen| seen.view.state == State::Refused);
        std::fs::remove_dir_all(folder.path().join("private")).unwrap();
        folder.write("private", b"");
        radio.online.press(Press::UseOriginal);
        let _ = radio.save.send(Change::Flush);
        thread::sleep(Duration::from_millis(500));
    }

    #[test]
    fn nothing_private_is_ever_printed() {
        let child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "online::tests::child_that_must_keep_secrets",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let output = [child.stdout, child.stderr].concat();
        let output = String::from_utf8_lossy(&output);
        assert!(child.status.success(), "{output}");
        let (_, rest) = output.split_once("port ").unwrap();
        let (port, log) = rest.split_once('\n').unwrap();
        assert!(log.contains("online: signed in"), "{log}");
        assert!(log.contains("online: the connection failed"), "{log}");
        for secret in [
            port,
            "127.0.0.1",
            "localhost",
            "http",
            ".php",
            "/do/",
            "/files/",
            "s%2F",
            "session=",
            "ann@",
            "ann%40",
            PASSWORD,
            "wrong-secret",
            "number",
        ] {
            assert!(!log.contains(secret), "{secret} in {log}");
        }
    }
}
