//! Finds, pairs and connects Bluetooth speakers.
//!
//! This part only does what it is told. `chooser` decides what that is.

use std::{io, time::Instant};

/// The Bluetooth part of the device.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Radio {
    pub on: bool,
    pub devices: Vec<Device>,
}

/// Something that was paired before, or that is near now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Device {
    /// What the Bluetooth service calls it.
    pub path: String,
    /// Never changes, so this is what gets remembered. It stays out of the log.
    pub address: String,
    /// Unknown until the device has told it.
    pub name: Option<String>,
    pub paired: bool,
    /// May connect without anybody being asked.
    pub trusted: bool,
    pub connected: bool,
    pub can_play: bool,
}

/// Devices are named by their paths.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Power(bool),
    Search(bool),
    /// Lets other devices find this one and pair with it, or ends that.
    Visible(bool),
    Pair(String),
    CancelPairing(String),
    Trust(String),
    Connect(String),
    Disconnect(String),
    /// Ends the pairing for good.
    Forget(String),
}

/// The Bluetooth service. Nothing here waits for a speaker.
pub trait Bluetooth: Send {
    /// `None` while there is no Bluetooth.
    fn look(&mut self) -> io::Result<Option<Radio>>;
    /// Begins to do something. The answer comes later, with the number that this returns.
    fn start(&mut self, action: &Action) -> io::Result<u32>;
    fn allow(&mut self, guests: Guests);
}

pub type Answer = Result<(), Trouble>;

pub enum News {
    /// Something may be different.
    Look,
    Answer(u32, Answer),
}

/// How long the player can be found by others. The Bluetooth service ends it by itself, so that
/// it also ends if the player stops.
pub const VISIBLE_SECONDS: u32 = 180;

/// Why something didn't work, as far as it helps to know.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trouble {
    NoAnswer,
    NotPaired,
    /// It no longer has the key from when it was paired. That is certain, because a pairing is
    /// given up for it.
    Forgotten,
    CannotPlay,
    Gone,
    Off,
    Busy,
    Other,
}

impl Trouble {
    /// The Bluetooth service gives nearly everything the same name, and the reason as text.
    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
    fn new(name: &str, reason: &str) -> Self {
        let name = name.rsplit('.').next().unwrap_or_default();
        let has = |words: &[&str]| words.iter().any(|word| reason.contains(word));
        match name {
            "UnknownObject" | "UnknownMethod" | "DoesNotExist" => Trouble::Gone,
            "NotReady" | "Blocked" => Trouble::Off,
            "InProgress" => Trouble::Busy,
            "AuthenticationFailed" => Trouble::Forgotten,
            // Cancelled, rejected or timed out. The key may still be fine.
            _ if name.starts_with("Authentication") => Trouble::NotPaired,
            _ if reason == "br-connection-key-missing" => Trouble::Forgotten,
            _ if has(&["key-missing", "refused"]) => Trouble::NotPaired,
            _ if has(&["not-powered"]) => Trouble::Off,
            _ if has(&["busy", "In Progress", "in progress"]) => Trouble::Busy,
            _ if has(&["profile-unavailable", "not-supported"]) => Trouble::CannotPlay,
            _ if name == "ConnectionAttemptFailed"
                || name == "NoReply"
                || has(&["timeout", "Timeout", "Host is down", "abort"]) =>
            {
                Trouble::NoAnswer
            }
            _ => Trouble::Other,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Trouble::NoAnswer => "No answer. Is it switched on and near?",
            Trouble::NotPaired => "It refused. Put it in pairing mode and try again.",
            Trouble::Forgotten => "It has forgotten this player. Put it in pairing mode.",
            Trouble::CannotPlay => "It can't play this player's music.",
            Trouble::Gone => "It's no longer there. Press Pair to search again.",
            Trouble::Off => "Bluetooth is off.",
            Trouble::Busy => "Bluetooth is busy. Try again in a moment.",
            Trouble::Other => "It didn't work. Try again.",
        }
    }
}

