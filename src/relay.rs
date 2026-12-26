//! Decides when the music site is used, and what it is asked.
//!
//! Nothing here waits or talks to anybody. `online` tells it what happened and does what it
//! wants, so that tests can drive it through every kind of trouble.

use std::{
    collections::{HashMap, VecDeque},
    iter, mem,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use crate::{
    account::{Attempts, Verdict},
    favorites::Favorite,
    library::Change,
    marks::{Found, Wanted},
    missing::{Missing, Outcome},
    player::{FromSite, Save, Say},
    playlist::Tap,
    program::Need,
    site::{Offer, Trouble, Welcome},
    stream::Stream,
};

/// How long to stay offline after trouble. Every time it takes longer.
const WAITS: [u64; 7] = [15, 30, 60, 120, 300, 600, 900];
/// After trouble, the connection has to hold this long before it is used again.
const PROOF: Duration = Duration::from_secs(20);
/// A failed request may be bad luck, so another one decides.
const SECOND_LOOK: Duration = Duration::from_secs(2);
/// After this long without trouble, all of it is forgotten.
const GOOD: Duration = Duration::from_secs(10 * 60);
/// The site isn't asked for more songs more often than this.
pub const BETWEEN_LISTS: Duration = Duration::from_secs(10);
/// After so many lists without a single song that starts, more of them are no use.
const MOST_LISTS: usize = 3;
const NEXT_LISTS: Duration = Duration::from_secs(5 * 60);
/// How long the library may take to find the songs of a list.
const COMPARE: Duration = Duration::from_secs(15);
/// So many songs in a row that don't arrive are no accident.
const MOST_BAD: usize = 3;
/// How often a session may end within this time. After that the site is left alone, each time
/// for twice as long, until a session has lasted for a while again.
const MOST_SESSIONS: usize = 3;
const SESSIONS_WITHIN: Duration = Duration::from_secs(30 * 60);
const AFTER_SESSIONS: Duration = Duration::from_secs(15 * 60);
const LONGEST_AFTER_SESSIONS: Duration = Duration::from_secs(6 * 60 * 60);
const GOOD_SESSION: Duration = Duration::from_secs(60 * 60);
/// How often a session is given up only because nothing works with it.
const BETWEEN_RENEWALS: Duration = Duration::from_secs(60 * 60);
/// How long the list of likes is good enough when the site can be used again.
const BETWEEN_SYNCS: Duration = Duration::from_secs(6 * 60 * 60);
const NEXT_SYNC: Duration = Duration::from_secs(24 * 60 * 60);
const SYNC_AGAIN: Duration = Duration::from_secs(60 * 60);
/// How long to wait with a song that the player let go of but still needs. Twice as long each
/// time, because that is a mistake of this app.
const FETCH_AGAIN: Duration = Duration::from_secs(4);
const LONGEST_FETCH_AGAIN: Duration = Duration::from_secs(5 * 60);
/// So many requests in a minute are a mistake as well. Even somebody who skips a song every
/// second needs only half of them.
const MOST_REQUESTS: usize = 300;
const AFTER_REQUESTS: Duration = Duration::from_secs(5 * 60);
/// Taps come one at a time, so there is no reason for more.
const MOST_TALK: usize = 20;

/// How long to wait until a dislike is taken back on the site. A tap by mistake is corrected
/// by then.
const BEFORE_RESTORE: Duration = Duration::from_secs(10);
const RESTORE_AGAIN: Duration = Duration::from_secs(10 * 60);
/// How often one is tried, both without an answer and with one that didn't help.
const MOST_RESTORES: usize = 3;

/// Every song that is played for so long brings another one that is liked, but not here yet.
/// Somebody who skips needs the connection for something else.
const PLAYED: Duration = Duration::from_secs(40);
/// If the site has no file with that name, so many are tried in all before the next song.
const MOST_NAMES: usize = 3;
const NEXT_NAME: Duration = Duration::from_secs(6);
/// Trouble so soon after looking for such a song can come from that.
const RELATED: Duration = Duration::from_secs(60 * 60);
/// Then nobody looks for any for so long. The library remembers it as well.
const REST: Duration = Duration::from_secs(24 * 60 * 60);

const MINUTE: Duration = Duration::from_secs(60);

/// One request to the site, or a few that belong together.
#[derive(Clone, Debug)]
pub enum Talk {
    SignIn(Attempts),
    Alive,
    Songs,
    Started(Arc<Offer>),
    /// The new state of the like.
    Like(Arc<Offer>, bool),
    Dislike(Arc<Offer>),
}

#[derive(Debug)]
pub enum Do {
    /// Only one at a time. Answered by `Event::Signed` or `Event::Said`.
    Talk(Talk),
    /// Only one at a time. Answered by `Event::Fetched`.
    Fetch(Arc<Offer>, Arc<Stream>),
    Picture(Arc<Offer>),
    /// A liked song that the site didn't offer. Only one at a time. Answered by `Event::Looked`.
    Look(Missing, Arc<Stream>),
    /// Only one at a time. Answered by `Event::Favorites`.
    Favorites,
    /// Take back a dislike, not at the same time as `Favorites`. Answered by `Event::Restored`.
    Restore(Wanted),
    Save(Box<Save>),
    /// See whether there is room for new songs.
    LookForRoom,
    Tell(FromSite),
    Keep(Change),
    Remember(Attempts),
    Show(State),
}

#[derive(Debug)]
pub enum Event {
    /// The login to use from now on, whose it is, and what became of it before.
    Login(Option<(String, Attempts)>),
    OfflineOnly(bool),
    Player(Say),
    /// How signing in went, and whether the login was sent at all.
    Signed(Result<Welcome, Trouble>, bool),
    Said(Result<Vec<Arc<Offer>>, Trouble>),
    Fetched(Arc<Offer>, Result<(), Trouble>),
    Favorites(Result<Vec<Favorite>, Trouble>),
    /// Which songs of the list with this number are on this device.
    Found(u64, Vec<Found>),
    /// A dislike to take back, if there is one. With the number of the question.
    Restorable(u64, Option<Wanted>),
    /// Whether the site has taken it back, if it said so.
    Restored(Wanted, Result<Option<bool>, Trouble>),
    /// Whether a song is on this device now.
    Saved(Arc<Offer>, bool),
    /// Whether there is too little room for new songs.
    Full(bool),
    /// A liked song to look for, if there is one. With the number of the question.
    Missing(u64, Option<Missing>),
    /// `None` if there is no name left to try.
    Looked(Missing, Result<Option<Arc<Offer>>, Trouble>),
}

/// What the Account page says.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum State {
    #[default]
    NoLogin,
    OfflineOnly,
    /// Signing in for the first time.
    Trying,
    Online,
    /// The site can't be reached at the moment.
    Away,
    /// The site doesn't accept the email and password.
    Refused,
    /// Nobody knows any more whether it was refused, so somebody has to allow a try.
    Lost,
    /// The site answered, but not in a way that makes sense.
    Unclear,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    /// Nothing happens until somebody changes something.
    Off,
    /// Until then the site is left alone.
    Wait(Instant),
    SigningIn,
    /// The site was asked whether the session is still good.
    Asking,
    /// It works again, but that has to last.
    Proving(Instant),
    Online,
    /// Something failed. At this time the site is asked whether it is still there.
    Doubt(Instant),
}

/// A list that is being compared with the songs on this device.
struct Comparing {
    number: u64,
    songs: Vec<Wanted>,
    offers: Vec<Arc<Offer>>,
    fresh: bool,
    until: Instant,
}

/// What became of taking back one dislike.
#[derive(Default)]
struct Tries {
    failed: usize,
    answered: usize,
    /// The site has to show first whether it worked.
    waiting: bool,
}

/// Bringing liked songs that aren't on this device.
#[derive(Default)]
struct Extra {
    /// When to look for the next one, and how many names may still be tried.
    at: Option<Instant>,
    names: usize,
    /// The number of the question to the library, while there is no answer.
    question: Option<u64>,
    looking: Option<Arc<Stream>>,
    /// It has arrived and is being saved.
    saving: Option<Arc<Offer>>,
    /// When the site was last asked for one, and until when it is left alone.
    asked: Option<Instant>,
    rest: Option<Instant>,
    /// The next song that is played doesn't bring one.
    skip: bool,
    full: bool,
}

impl Extra {
    /// When something is to be done, if nothing else has to happen first.
    fn wake(&self) -> Option<Instant> {
        let busy = self.question.is_some() || self.looking.is_some() || self.saving.is_some();
        self.at.filter(|_| !busy)
    }

    /// Nothing that is on its way is wanted any more.
    fn stop(&mut self) {
        self.at = None;
        self.question = None;
        if let Some(stream) = &self.looking {
            stream.drop_it();
        }
    }
}

