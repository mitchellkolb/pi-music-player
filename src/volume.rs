//! The volume slider. It sets the system's volume of whichever output is in use.
//!
//! Headphones and speakers differ too much to share a level, so wired and Bluetooth outputs
//! each have their own.

use std::{
    io,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use crate::library::Change;

/// Differences this small are only rounding. The buttons on a speaker make bigger steps.
const ROUNDING: f32 = 0.02;
/// How long an output may take to report the level it was given.
const SETTLE: Duration = Duration::from_secs(1);
/// Bluetooth speakers bring a level of their own and report it a moment after connecting.
const SETTLE_NEW: Duration = Duration::from_secs(3);
/// How often a new output that is too loud is turned down meanwhile.
const TOO_LOUD: Duration = Duration::from_millis(300);
/// A level is saved once the slider has rested this long.
const REST: Duration = Duration::from_millis(400);
const RETRY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Wired,
    Bluetooth,
}

impl Kind {
    /// The system's level at the top of the slider. Wired outputs can distort above theirs.
    fn top(self) -> f32 {
        match self {
            Kind::Wired => 0.85,
            Kind::Bluetooth => 1.0,
        }
    }
}

/// Where the slider was left for each kind of output, from 0 to 1. `None` until somebody has
/// set it. Until then, outputs of that kind keep the level they have.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Levels {
    pub wired: Option<f32>,
    pub bluetooth: Option<f32>,
}

impl Levels {
    fn of(&mut self, kind: Kind) -> &mut Option<f32> {
        match kind {
            Kind::Wired => &mut self.wired,
            Kind::Bluetooth => &mut self.bluetooth,
        }
    }
}

/// An output of the system.
#[derive(Clone, Debug, PartialEq)]
struct Output {
    /// Changes when a speaker comes back after a dropout.
    index: u32,
    kind: Kind,
    channels: usize,
    /// The system's level, where 1 is 100%.
    level: f32,
}

/// The system's volume control.
trait Mixer {
    /// The output that is in use now.
    fn output(&mut self) -> io::Result<Output>;
    fn set(&mut self, output: &Output, level: f32) -> io::Result<()>;
}

enum Command {
    Saved(Levels),
    Set(f32),
    /// Something about the outputs may be different.
    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
    Look,
}

/// The slider. Every call returns at once.
#[derive(Clone)]
pub struct Volume(Sender<Command>);

impl Volume {
    /// Starts with the levels from last time.
    pub fn start_with(&self, saved: Levels) {
        self.send(Command::Saved(saved));
    }

    /// From 0 to 1.
    pub fn set(&self, slider: f32) {
        self.send(Command::Set(slider));
    }

    fn send(&self, command: Command) {
        // The other end only stops when the whole app does.
        let _ = self.0.send(command);
    }
}

/// `show` is told where the slider belongs when that changes by itself.
pub fn start(show: impl FnMut(f32) + Send + 'static, save: Sender<Change>) -> Volume {
    #[cfg(target_os = "linux")]
    let connect = pulse::connect;
    #[cfg(not(target_os = "linux"))]
    let connect = silent::connect;
    start_on(connect, show, save)
}

/// `connect` gets a sender for `Command::Look`, to use whenever something changes.
fn start_on<M: Mixer>(
    mut connect: impl FnMut(&Sender<Command>) -> io::Result<M> + Send + 'static,
    show: impl FnMut(f32) + Send + 'static,
    save: Sender<Change>,
) -> Volume {
    let (sender, commands) = mpsc::channel();
    let look = sender.clone();
    thread::spawn(move || run(&commands, || connect(&look), show, &save));
    Volume(sender)
}

