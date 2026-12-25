//! Decides where the music goes, and when to look for a Bluetooth speaker.
//!
//! It knows nothing about D-Bus or the audio system. It is told what there is and what somebody
//! pressed, and says what should happen.

use std::{
    collections::HashMap,
    mem,
    time::{Duration, Instant},
};

use crate::{
    bluetooth::{Action, Answer, Device, Guests, Radio, Trouble, VISIBLE_SECONDS},
    library::Change,
    volume::Kind,
};

/// A speaker that is just switching on usually connects by itself, and so does one that comes
/// back after a dropout.
const PATIENCE: Duration = Duration::from_secs(4);
/// The pause after each failed attempt to reach the speaker. An attempt takes about 5 seconds,
/// so a speaker that is switched on again is found within 30.
const RETRY: [u64; 4] = [5, 10, 15, 20];
/// Pairing asks for more time than connecting, but nobody watches a screen for longer.
const LONGEST_JOB: Duration = Duration::from_secs(45);
/// A connected speaker needs a moment until the audio system offers it.
const APPEAR: Duration = Duration::from_secs(8);
/// Searching disturbs music that goes over Bluetooth, and can even interrupt the connection.
const SEARCH: Duration = Duration::from_secs(30);
/// The Bluetooth service switches itself on after a start.
const SERVICE_START: Duration = Duration::from_secs(15);
/// How long the audio system may take to change its output.
const SWITCH: Duration = Duration::from_secs(2);
/// While it starts, the audio system may use the screen until it has found the rest.
const SCREEN: Duration = Duration::from_secs(5);
/// Names come from strangers' devices, so they can be anything.
const LONGEST_NAME: usize = 60;
/// More new devices than this near the player help nobody.
const MOST_NEW: usize = 30;

/// What is remembered. `None` until somebody has chosen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub output: Option<Kind>,
    /// The address of the speaker that was last used on purpose.
    pub speaker: Option<String>,
    pub bluetooth: Option<bool>,
    /// The disk couldn't be read, so `None` doesn't mean that nobody has chosen.
    pub unreadable: bool,
}

/// An output of the audio system.
#[derive(Clone, Debug, PartialEq)]
pub struct Sink {
    pub name: String,
    pub plug: Plug,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Plug {
    /// A Bluetooth speaker with this address.
    Speaker(String),
    /// The headphone jack of the board.
    Jack,
    /// Another wired output, such as a USB sound card.
    Wired,
    /// The screen's own sound, over HDMI, is far too quiet. Others only pretend to be outputs.
    Unfit,
}

/// Recognizes an output by what the audio system says about it. Names are of no use, because
/// they differ from one device to the next.
#[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
pub fn plug(property: impl Fn(&str) -> Option<String>) -> Plug {
    let get = |name| property(name).unwrap_or_default();
    let api = get("device.api");
    if api.starts_with("bluez") {
        return Plug::Speaker(get("api.bluez5.address"));
    }
    if api != "alsa" {
        return Plug::Unfit;
    }
    let about = [
        "api.alsa.path",
        "alsa.card_name",
        "alsa.id",
        "device.profile.name",
    ]
    .map(get)
    .join(" ")
    .to_lowercase();
    if about.contains("hdmi") || about.contains("displayport") {
        Plug::Unfit
    } else if about.contains("headphones") {
        Plug::Jack
    } else {
        Plug::Wired
    }
}

/// The output that should be in use. `None` means that the current one is as good as it gets.
fn best<'a>(saved: &Saved, sinks: &'a [Sink], current: Option<&'a Sink>) -> Option<&'a Sink> {
    let find = |wanted: &dyn Fn(&Plug) -> bool| sinks.iter().find(|sink| wanted(&sink.plug));
    let current = current.filter(|sink| sink.plug != Plug::Unfit);
    let is_speaker = |plug: &Plug| matches!(plug, Plug::Speaker(_));
    let speaker = || {
        find(&|plug| matches!(plug, Plug::Speaker(address) if Some(address) == saved.speaker.as_ref()))
            .or(current.filter(|sink| is_speaker(&sink.plug)))
            .or_else(|| find(&is_speaker))
    };
    let wired = || find(&|plug| *plug == Plug::Jack).or_else(|| find(&|plug| *plug == Plug::Wired));
    match saved.output {
        Some(Kind::Wired) => wired().or_else(speaker),
        Some(Kind::Bluetooth) => speaker().or(current).or_else(wired),
        // Whatever the system prefers, as before there was a choice.
        None => current.or_else(speaker).or_else(wired),
    }
}

/// Something to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Do {
    UseOutput {
        sink: Sink,
        /// Whether it is in use already, or was asked for before without success.
        again: bool,
    },
    /// The number belongs to the attempt that this is a part of.
    Bluetooth(Action, u32),
    Save(Change),
}

/// What the screen shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub bluetooth_chosen: bool,
    /// Whether music goes to a Bluetooth speaker now.
    pub speaker_in_use: bool,
    /// Bluetooth was chosen, but there is no speaker.
    pub missing: bool,
    /// The speaker in use, or the one that is wanted.
    pub speaker: String,
    pub has_bluetooth: bool,
    pub bluetooth_on: bool,
    pub searching: bool,
    /// For how many more minutes others can find the player.
    pub visible: Option<u32>,
    pub message: String,
    pub speakers: Vec<Row>,
    /// Somebody is waiting for an answer.
    pub busy: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub path: String,
    pub name: String,
    pub state: String,
    pub connected: bool,
    pub busy: bool,
}

/// An attempt to reach a speaker. There is never more than one.
#[derive(Debug)]
struct Job {
    number: u32,
    path: String,
    pairing: bool,
    /// Whether it had been paired before this attempt.
    known: bool,
    /// Whether somebody waits for it, or it only tries again by itself.
    by_hand: bool,
    /// Whether somebody pressed Connect for it.
    pressed: bool,
    until: Instant,
}

#[derive(Debug, Default)]
pub struct Chooser {
    saved: Saved,
    /// Nothing may change before it is known what was chosen last time.
    ready: bool,
    todo: Vec<Do>,

    sinks: Vec<Sink>,
    current: Option<usize>,
    /// The output that was asked for last, and when to ask again if nothing happened.
    asked: Option<(String, Instant)>,
    /// Somebody chose an output, and the audio system hasn't been told yet.
    pressed: bool,
    /// Since when the system uses the screen although nobody chose anything, and whether that
    /// was corrected.
    screen_since: Option<Instant>,
    left_screen: bool,
    missing_since: Option<Instant>,

    radio: Option<Radio>,
    radio_since: Option<Instant>,
    /// Where the switch was put, and whether an answer is still to come.
    power: Option<bool>,
    power_sent: Option<bool>,

    job: Option<Job>,
    jobs: u32,
    /// A speaker that is being disconnected, but not for longer than this.
    leaving: Option<(String, Instant)>,
    /// Somebody pressed Disconnect, so the speaker must not come back by itself.
    held: bool,
    failures: usize,
    retry_at: Option<Instant>,

    /// Found speakers stay on the page after the search.
    searched: bool,
    search_until: Option<Instant>,
    visible_until: Option<Instant>,
    /// In the order in which they were found, so that nothing moves under a finger.
    found: Vec<String>,
    troubles: HashMap<String, Trouble>,
    message: &'static str,
}

impl Chooser {
    /// Starts with what was chosen last time. This can come again later, when the disk works.
    pub fn start_with(&mut self, saved: Saved) {
        // What was chosen meanwhile is newer.
        let now = &mut self.saved;
        now.output = now.output.or(saved.output);
        now.speaker = now.speaker.take().or(saved.speaker);
        now.bluetooth = now.bluetooth.or(saved.bluetooth);
        now.unreadable = saved.unreadable;
        self.ready = true;
    }

