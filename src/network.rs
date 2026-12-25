//! Finds and joins Wi-Fi networks.
//!
//! This part only does what it is told. `joiner` decides what that is.

use std::{fmt, io, time::Instant};

/// What there is to connect with.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Radio {
    pub on: bool,
    /// The connection goes through a cable.
    pub cable: bool,
    /// `None` while there is no Wi-Fi hardware.
    pub adapter: Option<Adapter>,
    pub profiles: Vec<Profile>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Adapter {
    /// What the network service calls it.
    pub path: String,
    /// The network it is on, or is trying to get on.
    pub active: Option<Active>,
    /// Changes with every search.
    pub searched: i64,
    pub points: Vec<Point>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Active {
    /// What the network service calls the saved network that is used.
    pub profile: String,
    /// It has an address and works.
    pub ready: bool,
    pub strength: u8,
}

/// Something that sends out a network's name. Large networks have several.
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub name: Name,
    pub lock: Lock,
    /// It has WPA3, maybe besides WPA2.
    pub wpa3: bool,
    /// In percent.
    pub strength: u8,
    /// When a search last found it, to about a second. It stays in the list for a while after
    /// that.
    pub seen: Option<Instant>,
}

/// A network that the network service remembers, or that it is trying.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    /// What the network service calls it, until it restarts.
    pub path: String,
    /// Never changes.
    pub id: String,
    pub name: Name,
    pub lock: Lock,
    /// It is there for good. Otherwise this app made it for an attempt.
    pub saved: bool,
}

/// The name of a network. It can be any bytes at all, and strangers choose it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Name(pub Vec<u8>);

/// Names that are longer aren't allowed by the standard.
const LONGEST_NAME: usize = 32;

impl Name {
    /// Networks can hide their names. Some send zeros instead.
    pub fn is_hidden(&self) -> bool {
        self.0.iter().all(|byte| *byte == 0) || self.0.len() > LONGEST_NAME
    }

    /// One line of text for the screen.
    pub fn text(&self) -> String {
        let text: String = String::from_utf8_lossy(&self.0)
            .chars()
            .map(|c| match c {
                // These turn the writing direction around, or can't be seen.
                '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}' => ' ',
                c if c.is_control() => ' ',
                c => c,
            })
            .collect();
        match text.trim() {
            "" => "Network without a readable name".into(),
            text => text.into(),
        }
    }

    /// Names the network to the screen and back.
    pub fn key(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// How a network is protected, as far as it matters for joining it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Lock {
    #[default]
    Open,
    /// Encrypted, but anybody can join.
    Unasked,
    /// WPA and WPA2, also together with WPA3.
    Password,
    /// Only WPA3.
    Wpa3,
    /// Asks for a user name too, as in offices.
    Enterprise,
    /// Too old to be any protection.
    Wep,
}

/// The network service's number for WPA3 in what a network offers.
const WPA3: u32 = 0x400;

impl Lock {
    pub fn needs_password(self) -> bool {
        matches!(self, Lock::Password | Lock::Wpa3)
    }

    pub fn is_open(self) -> bool {
        matches!(self, Lock::Open | Lock::Unasked)
    }

    /// Whether somebody who saved a network like this one can still use it for `other`. Both
    /// kinds with a password count as the same, because routers get WPA3 through updates.
    pub fn suits(self, other: Lock) -> bool {
        self == other
            || (self.needs_password() && other.needs_password())
            || (self.is_open() && other.is_open())
    }

    /// `private` means that it is encrypted somehow. `wpa` and `rsn` are the network service's
    /// numbers for what the network offers.
    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
    fn new(private: bool, wpa: u32, rsn: u32) -> Self {
        const PASSWORD: u32 = 0x100;
        const ENTERPRISE: u32 = 0x200 | 0x2000;
        const UNASKED: u32 = 0x800;
        let offers = wpa | rsn;
        if offers & PASSWORD != 0 {
            Lock::Password
        } else if offers & WPA3 != 0 {
            Lock::Wpa3
        } else if offers & ENTERPRISE != 0 {
            Lock::Enterprise
        } else if offers & UNASKED != 0 {
            Lock::Unasked
        } else if private {
            Lock::Wep
        } else {
            Lock::Open
        }
    }
}

/// A Wi-Fi password. It is never written anywhere but into the network service's own profile.
#[derive(Clone, Default, PartialEq)]
pub struct Password(pub String);

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password")
    }
}

/// A network to join for the first time.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Shows later that this app made the profile.
    pub id: String,
    pub name: Name,
    pub lock: Lock,
    pub password: Password,
}

/// Every profile that this app makes has an id that begins like this. Nothing else has, so
/// nothing else is ever deleted.
const OURS: &str = "70696d75-7369-4000-8000-";