/// Bluetooth's number for "can receive music".
const MUSIC_RECEIVER: &str = "0000110b-0000-1000-8000-00805f9b34fb";

/// Tells speakers and headphones from phones, watches and televisions. `services` may still be
/// incomplete for a device that was never connected, so its class counts too.
#[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
fn can_play<S: AsRef<str>>(class: Option<u32>, services: &[S], paired: bool) -> bool {
    let receives = services
        .iter()
        .any(|service| service.as_ref().eq_ignore_ascii_case(MUSIC_RECEIVER));
    let class = class.unwrap_or(0);
    let (major, minor) = (class >> 8 & 0x1f, class >> 2 & 0x3f);
    match (major, minor) {
        // Computers, phones, and screens such as televisions. Many can receive music too, but
        // nobody looks for them here, and they may belong to the neighbours.
        (1 | 2, _) | (4, 14 | 15) => false,
        // Headset, hands-free, loudspeaker, headphones, portable, car, hi-fi.
        (4, 1 | 2 | 5 | 6 | 7 | 8 | 10) => receives || !paired,
        _ => receives,
    }
}

/// Who may pair and connect without having been trusted before.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Guests {
    /// Somebody made the player visible, so any speaker may until then.
    pub until: Option<Instant>,
    /// The speaker that is being paired or connected from the screen.
    pub speaker: Option<String>,
}

impl Guests {
    /// `service` is what the device wants to use. Without one, it wants to pair.
    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
    fn welcome(&self, device: &Device, service: Option<&str>, now: Instant) -> bool {
        let invited = self.speaker.as_ref() == Some(&device.path)
            || (self.until.is_some_and(|until| now < until) && device.can_play);
        // Music in either role, and the buttons on a speaker.
        let known = service.is_none_or(|service| {
            matches!(
                service
                    .to_ascii_lowercase()
                    .strip_suffix("-0000-1000-8000-00805f9b34fb"),
                Some("0000110a" | "0000110b" | "0000110c" | "0000110d" | "0000110e" | "0000110f")
            )
        });
        invited && known
    }
}

#[cfg(target_os = "linux")]
pub use bluez::connect;

/// Talks to the system's Bluetooth service over D-Bus.
#[cfg(target_os = "linux")]
mod bluez {
    use std::{
        collections::HashMap,
        io,
        sync::{Arc, Mutex, MutexGuard},
        thread,
        time::{Duration, Instant},
    };

    use zbus::{
        Message,
        blocking::{Connection, MessageIterator, connection::Builder},
        message::Type,
        zvariant::{DynamicType, ObjectPath, OwnedObjectPath, OwnedValue, Value},
    };

    use super::{
        Action, Bluetooth, Device, Guests, News, Radio, Trouble, VISIBLE_SECONDS, can_play,
    };

    const SERVICE: &str = "org.bluez";
    const ADAPTER: &str = "org.bluez.Adapter1";
    const DEVICE: &str = "org.bluez.Device1";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const AGENT: &str = "/pi_music_player/agent";
    /// How long the service may take to say what there is.
    const PATIENCE: Duration = Duration::from_secs(5);

    type Properties = HashMap<String, OwnedValue>;
    type Objects = HashMap<OwnedObjectPath, HashMap<String, Properties>>;

    pub struct Bluez {
        connection: Connection,
        guests: Arc<Mutex<Guests>>,
        adapter: Option<OwnedObjectPath>,
        /// The running service that knows the agent.
        registered_with: Option<String>,
        /// Whether the service lets anything pair.
        pairable: bool,
    }