    /// `current` is the name of the one in use.
    pub fn set_outputs(&mut self, sinks: Vec<Sink>, current: Option<&str>) {
        let had_speaker = self.has_speaker();
        self.current = sinks
            .iter()
            .position(|sink| Some(sink.name.as_str()) == current);
        self.sinks = sinks;
        if self.has_speaker() && !had_speaker && self.leaving.is_none() {
            // It may have been switched off and on again by hand. That is a choice too. But a
            // speaker can also turn up here just after Disconnect was pressed.
            self.held = false;
            self.failures = 0;
        }
    }

    /// `None` while there is no Bluetooth.
    pub fn set_radio(&mut self, radio: Option<Radio>, now: Instant) {
        let Some(radio) = radio else {
            self.radio = None;
            self.power_sent = None;
            self.stop_everything();
            return;
        };
        let before = self.radio.replace(radio);
        if before.is_none() {
            self.radio_since = Some(now);
            self.failures = 0;
            self.retry_at = None;
        }
        // What a device can do is often known only a moment after it was paired.
        let known = |path: &str| {
            let devices = before.iter().flat_map(|radio| &radio.devices);
            devices
                .into_iter()
                .any(|device| device.path == path && device.paired && device.can_play)
        };
        let mut guest = None;
        let devices = self.radio.iter().flat_map(|radio| &radio.devices);
        self.found
            .retain(|path| devices.clone().any(|device| device.path == *path));
        for device in devices {
            if !self.found.contains(&device.path) {
                self.found.push(device.path.clone());
            }
            let paired = device.paired && !device.trusted && device.can_play;
            if paired && before.is_some() && !known(&device.path) {
                guest = Some(device.path.clone());
            }
        }
        // Paired from the speaker's side, while the player was visible.
        if let Some(path) = guest
            && self.visible_until.is_some()
            && !self.is_busy()
        {
            self.reach(&path, false, now);
            // It often connects by itself at the same moment, and then the player's own attempt
            // fails. It is still the speaker that somebody wants.
            if self.has_job(&path) {
                self.remember(&path);
            }
        }
    }

    pub fn choose(&mut self, output: Kind, now: Instant) {
        // The audio system may use the right output, but remember another one.
        self.pressed = true;
        if output == Kind::Bluetooth && self.saved.output == Some(output) {
            // This only opens the page. After Disconnect the speaker stays away.
            return;
        }
        self.set_output(output);
        self.failures = 0;
        if output == Kind::Bluetooth {
            self.held = false;
            self.retry_at = Some(now);
        } else {
            // No speaker may bring the music back by itself.
            self.give_up(|_| true);
            if self.visible_until.is_some() {
                self.show_player(false, now);
            }
        }
    }

    pub fn switch(&mut self, on: bool) {
        self.saved.bluetooth = Some(on);
        self.save(Change::Bluetooth(on));
        self.power = Some(on);
        self.message = "";
        if on {
            self.held = false;
            self.failures = 0;
        } else {
            self.stop_everything();
        }
    }

    pub fn search(&mut self, on: bool, now: Instant) {
        if !on {
            self.stop_search();
        } else if self.on() && self.search_until.is_none() && !self.is_busy() {
            self.give_up(|job| !job.by_hand);
            self.message = "";
            self.troubles.clear();
            self.searched = true;
            self.search_until = Some(now + SEARCH);
            self.bluetooth(Action::Search(true));
        }
    }

    pub fn show_player(&mut self, on: bool, now: Instant) {
        if on && !self.on() {
            return;
        }
        let limit = Duration::from_secs(VISIBLE_SECONDS.into());
        self.visible_until = on.then(|| now + limit);
        self.message = "";
        self.bluetooth(Action::Visible(on));
    }

    /// Somebody pressed Connect.
    pub fn connect(&mut self, path: &str, now: Instant) {
        self.reach(path, true, now);
    }

    /// Connects a speaker that somebody waits for, and pairs it first if necessary.
    fn reach(&mut self, path: &str, pressed: bool, now: Instant) {
        let Some(device) = self.device(path).filter(|_| self.on()).cloned() else {
            return;
        };
        self.held = false;
        self.failures = 0;
        self.message = "";
        self.set_output(Kind::Bluetooth);
        self.stop_search();
        self.troubles.remove(path);
        if !self.has_job(path) {
            self.give_up(|_| true);
            self.begin(&device, true, now);
        }
        if let Some(job) = &mut self.job {
            job.by_hand = true;
            job.pressed |= pressed;
        }
    }

    /// Somebody pressed Disconnect.
    pub fn disconnect(&mut self, path: &str, now: Instant) {
        let Some(address) = self.device(path).map(|device| device.address.clone()) else {
            return;
        };
        let other = self.sinks.iter().find_map(|sink| match &sink.plug {
            Plug::Speaker(other) if *other != address => Some(other.clone()),
            _ => None,
        });
        match other {
            None => self.held = true,
            // The music moves to the other one, which has to come back after a dropout.
            Some(other) if self.saved.speaker.as_ref() == Some(&address) => {
                self.saved.speaker = Some(other.clone());
                self.save(Change::Speaker(other));
            }
            Some(_) => {}
        }
        if self
            .leaving
            .as_ref()
            .is_some_and(|(leaving, _)| leaving == path)
        {
            return;
        }
        self.troubles.remove(path);
        if !self.give_up(|job| job.path == path) {
            self.bluetooth(Action::Disconnect(path.to_owned()));
        }
        self.leaving = Some((path.to_owned(), now + Duration::from_secs(10)));
    }

    /// Nobody looks at the Bluetooth page any more.
    pub fn leave_page(&mut self) {
        self.stop_search();
        self.searched = false;
        self.troubles.clear();
        self.message = "";
    }

    /// The Bluetooth service has answered. `number` is the attempt that `action` was for.
    pub fn answered(&mut self, action: &Action, number: u32, answer: Answer, now: Instant) {
        match (action, answer) {
            (Action::Power(on), answer) => {
                self.power_sent = None;
                if let Some(radio) = &mut self.radio
                    && answer.is_ok()
                {
                    radio.on = *on;
                } else if self.power == Some(*on) {
                    self.power = None;
                    self.radio_since = None;
                    self.message = "Bluetooth didn't switch. Try again.";
                }
            }
            (Action::Search(true), Err(_)) if self.search_until.take().is_some() => {
                self.message = "Searching didn't work. Try again.";
            }
            (Action::Visible(true), Err(_)) if self.visible_until.take().is_some() => {
                self.message = "That didn't work. Try again.";
            }
            (Action::Disconnect(path), answer) => {
                self.leaving.take_if(|(leaving, _)| leaving == path);
                if answer.is_ok() {
                    self.set_connected(path, false);
                }
            }
            (Action::Pair(path), answer) if self.is_job(number) => match answer {
                Ok(()) => {
                    if let Some(job) = &mut self.job {
                        job.pairing = false;
                    }
                    self.trust_and_connect(path, number, true);
                }
                // There was nothing to forget yet.
                Err(Trouble::Forgotten) => self.failed(Trouble::NotPaired, now),
                Err(trouble) => self.failed(trouble, now),
            },
            (Action::Connect(path), answer) if self.is_job(number) => match answer {
                Ok(()) => self.connected(path, now),
                Err(Trouble::Forgotten) => self.forgotten(path, now),
                Err(trouble) => self.failed(trouble, now),
            },
            _ => {}
        }
    }

    /// What has to be done now, after anything changed or when `next` says so.
    pub fn think(&mut self, now: Instant) -> Vec<Do> {
        if !self.ready {
            return Vec::new();
        }
        self.adopt();
        self.end_what_is_over(now);
        self.think_power(now);
        self.think_speaker(now);
        self.think_output(now);
        mem::take(&mut self.todo)
    }

