//! The Wi-Fi pages. Carries out what `joiner` decides, on a thread of its own, because the
//! network service can take seconds to answer.

use std::{
    collections::HashMap,
    io,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use crate::{
    joiner::{End, Joiner, View},
    line::Line,
    network::{Action, Network, News, Password},
};

/// Reports often come in groups.
const GATHER: Duration = Duration::from_millis(200);

/// Something that was pressed. Networks are named by their keys.
#[derive(Debug)]
pub enum Press {
    /// The list was opened or closed.
    Page(bool),
    ClearMessage,
    Search,
    SwitchOn,
    /// One that is saved.
    Connect(String),
    /// One without a password.
    JoinOpen(String),
    Join(String, Password),
    Cancel,
    Forget(String),
}

enum Message {
    Press(Press),
    Network(News),
}

/// The buttons. Every call returns at once.
#[derive(Clone)]
pub struct Wifi(Sender<Message>);

impl Wifi {
    pub fn press(&self, press: Press) {
        // The other end only stops when the whole app does.
        let _ = self.0.send(Message::Press(press));
    }
}

/// `show` is told what belongs on the screen whenever that changes, and when an attempt ends.
pub fn start(show: impl FnMut(&View, Option<End>) + Send + 'static) -> Wifi {
    #[cfg(target_os = "linux")]
    let connect = |news: Sender<Message>| {
        crate::network::connect(move |about| news.send(Message::Network(about)).is_ok())
    };
    #[cfg(not(target_os = "linux"))]
    let connect = pretend::Air::default().connect();
    start_on(connect, show)
}

fn start_on(
    connect: impl Fn(Sender<Message>) -> io::Result<Box<dyn Network>> + Send + 'static,
    show: impl FnMut(&View, Option<End>) + Send + 'static,
) -> Wifi {
    let (sender, messages) = mpsc::channel();
    let news = sender.clone();
    thread::spawn(move || run(&messages, &news, connect, show));
    Wifi(sender)
}

fn run(
    messages: &Receiver<Message>,
    news: &Sender<Message>,
    connect: impl Fn(Sender<Message>) -> io::Result<Box<dyn Network>>,
    mut show: impl FnMut(&View, Option<End>),
) {
    let mut joiner = Joiner::default();
    let mut network = Line::<dyn Network>::new("wifi");
    // What the network service is still working on.
    let mut waiting: HashMap<u32, (Action, u32)> = HashMap::new();
    let mut shown = None;
    let mut looked = Instant::now();
    loop {
        let now = Instant::now();
        let fresh = network.open.is_some().then(|| looked + joiner.freshness());
        let at = [joiner.next(now), network.look_at, fresh];
        let wait = at
            .into_iter()
            .flatten()
            .min()
            .map_or(Duration::MAX, |at| at.saturating_duration_since(now));
        let mut message = match messages.recv_timeout(wait) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let now = Instant::now();
        while let Some(received) = message {
            match received {
                Message::Press(press) => {
                    obey(&mut joiner, press, now);
                    // The page may already show something else.
                    shown = None;
                }
                Message::Network(News::Look) => network.changed(GATHER),
                Message::Network(News::Sign(sign)) => joiner.heard(sign, now),
                Message::Network(News::Step(adapter, step)) => {
                    joiner.step(&adapter, step, now);
                    network.changed(GATHER);
                }
                Message::Network(News::Answer(number, answer)) => {
                    if let Some((action, job)) = waiting.remove(&number) {
                        joiner.answered(&action, job, answer, now);
                        network.changed(GATHER);
                    }
                }
            }
            message = messages.try_recv().ok();
        }

        let stale = network.open.is_some() && now >= looked + joiner.freshness();
        if network.is_due(now) || stale {
            network.look_at = None;
            let found = network.with(|| connect(news.clone()), |open| open.look());
            if found.is_none() {
                waiting.clear();
            }
            looked = Instant::now();
            joiner.set_radio(found.flatten(), looked);
        }

        let now = Instant::now();
        for (action, job) in joiner.think(now) {
            let number = network.with(|| connect(news.clone()), |open| open.start(&action));
            match number {
                Some(0) => {}
                Some(number) => {
                    waiting.insert(number, (action, job));
                }
                // The next look finds out what is wrong.
                None => joiner.set_radio(None, now),
            }
        }
        let (view, end) = (joiner.view(), joiner.take_end());
        if shown.as_ref() != Some(&view) || end.is_some() {
            show(&view, end);
            shown = Some(view);
        }
    }
}

fn obey(joiner: &mut Joiner, press: Press, now: Instant) {
    match press {
        Press::Page(open) => joiner.open_page(open, now),
        Press::ClearMessage => joiner.clear_message(),
        Press::Search => joiner.search(now),
        Press::SwitchOn => joiner.switch_on(),
        Press::Connect(key) => joiner.connect(&key, now),
        Press::JoinOpen(key) => joiner.join_open(&key, now),
        Press::Join(key, password) => joiner.join(&key, password, now),
        Press::Cancel => joiner.cancel(now),
        Press::Forget(key) => joiner.forget(&key, now),
    }
}

/// For development away from the Pi, and for the tests: networks that don't exist. The password
/// of all of them is "password".
#[cfg(any(test, not(target_os = "linux")))]
mod pretend {
    use std::{
        io,
        sync::{Arc, Mutex, mpsc::Sender},
        thread,
        time::Duration,
    };

    use super::Message;
    use crate::network::{
        Action, Active, Adapter, Entry, Lock, Name, Network, News, Point, Profile, Radio, Refused,
        Sign, Step,
    };

    #[derive(Clone)]
    pub struct Air {
        pub world: Arc<Mutex<World>>,
        /// How long everything takes.
        pub pace: Duration,
    }

    pub struct World {
        pub radio: Radio,
        /// Every action that was asked for.
        pub done: Vec<Action>,
    }

    impl Default for Air {
        fn default() -> Self {
            let point = |name: &str, lock, strength| Point {
                name: Name(name.into()),
                lock,
                wpa3: lock == Lock::Wpa3,
                strength,
                seen: None,
            };
            let home = Profile {
                path: "/home".into(),
                id: "home".into(),
                name: Name("Home".into()),
                lock: Lock::Password,
                saved: true,
            };
            let radio = Radio {
                on: true,
                cable: false,
                adapter: Some(Adapter {
                    path: "/adapter".into(),
                    active: Some(Active {
                        profile: home.path.clone(),
                        ready: true,
                        strength: 82,
                    }),
                    searched: 0,
                    points: vec![
                        point("Far away", Lock::Password, 12),
                        point("Guests", Lock::Open, 61),
                        point("Home", Lock::Password, 82),
                        point("Without an address", Lock::Password, 48),
                        point("Café ☕ upstairs", Lock::Wpa3, 70),
                        point("Office", Lock::Enterprise, 55),
                        point("Router from long ago", Lock::Wep, 33),
                        point("WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW", Lock::Password, 40),
                        point("", Lock::Password, 90),
                    ],
                }),
                profiles: vec![home],
            };
            Self {
                world: Arc::new(Mutex::new(World {
                    radio,
                    done: Vec::new(),
                })),
                pace: Duration::from_millis(700),
            }
        }
    }

    impl Air {
        pub fn connect(
            &self,
        ) -> impl Fn(Sender<Message>) -> io::Result<Box<dyn Network>> + Send + 'static {
            let air = self.clone();
            move |news| Ok(Box::new(Line(air.clone(), news)) as Box<dyn Network>)
        }

        fn change(&self, action: &Action, tell: &impl Fn(News)) {
            let edit = |change: &dyn Fn(&mut Adapter, &mut Vec<Profile>)| {
                let mut world = self.world.lock().unwrap();
                let radio = &mut world.radio;
                change(radio.adapter.as_mut().unwrap(), &mut radio.profiles);
            };
            match action {
                Action::Power(on) => self.world.lock().unwrap().radio.on = *on,
                Action::Search => edit(&|adapter, _| adapter.searched += 1),
                Action::Try(entry) => {
                    let profile = Profile {
                        path: format!("/{}", entry.id),
                        id: entry.id.clone(),
                        name: entry.name.clone(),
                        lock: entry.lock,
                        saved: false,
                    };
                    edit(&|_, profiles| profiles.push(profile.clone()));
                    self.join(&profile.path, tell, trouble(entry));
                }
                Action::Use(path) => self.join(path, tell, None),
                Action::Save { path, .. } => edit(&|_, profiles| {
                    let mut profiles = profiles.iter_mut();
                    if let Some(profile) = profiles.find(|profile| profile.path == *path) {
                        profile.saved = true;
                    }
                }),
                Action::Forget { path, .. } => edit(&|adapter, profiles| {
                    profiles.retain(|profile| profile.path != *path);
                    adapter.active.take_if(|active| active.profile == *path);
                }),
            }
        }

        fn join(&self, path: &str, tell: &impl Fn(News), trouble: Option<(u32, Sign)>) {
            let step = |step| {
                tell(News::Step("/adapter".into(), step));
                thread::sleep(self.pace);
            };
            let set = |active: Option<bool>| {
                let mut world = self.world.lock().unwrap();
                world.radio.adapter.as_mut().unwrap().active = active.map(|ready| Active {
                    profile: path.to_owned(),
                    ready,
                    strength: 70,
                });
            };
            set(Some(false));
            step(Step::Begun);
            if trouble.is_none_or(|(reason, _)| reason == 5) {
                step(Step::Address);
            }
            if let Some((reason, sign)) = trouble {
                tell(News::Sign(sign));
                set(None);
                step(Step::Failed(reason));
            } else {
                set(Some(true));
            }
        }
    }

    fn trouble(entry: &Entry) -> Option<(u32, Sign)> {
        let wrong = entry.lock.needs_password() && entry.password.0 != "password";
        match entry.name.text().as_str() {
            "Far away" => Some((53, Sign::Silent)),
            "Without an address" => Some((5, Sign::Near)),
            _ if wrong && entry.lock == Lock::Wpa3 => Some((53, Sign::Refused)),
            _ if wrong => Some((7, Sign::Near)),
            _ => None,
        }
    }

    struct Line(Air, Sender<Message>);

    impl Network for Line {
        fn look(&mut self) -> io::Result<Option<Radio>> {
            Ok(Some(self.0.world.lock().unwrap().radio.clone()))
        }

        fn start(&mut self, action: &Action) -> io::Result<u32> {
            let number = {
                let mut world = self.0.world.lock().unwrap();
                world.done.push(action.clone());
                world.done.len() as u32
            };
            let (air, news, action) = (self.0.clone(), self.1.clone(), action.clone());
            thread::spawn(move || {
                let tell = |about| {
                    let _ = news.send(Message::Network(about));
                };
                let wrong = matches!(&action, Action::Try(entry) if entry.name.0.is_empty());
                tell(News::Answer(
                    number,
                    if wrong { Err(Refused) } else { Ok(()) },
                ));
                thread::sleep(air.pace);
                air.change(&action, &tell);
                tell(News::Look);
            });
            Ok(number)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::network::{Lock, Name};

    type Views = Receiver<(View, Option<End>)>;

    fn air() -> pretend::Air {
        pretend::Air {
            pace: Duration::from_millis(20),
            ..pretend::Air::default()
        }
    }

    fn start(air: &pretend::Air) -> (Wifi, Views) {
        let (show, views) = mpsc::channel();
        let show = move |view: &View, end| {
            let _ = show.send((view.clone(), end));
        };
        (start_on(air.connect(), show), views)
    }

    fn wait_for(views: &Views, wanted: impl Fn(&View, &Option<End>) -> bool) -> View {
        loop {
            let (view, end) = views.recv_timeout(Duration::from_secs(10)).unwrap();
            if wanted(&view, &end) {
                return view;
            }
        }
    }

    #[test]
    fn a_network_is_joined_after_a_wrong_password_and_forgotten_again() {
        let air = air();
        let (wifi, views) = start(&air);
        let name = "Café ☕ upstairs";
        let key = Name(name.into()).key();
        wait_for(&views, |view, _| view.network == "Home");
        let password = |text: &str| Password(text.into());

        wifi.press(Press::Join(key.clone(), password("wrong password")));
        // The second tap comes too late.
        wifi.press(Press::Join(key.clone(), password("password")));
        wait_for(&views, |view, _| view.busy);
        let view = wait_for(&views, |view, _| !view.busy);
        assert!(
            view.message.starts_with("Wrong password"),
            "{}",
            view.message
        );
        wait_for(&views, |view, _| view.network == "Home");
        assert_eq!(air.world.lock().unwrap().radio.profiles.len(), 1);

        wifi.press(Press::Join(key.clone(), password("password")));
        let view = wait_for(&views, |_, end| *end == Some(End::Joined));
        assert_eq!(view.network, name);
        let view = wait_for(&views, |view, _| view.rows.iter().any(|row| row.ours));
        assert!(view.rows[0].connected && view.rows[0].key == key);

        wifi.press(Press::Forget(key));
        wait_for(&views, |view, _| {
            view.network.is_empty() && !view.rows.iter().any(|row| row.ours)
        });
        let world = air.world.lock().unwrap();
        let tried = world
            .done
            .iter()
            .filter(|one| matches!(one, Action::Try(_)));
        assert_eq!(tried.count(), 2);
        assert_eq!(world.radio.profiles[0].lock, Lock::Password);
    }

    /// The page shows "Connecting…" by itself, so it has to hear when nothing came of it.
    #[test]
    fn every_press_is_answered() {
        let (wifi, views) = start(&air());
        wait_for(&views, |view, _| !view.rows.is_empty());
        for _ in 0..2 {
            wifi.press(Press::Join("not there".into(), Password::default()));
            let view = wait_for(&views, |view, _| !view.message.is_empty());
            assert!(!view.busy);
        }
    }

    #[test]
    fn a_missing_service_is_tried_again_calmly() {
        let tried = Arc::new(Mutex::new(0));
        let count = tried.clone();
        let connect = move |_| {
            *count.lock().unwrap() += 1;
            Err(io::Error::other("not running"))
        };
        let wifi = start_on(connect, |_, _| {});
        for _ in 0..20 {
            wifi.press(Press::Page(true));
            wifi.press(Press::Search);
            wifi.press(Press::Connect("x".into()));
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(*tried.lock().unwrap(), 1);
        thread::sleep(crate::line::RETRY);
        assert_eq!(*tried.lock().unwrap(), 2);
    }
}
