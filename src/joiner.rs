//! Decides which Wi-Fi network to use, and what the Wi-Fi pages show.
//!
//! It knows nothing about D-Bus. It is told what there is and what somebody pressed, and says
//! what should happen. A network that didn't work leaves nothing behind, and the player returns
//! to the one from before.

use std::{
    collections::HashMap,
    mem,
    time::{Duration, Instant},
};

use crate::network::{
    Action, Active, Adapter, Answer, Entry, Lock, Name, Password, Profile, Radio, Sign, Step,
    Trouble, is_ours, new_id,
};

/// The network service itself gives up a little earlier in both cases. It asks for an address for
/// 45 seconds, or for 20 if it has already got one of the other kind.
const JOIN: Duration = Duration::from_secs(45);
const ADDRESS: Duration = Duration::from_secs(55);
/// How long an attempt may be out of sight, for example while the old connection ends.
const LOST: Duration = Duration::from_secs(15);
const SAVE: Duration = Duration::from_secs(10);
/// After a wrong password with WPA3. A second try usually starts within this time, and an
/// attempt that comes further isn't ended.
const SECOND_CHANCE: Duration = Duration::from_secs(8);
/// The network service only gives full seconds for when it has seen a network.
const ROUNDING: Duration = Duration::from_secs(2);
/// Before a profile that is still there is deleted once more.
const DELETE: Duration = Duration::from_secs(60);
/// The network service often returns to the old network by itself.
const RETURN: Duration = Duration::from_secs(2);
const RETURN_AGAIN: Duration = Duration::from_secs(20);
/// The second one is only in case the first one got lost. More would keep the network service from
/// trying other saved networks when this one has gone. It goes on alone.
const RETURNS: u32 = 2;
/// Between two searches while the list is open. Searching disturbs everything else on the air a
/// little, including Bluetooth.
const PAUSE: Duration = Duration::from_secs(30);
const LONGEST_SEARCH: Duration = Duration::from_secs(12);
/// More networks than this help nobody.
const MOST_ROWS: usize = 40;

/// What the screen shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    /// There is Wi-Fi hardware, and the network service is running.
    pub available: bool,
    pub on: bool,
    /// The network that works now, or nothing.
    pub network: String,
    /// How well it is received, from 1 to 4.
    pub bars: u32,
    /// The connection goes through a cable.
    pub cable: bool,
    pub searching: bool,
    /// Somebody is waiting for a network.
    pub busy: bool,
    pub message: String,
    pub rows: Vec<Row>,
}

/// How an attempt ended, if another page should open now.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    Joined,
    /// The saved password of the network with this key seems to be wrong.
    AskPassword(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub key: String,
    pub name: String,
    pub state: String,
    /// From 0 to 4.
    pub bars: u32,
    pub locked: bool,
    pub connected: bool,
    /// This app saved it, so it can be forgotten here.
    pub ours: bool,
    pub tap: Tap,
}

/// What a tap on a network leads to.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tap {
    #[default]
    Nothing,
    Connect,
    Password,
    /// Anybody can join it, so it asks first.
    Confirm,
}

/// An attempt to join a network. There is never more than one.
#[derive(Debug)]
struct Job {
    number: u32,
    /// The id of its profile.
    id: String,
    name: Name,
    lock: Lock,
    wpa3: bool,
    /// Only for a new network.
    entry: Option<Entry>,
    since: Instant,
    sign: Sign,
    begun: bool,
    /// It is in the network, and only the address is missing.
    address: bool,
    until: Instant,
    lost_since: Option<Instant>,
}

/// The way back to the network from before.
#[derive(Debug)]
struct Return {
    at: Instant,
    tries: u32,
}

#[derive(Debug)]
enum Search {
    /// Not before this.
    Waiting(Instant),
    /// With the number of the last search, which changes when this one ends.
    Running(i64, Instant),
}

/// All that sends out the same name.
#[derive(Clone, Debug, PartialEq)]
struct Group {
    name: Name,
    lock: Lock,
    wpa3: bool,
    strength: u8,
}

#[derive(Debug, Default)]
pub struct Joiner {
    todo: Vec<(Action, u32)>,
    radio: Option<Radio>,
    /// The id of the last profile that worked. A failed attempt ends here again.
    home: Option<String>,
    job: Option<Job>,
    jobs: u32,
    /// A new network that works, until it is on the disk.
    saving: Option<(Entry, Instant)>,
    /// The id of a network that works but couldn't be saved.
    unsaved: Option<String>,
    back: Option<Return>,
    /// Profiles that are being deleted, and when to try again.
    leaving: HashMap<String, Instant>,

    /// Only while the list is open.
    search: Option<Search>,
    /// Rows only change places after a search, so that nothing moves under a finger.
    order: Vec<Name>,
    ordered_at: Option<i64>,

    message: String,
    end: Option<End>,
}

impl Joiner {
    /// `None` while the network service doesn't answer.
    pub fn set_radio(&mut self, radio: Option<Radio>, now: Instant) {
        self.radio = radio;
        if self.adapter().is_none() {
            self.search
                .iter_mut()
                .for_each(|search| *search = Search::Waiting(now));
            if self.job.is_some() {
                self.failed(Trouble::Other, now);
            }
            return;
        }
        self.sort();
        if let Some(Search::Running(before, _)) = self.search
            && self
                .adapter()
                .is_some_and(|adapter| adapter.searched != before)
        {
            self.search = Some(Search::Waiting(now + PAUSE));
        }
        if let Some((entry, _)) = &self.saving
            && self.profile(&entry.id).is_some_and(|profile| profile.saved)
        {
            let entry = entry.clone();
            self.saving = None;
            self.forget_older(&entry);
        }

        let active = self
            .active()
            .map(|(active, profile)| (active.ready, profile.id.clone(), profile.saved));
        if let Some(job) = &mut self.job {
            match active {
                Some((true, id, _)) if id == job.id => self.succeeded(now),
                Some((false, id, _)) if id == job.id => job.lost_since = None,
                _ => {
                    job.lost_since.get_or_insert(now);
                }
            }
        } else if let Some((ready, id, saved)) = active
            && ready
            && saved
        {
            // Once it was asked to return, another network that works is just as good. It
            // would only be disturbed.
            if self.back.as_ref().is_none_or(|back| back.tries > 0) {
                self.back = None;
                self.home = Some(id);
            } else if self.home == Some(id) {
                self.back = None;
            }
        }
    }

    /// The adapter with this path has come further with joining a network.
    pub fn step(&mut self, adapter: &str, step: Step, now: Instant) {
        if self.adapter().is_none_or(|known| known.path != adapter) {
            return;
        }
        let sign = self.sign();
        let Some(job) = &mut self.job else { return };
        match step {
            Step::Begun => job.begun = true,
            // Whatever came before belongs to the old connection.
            _ if !job.begun => {}
            Step::Address => {
                job.address = true;
                job.until = now + ADDRESS;
            }
            Step::Failed(reason) => {
                println!("wifi: joining failed, reason {reason}");
                let trouble = Trouble::new(reason, job.lock, sign);
                self.failed(trouble, now);
            }
        }
    }