pub fn new_id() -> String {
    format!("{OURS}{:012x}", fastrand::u64(..1 << 48))
}

pub fn is_ours(id: &str) -> bool {
    id.starts_with(OURS)
}

/// Profiles are named by their paths.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Power(bool),
    Search,
    /// Tries a new network. Its profile stays in memory, so it is gone after a power cut, and
    /// the network service never uses it by itself.
    Try(Entry),
    /// Puts a network that works on the disk, for good.
    Save {
        path: String,
        entry: Entry,
    },
    /// Uses a saved network now.
    Use(String),
    /// Removes a profile that this app made.
    Forget {
        path: String,
        id: String,
    },
}

/// The network service. Nothing here waits for a network.
pub trait Network: Send {
    /// `None` while the service isn't running.
    fn look(&mut self) -> io::Result<Option<Radio>>;
    /// Begins to do something. The answer comes later, with the number that this returns. 0 means
    /// that there was nothing to do, and that no answer comes.
    fn start(&mut self, action: &Action) -> io::Result<u32>;
}

/// Whether the service has accepted a request. That doesn't mean that a network was joined.
pub type Answer = Result<(), Refused>;

/// The service didn't even try.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Refused;

pub enum News {
    /// Something may be different.
    Look,
    Answer(u32, Answer),
    /// Names the adapter too, because a device can have several.
    Step(String, Step),
    Sign(Sign),
}

/// How far the adapter has got with joining a network.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Begun,
    /// It is in the network, and asks the router for an address.
    Address,
    /// The network service's number for the reason.
    Failed(u32),
}

impl Step {
    /// `state` is the network service's number for what the adapter is doing.
    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
    fn new(state: u32, reason: u32) -> Option<Self> {
        match state {
            40 => Some(Step::Begun),
            70 => Some(Step::Address),
            120 => Some(Step::Failed(reason)),
            _ => None,
        }
    }
}

/// What was heard from the network during an attempt. The last one says the most.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub enum Sign {
    #[default]
    Silent,
    /// It is there.
    Near,
    /// It refused the player without saying why.
    Refused,
    WrongKey,
}

impl Sign {
    /// Reads the number with which a network has answered.
    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
    fn new(answer: i32) -> Option<Self> {
        match answer {
            // Success, and three ways to say that there is more to come. Numbers below zero come
            // from the player itself.
            ..=0 | 76 | 126 | 127 => None,
            1 => Some(Sign::Refused),
            15 => Some(Sign::WrongKey),
            _ => Some(Sign::Near),
        }
    }

    /// With WPA3, a wrong password shows only as a refusal without a reason. Other networks also
    /// do that to devices that they don't want.
    pub fn about(self, lock: Lock, wpa3: bool) -> Self {
        match self {
            Sign::Refused if wpa3 && lock.needs_password() => Sign::WrongKey,
            Sign::WrongKey if lock.needs_password() => Sign::WrongKey,
            Sign::Refused | Sign::WrongKey => Sign::Near,
            sign => sign,
        }
    }
}

/// Why a network couldn't be joined, as far as it helps to know.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trouble {
    WrongPassword,
    /// It is there, but the attempt led to nothing. A wrong password can look like this too.
    NotLetIn,
    OutOfReach,
    NoAddress,
    NoAnswer,
    /// Only an open network has this name now.
    OnlyOpen,
    /// Its protection isn't what the screen showed.
    Changed,
    Other,
}

impl Trouble {
    pub fn new(reason: u32, lock: Lock, sign: Sign) -> Self {
        let near = sign != Sign::Silent;
        match reason {
            // The network service only asks for a new password when the network has refused the
            // old one.
            7 if lock.needs_password() => Trouble::WrongPassword,
            // Officially "not found", but the service also says so when it was refused.
            53 | 11 if sign == Sign::WrongKey => Trouble::WrongPassword,
            53 | 11 if !near => Trouble::OutOfReach,
            53 | 11 if lock.needs_password() => Trouble::NotLetIn,
            // The network has gone silent, or sent the player away.
            53 | 8 | 10 | 11 => Trouble::NoAnswer,
            5 | 6 | 15..=17 | 20..=22 | 64 | 65 => Trouble::NoAddress,
            _ => Trouble::Other,
        }
    }

    /// Whether another password may help.
    pub fn asks_for_password(self) -> bool {
        matches!(self, Trouble::WrongPassword | Trouble::NotLetIn)
    }

    pub fn text(self) -> &'static str {
        match self {
            Trouble::WrongPassword => "Wrong password. Check it and try again.",
            Trouble::NotLetIn => "It didn't let the player in. Check the password and try again.",
            Trouble::OutOfReach => "The network is out of reach.",
            Trouble::NoAddress => "The router gave the player no address. Try again.",
            Trouble::NoAnswer => "The network didn't answer in time. Try again.",
            Trouble::OnlyOpen => {
                "This network has no password any more, so the player didn't join it."
            }
            Trouble::Changed => "This network has just changed. Tap it again.",
            Trouble::Other => "It didn't work. Try again.",
        }
    }
}