pub struct Relay {
    /// Whether the site can take back a dislike.
    pub can_restore: bool,
    /// Whether anybody knows how to find liked songs that the site doesn't offer.
    pub can_look: bool,
    /// How long a song has to play before it brings one of them.
    pub played: Duration,
    phase: Phase,
    /// Whether the player uses the site.
    online: bool,
    login: Option<(String, Attempts)>,
    offline_only: bool,
    /// Whether there is a session that may still be good.
    session: bool,
    /// When the last one was given up because nothing worked with it.
    renewed: Option<Instant>,
    /// Whether the library has been told whose likes these are.
    owned: bool,
    /// Whether the songs planned so far belong to an earlier session.
    fresh: bool,
    /// How often in a row it went wrong, and since when it has been good.
    failures: usize,
    good_since: Option<Instant>,
    /// When sessions ended.
    ended: VecDeque<Instant>,
    /// Since when there is a session in use that hasn't ended.
    session_since: Option<Instant>,
    /// How often the site was left alone because they ended.
    session_waits: u32,
    /// When the requests of the last minute were made.
    requests: VecDeque<Instant>,
    bad: usize,
    talk: VecDeque<Talk>,
    talking: Option<Talk>,
    need: Need,
    fetching: Option<(Arc<Offer>, Arc<Stream>)>,
    /// The last ones that arrived. The player may not have noticed yet.
    fetched: VecDeque<(Arc<Offer>, Weak<Stream>)>,
    /// Songs that were let go of while they were needed: how often, and when to try again.
    let_go: Vec<(Arc<Offer>, u32, Instant)>,
    comparing: Option<Comparing>,
    /// The number of the last list. It never starts again.
    number: u64,
    /// How many lists were asked for since a song has started.
    lists: usize,
    list_at: Instant,
    syncing: bool,
    /// Whether it is the second attempt, because the session had ended.
    sync_again: bool,
    synced: Option<Instant>,
    sync_at: Instant,
    /// When to look for a dislike to take back.
    restore_at: Option<Instant>,
    /// The number of that question, while there is no answer.
    restorable: Option<u64>,
    restoring: bool,
    restores: HashMap<String, Tries>,
    extra: Extra,
    unclear: bool,
    shown: Option<State>,
    todo: Vec<Do>,
}

impl Relay {
    pub fn new(now: Instant) -> Self {
        Self {
            can_restore: false,
            can_look: false,
            played: PLAYED,
            phase: Phase::Off,
            online: false,
            login: None,
            offline_only: false,
            session: false,
            renewed: None,
            owned: false,
            fresh: true,
            failures: 0,
            good_since: None,
            ended: VecDeque::new(),
            session_since: None,
            session_waits: 0,
            requests: VecDeque::new(),
            bad: 0,
            talk: VecDeque::new(),
            talking: None,
            need: Need::default(),
            fetching: None,
            fetched: VecDeque::new(),
            let_go: Vec::new(),
            comparing: None,
            number: 0,
            lists: 0,
            list_at: now,
            syncing: false,
            sync_again: false,
            synced: None,
            sync_at: now,
            restore_at: None,
            restorable: None,
            restoring: false,
            restores: HashMap::new(),
            extra: Extra::default(),
            unclear: false,
            shown: None,
            todo: Vec::new(),
        }
    }

    /// Takes in what has happened and returns what to do now, in this order.
    pub fn step(&mut self, event: Option<Event>, now: Instant) -> Vec<Do> {
        if let Some(event) = event {
            self.hear(event, now);
        }
        self.look_at_clock(now);
        self.plan(now);
        self.count_requests(now);
        let state = self.state();
        if self.shown != Some(state) {
            self.shown = Some(state);
            self.todo.push(Do::Show(state));
        }
        mem::take(&mut self.todo)
    }

    /// When `step` has to be called again even if nothing happens.
    pub fn wake(&self) -> Option<Instant> {
        let answer = self.comparing.as_ref().map(|comparing| comparing.until);
        let phase = match self.phase {
            Phase::Wait(at) | Phase::Proving(at) | Phase::Doubt(at) => {
                // Otherwise the answer comes first.
                self.talking.is_none().then_some(at)
            }
            Phase::Online => {
                let list = self.wants_songs().then_some(self.list_at);
                let is_free = !self.syncing && !self.restoring;
                let sync = is_free.then_some(self.sync_at);
                let restore = self.restore_at.filter(|_| is_free);
                // Otherwise nothing is waiting, or the end of the download comes first.
                let fetch = self.let_go.iter().map(|(.., at)| *at);
                let fetch = fetch.filter(|_| self.fetching.is_none()).min();
                let extra = self.extra.wake().filter(|_| self.fetching.is_none());
                let list = list.into_iter().chain(fetch).chain(extra);
                list.chain(sync).chain(restore).min()
            }
            Phase::Off | Phase::SigningIn | Phase::Asking => None,
        };
        phase.into_iter().chain(answer).min()
    }

    fn state(&self) -> State {
        let Some((_, attempts)) = &self.login else {
            return State::NoLogin;
        };
        match self.phase {
            _ if attempts.verdict == Verdict::Refused => State::Refused,
            _ if attempts.verdict == Verdict::Lost => State::Lost,
            _ if self.offline_only => State::OfflineOnly,
            _ if self.online => State::Online,
            _ if self.unclear => State::Unclear,
            _ if self.failures == 0 => State::Trying,
            _ => State::Away,
        }
    }

    fn hear(&mut self, event: Event, now: Instant) {
        match event {
            Event::Login(login) => {
                self.stop();
                self.todo.push(Do::Tell(FromSite::Forget));
                self.login = login;
                self.owned = false;
                self.session = false;
                self.renewed = None;
                self.fresh = true;
                self.unclear = false;
                self.failures = 0;
                self.synced = None;
                self.ended.clear();
                self.session_waits = 0;
                // The answers to these belong to the old login, and won't come.
                self.talking = None;
                if let Some((_, stream)) = self.fetching.take() {
                    stream.drop_it();
                }
                self.need = Need::default();
                self.lists = 0;
                self.fetched.clear();
                self.syncing = false;
                self.restoring = false;
                self.restorable = None;
                self.restore_at = None;
                self.restores.clear();
                self.extra.looking = None;
                self.begin(now);
            }
            Event::OfflineOnly(on) => {
                if mem::replace(&mut self.offline_only, on) != on {
                    if on {
                        self.stop();
                    } else {
                        self.failures = 0;
                        self.begin(now);
                    }
                }
            }
            Event::Player(say) => self.hear_player(say, now),
            Event::Signed(result, sent) => {
                self.talking = None;
                self.signed(result, sent, now);
            }
            Event::Said(result) => {
                if let Some(talk) = self.talking.take() {
                    self.said(&talk, result, now);
                }
            }
            Event::Fetched(offer, result) => {
                if let Some((offer, stream)) = self.fetching.take() {
                    self.fetched.push_back((offer, Arc::downgrade(&stream)));
                    // Never more are needed at once.
                    if self.fetched.len() > 4 {
                        self.fetched.pop_front();
                    }
                }
                match result {
                    Ok(()) => self.bad = 0,
                    Err(Trouble::Unwanted) => self.was_let_go(offer, now),
                    Err(trouble) => {
                        if matches!(trouble, Trouble::Gone | Trouble::Strange) {
                            self.todo.push(Do::Tell(FromSite::Gone(offer)));
                        }
                        self.failed(trouble, now);
                    }
                }
            }
            Event::Favorites(result) => {
                self.syncing = false;
                self.synced = Some(now);
                self.sync_at = now + NEXT_SYNC;
                match result {
                    Ok(favorites) => {
                        self.sync_again = false;
                        self.todo.push(Do::Keep(Change::Sync(favorites)));
                        for tries in self.restores.values_mut() {
                            tries.failed = 0;
                            tries.waiting = false;
                        }
                        self.restore_at = Some(now + BEFORE_RESTORE);
                    }
                    // Usual after a long pause. With a new session it works.
                    Err(Trouble::SignedOut) if !mem::replace(&mut self.sync_again, true) => {
                        self.sync_at = now + MINUTE;
                        self.failed(Trouble::SignedOut, now);
                    }
                    Err(_) => {
                        println!("online: the list of likes can't be read, so nothing is changed");
                        self.sync_at = now + SYNC_AGAIN;
                    }
                }
            }
            Event::Found(number, found) => {
                let current = self.comparing.as_ref();
                if current.is_some_and(|comparing| comparing.number == number) {
                    self.compared(found);
                }
            }
            Event::Restorable(number, song) => {
                if self.restorable != Some(number) {
                    return;
                }
                self.restorable = None;
                let Some(song) = song else {
                    return;
                };
                if self.phase == Phase::Online && !self.syncing && !self.restoring {
                    self.restoring = true;
                    self.todo.push(Do::Restore(song));
                } else {
                    // By then it may be another one.
                    self.restore_at = Some(now + BEFORE_RESTORE);
                }
            }
            Event::Restored(song, result) => {
                self.restoring = false;
                self.restored(&song, result, now);
            }
            Event::Full(full) => self.extra.full = full,
            Event::Missing(number, song) => {
                if self.extra.question == Some(number) {
                    self.extra.question = None;
                    self.look_for(song, now);
                }
            }
            Event::Looked(missing, result) => {
                self.extra.looking = None;
                self.looked(missing, result, now);
            }
            Event::Saved(offer, saved) => {
                let extra = self.extra.saving.take();
                if extra.is_some_and(|extra| Arc::ptr_eq(&extra, &offer)) {
                    // Without room it isn't the fault of the song.
                    if saved {
                        self.note(&offer.id, Outcome::Saved);
                    } else if !self.extra.full {
                        self.note(&offer.id, Outcome::Bad);
                    }
                    return;
                }
                self.todo.push(Do::Tell(FromSite::Saved(offer, saved)));
            }
        }
    }

