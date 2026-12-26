//! Liked songs of the music site that aren't on this device yet.
//!
//! The site only hands out the files of songs that it wants to play. But the names of its files
//! are made from what its page with the favorites says, so they can be guessed. How is in a
//! private file beside the description of the site.

use std::path::PathBuf;

use serde::Deserialize;

use crate::{marks::Wanted, text};

/// So many names are tried for one song.
pub const MOST_NAMES: usize = 15;
/// How often a song may arrive without being any good.
pub const MOST_BAD: usize = 3;

/// A liked song that isn't here.
#[derive(Clone, Debug, PartialEq)]
pub struct Missing {
    pub song: Wanted,
    /// Empty if the site doesn't tell.
    pub album: String,
    /// The file it will get.
    pub path: PathBuf,
    /// How many names were wrong so far.
    pub tries: usize,
    /// The site was slow not long ago, so only every second song played brings another one.
    pub careful: bool,
}

/// What became of one try.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// It is on this device now.
    Saved,
    /// The site has no file with this name.
    WrongName,
    /// There is no other name to try.
    NoNames,
    /// It has arrived, but it can't be used, or the site didn't give a clear answer.
    Bad,
}

/// How the files of a site are named.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    version: u32,
    /// The parameter with the album, in a link that is on the same line as the song.
    pub album_in_link: String,
    /// With `{folder}`, `{artist}`, `{album}` and `{title}`.
    file: String,
    folders: Vec<String>,
    /// Stands for the album of a song that came out alone.
    single: String,
    /// What the name of an album can end with, such as " - Single".
    endings: Vec<String>,
}

impl Rules {
    pub fn read(text: &str) -> Result<Self, String> {
        let rules: Self = serde_json::from_str(text)
            .map_err(|error| format!("line {} makes no sense", error.line()))?;
        let has_all = ["{artist}", "{title}"]
            .iter()
            .all(|part| rules.file.contains(part));
        if rules.version != 1
            || rules.folders.is_empty()
            || !has_all
            || rules.album_in_link.trim().is_empty()
        {
            return Err("something is missing".into());
        }
        Ok(rules)
    }

    /// Names that the file of a song can have, the most likely ones first.
    pub fn names(&self, song: &Missing) -> Vec<String> {
        let artists = forms(&song.song.artist, &[]);
        let titles = forms(&song.song.title, &[]);
        let mut albums = Vec::new();
        if !song.album.is_empty() {
            albums = forms(&song.album, &self.endings);
        }
        let came_alone = self
            .endings
            .iter()
            .any(|ending| ending.contains(&self.single) && song.album.ends_with(ending.as_str()));
        if !self.single.is_empty() && !albums.contains(&self.single) {
            let place = if came_alone { 1 } else { albums.len() };
            albums.insert(place.min(albums.len()), self.single.clone());
        }
        let mut names = Vec::new();
        for (a, artist) in artists.iter().enumerate() {
            for (b, album) in albums.iter().enumerate() {
                for (c, title) in titles.iter().enumerate() {
                    names.push((a + b + c, [artist, album, title]));
                }
            }
        }
        // Those that change the least come first.
        names.sort_by_key(|(changes, _)| *changes);
        let mut all: Vec<String> = Vec::new();
        for (_, [artist, album, title]) in names {
            for folder in &self.folders {
                let parts = [
                    ("{folder}", folder),
                    ("{artist}", artist),
                    ("{album}", album),
                    ("{title}", title),
                ];
                let name = encode(&fill(&self.file, &parts));
                if !all.contains(&name) {
                    all.push(name);
                }
                if all.len() == MOST_NAMES {
                    return all;
                }
            }
        }
        all
    }
}

/// The ways to write a text in the name of a file, the most likely one first.
fn forms(text: &str, endings: &[String]) -> Vec<String> {
    let text = text::straight(text);
    let mut texts = vec![text.clone()];
    for ending in endings {
        if let Some(short) = text.strip_suffix(ending.as_str()) {
            // "Rain - EP" can be "Rain EP" as well.
            let word = ending.trim_start_matches([' ', '-']);
            texts.extend([short.to_owned(), format!("{short} {word}")]);
        }
    }
    texts.push(without_brackets(&text));
    let mut forms = Vec::new();
    for more in ["", ",.!"] {
        for (colon, quote) in [("", ""), ("-", ""), ("", "-"), ("-", "-")] {
            for text in &texts {
                let text = text
                    .replace('/', " ")
                    .replace(':', colon)
                    .replace('\'', quote);
                let gone = |c: char| "\"?()[]".contains(c) || more.contains(c);
                let text = text.replace(gone, "");
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !text.is_empty() && !forms.contains(&text) {
                    forms.push(text);
                }
            }
        }
    }
    forms
}

fn without_brackets(text: &str) -> String {
    let mut open = 0;
    let mut rest = String::new();
    for c in text.chars() {
        match c {
            '(' | '[' => open += 1,
            ')' | ']' => open = (open - 1).max(0),
            c if open == 0 => rest.push(c),
            _ => {}
        }
    }
    rest
}

