//! Talks to a music site the way its own web page does.
//!
//! Nothing about a particular site is written in this app. A private file on the device
//! describes it, see "The site description" in README.md. Neither that nor anything a site
//! answers may get into a log line, so every error here is only a kind of trouble.

use std::{
    collections::BTreeMap,
    fmt,
    io::Read,
    net::IpAddr,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use ureq::{
    Agent, Body, Timeout,
    http::{Response, StatusCode, Uri, header},
};

use crate::{
    account::Login,
    favorites::{Favorite, Unread},
    missing::{Missing, Rules},
    playlist::Tap,
    song::Details,
    stream::{self, End, Stream},
    text,
};

const CONNECT: Duration = Duration::from_secs(6);
/// How long an ordinary answer may take from beginning to end.
const ANSWER: Duration = Duration::from_secs(12);
/// Any longer silence in the middle of a download means that the connection is gone.
const SILENCE: Duration = Duration::from_secs(8);
/// The slowest download that can still keep up with the music.
const SONG: Duration = Duration::from_secs(8 * 60);
const FAVORITES: Duration = Duration::from_secs(3 * 60);

const LARGEST_ANSWER: u64 = 2 * 1024 * 1024;
const LARGEST_PICTURE: u64 = 2 * 1024 * 1024;
const LARGEST_FAVORITES: u64 = 30 * 1024 * 1024;
/// Far more than a site sends at a time.
const MOST_SONGS: usize = 100;
const MOST_HOPS: usize = 5;
const MOST_COOKIES: usize = 30;
const LONGEST_COOKIE: usize = 4096;
/// How often a download that breaks off is continued.
const TRIES: usize = 3;

const EMAIL: &str = "{email}";
const PASSWORD: &str = "{password}";

/// Why something didn't work. There is deliberately nothing in it to give away.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trouble {
    /// No connection, no answer in time, or the site has a problem of its own.
    Unreachable,
    /// The session has ended.
    SignedOut,
    /// An answer that makes no sense.
    Strange,
    /// The site no longer has this song.
    Gone,
    /// Nobody needs it any more.
    Unwanted,
}

/// How a site is used. Every part has to be there, and nothing else may be.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct About {
    version: u32,
    /// Everything else is relative to this.
    site: String,
    /// Gets the time added, so that no answer comes from a cache.
    #[serde(default)]
    fresh: Option<String>,
    sign_in: SignIn,
    /// Requests are sent here when the session has ended.
    signed_out: String,
    requests: Requests,
    /// The field that says whether something worked.
    worked: String,
    song: Fields,
    favorites: FavoritesPage,
    /// How the files of songs are named that the site doesn't offer. From a file of its own,
    /// because older versions of this app refuse a description with anything new in it.
    #[serde(skip)]
    pub missing: Option<Rules>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignIn {
    /// Asked for first, for its cookie.
    page: String,
    send_to: String,
    form: BTreeMap<String, String>,
    /// Where the site sends somebody who is signed in.
    welcome: String,
    /// Something that is only on the page for signing in, which comes again after a mistake.
    refused: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Requests {
    songs: String,
    audio: String,
    started: String,
    like: String,
    unlike: String,
    dislike: String,
    alive: String,
}

/// What the parts of a song are called.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    id: String,
    file: String,
    title: String,
    artist: String,
    album: String,
    milliseconds: String,
    liked: String,
    artwork: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FavoritesPage {
    /// A page of the site with a hidden field that the list wants to have.
    page: String,
    field: String,
    /// May be on another host.
    send_to: String,
    form: BTreeMap<String, String>,
    /// The form that takes back a dislike, if the site can do that. It goes to the same place.
    #[serde(default)]
    restore: Option<BTreeMap<String, String>>,
    parts: Parts,
}

fn one_or_more<'de, D: Deserializer<'de>>(json: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Texts {
        One(String),
        More(Vec<String>),
    }
    Ok(match Texts::deserialize(json)? {
        Texts::One(text) => vec![text],
        Texts::More(texts) => texts,
    })
}

/// How the page with the favorites is divided.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parts {
    pub liked: String,
    pub disliked: String,
    /// Other headings, whose parts aren't used.
    pub others: Vec<String>,
    /// Is in a part without songs.
    pub nothing: String,
    /// Any of these comes right before the id of a song.
    #[serde(deserialize_with = "one_or_more")]
    pub id_after: Vec<String>,
    /// Between title and artist.
    pub between: String,
    /// Is at the end of a complete page.
    pub end: String,
}

impl About {
    /// Reads a description. The error says what is wrong without quoting anything private.
    pub fn read(text: &str) -> Result<Self, String> {
        let mut about: Self = serde_json::from_str(text)
            // The message of the error itself can contain names of fields.
            .map_err(|error| format!("line {} makes no sense", error.line()))?;
        if about.version != 1 {
            return Err("it is of another version".into());
        }
        let site = Address::read(&about.site).ok_or("the address of the site is no good")?;
        if !site.0.ends_with('/') {
            return Err("the address of the site has to end with /".into());
        }
        about.site = site.0;
        let requests = &about.requests;
        let details = &["{id}", "{title}", "{artist}", "{album}"][..];
        for (name, request, allowed, needed) in [
            ("songs", &requests.songs, &[][..], ""),
            ("audio", &requests.audio, &["{file}"], "{file}"),
            ("started", &requests.started, details, "{id}"),
            ("like", &requests.like, details, "{id}"),
            ("unlike", &requests.unlike, details, "{id}"),
            ("dislike", &requests.dislike, details, "{id}"),
            ("alive", &requests.alive, &[], ""),
            ("sign_in page", &about.sign_in.page, &[], ""),
            ("sign_in send_to", &about.sign_in.send_to, &[], ""),
            ("favorites page", &about.favorites.page, &[], ""),
        ] {
            if !is_inside(request) || !uses(request, allowed) || !request.contains(needed) {
                return Err(format!("the request \"{name}\" is no good"));
            }
        }
        let list = &about.favorites.send_to;
        if !is_inside(list) && Address::read(list).is_none() {
            return Err("the address of the favorites is no good".into());
        }
        let form = &about.sign_in.form;
        let has = |wanted| form.values().any(|value| value == wanted);
        if !has(EMAIL) || !has(PASSWORD) {
            return Err("the form for signing in has no {email} or no {password}".into());
        }
        let is_plain = |value: &String| uses(value, &[]) || value == EMAIL || value == PASSWORD;
        let mut list_form = about.favorites.form.values();
        if !form.values().all(is_plain) || !list_form.all(|value| uses(value, &["{field}"])) {
            return Err("a form is no good".into());
        }
        if let Some(form) = &about.favorites.restore {
            let mut values = form.values();
            let has_id = form.values().any(|value| value.contains("{id}"));
            if !has_id || !values.all(|value| uses(value, &["{field}", "{id}"])) {
                return Err("the form \"restore\" is no good".into());
            }
        }
        let (parts, fields) = (&about.favorites.parts, &about.song);
        let texts = [
            &about.signed_out,
            &about.sign_in.welcome,
            &about.sign_in.refused,
            &about.worked,
            &about.favorites.field,
            &parts.liked,
            &parts.disliked,
            &parts.nothing,
            &parts.between,
            &parts.end,
            &fields.id,
            &fields.file,
            &fields.title,
            &fields.artist,
        ];
        let texts: Vec<_> = texts.into_iter().chain(&parts.id_after).collect();
        if parts.id_after.is_empty() || texts.iter().any(|text| text.trim().is_empty()) {
            return Err("something is empty".into());
        }
        Ok(about)
    }

