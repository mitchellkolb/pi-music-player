//! The Speaker pages. Carries out what `chooser` decides, on a thread of its own, because the
//! audio system and the Bluetooth service can take seconds to answer.

use std::{
    collections::HashMap,
    io,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use crate::{
    bluetooth::{Action, Bluetooth, News},
    chooser::{Chooser, Do, Plug, Saved, Sink, View},
    library::Change,
    volume::Kind,
};

/// Reports often come in groups, and searching for speakers makes many of them.
const GATHER_OUTPUTS: Duration = Duration::from_millis(50);
const GATHER_RADIO: Duration = Duration::from_millis(300);
const RETRY: Duration = Duration::from_secs(2);

/// The outputs of the audio system.
trait Outputs: Send {
    /// Every output, and the name of the one in use.
    fn look(&mut self) -> io::Result<(Vec<Sink>, Option<String>)>;
    /// Moves all sound to this output.
    fn choose(&mut self, name: &str) -> io::Result<()>;
}

/// Something that was pressed.
pub enum Press {
    Output(Kind),
    Bluetooth(bool),
    Search(bool),
    Visible(bool),
    /// Speakers are named by their paths.
    Connect(String),
    Disconnect(String),
    /// The Bluetooth page was closed.
    Leave,
}

enum Message {
    Saved(Saved),
    Press(Press),
    Outputs,
    Bluetooth(News),
}

/// The buttons. Every call returns at once.
#[derive(Clone)]
pub struct Speaker(Sender<Message>);

impl Speaker {
    /// Starts with what was chosen last time.
    pub fn start_with(&self, saved: Saved) {
        // The other end only stops when the whole app does.
        let _ = self.0.send(Message::Saved(saved));
    }

    pub fn press(&self, press: Press) {
        let _ = self.0.send(Message::Press(press));
    }
}

/// `show` is told what belongs on the screen whenever that changes.
pub fn start(show: impl FnMut(&View) + Send + 'static, save: Sender<Change>) -> Speaker {
    #[cfg(target_os = "linux")]
    let system = system::System;
    #[cfg(not(target_os = "linux"))]
    let system = pretend::System::default();
    start_on(system, show, save)
}

fn start_on(
    system: impl Connect + Send + 'static,
    show: impl FnMut(&View) + Send + 'static,
    save: Sender<Change>,
) -> Speaker {
    let (sender, messages) = mpsc::channel();
    let news = sender.clone();
    thread::spawn(move || run(&messages, &news, &system, show, &save));
    Speaker(sender)
}

trait Connect {
    /// Both report changes to `news`.
    fn outputs(&self, news: Sender<Message>) -> io::Result<Box<dyn Outputs>>;
    fn bluetooth(&self, news: Sender<Message>) -> io::Result<Box<dyn Bluetooth>>;
}

/// A connection that is made again when it breaks.
struct Line<T: ?Sized> {
    name: &'static str,
    open: Option<Box<T>>,
    /// When to look what there is.
    look_at: Option<Instant>,
    trouble: String,
}

impl<T: ?Sized> Line<T> {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            open: None,
            look_at: Some(Instant::now()),
            trouble: String::new(),
        }
    }

    fn changed(&mut self, gather: Duration) {
        // Without a connection there is nothing to look at before the next attempt.
        if self.open.is_some() {
            self.look_at.get_or_insert(Instant::now() + gather);
        }
    }

    /// Does something with the connection. `None` means that it doesn't work now.
    fn with<R>(
        &mut self,
        connect: impl FnOnce() -> io::Result<Box<T>>,
        action: impl FnOnce(&mut T) -> io::Result<R>,
    ) -> Option<R> {
        let result = match &mut self.open {
            Some(open) => action(open),
            None => connect().and_then(|open| action(self.open.insert(open))),
        };
        result
            .inspect(|_| self.trouble.clear())
            .map_err(|error| {
                let error = error.to_string();
                if self.trouble != error {
                    println!("{}: {error}", self.name);
                    self.trouble = error;
                }
                self.open = None;
                self.look_at = Some(Instant::now() + RETRY);
            })
            .ok()
    }

    fn is_due(&mut self, now: Instant) -> bool {
        self.look_at.take_if(|at| *at <= now).is_some()
    }
}