    /// Something was heard from a network.
    pub fn heard(&mut self, sign: Sign, now: Instant) {
        // Before that it can only be about the old connection.
        let Some(job) = self.job.as_mut().filter(|job| job.begun) else {
            return;
        };
        let sign = sign.about(job.lock, job.wpa3);
        if sign > job.sign {
            job.sign = sign;
            if sign == Sign::WrongKey && !job.address {
                // The network service would go on for much longer.
                job.until = job.until.min(now + SECOND_CHANCE);
            }
        }
    }

    /// The network service has answered. `number` is the attempt that `action` was for.
    pub fn answered(&mut self, action: &Action, number: u32, answer: Answer, now: Instant) {
        if answer.is_ok() {
            return;
        }
        match action {
            Action::Try(_) | Action::Use(_) if self.is_job(number) => {
                self.failed(Trouble::Other, now);
            }
            Action::Save { entry, .. } => self.not_saved(&entry.id),
            Action::Search if self.search.is_some() => {
                self.search = Some(Search::Waiting(now + PAUSE / 2));
            }
            Action::Power(_) => self.message = "Wi-Fi didn't switch on. Try again.".into(),
            _ => {}
        }
    }

    /// The list was opened or closed.
    pub fn open_page(&mut self, open: bool, now: Instant) {
        if open == self.search.is_some() {
            return;
        }
        self.search = open.then_some(Search::Waiting(now));
        self.ordered_at = None;
        self.sort();
    }

    /// Nobody needs to read it any more.
    pub fn clear_message(&mut self) {
        self.message.clear();
    }

    /// Somebody wants a new list now.
    pub fn search(&mut self, now: Instant) {
        if let Some(Search::Waiting(at)) = &mut self.search {
            *at = now;
            self.message.clear();
        }
    }

    pub fn switch_on(&mut self) {
        self.message.clear();
        self.todo.push((Action::Power(true), 0));
    }

    /// Joins a network that is saved.
    pub fn connect(&mut self, key: &str, now: Instant) {
        let Some(group) = self.found(key) else { return };
        match self.saved(&group).cloned() {
            Some(profile) => self.begin(&group, profile.id, Err(profile.path), now),
            None => self.refuse(Trouble::Changed),
        }
    }

    /// Joins a network without a password, after somebody has agreed to that.
    pub fn join_open(&mut self, key: &str, now: Instant) {
        let Some(group) = self.found(key) else { return };
        match group.lock.is_open() {
            true => self.begin_new(&group, Password::default(), now),
            false => self.refuse(Trouble::Changed),
        }
    }

    /// Joins a network with a password that was typed. A network that is saved already keeps its
    /// old password until the new one has worked.
    pub fn join(&mut self, key: &str, password: Password, now: Instant) {
        let Some(group) = self.found(key) else { return };
        if group.lock.needs_password() {
            self.begin_new(&group, password, now);
        } else if group.lock.is_open() {
            // It may only pretend to be the network that the password is for.
            self.refuse(Trouble::OnlyOpen);
        } else {
            self.refuse(Trouble::Changed);
        }
    }

    /// The network that was just chosen on the screen. It may have gone since then.
    fn found(&mut self, key: &str) -> Option<Group> {
        let group = self.group(key);
        if group.is_none() {
            self.refuse(Trouble::OutOfReach);
        }
        group
    }

    /// Says why nothing begins.
    fn refuse(&mut self, trouble: Trouble) {
        // A second tap changes nothing about the attempt that the first one began.
        if self.job.is_none() {
            self.message = trouble.text().into();
        }
    }

    fn begin_new(&mut self, group: &Group, password: Password, now: Instant) {
        let entry = Entry {
            id: new_id(),
            name: group.name.clone(),
            lock: group.lock,
            password,
        };
        self.begin(group, entry.id.clone(), Ok(entry), now);
    }

    /// `how` is a new network, or the path of a saved one.
    fn begin(&mut self, group: &Group, id: String, how: Result<Entry, String>, now: Instant) {
        if self.job.is_some() || self.adapter().is_none() {
            return;
        }
        self.message.clear();
        self.back = None;
        self.jobs += 1;
        let (action, entry) = match how {
            Ok(entry) => (Action::Try(entry.clone()), Some(entry)),
            Err(path) => (Action::Use(path), None),
        };
        self.job = Some(Job {
            number: self.jobs,
            id,
            name: group.name.clone(),
            lock: group.lock,
            wpa3: group.wpa3,
            entry,
            since: now,
            sign: Sign::Silent,
            begun: false,
            address: false,
            until: now + JOIN,
            lost_since: None,
        });
        self.todo.push((action, self.jobs));
    }

    /// Somebody doesn't want to wait any longer.
    pub fn cancel(&mut self, now: Instant) {
        // Never tells the network service to stop: it would then stay away from that network until
        // a restart, even if it is the only one. So a saved one may still connect after this.
        if self.job.take().is_some() {
            self.message.clear();
            self.go_back(now);
        }
    }

    /// Removes a network that this app saved.
    pub fn forget(&mut self, key: &str, now: Instant) {
        if self.job.is_some() {
            return;
        }
        let ours: Vec<Profile> = self
            .profiles()
            .filter(|profile| profile.name.key() == key && is_ours(&profile.id))
            .cloned()
            .collect();
        for profile in ours {
            if self.home.as_ref() == Some(&profile.id) {
                self.home = None;
            }
            self.message = format!("{} was forgotten.", profile.name.text());
            self.delete(&profile, now);
        }
    }

    /// What has to be done now, after anything changed or when `next` says so.
    pub fn think(&mut self, now: Instant) -> Vec<(Action, u32)> {
        if let Some(job) = &self.job {
            let lost = job.lost_since.is_some_and(|since| since + LOST <= now);
            if job.until <= now || lost {
                println!("wifi: joining took too long");
                let trouble = match job.address {
                    true => Trouble::NoAddress,
                    false if job.sign == Sign::WrongKey => Trouble::WrongPassword,
                    false => Trouble::NoAnswer,
                };
                self.failed(trouble, now);
            }
        }
        if let Some((entry, until)) = &self.saving
            && *until <= now
        {
            let id = entry.id.clone();
            self.not_saved(&id);
        }
        self.clean_up(now);
        self.think_back(now);
        self.think_search(now);
        mem::take(&mut self.todo)
    }

