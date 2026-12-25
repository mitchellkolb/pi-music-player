//! Which song comes next.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// How many songs Back can go through. The player runs for months, so there is a limit.
const HISTORY: usize = 500;

/// What somebody last tapped for a song. It can only be one of these, so a song is never
/// liked and disliked at the same time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tap {
    /// A like that was taken back. Not the same as never having tapped anything.
    Neither,
    Liked,
    Disliked,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum List {
    /// Every song that isn't disliked.
    #[default]
    All,
    Liked,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub tap: Option<Tap>,
}

pub struct Playlist {
    /// Every song on the device, sorted by artist and title.
    songs: Vec<Entry>,
    /// Where each of them is in `songs`.
    places: HashMap<PathBuf, usize>,
    list: List,
    shuffle: bool,
    /// In random order, the way taken so far. Back and Skip move through it.
    /// In fixed order, only the current song.
    history: Vec<PathBuf>,
    position: usize,
    /// Songs that don't come up again until all the others have.
    played: HashSet<PathBuf>,
    /// Taps made since the start. They are newer than anything the library says.
    tapped: HashMap<PathBuf, Option<Tap>>,
}

impl Default for Playlist {
    fn default() -> Self {
        Self {
            songs: Vec::new(),
            places: HashMap::new(),
            list: List::All,
            shuffle: true,
            history: Vec::new(),
            position: 0,
            played: HashSet::new(),
            tapped: HashMap::new(),
        }
    }
}

impl Playlist {
    /// Replaces what is known about the songs. The current song stays the current one.
    pub fn set_songs(&mut self, mut songs: Vec<Entry>) {
        for song in &mut songs {
            if let Some(tap) = self.tapped.get(&song.path) {
                song.tap = *tap;
            }
        }
        let places = songs.iter().enumerate();
        self.places = places.map(|(at, song)| (song.path.clone(), at)).collect();
        self.songs = songs;
    }

    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    pub fn list(&self) -> List {
        self.list
    }

    pub fn set_list(&mut self, list: List) {
        self.list = list;
    }

    pub fn has_liked_songs(&self) -> bool {
        self.songs.iter().any(|song| song.tap == Some(Tap::Liked))
    }

    /// Random or fixed order. The current song stays the current one.
    pub fn set_shuffle(&mut self, shuffle: bool) {
        if self.shuffle != shuffle {
            self.shuffle = shuffle;
            self.history = self.current().map(Path::to_owned).into_iter().collect();
            self.position = 0;
        }
    }

    pub fn tap(&self, path: &Path) -> Option<Tap> {
        self.songs[*self.places.get(path)?].tap
    }

    pub fn set_tap(&mut self, path: &Path, tap: Option<Tap>) {
        self.tapped.insert(path.to_owned(), tap);
        if let Some(place) = self.places.get(path) {
            self.songs[*place].tap = tap;
        }
    }

    pub fn current(&self) -> Option<&Path> {
        self.history.get(self.position).map(PathBuf::as_path)
    }

    /// Whether the current song belongs to the chosen list.
    pub fn current_fits(&self) -> bool {
        self.current().is_some_and(|path| self.has(path))
    }

    /// Moves on to another song of the chosen list. Without one, there is no current song.
    pub fn next(&mut self) {
        let next = if self.shuffle {
            let ahead = self.position + 1..self.history.len();
            if let Some(position) = ahead.into_iter().find(|&at| self.has(&self.history[at])) {
                self.position = position;
                return;
            }
            self.random()
        } else {
            // Without a current song, begin anywhere. Otherwise every start of the player
            // would begin with the same few songs.
            let after = self
                .place()
                .map_or_else(|| fastrand::usize(..=self.songs.len()), |place| place + 1);
            let (before, after) = self.songs.split_at(after);
            let mut songs = after.iter().chain(before);
            songs
                .find(|song| self.fits(song))
                .map(|song| song.path.clone())
        };
        match next {
            Some(path) => self.add(path),
            None => {
                self.history.clear();
                self.position = 0;
            }
        }
    }