fn run<M: Mixer>(
    commands: &Receiver<Command>,
    mut connect: impl FnMut() -> io::Result<M>,
    mut show: impl FnMut(f32),
    save: &Sender<Change>,
) {
    let mut dial = Dial::new();
    // Nothing may change before the saved levels are known.
    let mut saved = loop {
        match commands.recv() {
            Ok(Command::Saved(levels)) => break levels,
            Ok(Command::Set(slider)) => dial.moved = Some(slider),
            Ok(Command::Look) => {}
            Err(_) => return,
        }
    };
    dial.chosen = saved;
    let mut mixer = None;
    let mut trouble = String::new();
    let mut look_at = Some(Instant::now());
    let mut save_at: Option<Instant> = None;
    loop {
        let next = [look_at, save_at].into_iter().flatten().min();
        let wait = next.map_or(Duration::MAX, |at| {
            at.saturating_duration_since(Instant::now())
        });
        let mut command = match commands.recv_timeout(wait) {
            Ok(command) => Some(command),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // While somebody drags the slider, only its latest place matters.
        while let Some(received) = command {
            match received {
                Command::Set(slider) => dial.moved = Some(slider),
                Command::Saved(levels) => {
                    // What was chosen meanwhile is newer.
                    let chosen = &mut dial.chosen;
                    chosen.wired = chosen.wired.or(levels.wired);
                    chosen.bluetooth = chosen.bluetooth.or(levels.bluetooth);
                    dial.output = None;
                }
                Command::Look => {}
            }
            // Without a connection there is nothing to look at before the next attempt.
            if mixer.is_some() {
                look_at = Some(Instant::now());
            }
            command = commands.try_recv().ok();
        }

        let now = Instant::now();
        if look_at.is_some_and(|at| at <= now) {
            let before = dial.chosen;
            look_at = match look(&mut dial, &mut mixer, &mut connect, now) {
                Ok(step) => {
                    trouble.clear();
                    if let Some(slider) = step.show {
                        show(slider);
                    }
                    dial.next_look(now)
                }
                Err(error) => {
                    // Not worth a message on the screen: the player already has one for
                    // when there is no sound.
                    let error = error.to_string();
                    if trouble != error {
                        println!("volume: {error}");
                        trouble = error;
                    }
                    mixer = None;
                    dial.output = None;
                    Some(now + RETRY)
                }
            };
            if dial.chosen != before {
                save_at = Some(now + REST);
            }
        }
        if save_at.is_some_and(|at| at <= now) {
            save_at = None;
            for kind in [Kind::Wired, Kind::Bluetooth] {
                let level = *dial.chosen.of(kind);
                if let Some(slider) = level.filter(|_| level != *saved.of(kind)) {
                    let _ = save.send(Change::Volume(kind, slider));
                }
            }
            saved = dial.chosen;
        }
    }
}

fn look<M: Mixer>(
    dial: &mut Dial,
    mixer: &mut Option<M>,
    connect: impl FnOnce() -> io::Result<M>,
    now: Instant,
) -> io::Result<Step> {
    let mixer = match mixer {
        Some(mixer) => mixer,
        None => mixer.insert(connect()?),
    };
    let output = mixer.output()?;
    let step = dial.look(&output, now);
    if let Some(level) = step.set {
        mixer.set(&output, level)?;
    }
    Ok(step)
}

/// Decides who is right when the slider and the output disagree.
struct Dial {
    chosen: Levels,
    /// Where somebody has just moved the slider.
    moved: Option<f32>,
    shown: Option<f32>,
    output: Option<u32>,
    /// Until then the output is new and may still bring a level of its own.
    new_until: Instant,
    /// Until then the output may still report an old level.
    settled: Instant,
    set_at: Instant,
    /// Whether an output that insists on its own level is told once more.
    again: bool,
}

#[derive(Debug, Default, PartialEq)]
struct Step {
    /// Give the output this level.
    set: Option<f32>,
    /// Move the slider there.
    show: Option<f32>,
}

impl Dial {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            chosen: Levels::default(),
            moved: None,
            shown: None,
            output: None,
            new_until: now,
            settled: now,
            set_at: now,
            again: false,
        }
    }

    fn look(&mut self, output: &Output, now: Instant) -> Step {
        let top = output.kind.top();
        let new = self.output != Some(output.index);
        if new {
            self.output = Some(output.index);
            self.new_until = now + SETTLE_NEW;
            self.settled = self.new_until;
            self.again = true;
            self.shown = None;
        }
        if let Some(slider) = self.moved.take() {
            let slider = slider.clamp(0.0, 1.0);
            *self.chosen.of(output.kind) = Some(slider);
            self.settled = self.settled.max(now + SETTLE);
            self.set_at = now;
            // The slider is already there, unless this is where it was for another output.
            let show = new.then_some(slider);
            self.shown = Some(slider);
            return Step {
                set: Some(slider * top),
                show,
            };
        }

        // The slider stops at its top, even if something else set more.
        let slider = (output.level / top).min(1.0);
        let chosen = *self.chosen.of(output.kind);
        let expected = chosen.or(self.shown);
        let louder = expected.map_or(0.0, |expected| slider - expected);
        if let Some(wanted) = chosen {
            let set = Step {
                set: Some(wanted * top),
                show: (self.shown != chosen).then_some(wanted),
            };
            if new {
                self.set_at = now;
                self.shown = chosen;
                return set;
            }
            if now < self.settled {
                // Waiting is fine, but not while it is louder than anybody wanted.
                let too_loud = louder > ROUNDING && now < self.new_until;
                if too_loud && now >= self.set_at + TOO_LOUD {
                    self.set_at = now;
                    return set;
                }
                return Step::default();
            }
            if louder.abs() > ROUNDING && self.again {
                self.again = false;
                self.settled = now + SETTLE;
                return set;
            }
        }
        if expected.is_some() && louder.abs() <= ROUNDING {
            self.again = false;
            return Step::default();
        }
        if now >= self.settled {
            // Somebody used the buttons on the speaker. Never fight that.
            *self.chosen.of(output.kind) = Some(slider);
        }
        self.shown = Some(slider);
        Step {
            set: None,
            show: self.shown,
        }
    }

    /// When to look again even if nothing is reported.
    fn next_look(&self, now: Instant) -> Option<Instant> {
        if now < self.new_until {
            Some(self.new_until.min(now + TOO_LOUD))
        } else {
            (now < self.settled).then_some(self.settled)
        }
    }
}

