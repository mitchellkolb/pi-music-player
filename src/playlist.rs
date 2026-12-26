//! Which song comes next.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// How many songs Back can go through. The player runs for months, so there is a limit.
const HISTORY: usize = 500;
/// How often a liked song plays in random order while every other song plays once.
const LIKED: usize = 2;

/// What somebody last tapped for a song. It can only be one of these, so a song is never
/// liked and disliked at the same time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tap {
    /// A like or dislike that was taken back. Not the same as never having tapped anything.
    Neither,
    Liked,
    Disliked,
}

impl Tap {
    /// As it is saved.
    pub fn name(self) -> &'static str {
        match self {
            Self::Neither => "neither",
            Self::Liked => "liked",
            Self::Disliked => "disliked",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let all = [Self::Neither, Self::Liked, Self::Disliked];
        all.into_iter().find(|tap| tap.name() == name)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum List {
    /// Every song that isn't disliked.
    #[default]
    All,
    Liked,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub tap: Option<Tap>,
    /// Which tap it was. Later ones have higher numbers.
    pub turn: i64,
    /// Its file was removed, so it is only here for its dislike.
    pub gone: bool,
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
    /// How often songs have played in this round. A new one begins when none is left.
    played: HashMap<PathBuf, usize>,
    /// Taps that the library doesn't know yet, with their turns and numbers. They are newer
    /// than anything it says.
    tapped: HashMap<PathBuf, (Option<Tap>, i64, u64)>,
    /// The highest turn so far.
    turn: i64,
    /// How many taps there were.
    taps: u64,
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
            played: HashMap::new(),
            tapped: HashMap::new(),
            turn: 0,
            taps: 0,
        }
    }
}

impl Playlist {
    /// Replaces what is known about the songs. The current song stays the current one.
    /// `seen` is how many of the taps the library knew when it said this.
    pub fn set_songs(&mut self, mut songs: Vec<Entry>, seen: u64) {
        self.tapped.retain(|_, (.., number)| *number > seen);
        for song in &mut songs {
            self.turn = self.turn.max(song.turn);
            if let Some(tapped) = self.tapped.get(&song.path) {
                song.tap = tapped.0;
                // The library knows better when it could only be read later.
                song.turn = song.turn.max(tapped.1);
            }
        }
        let places = songs.iter().enumerate();
        self.places = places.map(|(at, song)| (song.path.clone(), at)).collect();
        self.songs = songs;
    }

    pub fn is_empty(&self) -> bool {
        self.songs.iter().all(|song| song.gone)
    }

    pub fn list(&self) -> List {
        self.list
    }

    pub fn set_list(&mut self, list: List) {
        self.list = list;
    }

    pub fn has_liked_songs(&self) -> bool {
        self.songs
            .iter()
            .any(|song| song.tap == Some(Tap::Liked) && !song.gone)
    }

    pub fn count(&self, tap: Tap) -> usize {
        let tapped = self.songs.iter().filter(|song| song.tap == Some(tap));
        tapped.count()
    }