    /// Whether the site can take back a dislike.
    pub fn can_restore(&self) -> bool {
        self.favorites.restore.is_some()
    }
}

/// Whether a request stays on the site.
fn is_inside(request: &str) -> bool {
    let visible = request.bytes().all(|byte| byte.is_ascii_graphic());
    let path = request.split('?').next().unwrap_or_default();
    visible
        && !path.is_empty()
        && !path.starts_with('/')
        && !path.contains([':', '\\', '#', '{'])
        && path.split('/').all(|part| part != "..")
}

/// Whether nothing but these is to be filled in.
fn uses(text: &str, allowed: &[&str]) -> bool {
    let rest = allowed
        .iter()
        .fold(text.to_owned(), |rest, name| rest.replace(name, ""));
    !rest.contains(['{', '}'])
}

/// A complete address that may be asked.
#[derive(Clone, PartialEq)]
struct Address(String);

impl Address {
    /// Only over an encrypted connection, except to this device itself.
    fn read(text: &str) -> Option<Self> {
        let uri: Uri = text.split('#').next()?.parse().ok()?;
        let authority = uri.authority()?.as_str();
        if authority.contains('@') {
            return None;
        }
        let safe = uri.scheme_str() == Some("https")
            || uri.scheme_str() == Some("http") && is_this_device(uri.host()?);
        safe.then(|| Self(uri.to_string()))
    }

    /// Where a redirect from here leads.
    fn follow(&self, location: &str) -> Option<Self> {
        let location = location.trim();
        let uri = self.uri();
        let scheme = uri.scheme_str()?;
        let host = uri.authority()?;
        let next = if location.contains("://") && !location.starts_with('/') {
            // Browsers load sound on an encrypted page encrypted, whatever the redirect says.
            match location.strip_prefix("http://") {
                Some(rest) => {
                    let end = rest.find(['/', '?']).unwrap_or(rest.len());
                    let (host, path) = rest.split_at(end);
                    if is_this_device(host_only(host)) {
                        location.to_owned()
                    } else {
                        // Port 80 is the other door.
                        format!("https://{}{path}", host.trim_end_matches(":80"))
                    }
                }
                _ => location.to_owned(),
            }
        } else if location.starts_with("//") {
            format!("{scheme}:{location}")
        } else if location.starts_with('/') {
            format!("{scheme}://{host}{location}")
        } else {
            let folder = uri.path().rsplit_once('/').map_or("", |(folder, _)| folder);
            format!("{scheme}://{host}{folder}/{location}")
        };
        // Nothing from outside may lead to this device, unless the site itself is on it.
        Self::read(&next).filter(|next| !next.is_on_this_device() || self.is_on_this_device())
    }

    fn uri(&self) -> Uri {
        self.0.parse().unwrap_or_default()
    }

    fn path(&self) -> String {
        self.uri().path().to_owned()
    }

    /// The host with its port.
    fn host(&self) -> String {
        let uri = self.uri();
        uri.authority()
            .map(|host| host.as_str().to_ascii_lowercase())
            .unwrap_or_default()
    }

    fn is_on_this_device(&self) -> bool {
        self.uri().host().is_some_and(is_this_device)
    }
}

fn is_this_device(host: &str) -> bool {
    let number = host.trim_start_matches('[').trim_end_matches(']');
    let is_ours = |address: IpAddr| address.is_loopback() || address.is_unspecified();
    host.eq_ignore_ascii_case("localhost")
        || (number.parse::<IpAddr>()).is_ok_and(|address| is_ours(address.to_canonical()))
}

/// A song that the site wants to play.
pub struct Offer {
    pub id: String,
    pub details: Details,
    /// From 0 if the site doesn't say.
    pub seconds: f64,
    /// Whether it is liked on the site, as far as this app knows.
    pub liked: AtomicBool,
    /// Exactly as the site wrote it, because the page sends it back like that.
    written: Details,
    file: String,
    artwork: Option<Address>,
}

impl fmt::Debug for Offer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Offer")
    }
}

impl Offer {
    pub fn is_liked(&self) -> bool {
        self.liked.load(Ordering::Relaxed)
    }

    pub fn has_artwork(&self) -> bool {
        self.artwork.is_some()
    }

    /// A liked song that the site didn't offer. This is only a guess at the name of its file.
    fn guess(missing: &Missing, file: String) -> Self {
        let details = Details {
            title: missing.song.title.clone(),
            artist: missing.song.artist.clone(),
            album: missing.album.clone(),
        };
        Self {
            id: missing.song.id.clone(),
            written: details.clone(),
            details,
            seconds: 0.0,
            liked: AtomicBool::new(true),
            file,
            artwork: None,
        }
    }