    /// Goes one song back. In random order that is the way it came, and it stays at the first.
    pub fn previous(&mut self) {
        if self.shuffle {
            let mut before = self.history[..self.position].iter();
            if let Some(position) = before.rposition(|path| self.has(path)) {
                self.position = position;
            }
        } else if let Some(place) = self.place() {
            let (before, after) = self.songs.split_at(place);
            let mut songs = before.iter().rev().chain(after.iter().rev());
            if let Some(song) = songs.find(|song| self.fits(song)) {
                self.add(song.path.clone());
            }
        }
    }

    /// Goes to this song, whatever the chosen list is.
    pub fn go_to(&mut self, path: &Path) {
        match self.history.iter().rposition(|song| song == path) {
            Some(position) => self.position = position,
            None => self.add(path.to_owned()),
        }
    }

    fn fits(&self, song: &Entry) -> bool {
        match self.list {
            List::All => song.tap != Some(Tap::Disliked),
            List::Liked => song.tap == Some(Tap::Liked),
        }
    }

    fn has(&self, path: &Path) -> bool {
        let place = self.places.get(path);
        place.is_some_and(|place| self.fits(&self.songs[*place]))
    }

    /// Where the current song is in the fixed order.
    fn place(&self) -> Option<usize> {
        self.places.get(self.current()?).copied()
    }

    fn add(&mut self, path: PathBuf) {
        self.played.insert(path.clone());
        if !self.shuffle {
            self.history.clear();
        } else if self.history.len() == HISTORY {
            self.history.remove(0);
        }
        self.history.push(path);
        self.position = self.history.len() - 1;
    }

    fn random(&mut self) -> Option<PathBuf> {
        let mut choice = self.not_played();
        if choice.is_empty() {
            // Every song of this list has played, so a new round begins.
            let mut played = std::mem::take(&mut self.played);
            played.retain(|path| !self.has(path));
            self.played = played;
            choice = self.not_played();
        }
        let only = || self.current().filter(|path| self.has(path));
        fastrand::choice(choice).or_else(only).map(Path::to_owned)
    }