fn run(
    messages: &Receiver<Message>,
    news: &Sender<Message>,
    system: &impl Connect,
    mut show: impl FnMut(&View),
    save: &Sender<Change>,
) {
    let mut chooser = Chooser::default();
    let mut outputs = Line::<dyn Outputs>::new("outputs");
    let mut bluetooth = Line::<dyn Bluetooth>::new("bluetooth");
    // What the Bluetooth service is still working on.
    let mut waiting: HashMap<u32, (Action, u32)> = HashMap::new();
    let mut shown = View::default();
    let mut next = None;
    loop {
        let at = [next, outputs.look_at, bluetooth.look_at];
        let wait = at.into_iter().flatten().min().map_or(Duration::MAX, |at| {
            at.saturating_duration_since(Instant::now())
        });
        let mut message = match messages.recv_timeout(wait) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let now = Instant::now();
        while let Some(received) = message {
            match received {
                Message::Saved(saved) => chooser.start_with(saved),
                Message::Press(press) => obey(&mut chooser, press, now),
                Message::Outputs => outputs.changed(GATHER_OUTPUTS),
                Message::Bluetooth(News::Look) => bluetooth.changed(GATHER_RADIO),
                Message::Bluetooth(News::Answer(number, answer)) => {
                    if let Some((action, job)) = waiting.remove(&number) {
                        chooser.answered(&action, job, answer, now);
                        bluetooth.changed(GATHER_RADIO);
                    }
                }
            }
            message = messages.try_recv().ok();
        }

        if outputs.is_due(now) {
            let found = outputs.with(|| system.outputs(news.clone()), |open| open.look());
            let (sinks, current) = found.unwrap_or_default();
            chooser.set_outputs(sinks, current.as_deref());
        }
        if bluetooth.is_due(now) {
            let found = bluetooth.with(|| system.bluetooth(news.clone()), |open| open.look());
            if found.is_none() {
                waiting.clear();
            }
            chooser.set_radio(found.flatten(), Instant::now());
        }

        let now = Instant::now();
        for task in chooser.think(now) {
            match task {
                Do::Save(change) => {
                    let _ = save.send(change);
                }
                Do::UseOutput { sink, again } => {
                    let speaker = matches!(sink.plug, Plug::Speaker(_));
                    let kind = if speaker { "a speaker" } else { "the wire" };
                    if !again {
                        println!("outputs: changing to {kind}");
                    }
                    let connect = || system.outputs(news.clone());
                    outputs.with(connect, |open| open.choose(&sink.name));
                }
                Do::Bluetooth(action, job) => {
                    // Whoever this lets in has to be known before the action begins.
                    let guests = chooser.guests();
                    let connect = || system.bluetooth(news.clone());
                    let number = bluetooth.with(connect, |open| {
                        open.allow(guests);
                        open.start(&action)
                    });
                    match number {
                        Some(number) => {
                            waiting.insert(number, (action, job));
                        }
                        // The next look finds out what is wrong.
                        None => chooser.set_radio(None, now),
                    }
                }
            }
        }
        if let Some(open) = &mut bluetooth.open {
            open.allow(chooser.guests());
        }
        let view = chooser.view(now);
        if view != shown {
            show(&view);
            shown = view;
        }
        next = chooser.next(now);
    }
}

fn obey(chooser: &mut Chooser, press: Press, now: Instant) {
    match press {
        Press::Output(output) => chooser.choose(output, now),
        Press::Bluetooth(on) => chooser.switch(on),
        Press::Search(on) => chooser.search(on, now),
        Press::Visible(on) => chooser.show_player(on, now),
        Press::Connect(path) => chooser.connect(&path, now),
        Press::Disconnect(path) => chooser.disconnect(&path, now),
        Press::Leave => chooser.leave_page(),
    }
}

/// The real ones.
#[cfg(target_os = "linux")]
mod system {
    use std::{ffi::CString, io, sync::mpsc::Sender};

    use pulseaudio::protocol::{
        Command as Request, Props, ServerInfo, SinkInfoList, SubscriptionMask,
    };

    use super::{Connect, Message, Outputs};
    use crate::{
        bluetooth::{self, Bluetooth},
        chooser::{Plug, Sink, plug},
        pulse::Pulse,
    };

    pub struct System;

    impl Connect for System {
        fn outputs(&self, news: Sender<Message>) -> io::Result<Box<dyn Outputs>> {
            let pulse = Pulse::open(
                c"Pi Music Player outputs",
                SubscriptionMask::SINK | SubscriptionMask::SERVER,
                move || news.send(Message::Outputs).is_ok(),
            )?;
            Ok(Box::new(pulse))
        }