    /// `news` is called on a thread of its own, until it returns false or the connection ends.
    pub fn connect(news: impl Fn(News) -> bool + Send + 'static) -> io::Result<Box<dyn Bluetooth>> {
        let guests = Arc::new(Mutex::new(Guests::default()));
        let connection = Builder::system()
            .and_then(|builder| builder.serve_at(AGENT, Agent(guests.clone())))
            .and_then(|builder| builder.method_timeout(PATIENCE).build())
            .map_err(failed)?;
        // Built before anything can fail, so that the thread ends with it.
        let bluez = Bluez {
            connection,
            guests,
            adapter: None,
            registered_with: None,
            pairable: false,
        };
        let messages = MessageIterator::from(&bluez.connection);
        thread::spawn(move || {
            let mut trouble = String::new();
            for message in messages {
                let Ok(message) = message else { break };
                let header = message.header();
                let about = match message.message_type() {
                    Type::Signal => News::Look,
                    Type::MethodReturn => match header.reply_serial() {
                        Some(number) => News::Answer(number.get(), Ok(())),
                        None => continue,
                    },
                    Type::Error => match (header.reply_serial(), header.error_name()) {
                        (Some(number), Some(name)) => {
                            let reason: String = message.body().deserialize().unwrap_or_default();
                            let answer = answer(name, &reason);
                            // A speaker that is switched off fails in the same way for hours.
                            if answer.is_err() && trouble != reason {
                                // Addresses stay out of the log.
                                let private = reason.contains(['/', ':']);
                                println!(
                                    "bluetooth: {name} {}",
                                    if private { "" } else { &reason }
                                );
                                trouble = reason;
                            }
                            News::Answer(number.get(), answer)
                        }
                        _ => continue,
                    },
                    Type::MethodCall => continue,
                };
                if !news(about) {
                    return;
                }
            }
            news(News::Look);
        });
        for rule in [
            "type='signal',sender='org.bluez'",
            "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.bluez'",
        ] {
            bluez.bus("AddMatch", rule).map_err(failed)?;
        }
        Ok(Box::new(bluez))
    }

    impl Drop for Bluez {
        fn drop(&mut self) {
            // Ends the listener.
            let _ = self.connection.clone().close();
        }
    }

    /// Asking for what is already the case is no trouble.
    fn answer(name: &str, reason: &str) -> super::Answer {
        if name.ends_with(".AlreadyConnected")
            || name.ends_with(".AlreadyExists")
            || reason.contains("already-connected")
        {
            return Ok(());
        }
        Err(Trouble::new(name, reason))
    }

    impl Bluez {
        /// Asks D-Bus itself.
        fn bus(&self, method: &str, text: &str) -> zbus::Result<Message> {
            let bus = Some("org.freedesktop.DBus");
            self.connection
                .call_method(bus, "/org/freedesktop/DBus", bus, method, &text)
        }

        /// Offers to answer questions about pairing. A player has no keyboard, so speakers don't
        /// ask for a number.
        fn register_agent(&self) -> zbus::Result<()> {
            let agent = ObjectPath::try_from(AGENT)?;
            let manager = Some("org.bluez.AgentManager1");
            let place = "/org/bluez";
            let about = (&agent, "NoInputNoOutput");
            self.connection
                .call_method(Some(SERVICE), place, manager, "RegisterAgent", &about)?;
            self.connection.call_method(
                Some(SERVICE),
                place,
                manager,
                "RequestDefaultAgent",
                &agent,
            )?;
            Ok(())
        }

        fn send(
            &self,
            path: &str,
            interface: &str,
            method: &str,
            body: &(impl serde::Serialize + DynamicType),
        ) -> zbus::Result<u32> {
            let message = Message::method_call(path, method)?
                .destination(SERVICE)?
                .interface(interface)?
                .build(body)?;
            self.connection.send(&message)?;
            Ok(message.primary_header().serial_num().get())
        }

        fn set(
            &self,
            path: &str,
            interface: &str,
            name: &str,
            value: impl Into<Value<'static>>,
        ) -> zbus::Result<u32> {
            self.send(path, PROPERTIES, "Set", &(interface, name, value.into()))
        }