    /// When to think again even if nothing changes.
    pub fn next(&self, now: Instant) -> Option<Instant> {
        let minute = self.visible_until.map(|until| {
            let more = minutes(until, now).saturating_sub(1);
            until - Duration::from_secs(60) * more
        });
        [
            self.asked.as_ref().map(|(_, again)| *again),
            self.missing_since.map(|since| since + PATIENCE),
            self.screen_since.map(|since| since + SCREEN),
            self.job.as_ref().map(|job| job.until),
            self.leaving.as_ref().map(|(_, until)| *until),
            self.retry_at,
            self.search_until,
            self.visible_until,
            minute,
        ]
        .into_iter()
        .flatten()
        // Whatever is over was dealt with, or can't be helped.
        .filter(|at| *at > now)
        .min()
    }

    /// Who may pair or connect now.
    pub fn guests(&self) -> Guests {
        let job = self.job.as_ref().filter(|job| job.by_hand);
        Guests {
            until: self.visible_until,
            speaker: job.map(|job| job.path.clone()),
        }
    }

    pub fn view(&self, now: Instant) -> View {
        let in_use = self.current.map(|at| &self.sinks[at].plug);
        let speaker_in_use = matches!(in_use, Some(Plug::Speaker(_)));
        let chosen = self.saved.output.unwrap_or(match speaker_in_use {
            true => Kind::Bluetooth,
            false => Kind::Wired,
        });
        let address = match in_use {
            Some(Plug::Speaker(address)) => Some(address),
            _ => self.saved.speaker.as_ref(),
        };
        let speaker = self
            .devices()
            .find(|device| Some(&device.address) == address)
            .map(name)
            .unwrap_or_default();
        View {
            bluetooth_chosen: chosen == Kind::Bluetooth,
            speaker_in_use,
            // Not worth a word while the speaker may still be coming.
            missing: self
                .missing_since
                .is_some_and(|since| self.held || !self.on() || now >= since + PATIENCE),
            speaker,
            has_bluetooth: self.radio.is_some(),
            bluetooth_on: self.power.unwrap_or(self.on()),
            searching: self.search_until.is_some(),
            visible: self.visible_until.map(|until| minutes(until, now)),
            message: self.message.to_owned(),
            speakers: self.rows(),
            busy: self.is_busy() || self.search_until.is_some(),
        }
    }

    fn rows(&self) -> Vec<Row> {
        let mut devices: Vec<&Device> = self
            .devices()
            .filter(|device| {
                let nearby = self.searched && device.name.is_some();
                device.can_play && (device.paired || nearby || self.has_job(&device.path))
            })
            .collect();
        devices.sort_by_key(|device| {
            let found = self.found.iter().position(|path| *path == device.path);
            (!device.paired, found)
        });
        let paired = devices.iter().filter(|device| device.paired).count();
        devices.truncate(paired + MOST_NEW);
        devices
            .into_iter()
            .map(|device| {
                let leaving = self
                    .leaving
                    .as_ref()
                    .is_some_and(|(path, _)| *path == device.path);
                let job = self
                    .job
                    .as_ref()
                    .filter(|job| job.path == device.path && job.by_hand);
                let state = if leaving {
                    "Disconnecting…"
                } else if job.is_some_and(|job| job.pairing) {
                    "Pairing…"
                } else if job.is_some() {
                    "Connecting…"
                } else if device.connected && device.paired {
                    "Connected"
                } else if let Some(trouble) = self.troubles.get(&device.path) {
                    trouble.text()
                } else if !device.paired {
                    "New"
                } else if !self.is_busy() && self.wanted() == Some(device) {
                    "Not connected. Still trying…"
                } else {
                    "Not connected"
                };
                Row {
                    path: device.path.clone(),
                    name: name(device),
                    state: state.to_owned(),
                    connected: device.connected && device.paired,
                    busy: leaving || job.is_some(),
                }
            })
            .collect()
    }

    /// Before anybody has chosen, a speaker that the system uses counts as chosen. From then on
    /// it is looked for when it goes missing.
    fn adopt(&mut self) {
        let Some(at) = self.current else { return };
        if let Plug::Speaker(address) = &self.sinks[at].plug
            && self.saved.output != Some(Kind::Wired)
            && !self.saved.unreadable
        {
            if self.saved.speaker.is_none() {
                self.saved.speaker = Some(address.clone());
                self.todo.push(Do::Save(Change::Speaker(address.clone())));
            }
            self.set_output(Kind::Bluetooth);
        }
    }

    fn end_what_is_over(&mut self, now: Instant) {
        let over = |until: Instant| until <= now;
        if self.search_until.is_some_and(over) {
            self.stop_search();
            let mut devices = self.devices();
            if !devices.any(|device| !device.paired && device.can_play && device.name.is_some()) {
                drop(devices);
                self.message = "No new speaker found. Is it in pairing mode?";
            }
        }
        if self.visible_until.is_some_and(over) {
            self.show_player(false, now);
        }
        self.leaving.take_if(|(_, until)| over(*until));
        if self.job.as_ref().is_some_and(|job| over(job.until)) {
            let job = self.job.take();
            if let Some(job) = &job {
                self.cancel(job);
            }
            self.job = job;
            self.failed(Trouble::NoAnswer, now);
        }
    }

    /// Switches Bluetooth on or off if somebody asked for it, or if a restart undid that.
    fn think_power(&mut self, now: Instant) {
        let Some(radio) = &self.radio else { return };
        let starting = self
            .radio_since
            .is_some_and(|since| now < since + SERVICE_START);
        if self.power.is_none() && starting {
            self.power = self.saved.bluetooth;
        }
        if self.power_sent.is_some() {
            return;
        }
        match self.power {
            Some(on) if on != radio.on => {
                self.power_sent = Some(on);
                self.bluetooth(Action::Power(on));
            }
            _ => self.power = None,
        }
    }

    /// Looks for the speaker if it should be there and isn't.
    fn think_speaker(&mut self, now: Instant) {
        let absent = self.saved.output == Some(Kind::Bluetooth) && !self.has_speaker();
        if absent {
            self.missing_since.get_or_insert(now);
        } else {
            self.missing_since = None;
        }
        if self.job.is_some() {
            return;
        }
        let Some(speaker) = self.wanted().cloned() else {
            self.retry_at = None;
            return;
        };
        if now < *self.retry_at.get_or_insert(now + PATIENCE) {
            return;
        }
        if speaker.connected && self.failures % 3 == 2 {
            // Connected, but still without sound. Starting over may help.
            self.failures += 1;
            self.bluetooth(Action::Disconnect(speaker.path));
            self.retry_at = Some(now + PATIENCE);
        } else {
            self.begin(&speaker, false, now);
        }
    }

    /// The speaker that should be connected now, but isn't.
    fn wanted(&self) -> Option<&Device> {
        let wait = self.saved.output != Some(Kind::Bluetooth)
            || self.held
            || !self.on()
            || self.has_speaker()
            || self.search_until.is_some();
        if wait {
            return None;
        }
        let mut speakers: Vec<&Device> = self
            .devices()
            .filter(|device| device.paired && device.can_play)
            .collect();
        speakers.sort_by_key(|device| &device.path);
        let last = speakers
            .iter()
            .find(|device| Some(&device.address) == self.saved.speaker.as_ref());
        last.or_else(|| speakers.get(self.failures % speakers.len().max(1)))
            .copied()
    }