        fn bluetooth(&self, news: Sender<Message>) -> io::Result<Box<dyn Bluetooth>> {
            bluetooth::connect(move |about| news.send(Message::Bluetooth(about)).is_ok())
        }
    }

    impl Outputs for Pulse {
        fn look(&mut self) -> io::Result<(Vec<Sink>, Option<String>)> {
            let server: ServerInfo = self.ask(&Request::GetServerInfo)?;
            let sinks: SinkInfoList = self.ask(&Request::GetSinkInfoList)?;
            let sinks = sinks
                .into_iter()
                .map(|sink| Sink {
                    name: sink.name.to_string_lossy().into_owned(),
                    plug: describe(&sink.props),
                })
                .collect();
            let current = server.default_sink_name;
            Ok((
                sinks,
                current.map(|name| name.to_string_lossy().into_owned()),
            ))
        }

        fn choose(&mut self, name: &str) -> io::Result<()> {
            let name = CString::new(name).map_err(io::Error::other)?;
            self.tell(&Request::SetDefaultSink(name))
        }
    }

    fn describe(props: &Props) -> Plug {
        plug(|name| {
            let name = CString::new(name).ok()?;
            let value = props.get_bytes(name)?;
            let text = String::from_utf8_lossy(value);
            Some(text.trim_end_matches('\0').to_owned())
        })
    }
}

/// For development away from the Pi, and for the tests: speakers that don't exist.
#[cfg(any(test, not(target_os = "linux")))]
mod pretend {
    use std::{
        io,
        sync::{Arc, Mutex, mpsc::Sender},
        thread,
        time::Duration,
    };

    use super::{Connect, Message, Outputs};
    use crate::{
        bluetooth::{Action, Bluetooth, Device, Guests, News, Radio, Trouble},
        chooser::{Plug, Sink},
    };

    #[derive(Clone, Default)]
    pub struct System(Arc<Mutex<World>>);

    struct World {
        radio: Radio,
        current: String,
        answers: u32,
    }

    impl Default for World {
        fn default() -> Self {
            let device = |name: &str, paired| Device {
                path: name.to_owned(),
                address: name.to_owned(),
                name: Some(name.to_owned()),
                paired,
                trusted: paired,
                connected: false,
                can_play: true,
            };
            let long = "Portable speaker with a remarkably long name, second edition";
            Self {
                radio: Radio {
                    on: true,
                    devices: vec![
                        device("Kitchen speaker", true),
                        device(long, true),
                        device("Headphones", false),
                        device("Speaker that is switched off", false),
                    ],
                },
                current: "jack".into(),
                answers: 0,
            }
        }
    }

    impl World {
        fn change(&mut self, action: &Action) -> Result<(), Trouble> {
            let mut edit = |path: &str, change: &dyn Fn(&mut Device)| {
                if path.contains("off") {
                    return Err(Trouble::NoAnswer);
                }
                let devices = self.radio.devices.iter_mut();
                devices
                    .filter(|device| device.path == path)
                    .for_each(change);
                Ok(())
            };
            match action {
                Action::Power(on) => {
                    self.radio.on = *on;
                    for device in &mut self.radio.devices {
                        device.connected = false;
                    }
                    Ok(())
                }
                Action::Pair(path) => edit(path, &|device| device.paired = true),
                Action::Trust(path) => edit(path, &|device| device.trusted = true),
                Action::Connect(path) => edit(path, &|device| device.connected = true),
                Action::Disconnect(path) => edit(path, &|device| device.connected = false),
                Action::Forget(path) => edit(path, &|device| device.paired = false),
                Action::Search(_) | Action::Visible(_) | Action::CancelPairing(_) => Ok(()),
            }
        }
    }

    struct Line(System, Sender<Message>);

    impl Connect for System {
        fn outputs(&self, news: Sender<Message>) -> io::Result<Box<dyn Outputs>> {
            Ok(Box::new(Line(self.clone(), news)))
        }

        fn bluetooth(&self, news: Sender<Message>) -> io::Result<Box<dyn Bluetooth>> {
            Ok(Box::new(Line(self.clone(), news)))
        }
    }