        fn send_action(&self, action: &Action) -> zbus::Result<u32> {
            let adapter = self.adapter.as_ref().map_or("/", |path| path.as_str());
            match action {
                Action::Power(on) => self.set(adapter, ADAPTER, "Powered", *on),
                Action::Search(true) => {
                    // Speakers use classic Bluetooth. Most of the rest near a home doesn't.
                    let filter = HashMap::from([("Transport", Value::from("bredr"))]);
                    self.send(adapter, ADAPTER, "SetDiscoveryFilter", &filter)?;
                    self.send(adapter, ADAPTER, "StartDiscovery", &())
                }
                Action::Search(false) => self.send(adapter, ADAPTER, "StopDiscovery", &()),
                Action::Visible(on) => {
                    self.set(adapter, ADAPTER, "DiscoverableTimeout", VISIBLE_SECONDS)?;
                    self.set(adapter, ADAPTER, "Discoverable", *on)
                }
                Action::Pair(path) => self.send(path, DEVICE, "Pair", &()),
                Action::CancelPairing(path) => self.send(path, DEVICE, "CancelPairing", &()),
                Action::Trust(path) => self.set(path, DEVICE, "Trusted", true),
                Action::Connect(path) => self.send(path, DEVICE, "Connect", &()),
                Action::Disconnect(path) => self.send(path, DEVICE, "Disconnect", &()),
                Action::Forget(path) => {
                    let device = ObjectPath::try_from(path.as_str())?;
                    self.send(adapter, ADAPTER, "RemoveDevice", &device)
                }
            }
        }
    }

    impl Bluetooth for Bluez {
        fn look(&mut self) -> io::Result<Option<Radio>> {
            if self.connection.is_closed() {
                return Err(io::Error::other("D-Bus closed the connection"));
            }
            self.adapter = None;
            // Asked first, because anything sent to the service would try to start it.
            let owner: String = match self.bus("GetNameOwner", SERVICE) {
                Ok(owner) => owner.body().deserialize().map_err(failed)?,
                Err(zbus::Error::MethodError(..)) => {
                    self.registered_with = None;
                    return Ok(None);
                }
                Err(error) => return Err(failed(error)),
            };
            if self.registered_with.as_ref() != Some(&owner) {
                self.register_agent().map_err(failed)?;
                self.registered_with = Some(owner);
            }
            let objects: Objects = self
                .connection
                .call_method(
                    Some(SERVICE),
                    "/",
                    Some("org.freedesktop.DBus.ObjectManager"),
                    "GetManagedObjects",
                    &(),
                )
                .and_then(|reply| reply.body().deserialize())
                .map_err(failed)?;
            let adapter = objects
                .iter()
                .filter_map(|(path, about)| Some((path, about.get(ADAPTER)?)))
                .min_by_key(|(path, _)| path.as_str());
            let Some((adapter, about)) = adapter else {
                return Ok(None);
            };
            self.adapter = Some(adapter.clone());
            self.pairable = flag(about, "Pairable");
            let mut devices: Vec<Device> = objects
                .iter()
                .filter(|(path, _)| path.as_str().starts_with(adapter.as_str()))
                .filter_map(|(path, about)| Some(device(path.as_str(), about.get(DEVICE)?)))
                .collect();
            // They come in a different order every time.
            devices.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(Some(Radio {
                on: flag(about, "Powered"),
                devices,
            }))
        }

        fn start(&mut self, action: &Action) -> io::Result<u32> {
            self.send_action(action).map_err(failed)
        }

        fn allow(&mut self, guests: Guests) {
            let expected = guests != Guests::default();
            *lock(&self.guests) = guests;
            // The service allows it as soon as there is an agent. It has to be allowed while a
            // speaker is paired from here too, or the key may not be kept.
            if self.pairable != expected
                && let Some(adapter) = &self.adapter
                && self
                    .set(adapter.as_str(), ADAPTER, "Pairable", expected)
                    .is_ok()
            {
                self.pairable = expected;
            }
        }
    }

    fn device(path: &str, about: &Properties) -> Device {
        let text = |name: &str| {
            let value = about.get(name)?.downcast_ref::<&str>().ok()?;
            Some(value.to_owned())
        };
        let class = about
            .get("Class")
            .and_then(|class| class.downcast_ref::<u32>().ok());
        let services: Vec<String> = about
            .get("UUIDs")
            .and_then(|services| services.try_clone().ok()?.try_into().ok())
            .unwrap_or_default();
        let paired = flag(about, "Paired");
        Device {
            path: path.to_owned(),
            address: text("Address").unwrap_or_default(),
            // Without a name, the service makes one from the address, which helps nobody.
            name: text("Name").and_then(|_| text("Alias")),
            paired,
            trusted: flag(about, "Trusted"),
            connected: flag(about, "Connected"),
            can_play: can_play(class, &services, paired),
        }
    }