    /// When to think again even if nothing changes.
    pub fn next(&self, now: Instant) -> Option<Instant> {
        let search = self.search.as_ref().map(|search| match search {
            Search::Waiting(at) | Search::Running(_, at) => *at,
        });
        let job = self.job.as_ref();
        [
            job.map(|job| job.until),
            job.and_then(|job| Some(job.lost_since? + LOST)),
            self.saving.as_ref().map(|(_, until)| *until),
            self.back.as_ref().map(|back| back.at),
            self.leaving.values().min().copied(),
            search,
        ]
        .into_iter()
        .flatten()
        // Whatever is over was dealt with, or can't be helped.
        .filter(|at| *at > now)
        .min()
    }

    /// How long what is known stays good enough. Not everything that changes is reported.
    pub fn freshness(&self) -> Duration {
        let changing = self.job.is_some() || self.back.is_some();
        Duration::from_secs(if changing {
            2
        } else if self.search.is_some() {
            5
        } else {
            20
        })
    }

    pub fn view(&self) -> View {
        let ready = self.active().filter(|(active, _)| active.ready);
        // What is only being tried doesn't count before it has worked.
        let ready = ready.filter(|(_, profile)| !self.is_attempt(profile));
        View {
            available: self.adapter().is_some(),
            on: self.radio.as_ref().is_some_and(|radio| radio.on),
            network: ready.map_or_else(String::new, |(_, profile)| profile.name.text()),
            bars: ready.map_or(0, |(active, _)| bars(active.strength).max(1)),
            cable: self.radio.as_ref().is_some_and(|radio| radio.cable),
            searching: matches!(self.search, Some(Search::Running(..))),
            busy: self.job.is_some(),
            message: self.message.clone(),
            rows: self.rows(),
        }
    }

    pub fn take_end(&mut self) -> Option<End> {
        self.end.take()
    }

    fn rows(&self) -> Vec<Row> {
        let Some(adapter) = self.adapter() else {
            return Vec::new();
        };
        let mut groups = groups(adapter);
        // The one in use comes first, even if the last search has missed it.
        let current = match (&self.job, self.active()) {
            (Some(job), _) => Some((&job.name, job.lock)),
            (None, Some((_, profile))) => Some((&profile.name, profile.lock)),
            (None, None) => None,
        };
        if let Some((name, lock)) = current
            && !groups.iter().any(|group| group.name == *name)
        {
            let strength = 0;
            let name = name.clone();
            groups.push(Group {
                name,
                lock,
                wpa3: false,
                strength,
            });
        }
        groups.sort_by_key(|group| {
            let first = current.is_some_and(|(name, _)| *name == group.name);
            let place = self.order.iter().position(|name| *name == group.name);
            (!first, place.unwrap_or(usize::MAX))
        });
        groups.truncate(MOST_ROWS);
        let mut rows: Vec<Row> = groups.iter().map(|group| self.row(group)).collect();
        // Saved ones that are far away can still be forgotten.
        for profile in self.profiles() {
            let key = profile.name.key();
            if profile.saved && is_ours(&profile.id) && !rows.iter().any(|row| row.key == key) {
                rows.push(Row {
                    key,
                    name: profile.name.text(),
                    state: "Saved, but out of reach".into(),
                    locked: !profile.lock.is_open(),
                    ours: true,
                    ..Row::default()
                });
            }
        }
        rows
    }

    fn row(&self, group: &Group) -> Row {
        let active = self
            .active()
            .filter(|(_, profile)| profile.name == group.name);
        let connected = active
            .is_some_and(|(active, profile)| active.ready && !self.is_attempt(profile))
            && self.job.is_none();
        let trying = match &self.job {
            Some(job) => job.name == group.name,
            None => active.is_some_and(|(active, _)| !active.ready),
        };
        let (state, tap) = if trying {
            ("Connecting…", Tap::Nothing)
        } else if connected {
            ("Connected", Tap::Nothing)
        } else if self.saved(group).is_some() {
            ("Saved", Tap::Connect)
        } else {
            match group.lock {
                Lock::Password | Lock::Wpa3 => ("Needs a password", Tap::Password),
                Lock::Open | Lock::Unasked => ("Open to everybody", Tap::Confirm),
                Lock::Enterprise => (
                    "The player can't join it, because it asks for a user name",
                    Tap::Nothing,
                ),
                Lock::Wep => (
                    "The player can't join it, because its protection is too old",
                    Tap::Nothing,
                ),
            }
        };
        let strength = active.filter(|(active, _)| active.ready);
        Row {
            key: group.name.key(),
            name: group.name.text(),
            state: state.into(),
            bars: bars(strength.map_or(group.strength, |(active, _)| active.strength)),
            locked: !group.lock.is_open(),
            connected,
            ours: self
                .profiles()
                .any(|profile| profile.saved && profile.name == group.name && is_ours(&profile.id)),
            tap,
        }
    }

    /// Puts the strongest first.
    fn sort(&mut self) {
        let Some(adapter) = self.adapter() else {
            return;
        };
        let searched = Some(adapter.searched);
        let mut groups = groups(adapter);
        groups.sort_by_key(|group| 100 - group.strength.min(100));
        if self.ordered_at != searched {
            self.order.clear();
            self.ordered_at = searched;
        }
        for group in groups {
            if !self.order.contains(&group.name) {
                self.order.push(group.name);
            }
        }
    }

    fn think_search(&mut self, now: Instant) {
        let busy = self.job.is_some() || self.back.is_some();
        let on = self.radio.as_ref().is_some_and(|radio| radio.on);
        let Some(before) = self.adapter().map(|adapter| adapter.searched) else {
            return;
        };
        match self.search {
            Some(Search::Running(_, until)) if until <= now => {
                self.search = Some(Search::Waiting(now + PAUSE));
            }
            Some(Search::Waiting(at)) if at <= now && !busy && on => {
                self.search = Some(Search::Running(before, now + LONGEST_SEARCH));
                self.todo.push((Action::Search, 0));
            }
            _ => {}
        }
    }

    /// Returns to the network from before the attempt.
    fn think_back(&mut self, now: Instant) {
        let Some(back) = &self.back else { return };
        let Some(home) = self.home.as_ref().and_then(|home| self.profile(home)) else {
            // The network service may be restarting. It then connects by itself.
            if self.adapter().is_some() {
                self.back = None;
            }
            return;
        };
        if back.at > now {
            return;
        }
        // It is on its way already.
        let coming = self
            .active()
            .is_some_and(|(_, profile)| profile.id == home.id);
        let tries = back.tries + 1;
        if tries > RETURNS {
            self.back = None;
            return;
        }
        if !coming {
            println!("wifi: returning to the network from before");
            self.todo.push((Action::Use(home.path.clone()), 0));
        }
        self.back = Some(Return {
            at: now + RETURN_AGAIN,
            tries,
        });
    }

    fn go_back(&mut self, at: Instant) {
        self.back = self.home.is_some().then_some(Return { at, tries: 0 });
    }