    #[cfg(test)]
    pub fn test(id: &str, title: &str, artist: &str, liked: bool) -> Arc<Self> {
        let details = Details {
            title: title.into(),
            artist: artist.into(),
            album: String::new(),
        };
        Arc::new(Self {
            id: id.into(),
            written: details.clone(),
            details,
            seconds: 0.0,
            liked: AtomicBool::new(liked),
            file: String::new(),
            artwork: None,
        })
    }
}

/// What came back after signing in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Welcome {
    In,
    /// The site doesn't accept this email and password.
    Refused,
    /// Neither of the two, for example because the site is being repaired.
    Unclear,
}

struct Cookie {
    name: String,
    value: String,
    /// Other hosts that may have it too, such as `example.com` with everything below it.
    domain: Option<String>,
}

/// The cookies of one session.
#[derive(Default)]
struct Session(Mutex<Vec<Cookie>>);

/// A connection to the site, with its session. Several threads can use it at once.
pub struct Client {
    about: Arc<About>,
    agent: Agent,
    /// Every request keeps the session that it began with. So a late answer can't change the
    /// next one.
    session: Mutex<Arc<Session>>,
    retired: AtomicBool,
}

impl Client {
    pub fn new(about: Arc<About>) -> Self {
        let agent = Agent::config_builder()
            .user_agent("music-player")
            .http_status_as_error(false)
            // Every redirect is looked at first.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_resolve(Some(CONNECT))
            .timeout_connect(Some(CONNECT))
            .timeout_per_read(Some(SILENCE))
            .timeout_per_write(Some(SILENCE))
            .timeout_recv_response(Some(ANSWER))
            .proxy(None)
            .build()
            .into();
        Self {
            about,
            agent,
            session: Mutex::default(),
            retired: AtomicBool::new(false),
        }
    }

    /// Starts a new session. The login goes nowhere but here.
    /// `sending` is called right before it is sent, and nothing is sent if that fails.
    pub fn sign_in(
        &self,
        login: &Login,
        sending: impl FnOnce() -> bool,
    ) -> Result<Welcome, Trouble> {
        let session = Arc::new(Session::default());
        let about = &self.about.sign_in;
        let first = self.site(&about.page);
        self.text(self.get_in(&session, &first, ANSWER)?, LARGEST_ANSWER)?;
        if !sending() {
            return Err(Trouble::Unwanted);
        }
        let form = about.form.iter().map(|(name, value)| {
            let value = match value.as_str() {
                EMAIL => &login.email,
                PASSWORD => &login.password,
                other => other,
            };
            (name.as_str(), value.to_owned())
        });
        let address = self.site(&about.send_to);
        let answer = self.post(&session, &address, form.collect(), ANSWER)?;
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = session;
        if answer.status().is_redirection() {
            let next = location(&address, &answer).filter(|next| next.host() == address.host());
            return Ok(match next {
                Some(next) if next.path().ends_with(&about.welcome) => Welcome::In,
                Some(next) if next.path().ends_with(&self.about.signed_out) => Welcome::Refused,
                _ => Welcome::Unclear,
            });
        }
        if answer.status() == StatusCode::UNAUTHORIZED {
            return Ok(Welcome::Refused);
        }
        if answer.status() != StatusCode::OK {
            check(&answer)?;
            return Ok(Welcome::Unclear);
        }
        let page = self.text(answer, LARGEST_ANSWER)?;
        let (page, sign) = (text::straight(&page), text::straight(&about.refused));
        let refused = page.contains(&sign) || text::decode(&page).contains(&sign);
        Ok(match refused {
            true => Welcome::Refused,
            false => Welcome::Unclear,
        })
    }

    /// The next songs, in the order to play them.
    pub fn songs(&self) -> Result<Vec<Arc<Offer>>, Trouble> {
        let answer = self.answer(&self.about.requests.songs)?;
        let songs = answer.as_array().ok_or(Trouble::Strange)?;
        let songs: Vec<_> = songs
            .iter()
            .take(MOST_SONGS)
            .filter_map(|song| self.offer(song).map(Arc::new))
            .collect();
        match songs.is_empty() {
            true => Err(Trouble::Strange),
            false => Ok(songs),
        }
    }