    fn flag(about: &Properties, name: &str) -> bool {
        about
            .get(name)
            .is_some_and(|value| value.downcast_ref::<bool>() == Ok(true))
    }

    fn failed(error: zbus::Error) -> io::Error {
        io::Error::other(error.to_string())
    }

    fn lock(guests: &Mutex<Guests>) -> MutexGuard<'_, Guests> {
        guests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Answers when a device wants to pair or connect.
    struct Agent(Arc<Mutex<Guests>>);

    impl Agent {
        async fn decide(
            &self,
            connection: &zbus::Connection,
            path: &ObjectPath<'_>,
            service: Option<&str>,
        ) -> Result<(), Refusal> {
            let reply = connection
                .call_method(Some(SERVICE), path, Some(PROPERTIES), "GetAll", &DEVICE)
                .await?;
            let about: Properties = reply.body().deserialize()?;
            let device = device(path.as_str(), &about);
            if lock(&self.0).welcome(&device, service, Instant::now()) {
                Ok(())
            } else {
                println!("bluetooth: a device was refused");
                Err(Refusal::Rejected)
            }
        }
    }

    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.bluez.Error")]
    enum Refusal {
        #[zbus(error)]
        Failed(zbus::Error),
        Rejected,
    }

    #[zbus::interface(name = "org.bluez.Agent1")]
    impl Agent {
        fn release(&self) {}

        fn cancel(&self) {}

        /// Old speakers have a fixed number instead, and it is nearly always this one.
        async fn request_pin_code(
            &self,
            #[zbus(connection)] connection: &zbus::Connection,
            device: ObjectPath<'_>,
        ) -> Result<&str, Refusal> {
            self.decide(connection, &device, None).await?;
            Ok("0000")
        }

        fn request_passkey(&self, _device: ObjectPath<'_>) -> Result<u32, Refusal> {
            Err(Refusal::Rejected)
        }

        async fn request_confirmation(
            &self,
            #[zbus(connection)] connection: &zbus::Connection,
            device: ObjectPath<'_>,
            _passkey: u32,
        ) -> Result<(), Refusal> {
            self.decide(connection, &device, None).await
        }

        async fn request_authorization(
            &self,
            #[zbus(connection)] connection: &zbus::Connection,
            device: ObjectPath<'_>,
        ) -> Result<(), Refusal> {
            self.decide(connection, &device, None).await
        }