    /// Removes what an attempt has left behind. It may also be from before a restart.
    fn clean_up(&mut self, now: Instant) {
        self.leaving.retain(|_, again| *again > now);
        let leftovers: Vec<Profile> = self
            .profiles()
            .filter(|profile| {
                !profile.saved
                    && is_ours(&profile.id)
                    && !self.is_attempt(profile)
                    && !self.leaving.contains_key(&profile.id)
                    && self.unsaved.as_ref() != Some(&profile.id)
                    && !self
                        .saving
                        .as_ref()
                        .is_some_and(|(entry, _)| entry.id == profile.id)
            })
            .cloned()
            .collect();
        for profile in leftovers {
            self.delete(&profile, now);
        }
    }

    /// Only ever called for profiles that this app made.
    fn delete(&mut self, profile: &Profile, now: Instant) {
        self.leaving.insert(profile.id.clone(), now + DELETE);
        self.todo.push((forget(profile), 0));
    }

    fn succeeded(&mut self, now: Instant) {
        let Some(job) = self.job.take() else { return };
        println!("wifi: joined a network");
        self.message = format!("Connected to {}.", job.name.text());
        self.end = Some(End::Joined);
        self.back = None;
        self.unsaved = None;
        self.home = Some(job.id.clone());
        if let Some(entry) = job.entry
            && let Some(profile) = self.profile(&job.id)
        {
            let path = profile.path.clone();
            self.saving = Some((entry.clone(), now + SAVE));
            self.todo.push((Action::Save { path, entry }, 0));
        }
    }

    fn failed(&mut self, trouble: Trouble, now: Instant) {
        let Some(job) = self.job.take() else { return };
        println!("wifi: {trouble:?}");
        self.message = trouble.text().into();
        if job.entry.is_none() && job.lock.needs_password() && trouble.asks_for_password() {
            self.end = Some(End::AskPassword(job.name.key()));
        }
        self.go_back(now + RETURN);
    }

    fn not_saved(&mut self, id: &str) {
        if self.saving.take_if(|(entry, _)| entry.id == id).is_some() {
            println!("wifi: the network couldn't be saved");
            self.unsaved = Some(id.to_owned());
            self.message = "Connected, but it couldn't be saved for the next start.".into();
        }
    }

    /// Removes this app's own profiles that a new one replaces.
    fn forget_older(&mut self, entry: &Entry) {
        let older: Vec<Profile> = self
            .profiles()
            .filter(|profile| {
                is_ours(&profile.id)
                    && profile.id != entry.id
                    && profile.name == entry.name
                    && profile.lock.suits(entry.lock)
            })
            .cloned()
            .collect();
        for profile in older {
            // The time only matters for trying again, and that isn't necessary here.
            self.todo.push((forget(&profile), 0));
        }
    }

    fn adapter(&self) -> Option<&Adapter> {
        self.radio.as_ref()?.adapter.as_ref()
    }

    fn profiles(&self) -> impl Iterator<Item = &Profile> {
        self.radio.iter().flat_map(|radio| &radio.profiles)
    }

    fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles().find(|profile| profile.id == id)
    }

    /// The connection that exists or is being made, with its profile.
    fn active(&self) -> Option<(&Active, &Profile)> {
        let active = self.adapter()?.active.as_ref()?;
        let mut profiles = self.profiles();
        Some((
            active,
            profiles.find(|profile| profile.path == active.profile)?,
        ))
    }

    /// The saved profile that fits this network. The one that was used last is tried first.
    fn saved(&self, group: &Group) -> Option<&Profile> {
        self.profiles()
            .filter(|profile| {
                profile.saved && profile.name == group.name && profile.lock.suits(group.lock)
            })
            .max_by_key(|profile| {
                (
                    self.home.as_ref() == Some(&profile.id),
                    is_ours(&profile.id),
                )
            })
    }

    fn group(&self, key: &str) -> Option<Group> {
        let mut groups = groups(self.adapter()?).into_iter();
        groups.find(|group| group.name.key() == key)
    }

    /// What was heard from the network since the attempt began. The list also has networks that
    /// have just gone.
    fn sign(&self) -> Sign {
        let Some(job) = &self.job else {
            return Sign::Silent;
        };
        let mut points = self
            .adapter()
            .into_iter()
            .flat_map(|adapter| &adapter.points);
        let seen =
            points.any(|point| point.name == job.name && point.seen > Some(job.since + ROUNDING));
        match job.sign {
            Sign::Silent if seen => Sign::Near,
            sign => sign,
        }
    }

    fn is_job(&self, number: u32) -> bool {
        self.job.as_ref().is_some_and(|job| job.number == number)
    }

    fn is_attempt(&self, profile: &Profile) -> bool {
        self.job.as_ref().is_some_and(|job| job.id == profile.id)
    }
}

fn forget(profile: &Profile) -> Action {
    Action::Forget {
        path: profile.path.clone(),
        id: profile.id.clone(),
    }
}

/// One entry for each name, because a large network has several senders. If they differ in their
/// protection, the best one that the player can use counts.
fn groups(adapter: &Adapter) -> Vec<Group> {
    let rank = |lock| match lock {
        Lock::Password => 5,
        Lock::Wpa3 => 4,
        Lock::Unasked => 3,
        Lock::Open => 2,
        Lock::Enterprise => 1,
        Lock::Wep => 0,
    };
    let mut groups: Vec<Group> = Vec::new();
    for point in &adapter.points {
        if point.name.is_hidden() {
            continue;
        }
        let new = Group {
            name: point.name.clone(),
            lock: point.lock,
            wpa3: point.wpa3,
            strength: point.strength,
        };
        match groups.iter_mut().find(|group| group.name == point.name) {
            None => groups.push(new),
            Some(group) => {
                let wpa3 = group.wpa3 || new.wpa3;
                if (rank(group.lock), group.strength) < (rank(new.lock), new.strength) {
                    *group = new;
                }
                group.wpa3 = wpa3;
            }
        }
    }
    groups
}