    fn offer(&self, song: &Value) -> Option<Offer> {
        let fields = &self.about.song;
        let written = |name: &str| match song.get(name) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => String::new(),
        };
        let read = |name: &str| text::tidy(&text::decode(&written(name)));
        let details = Details {
            title: read(&fields.title),
            artist: read(&fields.artist),
            album: read(&fields.album),
        };
        let (id, file) = (written(&fields.id), written(&fields.file));
        let is_plain = |text: &str, longest| {
            let plain = text.bytes().all(|byte| byte.is_ascii_graphic());
            plain && !text.is_empty() && text.len() <= longest && !text.contains('#')
        };
        if details.title.is_empty() || !is_plain(&id, 60) || !is_plain(&file, 2000) {
            return None;
        }
        let milliseconds: f64 = written(&fields.milliseconds).parse().unwrap_or(0.0);
        Some(Offer {
            id,
            details,
            seconds: if milliseconds.is_finite() {
                milliseconds / 1000.0
            } else {
                0.0
            },
            liked: AtomicBool::new(is_yes(song.get(&fields.liked))),
            written: Details {
                title: cut(written(&fields.title)),
                artist: cut(written(&fields.artist)),
                album: cut(written(&fields.album)),
            },
            file,
            artwork: Address::read(&written(&fields.artwork))
                .filter(|address| !address.is_on_this_device() || self.is_on_this_device()),
        })
    }

    pub fn started(&self, song: &Offer) -> Result<(), Trouble> {
        self.press(&self.about.requests.started, song)
    }

    pub fn like(&self, song: &Offer, like: bool) -> Result<(), Trouble> {
        let requests = &self.about.requests;
        let request = if like {
            &requests.like
        } else {
            &requests.unlike
        };
        self.press(request, song)
    }

    pub fn dislike(&self, song: &Offer) -> Result<(), Trouble> {
        self.press(&self.about.requests.dislike, song)
    }

    /// Whether the site still knows who this is.
    pub fn alive(&self) -> Result<(), Trouble> {
        self.answer(&self.about.requests.alive).map(|_| ())
    }

    fn press(&self, request: &str, song: &Offer) -> Result<(), Trouble> {
        let written = &song.written;
        // In one go, so that nothing in a title is taken for something to fill in.
        let request = fill(
            request,
            &[
                ("{id}", &song.id),
                ("{title}", &written.title),
                ("{artist}", &written.artist),
                ("{album}", &written.album),
            ],
        );
        let answer = self.answer(&request)?;
        match is_yes(answer.get(&self.about.worked)) {
            true => Ok(()),
            false => Err(Trouble::Strange),
        }
    }

    /// Downloads a song. What was here already when the connection broke isn't lost.
    pub fn audio(&self, song: &Offer, stream: &Stream) -> Result<(), Trouble> {
        // The site has already encoded the name, and its page passes it on as it is.
        let request = self.about.requests.audio.replace("{file}", &song.file);
        let mut result = Err(Trouble::Unreachable);
        for attempt in 0..TRIES {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            result = self.audio_once(&request, stream);
            if result != Err(Trouble::Unreachable) || stream.is_unwanted() {
                break;
            }
        }
        stream.finish(match result {
            Ok(()) => End::Whole,
            Err(_) => End::Broken,
        });
        result
    }

    /// Downloads a liked song that the site didn't offer. Only one name is tried, and only
    /// once. `None` if there is no name left.
    pub fn missing(
        &self,
        missing: &Missing,
        stream: &Stream,
    ) -> Result<Option<Arc<Offer>>, Trouble> {
        let rules = self.about.missing.as_ref().ok_or(Trouble::Unwanted)?;
        let Some(file) = rules.names(missing).into_iter().nth(missing.tries) else {
            return Ok(None);
        };
        let offer = Offer::guess(missing, file);
        let request = self.about.requests.audio.replace("{file}", &offer.file);
        let result = self.audio_once(&request, stream);
        stream.finish(match result {
            Ok(()) => End::Whole,
            Err(_) => End::Broken,
        });
        result.map(|()| Some(Arc::new(offer)))
    }

    fn audio_once(&self, request: &str, stream: &Stream) -> Result<(), Trouble> {
        let mut answer = self.follow(self.site(request), SONG)?;
        let kind = answer.body().mime_type().unwrap_or_default().to_owned();
        if kind.starts_with("text/") || kind.contains("json") || kind.contains("html") {
            return Err(Trouble::Strange);
        }
        let expected = answer.body().content_length();
        if expected.is_some_and(|length| length > stream::LARGEST as u64) {
            return Err(Trouble::Strange);
        }
        if let Some(length) = expected {
            stream.expect(length as usize);
        }
        let mut body = answer.body_mut().as_reader();
        let mut buffer = vec![0; 64 * 1024];
        let mut received = 0;
        loop {
            if stream.is_unwanted() {
                return Err(Trouble::Unwanted);
            }
            let count = body.read(&mut buffer).map_err(|_| Trouble::Unreachable)?;
            if count == 0 {
                break;
            }
            let piece = &buffer[..count];
            // After a break, the beginning comes again.
            let known = stream.len().saturating_sub(received).min(count);
            if !stream.matches(received, &piece[..known]) {
                return Err(Trouble::Strange);
            }
            if received + count > stream::LARGEST {
                return Err(Trouble::Strange);
            }
            stream.push(&piece[known..]);
            received += count;
        }
        let complete = expected.is_none_or(|length| length == received as u64);
        if received == 0 || !complete || received < stream.len() {
            return Err(Trouble::Unreachable);
        }
        Ok(())
    }

    /// The picture of a song, as far as there is one.
    pub fn artwork(&self, song: &Offer) -> Option<Box<[u8]>> {
        let answer = self.follow(song.artwork.clone()?, ANSWER).ok()?;
        let data = read_all(answer, LARGEST_PICTURE).ok()?;
        let is_picture = data.starts_with(&[0xff, 0xd8, 0xff]) || data.starts_with(b"\x89PNG");
        is_picture.then(|| data.into())
    }

    /// Reads which songs are liked and disliked. `None` means that the page makes no sense.
    pub fn favorites(&self) -> Result<Vec<Favorite>, Trouble> {
        let form = &self.about.favorites.form;
        self.send_to_favorites(form, "")?.ok_or(Trouble::Strange)
    }

    /// Takes back a dislike. Returns whether that is certain, because the answer lists the
    /// songs again. `None` if the answer doesn't.
    pub fn restore(&self, id: &str) -> Result<Option<bool>, Trouble> {
        let form = &self.about.favorites.restore;
        let form = form.as_ref().ok_or(Trouble::Unwanted)?;
        let songs = self.send_to_favorites(form, id)?;
        Ok(songs.map(|songs| {
            let mut disliked = songs.iter().filter(|song| song.tap == Tap::Disliked);
            // Without ids nobody can tell.
            disliked.all(|song| song.id.as_deref().is_some_and(|other| other != id))
        }))
    }

    /// Sends a form to the page with the favorites and reads the answer. `None` if that isn't
    /// the whole page.
    fn send_to_favorites(
        &self,
        form: &BTreeMap<String, String>,
        id: &str,
    ) -> Result<Option<Vec<Favorite>>, Trouble> {
        let about = &self.about.favorites;
        let page = self.site(&about.page);
        let answer = self.get(&page, ANSWER)?;
        self.expect_ok(&page, &answer)?;
        let page = self.text(answer, LARGEST_ANSWER)?;
        let field = hidden_field(&page, &about.field).ok_or(Trouble::Strange)?;
        let form = form.iter().map(|(name, value)| {
            // Nothing in the field is taken for something to fill in.
            let value = value.split("{field}").map(|part| part.replace("{id}", id));
            (name.as_str(), value.collect::<Vec<_>>().join(&field))
        });
        let address = Address::read(&about.send_to).unwrap_or_else(|| self.site(&about.send_to));
        let answer = self.post(&self.session(), &address, form.collect(), FAVORITES)?;
        self.expect_ok(&address, &answer)?;
        let expected = answer.body().content_length();
        let mut body = answer.into_body().into_reader();
        let mut list = Unread::new(
            about.parts.clone(),
            self.about
                .missing
                .as_ref()
                .map(|rules| rules.album_in_link.clone()),
        );
        let mut buffer = vec![0; 16 * 1024];
        let mut received = 0;
        loop {
            let count = body.read(&mut buffer).map_err(|_| Trouble::Unreachable)?;
            if count == 0 {
                break;
            }
            received += count as u64;
            if received > LARGEST_FAVORITES {
                return Err(Trouble::Strange);
            }
            list.read(&buffer[..count]);
        }
        if expected.is_some_and(|length| length != received) {
            return Err(Trouble::Unreachable);
        }
        Ok(list.finish())
    }

    /// Another account is used now, so nothing is asked any more, whoever still wants to.
    pub fn retire(&self) {
        self.retired.store(true, Ordering::Relaxed);
    }

    fn check_retired(&self) -> Result<(), Trouble> {
        match self.retired.load(Ordering::Relaxed) {
            true => Err(Trouble::Unwanted),
            false => Ok(()),
        }
    }

    fn is_on_this_device(&self) -> bool {
        Address(self.about.site.clone()).is_on_this_device()
    }

    fn session(&self) -> Arc<Session> {
        let session = self.session.lock();
        session.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn site(&self, request: &str) -> Address {
        Address(format!("{}{request}", self.about.site))
    }

    /// Asks the site something that it answers with JSON.
    fn answer(&self, request: &str) -> Result<Value, Trouble> {
        let mut request = request.to_owned();
        if let Some(name) = &self.about.fresh {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let mark = if request.contains('?') { '&' } else { '?' };
            request += &format!("{mark}{name}={}", now.as_millis());
        }
        let address = self.site(&request);
        let answer = self.get(&address, ANSWER)?;
        self.expect_ok(&address, &answer)?;
        let answer = self.text(answer, LARGEST_ANSWER)?;
        serde_json::from_str(&answer).map_err(|_| Trouble::Strange)
    }

    fn get(&self, address: &Address, time: Duration) -> Result<Response<Body>, Trouble> {
        self.get_in(&self.session(), address, time)
    }

    fn get_in(
        &self,
        session: &Session,
        address: &Address,
        time: Duration,
    ) -> Result<Response<Body>, Trouble> {
        self.check_retired()?;
        let mut request = self.agent.get(&address.0);
        if let Some(cookies) = self.cookies_for(session, address) {
            request = request.header(header::COOKIE, cookies);
        }
        // Otherwise the length would be that of the packed answer.
        request = request.header(header::ACCEPT_ENCODING, "identity");
        let request = request.config().timeout_global(Some(time)).build();
        self.received(session, address, request.call())
    }

    fn post(
        &self,
        session: &Session,
        address: &Address,
        form: Vec<(&str, String)>,
        time: Duration,
    ) -> Result<Response<Body>, Trouble> {
        self.check_retired()?;
        let mut request = self.agent.post(&address.0);
        if let Some(cookies) = self.cookies_for(session, address) {
            request = request.header(header::COOKIE, cookies);
        }
        request = request.header(header::ACCEPT_ENCODING, "identity");
        let request = request.config().timeout_global(Some(time)).build();
        self.received(session, address, request.send_form(form))
    }

    /// Follows redirects, as for a song. Other hosts only learn which file is wanted.
    fn follow(&self, mut address: Address, time: Duration) -> Result<Response<Body>, Trouble> {
        for _ in 0..=MOST_HOPS {
            let answer = self.get(&address, time)?;
            if !answer.status().is_redirection() {
                check(&answer)?;
                return Ok(answer);
            }
            if self.leads_out(&address, &answer) {
                return Err(Trouble::SignedOut);
            }
            address = location(&address, &answer).ok_or(Trouble::Strange)?;
        }
        Err(Trouble::Strange)
    }

    fn expect_ok(&self, address: &Address, answer: &Response<Body>) -> Result<(), Trouble> {
        if self.leads_out(address, answer) {
            return Err(Trouble::SignedOut);
        }
        check(answer)
    }

    fn leads_out(&self, address: &Address, answer: &Response<Body>) -> bool {
        let next = location(address, answer);
        answer.status().is_redirection()
            && next.is_some_and(|next| next.path().ends_with(&self.about.signed_out))
    }

    fn received(
        &self,
        session: &Session,
        address: &Address,
        answer: Result<Response<Body>, ureq::Error>,
    ) -> Result<Response<Body>, Trouble> {
        let answer = answer.map_err(|error| {
            // The error itself can contain the address.
            let kind = match error {
                ureq::Error::Timeout(Timeout::Resolve | Timeout::Connect) => "no connection",
                ureq::Error::Timeout(_) => "no answer in time",
                ureq::Error::HostNotFound => "the name can't be looked up",
                ureq::Error::Rustls(_) | ureq::Error::Tls(_) => "no safe connection",
                _ => "the connection failed",
            };
            println!("online: {kind}");
            Trouble::Unreachable
        })?;
        if address.host() == Address(self.about.site.clone()).host() {
            session.keep_cookies(address, &answer);
        }
        Ok(answer)
    }

    /// The session goes to the site itself. The host of the favorites is the only other one that
    /// may get cookies, and only those that the site made for both.
    fn cookies_for(&self, session: &Session, address: &Address) -> Option<String> {
        let host = address.host();
        let is_site = host == Address(self.about.site.clone()).host();
        let list = Address::read(&self.about.favorites.send_to);
        let is_named = list.is_some_and(|list| list.host() == host);
        let cookies = session.cookies();
        let wanted = cookies.iter().filter(|cookie| {
            let shared = cookie.domain.as_deref();
            is_site || is_named && shared.is_some_and(|domain| is_below(host_only(&host), domain))
        });
        let wanted: Vec<_> = wanted
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect();
        (!wanted.is_empty()).then(|| wanted.join("; "))
    }

    fn text(&self, answer: Response<Body>, largest: u64) -> Result<String, Trouble> {
        let data = read_all(answer, largest)?;
        Ok(String::from_utf8_lossy(&data).into_owned())
    }
}