    fn think_output(&mut self, now: Instant) {
        let current = self.current.map(|at| &self.sinks[at]);
        let mut saved = self.saved.clone();
        if self.left_screen {
            // The system no longer moves to a speaker by itself, because it was told to use
            // something else.
            saved.output.get_or_insert(Kind::Bluetooth);
        }
        let Some(best) = best(&saved, &self.sinks, current) else {
            self.asked = None;
            self.screen_since = None;
            return;
        };
        let speaker = matches!(best.plug, Plug::Speaker(_));
        // What only stands in for the chosen output shouldn't be remembered as the choice.
        let chosen = saved.output
            == Some(if speaker {
                Kind::Bluetooth
            } else {
                Kind::Wired
            });
        if Some(best) == current {
            self.asked = None;
            self.screen_since = None;
            if chosen && mem::take(&mut self.pressed) {
                let sink = best.clone();
                self.todo.push(Do::UseOutput { sink, again: true });
            }
            return;
        }
        if saved.output.is_none() && !speaker {
            if now < *self.screen_since.get_or_insert(now) + SCREEN {
                return;
            }
            self.left_screen = true;
        }
        let asked = self.asked.as_ref().filter(|(name, _)| *name == best.name);
        if asked.is_some_and(|(_, again)| now < *again) {
            return;
        }
        let again = asked.is_some();
        let sink = best.clone();
        if chosen {
            self.pressed = false;
        }
        self.asked = Some((sink.name.clone(), now + SWITCH));
        self.todo.push(Do::UseOutput { sink, again });
    }

    fn begin(&mut self, device: &Device, by_hand: bool, now: Instant) {
        self.jobs += 1;
        let number = self.jobs;
        self.job = Some(Job {
            number,
            path: device.path.clone(),
            pairing: !device.paired,
            known: device.paired,
            by_hand,
            pressed: false,
            until: now + LONGEST_JOB,
        });
        if device.paired {
            self.trust_and_connect(&device.path, number, by_hand && !device.trusted);
        } else {
            let pair = Action::Pair(device.path.clone());
            self.todo.push(Do::Bluetooth(pair, number));
        }
    }

    fn trust_and_connect(&mut self, path: &str, number: u32, trust: bool) {
        if trust {
            self.bluetooth(Action::Trust(path.to_owned()));
        }
        let connect = Action::Connect(path.to_owned());
        self.todo.push(Do::Bluetooth(connect, number));
    }

    fn connected(&mut self, path: &str, now: Instant) {
        self.set_connected(path, true);
        let by_hand = self.job.take().is_some_and(|job| job.by_hand);
        self.retry_at = Some(now + APPEAR);
        self.failures += 1;
        if !by_hand {
            return;
        }
        if self.visible_until.is_some() {
            self.show_player(false, now);
        }
        // Only one speaker plays, so the others are free for something else.
        let others: Vec<String> = self
            .devices()
            .filter(|device| device.path != path && device.connected && device.can_play)
            .map(|device| device.path.clone())
            .collect();
        for other in others {
            self.bluetooth(Action::Disconnect(other));
        }
        self.remember(path);
    }

    /// This is the speaker to look for from now on.
    fn remember(&mut self, path: &str) {
        if let Some(address) = self.device(path).map(|device| device.address.clone())
            && self.saved.speaker.as_ref() != Some(&address)
        {
            self.saved.speaker = Some(address.clone());
            self.save(Change::Speaker(address));
        }
    }

    /// An answer is known a moment before the next look at the devices.
    fn set_connected(&mut self, path: &str, connected: bool) {
        let devices = self.radio.iter_mut().flat_map(|radio| &mut radio.devices);
        devices
            .filter(|device| device.path == path)
            .for_each(|device| device.connected = connected);
    }

    fn failed(&mut self, trouble: Trouble, now: Instant) {
        let Some(job) = self.job.take() else { return };
        if job.by_hand {
            self.troubles.insert(job.path, trouble);
        }
        let pause = RETRY[self.failures.min(RETRY.len() - 1)];
        self.failures += 1;
        self.retry_at = Some(now + Duration::from_secs(pause));
    }

    /// The speaker has lost its half of the pairing, so the other half is of no use either.
    /// A pairing can't be brought back from here, so somebody has to be there to do it again.
    fn forgotten(&mut self, path: &str, now: Instant) {
        let job = self.job.as_ref();
        if !job.is_some_and(|job| job.pressed && job.known) {
            self.failed(Trouble::NotPaired, now);
            return;
        }
        self.failed(Trouble::Forgotten, now);
        self.bluetooth(Action::Forget(path.to_owned()));
        self.search(true, now);
        self.message = Trouble::Forgotten.text();
    }

    /// Ends the current attempt if it is one of these, and says whether it was.
    fn give_up(&mut self, which: impl Fn(&Job) -> bool) -> bool {
        let job = self.job.take_if(|job| which(job));
        if let Some(job) = &job {
            self.cancel(job);
        }
        job.is_some()
    }

    fn cancel(&mut self, job: &Job) {
        if job.pairing {
            self.bluetooth(Action::CancelPairing(job.path.clone()));
        }
        // This also ends an attempt to connect.
        self.bluetooth(Action::Disconnect(job.path.clone()));
    }

    fn stop_search(&mut self) {
        if self.search_until.take().is_some() {
            self.bluetooth(Action::Search(false));
        }
    }

    /// Bluetooth is off or gone, and everything it did has ended with it.
    fn stop_everything(&mut self) {
        self.job = None;
        self.leaving = None;
        self.search_until = None;
        self.visible_until = None;
        self.searched = false;
        self.troubles.clear();
    }

    fn set_output(&mut self, output: Kind) {
        if self.saved.output != Some(output) {
            self.saved.output = Some(output);
            self.save(Change::Output(output));
        }
    }

    fn save(&mut self, change: Change) {
        self.todo.push(Do::Save(change));
    }

    fn bluetooth(&mut self, action: Action) {
        self.todo.push(Do::Bluetooth(action, 0));
    }

    /// Whether Bluetooth is on, and is to stay on.
    fn on(&self) -> bool {
        self.radio.as_ref().is_some_and(|radio| radio.on) && self.power != Some(false)
    }

    /// Whether somebody is waiting for a speaker that they chose.
    fn is_busy(&self) -> bool {
        self.job.as_ref().is_some_and(|job| job.by_hand)
    }

    fn has_speaker(&self) -> bool {
        self.sinks
            .iter()
            .any(|sink| matches!(sink.plug, Plug::Speaker(_)))
    }

    fn is_job(&self, number: u32) -> bool {
        self.job.as_ref().is_some_and(|job| job.number == number)
    }

    fn has_job(&self, path: &str) -> bool {
        self.job.as_ref().is_some_and(|job| job.path == path)
    }

    fn devices(&self) -> impl Iterator<Item = &Device> {
        self.radio.iter().flat_map(|radio| &radio.devices)
    }

    fn device(&self, path: &str) -> Option<&Device> {
        self.devices().find(|device| device.path == path)
    }
}

/// The minutes that are left, counting one that has begun.
fn minutes(until: Instant, now: Instant) -> u32 {
    let left = until.saturating_duration_since(now);
    left.as_millis().div_ceil(60_000) as u32
}

