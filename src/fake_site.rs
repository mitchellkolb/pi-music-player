//! A made-up music site for the tests, as the example in README.md describes it.

use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::Duration,
};

use crate::{site::About, testing::JPEG};

pub const EMAIL: &str = "ann@example.com";
pub const PASSWORD: &str = "a&b=ü +";

/// The page of `lists.php` without any songs.
pub const NO_FAVORITES: &str = "<html><h2>Your best songs</h2><p>Nothing here yet</p>
    <h2>Your worst songs</h2><p>Nothing here yet</p></html>";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Mood {
    #[default]
    Fine,
    /// Connections break at once.
    Broken,
    /// Connections are accepted, but nothing is ever said.
    Silent,
    /// It answers with an error of its own.
    Repair,
    /// Everything is answered with nonsense.
    Garbage,
}

pub struct State {
    pub password: String,
    pub mood: Mood,
    /// Answers to `songs.php`, as JSON. The last one stays.
    pub lists: Vec<String>,
    pub sounds: HashMap<String, Vec<u8>>,
    /// Every download breaks off after so many bytes, so many times.
    pub cut: Option<(usize, usize)>,
    /// How long every 16 KB of a download take.
    pub slow: Duration,
    /// How long it thinks about every list of songs.
    pub list_delay: Duration,
    pub favorites: String,
    /// What `favorites` becomes when a dislike is taken back.
    pub restored: Option<String>,
    /// Downloads don't say how long they are.
    pub no_length: bool,
    /// Everything that was asked, without the parameter against caches.
    pub asked: Vec<String>,
    /// The cookies that came with the last request to the other host.
    pub other_cookies: String,
    sessions: HashSet<String>,
    signed_in: usize,
}

pub struct FakeSite {
    pub port: u16,
    state: Arc<Mutex<State>>,
}

/// One song of a list.
pub fn song(number: usize, title: &str, liked: bool) -> String {
    let heart = if liked { "1" } else { "" };
    format!(
        r#"{{"number":"{number}","name":"s%2F{number}.mp3&amp;x","title":"{title}","artist":"Ann &amp; Bob",
        "album":"First","length":"1000","heart":"{heart}","picture":"http:\/\/127.0.0.1:PORT\/pictures\/1.jpg","other":[1]}}"#
    )
}

impl FakeSite {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            password: PASSWORD.into(),
            mood: Mood::Fine,
            lists: Vec::new(),
            sounds: HashMap::new(),
            cut: None,
            slow: Duration::ZERO,
            list_delay: Duration::ZERO,
            favorites: NO_FAVORITES.into(),
            restored: None,
            no_length: false,
            asked: Vec::new(),
            other_cookies: String::new(),
            sessions: HashSet::new(),
            signed_in: 0,
        }));
        let shared = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                // A connection that breaks is what many tests are about.
                thread::spawn(move || serve(stream, &state, port).ok());
            }
        });
        Self { port, state }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The example from README.md, for this site.
    pub fn description(&self) -> String {
        let readme = include_str!("../README.md");
        let (_, json) = readme.split_once("```json\n").unwrap();
        let (json, _) = json.split_once("```").unwrap();
        // Two names for this device are two hosts for the app.
        json.replace(
            "https://player.example.com",
            &format!("http://127.0.0.1:{}", self.port),
        )
        .replace(
            "https://www.example.com",
            &format!("http://localhost:{}", self.port),
        )
    }

    pub fn about(&self) -> About {
        About::read(&self.description()).unwrap()
    }

    /// Forgets who is signed in.
    pub fn end_sessions(&self) {
        self.state().sessions.clear();
    }

    pub fn offer(&self, songs: &[(String, Vec<u8>)]) {
        let mut state = self.state();
        let list: Vec<_> = songs.iter().map(|(song, _)| song.as_str()).collect();
        state.lists.push(format!("[{}]", list.join(",")));
        for (song, sound) in songs {
            let number = song.split('"').nth(3).unwrap();
            state.sounds.insert(number.into(), sound.clone());
        }
    }

    /// How often something was asked.
    pub fn count(&self, what: &str) -> usize {
        let state = self.state();
        state
            .asked
            .iter()
            .filter(|line| line.contains(what))
            .count()
    }
}

struct Request {
    line: String,
    cookies: String,
    host: String,
    body: String,
}