impl Session {
    fn cookies(&self) -> MutexGuard<'_, Vec<Cookie>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn keep_cookies(&self, address: &Address, answer: &Response<Body>) {
        let host = host_only(&address.host()).to_owned();
        let mut cookies = self.cookies();
        for cookie in answer.headers().get_all(header::SET_COOKIE) {
            let Ok(cookie) = cookie.to_str() else {
                continue;
            };
            let mut parts = cookie.split(';').map(str::trim);
            let Some((name, value)) = parts.next().and_then(|first| first.split_once('=')) else {
                continue;
            };
            let mut domain = None;
            let mut over = value.is_empty();
            for (attribute, value) in parts.filter_map(|part| part.split_once('=')) {
                if attribute.eq_ignore_ascii_case("domain") {
                    let value = value.trim_start_matches('.').to_ascii_lowercase();
                    // A whole country isn't a domain, and neither is somebody else's.
                    let ours = value.contains('.') && is_below(&host, &value);
                    domain = ours.then_some(value);
                } else if attribute.eq_ignore_ascii_case("max-age") {
                    over |= value.parse::<i64>().is_ok_and(|seconds| seconds <= 0);
                }
            }
            cookies.retain(|known| known.name != name);
            if !over && cookie.len() <= LONGEST_COOKIE && cookies.len() < MOST_COOKIES {
                cookies.push(Cookie {
                    name: name.into(),
                    value: value.into(),
                    domain,
                });
            }
        }
    }
}