    fn note(&mut self, id: &str, outcome: Outcome) {
        self.todo
            .push(Do::Keep(Change::LookedFor(id.into(), outcome)));
    }

    /// Looks for a liked song on the site, unless it comes anyway or something else is more
    /// important now.
    fn look_for(&mut self, song: Option<Missing>, now: Instant) {
        let Some(missing) = song else {
            return;
        };
        self.extra.skip = missing.careful;
        let is_coming = |offer: &Arc<Offer>| offer.id == missing.song.id;
        if self.phase != Phase::Online || self.need.songs.iter().any(is_coming) {
            return;
        }
        let stream = Arc::new(Stream::default());
        self.extra.looking = Some(stream.clone());
        self.extra.asked = Some(now);
        self.todo.push(Do::Look(missing, stream));
    }

    fn looked(
        &mut self,
        missing: Missing,
        result: Result<Option<Arc<Offer>>, Trouble>,
        now: Instant,
    ) {
        let id = missing.song.id;
        match result {
            Ok(Some(offer)) => self.extra.saving = Some(offer),
            Ok(None) => {
                println!("online: the file of a liked song can't be found");
                self.note(&id, Outcome::NoNames);
                self.try_next(now);
            }
            Err(Trouble::Gone) => {
                self.note(&id, Outcome::WrongName);
                self.extra.names = self.extra.names.saturating_sub(1);
                self.try_next(now);
            }
            Err(Trouble::Unwanted) => {}
            // The next song that is played brings it.
            Err(Trouble::SignedOut) => self.failed(Trouble::SignedOut, now),
            Err(_) => {
                // Another song is next, in case it was only this one.
                self.note(&id, Outcome::Bad);
                self.rest(now);
            }
        }
    }

    fn try_next(&mut self, now: Instant) {
        let more = self.extra.names > 0 && self.online;
        self.extra.at = more.then(|| now + NEXT_NAME);
    }

    /// The site is in trouble, which can come from asking for too much. The music itself is
    /// more important, so it gets nothing else for a day.
    fn rest(&mut self, now: Instant) {
        println!("online: the site has trouble, so missing liked songs wait for a day");
        self.extra.stop();
        self.extra.asked = None;
        self.extra.rest = Some(now + REST);
        self.todo.push(Do::Keep(Change::SlowSite));
    }

    fn suspect(&mut self, now: Instant) {
        if self.extra.asked.is_some_and(|at| at + RELATED > now) {
            self.rest(now);
        }
    }

    /// Hands over the list that was compared. Songs from the site play even if the library
    /// can't say which of them are here.
    fn compared(&mut self, mut found: Vec<Found>) {
        let Some(list) = self.comparing.take() else {
            return;
        };
        if found.len() != list.songs.len() {
            println!("online: the library can't say which songs are on this device");
            found = list.songs.iter().map(Found::unknown).collect();
        }
        let songs = list.offers.into_iter().zip(found).collect();
        self.todo.push(Do::Tell(FromSite::Songs(songs, list.fresh)));
    }

    /// Until the site certainly has it, it stays somebody's own tap, so nothing gets lost.
    fn restored(&mut self, song: &Wanted, result: Result<Option<bool>, Trouble>, now: Instant) {
        let tries = self.restores.entry(song.id.clone()).or_default();
        self.restore_at = Some(now + BEFORE_RESTORE);
        match result {
            Ok(Some(true)) => {
                self.restores.remove(&song.id);
                println!("online: a dislike is taken back");
                let change = Change::Told(song.clone(), Tap::Neither);
                self.todo.push(Do::Keep(change));
            }
            Ok(_) => {
                tries.answered += 1;
                tries.waiting = true;
            }
            Err(trouble) => {
                tries.failed += 1;
                self.restore_at = Some(now + RESTORE_AGAIN);
                if trouble == Trouble::SignedOut {
                    // It works again in a moment.
                    self.restore_at = Some(now + MINUTE);
                    self.failed(trouble, now);
                }
            }
        }
    }

    fn hear_player(&mut self, say: Say, now: Instant) {
        match say {
            Say::Need(need) => self.need = need,
            Say::Started(offer, tap) => {
                self.lists = 0;
                if self.can_look && self.extra.rest.is_none_or(|until| until <= now) {
                    self.extra.at = Some(now + self.played);
                    self.extra.names = MOST_NAMES;
                }
                let like = match tap {
                    Some(Tap::Liked) if !offer.is_liked() => Some(true),
                    Some(Tap::Neither) if offer.is_liked() => Some(false),
                    _ => None,
                };
                self.say(Talk::Started(offer.clone()));
                if let Some(like) = like {
                    self.say(Talk::Like(offer, like));
                }
            }
            Say::Like(offer, like) => {
                // Only the last tap counts, if there were several.
                self.talk.retain(
                    |talk| !matches!(talk, Talk::Like(other, _) if Arc::ptr_eq(other, &offer)),
                );
                self.say(Talk::Like(offer, like));
            }
            Say::Dislike(offer) => self.say(Talk::Dislike(offer)),
            Say::Trouble => {
                if self.phase == Phase::Online {
                    self.failed(Trouble::Unreachable, now);
                }
            }
            Say::TooSlow => {
                // Asking the site again would only show that it is there.
                if self.online {
                    self.lose(now);
                }
            }
            Say::Restore => self.restore_at = Some(now + BEFORE_RESTORE),
            Say::Save(save) => self.todo.push(Do::Save(save)),
        }
    }

    /// Tells the site something. Without a connection it isn't said at all: a like or dislike
    /// is saved on this device and reaches the site when that song comes up again.
    fn say(&mut self, talk: Talk) {
        if self.online && self.talk.len() < MOST_TALK {
            self.talk.push_back(talk);
        }
    }

    /// Stops using the site. The song that is playing may still arrive.
    fn stop(&mut self) {
        if mem::take(&mut self.online) {
            self.todo.push(Do::Tell(FromSite::Online(false)));
        }
        self.phase = Phase::Off;
        self.extra.stop();
        self.talk.clear();
        if let Some(list) = self.comparing.take() {
            self.fresh |= list.fresh;
        }
        self.good_since = None;
        self.session_since = None;
        self.bad = 0;
    }

    /// Starts using the site, if that is allowed.
    fn begin(&mut self, now: Instant) {
        self.phase = Phase::Off;
        let Some((_, attempts)) = &self.login else {
            return;
        };
        let is_tried = !matches!(attempts.verdict, Verdict::Refused | Verdict::Lost);
        if self.offline_only || !is_tried {
            return;
        }
        // The app may have been stopped again and again while it was signing in.
        self.phase = Phase::Wait(now + wait_after(*attempts));
    }

    fn look_at_clock(&mut self, now: Instant) {
        if self.good_since.is_some_and(|since| since + GOOD <= now) {
            self.failures = 0;
        }
        let late = |comparing: &Comparing| comparing.until <= now;
        if self.comparing.as_ref().is_some_and(late) {
            self.compared(Vec::new());
        }
        // An answer to an earlier question is still to come.
        if self.talking.is_some() {
            return;
        }
        match self.phase {
            Phase::Wait(at) if at <= now => {
                if self.session {
                    self.ask(Phase::Asking);
                } else {
                    self.sign_in();
                }
            }
            Phase::Proving(at) if at <= now => self.ask(Phase::Proving(at)),
            Phase::Doubt(at) if at <= now => self.ask(Phase::Doubt(at)),
            _ => {}
        }
    }

    fn ask(&mut self, phase: Phase) {
        self.phase = phase;
        self.start(Talk::Alive);
    }

    fn start(&mut self, talk: Talk) {
        self.talking = Some(talk.clone());
        self.todo.push(Do::Talk(talk));
    }

    fn sign_in(&mut self) {
        let Some((_, attempts)) = &self.login else {
            return;
        };
        // It counts before it is sent, and stays that way if there is never an answer.
        let attempts = Attempts {
            open: attempts.open + 1,
            ..*attempts
        };
        self.phase = Phase::SigningIn;
        self.start(Talk::SignIn(attempts));
    }

    fn signed(&mut self, result: Result<Welcome, Trouble>, sent: bool, now: Instant) {
        let Some((owner, attempts)) = &mut self.login else {
            return;
        };
        let verdict = match result {
            Ok(Welcome::In) => Verdict::Works,
            Ok(Welcome::Refused) => Verdict::Refused,
            Ok(Welcome::Unclear) | Err(_) => {
                self.unclear = result.is_ok();
                attempts.open += u32::from(sent);
                let least = wait_after(*attempts);
                println!("online: signing in didn't work");
                // The switch may have been turned off and on in the meantime.
                if matches!(self.phase, Phase::SigningIn | Phase::Wait(_)) {
                    self.wait(now, least);
                }
                return;
            }
        };
        *attempts = Attempts { verdict, open: 0 };
        self.todo.push(Do::Remember(*attempts));
        self.unclear = false;
        if verdict == Verdict::Refused {
            println!("online: the site doesn't accept the email and password");
            self.stop();
            return;
        }
        println!("online: signed in");
        self.session = true;
        self.fresh = true;
        // Only once, because the library forgets what it was asked before.
        if !mem::replace(&mut self.owned, true) {
            self.todo.push(Do::Keep(Change::Account(owner.clone())));
        }
        if self.phase == Phase::SigningIn {
            self.works(now);
        }
    }