    /// The songs that were tapped like this, the latest first.
    pub fn tapped(&self, tap: Tap) -> Vec<&Entry> {
        let tapped = self.songs.iter().filter(|song| song.tap == Some(tap));
        let mut tapped: Vec<&Entry> = tapped.collect();
        tapped.sort_by_key(|song| Reverse(song.turn));
        tapped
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

    pub fn has_file(&self, path: &Path) -> bool {
        let place = self.places.get(path);
        place.is_some_and(|place| !self.songs[*place].gone)
    }

    /// A tap that the library doesn't know yet, also for a song that isn't on the device.
    pub fn new_tap(&self, path: &Path) -> Option<Option<Tap>> {
        self.tapped.get(path).map(|(tap, ..)| *tap)
    }

    pub fn set_tap(&mut self, path: &Path, tap: Option<Tap>) {
        self.turn += 1;
        self.taps += 1;
        self.tapped
            .insert(path.to_owned(), (tap, self.turn, self.taps));
        if let Some(place) = self.places.get(path) {
            let song = &mut self.songs[*place];
            (song.tap, song.turn) = (tap, self.turn);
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
            _ if song.gone => false,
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
        *self.played.entry(path.clone()).or_default() += 1;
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
            played.retain(|path, _| !self.has(path));
            self.played = played;
            choice = self.not_played();
        }
        // A liked song doesn't come back soon, unless only such songs are left.
        let recent = self.recent();
        let rested = choice.iter().filter(|path| !recent.contains(*path));
        let rested: Vec<&Path> = rested.copied().collect();
        let only = || self.current().filter(|path| self.has(path));
        fastrand::choice(rested)
            .or_else(|| fastrand::choice(choice))
            .or_else(only)
            .map(Path::to_owned)
    }

    /// The songs that can come next, without the one that is playing now. One that can still
    /// play twice is in there twice, so that it is twice as likely.
    fn not_played(&self) -> Vec<&Path> {
        let left = |song: &Entry| {
            let often = match (self.list, song.tap) {
                (List::All, Some(Tap::Liked)) => LIKED,
                _ => 1,
            };
            often.saturating_sub(self.played.get(&song.path).copied().unwrap_or(0))
        };
        self.songs
            .iter()
            .filter(|song| self.fits(song) && self.current() != Some(&song.path))
            .flat_map(|song| std::iter::repeat_n(song.path.as_path(), left(song)))
            .collect()
    }

    /// The last songs, up to a quarter of the list.
    fn recent(&self) -> HashSet<&Path> {
        let songs = self.songs.iter().filter(|song| self.fits(song)).count();
        let played = self.history.iter().rev().take(songs / 4);
        played.map(PathBuf::as_path).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(count: usize) -> Playlist {
        let mut playlist = Playlist::default();
        let song = |n: usize| Entry {
            path: n.to_string().into(),
            ..Entry::default()
        };
        playlist.set_songs((0..count).map(song).collect(), 0);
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
        // The liked ones play twice.
        heard.extend(songs(&mut playlist, 25));
        assert_eq!(heard.iter().collect::<HashSet<_>>().len(), 30);
    }

    #[test]
    fn liked_songs_play_twice_as_often_but_not_soon_again() {
        let mut playlist = playlist(100);
        for song in 0..40 {
            tap(&mut playlist, song, Tap::Liked);
        }
        for _ in 0..10 {
            let round = songs(&mut playlist, 140);
            for song in 0..100 {
                let song = PathBuf::from(song.to_string());
                let times = round.iter().filter(|other| **other == song).count();
                let liked = playlist.tap(&song) == Some(Tap::Liked);
                assert_eq!(times, if liked { 2 } else { 1 }, "{song:?}");
            }
        }
        // With as many others left, there is always one that has rested.
        let mut playlist = self::playlist(100);
        for song in 0..40 {
            tap(&mut playlist, song, Tap::Liked);
        }
        let heard = songs(&mut playlist, 60);
        for (n, song) in heard.iter().enumerate() {
            let soon = &heard[n + 1..(n + 25).min(heard.len())];
            assert!(!soon.contains(song), "{song:?}");
        }
        // In their own list, every one plays once.
        playlist.set_list(List::Liked);
        playlist.played.clear();
        playlist.next();
        let round = songs(&mut playlist, 40);
        assert_eq!(round.iter().collect::<HashSet<_>>().len(), 40);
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
            ..Entry::default()
        });
        let old = old.collect();
        playlist.set_songs(old, 0);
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

    #[test]
    fn a_song_taken_off_a_list_is_treated_like_any_other() {
        let mut playlist = playlist(6);
        for song in [2, 4, 1] {
            tap(&mut playlist, song, Tap::Disliked);
        }
        tap(&mut playlist, 0, Tap::Liked);
        let paths = |playlist: &Playlist, tap| {
            let songs = playlist.tapped(tap).into_iter();
            songs.map(|song| song.path.clone()).collect::<Vec<_>>()
        };
        // The latest first.
        let expected = ["1", "4", "2"].map(PathBuf::from);
        assert_eq!(paths(&playlist, Tap::Disliked), expected);
        assert_eq!(playlist.count(Tap::Disliked), 3);

        songs(&mut playlist, 6);
        tap(&mut playlist, 4, Tap::Neither);
        assert_eq!(
            paths(&playlist, Tap::Disliked),
            ["1", "2"].map(PathBuf::from)
        );
        let heard = songs(&mut playlist, 12);
        assert!(heard.contains(&"4".into()) && !heard.contains(&"2".into()));

        // Put back, it is the latest.
        tap(&mut playlist, 2, Tap::Disliked);
        assert_eq!(
            paths(&playlist, Tap::Disliked),
            ["2", "1"].map(PathBuf::from)
        );
        tap(&mut playlist, 0, Tap::Neither);
        assert!(!playlist.has_liked_songs());
        assert_eq!(playlist.count(Tap::Liked), 0);
    }

    #[test]
    fn taps_from_before_the_start_are_older_than_new_ones() {
        let entry = |name: &str, turn| Entry {
            path: name.into(),
            tap: Some(Tap::Liked),
            turn,
            ..Entry::default()
        };
        let known = vec![entry("a", 7), entry("b", 90), entry("c", 8)];
        let mut playlist = Playlist::default();
        playlist.set_songs(known.clone(), 0);
        playlist.set_tap(Path::new("a"), Some(Tap::Liked));
        // The library says once more what it has, and hasn't saved the last tap yet.
        playlist.set_songs(known, 0);
        let songs = playlist.tapped(Tap::Liked).into_iter();
        let songs: Vec<_> = songs.map(|song| song.path.clone()).collect();
        assert_eq!(songs, ["a", "b", "c"].map(PathBuf::from));

        // At first the disk couldn't be read, so nobody knew how many there were.
        let mut playlist = Playlist::default();
        let unknown = ["a", "b", "c"].map(|name| Entry {
            tap: None,
            ..entry(name, 0)
        });
        playlist.set_songs(unknown.to_vec(), 0);
        playlist.set_tap(Path::new("c"), Some(Tap::Liked));
        playlist.set_songs(vec![entry("a", 7), entry("b", 8), entry("c", 9)], 0);
        let songs = playlist.tapped(Tap::Liked).into_iter();
        let songs: Vec<_> = songs.map(|song| song.path.clone()).collect();
        assert_eq!(songs, ["c", "b", "a"].map(PathBuf::from));
    }
}