/// What is known about a profile. It is only read when its version is new. `None` if that didn't
/// work, so that the next look tries again.
#[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code))]
fn refreshed<E>(
    old: Option<(u64, Option<Profile>)>,
    version: u64,
    read: impl FnOnce() -> Result<Option<Profile>, E>,
) -> Option<Option<Profile>> {
    match old {
        Some((known, profile)) if known == version && version != 0 => Some(profile),
        _ => read().ok(),
    }
}

#[cfg(target_os = "linux")]
pub use manager::connect;

/// Talks to NetworkManager over D-Bus.
#[cfg(target_os = "linux")]
mod manager {
    use std::{
        collections::HashMap,
        env, fs, io, thread,
        time::{Duration, Instant},
    };

    use zbus::{
        Message,
        blocking::{Connection, MessageIterator, connection::Builder},
        message::Type,
        zvariant::{DynamicType, ObjectPath, OwnedObjectPath, OwnedValue, Value},
    };

    use super::{
        Action, Active, Adapter, Entry, Lock, Name, Network, News, Point, Profile, Radio, Refused,
        Sign, Step, WPA3, is_ours, refreshed,
    };

    const SERVICE: &str = "org.freedesktop.NetworkManager";
    const ROOT: &str = "/org/freedesktop/NetworkManager";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const SUPPLICANT: &str = "fi.w1.wpa_supplicant1.Interface";
    const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
    const WIRELESS: &str = "org.freedesktop.NetworkManager.Device.Wireless";
    const POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
    const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";
    const PROFILE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
    const WIFI: &str = "802-11-wireless";
    const SECURITY: &str = "802-11-wireless-security";
    /// How long the service may take to say what there is.
    const PATIENCE: Duration = Duration::from_secs(5);
    /// How long the network service waits for the usual kind of address when there is already one of
    /// the newer kind (IPv6), because most of the internet needs the usual one. A network that has
    /// only the newer kind still works, a little later.
    const USUAL_ADDRESS: Duration = Duration::from_secs(20);

    type Properties = HashMap<String, OwnedValue>;
    type Objects = HashMap<OwnedObjectPath, HashMap<String, Properties>>;
    type Settings = HashMap<String, Properties>;

    pub struct Manager {
        connection: Connection,
        /// Names the Wi-Fi hardware to use, for tests.
        wanted: Option<String>,
        adapter: Option<OwnedObjectPath>,
        /// What was read of each profile, with the number of its version.
        known: HashMap<OwnedObjectPath, (u64, Option<Profile>)>,
        owner: String,
    }