fn name(device: &Device) -> String {
    // Marks that turn the direction of the text around would also turn what stands beside it.
    let unwanted = |letter: char| {
        letter.is_control()
            || letter.is_whitespace()
            || matches!(
                letter,
                '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{feff}'
            )
            || matches!(letter, '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
    };
    let name = device.name.as_deref().unwrap_or_default();
    let words: Vec<&str> = name
        .split(unwanted)
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return "Speaker without a name".into();
    }
    let name = words.join(" ");
    let mut short: String = name.chars().take(LONGEST_NAME).collect();
    if short.len() < name.len() {
        short.push('…');
    }
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINE: &str = "/hci0/mine";
    const OTHER: &str = "/hci0/other";
    const NEW: &str = "/hci0/new";

    fn sink(name: &str) -> Sink {
        Sink {
            name: name.into(),
            plug: match name {
                "jack" => Plug::Jack,
                "usb" => Plug::Wired,
                "hdmi" => Plug::Unfit,
                address => Plug::Speaker(address.into()),
            },
        }
    }

    fn device(path: &str, paired: bool) -> Device {
        Device {
            path: path.into(),
            address: path.rsplit('/').next().unwrap().into(),
            name: Some(path.into()),
            paired,
            trusted: paired,
            connected: false,
            can_play: true,
        }
    }

    /// A chooser together with a system that does what it says, except for reaching speakers.
    struct Test {
        chooser: Chooser,
        now: Instant,
        sinks: Vec<&'static str>,
        current: &'static str,
        radio: Option<Radio>,
        /// Everything that was done, in order.
        did: Vec<Do>,
        /// The latest attempt to pair or connect.
        attempt: Option<(Action, u32)>,
    }

    impl Test {
        fn new(output: Option<Kind>, speaker: Option<&str>) -> Self {
            let mut test = Self {
                chooser: Chooser::default(),
                now: Instant::now(),
                sinks: vec!["hdmi", "jack"],
                current: "jack",
                radio: Some(Radio {
                    on: true,
                    devices: vec![device(MINE, true), device(OTHER, true), device(NEW, false)],
                }),
                did: Vec::new(),
                attempt: None,
            };
            test.chooser.start_with(Saved {
                output,
                speaker: speaker.map(str::to_owned),
                bluetooth: None,
                unreadable: false,
            });
            test.go();
            test
        }

        /// Tells the chooser what there is, and does what it says until it is content.
        fn go(&mut self) {
            let sinks = self.sinks.iter().map(|name| sink(name)).collect();
            self.chooser.set_outputs(sinks, Some(self.current));
            self.chooser.set_radio(self.radio.clone(), self.now);
            let tasks = self.chooser.think(self.now);
            if tasks.is_empty() {
                return;
            }
            for task in tasks {
                if let Do::UseOutput { sink, .. } = &task {
                    let mut sinks = self.sinks.iter();
                    self.current = sinks.find(|name| **name == sink.name).unwrap();
                }
                if let Do::Bluetooth(action, number) = &task
                    && let Some(radio) = &mut self.radio
                {
                    let mut edit = |path: &str, change: &dyn Fn(&mut Device)| {
                        let devices = radio.devices.iter_mut();
                        devices
                            .filter(|device| device.path == path)
                            .for_each(change);
                    };
                    match action {
                        Action::Power(on) => radio.on = *on,
                        Action::Trust(path) => edit(path, &|device| device.trusted = true),
                        Action::Disconnect(path) => edit(path, &|device| device.connected = false),
                        _ => {}
                    }
                    if *number > 0 {
                        self.attempt = Some((action.clone(), *number));
                    } else {
                        self.chooser.answered(action, 0, Ok(()), self.now);
                    }
                }
                self.did.push(task);
            }
            self.go();
        }

        /// Lets time pass, waking up as `next` says.
        fn pass(&mut self, seconds: u64) {
            let end = self.now + Duration::from_secs(seconds);
            while let Some(at) = self.chooser.next(self.now).filter(|at| *at <= end) {
                assert!(at > self.now);
                self.now = at;
                self.go();
            }
            self.now = end;
        }

        /// A speaker appears in the audio system, or disappears.
        fn speaker(&mut self, name: &'static str, there: bool) {
            self.sinks.retain(|sink| *sink != name);
            if there {
                self.sinks.push(name);
            } else if self.current == name {
                self.current = "jack";
            }
            for device in &mut self.radio.as_mut().unwrap().devices {
                if device.address == name {
                    device.connected = there;
                }
            }
            self.go();
        }

        /// Answers the latest attempt to pair or connect.
        fn answer(&mut self, answer: Answer) {
            let (action, number) = self.attempt.take().unwrap();
            self.chooser.answered(&action, number, answer, self.now);
            self.go();
        }

        fn did(&mut self) -> Vec<Do> {
            mem::take(&mut self.did)
        }

        /// The paths of the speakers that it tried to connect.
        fn attempts(&mut self) -> Vec<String> {
            let tasks = self.did().into_iter();
            tasks
                .filter_map(|task| match task {
                    Do::Bluetooth(Action::Connect(path), _) => Some(path),
                    _ => None,
                })
                .collect()
        }

        fn view(&self) -> View {
            self.chooser.view(self.now)
        }

        fn row(&self, path: &str) -> Row {
            let mut rows = self.view().speakers.into_iter();
            rows.find(|row| row.path == path).unwrap()
        }
    }

    fn use_output(name: &str, again: bool) -> Do {
        let sink = sink(name);
        Do::UseOutput { sink, again }
    }

    fn act(action: Action) -> Do {
        Do::Bluetooth(action, 0)
    }

    #[test]
    fn outputs_are_recognized_by_their_properties() {
        let about = |properties: &[(&str, &str)]| {
            plug(|name| {
                let found = properties.iter().find(|(property, _)| *property == name)?;
                Some(found.1.to_owned())
            })
        };
        let speaker = [("device.api", "bluez5"), ("api.bluez5.address", "AA:BB")];
        assert_eq!(about(&speaker), Plug::Speaker("AA:BB".into()));
        let jack = [
            ("device.api", "alsa"),
            ("alsa.card_name", "bcm2835 Headphones"),
        ];
        assert_eq!(about(&jack), Plug::Jack);
        let hdmi = [
            ("device.api", "alsa"),
            ("alsa.card_name", "vc4-hdmi"),
            ("alsa.id", "MAI PCM i2s-hifi-0"),
        ];
        assert_eq!(about(&hdmi), Plug::Unfit);
        let usb = [("device.api", "alsa"), ("alsa.card_name", "USB Audio")];
        assert_eq!(about(&usb), Plug::Wired);
        // The audio system offers a pretended output when there is no real one.
        assert_eq!(about(&[("factory.name", "null")]), Plug::Unfit);
    }

    #[test]
    fn the_best_output_for_every_choice() {
        let wired = Some(Kind::Wired);
        let bluetooth = Some(Kind::Bluetooth);
        for (choice, sinks, current, expected) in [
            // Nothing chosen: whatever the system uses, unless that is the screen.
            (None, "hdmi jack mine", "mine", "mine"),
            (None, "hdmi jack mine", "jack", "jack"),
            (None, "hdmi jack", "hdmi", "jack"),
            (None, "hdmi jack mine", "hdmi", "mine"),
            // A speaker that connects doesn't take the music away from the headphones.
            (wired, "hdmi jack mine", "mine", "jack"),
            (wired, "hdmi jack mine", "jack", "jack"),
            (wired, "hdmi usb jack", "usb", "jack"),
            (wired, "hdmi usb", "hdmi", "usb"),
            // Better than silence while the jack isn't ready.
            (wired, "hdmi mine", "hdmi", "mine"),
            (bluetooth, "hdmi jack mine", "jack", "mine"),
            (bluetooth, "hdmi jack mine other", "other", "mine"),
            (bluetooth, "hdmi jack new other", "other", "other"),
            (bluetooth, "hdmi jack new other", "jack", "new"),
            // Dropouts.
            (bluetooth, "hdmi jack", "hdmi", "jack"),
            (bluetooth, "hdmi jack", "", "jack"),
            (bluetooth, "hdmi jack usb", "usb", "usb"),
            // The screen is never chosen, not even when there is nothing else.
            (None, "hdmi", "", ""),
            (wired, "hdmi", "hdmi", ""),
            (bluetooth, "hdmi", "hdmi", ""),
        ] {
            let saved = Saved {
                output: choice,
                speaker: Some("mine".into()),
                bluetooth: None,
                unreadable: false,
            };
            let sinks: Vec<Sink> = sinks.split(' ').map(sink).collect();
            let now = sinks.iter().find(|sink| sink.name == current);
            let best = best(&saved, &sinks, now).map_or("", |sink| &sink.name);
            assert_eq!(best, expected, "{choice:?} {current} {sinks:?}");
        }
    }

    #[test]
    fn the_first_start_keeps_the_output_and_shows_it() {
        let mut test = Test::new(None, None);
        test.pass(100);
        assert_eq!(test.did(), []);
        assert!(!test.view().bluetooth_chosen && !test.view().missing);
        // The system moves to the speaker, as it always did. From now on it is remembered.
        test.sinks.push("mine");
        test.current = "mine";
        test.go();
        let saved = [
            Do::Save(Change::Speaker("mine".into())),
            Do::Save(Change::Output(Kind::Bluetooth)),
        ];
        assert_eq!(test.did(), saved);
        assert!(test.view().bluetooth_chosen && test.view().speaker_in_use);
    }

    #[test]
    fn nothing_happens_before_the_choice_is_known() {
        let mut chooser = Chooser::default();
        let now = Instant::now();
        let sinks = ["hdmi", "jack", "mine"].map(sink).to_vec();
        chooser.set_outputs(sinks, Some("mine"));
        assert_eq!(chooser.think(now), []);
        // Pressed that early, it still counts more than what was saved.
        chooser.choose(Kind::Bluetooth, now);
        chooser.start_with(Saved {
            output: Some(Kind::Wired),
            speaker: Some("mine".into()),
            ..Saved::default()
        });
        assert_eq!(
            chooser.think(now),
            [
                Do::Save(Change::Output(Kind::Bluetooth)),
                use_output("mine", true)
            ]
        );
    }

    #[test]
    fn music_stays_on_the_wire_when_the_speaker_connects() {
        let mut test = Test::new(Some(Kind::Wired), Some("mine"));
        test.pass(300);
        assert_eq!(test.did(), []);
        // The audio system prefers new speakers.
        test.sinks.push("mine");
        test.current = "mine";
        test.go();
        assert_eq!(test.did(), [use_output("jack", false)]);
        assert!(!test.view().speaker_in_use && !test.view().missing);
    }

    #[test]
    fn an_output_that_does_not_change_is_not_asked_all_the_time() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        let sinks = ["jack", "mine"].map(sink).to_vec();
        let mut asked = Vec::new();
        for _ in 0..50 {
            test.chooser.set_outputs(sinks.clone(), Some("jack"));
            asked.extend(test.chooser.think(test.now));
            test.now += Duration::from_millis(100);
        }
        // Only the first one is news.
        assert_eq!(
            asked,
            [false, true, true].map(|again| use_output("mine", again))
        );
        test.sinks.push("mine");
        test.current = "mine";
        test.go();
        test.current = "jack";
        test.did();
        test.go();
        assert_eq!(test.did(), [use_output("mine", false)]);
    }

    #[test]
    fn the_screen_is_left_only_if_it_stays_and_a_speaker_still_comes_first() {
        let mut test = Test::new(None, None);
        // The jack turns up a moment later than the screen.
        test.current = "hdmi";
        test.go();
        test.pass(4);
        test.current = "jack";
        test.go();
        test.pass(60);
        assert_eq!(test.did(), []);
        test.current = "hdmi";
        test.go();
        test.pass(4);
        assert_eq!(test.did(), []);
        test.pass(1);
        assert_eq!(test.did(), [use_output("jack", false)]);
        // The system was told to use the jack, so it stays there when a speaker connects.
        test.pass(60);
        test.speaker("mine", true);
        assert_eq!(test.current, "mine");
        assert_eq!(test.chooser.saved.output, Some(Kind::Bluetooth));

        // A speaker that is there already doesn't have to wait.
        let mut test = Test::new(None, None);
        test.current = "hdmi";
        test.speaker("mine", true);
        assert_eq!(test.current, "mine");
    }

    #[test]
    fn every_press_reaches_the_audio_system_once() {
        let mut test = Test::new(Some(Kind::Wired), Some("mine"));
        let press = |test: &mut Test, output| {
            test.chooser.choose(output, test.now);
            test.go();
            test.go();
            test.did()
        };
        assert_eq!(press(&mut test, Kind::Wired), [use_output("jack", true)]);
        assert_eq!(press(&mut test, Kind::Wired), [use_output("jack", true)]);
        // The jack only stands in for a speaker that is away, so it isn't what was chosen.
        assert_eq!(
            press(&mut test, Kind::Bluetooth)[..1],
            [Do::Save(Change::Output(Kind::Bluetooth))]
        );
        assert_eq!(press(&mut test, Kind::Bluetooth), []);
        test.answer(Ok(()));
        test.speaker("mine", true);
        assert_eq!(test.did(), [use_output("mine", false)]);
        assert_eq!(
            press(&mut test, Kind::Bluetooth),
            [use_output("mine", true)]
        );
        assert_eq!(
            press(&mut test, Kind::Wired),
            [
                Do::Save(Change::Output(Kind::Wired)),
                use_output("jack", false)
            ]
        );
    }

    #[test]
    fn nothing_is_remembered_by_itself_while_the_disk_cannot_be_read() {
        let mut test = Test::new(None, None);
        test.chooser.start_with(Saved {
            unreadable: true,
            ..Saved::default()
        });
        test.speaker("mine", true);
        test.current = "mine";
        test.go();
        test.pass(100);
        assert_eq!(test.did(), []);
        assert!(test.view().bluetooth_chosen);
        // The disk works again.
        test.chooser.start_with(Saved {
            output: Some(Kind::Wired),
            speaker: Some("other".into()),
            ..Saved::default()
        });
        test.go();
        assert_eq!(test.did(), [use_output("jack", false)]);
        assert_eq!(test.chooser.saved.speaker.as_deref(), Some("other"));
    }

    #[test]
    fn a_missing_speaker_is_looked_for_until_it_returns() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        assert!(!test.view().missing);
        test.pass(4);
        assert!(test.view().missing);
        let start = test.now;
        let mut pauses = Vec::new();
        for _ in 0..200 {
            assert_eq!(test.attempts(), [MINE]);
            // As long as it really takes until nobody answers.
            test.pass(5);
            test.answer(Err(Trouble::NoAnswer));
            let failed = test.now;
            while test.did.is_empty() {
                test.pass(1);
            }
            pauses.push((test.now - failed).as_secs());
        }
        assert_eq!(pauses[..5], [5, 10, 15, 20, 20]);
        assert!(pauses[5..].iter().all(|pause| *pause == 20));
        assert!(test.now - start > Duration::from_secs(4000));

        test.answer(Ok(()));
        test.speaker("mine", true);
        assert_eq!(test.current, "mine");
        assert!(!test.view().missing);
        test.did();
        test.pass(1000);
        assert_eq!(test.did(), []);
        // The next dropout starts from the beginning.
        test.speaker("mine", false);
        test.pass(4);
        assert_eq!(test.attempts(), [MINE]);
    }

    #[test]
    fn a_speaker_that_is_connected_without_sound_is_started_over() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.radio.as_mut().unwrap().devices[0].connected = true;
        test.pass(4);
        test.answer(Ok(()));
        test.pass(8);
        test.answer(Ok(()));
        test.did();
        test.pass(8);
        assert_eq!(test.did(), [act(Action::Disconnect(MINE.into()))]);
        test.pass(4);
        assert_eq!(test.attempts(), [MINE]);
    }

    #[test]
    fn after_disconnect_was_pressed_the_speaker_stays_away() {
        type Again = fn(&mut Test);
        let ways: [Again; 4] = [
            |test| test.chooser.connect(MINE, test.now),
            |test| {
                test.chooser.choose(Kind::Wired, test.now);
                test.go();
                test.chooser.choose(Kind::Bluetooth, test.now);
            },
            |test| test.chooser.switch(true),
            // Somebody switched the speaker off and on, and it connected by itself.
            |test| {
                test.speaker("mine", true);
                test.speaker("mine", false);
            },
        ];
        for (n, again) in ways.into_iter().enumerate() {
            let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
            test.speaker("mine", true);
            test.did();
            test.chooser.disconnect(MINE, test.now);
            // Twice, by accident.
            test.chooser.disconnect(MINE, test.now);
            test.go();
            assert_eq!(test.did(), [act(Action::Disconnect(MINE.into()))]);
            test.speaker("mine", false);
            assert!(test.view().missing);
            // This only opens the page.
            test.chooser.choose(Kind::Bluetooth, test.now);
            test.go();
            test.pass(3600);
            assert_eq!(test.did(), [], "{n}");
            again(&mut test);
            test.go();
            test.pass(5);
            assert_eq!(test.attempts(), [MINE], "{n}");
        }
    }

    #[test]
    fn disconnecting_a_second_speaker_does_not_give_up_the_first() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("mine", true);
        test.speaker("other", true);
        test.chooser.disconnect(OTHER, test.now);
        test.go();
        test.speaker("other", false);
        test.did();
        test.speaker("mine", false);
        test.pass(4);
        assert_eq!(test.attempts(), [MINE]);

        // The other way round, the music moves to the second one, so that one is looked for.
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("mine", true);
        test.speaker("other", true);
        test.did();
        test.chooser.disconnect(MINE, test.now);
        test.go();
        assert!(
            test.did()
                .contains(&Do::Save(Change::Speaker("other".into())))
        );
        test.speaker("mine", false);
        test.speaker("other", false);
        test.did();
        test.pass(4);
        assert_eq!(test.attempts(), [OTHER]);

        // Nor does it matter which one is remembered if there is only one.
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("other", true);
        test.chooser.disconnect(OTHER, test.now);
        test.go();
        test.speaker("other", false);
        test.did();
        test.pass(100);
        assert_eq!(test.did(), []);
    }

    #[test]
    fn disconnect_counts_even_if_the_sound_arrives_only_then() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.radio.as_mut().unwrap().devices[0].connected = true;
        test.go();
        test.chooser.disconnect(MINE, test.now);
        // The audio system offers it a moment before it is really gone.
        test.chooser
            .set_outputs(["jack", "mine"].map(sink).to_vec(), Some("jack"));
        test.go();
        test.speaker("mine", false);
        test.did();
        test.pass(3600);
        assert_eq!(test.did(), []);
    }

    /// Presses Connect and answers that the speaker no longer knows the player.
    fn forget(test: &mut Test) -> Vec<Do> {
        test.chooser.connect(MINE, test.now);
        test.go();
        test.did();
        test.answer(Err(Trouble::Forgotten));
        test.did()
    }

    #[test]
    fn a_speaker_that_has_forgotten_the_player_is_paired_again() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        let expected = [act(Action::Forget(MINE.into())), act(Action::Search(true))];
        assert_eq!(forget(&mut test), expected);
        assert!(test.view().searching);
        assert_eq!(test.view().message, Trouble::Forgotten.text());
        assert_eq!(test.chooser.saved.speaker.as_deref(), Some("mine"));
        // It turns up again as a new one, and nothing else happens to it or to the others.
        test.radio.as_mut().unwrap().devices[0] = device(MINE, false);
        test.go();
        assert_eq!(test.row(MINE).state, "New");
        test.pass(29);
        assert_eq!(test.did(), []);
        test.chooser.connect(MINE, test.now);
        test.go();
        assert!(matches!(&test.attempt, Some((Action::Pair(path), _)) if path == MINE));
        assert_eq!(test.view().message, "");
    }

    #[test]
    fn a_pairing_is_given_up_only_for_somebody_who_pressed_connect() {
        let forgets = |test: &mut Test| {
            let mut done = test.did().into_iter();
            done.any(|task| matches!(task, Do::Bluetooth(Action::Forget(_), _)))
        };
        // Anything less certain.
        for trouble in [
            Trouble::NoAnswer,
            Trouble::NotPaired,
            Trouble::CannotPlay,
            Trouble::Gone,
            Trouble::Off,
            Trouble::Busy,
            Trouble::Other,
        ] {
            let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
            test.chooser.connect(MINE, test.now);
            test.go();
            test.answer(Err(trouble));
            test.pass(100);
            assert!(!forgets(&mut test), "{trouble:?}");
        }
        // Nobody answers for so long that the attempt is over.
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.chooser.connect(MINE, test.now);
        test.go();
        let late = test.attempt.clone().unwrap();
        test.pass(45);
        test.chooser
            .answered(&late.0, late.1, Err(Trouble::Forgotten), test.now);
        test.go();
        assert!(!forgets(&mut test));

        // It tries by itself, again and again.
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        for _ in 0..20 {
            test.pass(24);
            test.answer(Err(Trouble::Forgotten));
        }
        assert!(!forgets(&mut test));

        // It was never paired, or only a moment ago.
        for paired in [false, true] {
            let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
            test.chooser.search(true, test.now);
            test.chooser.connect(NEW, test.now);
            test.go();
            if paired {
                test.radio.as_mut().unwrap().devices[2].paired = true;
                test.answer(Ok(()));
                test.chooser.connect(NEW, test.now);
            }
            test.answer(Err(Trouble::Forgotten));
            assert!(!forgets(&mut test));
            assert_eq!(test.row(NEW).state, Trouble::NotPaired.text());
        }

        // The speaker paired from its own side, so nobody pressed anything here.
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.chooser.show_player(true, test.now);
        test.go();
        let new = &mut test.radio.as_mut().unwrap().devices[2];
        (new.paired, new.trusted) = (true, false);
        test.go();
        test.answer(Err(Trouble::Forgotten));
        assert!(!forgets(&mut test));
    }

    #[test]
    fn strange_names_and_crowds_fit_on_the_page() {
        for (given, shown) in [
            ("  Kitchen\nspeaker\t ", "Kitchen speaker"),
            ("\u{202e}rekaeps\u{202c}\0\u{200f}", "rekaeps"),
            ("Café 音楽", "Café 音楽"),
            (" \u{200b}\r\n", "Speaker without a name"),
        ] {
            let mut device = device(MINE, true);
            device.name = Some(given.into());
            assert_eq!(name(&device), shown);
        }
        let mut long = device(MINE, true);
        long.name = Some("é".repeat(300));
        assert_eq!(name(&long), "é".repeat(60) + "…");

        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        let devices = &mut test.radio.as_mut().unwrap().devices;
        devices.extend((0..500).map(|n| device(&format!("/hci0/crowd {n}"), false)));
        test.chooser.search(true, test.now);
        test.go();
        let rows = test.view().speakers;
        assert_eq!(rows.len(), 2 + 30);
        assert_eq!(
            [&rows[0].path, &rows[1].path, &rows[2].path],
            [MINE, OTHER, NEW]
        );
    }

    #[test]
    fn disconnect_also_ends_an_attempt_and_its_answer_changes_nothing() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.pass(4);
        test.did();
        test.chooser.disconnect(MINE, test.now);
        test.chooser.connect(OTHER, test.now);
        test.go();
        let done = test.did();
        assert_eq!(done[0], act(Action::Disconnect(MINE.into())));
        assert_eq!(
            done[1],
            Do::Bluetooth(Action::Connect(OTHER.into()), 2),
            "{done:?}"
        );
        // The first attempt was number 1.
        let first = Action::Connect(MINE.into());
        test.chooser
            .answered(&first, 1, Err(Trouble::NoAnswer), test.now);
        assert_eq!(test.row(MINE).state, "Not connected");
        assert_eq!(test.row(OTHER).state, "Connecting…");
    }

    #[test]
    fn connecting_another_speaker_moves_the_music_and_is_remembered() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("mine", true);
        test.did();
        test.chooser.connect(OTHER, test.now);
        test.go();
        // Nothing is given up before the new one is there.
        assert_eq!(test.attempts(), [OTHER]);
        assert_eq!(test.current, "mine");
        test.speaker("other", true);
        test.answer(Ok(()));
        assert_eq!(test.current, "other");
        let done = test.did();
        assert!(done.contains(&Do::Save(Change::Speaker("other".into()))));
        assert!(done.contains(&act(Action::Disconnect(MINE.into()))));
        // This is the one to look for from now on.
        test.speaker("mine", false);
        test.speaker("other", false);
        test.pass(4);
        assert_eq!(test.attempts(), [OTHER]);
    }

    #[test]
    fn a_new_speaker_is_paired_trusted_and_connected() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("mine", true);
        assert_eq!(test.view().speakers.len(), 2);
        test.chooser.search(true, test.now);
        test.go();
        assert_eq!(test.row(NEW).state, "New");
        assert!(test.view().busy);
        test.did();
        test.chooser.connect(NEW, test.now);
        // Impatience does no harm.
        test.chooser.connect(NEW, test.now);
        test.go();
        let pair = Do::Bluetooth(Action::Pair(NEW.into()), 1);
        assert_eq!(test.did(), [act(Action::Search(false)), pair]);
        assert_eq!(test.row(NEW).state, "Pairing…");
        assert_eq!(test.chooser.guests().speaker.as_deref(), Some(NEW));
        let new = &mut test.radio.as_mut().unwrap().devices[2];
        (new.paired, new.connected) = (true, true);
        test.answer(Ok(()));
        let connect = Do::Bluetooth(Action::Connect(NEW.into()), 1);
        assert_eq!(test.did(), [act(Action::Trust(NEW.into())), connect]);
        test.answer(Ok(()));
        assert!(
            test.did()
                .contains(&Do::Save(Change::Speaker("new".into())))
        );
        assert_eq!(test.chooser.guests(), Guests::default());
        assert_eq!(test.row(NEW).state, "Connected");
        assert!(!test.view().busy);
    }

    #[test]
    fn a_failure_is_shown_and_the_old_speaker_plays_on() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("mine", true);
        test.chooser.connect(OTHER, test.now);
        test.go();
        test.answer(Err(Trouble::NoAnswer));
        assert_eq!(test.row(OTHER).state, Trouble::NoAnswer.text());
        assert!(!test.row(OTHER).busy);
        assert_eq!(test.current, "mine");
        test.did();
        test.pass(600);
        assert_eq!(test.did(), []);
        // Nobody answers at all.
        test.chooser.connect(OTHER, test.now);
        test.go();
        test.pass(44);
        assert!(test.row(OTHER).busy);
        test.pass(1);
        assert_eq!(test.row(OTHER).state, Trouble::NoAnswer.text());
        test.chooser.leave_page();
        assert_eq!(test.row(OTHER).state, "Not connected");
    }

    #[test]
    fn searching_ends_by_itself_and_with_the_page() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.radio.as_mut().unwrap().devices.pop();
        test.chooser.search(true, test.now);
        test.chooser.search(true, test.now);
        test.go();
        assert_eq!(test.did(), [act(Action::Search(true))]);
        // It doesn't look for the old speaker meanwhile.
        test.pass(29);
        assert_eq!(test.did(), []);
        test.pass(1);
        assert_eq!(test.did()[0], act(Action::Search(false)));
        assert!(!test.view().searching);
        assert!(test.view().message.starts_with("No new speaker"));

        test.chooser.search(true, test.now);
        test.chooser.leave_page();
        test.go();
        let done = test.did();
        assert!(done.ends_with(&[act(Action::Search(true)), act(Action::Search(false))]));
        assert_eq!(test.view().message, "");
    }

    #[test]
    fn the_player_is_visible_for_three_minutes_and_a_guest_is_taken_in() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("mine", true);
        test.did();
        test.chooser.show_player(true, test.now);
        test.go();
        let mut shown = vec![test.view().visible];
        for _ in 0..18 {
            test.pass(10);
            shown.push(test.view().visible);
        }
        shown.dedup();
        assert_eq!(shown, [Some(3), Some(2), Some(1), None]);
        let expected = [true, false].map(|on| act(Action::Visible(on)));
        assert_eq!(test.did(), expected);
        assert_eq!(test.chooser.guests(), Guests::default());

        let guest = |test: &mut Test| {
            let new = &mut test.radio.as_mut().unwrap().devices[2];
            (new.paired, new.trusted) = (true, false);
            test.go();
            test.did()
        };
        // Not invited: left alone.
        assert_eq!(guest(&mut test), []);
        test.radio.as_mut().unwrap().devices[2].paired = false;
        test.go();
        test.chooser.show_player(true, test.now);
        test.go();
        test.did();
        let connect = Do::Bluetooth(Action::Connect(NEW.into()), 1);
        // What it is becomes known only a moment after it has paired.
        test.radio.as_mut().unwrap().devices[2].can_play = false;
        assert_eq!(guest(&mut test), []);
        test.radio.as_mut().unwrap().devices[2].can_play = true;
        let expected = [
            act(Action::Trust(NEW.into())),
            connect,
            Do::Save(Change::Speaker("new".into())),
        ];
        assert_eq!(guest(&mut test), expected);
        // It was already connecting by itself.
        test.answer(Err(Trouble::Busy));
        assert_eq!(test.chooser.saved.speaker.as_deref(), Some("new"));
    }

    #[test]
    fn switching_bluetooth_off_is_respected_and_survives_a_restart() {
        let mut test = Test::new(Some(Kind::Bluetooth), Some("mine"));
        test.speaker("mine", true);
        test.did();
        test.chooser.switch(false);
        test.go();
        let expected = [
            Do::Save(Change::Bluetooth(false)),
            act(Action::Power(false)),
        ];
        assert_eq!(test.did(), expected);
        test.speaker("mine", false);
        assert!(test.view().missing && !test.view().bluetooth_on);
        test.pass(3600);
        assert_eq!(test.did(), []);

        // The service starts again and switches itself on, but a moment later.
        test.radio = None;
        test.go();
        assert!(!test.view().has_bluetooth);
        test.radio = Some(Radio {
            on: false,
            devices: vec![device(MINE, true)],
        });
        test.go();
        test.now += Duration::from_secs(3);
        test.radio.as_mut().unwrap().on = true;
        test.go();
        assert_eq!(test.did(), [act(Action::Power(false))]);

        test.chooser.choose(Kind::Bluetooth, test.now);
        test.go();
        assert_eq!(test.did(), []);
        test.chooser.switch(true);
        test.go();
        test.pass(5);
        assert!(test.did().contains(&act(Action::Power(true))));
        test.pass(5);
        assert!(test.chooser.job.is_some());
    }

    #[test]
    fn the_last_press_of_the_switch_wins() {
        let mut test = Test::new(Some(Kind::Wired), None);
        test.chooser.switch(false);
        assert!(!test.view().bluetooth_on);
        let sent = test.chooser.think(test.now);
        assert!(sent.contains(&act(Action::Power(false))));
        test.chooser.switch(true);
        assert!(test.view().bluetooth_on);
        // One at a time. The first answer comes after the second press.
        let sent = test.chooser.think(test.now);
        assert_eq!(sent, [Do::Save(Change::Bluetooth(true))]);
        test.chooser
            .answered(&Action::Power(false), 0, Ok(()), test.now);
        assert_eq!(test.chooser.think(test.now), [act(Action::Power(true))]);
        test.chooser
            .answered(&Action::Power(true), 0, Err(Trouble::Other), test.now);
        assert!(!test.view().bluetooth_on && !test.view().message.is_empty());
        // It isn't tried forever.
        assert_eq!(test.chooser.think(test.now), []);
    }

    #[test]
    fn without_a_remembered_speaker_every_paired_one_gets_its_turn() {
        let mut test = Test::new(Some(Kind::Bluetooth), None);
        let mut tried = Vec::new();
        for _ in 0..3 {
            test.pass(20);
            tried.extend(test.attempts());
            test.answer(Err(Trouble::NoAnswer));
        }
        assert_eq!(tried, [MINE, OTHER, MINE]);
        // Nothing is paired, so there is nothing to try.
        test.radio.as_mut().unwrap().devices.clear();
        test.go();
        test.did();
        test.pass(3600);
        assert_eq!(test.did(), []);
        assert!(test.view().missing);
    }
}
