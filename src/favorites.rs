//! Reads the page of the music site that lists the liked and the disliked songs.
//!
//! The page can be very long, so it is read piece by piece, and only the songs are kept. If it
//! isn't certain that this is the whole page, there is no result at all, because half a list
//! would take away likes.

use crate::{
    missing,
    playlist::Tap,
    site::{self, Parts},
    text::{self, straight},
};

/// Nothing on the page that matters is longer, in bytes.
const LONGEST: usize = 4096;
const MOST: usize = 50_000;

/// Tags that don't begin a new line.
const INLINE: [&str; 12] = [
    "a", "b", "i", "em", "strong", "span", "font", "u", "img", "small", "big", "input",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Favorite {
    /// Missing if the page doesn't tell.
    pub id: Option<String>,
    pub title: String,
    pub artist: String,
    /// Empty if the page doesn't tell.
    pub album: String,
    pub tap: Tap,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Liked = 0,
    Disliked = 1,
}

#[derive(Default)]
enum Inside {
    #[default]
    Text,
    /// Between `<` and `>`, with the quote that is open.
    Tag(Option<u8>),
    Comment,
    /// A script or a style sheet, up to its end.
    Code,
}

/// What of a part has been seen so far.
#[derive(Default)]
struct Seen {
    heading: bool,
    /// It says that there is nothing in it.
    nothing: bool,
    /// Some songs have an id, so lines without one are something else.
    ids: bool,
}

/// A page that is being read.
pub struct Unread {
    parts: Parts,
    /// The parameter with the album in the links of a song.
    album_in_link: Option<String>,
    inside: Inside,
    tag: Vec<u8>,
    line: Vec<u8>,
    /// The line as it was before its first link.
    before_link: Option<Vec<u8>>,
    id: Option<String>,
    album: Option<String>,
    /// The last line that wasn't a song. It can be the name of the artist.
    above: String,
    part: Option<Part>,
    seen: [Seen; 2],
    ended: bool,
    songs: Vec<Favorite>,
}

impl Unread {
    pub fn new(mut parts: Parts, album_in_link: Option<String>) -> Self {
        for text in [
            &mut parts.liked,
            &mut parts.disliked,
            &mut parts.nothing,
            &mut parts.between,
            &mut parts.end,
        ]
        .into_iter()
        .chain(&mut parts.others)
        .chain(&mut parts.id_after)
        {
            *text = straight(text);
        }
        Self {
            parts,
            album_in_link,
            inside: Inside::Text,
            tag: Vec::new(),
            line: Vec::new(),
            before_link: None,
            id: None,
            album: None,
            above: String::new(),
            part: None,
            seen: Default::default(),
            ended: false,
            songs: Vec::new(),
        }
    }

    pub fn read(&mut self, piece: &[u8]) {
        for &byte in piece {
            match &mut self.inside {
                Inside::Text if byte == b'<' => self.inside = Inside::Tag(None),
                Inside::Text => add(&mut self.line, byte),
                Inside::Tag(quote) => {
                    match quote {
                        Some(open) if *open == byte => *quote = None,
                        Some(_) => {}
                        // A quote in the text of a tag that isn't one would swallow the page.
                        None if matches!(byte, b'"' | b'\'') && self.tag.contains(&b'=') => {
                            *quote = Some(byte);
                        }
                        None if byte == b'>' => {
                            let tag = std::mem::take(&mut self.tag);
                            self.inside = self.end_tag(&String::from_utf8_lossy(&tag));
                            continue;
                        }
                        None => {}
                    }
                    add(&mut self.tag, byte);
                    if self.tag == b"!--" {
                        self.inside = Inside::Comment;
                    }
                }
                Inside::Comment | Inside::Code => {
                    add_last(&mut self.tag, byte);
                    let end: &[&[u8]] = match self.inside {
                        Inside::Comment => &[b"-->"],
                        _ => &[b"</script>", b"</style>"],
                    };
                    let seen = self.tag.to_ascii_lowercase();
                    if end.iter().any(|end| seen.ends_with(end)) {
                        self.tag.clear();
                        self.inside = Inside::Text;
                    }
                }
            }
        }
    }

    fn end_tag(&mut self, tag: &str) -> Inside {
        let name = tag.split(|c: char| c.is_whitespace() || c == '/');
        let mut name = name.filter(|part| !part.is_empty());
        let name = name.next().unwrap_or_default().to_ascii_lowercase();
        let end = self.parts.end.trim_matches(['<', '>']);
        self.ended |= tag.trim().eq_ignore_ascii_case(end);
        if name == "script" || name == "style" {
            return match tag.starts_with('/') {
                true => Inside::Text,
                false => Inside::Code,
            };
        }
        if name == "a" && !tag.starts_with('/') && !self.line.trim_ascii().is_empty() {
            self.before_link.get_or_insert_with(|| self.line.clone());
        }
        if name == "a"
            && let Some(parameter) = &self.album_in_link
            && let Some(album) =
                site::attribute(tag, "href").and_then(|link| missing::parameter(&link, parameter))
        {
            self.album.get_or_insert(album);
        }
        let tag = straight(&text::decode(tag));
        let mut before = self.parts.id_after.iter();
        if let Some((_, id)) = before.find_map(|before| tag.split_once(before)) {
            let id = id.trim_start_matches(['"', '\'', ' ', '\\']);
            let id: String = id.chars().take_while(|c| is_id(*c)).collect();
            if !id.is_empty() {
                self.id.get_or_insert(id);
            }
        }
        if !INLINE.contains(&name.as_str()) {
            self.end_line();
        }
        Inside::Text
    }

    fn end_line(&mut self) {
        let line = std::mem::take(&mut self.line);
        let line = self.before_link.take().unwrap_or(line);
        let id = self.id.take();
        let album = self.album.take().unwrap_or_default();
        let line = straight(&text::decode(&String::from_utf8_lossy(&line)));
        let line = text::tidy(&line);
        self.ended |= line.contains(&self.parts.end);
        if line.is_empty() {
            return;
        }
        for (heading, part) in [
            (&self.parts.liked, Part::Liked),
            (&self.parts.disliked, Part::Disliked),
        ] {
            if line.starts_with(heading.as_str()) {
                self.part = Some(part);
                self.seen[part as usize].heading = true;
                return;
            }
        }
        if (self.parts.others.iter()).any(|heading| line.starts_with(heading.as_str())) {
            self.part = None;
            return;
        }
        let Some(part) = self.part else { return };
        let seen = &mut self.seen[part as usize];
        // It can look like a song, for example "… yet. Add some by pressing the heart".
        if id.is_none() && line.contains(&self.parts.nothing) {
            seen.nothing = true;
            return;
        }
        let ending = format!("{}{}", self.parts.between, self.above);
        let song = match line.strip_suffix(&ending) {
            Some(title) if !self.above.is_empty() => Some((title, self.above.as_str())),
            // A title can contain "by" as well.
            _ => line.rsplit_once(&self.parts.between),
        };
        let (title, artist) = match song {
            Some(song) => song,
            None if id.is_some() => (line.as_str(), ""),
            None => {
                self.above = line;
                return;
            }
        };
        let (title, artist) = (title.trim().to_owned(), artist.trim().to_owned());
        seen.ids |= id.is_some();
        if id.is_none() && !line.ends_with(&ending) {
            // It can also be an artist with "by" in the name.
            self.above = line;
        }
        // One more than allowed shows that there are too many.
        if self.songs.len() <= MOST {
            self.songs.push(Favorite {
                id,
                title,
                artist,
                album,
                tap: match part {
                    Part::Liked => Tap::Liked,
                    Part::Disliked => Tap::Disliked,
                },
            });
        }
    }

    /// The songs, if this was the whole page and all of it made sense.
    pub fn finish(mut self) -> Option<Vec<Favorite>> {
        self.end_line();
        let mut songs = self.songs;
        for (seen, tap) in self.seen.iter().zip([Tap::Liked, Tap::Disliked]) {
            if seen.ids {
                songs.retain(|song| song.tap != tap || song.id.is_some());
            }
            let empty = !songs.iter().any(|song| song.tap == tap);
            if !seen.heading || empty && !seen.nothing {
                return None;
            }
        }
        (self.ended && songs.len() <= MOST).then_some(songs)
    }
}

fn is_id(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn add(text: &mut Vec<u8>, byte: u8) {
    if text.len() < LONGEST {
        text.push(byte);
    }
}

/// Keeps only the last few bytes.
fn add_last(text: &mut Vec<u8>, byte: u8) {
    if text.len() >= 16 {
        text.remove(0);
    }
    text.push(byte);
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn parts() -> Parts {
        Parts {
            liked: "Your best songs".into(),
            disliked: "Your worst songs".into(),
            others: vec!["Your best artists".into()],
            nothing: "Nothing here".into(),
            id_after: vec!["takeoff(".into()],
            between: " by ".into(),
            end: "</html>".into(),
        }
    }

    fn read(page: &str, size: usize) -> Option<Vec<(String, String, String, Tap)>> {
        let mut unread = Unread::new(parts(), None);
        page.as_bytes()
            .chunks(size)
            .for_each(|piece| unread.read(piece));
        let songs = unread.finish()?.into_iter();
        let songs = songs.map(|song| {
            let id = song.id.unwrap_or_default();
            (id, song.title, song.artist, song.tap)
        });
        Some(songs.collect())
    }

    const PAGE: &str = r##"<html><head><script>if (a < b) "Your best songs"</script></head><body>
        <p>Whatever is among "Your best songs" is by us.</p>
        <h2><b>Y</b>our best artists...</h2><div>Songs by Nobody</div>
        <h2><b>Y</b><i>our best songs...</i></h2>
        <!-- <div>Hidden by Ann <a href='takeoff("9")'>x</a></div> -->
        <div class="block"><b>Ann &amp; Bob</b><br>
        <a href="https://example.com/?a=1&b=2"><img src="buy.gif"></a> Down by the Sea by Ann &amp; Bob
        &nbsp; <a href="#" onclick='takeoff("12"); return false;'>remove</a><br>
        <img src="x>y.gif"> Caf&eacute; / Love by Ann &amp; Bob <a href="javascript:takeoff(&quot;a-3&quot;)">remove</a></div>
        <div><b>Stand by Me Band</b><br>Rain by Stand by Me Band <a href='javascript:takeoff("4")'>remove</a></div>
        <h2>Your worst songs...</h2>
        <div><b>Cid</b><br>Noise by Cid <a href="back.html">bring back</a></div>
        </body></html>"##;

    #[test]
    fn songs_are_found_in_both_parts_however_the_page_arrives() {
        let song = |id: &str, title: &str, artist: &str, tap| {
            (id.into(), title.into(), artist.into(), tap)
        };
        let expected = vec![
            song("12", "Down by the Sea", "Ann & Bob", Tap::Liked),
            song("a-3", "Café / Love", "Ann & Bob", Tap::Liked),
            song("4", "Rain", "Stand by Me Band", Tap::Liked),
            song("", "Noise", "Cid", Tap::Disliked),
        ];
        for size in [1, 7, 100_000] {
            assert_eq!(read(PAGE, size), Some(expected.clone()), "{size}");
        }
    }

    #[test]
    fn anything_but_the_whole_page_has_no_result() {
        let nothing = "<h2>Your best songs</h2><p>Nothing here yet.</p>
            <h2>Your worst songs</h2><p>Nothing here yet.</p></html>";
        assert_eq!(read(nothing, 10), Some(vec![]));
        for cut in (0..PAGE.len()).step_by(13) {
            assert_eq!(
                read(&PAGE[..PAGE.floor_char_boundary(cut)], 100),
                None,
                "{cut}"
            );
        }
        for page in [
            "<html><form>Email Password</form></html>",
            // It says neither that there are songs nor that there are none.
            &nothing.replacen("Nothing here", "Oops", 1),
            &nothing.replace("Your worst", "Your other"),
            &"<div>".repeat(100_000),
            &"\"'<".repeat(100_000),
        ] {
            assert_eq!(read(page, 1000), None);
        }
    }

    #[test]
    fn the_sentence_for_an_empty_part_is_never_a_song() {
        let page =
            "<h2>Your best songs</h2><p>Nothing here yet. Add some by pressing the heart.</p>
            <h2>Your worst songs</h2><p>Nothing here yet.</p></html>";
        assert_eq!(read(page, 100), Some(vec![]));
        // But a song can be called like that.
        let page = page.replacen(
            "<p>Nothing here yet. Add some by pressing the heart.</p>",
            "Nothing here by Ann <a href='x:takeoff(\"1\")'>remove</a>",
            1,
        );
        let song = ("1".into(), "Nothing here".into(), "Ann".into(), Tap::Liked);
        assert_eq!(read(&page, 100), Some(vec![song]));
    }

    #[test]
    fn both_kinds_of_quotes_and_of_links_are_understood() {
        let read = |page: &str, nothing: &str| {
            let mut unread = Unread::new(
                Parts {
                    liked: "Ann's best".into(),
                    disliked: "Ann’s worst".into(),
                    nothing: nothing.into(),
                    id_after: vec!["takeoff(".into(), "takeback(".into()],
                    ..parts()
                },
                None,
            );
            unread.read(page.as_bytes());
            unread.finish()
        };
        let empty = "<h2>Ann&rsquo;s best</h2>There isn&rsquo;t any<h2>Ann's worst</h2>\
            There isn't any</html>";
        assert_eq!(read(empty, "isn’t any"), Some(vec![]));
        assert_eq!(read(empty, "isn't any"), Some(vec![]));
        let page = empty.replace(
            "There isn't any",
            "Rain by Bob <a href='x:takeback(\"7\")'>bring back</a>",
        );
        let songs = read(&page, "isn't any").unwrap();
        assert_eq!(songs[0].id.as_deref(), Some("7"));
        assert_eq!(songs[0].tap, Tap::Disliked);
    }

    #[test]
    fn the_album_is_in_a_link_beside_the_song() {
        let page = "<h2>Your best songs</h2><div><b>Ann</b><br>
            <a href='http://x.example/buy?artist=Ann&amp;track=Rain&amp;album=One%3A+Two+%26+3' class='x'><img></a>
            <a href='http://x.example/buy?artist=Ann&amp;track=Rain&amp;album=One%3A+Two+%26+3' class='x' target='_blank'>Rain by Ann</a>
            &nbsp; <a href='#' onclick='takeoff(&quot;1&quot;);'>remove</a><br>
            Snow by Ann <a href='#' onclick='takeoff(&quot;2&quot;);'>remove</a><br></div>
            <h2>Your worst songs</h2>Nothing here</html>";
        for (parameter, expected) in [
            (Some("album"), "One: Two & 3"),
            (Some("al"), ""),
            (None, ""),
        ] {
            let mut unread = Unread::new(parts(), parameter.map(str::to_owned));
            unread.read(page.as_bytes());
            let songs = unread.finish().unwrap();
            let songs: Vec<_> = songs
                .iter()
                .map(|song| (&*song.title, &*song.album))
                .collect();
            assert_eq!(songs, [("Rain", expected), ("Snow", "")]);
        }
    }

    #[test]
    fn an_endless_page_does_not_fill_the_memory() {
        let mut unread = Unread::new(parts(), None);
        unread.read(b"<h2>Your best songs</h2>");
        for _ in 0..MOST + 10 {
            unread.read(b"a by b<br>");
        }
        unread.read(&vec![b'x'; 1 << 20]);
        assert_eq!(unread.songs.len(), MOST + 1);
        assert!(unread.line.len() <= LONGEST);
        assert_eq!(unread.finish(), None);
    }
}