/// Talks to PipeWire through its PulseAudio service, like `audio` does. The library's own
/// client can't set volumes, so this uses the messages underneath it.
#[cfg(target_os = "linux")]
mod pulse {
    use std::{
        io::{self, BufReader},
        net::Shutdown,
        os::unix::net::UnixStream,
        sync::mpsc::Sender,
        thread::{self, JoinHandle},
        time::Duration,
    };

    use pulseaudio::protocol::{
        self, ChannelVolume, Command as Message, CommandReply, Prop, ProtocolError,
        SubscriptionMask, Volume,
    };

    use super::{Command, Kind, Mixer, Output};

    const PATIENCE: Duration = Duration::from_secs(4);

    pub struct Pulse {
        requests: Connection,
        events: UnixStream,
        listener: JoinHandle<()>,
    }

    pub fn connect(look: &Sender<Command>) -> io::Result<Pulse> {
        let requests = Connection::open()?;
        let mut events = Connection::open()?;
        events.tell(&Message::Subscribe(
            SubscriptionMask::SINK | SubscriptionMask::SERVER,
        ))?;
        let stream = events.socket.get_ref().try_clone()?;
        stream.set_read_timeout(None)?;
        let look = look.clone();
        // Ends when `Pulse` is dropped. Nothing after this can fail.
        let listener = thread::spawn(move || {
            while protocol::read_command_message(&mut events.socket, events.version).is_ok()
                && look.send(Command::Look).is_ok()
            {}
            let _ = look.send(Command::Look);
        });
        Ok(Pulse {
            requests,
            events: stream,
            listener,
        })
    }

    impl Mixer for Pulse {
        fn output(&mut self) -> io::Result<Output> {
            if self.listener.is_finished() {
                return Err(io::Error::other("the audio system closed the connection"));
            }
            let info: protocol::SinkInfo =
                self.requests
                    .ask(&Message::GetSinkInfo(protocol::GetSinkInfo {
                        index: None,
                        name: Some(protocol::DEFAULT_SINK.into()),
                    }))?;
            let channels = info.cvolume.channels();
            let loudest = channels.iter().map(Volume::as_u32).max().unwrap_or(0);
            let api = info.props.get(Prop::DeviceApi).unwrap_or_default();
            Ok(Output {
                index: info.index,
                kind: if api.starts_with(b"bluez") {
                    Kind::Bluetooth
                } else {
                    Kind::Wired
                },
                channels: channels.len(),
                level: loudest as f32 / Volume::NORM.as_u32() as f32,
            })
        }

        fn set(&mut self, output: &Output, level: f32) -> io::Result<()> {
            let level = (level * Volume::NORM.as_u32() as f32).round() as u32;
            let mut volume = ChannelVolume::empty();
            for _ in 0..output.channels {
                volume.push(Volume::from_u32_clamped(level));
            }
            self.requests
                .tell(&Message::SetSinkVolume(protocol::SetDeviceVolumeParams {
                    device_index: Some(output.index),
                    device_name: None,
                    volume,
                }))
        }
    }

    impl Drop for Pulse {
        fn drop(&mut self) {
            // Ends the listener.
            let _ = self.events.shutdown(Shutdown::Both);
        }
    }

    struct Connection {
        socket: BufReader<UnixStream>,
        version: u16,
        sent: u32,
    }