    impl Outputs for Line {
        fn look(&mut self) -> io::Result<(Vec<Sink>, Option<String>)> {
            let world = self.0.0.lock().unwrap();
            let mut sinks = vec![Sink {
                name: "jack".into(),
                plug: Plug::Jack,
            }];
            for device in world.radio.devices.iter().filter(|device| device.connected) {
                sinks.push(Sink {
                    name: device.path.clone(),
                    plug: Plug::Speaker(device.address.clone()),
                });
            }
            let there = sinks.iter().any(|sink| sink.name == world.current);
            let current = if there { &world.current } else { "jack" };
            Ok((sinks, Some(current.to_owned())))
        }

        fn choose(&mut self, name: &str) -> io::Result<()> {
            self.0.0.lock().unwrap().current = name.to_owned();
            let _ = self.1.send(Message::Outputs);
            Ok(())
        }
    }

    impl Bluetooth for Line {
        fn look(&mut self) -> io::Result<Option<Radio>> {
            Ok(Some(self.0.0.lock().unwrap().radio.clone()))
        }

        fn start(&mut self, action: &Action) -> io::Result<u32> {
            let (world, news, action) = (self.0.0.clone(), self.1.clone(), action.clone());
            let number = {
                let mut world = world.lock().unwrap();
                world.answers += 1;
                world.answers
            };
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(1));
                let answer = world.lock().unwrap().change(&action);
                let _ = news.send(Message::Bluetooth(News::Answer(number, answer)));
                let _ = news.send(Message::Bluetooth(News::Look));
                let _ = news.send(Message::Outputs);
            });
            Ok(number)
        }

        fn allow(&mut self, _: Guests) {}
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn wait_for(views: &Receiver<View>, wanted: impl Fn(&View) -> bool) -> View {
        loop {
            let view = views.recv_timeout(Duration::from_secs(10)).unwrap();
            if wanted(&view) {
                return view;
            }
        }
    }

    #[test]
    fn a_speaker_is_found_connected_and_disconnected() {
        let (save, saved) = mpsc::channel();
        let (show, views) = mpsc::channel();
        let show = move |view: &View| show.send(view.clone()).unwrap();
        let speaker = start_on(pretend::System::default(), show, save);
        speaker.start_with(Saved::default());
        let state = |view: &View, name: &str| {
            let mut rows = view.speakers.iter();
            rows.find(|row| row.name == name)
                .map(|row| row.state.clone())
        };
        wait_for(&views, |view| {
            view.bluetooth_on && state(view, "Headphones").is_none()
        });
        speaker.press(Press::Search(true));
        wait_for(&views, |view| {
            state(view, "Headphones").as_deref() == Some("New")
        });
        speaker.press(Press::Connect("Headphones".into()));
        let view = wait_for(&views, |view| {
            view.speaker_in_use && !view.busy && view.speaker == "Headphones"
        });
        assert!(view.bluetooth_chosen && !view.searching);
        assert_eq!(state(&view, "Headphones").as_deref(), Some("Connected"));
        speaker.press(Press::Disconnect("Headphones".into()));
        wait_for(&views, |view| view.missing && !view.speaker_in_use);
        let saved: Vec<Change> = saved.try_iter().collect();
        let expected = [
            Change::Output(Kind::Bluetooth),
            Change::Speaker("Headphones".into()),
        ];
        assert_eq!(saved, expected);
    }

    /// Neither service is running.
    struct Nothing(Arc<Mutex<Vec<&'static str>>>);

    impl Connect for Nothing {
        fn outputs(&self, _: Sender<Message>) -> io::Result<Box<dyn Outputs>> {
            self.0.lock().unwrap().push("outputs");
            Err(io::Error::other("not running"))
        }

        fn bluetooth(&self, _: Sender<Message>) -> io::Result<Box<dyn Bluetooth>> {
            self.0.lock().unwrap().push("bluetooth");
            Err(io::Error::other("not running"))
        }
    }

    #[test]
    fn missing_services_are_tried_again_calmly() {
        let tried = Arc::new(Mutex::new(Vec::new()));
        let (save, _saved) = mpsc::channel();
        let speaker = start_on(Nothing(tried.clone()), |_| {}, save);
        speaker.start_with(Saved {
            output: Some(Kind::Bluetooth),
            ..Saved::default()
        });
        for _ in 0..20 {
            speaker.press(Press::Search(true));
            speaker.press(Press::Output(Kind::Bluetooth));
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*tried.lock().unwrap(), ["outputs", "bluetooth"]);
        thread::sleep(RETRY);
        assert_eq!(tried.lock().unwrap().len(), 4);
    }
}