    /// The site has answered as it should.
    fn works(&mut self, now: Instant) {
        if self.online {
            // It was only a new session.
            self.phase = Phase::Online;
            return;
        }
        if self.failures > 0 && !matches!(self.phase, Phase::Proving(_)) {
            self.phase = Phase::Proving(now + PROOF);
            return;
        }
        println!("online: the site is used now");
        self.phase = Phase::Online;
        self.good_since = Some(now);
        self.session_since = Some(now);
        self.bad = 0;
        self.list_at = now;
        self.sync_at = self.synced.map_or(now, |synced| {
            now.max(self.sync_at.min(synced + BETWEEN_SYNCS))
        });
        self.online = true;
        self.restore_at = Some(now + BEFORE_RESTORE);
        self.todo.push(Do::LookForRoom);
        self.todo.push(Do::Tell(FromSite::Online(true)));
    }

    fn said(&mut self, talk: &Talk, result: Result<Vec<Arc<Offer>>, Trouble>, now: Instant) {
        let songs = match result {
            Ok(songs) => songs,
            Err(Trouble::SignedOut) => return self.session_ended(talk, now),
            Err(_) if matches!(talk, Talk::Alive) => {
                if matches!(
                    self.phase,
                    Phase::Asking | Phase::Proving(_) | Phase::Doubt(_)
                ) {
                    self.lose(now);
                }
                return;
            }
            Err(trouble) => return self.failed(trouble, now),
        };
        match talk {
            Talk::Alive => match self.phase {
                Phase::Asking | Phase::Proving(_) => self.works(now),
                Phase::Doubt(_) => self.phase = Phase::Online,
                _ => {}
            },
            Talk::Songs => {
                self.number += 1;
                let wanted: Vec<_> = songs.iter().map(|song| wanted(song)).collect();
                let question = Change::Find(self.number, wanted.clone());
                self.todo.push(Do::Keep(question));
                self.comparing = Some(Comparing {
                    number: self.number,
                    songs: wanted,
                    offers: songs,
                    fresh: mem::take(&mut self.fresh),
                    until: now + COMPARE,
                });
            }
            Talk::Like(offer, like) => {
                let tap = if *like { Tap::Liked } else { Tap::Neither };
                self.told(offer, tap);
            }
            Talk::Dislike(offer) => self.told(offer, Tap::Disliked),
            Talk::Started(_) | Talk::SignIn(_) => {}
        }
    }

    /// The site has a tap now, so it isn't sent again.
    fn told(&mut self, offer: &Offer, tap: Tap) {
        self.todo.push(Do::Keep(Change::Told(wanted(offer), tap)));
    }

    /// Something didn't work while the site was in use.
    fn failed(&mut self, trouble: Trouble, now: Instant) {
        if self.phase != Phase::Online {
            return;
        }
        if trouble == Trouble::SignedOut {
            self.phase = Phase::Doubt(now);
            return;
        }
        if trouble != Trouble::Gone {
            self.suspect(now);
        }
        self.bad += 1;
        self.good_since = Some(now);
        if self.bad >= MOST_BAD {
            self.lose(now);
        } else {
            self.phase = Phase::Doubt(now + SECOND_LOOK);
        }
    }

    /// Goes back to the songs on this device for a while.
    fn lose(&mut self, now: Instant) {
        println!("online: the site can't be used at the moment");
        self.suspect(now);
        // A session can also be broken in a way that the site doesn't mention.
        let renewed = |at: Instant| at + BETWEEN_RENEWALS > now;
        if self.failures > 0 && !self.renewed.is_some_and(renewed) {
            self.renewed = Some(now);
            self.session = false;
        }
        self.wait(now, Duration::ZERO);
    }

    fn wait(&mut self, now: Instant, least: Duration) {
        self.stop();
        let wait = Duration::from_secs(WAITS[self.failures.min(WAITS.len() - 1)]);
        self.failures += 1;
        self.phase = Phase::Wait(now + wait.max(least));
    }

    fn session_ended(&mut self, talk: &Talk, now: Instant) {
        self.session = false;
        if !self.online && !matches!(self.phase, Phase::Asking | Phase::Proving(_)) {
            return;
        }
        println!("online: the session has ended");
        let since = self.session_since.replace(now);
        if since.is_some_and(|since| since + GOOD_SESSION <= now) {
            self.session_waits = 0;
        }
        self.ended.push_back(now);
        let is_old = |at: &Instant| *at + SESSIONS_WITHIN <= now;
        while self.ended.front().is_some_and(is_old) {
            self.ended.pop_front();
        }
        if self.ended.len() >= MOST_SESSIONS {
            // Somebody may be signed in elsewhere. Nobody wins if both insist.
            self.ended.clear();
            let wait = AFTER_SESSIONS * 2u32.pow(self.session_waits.min(10));
            self.session_waits += 1;
            self.wait(now, wait.min(LONGEST_AFTER_SESSIONS));
            return;
        }
        // The music doesn't notice. What the site didn't take in is said again.
        if self.online && !matches!(talk, Talk::Alive | Talk::Songs) {
            self.talk.push_front(talk.clone());
        }
        self.sign_in();
    }

    fn wants_songs(&self) -> bool {
        self.need.more && self.comparing.is_none() && self.talking.is_none()
    }

    fn plan(&mut self, now: Instant) {
        // Skipping quickly must not leave a queue of downloads.
        if let Some((offer, stream)) = &self.fetching
            && !self.need.songs.iter().any(|song| Arc::ptr_eq(song, offer))
        {
            stream.drop_it();
        }
        let needed = &self.need.songs;
        self.let_go
            .retain(|(song, ..)| needed.iter().any(|other| Arc::ptr_eq(song, other)));
        if self.phase != Phase::Online {
            return;
        }
        if self.talking.is_none() {
            if let Some(talk) = self.talk.pop_front() {
                self.start(talk);
            } else if self.wants_songs() && self.list_at <= now {
                self.lists += 1;
                self.list_at = now
                    + match self.lists < MOST_LISTS {
                        true => BETWEEN_LISTS,
                        false => NEXT_LISTS,
                    };
                self.start(Talk::Songs);
            }
        }
        if self.fetching.is_none()
            && let Some(offer) = self.need.songs.iter().find(|song| {
                let mut let_go = self.let_go.iter();
                let waits = let_go.any(|(other, _, at)| Arc::ptr_eq(song, other) && *at > now);
                !waits && !self.is_here(song)
            })
        {
            let offer = offer.clone();
            // The music comes first.
            if let Some(stream) = &self.extra.looking {
                stream.drop_it();
            }
            let stream = Arc::new(Stream::default());
            self.fetching = Some((offer.clone(), stream.clone()));
            let sound = FromSite::Sound(offer.clone(), stream.clone());
            self.todo.push(Do::Tell(sound));
            if offer.has_artwork() {
                self.todo.push(Do::Picture(offer.clone()));
            }
            self.todo.push(Do::Fetch(offer, stream));
        }
        if self.fetching.is_none() && self.extra.wake().is_some_and(|at| at <= now) {
            self.extra.at = None;
            if mem::take(&mut self.extra.skip) {
                println!("online: no liked song this time, to be careful with the site");
            } else if self.extra.full {
                // By now there may be room again.
                self.todo.push(Do::LookForRoom);
            } else {
                self.number += 1;
                self.extra.question = Some(self.number);
                self.todo.push(Do::Keep(Change::Missing(self.number)));
            }
        }
        if self.syncing || self.restoring {
            return;
        }
        if self.sync_at <= now {
            self.syncing = true;
            self.todo.push(Do::Favorites);
        } else if self.restore_at.is_some_and(|at| at <= now) {
            self.restore_at = None;
            if !self.can_restore {
                return;
            }
            let given_up = |tries: &Tries| {
                tries.waiting || tries.failed >= MOST_RESTORES || tries.answered >= MOST_RESTORES
            };
            let except = self.restores.iter().filter(|(_, tries)| given_up(tries));
            let except = except.map(|(id, _)| id.clone()).collect();
            self.number += 1;
            self.restorable = Some(self.number);
            let question = Change::Restorable(self.number, except);
            self.todo.push(Do::Keep(question));
        }
    }

    /// Somebody who skips quickly doesn't need the song any more. If it is needed all the same,
    /// asking for it at once could go on for ever.
    fn was_let_go(&mut self, offer: Arc<Offer>, now: Instant) {
        if !self.need.songs.iter().any(|song| Arc::ptr_eq(song, &offer)) {
            return;
        }
        let mut before = self.let_go.iter();
        let before = before.position(|(song, ..)| Arc::ptr_eq(song, &offer));
        let times = before.map_or(0, |n| self.let_go.swap_remove(n).1);
        let wait = LONGEST_FETCH_AGAIN.min(FETCH_AGAIN * 2u32.pow(times.min(10)));
        self.let_go.push((offer, times + 1, now + wait));
    }