    impl Connection {
        fn open() -> io::Result<Self> {
            let path = pulseaudio::socket_path_from_env()
                .ok_or_else(|| io::Error::other("the audio system is not running"))?;
            let socket = UnixStream::connect(path)?;
            socket.set_read_timeout(Some(PATIENCE))?;
            socket.set_write_timeout(Some(PATIENCE))?;
            let mut connection = Self {
                socket: BufReader::new(socket),
                version: protocol::MAX_VERSION,
                sent: 0,
            };
            let hello: protocol::AuthReply =
                connection.ask(&Message::Auth(protocol::AuthParams {
                    version: protocol::MAX_VERSION,
                    supports_shm: false,
                    supports_memfd: false,
                    // PipeWire checks the length, but not what is in it.
                    cookie: vec![0; 256],
                }))?;
            connection.version = hello.version.min(protocol::MAX_VERSION);
            let mut props = protocol::Props::new();
            props.set(Prop::ApplicationName, c"Pi Music Player volume");
            let _: protocol::SetClientNameReply = connection.ask(&Message::SetClientName(props))?;
            Ok(connection)
        }

        fn send(&mut self, message: &Message) -> io::Result<()> {
            self.sent += 1;
            protocol::write_command_message(self.socket.get_mut(), self.sent, message, self.version)
                .map_err(failed)
        }

        fn ask<R: CommandReply>(&mut self, message: &Message) -> io::Result<R> {
            self.send(message)?;
            let (_, reply) =
                protocol::read_reply_message(&mut self.socket, self.version).map_err(failed)?;
            Ok(reply)
        }

        fn tell(&mut self, message: &Message) -> io::Result<()> {
            self.send(message)?;
            protocol::read_ack_message(&mut self.socket).map_err(failed)?;
            Ok(())
        }
    }

    fn failed(error: ProtocolError) -> io::Error {
        io::Error::other(error.to_string())
    }
}

/// For development away from the Pi: a slider that isn't connected to anything.
#[cfg(not(target_os = "linux"))]
mod silent {
    use std::{io, sync::mpsc::Sender};

    use super::{Command, Kind, Mixer, Output};

    pub struct Silent(Output);

    pub fn connect(_: &Sender<Command>) -> io::Result<Silent> {
        Ok(Silent(Output {
            index: 0,
            kind: Kind::Bluetooth,
            channels: 2,
            level: 0.4,
        }))
    }

    impl Mixer for Silent {
        fn output(&mut self) -> io::Result<Output> {
            Ok(self.0.clone())
        }