        async fn authorize_service(
            &self,
            #[zbus(connection)] connection: &zbus::Connection,
            device: ObjectPath<'_>,
            service: &str,
        ) -> Result<(), Refusal> {
            self.decide(connection, &device, Some(service)).await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const SENDS_MUSIC: &str = "0000110a-0000-1000-8000-00805f9b34fb";

    #[test]
    fn only_things_that_play_sound_are_offered() {
        let nothing: [&str; 0] = [];
        for (what, class, services, paired, expected) in [
            ("speaker, just found", Some(0x24_0414), vec![], false, true),
            (
                "headphones, just found",
                Some(0x24_0418),
                vec![],
                false,
                true,
            ),
            ("speaker", Some(0x24_0400), vec![MUSIC_RECEIVER], true, true),
            (
                "speaker without a class",
                None,
                vec![MUSIC_RECEIVER],
                true,
                true,
            ),
            ("phone", Some(0x5a_020c), vec![SENDS_MUSIC], true, false),
            (
                "television",
                Some(0x2c_043c),
                vec![MUSIC_RECEIVER],
                false,
                false,
            ),
            (
                "computer",
                Some(0x2a_010c),
                vec![MUSIC_RECEIVER],
                false,
                false,
            ),
            ("microphone", Some(0x20_0410), vec![], false, false),
            ("keyboard", Some(0x00_2540), vec![], false, false),
            // Once paired, its services are known.
            (
                "headset for calls only",
                Some(0x20_0404),
                vec![],
                true,
                false,
            ),
        ] {
            assert_eq!(can_play(class, &services, paired), expected, "{what}");
        }
        assert!(!can_play(None, &nothing, false));
    }

    #[test]
    fn only_invited_speakers_get_in_and_only_for_music() {
        let now = Instant::now();
        let speaker = Device {
            path: "/speaker".into(),
            can_play: true,
            ..Device::default()
        };
        let phone = Device {
            path: "/phone".into(),
            ..Device::default()
        };
        let nobody = Guests::default();
        let visible = Guests {
            until: Some(now + Duration::from_secs(1)),
            speaker: None,
        };
        let pairing = Guests {
            until: None,
            speaker: Some("/speaker".into()),
        };
        for service in [None, Some(MUSIC_RECEIVER)] {
            assert!(!nobody.welcome(&speaker, service, now));
            assert!(visible.welcome(&speaker, service, now));
            assert!(!visible.welcome(&phone, service, now));
            assert!(!visible.welcome(&speaker, service, now + Duration::from_secs(1)));
            assert!(pairing.welcome(&speaker, service, now));
            assert!(!pairing.welcome(&phone, service, now));
        }
        // Files, keyboards and anything unheard of.
        for service in [
            "00001105-0000-1000-8000-00805f9b34fb",
            "00001124-0000-1000-8000-00805f9b34fb",
            "00000000-deca-fade-deca-deafdecacaff",
            "",
        ] {
            assert!(!visible.welcome(&speaker, Some(service), now));
            assert!(!pairing.welcome(&speaker, Some(service), now));
        }
    }

    #[test]
    fn failures_are_told_apart() {
        for (name, reason, trouble) in [
            ("Failed", "br-connection-page-timeout", Trouble::NoAnswer),
            (
                "Failed",
                "br-connection-aborted-by-remote",
                Trouble::NoAnswer,
            ),
            ("ConnectionAttemptFailed", "Page Timeout", Trouble::NoAnswer),
            (
                "AuthenticationFailed",
                "Authentication Failed",
                Trouble::Forgotten,
            ),
            ("Failed", "br-connection-key-missing", Trouble::Forgotten),
            // A pairing is given up only when it is certainly of no use.
            ("Failed", "br-connection-refused", Trouble::NotPaired),
            ("Failed", "le-connection-key-missing", Trouble::NotPaired),
            (
                "AuthenticationCanceled",
                "br-connection-key-missing",
                Trouble::NotPaired,
            ),
            (
                "AuthenticationRejected",
                "Authentication Rejected",
                Trouble::NotPaired,
            ),
            (
                "AuthenticationTimeout",
                "Authentication Timeout",
                Trouble::NotPaired,
            ),
            ("Failed", "br-connection-canceled", Trouble::Other),
            ("Failed", "br-connection-timeout", Trouble::NoAnswer),
            ("Failed", "br-connection-unknown", Trouble::Other),
            ("Failed", "", Trouble::Other),
            ("Rejected", "Rejected", Trouble::Other),
            ("NotAuthorized", "Not Authorized", Trouble::Other),
            ("Failed", "br-connection-busy", Trouble::Busy),
            ("InProgress", "In Progress", Trouble::Busy),
            (
                "NotAvailable",
                "br-connection-profile-unavailable",
                Trouble::CannotPlay,
            ),
            ("NotReady", "Resource Not Ready", Trouble::Off),
            ("Failed", "br-connection-adapter-not-powered", Trouble::Off),
            ("Failed", "Input/output error", Trouble::Other),
        ] {
            let name = format!("org.bluez.Error.{name}");
            assert_eq!(Trouble::new(&name, reason), trouble, "{name} {reason}");
        }
        let gone = "org.freedesktop.DBus.Error.UnknownObject";
        assert_eq!(Trouble::new(gone, ""), Trouble::Gone);
    }
}