fn read(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim_end().is_empty() {
            break;
        }
        lines.push(line.trim_end().to_owned());
    }
    let header = |name: &str| {
        let mut lines = lines.iter().filter_map(|line| line.split_once(": "));
        let line = lines.find(|(other, _)| other.eq_ignore_ascii_case(name));
        line.map(|(_, value)| value.to_owned()).unwrap_or_default()
    };
    let mut body = vec![0; header("content-length").parse().unwrap_or(0)];
    reader.read_exact(&mut body).ok()?;
    let (method, rest) = lines.first()?.split_once(' ')?;
    let path = rest.split(' ').next()?;
    let path = path.split_once("now=").map_or(path, |(path, _)| path);
    Some(Request {
        line: format!("{method} {}", path.trim_end_matches(['?', '&'])),
        cookies: header("cookie"),
        host: header("host"),
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn serve(mut stream: TcpStream, state: &Mutex<State>, port: u16) -> std::io::Result<()> {
    // One request for each connection.
    let mood = state.lock().unwrap().mood;
    match mood {
        Mood::Broken => return stream.shutdown(Shutdown::Both),
        Mood::Silent => {
            thread::sleep(Duration::from_secs(60));
            return Ok(());
        }
        _ => {}
    }
    let Some(request) = read(&stream) else {
        return Ok(());
    };
    let mut now = state.lock().unwrap();
    let mut asked = request.line.clone();
    if !request.body.is_empty() {
        asked += &format!(" {}", request.body);
    }
    now.asked.push(asked);
    match mood {
        Mood::Repair => return answer(&mut stream, "503 Sorry", "text/html", b"later"),
        Mood::Garbage => return answer(&mut stream, "200 OK", "text/html", b"{\"x\":[<p>\xff"),
        _ => {}
    }
    if request.host.starts_with("localhost") {
        now.other_cookies.clone_from(&request.cookies);
    }
    let session = request.cookies.split("; ").find_map(|cookie| {
        let id = cookie.strip_prefix("session=")?;
        now.sessions.get(id).cloned()
    });
    let (method, path) = request.line.split_once(' ').unwrap();
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let good = b"{\"good\":true}".as_slice();
    match (method, path) {
        ("GET", "/door.php") => redirect(&mut stream, "200 OK", "", "session=new; Path=/", DOOR),
        ("POST", "/door.php") => {
            let secret = "a%26b%3D%C3%BC%20%2B";
            let given = request
                .body
                .split('&')
                .find_map(|part| part.strip_prefix("secret="));
            let given = given.unwrap_or_default().replace('+', "%20");
            let right = now.password == PASSWORD && given == secret;
            if !right || request.cookies != "session=new" {
                return answer(&mut stream, "200 OK", "text/html", DOOR.as_bytes());
            }
            now.signed_in += 1;
            let id = format!("s{}", now.signed_in);
            now.sessions.insert(id.clone());
            let cookie = format!("session={id}; Path=/; HttpOnly");
            redirect(&mut stream, "302 Found", "/stage.php", &cookie, "")
        }
        ("GET", path) if path.starts_with("/files/") => {
            let number = path.trim_start_matches("/files/").to_owned();
            let Some(sound) = now.sounds.get(&number).cloned() else {
                return answer(&mut stream, "404 Not Found", "text/html", b"gone");
            };
            let mut end = sound.len();
            if let Some((at, times)) = now.cut {
                now.cut = (times > 1).then_some((at, times - 1));
                end = end.min(at);
            }
            let length = match now.no_length {
                true => String::new(),
                false => format!("Content-Length: {}\r\n", sound.len()),
            };
            drop(now);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\n{length}Connection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes())?;
            for piece in sound[..end].chunks(16 * 1024) {
                stream.write_all(piece)?;
                let slow = state.lock().unwrap().slow;
                thread::sleep(slow);
                // The connection can also be lost in the middle.
                while state.lock().unwrap().mood == Mood::Silent {
                    thread::sleep(Duration::from_millis(100));
                }
                if state.lock().unwrap().mood == Mood::Broken {
                    return stream.shutdown(Shutdown::Both);
                }
            }
            Ok(())
        }
        ("GET", "/pictures/1.jpg") => answer(&mut stream, "200 OK", "image/jpeg", JPEG),
        ("POST", "/lists.php") if request.body == "ticket=t%22ick" => {
            answer(&mut stream, "200 OK", "text/html", now.favorites.as_bytes())
        }
        ("POST", "/lists.php")
            if request.body.starts_with("number=")
                && request.body.ends_with("&ticket=t%22ick&what=back") =>
        {
            if let Some(page) = now.restored.take() {
                now.favorites = page;
            }
            answer(&mut stream, "200 OK", "text/html", now.favorites.as_bytes())
        }
        _ if session.is_none() => redirect(&mut stream, "302 Found", "door.php", "", ""),
        ("GET", "/stage.php") => {
            let page = "<form><input type=\"hidden\" value='t&quot;ick' name=\"ticket\"/></form>";
            answer(&mut stream, "200 OK", "text/html", page.as_bytes())
        }
        ("GET", "/do/songs.php") => {
            let list = match now.lists.len() {
                0 => "[]".into(),
                1 => now.lists[0].clone(),
                _ => now.lists.remove(0),
            };
            let list = list.replace("PORT", &port.to_string());
            let delay = now.list_delay;
            drop(now);
            thread::sleep(delay);
            answer(&mut stream, "200 OK", "application/json", list.as_bytes())
        }
        ("GET", "/do/sound.php") => {
            // The name has to come back exactly as it was given.
            let number = query.strip_prefix("name=s%2F");
            let number = number.and_then(|rest| rest.strip_suffix(".mp3&amp;x"));
            // Other files are only known to those who can guess their names.
            let guess = query.strip_prefix("name=");
            let guess = guess.filter(|name| now.sounds.contains_key(*name));
            let name = number.or(guess).unwrap_or("none");
            let target = format!("http://localhost:{port}/files/{name}");
            redirect(&mut stream, "302 Found", &target, "", "")
        }
        ("GET", "/do/started.php" | "/do/like.php" | "/do/dislike.php" | "/do/alive.php") => {
            answer(&mut stream, "200 OK", "text/html", good)
        }
        _ => answer(&mut stream, "404 Not Found", "text/html", b"what?"),
    }
}

const DOOR: &str = "<html><form><button id=\"enter-button\">Enter</button></form></html>";

fn answer(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(&[head.as_bytes(), body].concat())
}

fn redirect(
    stream: &mut TcpStream,
    status: &str,
    location: &str,
    cookie: &str,
    body: &str,
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if !location.is_empty() {
        head += &format!("Location: {location}\r\n");
    }
    if !cookie.is_empty() {
        head += &format!("Set-Cookie: {cookie}\r\n");
    }
    stream.write_all(format!("{head}\r\n{body}").as_bytes())
}