    /// Whatever goes wrong here, the site isn't flooded.
    fn count_requests(&mut self, now: Instant) {
        let is_request = |work: &&Do| {
            matches!(
                work,
                Do::Talk(_)
                    | Do::Fetch(..)
                    | Do::Picture(_)
                    | Do::Look(..)
                    | Do::Favorites
                    | Do::Restore(_)
            )
        };
        let new = self.todo.iter().filter(is_request).count();
        self.requests.extend(iter::repeat_n(now, new));
        while self.requests.front().is_some_and(|at| *at + MINUTE <= now) {
            self.requests.pop_front();
        }
        if self.requests.len() >= MOST_REQUESTS {
            println!("online: far too many requests, so the site is left alone for a while");
            self.requests.clear();
            self.wait(now, AFTER_REQUESTS);
        }
    }

    /// Whether the player has all of this song already.
    fn is_here(&self, song: &Arc<Offer>) -> bool {
        self.fetched.iter().any(|(offer, stream)| {
            Arc::ptr_eq(offer, song) && stream.upgrade().is_some_and(|stream| stream.is_whole())
        })
    }
}

pub fn wanted(offer: &Offer) -> Wanted {
    Wanted {
        id: offer.id.clone(),
        title: offer.details.title.clone(),
        artist: offer.details.artist.clone(),
    }
}