    /// `news` is called on a thread of its own, until it returns false or the connection ends.
    pub fn connect(news: impl Fn(News) -> bool + Send + 'static) -> io::Result<Box<dyn Network>> {
        let connection = Builder::system()
            .and_then(|builder| builder.method_timeout(PATIENCE).build())
            .map_err(failed)?;
        // Built before anything can fail, so that the thread ends with it.
        let manager = Manager {
            connection,
            wanted: env::var("PI_MUSIC_WIFI").ok(),
            adapter: None,
            known: HashMap::new(),
            owner: String::new(),
        };
        let messages = MessageIterator::from(&manager.connection);
        thread::spawn(move || {
            let mut trouble = String::new();
            for message in messages {
                let Ok(message) = message else { break };
                let header = message.header();
                let about = match message.message_type() {
                    Type::Signal => match header.interface() {
                        Some(name) if name.as_str() == PROPERTIES => match sign(&message) {
                            Some(news) => news,
                            None => continue,
                        },
                        _ => step(&message).unwrap_or(News::Look),
                    },
                    Type::MethodReturn => match header.reply_serial() {
                        Some(number) => News::Answer(number.get(), Ok(())),
                        None => continue,
                    },
                    Type::Error => match (header.reply_serial(), header.error_name()) {
                        (Some(number), Some(name)) => {
                            // The reason may contain names of networks, which stay out of the
                            // log. The service refuses to search several times in a row.
                            if !name.ends_with(".NotAllowed") && trouble != name.as_str() {
                                println!("wifi: {name}");
                                trouble = name.to_string();
                            }
                            News::Answer(number.get(), Err(Refused))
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
            "member='StateChanged',interface='org.freedesktop.NetworkManager.Device'",
            "member='StateChanged',interface='org.freedesktop.NetworkManager.Connection.Active'",
            "interface='org.freedesktop.NetworkManager.Settings'",
            "interface='org.freedesktop.NetworkManager.Settings.Connection'",
            // Which networks were found, but not how strong each of them is. That changes all
            // the time.
            "member='PropertiesChanged',arg0='org.freedesktop.NetworkManager.Device.Wireless'",
            "member='PropertiesChanged',arg0='org.freedesktop.NetworkManager'",
        ] {
            let rule = format!("type='signal',sender='{SERVICE}',{rule}");
            manager.bus("AddMatch", &rule).map_err(failed)?;
        }
        // The part of the system underneath the service. It isn't necessary, but knows more.
        let supplicant = format!(
            "type='signal',sender='fi.w1.wpa_supplicant1',member='PropertiesChanged',\
             interface='{PROPERTIES}',arg0='{SUPPLICANT}'"
        );
        manager.bus("AddMatch", &supplicant).map_err(failed)?;
        let owner = format!(
            "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{SERVICE}'"
        );
        manager.bus("AddMatch", &owner).map_err(failed)?;
        Ok(Box::new(manager))
    }

    impl Drop for Manager {
        fn drop(&mut self) {
            // Ends the listener.
            let _ = self.connection.clone().close();
        }
    }

    /// Reads a change of a property. `None` if it says nothing.
    fn sign(message: &Message) -> Option<News> {
        type Change<'a> = (&'a str, HashMap<&'a str, Value<'a>>, Vec<&'a str>);
        let body = message.body();
        let (interface, changes, _): Change = body.deserialize().ok()?;
        if interface != SUPPLICANT {
            return Some(News::Look);
        }
        let read = |name| Sign::new(changes.get(name)?.downcast_ref::<i32>().ok()?);
        // WPA3 checks the password in the first of the two steps, so a refusal in the second one
        // is about something else.
        let sign = read("AuthStatusCode").or_else(|| match read("AssocStatusCode")? {
            Sign::Refused => Some(Sign::Near),
            sign => Some(sign),
        })?;
        Some(News::Sign(sign))
    }

    /// Reads what the adapter is doing. `None` for every other signal.
    fn step(message: &Message) -> Option<News> {
        let header = message.header();
        if header.interface()?.as_str() != DEVICE || header.member()?.as_str() != "StateChanged" {
            return None;
        }
        let (state, _, reason): (u32, u32, u32) = message.body().deserialize().ok()?;
        let device = header.path()?.as_str().to_owned();
        Some(News::Step(device, Step::new(state, reason)?))
    }

    impl Manager {
        /// Asks D-Bus itself.
        fn bus(&self, method: &str, text: &str) -> zbus::Result<Message> {
            let bus = Some("org.freedesktop.DBus");
            self.connection
                .call_method(bus, "/org/freedesktop/DBus", bus, method, &text)
        }

        fn send(
            &self,
            path: &str,
            interface: &str,
            method: &str,
            body: &(impl serde::Serialize + DynamicType),
        ) -> zbus::Result<u32> {
            // After a restart the same paths can belong to something else. Then nobody has this
            // name any more.
            let message = Message::method_call(path, method)?
                .destination(self.owner.as_str())?
                .interface(interface)?
                .build(body)?;
            self.connection.send(&message)?;
            Ok(message.primary_header().serial_num().get())
        }

        fn settings(&self, path: &str) -> zbus::Result<Settings> {
            self.connection
                .call_method(
                    Some(self.owner.as_str()),
                    path,
                    Some(PROFILE),
                    "GetSettings",
                    &(),
                )?
                .body()
                .deserialize()
        }

        /// Reads a profile, if it is for joining Wi-Fi with this adapter. Passwords are never
        /// in it.
        fn profile(&self, path: &str, adapter: &str) -> zbus::Result<Option<Profile>> {
            let settings = self.settings(path)?;
            let get = |group: &str, name: &str| text(settings.get(group)?, name);
            let mode = get(WIFI, "mode");
            let device = get("connection", "interface-name").filter(|name| !name.is_empty());
            let name = settings
                .get(WIFI)
                .and_then(|about| bytes(about.get("ssid")?));
            let Some(name) = name else { return Ok(None) };
            if mode.is_some_and(|mode| mode != "infrastructure")
                || device.is_some_and(|device| device != adapter)
            {
                return Ok(None);
            }
            let lock = match get(SECURITY, "key-mgmt").as_deref() {
                None => Lock::Open,
                Some("wpa-psk") => Lock::Password,
                Some("sae") => Lock::Wpa3,
                Some("owe") => Lock::Unasked,
                Some("none") => Lock::Wep,
                Some(_) => Lock::Enterprise,
            };
            Ok(Some(Profile {
                path: path.to_owned(),
                id: get("connection", "uuid").unwrap_or_default(),
                name: Name(name),
                lock,
                saved: true,
            }))
        }

        /// Whether this path is still the profile with this id.
        fn is(&self, path: &str, id: &str) -> zbus::Result<bool> {
            let settings = match self.settings(path) {
                Err(zbus::Error::MethodError(..)) => return Ok(false),
                settings => settings?,
            };
            let about = settings.get("connection");
            Ok(about.and_then(|about| text(about, "uuid")).as_deref() == Some(id))
        }

        fn send_action(&self, action: &Action) -> zbus::Result<u32> {
            let nothing = ObjectPath::try_from("/")?;
            let adapter = self.adapter.as_ref().map_or(&nothing, |path| path);
            match action {
                Action::Power(on) => {
                    let body = (SERVICE, "WirelessEnabled", Value::from(*on));
                    self.send(ROOT, PROPERTIES, "Set", &body)
                }
                Action::Search => {
                    let options: HashMap<&str, Value> = HashMap::new();
                    self.send(adapter, WIRELESS, "RequestScan", &options)
                }
                Action::Try(entry) => {
                    let options = HashMap::from([("persist", Value::from("memory"))]);
                    let body = (about(entry, false), adapter, &nothing, options);
                    self.send(ROOT, SERVICE, "AddAndActivateConnection2", &body)
                }
                Action::Save { path, entry } => {
                    const TO_DISK: u32 = 1;
                    if !self.is(path, &entry.id)? {
                        return Ok(0);
                    }
                    let options: HashMap<&str, Value> = HashMap::new();
                    let body = (about(entry, true), TO_DISK, options);
                    self.send(path, PROFILE, "Update2", &body)
                }
                Action::Use(path) => {
                    let body = (ObjectPath::try_from(path.as_str())?, adapter, &nothing);
                    self.send(ROOT, SERVICE, "ActivateConnection", &body)
                }
                Action::Forget { path, id } => {
                    // Makes sure at the last moment.
                    if !is_ours(id) || !self.is(path, id)? {
                        return Ok(0);
                    }
                    self.send(path, PROFILE, "Delete", &())
                }
            }
        }
    }

    /// The profile for a network. Without `permissions` it is for everybody, so it is also used
    /// when nobody is logged in.
    fn about(
        entry: &Entry,
        saved: bool,
    ) -> HashMap<&'static str, HashMap<&'static str, Value<'_>>> {
        let mut about = HashMap::from([
            (
                "connection",
                HashMap::from([
                    // Never begins with the name of the network. The Pi's network service treats
                    // profiles whose names begin with "netplan-" in a special way.
                    (
                        "id",
                        Value::from(format!("Pi Music: {}", entry.name.text())),
                    ),
                    ("uuid", Value::from(entry.id.as_str())),
                    ("type", Value::from(WIFI)),
                    ("autoconnect", Value::from(saved)),
                ]),
            ),
            (
                WIFI,
                HashMap::from([
                    ("ssid", Value::from(entry.name.0.clone())),
                    ("mode", Value::from("infrastructure")),
                ]),
            ),
            (
                "ipv4",
                HashMap::from([
                    ("method", Value::from("auto")),
                    (
                        "required-timeout",
                        Value::from(USUAL_ADDRESS.as_millis() as i32),
                    ),
                ]),
            ),
            ("ipv6", HashMap::from([("method", Value::from("auto"))])),
        ]);
        let method = match entry.lock {
            // The service adds WPA3 to this by itself if the network and the hardware have it.
            Lock::Password => "wpa-psk",
            Lock::Wpa3 => "sae",
            Lock::Unasked => "owe",
            Lock::Open | Lock::Enterprise | Lock::Wep => return about,
        };
        let security = about.entry(SECURITY).or_default();
        security.insert("key-mgmt", Value::from(method));
        if entry.lock.needs_password() {
            security.insert("psk", Value::from(entry.password.0.as_str()));
        }
        about
    }

    impl Network for Manager {
        fn look(&mut self) -> io::Result<Option<Radio>> {
            if self.connection.is_closed() {
                return Err(io::Error::other("D-Bus closed the connection"));
            }
            self.adapter = None;
            // Asked first, because anything sent to the service would try to start it.
            let owner: String = match self.bus("GetNameOwner", SERVICE) {
                Ok(owner) => owner.body().deserialize().map_err(failed)?,
                Err(zbus::Error::MethodError(..)) => return Ok(None),
                Err(error) => return Err(failed(error)),
            };
            if self.owner != owner {
                self.owner = owner;
                self.known.clear();
            }
            let objects: Objects = self
                .connection
                .call_method(
                    Some(SERVICE),
                    "/org/freedesktop",
                    Some("org.freedesktop.DBus.ObjectManager"),
                    "GetManagedObjects",
                    &(),
                )
                .and_then(|reply| reply.body().deserialize())
                .map_err(failed)?;
            let find = |path: &str, interface: &str| {
                let path = ObjectPath::try_from(path).ok()?;
                objects.get(&OwnedObjectPath::from(path))?.get(interface)
            };
            let Some(main) = find(ROOT, SERVICE) else {
                return Ok(None);
            };
            let mut radio = Radio {
                on: flag(main, "WirelessEnabled"),
                cable: text(main, "PrimaryConnectionType").as_deref() == Some("802-3-ethernet"),
                ..Radio::default()
            };
            const WIFI_DEVICE: u32 = 2;
            const ACCESS_POINT: u32 = 3;
            // With several, always the same one.
            let device = objects
                .iter()
                .filter_map(|(path, about)| {
                    let device = about.get(DEVICE)?;
                    let wireless = about.get(WIRELESS)?;
                    Some((text(device, "Interface")?, path, device, wireless))
                })
                .filter(|(name, _, device, wireless)| {
                    number(device, "DeviceType") == WIFI_DEVICE
                        && match &self.wanted {
                            Some(wanted) => wanted == name,
                            None => number(wireless, "Mode") != ACCESS_POINT,
                        }
                })
                .min_by(|(a, ..), (b, ..)| a.cmp(b));
            let Some((interface, path, device, wireless)) = device else {
                return Ok(Some(radio));
            };
            self.adapter = Some(path.clone());

            let uptime = fs::read_to_string("/proc/uptime")
                .ok()
                .and_then(|text| text.split('.').next()?.parse().ok());
            let points = paths(wireless, "AccessPoints")
                .iter()
                .filter_map(|path| Some(point(find(path, POINT)?, uptime)))
                .collect();
            let strength = reference(wireless, "ActiveAccessPoint")
                .and_then(|path| find(&path, POINT))
                .map_or(0, |about| byte(about, "Strength"));
            let active = reference(device, "ActiveConnection")
                .and_then(|path| find(&path, ACTIVE))
                .and_then(|about| {
                    const ACTIVATED: u32 = 2;
                    Some(Active {
                        profile: reference(about, "Connection")?,
                        ready: number(about, "State") == ACTIVATED,
                        strength,
                    })
                });
            radio.adapter = Some(Adapter {
                path: path.to_string(),
                active,
                searched: wireless
                    .get("LastScan")
                    .and_then(|value| value.downcast_ref::<i64>().ok())
                    .unwrap_or_default(),
                points,
            });

            // Only profiles that are new or different are read again.
            let mut known = HashMap::new();
            for (path, about) in &objects {
                let Some(about) = about.get(PROFILE) else {
                    continue;
                };
                let version = about
                    .get("VersionId")
                    .and_then(|value| value.downcast_ref::<u64>().ok())
                    .unwrap_or_default();
                let old = self.known.remove(path);
                let read = || self.profile(path, &interface);
                let Some(mut profile) = refreshed(old, version, read) else {
                    continue;
                };
                if let Some(profile) = &mut profile {
                    // Others also keep profiles in memory, and make them again at each start.
                    profile.saved = !flag(about, "Unsaved") || !is_ours(&profile.id);
                }
                known.insert(path.clone(), (version, profile));
            }
            radio.profiles = known
                .values()
                .filter_map(|(_, profile)| profile.clone())
                .collect();
            // They come in a different order every time.
            radio.profiles.sort_by(|a, b| a.id.cmp(&b.id));
            self.known = known;
            Ok(Some(radio))
        }

        fn start(&mut self, action: &Action) -> io::Result<u32> {
            self.send_action(action).map_err(failed)
        }
    }

    /// `uptime` is the time since the device was started, in seconds. The service counts from
    /// there too.
    fn point(about: &Properties, uptime: Option<u64>) -> Point {
        const PRIVATE: u32 = 1;
        Point {
            name: Name(about.get("Ssid").and_then(bytes).unwrap_or_default()),
            lock: Lock::new(
                number(about, "Flags") & PRIVATE != 0,
                number(about, "WpaFlags"),
                number(about, "RsnFlags"),
            ),
            wpa3: (number(about, "WpaFlags") | number(about, "RsnFlags")) & WPA3 != 0,
            strength: byte(about, "Strength").min(100),
            seen: about
                .get("LastSeen")
                .and_then(|value| u64::try_from(value.downcast_ref::<i32>().ok()?).ok())
                .and_then(|seen| {
                    let ago = Duration::from_secs(uptime?.checked_sub(seen)?);
                    Instant::now().checked_sub(ago)
                }),
        }
    }

    fn flag(about: &Properties, name: &str) -> bool {
        about
            .get(name)
            .is_some_and(|value| value.downcast_ref::<bool>() == Ok(true))
    }

    fn number(about: &Properties, name: &str) -> u32 {
        let value = about.get(name);
        value
            .and_then(|value| value.downcast_ref::<u32>().ok())
            .unwrap_or_default()
    }

    fn byte(about: &Properties, name: &str) -> u8 {
        let value = about.get(name);
        value
            .and_then(|value| value.downcast_ref::<u8>().ok())
            .unwrap_or_default()
    }

    fn text(about: &Properties, name: &str) -> Option<String> {
        let value = about.get(name)?.downcast_ref::<&str>().ok()?;
        Some(value.to_owned())
    }

    fn bytes(value: &OwnedValue) -> Option<Vec<u8>> {
        value.try_clone().ok()?.try_into().ok()
    }

    /// The path of another object. The service writes "/" for none.
    fn reference(about: &Properties, name: &str) -> Option<String> {
        let path = about.get(name)?.downcast_ref::<ObjectPath>().ok()?;
        (path.as_str() != "/").then(|| path.to_string())
    }

    fn paths(about: &Properties, name: &str) -> Vec<OwnedObjectPath> {
        about
            .get(name)
            .and_then(|value| value.try_clone().ok()?.try_into().ok())
            .unwrap_or_default()
    }

    fn failed(error: zbus::Error) -> io::Error {
        // Some errors quote the message, which can contain names of networks.
        io::Error::other(match error {
            zbus::Error::MethodError(name, ..) => name.to_string(),
            zbus::Error::InputOutput(error) => error.to_string(),
            zbus::Error::Failure(reason) => reason,
            _ => "D-Bus doesn't work".into(),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::network::{Password, new_id};

        #[test]
        fn a_profile_is_named_by_this_app_and_waits_for_the_usual_address() {
            let entry = Entry {
                id: new_id(),
                name: Name(b"netplan-test".to_vec()),
                lock: Lock::Password,
                password: Password("made-up".into()),
            };
            for saved in [false, true] {
                let about = about(&entry, saved);
                assert_eq!(
                    about["connection"]["id"],
                    Value::from("Pi Music: netplan-test")
                );
                assert_eq!(about["ipv4"]["required-timeout"], Value::from(20_000));
                // One kind of address is enough.
                assert!(!about["ipv4"].contains_key("may-fail"));
                assert!(!about["ipv6"].contains_key("may-fail"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protection_is_recognized() {
        for (what, private, wpa, rsn, expected) in [
            ("nothing", false, 0, 0, Lock::Open),
            ("WEP", true, 0, 0, Lock::Wep),
            ("WPA", true, 0x144, 0, Lock::Password),
            ("WPA2", true, 0, 0x188, Lock::Password),
            ("WPA2 and WPA3", true, 0, 0x588, Lock::Password),
            ("WPA3", true, 0, 0x488, Lock::Wpa3),
            ("WPA2 in an office", true, 0, 0x288, Lock::Enterprise),
            ("WPA3 in an office", true, 0, 0x2000, Lock::Enterprise),
            ("enhanced open", false, 0, 0x888, Lock::Unasked),
            ("open, with an encrypted twin", false, 0, 0x1000, Lock::Open),
        ] {
            assert_eq!(Lock::new(private, wpa, rsn), expected, "{what}");
        }
    }

    #[test]
    fn saved_networks_fit_the_same_kind_only() {
        assert!(Lock::Password.suits(Lock::Wpa3));
        assert!(Lock::Wpa3.suits(Lock::Password));
        assert!(Lock::Enterprise.suits(Lock::Enterprise));
        // Somebody nearby could give an open network the same name.
        assert!(!Lock::Password.suits(Lock::Open));
        assert!(!Lock::Open.suits(Lock::Password));
    }

    #[test]
    fn every_reason_becomes_something_that_helps() {
        use Trouble::*;
        const FAR: Sign = Sign::Silent;
        const NEAR: Sign = Sign::Near;
        const REFUSED: Sign = Sign::WrongKey;
        for (reason, lock, sign, expected) in [
            (7, Lock::Password, NEAR, WrongPassword),
            (7, Lock::Wpa3, NEAR, WrongPassword),
            (7, Lock::Open, NEAR, Other),
            // With WPA3 the reason alone says nothing.
            (53, Lock::Wpa3, REFUSED, WrongPassword),
            (53, Lock::Password, REFUSED, WrongPassword),
            (5, Lock::Wpa3, REFUSED, NoAddress),
            (53, Lock::Wpa3, NEAR, NotLetIn),
            (53, Lock::Password, NEAR, NotLetIn),
            (53, Lock::Password, FAR, OutOfReach),
            (53, Lock::Open, NEAR, NoAnswer),
            (11, Lock::Password, NEAR, NotLetIn),
            (11, Lock::Password, FAR, OutOfReach),
            (8, Lock::Password, NEAR, NoAnswer),
            (10, Lock::Password, NEAR, NoAnswer),
            (5, Lock::Password, NEAR, NoAddress),
            (6, Lock::Open, NEAR, NoAddress),
            (15, Lock::Open, NEAR, NoAddress),
            (16, Lock::Open, NEAR, NoAddress),
            (17, Lock::Password, NEAR, NoAddress),
            (64, Lock::Password, NEAR, NoAddress),
        ] {
            assert_eq!(Trouble::new(reason, lock, sign), expected, "{reason}");
        }
        for (answer, sign) in [
            (0, None),
            // Normal steps of WPA3.
            (126, None),
            (76, None),
            (-3, None),
            (1, Some(Sign::Refused)),
            (15, Some(REFUSED)),
            // It has no room for more players.
            (17, Some(NEAR)),
        ] {
            assert_eq!(Sign::new(answer), sign, "{answer}");
        }
        for (sign, lock, wpa3, expected) in [
            (Sign::Refused, Lock::Wpa3, true, REFUSED),
            (Sign::Refused, Lock::Password, true, REFUSED),
            // Routers also answer like this when they block a device.
            (Sign::Refused, Lock::Password, false, NEAR),
            (REFUSED, Lock::Password, false, REFUSED),
            (Sign::Refused, Lock::Unasked, true, NEAR),
            (REFUSED, Lock::Open, false, NEAR),
            (FAR, Lock::Password, true, FAR),
        ] {
            assert_eq!(sign.about(lock, wpa3), expected, "{sign:?} {lock:?} {wpa3}");
        }
        assert_eq!(Step::new(40, 0), Some(Step::Begun));
        assert_eq!(Step::new(70, 0), Some(Step::Address));
        assert_eq!(Step::new(120, 53), Some(Step::Failed(53)));
        // The end of the old connection.
        assert_eq!(Step::new(30, 60), None);
        // Nothing else says anything about the network or the password.
        let known = [5, 6, 7, 8, 10, 11, 15, 16, 17, 20, 21, 22, 53, 64, 65];
        for reason in (0..80).filter(|reason| !known.contains(reason)) {
            assert_eq!(
                Trouble::new(reason, Lock::Password, NEAR),
                Other,
                "{reason}"
            );
        }
    }

    #[test]
    fn names_are_one_line_of_text_whatever_they_contain() {
        let name = |bytes: &[u8]| Name(bytes.to_vec());
        assert_eq!(name("Café ☕".as_bytes()).text(), "Café ☕");
        assert_eq!(name(b"two\nlines\t").text(), "two lines");
        assert_eq!(name("\u{202e}drawkcab".as_bytes()).text(), "drawkcab");
        assert_eq!(name(b"\xff\xfe").text(), "\u{fffd}\u{fffd}");
        for blank in [&b"   "[..], b"\x07", "\u{200b}".as_bytes()] {
            assert_eq!(name(blank).text(), "Network without a readable name");
            assert!(!name(blank).is_hidden());
        }
        for hidden in [&b""[..], &[0; 8]] {
            assert!(name(hidden).is_hidden());
        }
        // Two that look the same are still told apart.
        assert_ne!(name(b"\xff").key(), name(b"\xfe").key());
    }

    #[test]
    fn only_profiles_of_this_app_count_as_its_own() {
        let id = new_id();
        assert!(is_ours(&id) && id.len() == 36, "{id}");
        assert_ne!(id, new_id());
        for other in ["", "70696d75", "0b3f4c1e-2222-4000-8000-000000000000"] {
            assert!(!is_ours(other));
        }
    }

    #[test]
    fn a_profile_that_could_not_be_read_is_read_again() {
        let profile = Profile {
            path: "/1".into(),
            id: "id".into(),
            name: Name(b"name".to_vec()),
            lock: Lock::Password,
            saved: true,
        };
        let good = || Ok::<_, ()>(Some(profile.clone()));
        let bad = || Err(());
        assert_eq!(refreshed(None, 1, bad), None);
        assert_eq!(refreshed(None, 1, good), Some(Some(profile.clone())));
        let known = Some((1, Some(profile.clone())));
        assert_eq!(refreshed(known.clone(), 1, bad), Some(Some(profile)));
        assert_eq!(refreshed(known, 2, bad), None);
        // It isn't for Wi-Fi.
        assert_eq!(refreshed(Some((1, None)), 1, bad), Some(None));
    }

    #[test]
    fn passwords_never_reach_the_log() {
        let entry = Entry {
            id: new_id(),
            name: Name(b"name".to_vec()),
            lock: Lock::Password,
            password: Password("made-up-secret".into()),
        };
        let text = format!("{:?}", Action::Try(entry));
        assert!(!text.contains("made-up-secret"), "{text}");
    }
}