fn check(answer: &Response<Body>) -> Result<(), Trouble> {
    match answer.status().as_u16() {
        200 => Ok(()),
        401 => Err(Trouble::SignedOut),
        404 | 410 => Err(Trouble::Gone),
        408 | 429 | 500.. => Err(Trouble::Unreachable),
        _ => Err(Trouble::Strange),
    }
}

fn read_all(mut answer: Response<Body>, largest: u64) -> Result<Vec<u8>, Trouble> {
    let expected = answer.body().content_length();
    let mut data = Vec::new();
    // One more than allowed is enough to notice.
    let mut body = answer.body_mut().as_reader().take(largest + 1);
    let read = body.read_to_end(&mut data);
    if data.len() as u64 > largest {
        return Err(Trouble::Strange);
    }
    if read.is_err() || expected.is_some_and(|length| length != data.len() as u64) {
        return Err(Trouble::Unreachable);
    }
    Ok(data)
}

fn location(from: &Address, answer: &Response<Body>) -> Option<Address> {
    let location = answer.headers().get(header::LOCATION)?;
    from.follow(location.to_str().ok()?)
}

fn host_only(authority: &str) -> &str {
    let end = authority.rfind(':').filter(|_| !authority.ends_with(']'));
    &authority[..end.unwrap_or(authority.len())]
}

/// Whether a host is this domain or below it.
fn is_below(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|front| front.is_empty() || front.ends_with('.'))
}

fn is_yes(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(yes)) => *yes,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !["", "0", "false"].contains(&text.trim()),
        _ => false,
    }
}

fn cut(text: String) -> String {
    match text.chars().count() {
        0..=300 => text,
        _ => text.chars().take(300).collect(),
    }
}

/// Fills in a request. The values are encoded, so they can't change what is asked.
fn fill(request: &str, values: &[(&str, &str)]) -> String {
    let mut filled = String::new();
    let mut rest = request;
    while let Some(at) = rest.find('{') {
        filled.push_str(&rest[..at]);
        rest = &rest[at..];
        match values.iter().find(|(name, _)| rest.starts_with(name)) {
            Some((name, value)) => {
                filled.push_str(&encode(value));
                rest = &rest[name.len()..];
            }
            None => {
                filled.push('{');
                rest = &rest[1..];
            }
        }
    }
    filled + rest
}

/// Like `encodeURIComponent` on a web page.
fn encode(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded += &format!("%{byte:02X}");
        }
    }
    encoded
}

/// The value of an `<input>` with this name.
fn hidden_field(page: &str, name: &str) -> Option<String> {
    let mut rest = page;
    // Only this much of a page can be one field.
    while let Some(at) = rest.find("<input") {
        rest = &rest[at + 6..];
        let end = rest.find('>')?;
        let attributes = &rest[..end];
        if attribute(attributes, "name").as_deref() == Some(name) {
            return attribute(attributes, "value").filter(|value| !value.is_empty());
        }
    }
    None
}