/// How long to wait before a login is tried again that got no clear answer.
fn wait_after(attempts: Attempts) -> Duration {
    // One that has worked before isn't likely to be locked out.
    let steps = match attempts.verdict {
        Verdict::Works => [0, 0, 0, 5, 15, 60],
        _ => [0, 5, 60, 6 * 60, 24 * 60, 24 * 60],
    };
    MINUTE * steps[(attempts.open as usize).min(steps.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::End;

    const SECOND: Duration = Duration::from_secs(1);

    /// A site that answers at once, as it is told to.
    struct World {
        relay: Relay,
        now: Instant,
        /// What the site says to everything.
        site: Result<(), Trouble>,
        welcome: Result<Welcome, Trouble>,
        /// What becomes of downloads while the site works.
        fetch: Result<(), Trouble>,
        /// A dislike that the site should take back, and what it says to that.
        disliked: Option<Wanted>,
        restore: Result<Option<bool>, Trouble>,
        /// How many liked songs are missing, and what becomes of looking for one. `None` means
        /// that it arrives.
        missing: usize,
        look: Option<Trouble>,
        careful: bool,
        /// Everything it was asked, with the time.
        asked: Vec<(Duration, String)>,
        told: Vec<String>,
        kept: Vec<Change>,
        attempts: Attempts,
        online: bool,
        state: State,
        start: Instant,
    }

    impl World {
        fn new(attempts: Attempts) -> Self {
            Self::with(attempts, Ok(Welcome::In))
        }

        fn with(attempts: Attempts, welcome: Result<Welcome, Trouble>) -> Self {
            let now = Instant::now();
            let mut world = Self {
                relay: Relay::new(now),
                now,
                site: Ok(()),
                fetch: Ok(()),
                disliked: None,
                restore: Ok(Some(true)),
                missing: 0,
                look: None,
                careful: false,
                welcome,
                asked: Vec::new(),
                told: Vec::new(),
                kept: Vec::new(),
                attempts,
                online: false,
                state: State::NoLogin,
                start: now,
            };
            world.relay.can_restore = true;
            world.hear(Event::Login(Some(("ann".into(), attempts))));
            world
        }

        fn hear(&mut self, event: Event) {
            let mut events = VecDeque::from([event]);
            while let Some(event) = events.pop_front() {
                let todo = self.relay.step(Some(event), self.now);
                events.extend(self.act(todo));
            }
        }

        /// Returns the answers.
        fn act(&mut self, todo: Vec<Do>) -> Vec<Event> {
            let mut answers = Vec::new();
            for work in todo {
                let time = self.now - self.start;
                match work {
                    Do::Talk(Talk::SignIn(attempts)) => {
                        self.asked.push((time, "sign in".into()));
                        self.attempts = attempts;
                        let sent = self.welcome != Err(Trouble::Unreachable);
                        answers.push(Event::Signed(self.welcome, sent));
                    }
                    Do::Talk(talk) => {
                        let name = match &talk {
                            Talk::Started(song) => format!("started {}", song.id),
                            Talk::Like(song, on) => format!("like {} {on}", song.id),
                            Talk::Dislike(song) => format!("dislike {}", song.id),
                            Talk::Songs => "songs".into(),
                            _ => "alive".into(),
                        };
                        self.asked.push((time, name));
                        let songs = vec![Offer::test("9", "Rain", "Ann", false)];
                        answers.push(Event::Said(self.site.map(|()| songs)));
                    }
                    Do::Fetch(song, stream) => {
                        self.asked.push((time, format!("sound {}", song.id)));
                        if stream.is_unwanted() {
                            answers.push(Event::Fetched(song, Err(Trouble::Unwanted)));
                            continue;
                        }
                        let result = self.site.and(self.fetch);
                        stream.finish(match result {
                            Ok(()) => End::Whole,
                            Err(_) => End::Broken,
                        });
                        // The player keeps it.
                        std::mem::forget(stream);
                        answers.push(Event::Fetched(song, result));
                    }
                    Do::Favorites => {
                        self.asked.push((time, "favorites".into()));
                        answers.push(Event::Favorites(self.site.map(|()| Vec::new())));
                    }
                    Do::Restore(song) => {
                        self.asked.push((time, format!("restore {}", song.id)));
                        answers.push(Event::Restored(song, self.restore));
                    }
                    Do::Keep(Change::Restorable(number, except)) => {
                        let song = self.disliked.clone();
                        let song = song.filter(|song| !except.contains(&song.id));
                        answers.push(Event::Restorable(number, song));
                    }
                    Do::Keep(Change::Missing(number)) => {
                        let song = (self.missing > 0).then(|| Missing {
                            song: Wanted {
                                id: format!("m{}", self.missing),
                                ..rain()
                            },
                            album: String::new(),
                            path: "x.mp3".into(),
                            tries: 0,
                            careful: self.careful,
                        });
                        answers.push(Event::Missing(number, song));
                    }
                    Do::Look(missing, stream) => {
                        self.asked.push((time, format!("look {}", missing.song.id)));
                        let offer = Offer::test(&missing.song.id, "Rain", "Ann", true);
                        let result = match self.look {
                            _ if stream.is_unwanted() => Err(Trouble::Unwanted),
                            Some(trouble) => Err(trouble),
                            None => Ok(Some(offer.clone())),
                        };
                        let arrived = result.is_ok();
                        answers.push(Event::Looked(missing, result));
                        if arrived {
                            self.missing -= 1;
                            answers.push(Event::Saved(offer, true));
                        }
                    }
                    Do::Tell(FromSite::Online(online)) => self.online = online,
                    Do::Tell(news) => self.told.push(format!("{news:?}")),
                    Do::Remember(attempts) => self.attempts = attempts,
                    Do::Keep(change) => self.kept.push(change),
                    Do::Show(state) => self.state = state,
                    Do::Picture(_) | Do::Save(_) | Do::LookForRoom => {}
                }
            }
            answers
        }

        fn pass(&mut self, time: Duration) {
            let end = self.now + time;
            let mut steps = 0;
            while let Some(at) = self.relay.wake().filter(|at| *at <= end) {
                self.now = self.now.max(at);
                let todo = self.relay.step(None, self.now);
                let answers = self.act(todo);
                answers.into_iter().for_each(|answer| self.hear(answer));
                steps += 1;
                assert!(steps < 100_000, "it never rests");
            }
            self.now = end;
        }

        fn asked(&mut self) -> Vec<String> {
            let asked = std::mem::take(&mut self.asked).into_iter();
            asked.map(|(_, what)| what).collect()
        }

        /// Songs that are played for so long each. Returns how many missing ones were asked for.
        fn play(&mut self, songs: usize, time: Duration) -> usize {
            self.asked.clear();
            for _ in 0..songs {
                self.hear(Event::Player(Say::Started(song("1", false), None)));
                self.pass(time);
            }
            let looks = self
                .asked
                .iter()
                .filter(|(_, what)| what.starts_with("look"));
            looks.count()
        }

        fn need(&mut self, songs: Vec<Arc<Offer>>, more: bool) {
            self.hear(Event::Player(Say::Need(Need { songs, more })));
        }
    }

    fn song(id: &str, liked: bool) -> Arc<Offer> {
        Offer::test(id, "Rain", "Ann", liked)
    }

    fn refused() -> Attempts {
        Attempts {
            verdict: Verdict::Refused,
            open: 0,
        }
    }

    #[test]
    fn a_working_site_is_used_at_once() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        assert!(world.online);
        assert_eq!(world.state, State::Online);
        assert_eq!(world.asked(), ["sign in", "favorites"]);
        assert_eq!(world.kept[0], Change::Account("ann".into()));
        // Nothing more happens until the player needs something.
        world.pass(Duration::from_secs(20 * 60 * 60));
        assert_eq!(world.asked(), [""; 0]);
        world.pass(Duration::from_secs(5 * 60 * 60));
        assert_eq!(world.asked(), ["favorites"]);
        world.need(vec![song("1", false), song("2", false)], true);
        assert_eq!(world.asked(), ["songs", "sound 1", "sound 2"]);
    }

    #[test]
    fn a_refused_password_is_never_sent_again() {
        let mut world = World::with(Attempts::default(), Ok(Welcome::Refused));
        world.pass(Duration::from_secs(30 * 24 * 60 * 60));
        assert_eq!(world.asked(), ["sign in"]);
        assert_eq!(world.attempts, refused());
        assert_eq!(world.state, State::Refused);
        world.hear(Event::OfflineOnly(true));
        world.hear(Event::OfflineOnly(false));
        // Not after a restart either.
        let mut world = World::new(world.attempts);
        world.pass(Duration::from_secs(30 * 24 * 60 * 60));
        assert_eq!(world.asked(), [""; 0]);
        // Only another login changes that.
        world.hear(Event::Login(Some(("bob".into(), Attempts::default()))));
        world.pass(SECOND);
        assert!(world.online);
    }

    #[test]
    fn a_login_without_a_clear_answer_is_tried_less_and_less_often() {
        // Killed in the middle of signing in, again and again.
        let mut attempts = Attempts::default();
        let mut waited = Vec::new();
        for _ in 0..6 {
            let mut world = World::new(attempts);
            world.pass(Duration::from_secs(48 * 60 * 60));
            waited.push(world.asked[0].0.as_secs() / 60);
            attempts.open += 1;
        }
        assert_eq!(waited, [0, 5, 60, 360, 1440, 1440]);

        let mut world = World::with(Attempts::default(), Ok(Welcome::Unclear));
        world.pass(Duration::from_secs(24 * 60 * 60));
        assert_eq!(world.state, State::Unclear);
        assert!(world.asked().len() <= 4);
        // Without a connection the login isn't sent, so there is no reason to hold back.
        let mut world = World::with(Attempts::default(), Err(Trouble::Unreachable));
        world.pass(Duration::from_secs(24 * 60 * 60));
        assert_eq!(world.state, State::Away);
        assert!((90..120).contains(&world.asked().len()));
    }

    #[test]
    fn a_lost_connection_leads_offline_quickly_and_back_carefully() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        world.site = Err(Trouble::Unreachable);
        world.hear(Event::Player(Say::Started(song("1", false), None)));
        assert!(world.online, "it may be bad luck");
        world.pass(3 * SECOND);
        assert!(!world.online);
        assert_eq!(world.asked(), ["started 1", "alive"]);

        // Back again, but only once it has worked for a while.
        world.site = Ok(());
        world.pass(16 * SECOND);
        assert!(!world.online);
        assert_eq!(world.asked(), ["alive"]);
        world.pass(PROOF);
        assert!(world.online);
    }

    #[test]
    fn a_connection_that_comes_and_goes_is_used_less_and_less() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        let mut changes = 0;
        // For a day, it works for 3 minutes and then breaks for one.
        for n in 0..24 * 60 {
            world.site = if n % 4 != 3 {
                Ok(())
            } else {
                Err(Trouble::Unreachable)
            };
            let before = world.online;
            world.hear(Event::Player(Say::Started(song("1", false), None)));
            world.pass(60 * SECOND);
            changes += usize::from(before && !world.online);
        }
        assert!(changes < 120, "{changes}");
        assert!(changes > 1);
    }

    #[test]
    fn an_ended_session_is_renewed_without_a_break_and_nothing_is_lost() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        world.site = Err(Trouble::SignedOut);
        world.welcome = Err(Trouble::Unreachable);
        world.hear(Event::Player(Say::Like(song("1", false), true)));
        // It could sign in at once, so the player never hears of it.
        assert!(!world.online);

        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        let talk = world.relay.step(
            Some(Event::Player(Say::Like(song("1", false), true))),
            world.now,
        );
        assert!(matches!(talk[..], [Do::Talk(Talk::Like(_, true))]));
        world.hear(Event::Said(Err(Trouble::SignedOut)));
        assert!(world.online);
        assert_eq!(world.asked(), ["sign in", "like 1 true"]);
        assert!(matches!(
            world.kept.last(),
            Some(Change::Told(_, Tap::Liked))
        ));
    }

    #[test]
    fn a_session_that_always_ends_does_not_cause_a_storm() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        world.site = Err(Trouble::SignedOut);
        for _ in 0..24 * 60 {
            world.need(vec![], true);
            world.pass(60 * SECOND);
        }
        // 15 minutes, 30, 60 … up to 6 hours, each time after three of them.
        let signed = sign_ins(&mut world);
        assert!((15..=27).contains(&signed), "{signed}");

        // Once a session has lasted, the short waits are back. A long wait alone isn't enough.
        world.site = Ok(());
        world.pass(Duration::from_secs(9 * 60 * 60));
        assert!(world.online);
        world.asked();
        world.site = Err(Trouble::SignedOut);
        for _ in 0..90 {
            world.need(vec![], true);
            world.pass(60 * SECOND);
        }
        let signed = sign_ins(&mut world);
        assert!((7..=12).contains(&signed), "{signed}");
    }

    fn sign_ins(world: &mut World) -> usize {
        let asked = world.asked();
        asked.iter().filter(|what| *what == "sign in").count()
    }

    #[test]
    fn a_session_that_ends_every_few_minutes_is_not_renewed_all_day() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        for _ in 0..24 * 60 / 8 {
            world.site = Err(Trouble::SignedOut);
            // Only this one. The report is made again with the new session.
            let started = Event::Player(Say::Started(song("1", false), None));
            let todo = world.relay.step(Some(started), world.now);
            world.site = Ok(());
            if !todo.is_empty() {
                world.asked.push((Duration::ZERO, "started".into()));
                world.hear(Event::Said(Err(Trouble::SignedOut)));
            }
            world.pass(8 * MINUTE);
        }
        let signed = sign_ins(&mut world);
        assert!(signed <= 30, "{signed}");
    }

    #[test]
    fn a_song_that_is_let_go_of_but_needed_is_not_asked_for_again_and_again() {
        let mut world = World::new(Attempts::default());
        world.fetch = Err(Trouble::Unwanted);
        world.pass(SECOND);
        world.asked.clear();
        let songs = [song("1", false), song("2", false)];
        world.need(vec![songs[0].clone()], false);
        world.pass(60 * MINUTE);
        let times: Vec<_> = world.asked.iter().map(|(at, _)| at.as_secs()).collect();
        assert_eq!(times[..6], [1, 5, 13, 29, 61, 125]);
        assert!(times.len() < 20, "{times:?}");
        // Another song doesn't have to wait, and neither does this one once it isn't stale.
        world.fetch = Ok(());
        world.asked();
        world.need(songs.to_vec(), false);
        assert_eq!(world.asked(), ["sound 2"]);
        world.need(vec![songs[1].clone()], false);
        world.need(songs.to_vec(), false);
        assert_eq!(world.asked(), ["sound 1"]);
        assert!(world.online);
    }

    #[test]
    fn the_site_is_never_flooded_but_skipping_quickly_is_fine() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        // For ten minutes, a song every second.
        for n in 0..600 {
            let id = n.to_string();
            world.need(vec![song(&id, false), song("next", false)], false);
            world.hear(Event::Player(Say::Started(song(&id, false), None)));
            world.pass(SECOND);
            assert!(world.online, "after {n}");
        }
        // Something that asks ten times a second, for a whole day.
        world.asked();
        for n in 0..24 * 60 * 60 * 10 {
            world.need(vec![song(&n.to_string(), false)], false);
            world.pass(SECOND / 10);
        }
        let asked = world.asked().len();
        assert!(
            (MOST_REQUESTS..120 * MOST_REQUESTS).contains(&asked),
            "{asked}"
        );
    }

    #[test]
    fn a_login_whose_past_is_lost_waits_for_somebody() {
        let lost = Attempts {
            verdict: Verdict::Lost,
            open: 0,
        };
        let mut world = World::new(lost);
        world.pass(Duration::from_secs(30 * 24 * 60 * 60));
        world.hear(Event::OfflineOnly(true));
        assert_eq!(world.state, State::Lost);
        world.hear(Event::OfflineOnly(false));
        world.pass(MINUTE);
        assert_eq!(world.asked(), [""; 0]);
        assert_eq!(world.state, State::Lost);
    }

    #[test]
    fn the_likes_are_not_read_again_after_every_short_break() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        // Every hour the connection is gone for 5 minutes.
        for _ in 0..24 {
            world.site = Err(Trouble::Unreachable);
            world.hear(Event::Player(Say::Trouble));
            world.pass(5 * MINUTE);
            assert!(!world.online);
            world.site = Ok(());
            world.pass(55 * MINUTE);
            assert!(world.online);
        }
        let asked = world.asked();
        let read = asked.iter().filter(|what| *what == "favorites").count();
        assert!((4..=5).contains(&read), "{read}");
    }

    #[test]
    fn offline_taps_reach_the_site_when_their_song_starts() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        for (id, site, tap) in [
            ("1", false, Some(Tap::Liked)),
            ("2", true, Some(Tap::Neither)),
            // The site has these already.
            ("3", true, Some(Tap::Liked)),
            ("4", false, Some(Tap::Neither)),
            ("5", true, None),
        ] {
            world.hear(Event::Player(Say::Started(song(id, site), tap)));
        }
        let expected = [
            "started 1",
            "like 1 true",
            "started 2",
            "like 2 false",
            "started 3",
            "started 4",
            "started 5",
        ];
        assert_eq!(world.asked(), expected);
        let told: Vec<_> = world.kept[2..]
            .iter()
            .map(|change| match change {
                Change::Told(song, tap) => (song.id.as_str(), *tap),
                _ => panic!(),
            })
            .collect();
        assert_eq!(told, [("1", Tap::Liked), ("2", Tap::Neither)]);
    }

    #[test]
    fn a_tap_that_the_site_does_not_hear_is_not_counted_as_told() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.kept.clear();
        world.site = Err(Trouble::Unreachable);
        world.hear(Event::Player(Say::Dislike(song("1", false))));
        world.pass(5 * SECOND);
        assert!(!world.online);
        // It isn't kept here either, because the library has it.
        world.asked();
        world.hear(Event::Player(Say::Dislike(song("2", false))));
        world.site = Ok(());
        world.pass(120 * SECOND);
        assert!(world.online);
        assert!(!world.asked().iter().any(|what| what.contains("dislike")));
        assert_eq!(world.kept, []);
    }

    #[test]
    fn offline_only_stops_everything() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.need(vec![song("1", false)], true);
        world.hear(Event::OfflineOnly(true));
        assert!(!world.online);
        assert_eq!(world.state, State::OfflineOnly);
        world.asked();
        world.hear(Event::Player(Say::Started(song("1", false), None)));
        world.pass(Duration::from_secs(48 * 60 * 60));
        assert_eq!(world.asked(), [""; 0]);
        world.hear(Event::OfflineOnly(false));
        world.pass(SECOND);
        assert!(world.online);
    }

    #[test]
    fn songs_that_never_arrive_lead_offline() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        let mut bad = 0;
        while world.online {
            world.fetch = Err(Trouble::Gone);
            world.need(vec![song(&bad.to_string(), false)], false);
            world.need(vec![], false);
            world.pass(5 * SECOND);
            bad += 1;
            assert!(bad < 10);
        }
        assert_eq!(bad, MOST_BAD);
        assert!(world.told.iter().any(|news| news.starts_with("Gone")));
    }

    #[test]
    fn skipping_quickly_leaves_only_the_last_download() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        let fetch = |todo: Vec<Do>| {
            todo.into_iter().find_map(|work| match work {
                Do::Fetch(song, stream) => Some((song, stream)),
                _ => None,
            })
        };
        let need = |song: Arc<Offer>| {
            let need = Need {
                songs: vec![song],
                more: false,
            };
            Some(Event::Player(Say::Need(need)))
        };
        let (first, stream) = fetch(world.relay.step(need(song("1", false)), world.now)).unwrap();
        assert!(fetch(world.relay.step(need(song("2", false)), world.now)).is_none());
        assert!(stream.is_unwanted());
        assert!(fetch(world.relay.step(need(song("3", false)), world.now)).is_none());
        let done = Event::Fetched(first, Err(Trouble::Unwanted));
        let (next, stream) = fetch(world.relay.step(Some(done), world.now)).unwrap();
        assert_eq!(next.id, "3");
        // Once it is here, the player isn't asked whether it noticed.
        stream.finish(End::Whole);
        let done = Event::Fetched(next, Ok(()));
        assert!(fetch(world.relay.step(Some(done), world.now)).is_none());

        // Neither does the download of another account go on.
        let (_, stream) = fetch(world.relay.step(need(song("4", false)), world.now)).unwrap();
        world.hear(Event::Login(Some(("bob".into(), Attempts::default()))));
        assert!(stream.is_unwanted());
        world.pass(SECOND);
        assert!(world.online);
        assert!(!world.asked().contains(&"sound 4".into()));
    }

    fn found(name: &str) -> Vec<Found> {
        vec![Found {
            path: name.into(),
            on_device: true,
            tap: Some(Tap::Liked),
            own: true,
            unknown: false,
            has_file: false,
            can_wait: false,
        }]
    }

    fn told_songs(world: &World) -> Vec<&String> {
        let told = world.told.iter();
        told.filter(|news| news.starts_with("Songs")).collect()
    }

    #[test]
    fn an_answer_about_another_list_is_not_used() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.need(vec![], true);
        let number = |world: &World| match world.kept.last() {
            Some(Change::Find(number, _)) => *number,
            other => panic!("{other:?}"),
        };
        let ann = number(&world);
        world.hear(Event::Login(Some(("bob".into(), Attempts::default()))));
        world.pass(SECOND);
        world.need(vec![], true);
        world.pass(SECOND);
        let bob = number(&world);
        assert_ne!(ann, bob);
        world.hear(Event::Found(ann, found("ann.mp3")));
        assert!(told_songs(&world).is_empty());
        world.hear(Event::Found(bob, found("bob.mp3")));
        assert!(told_songs(&world)[0].contains("bob.mp3"));
        // Twice is no problem either.
        world.hear(Event::Found(bob, found("bob.mp3")));
        assert_eq!(told_songs(&world).len(), 1);
    }

    #[test]
    fn songs_play_even_if_the_library_does_not_answer() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.need(vec![], true);
        world.pass(COMPARE - SECOND);
        assert!(told_songs(&world).is_empty());
        world.pass(SECOND);
        // Nothing is claimed that nobody knows, and nothing is saved twice.
        let song = told_songs(&world)[0];
        assert!(song.contains("on_device: true, tap: None, own: false"));
        assert!(world.online);
        // An error counts at once.
        world.need(vec![], true);
        world.pass(BETWEEN_LISTS);
        world.hear(Event::Found(world.relay.number, vec![]));
        assert_eq!(told_songs(&world).len(), 2);
    }

    #[test]
    fn a_site_whose_lists_never_play_is_asked_less_often() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        world.need(vec![], true);
        world.pass(Duration::from_secs(60 * 60));
        let lists = world.asked().len();
        assert!((5..20).contains(&lists), "{lists}");
        // A song that starts shows that all is well.
        world.hear(Event::Player(Say::Started(song("1", false), None)));
        world.pass(NEXT_LISTS + SECOND);
        world.pass(BETWEEN_LISTS + SECOND);
        assert!(world.asked().len() >= 3);
    }

    #[test]
    fn a_session_with_which_nothing_works_is_renewed_now_and_then() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.need(vec![], true);
        world.asked();
        // The site knows who it is, but every list is a page about an error.
        let mut asked = Vec::new();
        let mut losses = 0;
        let end = world.now + Duration::from_secs(24 * 60 * 60);
        while let Some(at) = world.relay.wake().filter(|at| *at <= end) {
            world.now = world.now.max(at);
            let mut todo = VecDeque::from(world.relay.step(None, world.now));
            while let Some(work) = todo.pop_front() {
                let answer = match work {
                    Do::Talk(Talk::SignIn(_)) => {
                        asked.push((losses, "sign in"));
                        Event::Signed(Ok(Welcome::In), true)
                    }
                    Do::Talk(Talk::Songs) => {
                        asked.push((losses, "songs"));
                        Event::Said(Err(Trouble::Strange))
                    }
                    Do::Talk(_) => {
                        asked.push((losses, "alive"));
                        Event::Said(Ok(vec![]))
                    }
                    Do::Tell(FromSite::Online(false)) => {
                        losses += 1;
                        continue;
                    }
                    Do::Favorites => Event::Favorites(Err(Trouble::Strange)),
                    _ => continue,
                };
                todo.extend(world.relay.step(Some(answer), world.now));
            }
        }
        let signed: Vec<_> = asked
            .iter()
            .filter(|(_, what)| *what == "sign in")
            .collect();
        // Only after the second time in a row, and then once in an hour.
        assert_eq!(signed[0].0, 2);
        assert!((12..=24).contains(&signed.len()), "{}", signed.len());
        assert!(asked.len() < 1000, "{}", asked.len());
    }

    #[test]
    fn the_switch_does_not_shorten_the_wait_for_another_attempt() {
        let now = Instant::now();
        let mut relay = Relay::new(now);
        let attempts = Attempts {
            verdict: Verdict::Unknown,
            open: 1,
        };
        relay.step(Some(Event::Login(Some(("ann".into(), attempts)))), now);
        let now = now + 5 * MINUTE;
        let todo = relay.step(None, now);
        assert!(matches!(todo[..], [Do::Talk(Talk::SignIn(_))]));
        relay.step(Some(Event::OfflineOnly(true)), now);
        relay.step(Some(Event::OfflineOnly(false)), now);
        // The answer to the first attempt.
        let answer = Event::Signed(Ok(Welcome::Unclear), true);
        let todo = relay.step(Some(answer), now + SECOND);
        assert!(!todo.iter().any(|work| matches!(work, Do::Talk(_))));
        assert!(relay.wake().unwrap() >= now + 60 * MINUTE);
        relay.step(Some(Event::OfflineOnly(true)), now + SECOND);
        relay.step(Some(Event::OfflineOnly(false)), now + SECOND);
        assert!(relay.wake().unwrap() >= now + 60 * MINUTE);
    }

    #[test]
    fn a_connection_that_is_too_slow_counts_as_trouble() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        let mut waited = Vec::new();
        for _ in 0..4 {
            assert!(world.online);
            world.hear(Event::Player(Say::TooSlow));
            assert!(!world.online);
            let start = world.now;
            while !world.online {
                world.pass(SECOND);
            }
            waited.push((world.now - start).as_secs());
        }
        assert!(waited.is_sorted() && waited[3] >= 120, "{waited:?}");
    }

    #[test]
    fn a_session_that_ended_over_night_does_not_cost_a_day_of_likes() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.asked();
        world.site = Err(Trouble::SignedOut);
        world.now += NEXT_SYNC;
        let todo = world.relay.step(None, world.now);
        assert!(matches!(todo[..], [Do::Favorites]));
        // `Alive` says the same, so it signs in again.
        let ended = Event::Favorites(Err(Trouble::SignedOut));
        let todo = world.relay.step(Some(ended), world.now);
        let answers = world.act(todo);
        world.site = Ok(());
        answers.into_iter().for_each(|answer| world.hear(answer));
        world.pass(2 * MINUTE);
        assert!(world.online);
        assert_eq!(world.asked(), ["alive", "sign in", "favorites"]);
    }

    fn rain() -> Wanted {
        Wanted {
            id: "5".into(),
            title: "Rain".into(),
            artist: "Ann".into(),
        }
    }

    #[test]
    fn a_dislike_is_taken_back_on_the_site_without_waiting_for_the_song() {
        let restores = |world: &mut World| {
            let asked = world.asked().into_iter();
            asked.filter(|what| what == "restore 5").count()
        };
        // From before it was online.
        let mut world = World::new(Attempts::default());
        world.disliked = Some(rain());
        world.pass(SECOND);
        assert_eq!(restores(&mut world), 0);
        world.pass(BEFORE_RESTORE);
        assert_eq!(restores(&mut world), 1);
        let told = Change::Told(rain(), Tap::Neither);
        assert_eq!(world.kept.last(), Some(&told));
        world.disliked = None;
        world.pass(60 * MINUTE);
        assert_eq!(restores(&mut world), 0);

        // While it is online, but only once nobody corrects it any more.
        world.disliked = Some(rain());
        world.hear(Event::Player(Say::Restore));
        world.pass(BEFORE_RESTORE - SECOND);
        assert_eq!(restores(&mut world), 0);
        world.kept.clear();
        // The answer says nothing, so the page has to show it at the next reading.
        world.restore = Ok(None);
        world.pass(12 * 60 * MINUTE);
        assert_eq!(restores(&mut world), 1);
        assert_eq!(world.kept, []);
        world.pass(10 * 24 * 60 * MINUTE);
        assert_eq!(restores(&mut world), MOST_RESTORES - 1);

        // Without an answer it is tried a few times, until the next day.
        let mut world = World::new(Attempts::default());
        world.disliked = Some(rain());
        world.restore = Err(Trouble::Unreachable);
        world.pass(12 * 60 * MINUTE);
        assert_eq!(restores(&mut world), MOST_RESTORES);
        assert!(world.online);
        // Offline only and another account end it.
        world.hear(Event::OfflineOnly(true));
        world.hear(Event::Player(Say::Restore));
        world.pass(48 * 60 * MINUTE);
        assert_eq!(restores(&mut world), 0);
    }

    /// A site that is used, and a list of liked songs that aren't here.
    fn world_with_missing(count: usize) -> World {
        let mut world = World::new(Attempts::default());
        world.relay.can_look = true;
        world.missing = count;
        world.pass(MINUTE);
        assert!(world.online);
        world.kept.clear();
        world
    }

    const SONG: Duration = Duration::from_secs(4 * 60);

    #[test]
    fn every_song_that_is_played_brings_one_missing_liked_song() {
        let mut world = world_with_missing(12);
        assert_eq!(world.play(10, SONG), 10);
        assert_eq!(world.missing, 2);
        let saved = |id: &str| Change::LookedFor(id.into(), Outcome::Saved);
        assert_eq!(world.kept[..2], [saved("m12"), saved("m11")]);
        // Nobody listens to a song for a whole day, but if they do, it is still only one.
        assert_eq!(world.play(1, REST), 1);
        // Skipping brings none, however long it goes on.
        assert_eq!(world.play(200, Duration::from_secs(20)), 0);
        world.pass(SONG);
        assert_eq!(world.missing, 0);
        assert_eq!(world.play(10, SONG), 0);
        // Without the private file nobody looks for any.
        let mut world = world_with_missing(5);
        world.relay.can_look = false;
        assert_eq!(world.play(10, SONG), 0);
    }

    #[test]
    fn wrong_names_cost_only_a_few_requests() {
        let mut world = world_with_missing(5);
        world.look = Some(Trouble::Gone);
        assert_eq!(world.play(4, SONG), 4 * MOST_NAMES);
        let wrong = Change::LookedFor("m5".into(), Outcome::WrongName);
        assert!(world.kept.iter().all(|change| *change == wrong));
        // That is no trouble.
        assert!(world.online);
        world.look = None;
        assert_eq!(world.play(4, SONG), 4);
    }

    #[test]
    fn the_first_sign_of_trouble_ends_it_for_a_day() {
        let slow = |world: &World| world.kept.contains(&Change::SlowSite);
        let day = |world: &mut World| world.play(23 * 15, SONG);
        for trouble in [Trouble::Strange, Trouble::Unreachable] {
            let mut world = world_with_missing(9000);
            assert_eq!(world.play(3, SONG), 3);
            world.look = Some(trouble);
            assert_eq!(world.play(1, SONG), 1);
            assert!(slow(&world), "{trouble:?}");
            world.look = None;
            // The music goes on as before.
            assert!(world.online);
            assert_eq!(day(&mut world), 0);
            // Then only every second song brings one, as the library says.
            world.careful = true;
            world.pass(60 * MINUTE);
            assert_eq!(world.play(20, SONG), 10);
        }

        // The site doesn't say what comes next any more, or a song doesn't arrive.
        for say in [None, Some(Say::Trouble), Some(Say::TooSlow)] {
            let mut world = world_with_missing(9000);
            assert_eq!(world.play(3, SONG), 3);
            match say {
                Some(say) => world.hear(Event::Player(say)),
                None => {
                    world.site = Err(Trouble::Strange);
                    world.need(vec![], true);
                    world.site = Ok(());
                }
            }
            assert!(slow(&world));
            assert_eq!(day(&mut world), 0);
            world.pass(60 * MINUTE);
            assert!(world.play(5, SONG) > 0);
        }

        // Long after the last one it can't be the reason, and a song that is gone isn't either.
        let mut world = world_with_missing(9000);
        assert_eq!(world.play(3, SONG), 3);
        world.fetch = Err(Trouble::Gone);
        world.need(vec![song("1", false)], false);
        assert!(!slow(&world));
        world.fetch = Ok(());
        world.pass(RELATED);
        world.hear(Event::Player(Say::Trouble));
        assert!(!slow(&world));
        // An ended session is usual.
        assert_eq!(world.play(3, SONG), 3);
        world.look = Some(Trouble::SignedOut);
        assert_eq!(world.play(1, SONG), 1);
        assert!(!slow(&world) && world.online);
    }

    #[test]
    fn the_music_always_comes_before_a_missing_song() {
        let mut world = world_with_missing(5);
        world.hear(Event::Player(Say::Started(song("1", false), None)));
        world.now += PLAYED;
        let todo = world.relay.step(None, world.now);
        let [Do::Keep(Change::Missing(number))] = todo[..] else {
            panic!("{todo:?}");
        };
        let missing = Missing {
            song: rain(),
            album: String::new(),
            path: "x.mp3".into(),
            tries: 0,
            careful: false,
        };
        let answer = Event::Missing(number, Some(missing.clone()));
        let todo = world.relay.step(Some(answer), world.now);
        let [Do::Look(_, stream)] = &todo[..] else {
            panic!("{todo:?}");
        };
        assert!(!stream.is_unwanted());
        // Somebody skips, so the next song has to come at once.
        world.need(vec![song("2", false)], false);
        assert!(stream.is_unwanted());
        world.asked();
        world.hear(Event::Looked(missing, Err(Trouble::Unwanted)));
        world.pass(60 * MINUTE);
        assert_eq!(world.asked(), [""; 0]);
        // It was nobody's fault, so the next song brings it.
        assert!(!world.kept.contains(&Change::SlowSite));
        assert_eq!(world.play(1, SONG), 1);

        // A song that the site plays anyway isn't brought as well.
        let mut world = world_with_missing(5);
        world.need(vec![song("m5", true)], false);
        assert_eq!(world.play(1, SONG), 0);
        // Without room only the room is looked at.
        world.need(vec![], false);
        world.hear(Event::Full(true));
        assert_eq!(world.play(3, SONG), 0);
        world.hear(Event::Full(false));
        assert_eq!(world.play(3, SONG), 3);
        // Offline only is meant for everything.
        world.hear(Event::OfflineOnly(true));
        assert_eq!(world.play(3, SONG), 0);
    }

    #[test]
    fn a_dislike_of_the_old_account_is_not_taken_back_with_the_new_one() {
        let mut world = World::new(Attempts::default());
        world.pass(SECOND);
        world.hear(Event::Player(Say::Restore));
        world.now += BEFORE_RESTORE;
        let todo = world.relay.step(None, world.now);
        let [Do::Keep(Change::Restorable(number, _))] = todo[..] else {
            panic!("{todo:?}");
        };
        world.hear(Event::Login(Some(("bob".into(), Attempts::default()))));
        world.pass(SECOND);
        assert!(world.online);
        world.asked();
        world.hear(Event::Restorable(number, Some(rain())));
        assert_eq!(world.asked(), [""; 0]);
    }
}