        fn set(&mut self, _: &Output, level: f32) -> io::Result<()> {
            self.0.level = level;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    const WIRED: Output = Output {
        index: 1,
        kind: Kind::Wired,
        channels: 2,
        level: 0.4,
    };
    const SPEAKER: Output = Output {
        index: 2,
        kind: Kind::Bluetooth,
        channels: 2,
        level: 0.4,
    };

    fn at(output: Output, level: f32) -> Output {
        Output { level, ..output }
    }

    fn dial(wired: Option<f32>, bluetooth: Option<f32>) -> Dial {
        Dial {
            chosen: Levels { wired, bluetooth },
            ..Dial::new()
        }
    }

    fn set(level: f32) -> Step {
        Step {
            set: Some(level),
            show: None,
        }
    }

    fn show(slider: f32) -> Step {
        Step {
            set: None,
            show: Some(slider),
        }
    }

    #[test]
    fn the_top_of_the_slider_depends_on_the_output() {
        let now = Instant::now();
        for (slider, wired, bluetooth) in [
            (0.0, 0.0, 0.0),
            (0.5, 0.425, 0.5),
            (1.0, 0.85, 1.0),
            (1.7, 0.85, 1.0),
        ] {
            for (output, level) in [(WIRED, wired), (SPEAKER, bluetooth)] {
                let mut dial = dial(None, None);
                dial.moved = Some(slider);
                assert_eq!(dial.look(&output, now).set, Some(level));
                // The output that does this needs no correction later.
                let after = dial.look(&at(output, level), now + SETTLE_NEW);
                assert_eq!(after, Step::default());
            }
        }
        // Set higher by something else.
        assert_eq!(dial(None, None).look(&at(WIRED, 1.2), now), show(1.0));
    }

    #[test]
    fn an_output_that_nobody_has_set_keeps_its_level() {
        let now = Instant::now();
        let mut dial = dial(None, Some(0.3));
        assert_eq!(dial.look(&at(WIRED, 0.34), now), show(0.4));
        assert_eq!(dial.look(&at(WIRED, 0.17), now), show(0.2));
        assert_eq!(
            dial.look(&at(WIRED, 0.17), now + SETTLE_NEW),
            Step::default()
        );
        assert_eq!(dial.chosen.wired, None);
    }

    #[test]
    fn a_loud_speaker_does_not_make_the_headphones_loud() {
        let mut now = Instant::now();
        let mut dial = dial(Some(0.3), Some(0.3));
        dial.look(&at(WIRED, 0.255), now);
        dial.look(&at(SPEAKER, 0.3), now);
        now += SETTLE_NEW;
        dial.look(&at(SPEAKER, 0.3), now);
        // Turned up with its own buttons, and then it is gone.
        assert_eq!(dial.look(&at(SPEAKER, 1.0), now), show(1.0));
        let step = dial.look(&at(WIRED, 0.255), now);
        assert_eq!((step.set, step.show), (Some(0.3 * 0.85), Some(0.3)));
        let expected = Levels {
            wired: Some(0.3),
            bluetooth: Some(1.0),
        };
        assert_eq!(dial.chosen, expected);
    }

    #[test]
    fn a_speaker_that_returns_too_loud_is_turned_down_at_once() {
        let now = Instant::now();
        let mut dial = dial(None, Some(0.3));
        assert_eq!(dial.look(&at(SPEAKER, 0.3), now).set, Some(0.3));
        let loud = at(SPEAKER, 1.0);
        // An old report, perhaps.
        assert_eq!(dial.look(&loud, now), Step::default());
        assert_eq!(dial.next_look(now), Some(now + TOO_LOUD));
        assert_eq!(dial.look(&loud, now + TOO_LOUD), set(0.3));
        // Too quiet can wait until it has settled.
        let quiet = at(SPEAKER, 0.1);
        assert_eq!(dial.look(&quiet, now + 2 * TOO_LOUD), Step::default());
        // If it insists, it is told once more, and after that it wins.
        let later = now + SETTLE_NEW;
        assert_eq!(dial.look(&loud, later), set(0.3));
        assert_eq!(dial.look(&loud, later), Step::default());
        assert_eq!(dial.look(&loud, later + SETTLE), show(1.0));
        assert_eq!(dial.chosen.bluetooth, Some(1.0));
    }

    #[test]
    fn the_buttons_of_the_speaker_move_the_slider() {
        let mut now = Instant::now();
        let mut dial = dial(None, Some(0.4));
        dial.look(&SPEAKER, now);
        now += SETTLE_NEW;
        assert_eq!(dial.look(&at(SPEAKER, 0.39), now), Step::default());
        for slider in [0.46, 0.53] {
            assert_eq!(dial.look(&at(SPEAKER, slider), now), show(slider));
            assert_eq!(dial.chosen.bluetooth, Some(slider));
        }
        // An old report that arrives while the slider moves is not a press on the speaker.
        dial.moved = Some(0.2);
        assert_eq!(dial.look(&at(SPEAKER, 0.53), now), set(0.2));
        assert_eq!(dial.look(&at(SPEAKER, 0.53), now), Step::default());
        assert_eq!(dial.look(&at(SPEAKER, 0.2), now + SETTLE), Step::default());
    }

    /// A system that has no output, or one that remembers its level.
    struct Fake {
        output: Arc<Mutex<Option<Output>>>,
        look: Sender<Command>,
    }

    impl Mixer for Fake {
        fn output(&mut self) -> io::Result<Output> {
            let output = self.output.lock().unwrap();
            output.clone().ok_or_else(|| io::Error::other("no output"))
        }

        fn set(&mut self, _: &Output, level: f32) -> io::Result<()> {
            self.output.lock().unwrap().as_mut().unwrap().level = level;
            Ok(())
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            // As the listener does when it ends.
            let _ = self.look.send(Command::Look);
        }
    }

    #[test]
    fn a_missing_output_is_tried_again_calmly_and_the_level_is_saved() {
        let output = Arc::new(Mutex::new(None));
        let connections = Arc::new(Mutex::new(0));
        let (save, saved) = mpsc::channel();
        let (fake, count) = (output.clone(), connections.clone());
        let connect = move |look: &Sender<Command>| {
            *count.lock().unwrap() += 1;
            Ok(Fake {
                output: fake.clone(),
                look: look.clone(),
            })
        };
        let volume = start_on(connect, |_| {}, save);
        // Moved before anything is known, and it still counts.
        volume.set(0.5);
        volume.start_with(Levels {
            wired: Some(0.2),
            bluetooth: Some(0.3),
        });
        thread::sleep(Duration::from_millis(500));
        assert_eq!(*connections.lock().unwrap(), 1);

        *output.lock().unwrap() = Some(WIRED);
        let change = saved.recv_timeout(RETRY * 3).unwrap();
        assert!(matches!(change, Change::Volume(Kind::Wired, 0.5)));
        assert_eq!(output.lock().unwrap().as_ref().unwrap().level, 0.425);
        assert!(saved.try_recv().is_err());
    }
}