pub fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag;
    loop {
        let (before, after) = rest.split_once('=')?;
        let found = before.split_whitespace().next_back() == Some(name);
        let after = after.trim_start();
        let (value, next) = match after.chars().next()? {
            quote @ ('"' | '\'') => after[1..].split_once(quote)?,
            _ => after
                .split_once(char::is_whitespace)
                .unwrap_or((after.trim_end_matches('/'), "")),
        };
        if found {
            return Some(text::decode(value));
        }
        rest = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake_site::{EMAIL, FakeSite, Mood, PASSWORD, song},
        playlist::Tap,
        testing::{JPEG, TONE},
    };

    fn signed_in(site: &FakeSite) -> Client {
        let client = Client::new(Arc::new(site.about()));
        let login = Login::test(EMAIL, PASSWORD);
        assert_eq!(client.sign_in(&login, || true), Ok(Welcome::In));
        client
    }

    fn one_song(site: &FakeSite, sound: &[u8]) -> (Client, Arc<Offer>) {
        site.offer(&[(song(7, "Rain &amp; {id} #1", true), sound.to_vec())]);
        let client = signed_in(site);
        let offer = client.songs().unwrap().remove(0);
        (client, offer)
    }

    #[test]
    fn signing_in_gives_a_clear_answer() {
        let site = FakeSite::new();
        let client = Client::new(Arc::new(site.about()));
        // Nothing is sent before it has been written down.
        let right = Login::test(EMAIL, PASSWORD);
        assert_eq!(client.sign_in(&right, || false), Err(Trouble::Unwanted));
        assert_eq!(site.count("POST"), 0);
        let wrong = Login::test(EMAIL, "{email}");
        assert_eq!(client.sign_in(&wrong, || true), Ok(Welcome::Refused));
        // What looks like something to fill in is sent as it is.
        assert_eq!(site.count("secret=%7Bemail%7D"), 1);
        assert_eq!(client.sign_in(&right, || true), Ok(Welcome::In));
        assert_eq!(client.alive(), Ok(()));
        site.end_sessions();
        assert_eq!(client.alive(), Err(Trouble::SignedOut));

        for (mood, expected) in [
            (Mood::Repair, Err(Trouble::Unreachable)),
            (Mood::Broken, Err(Trouble::Unreachable)),
            (Mood::Garbage, Ok(Welcome::Unclear)),
        ] {
            site.state().mood = mood;
            assert_eq!(client.sign_in(&right, || true), expected, "{mood:?}");
        }
    }

    #[test]
    fn the_buttons_send_what_the_page_would_send() {
        let site = FakeSite::new();
        let (client, offer) = one_song(&site, TONE);
        assert_eq!(offer.details.title, "Rain & {id} #1");
        assert_eq!(offer.details.artist, "Ann & Bob");
        assert!(offer.is_liked());
        assert_eq!(offer.seconds, 1.0);
        client.started(&offer).unwrap();
        client.like(&offer, true).unwrap();
        client.like(&offer, false).unwrap();
        client.dislike(&offer).unwrap();
        let details =
            "title=Rain%20%26amp%3B%20%7Bid%7D%20%231&artist=Ann%20%26amp%3B%20Bob&album=First";
        let expected = [
            "GET /do/songs.php?count=20".into(),
            "GET /do/started.php?number=7".into(),
            format!("GET /do/like.php?number=7&{details}&on=1"),
            format!("GET /do/like.php?number=7&{details}&on=0"),
            "GET /do/dislike.php?number=7".into(),
        ];
        assert!(site.state().asked.ends_with(&expected));
        assert_eq!(client.artwork(&offer).as_deref(), Some(JPEG));
    }

    #[test]
    fn a_song_arrives_whole_even_if_the_connection_breaks_twice() {
        let site = FakeSite::new();
        let sound = TONE.repeat(20);
        let (client, offer) = one_song(&site, &sound);
        site.state().cut = Some((70_000, 2));
        let stream = Stream::default();
        assert_eq!(client.audio(&offer, &stream), Ok(()));
        assert!(stream.is_whole());
        stream.with(|data| assert!(data == sound));
        // The session stays on the site itself.
        assert_eq!(site.state().other_cookies, "");

        // It isn't tried for ever, and what is missing is noticed.
        site.state().cut = Some((70_000, 99));
        let stream = Stream::default();
        assert_eq!(client.audio(&offer, &stream), Err(Trouble::Unreachable));
        assert_eq!(stream.end(), Some(End::Broken));
        assert_eq!(stream.len(), 70_000);
    }

    #[test]
    fn a_song_that_changes_in_the_middle_is_not_glued_together() {
        let site = FakeSite::new();
        let (client, offer) = one_song(&site, &TONE.repeat(9));
        let stream = Stream::default();
        stream.push(b"something else");
        assert_eq!(client.audio(&offer, &stream), Err(Trouble::Strange));
        assert!(!stream.is_whole());
    }

    #[test]
    fn answers_that_make_no_sense_are_refused() {
        let site = FakeSite::new();
        let (client, offer) = one_song(&site, TONE);
        let huge = format!("[{}\"\"]", "\"x\",".repeat(700_000));
        for list in ["[]", "{}", "", "[{\"number\":5}]", "[[[[", huge.as_str()] {
            site.state().lists = vec![list.into()];
            assert_eq!(client.songs().err(), Some(Trouble::Strange));
        }
        // Hostile details are cut, and a song without an id or a file is left out.
        let long = song(8, &"<b>\\u0000 x".repeat(9000), false);
        let list = [
            long,
            song(9, "", false),
            song(1, "ok", false).replace("s%2F1", "a\\nb"),
        ];
        site.state().lists = vec![format!("[{}]", list.join(","))];
        let songs = client.songs().unwrap();
        assert_eq!(songs.len(), 1);
        assert!(songs[0].details.title.chars().count() <= 300);

        site.state().mood = Mood::Garbage;
        assert_eq!(client.alive(), Err(Trouble::Strange));
        assert_eq!(
            client.audio(&offer, &Stream::default()),
            Err(Trouble::Strange)
        );
        assert_eq!(client.artwork(&offer), None);
        assert_eq!(client.favorites(), Err(Trouble::Strange));
        site.state().mood = Mood::Repair;
        assert_eq!(client.alive(), Err(Trouble::Unreachable));
    }

    #[test]
    fn the_favorites_are_read_from_the_other_host() {
        let site = FakeSite::new();
        let client = signed_in(&site);
        assert_eq!(client.favorites(), Ok(vec![]));
        site.state().favorites = "<html><h2>Your best songs</h2>
            Rain by Ann <a href='x:takeoff(\"5\")'>x</a><br>
            <h2>Your worst songs</h2>Nothing here</html>"
            .into();
        let rain = Favorite {
            id: Some("5".into()),
            title: "Rain".into(),
            artist: "Ann".into(),
            album: String::new(),
            tap: Tap::Liked,
        };
        assert_eq!(client.favorites(), Ok(vec![rain]));
        assert_eq!(site.state().other_cookies, "");
        site.state().favorites = "<html>Please sign in</html>".into();
        assert_eq!(client.favorites(), Err(Trouble::Strange));
        site.end_sessions();
        assert_eq!(client.favorites(), Err(Trouble::SignedOut));
    }

    #[test]
    fn a_late_answer_does_not_change_the_new_session() {
        let site = FakeSite::new();
        let client = signed_in(&site);
        let before = client.session();
        site.end_sessions();
        let login = Login::test(EMAIL, PASSWORD);
        assert_eq!(client.sign_in(&login, || true), Ok(Welcome::In));
        // This one was on its way all the time.
        let late = Response::builder()
            .header("set-cookie", "session=old; Path=/")
            .body(Body::builder().data(""))
            .unwrap();
        before.keep_cookies(&client.site("do/sound.php"), &late);
        assert_eq!(client.alive(), Ok(()));
    }

    #[test]
    fn nothing_is_asked_with_an_account_that_is_not_used_any_more() {
        let site = FakeSite::new();
        let (client, offer) = one_song(&site, TONE);
        client.retire();
        let count = site.state().asked.len();
        assert_eq!(client.like(&offer, true), Err(Trouble::Unwanted));
        assert_eq!(client.restore("5"), Err(Trouble::Unwanted));
        assert_eq!(client.favorites(), Err(Trouble::Unwanted));
        assert_eq!(site.state().asked.len(), count);
    }

    #[test]
    fn a_dislike_is_taken_back_and_the_answer_shows_it() {
        let site = FakeSite::new();
        let client = signed_in(&site);
        let page = |worst: &str| {
            format!(
                "<html><h2>Your best songs</h2>Nothing here<h2>Your worst songs</h2>{worst}</html>"
            )
        };
        let line = |id| format!("Rain by Ann <a href='x:takeback(\"{id}\")'>bring back</a><br>");
        let both = page(&[line("5&{field}"), line("6")].concat());
        site.state().favorites.clone_from(&both);
        // The site hasn't done it yet, or not at all.
        assert_eq!(client.restore("6"), Ok(Some(false)));
        site.state().restored = Some(page(&line("6")));
        assert_eq!(client.restore("5&{field}"), Ok(Some(true)));
        assert_eq!(
            site.count("number=5%26%7Bfield%7D&ticket=t%22ick&what=back"),
            1
        );
        site.state().restored = Some("<html>Thank you</html>".into());
        assert_eq!(client.restore("6"), Ok(None));
        site.end_sessions();
        assert_eq!(client.restore("6"), Err(Trouble::SignedOut));
        // Many sites can't do this.
        let text = site.description();
        let (start, rest) = text.split_once("    \"restore\"").unwrap();
        let without = [start, rest.split_once('\n').unwrap().1].concat();
        let about = About::read(&without).unwrap();
        assert!(!about.can_restore());
        assert_eq!(
            Client::new(Arc::new(about)).restore("6"),
            Err(Trouble::Unwanted)
        );
    }

    #[test]
    fn redirects_can_not_leave_the_safe_ways() {
        let site = Address::read("https://a.example.com/x/y.php?z=1").unwrap();
        for (location, expected) in [
            ("b.php", Some("https://a.example.com/x/b.php")),
            (
                "/b.php?u=http://c/",
                Some("https://a.example.com/b.php?u=http://c/"),
            ),
            ("//b.example.com/c", Some("https://b.example.com/c")),
            ("http://b.example.com/c", Some("https://b.example.com/c")),
            ("http://b.example.com:80/c", Some("https://b.example.com/c")),
            (
                "http://b.example.com:8080?c",
                Some("https://b.example.com:8080/?c"),
            ),
            ("http://127.0.0.1/c", None),
            ("https://LOCALHOST/c", None),
            ("https://127.0.0.2/c", None),
            ("http://0.0.0.0:80/c", None),
            ("https://[::ffff:127.0.0.1]/c", None),
            ("https://localhost/c", None),
            ("ftp://b.example.com/", None),
            ("https://me:pw@b.example.com/", None),
            ("https://", None),
        ] {
            let next = site.follow(location).map(|next| next.0);
            assert_eq!(next.as_deref(), expected, "{location}");
        }
        assert!(Address::read("http://example.com/").is_none());
        assert!(Address::read("http://127.0.0.1.example.com/").is_none());
        assert!(Address::read("http://localhost:80/").is_some());
        assert!(is_below("www.example.com", "example.com"));
        assert!(!is_below("badexample.com", "example.com"));
    }

    #[test]
    fn a_description_is_only_used_if_all_of_it_is_right() {
        let site = FakeSite::new();
        let good = site.description();
        assert!(About::read(&good).is_ok());
        let secret = "player-secret";
        for (from, to) in [
            ("http://127.0.0.1", "http://player-secret.example.com"),
            ("\"version\": 1", "\"version\": 2"),
            ("\"version\": 1,", "\"version\": 1, \"player-secret\": 1,"),
            ("  \"worked\": \"good\",\n", ""),
            ("\"worked\": \"good\"", "\"worked\": \"\""),
            ("do/started.php?number={id}", "do/started.php"),
            (
                "do/started.php?number={id}",
                "do/started.php?number={id}&p={password}",
            ),
            ("do/started.php", "https://player-secret.example.com/"),
            ("do/started.php", "../player-secret"),
            ("do/started.php", "//player-secret"),
            ("\"{password}\"", "\"player-secret\""),
            ("\"{field}\"", "\"{password}\""),
            ("\"number\": \"{id}\"", "\"number\": \"player-secret\""),
            ("\"what\": \"back\"", "\"what\": \"{password}\""),
            ("[\"takeoff(\", \"takeback(\"]", "[]"),
            ("\"takeback(\"", "\" \""),
            ("http://localhost", "http://player-secret.example.com"),
            (
                "\"requests\": {",
                "\"requests\": { \"leave\": \"player-secret\",",
            ),
        ] {
            assert!(good.contains(from), "{from}");
            let error = About::read(&good.replacen(from, to, 1)).err();
            let error = error.unwrap_or_else(|| panic!("{to} is accepted"));
            assert!(!error.contains(secret), "{error}");
        }
    }

    #[test]
    fn a_shared_cookie_only_goes_to_the_host_that_is_named() {
        let text = include_str!("../README.md");
        let text = text.split("```").nth(1).unwrap().trim_start_matches("json");
        let client = Client::new(Arc::new(About::read(text).unwrap()));
        let site = Address::read("https://player.example.com/x").unwrap();
        let answer = Response::builder()
            .header("set-cookie", "own=1; Path=/")
            .header("set-cookie", "shared=2; Domain=.example.com; Secure")
            .header("set-cookie", "evil=3; Domain=com")
            .header("set-cookie", "gone=; Max-Age=0")
            .body(Body::builder().data(""))
            .unwrap();
        client.session().keep_cookies(&site, &answer);
        let sent =
            |address: &str| client.cookies_for(&client.session(), &Address::read(address).unwrap());
        assert_eq!(
            sent("https://player.example.com/").as_deref(),
            Some("own=1; shared=2; evil=3")
        );
        assert_eq!(
            sent("https://www.example.com/").as_deref(),
            Some("shared=2")
        );
        assert_eq!(sent("https://files.example.com/"), None);
        assert_eq!(sent("https://player.example.com:8443/"), None);
    }
}