    /// The songs that can come next, without the one that is playing now.
    fn not_played(&self) -> Vec<&Path> {
        self.songs
            .iter()
            .filter(|song| self.fits(song) && !self.played.contains(&song.path))
            .map(|song| song.path.as_path())
            .filter(|path| self.current() != Some(path))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(count: usize) -> Playlist {
        let mut playlist = Playlist::default();
        let song = |n: usize| Entry {
            path: n.to_string().into(),
            tap: None,
        };
        playlist.set_songs((0..count).map(song).collect());
        playlist.next();
        playlist
    }

    fn current(playlist: &Playlist) -> PathBuf {
        playlist.current().unwrap().to_owned()
    }

    fn tap(playlist: &mut Playlist, song: usize, tap: Tap) {
        playlist.set_tap(Path::new(&song.to_string()), Some(tap));
    }

    /// The next songs, starting with the current one.
    fn songs(playlist: &mut Playlist, count: usize) -> Vec<PathBuf> {
        let mut songs = Vec::new();
        for _ in 0..count {
            songs.push(current(playlist));
            playlist.next();
        }
        songs
    }

    #[test]
    fn nothing_repeats_until_every_song_has_played() {
        let mut playlist = playlist(30);
        let mut last = None;
        for _ in 0..20 {
            let round = songs(&mut playlist, 30);
            assert_eq!(round.iter().collect::<HashSet<_>>().len(), 30);
            assert_ne!(last.as_ref(), round.first());
            last = round.last().cloned();
        }
    }

    #[test]
    fn looking_at_another_list_or_order_does_not_start_the_round_again() {
        let mut playlist = playlist(30);
        for song in 0..5 {
            tap(&mut playlist, song, Tap::Liked);
        }
        let mut heard = songs(&mut playlist, 10);
        playlist.set_list(List::Liked);
        playlist.set_list(List::All);
        playlist.set_shuffle(false);
        playlist.set_shuffle(true);
        heard.extend(songs(&mut playlist, 20));
        assert_eq!(heard.iter().collect::<HashSet<_>>().len(), 30);
    }

    #[test]
    fn a_disliked_song_is_in_neither_list_and_back_does_not_reach_it() {
        for shuffle in [true, false] {
            let mut playlist = playlist(6);
            playlist.set_shuffle(shuffle);
            tap(&mut playlist, 1, Tap::Liked);
            tap(&mut playlist, 2, Tap::Liked);
            songs(&mut playlist, 6);
            tap(&mut playlist, 2, Tap::Disliked);
            for list in [List::All, List::Liked] {
                playlist.set_list(list);
                playlist.next();
                let expected = if list == List::All { 5 } else { 1 };
                let heard = songs(&mut playlist, 40);
                assert!(!heard.contains(&"2".into()));
                assert_eq!(heard.iter().collect::<HashSet<_>>().len(), expected);
                for _ in 0..60 {
                    playlist.previous();
                    assert_ne!(playlist.current(), Some(Path::new("2")));
                }
            }
        }
    }

    #[test]
    fn previous_goes_back_the_way_it_came() {
        let mut playlist = playlist(5);
        let heard = songs(&mut playlist, 3);
        playlist.previous();
        assert_eq!(current(&playlist), heard[2]);
        playlist.previous();
        assert_eq!(current(&playlist), heard[1]);
        for _ in 0..3 {
            playlist.previous();
        }
        assert_eq!(current(&playlist), heard[0]);
        // Forwards again, it is the same way.
        assert_eq!(songs(&mut playlist, 3), heard);
    }

    #[test]
    fn the_way_back_does_not_grow_for_months() {
        let mut playlist = playlist(3);
        let heard = songs(&mut playlist, 2 * HISTORY);
        assert_eq!(playlist.history.len(), HISTORY);
        playlist.previous();
        assert_eq!(playlist.current(), heard.last().map(PathBuf::as_path));
    }

    #[test]
    fn back_works_after_every_song_was_disliked() {
        let mut playlist = playlist(2);
        playlist.next();
        for song in 0..2 {
            tap(&mut playlist, song, Tap::Disliked);
        }
        playlist.next();
        playlist.previous();
        assert_eq!(playlist.current(), None);
    }

    #[test]
    fn without_shuffle_the_order_is_fixed() {
        let mut playlist = playlist(4);
        let playing = current(&playlist);
        playlist.set_shuffle(false);
        assert_eq!(current(&playlist), playing);
        playlist.go_to(Path::new("1"));
        assert_eq!(
            songs(&mut playlist, 5),
            ["1", "2", "3", "0", "1"].map(PathBuf::from)
        );
        playlist.go_to(Path::new("1"));
        playlist.previous();
        assert_eq!(current(&playlist), Path::new("0"));
        playlist.previous();
        assert_eq!(current(&playlist), Path::new("3"));
    }

    #[test]
    fn newer_information_keeps_the_current_song_and_the_taps() {
        let mut playlist = playlist(5);
        let playing = current(&playlist);
        tap(&mut playlist, 3, Tap::Disliked);
        let old = playlist.songs.iter().map(|song| Entry {
            path: song.path.clone(),
            tap: Some(Tap::Liked),
        });
        let old = old.collect();
        playlist.set_songs(old);
        assert_eq!(current(&playlist), playing);
        assert_eq!(playlist.tap(Path::new("3")), Some(Tap::Disliked));
        assert_eq!(playlist.tap(Path::new("4")), Some(Tap::Liked));
    }

    #[test]
    fn very_short_lists_work() {
        for shuffle in [true, false] {
            let mut empty = playlist(0);
            empty.set_shuffle(shuffle);
            empty.next();
            empty.previous();
            assert_eq!(empty.current(), None);

            let mut one = playlist(1);
            one.set_shuffle(shuffle);
            one.next();
            assert_eq!(one.current(), Some(Path::new("0")));
            tap(&mut one, 0, Tap::Disliked);
            one.next();
            assert_eq!(one.current(), None);
            one.previous();
            assert_eq!(one.current(), None);
            one.go_to(Path::new("0"));
            assert_eq!(one.current(), Some(Path::new("0")));
        }
    }
}