/// In one go, so that nothing in a title is taken for something to fill in.
fn fill(name: &str, parts: &[(&str, &String)]) -> String {
    let mut filled = String::new();
    let mut rest = name;
    while let Some(c) = rest.chars().next() {
        match parts.iter().find(|(part, _)| rest.starts_with(part)) {
            Some((part, text)) => {
                filled.push_str(text);
                rest = &rest[part.len()..];
            }
            None => {
                filled.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    filled
}

/// As the site writes the names of files itself.
fn encode(name: &str) -> String {
    let mut encoded = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded += &format!("%{byte:02X}");
        }
    }
    encoded
}

/// The value of a parameter in a link.
pub fn parameter(link: &str, name: &str) -> Option<String> {
    let (_, query) = link.split_once('?')?;
    let query = query.split('#').next()?;
    let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
    let (_, value) = pairs.find(|(other, _)| *other == name)?;
    let mut decoded = Vec::new();
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'+' => decoded.push(b' '),
            b'%' => {
                let digits = [bytes.next()?, bytes.next()?];
                let digits = std::str::from_utf8(&digits).ok()?;
                decoded.push(u8::from_str_radix(digits, 16).ok()?);
            }
            byte => decoded.push(byte),
        }
    }
    Some(text::tidy(&String::from_utf8_lossy(&decoded)))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The example in README.md.
    pub fn example() -> &'static str {
        let readme = include_str!("../README.md");
        let (_, rest) = readme.split_once("`missing.json`:\n\n```json\n").unwrap();
        rest.split_once("```").unwrap().0
    }

    fn missing(title: &str, artist: &str, album: &str) -> Missing {
        Missing {
            song: Wanted {
                id: "1".into(),
                title: title.into(),
                artist: artist.into(),
            },
            album: album.into(),
            path: "x.mp3".into(),
            tries: 0,
            careful: false,
        }
    }

    #[test]
    fn the_likely_names_come_first() {
        let rules = Rules::read(example()).unwrap();
        let place = |song: &Missing, name: &str| {
            let names = rules.names(song);
            assert!(names.len() <= MOST_NAMES);
            names.iter().position(|other| other == name)
        };
        let song = missing("Rain", "Ann Lee", "First");
        assert_eq!(place(&song, "all/Main/Ann%20Lee-First-Rain.mp3"), Some(0));
        assert_eq!(place(&song, "all/Winter/Ann%20Lee-First-Rain.mp3"), Some(1));
        let song = missing("What's \"Up\"? (Live)", "Ann", "One: Two - EP");
        assert_eq!(
            place(
                &song,
                "all/Main/Ann-One%20Two%20-%20EP-Whats%20Up%20Live.mp3"
            ),
            Some(0)
        );
        assert!(place(&song, "all/Main/Ann-One%20Two%20EP-Whats%20Up%20Live.mp3").is_some());
        let song = missing("Rain / Snow", "Ann", "Rain / Snow - Single");
        assert!(place(&song, "all/Main/Ann-Single-Rain%20Snow.mp3").unwrap() < 9);
        // Without an album it can only have come out alone.
        let song = missing("Été {album}", "Ann", "");
        assert_eq!(
            place(&song, "all/Main/Ann-Single-%C3%89t%C3%A9%20%7Balbum%7D.mp3"),
            Some(0)
        );
    }

    #[test]
    fn parameters_of_links_are_read() {
        let link = "http://x.example/y?artist=Ann+Lee&track=A%2FB%20%26+C&album=";
        assert_eq!(parameter(link, "artist").as_deref(), Some("Ann Lee"));
        assert_eq!(parameter(link, "track").as_deref(), Some("A/B & C"));
        assert_eq!(parameter(link, "album").as_deref(), Some(""));
        assert_eq!(parameter(link, "other"), None);
        assert_eq!(parameter("x?a=%2", "a"), None);
        assert_eq!(parameter("x", "a"), None);
    }

    #[test]
    fn incomplete_rules_are_refused() {
        assert!(Rules::read("{}").is_err());
        assert!(Rules::read(&example().replace("{title}", "title")).is_err());
    }

    /// Real names, which can't be here: `MISSING_CHECK` names a file with rules, and one with a
    /// song in each line, "artist | title | album | name".
    #[test]
    #[ignore = "needs private files"]
    fn known_names_are_found() {
        let files = std::env::var("MISSING_CHECK").unwrap();
        let (rules, songs) = files.split_once(',').unwrap();
        let rules = Rules::read(&std::fs::read_to_string(rules).unwrap()).unwrap();
        for line in std::fs::read_to_string(songs).unwrap().lines() {
            let parts: Vec<_> = line.split(" | ").collect();
            let names = rules.names(&missing(parts[1], parts[0], parts[2]));
            let place = names.iter().position(|name| *name == encode(parts[3]));
            println!("{place:?} of {} for {}", names.len(), parts[1]);
        }
    }
}