fn bars(strength: u8) -> u32 {
    match strength {
        75.. => 4,
        50.. => 3,
        25.. => 2,
        1.. => 1,
        0 => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::{Point, Refused};

    const HOME: &str = "Home";
    const NEW: &str = "New";
    const OPEN: &str = "Open";
    const WRONG_PASSWORD: u32 = 7;
    const NOT_FOUND: u32 = 53;
    const NO_ADDRESS: u32 = 5;

    /// A small network service that does what it is told, but only when the test says so.
    struct Stage {
        joiner: Joiner,
        radio: Radio,
        now: Instant,
        /// Everything that was asked for since the last look at it.
        asked: Vec<(Action, u32)>,
    }

    fn name(text: &str) -> Name {
        Name(text.into())
    }

    fn key(text: &str) -> String {
        name(text).key()
    }

    fn point(text: &str, lock: Lock, strength: u8) -> Point {
        Point {
            name: name(text),
            lock,
            wpa3: lock == Lock::Wpa3,
            strength,
            seen: None,
        }
    }

    fn profile(path: &str, id: &str, text: &str) -> Profile {
        Profile {
            path: path.into(),
            id: id.into(),
            name: name(text),
            lock: Lock::Password,
            saved: true,
        }
    }

    /// For the profile of an attempt, whose path contains its id.
    fn forget(path: &str) -> Action {
        Action::Forget {
            path: path.into(),
            id: path[1..].into(),
        }
    }

    impl Stage {
        /// Connected to a network that this app didn't save.
        fn new() -> Self {
            let mut stage = Self {
                joiner: Joiner::default(),
                radio: Radio {
                    on: true,
                    cable: false,
                    adapter: Some(Adapter {
                        path: "/adapter".into(),
                        active: None,
                        searched: 1,
                        points: vec![
                            point(HOME, Lock::Password, 70),
                            point(NEW, Lock::Password, 60),
                            point(OPEN, Lock::Open, 50),
                        ],
                    }),
                    profiles: vec![profile("/1", "from the system", HOME)],
                },
                now: Instant::now(),
                asked: Vec::new(),
            };
            stage.activate("/1", true);
            stage
        }

        fn adapter(&mut self) -> &mut Adapter {
            self.radio.adapter.as_mut().unwrap()
        }

        fn look(&mut self) {
            self.joiner.set_radio(Some(self.radio.clone()), self.now);
            self.think();
        }

        fn think(&mut self) {
            self.asked.extend(self.joiner.think(self.now));
        }

        fn activate(&mut self, path: &str, ready: bool) {
            self.adapter().active = Some(Active {
                profile: path.into(),
                ready,
                strength: 70,
            });
            self.look();
        }

        fn step(&mut self, step: Step) {
            self.joiner.step("/adapter", step, self.now);
            self.think();
        }

        fn wait(&mut self, time: Duration) {
            let end = self.now + time;
            // Only at the moments that it asked for.
            while let Some(at) = self.joiner.next(self.now).filter(|at| *at <= end) {
                self.now = at;
                self.think();
            }
            self.now = end;
        }

        fn asked(&mut self) -> Vec<Action> {
            let asked = mem::take(&mut self.asked);
            asked.into_iter().map(|(action, _)| action).collect()
        }

        /// Types a password for a network and presses Connect. Returns the profile's path.
        fn join(&mut self, text: &str) -> String {
            let password = Password("made-up".into());
            self.joiner.join(&key(text), password, self.now);
            self.think();
            let asked = self.asked();
            let [Action::Try(entry)] = &asked[..] else {
                panic!("{asked:?}");
            };
            assert_eq!(entry.name, name(text));
            // The service makes the profile and drops the old connection.
            let path = format!("/{}", entry.id);
            self.radio.profiles.push(Profile {
                saved: false,
                lock: entry.lock,
                ..profile(&path, &entry.id, text)
            });
            self.step(Step::Begun);
            self.activate(&path, false);
            path
        }

        fn fail(&mut self, reason: u32) {
            self.adapter().active = None;
            self.step(Step::Failed(reason));
            self.look();
        }

        fn remove(&mut self, path: &str) {
            self.radio.profiles.retain(|profile| profile.path != path);
            self.look();
        }

        fn row(&self, text: &str) -> Row {
            let mut rows = self.joiner.view().rows.into_iter();
            rows.find(|row| row.key == key(text)).unwrap()
        }
    }

    #[test]
    fn a_new_network_is_saved_only_after_it_has_worked() {
        let mut stage = Stage::new();
        let path = stage.join(NEW);
        let view = stage.joiner.view();
        assert!(view.busy && view.network.is_empty());
        assert_eq!(stage.row(NEW).state, "Connecting…");
        stage.step(Step::Address);
        assert_eq!(stage.asked(), []);

        stage.activate(&path, true);
        let asked = stage.asked();
        assert!(
            matches!(&asked[..], [Action::Save { path: saved, entry }]
                if *saved == path && entry.password.0 == "made-up"),
            "{asked:?}"
        );
        assert_eq!(stage.joiner.take_end(), Some(End::Joined));
        let view = stage.joiner.view();
        assert_eq!((view.busy, view.network.as_str()), (false, NEW));
        assert_eq!(view.message, "Connected to New.");
        // Until it is on the disk, it isn't a leftover.
        stage.look();
        stage.radio.profiles[1].saved = true;
        stage.look();
        stage.wait(Duration::from_secs(300));
        assert_eq!(stage.asked(), []);
        assert_eq!(stage.joiner.view().message, "Connected to New.");
        assert!(stage.row(NEW).ours && !stage.row(HOME).ours);
        assert_eq!(stage.row(HOME).tap, Tap::Connect);
    }

    #[test]
    fn a_failed_attempt_leaves_nothing_and_returns() {
        for (reason, trouble) in [
            (WRONG_PASSWORD, Trouble::WrongPassword),
            (NOT_FOUND, Trouble::NotLetIn),
            (NO_ADDRESS, Trouble::NoAddress),
            (1, Trouble::Other),
        ] {
            let mut stage = Stage::new();
            let path = stage.join(NEW);
            stage.wait(Duration::from_secs(9));
            stage.adapter().points[1].seen = Some(stage.now);
            stage.look();
            stage.fail(reason);
            let view = stage.joiner.view();
            assert_eq!((view.busy, view.message.as_str()), (false, trouble.text()));
            assert_eq!(stage.asked(), [forget(&path)]);
            // The page with the password stays open.
            assert_eq!(stage.joiner.take_end(), None);
            stage.remove(&path);
            stage.wait(RETURN);
            assert_eq!(stage.asked(), [Action::Use("/1".into())]);
            stage.activate("/1", false);
            stage.activate("/1", true);
            stage.wait(Duration::from_secs(300));
            assert_eq!(stage.asked(), []);
            assert_eq!(stage.joiner.view().network, HOME);
            assert_eq!(stage.joiner.view().message, trouble.text());
        }
    }

    #[test]
    fn a_network_that_has_gone_is_out_of_reach() {
        for still_listed in [true, false] {
            let mut stage = Stage::new();
            let start = stage.now;
            stage.join(NEW);
            stage.wait(Duration::from_secs(20));
            // The result of a search from before arrives late, and others are still there.
            stage.adapter().points[1].seen = Some(start);
            stage.adapter().points[0].seen = Some(start + Duration::from_secs(15));
            if !still_listed {
                stage.adapter().points.remove(1);
            }
            stage.look();
            stage.fail(NOT_FOUND);
            let message = stage.joiner.view().message;
            assert_eq!(message, Trouble::OutOfReach.text(), "{still_listed}");
        }
    }

    #[test]
    fn a_refusal_ends_the_attempt_early_unless_it_still_works() {
        let mut stage = Stage::new();
        let path = stage.join(NEW);
        stage.joiner.heard(Sign::WrongKey, stage.now);
        stage.wait(SECOND_CHANCE);
        let message = stage.joiner.view().message;
        assert_eq!(message, Trouble::WrongPassword.text());
        assert_eq!(stage.asked(), [forget(&path)]);

        // The same without a reason only means that with WPA3.
        for wpa3 in [true, false] {
            let mut stage = Stage::new();
            stage.adapter().points[1].wpa3 = wpa3;
            stage.look();
            stage.join(NEW);
            stage.joiner.heard(Sign::Refused, stage.now);
            stage.wait(SECOND_CHANCE);
            assert_eq!(stage.joiner.view().busy, !wpa3);
            if !wpa3 {
                stage.fail(NOT_FOUND);
            }
            let trouble = match wpa3 {
                true => Trouble::WrongPassword,
                false => Trouble::NotLetIn,
            };
            assert_eq!(stage.joiner.view().message, trouble.text());
        }

        // An open network has no password that could be wrong.
        let mut stage = Stage::new();
        stage.joiner.join_open(&key(OPEN), stage.now);
        stage.step(Step::Begun);
        stage.joiner.heard(Sign::WrongKey, stage.now);
        stage.wait(JOIN);
        assert_eq!(stage.joiner.view().message, Trouble::NoAnswer.text());

        let mut stage = Stage::new();
        let path = stage.join(NEW);
        stage.joiner.heard(Sign::WrongKey, stage.now);
        stage.wait(SECOND_CHANCE / 2);
        stage.step(Step::Address);
        stage.wait(SECOND_CHANCE);
        assert!(stage.joiner.view().busy);
        stage.activate(&path, true);
        assert_eq!(stage.joiner.view().network, NEW);

        // The old connection has nothing to do with it.
        let mut stage = Stage::new();
        let password = Password("made-up".into());
        stage.joiner.join(&key(NEW), password, stage.now);
        stage.joiner.heard(Sign::WrongKey, stage.now);
        stage.think();
        stage.wait(SECOND_CHANCE);
        assert!(stage.joiner.view().busy);
    }

    #[test]
    fn returning_is_left_to_the_service_if_it_does_so_by_itself() {
        let mut stage = Stage::new();
        let path = stage.join(NEW);
        stage.fail(WRONG_PASSWORD);
        stage.remove(&path);
        stage.asked();
        stage.activate("/1", false);
        stage.wait(RETURN + RETURN);
        stage.activate("/1", true);
        stage.wait(Duration::from_secs(300));
        assert_eq!(stage.asked(), []);
    }

    #[test]
    fn returning_is_tried_again_but_not_forever() {
        let mut stage = Stage::new();
        let path = stage.join(NEW);
        stage.fail(WRONG_PASSWORD);
        stage.remove(&path);
        stage.asked();
        stage.wait(Duration::from_secs(30));
        let home = Action::Use("/1".into());
        assert_eq!(stage.asked(), [home.clone(), home]);
        // Then the network service is free to find another one that is saved.
        stage.wait(Duration::from_secs(3600));
        assert_eq!(stage.asked(), []);
    }

    /// The old one has gone, and the network service has found another one that is saved.
    #[test]
    fn another_network_that_works_is_left_alone() {
        let mut stage = Stage::new();
        stage.radio.profiles.push(profile("/2", "another", "B"));
        stage.look();
        let path = stage.join(NEW);
        stage.fail(WRONG_PASSWORD);
        stage.remove(&path);
        stage.asked();
        stage.activate("/2", true);
        // The one from before gets its chance.
        stage.wait(RETURN);
        assert_eq!(stage.asked(), [Action::Use("/1".into())]);
        for _ in 0..10 {
            stage.activate("/2", true);
            stage.wait(RETURN_AGAIN);
        }
        assert_eq!(stage.asked(), []);
        // From now on it is the one to return to.
        let path = stage.join(NEW);
        stage.fail(WRONG_PASSWORD);
        stage.remove(&path);
        stage.asked();
        stage.wait(RETURN);
        assert_eq!(stage.asked(), [Action::Use("/2".into())]);
    }

    #[test]
    fn an_open_network_is_only_joined_after_the_question() {
        // It became open while the password was typed, or while the finger was on its way.
        let mut stage = Stage::new();
        stage.adapter().points[1].lock = Lock::Open;
        stage.look();
        let password = Password("made-up".into());
        stage.joiner.join(&key(NEW), password, stage.now);
        stage.think();
        assert_eq!(stage.asked(), []);
        let view = stage.joiner.view();
        assert_eq!(
            (view.busy, view.message.as_str()),
            (false, Trouble::OnlyOpen.text())
        );
        stage.joiner.clear_message();
        stage.joiner.connect(&key(NEW), stage.now);
        stage.think();
        assert_eq!(stage.asked(), []);
        assert_eq!(stage.joiner.view().message, Trouble::Changed.text());
        // The answer to the question.
        stage.joiner.join_open(&key(NEW), stage.now);
        stage.think();
        assert!(matches!(&stage.asked()[..], [Action::Try(_)]));

        // The other way round.
        let mut stage = Stage::new();
        stage.adapter().points[2].lock = Lock::Password;
        stage.look();
        stage.joiner.join_open(&key(OPEN), stage.now);
        stage.think();
        assert_eq!(stage.asked(), []);
        assert_eq!(stage.joiner.view().message, Trouble::Changed.text());
    }

    #[test]
    fn a_tap_on_a_network_that_has_just_gone_is_answered() {
        for press in [Joiner::connect, Joiner::join_open] {
            let mut stage = Stage::new();
            stage.adapter().points.clear();
            stage.look();
            press(&mut stage.joiner, &key(NEW), stage.now);
            stage.think();
            assert_eq!(stage.asked(), []);
            let message = stage.joiner.view().message;
            assert_eq!(message, Trouble::OutOfReach.text());
        }
    }

    #[test]
    fn cancelling_never_keeps_the_player_off_its_only_network() {
        // Nothing worked before, or only this one.
        for worked in [false, true] {
            let mut stage = Stage::new();
            if !worked {
                stage.joiner = Joiner::default();
            }
            stage.adapter().active = None;
            stage.look();
            stage.joiner.connect(&key(HOME), stage.now);
            stage.think();
            assert_eq!(stage.asked(), [Action::Use("/1".into())]);
            stage.joiner.cancel(stage.now);
            stage.think();
            // At most it asks for that network again.
            let again = [Action::Use("/1".into())];
            assert_eq!(stage.asked(), again[..usize::from(worked)], "{worked}");
            // The router was only slow.
            stage.activate("/1", true);
            assert_eq!(stage.asked(), []);
            assert_eq!(stage.joiner.view().network, HOME);
        }
    }

    #[test]
    fn two_failures_in_a_row_still_lead_back_to_the_first_network() {
        let mut stage = Stage::new();
        let first = stage.join(NEW);
        stage.fail(WRONG_PASSWORD);
        stage.remove(&first);
        stage.asked();
        // The old network isn't back yet.
        let second = stage.join(NEW);
        stage.fail(WRONG_PASSWORD);
        stage.remove(&second);
        stage.asked();
        stage.wait(RETURN);
        assert_eq!(stage.asked(), [Action::Use("/1".into())]);
    }

    #[test]
    fn a_second_tap_starts_nothing() {
        let mut stage = Stage::new();
        stage.join(NEW);
        for _ in 0..3 {
            let again = Password("made-up".into());
            stage.joiner.join(&key(NEW), again, stage.now);
            stage.joiner.connect(&key(HOME), stage.now);
            stage.joiner.forget(&key(HOME), stage.now);
        }
        stage.think();
        assert_eq!(stage.asked(), []);
        assert!(stage.joiner.view().busy);
    }

    #[test]
    fn an_attempt_without_an_end_is_given_up() {
        let mut stage = Stage::new();
        stage.join(NEW);
        stage.wait(JOIN);
        let message = stage.joiner.view().message;
        assert_eq!(message, Trouble::NoAnswer.text());

        let mut stage = Stage::new();
        stage.join(NEW);
        stage.step(Step::Address);
        stage.wait(JOIN);
        assert!(stage.joiner.view().busy);
        stage.wait(ADDRESS - JOIN);
        let message = stage.joiner.view().message;
        assert_eq!(message, Trouble::NoAddress.text());
        assert!(matches!(
            &stage.asked()[..],
            [Action::Forget { .. }, Action::Use(_), ..] | [Action::Forget { .. }]
        ));
    }

    #[test]
    fn what_happens_to_the_old_connection_says_nothing_about_the_new_one() {
        let mut stage = Stage::new();
        let password = Password("made-up".into());
        stage.joiner.join(&key(NEW), password, stage.now);
        stage.step(Step::Failed(NO_ADDRESS));
        stage.look();
        assert!(stage.joiner.view().busy);
        // Another adapter doesn't matter either.
        stage.step(Step::Begun);
        stage
            .joiner
            .step("/other", Step::Failed(NO_ADDRESS), stage.now);
        assert!(stage.joiner.view().busy);
    }

    #[test]
    fn cancelling_returns_at_once_and_late_answers_change_nothing() {
        let mut stage = Stage::new();
        let path = stage.join(NEW);
        let number = stage.joiner.job.as_ref().unwrap().number;
        stage.joiner.cancel(stage.now);
        stage.think();
        let asked = stage.asked();
        assert!(asked.contains(&forget(&path)), "{asked:?}");
        assert!(asked.contains(&Action::Use("/1".into())), "{asked:?}");
        assert!(!stage.joiner.view().busy);
        // It works after all, just now.
        stage.activate(&path, true);
        stage.step(Step::Failed(WRONG_PASSWORD));
        let action = Action::Use("/1".into());
        stage
            .joiner
            .answered(&action, number, Err(Refused), stage.now);
        let view = stage.joiner.view();
        assert_eq!((view.busy, view.message.as_str()), (false, ""));
        assert_eq!(stage.joiner.take_end(), None);
        assert_eq!(stage.joiner.home.as_deref(), Some("from the system"));
    }

    #[test]
    fn a_cancelled_attempt_is_removed_even_if_its_profile_appears_later() {
        let mut stage = Stage::new();
        let password = Password("made-up".into());
        stage.joiner.join(&key(NEW), password, stage.now);
        stage.think();
        stage.joiner.cancel(stage.now);
        stage.think();
        stage.asked();
        let id = new_id();
        let path = format!("/{id}");
        stage.radio.profiles.push(Profile {
            saved: false,
            ..profile(&path, &id, NEW)
        });
        stage.look();
        assert_eq!(stage.asked(), [forget(&path)]);
    }

    /// The app was killed in the middle of an attempt.
    #[test]
    fn what_an_earlier_run_has_left_is_removed() {
        let mut stage = Stage::new();
        stage.joiner = Joiner::default();
        let id = new_id();
        let path = format!("/{id}");
        stage.radio.profiles.push(Profile {
            saved: false,
            ..profile(&path, &id, NEW)
        });
        stage.radio.profiles.push(profile("/8", &new_id(), OPEN));
        stage.activate(&path, true);
        assert_eq!(stage.asked(), [forget(&path)]);
        // It is not a place to return to.
        assert_eq!(stage.joiner.home, None);
    }

    #[test]
    fn profiles_of_others_are_never_removed() {
        let mut stage = Stage::new();
        // Even if it looks like a leftover.
        stage.radio.profiles.push(Profile {
            saved: false,
            ..profile("/2", "from somebody else", NEW)
        });
        stage.look();
        for text in [HOME, NEW] {
            stage.joiner.forget(&key(text), stage.now);
        }
        stage.wait(Duration::from_secs(300));
        assert_eq!(stage.asked(), []);

        // A new password for the network that came with the device doesn't replace it.
        let path = stage.join(HOME);
        stage.activate(&path, true);
        stage.asked();
        for profile in &mut stage.radio.profiles {
            profile.saved = true;
        }
        stage.look();
        stage.wait(Duration::from_secs(300));
        assert_eq!(stage.asked(), []);
    }

    #[test]
    fn a_new_password_replaces_the_one_that_this_app_saved() {
        let mut stage = Stage::new();
        let old = new_id();
        let old_path = format!("/{old}");
        stage.radio.profiles.push(profile(&old_path, &old, NEW));
        stage.look();
        let row = stage.row(NEW);
        assert_eq!((row.state.as_str(), row.tap), ("Saved", Tap::Connect));
        stage.joiner.connect(&key(NEW), stage.now);
        stage.think();
        assert_eq!(stage.asked(), [Action::Use(old_path.clone())]);
        stage.step(Step::Begun);
        stage.fail(WRONG_PASSWORD);
        // The page for typing the new one opens. The old one stays until then.
        assert_eq!(stage.joiner.take_end(), Some(End::AskPassword(key(NEW))));
        assert_eq!(stage.asked(), []);

        let path = stage.join(NEW);
        stage.activate(&path, true);
        assert!(matches!(&stage.asked()[..], [Action::Save { .. }]));
        stage.radio.profiles[2].saved = true;
        stage.look();
        assert_eq!(stage.asked(), [forget(&old_path)]);
    }

    #[test]
    fn a_network_that_this_app_saved_can_be_forgotten() {
        let mut stage = Stage::new();
        let id = new_id();
        let path = format!("/{id}");
        stage.radio.profiles.push(profile(&path, &id, "Far"));
        stage.look();
        let row = stage.row("Far");
        assert!(row.ours && row.tap == Tap::Nothing);
        stage.joiner.forget(&key("Far"), stage.now);
        stage.think();
        assert_eq!(stage.asked(), [forget(&path)]);
        assert_eq!(stage.joiner.view().message, "Far was forgotten.");
    }

    #[test]
    fn a_network_that_cannot_be_saved_is_used_until_the_next_start() {
        let mut stage = Stage::new();
        let path = stage.join(NEW);
        stage.activate(&path, true);
        let save = stage.asked().remove(0);
        stage.joiner.answered(&save, 0, Err(Refused), stage.now);
        stage.wait(Duration::from_secs(300));
        stage.look();
        assert_eq!(stage.asked(), []);
        let view = stage.joiner.view();
        assert_eq!(view.network, NEW);
        assert!(view.message.contains("couldn't be saved"));
    }

    #[test]
    fn a_restart_of_the_service_ends_the_attempt_and_not_more() {
        let mut stage = Stage::new();
        let path = stage.join(NEW);
        stage.joiner.set_radio(None, stage.now);
        stage.think();
        let view = stage.joiner.view();
        assert!(!view.busy && !view.available);
        stage.wait(Duration::from_secs(5));
        assert_eq!(stage.asked(), []);
        // It is back, with other paths, and still knows the profile.
        stage.adapter().active = None;
        stage.radio.profiles[0].path = "/7".into();
        stage.look();
        assert_eq!(stage.asked(), [forget(&path), Action::Use("/7".into())]);
    }

    #[test]
    fn a_refused_request_is_a_failure() {
        let mut stage = Stage::new();
        stage.joiner.join_open(&key(OPEN), stage.now);
        stage.think();
        let (action, number) = stage.asked.remove(0);
        assert!(matches!(&action, Action::Try(entry) if entry.lock == Lock::Open));
        stage
            .joiner
            .answered(&action, number, Err(Refused), stage.now);
        let view = stage.joiner.view();
        assert_eq!(
            (view.busy, view.message.as_str()),
            (false, Trouble::Other.text())
        );
    }

    #[test]
    fn the_list_has_each_name_once_with_the_strongest_first() {
        let mut stage = Stage::new();
        stage.adapter().searched += 1;
        stage.adapter().points = vec![
            point("Weak", Lock::Password, 20),
            point("", Lock::Password, 99),
            point("\0\0", Lock::Password, 99),
            point("Twins", Lock::Password, 40),
            point("Twins", Lock::Password, 80),
            point("Twins", Lock::Wpa3, 90),
            // Pretends to be the same, without protection.
            point("Twins", Lock::Open, 95),
            point("Office", Lock::Enterprise, 85),
            point("Old", Lock::Wep, 84),
            point("Office", Lock::Enterprise, 30),
            point(HOME, Lock::Password, 10),
        ];
        stage.look();
        let rows = stage.joiner.view().rows;
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, [HOME, "Office", "Old", "Twins", "Weak"]);
        assert!(rows[0].connected && rows[0].tap == Tap::Nothing && !rows[0].ours);
        for row in &rows[1..3] {
            assert_eq!(row.tap, Tap::Nothing);
            assert!(row.state.contains("can't join"), "{}", row.state);
        }
        assert_eq!((rows[3].tap, rows[3].bars), (Tap::Password, 4));
        assert_eq!(rows[4].bars, 1);
        // An impostor can't get at a saved network either.
        stage.adapter().points = vec![point(HOME, Lock::Open, 90)];
        stage.adapter().active = None;
        stage.look();
        assert_eq!(stage.row(HOME).tap, Tap::Confirm);
    }

    #[test]
    fn rows_only_change_places_after_a_search() {
        let mut stage = Stage::new();
        let names = |stage: &Stage| {
            let rows = stage.joiner.view().rows.into_iter();
            rows.map(|row| row.name).collect::<Vec<String>>()
        };
        assert_eq!(names(&stage), [HOME, NEW, OPEN]);
        stage.adapter().points[2].strength = 99;
        stage
            .adapter()
            .points
            .push(point("Later", Lock::Password, 98));
        stage.look();
        assert_eq!(names(&stage), [HOME, NEW, OPEN, "Later"]);
        stage.adapter().searched += 1;
        stage.look();
        assert_eq!(names(&stage), [HOME, OPEN, "Later", NEW]);
    }

    #[test]
    fn it_searches_only_while_the_list_is_open() {
        let mut stage = Stage::new();
        stage.wait(Duration::from_secs(600));
        assert_eq!(stage.asked(), []);

        stage.joiner.open_page(true, stage.now);
        stage.think();
        assert_eq!(stage.asked(), [Action::Search]);
        assert!(stage.joiner.view().searching);
        // Pressing the button meanwhile changes nothing.
        stage.joiner.search(stage.now);
        stage.think();
        assert_eq!(stage.asked(), []);
        stage.adapter().searched += 1;
        stage.look();
        assert!(!stage.joiner.view().searching);
        stage.wait(PAUSE);
        assert_eq!(stage.asked(), [Action::Search]);
        // This one never ends, and the next one is refused.
        stage.wait(LONGEST_SEARCH + PAUSE);
        assert_eq!(stage.asked(), [Action::Search]);
        stage
            .joiner
            .answered(&Action::Search, 0, Err(Refused), stage.now);
        assert!(!stage.joiner.view().searching);
        stage.wait(PAUSE / 2 - Duration::from_secs(1));
        assert_eq!(stage.asked(), []);

        // Not during an attempt.
        stage.join(NEW);
        stage.wait(Duration::from_secs(30));
        assert_eq!(stage.asked(), []);
        stage.joiner.cancel(stage.now);
        stage.joiner.open_page(false, stage.now);
        stage.wait(Duration::from_secs(600));
        assert!(!stage.asked().contains(&Action::Search));
    }

    #[test]
    fn nothing_works_without_wifi_and_nothing_breaks() {
        let mut joiner = Joiner::default();
        let now = Instant::now();
        for radio in [None, Some(Radio::default())] {
            joiner.set_radio(radio, now);
            joiner.open_page(true, now);
            joiner.search(now);
            joiner.join(&key(NEW), Password::default(), now);
            joiner.connect(&key(NEW), now);
            joiner.forget(&key(NEW), now);
            joiner.cancel(now);
            assert_eq!(joiner.think(now), []);
            assert!(joiner.next(now).is_none());
            let view = joiner.view();
            assert!(!view.available && !view.busy && view.rows.is_empty());
        }
    }

    #[test]
    fn a_cable_is_shown() {
        let mut stage = Stage::new();
        stage.radio.cable = true;
        stage.adapter().active = None;
        stage.look();
        let view = stage.joiner.view();
        assert!(view.cable && view.network.is_empty() && view.bars == 0);
    }
}
