//! The order in which songs are played.

use std::path::{Path, PathBuf};

/// Every song once, in random order, then all of them again in a new order.
#[derive(Default)]
pub struct Playlist {
    songs: Vec<PathBuf>,
    position: usize,
}

impl Playlist {
    pub fn shuffled(mut songs: Vec<PathBuf>) -> Self {
        fastrand::shuffle(&mut songs);
        Self { songs, position: 0 }
    }

    pub fn len(&self) -> usize {
        self.songs.len()
    }

    pub fn current(&self) -> Option<&Path> {
        self.songs.get(self.position).map(PathBuf::as_path)
    }

    pub fn next(&mut self) {
        self.position += 1;
        if self.position < self.songs.len() {
            return;
        }
        self.position = 0;
        let ended = self.songs.last().cloned();
        fastrand::shuffle(&mut self.songs);
        // The song that just ended must not start again straight away.
        if self.songs.first() == ended.as_ref()
            && let [first, .., last] = &mut self.songs[..]
        {
            std::mem::swap(first, last);
        }
    }

    /// Goes one song back, or stays at the first one.
    pub fn previous(&mut self) {
        self.position = self.position.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn playlist(count: usize) -> Playlist {
        Playlist::shuffled((0..count).map(|n| n.to_string().into()).collect())
    }

    #[test]
    fn nothing_repeats_until_every_song_has_played() {
        let mut playlist = playlist(30);
        let mut last = None;
        for _ in 0..20 {
            let mut round = HashSet::new();
            for _ in 0..30 {
                let song = playlist.current().unwrap().to_owned();
                assert_ne!(last.as_ref(), Some(&song));
                assert!(round.insert(song.clone()));
                last = Some(song);
                playlist.next();
            }
        }
    }

    #[test]
    fn previous_goes_back_the_way_it_came() {
        let mut playlist = playlist(5);
        let first = playlist.current().unwrap().to_owned();
        playlist.next();
        let second = playlist.current().unwrap().to_owned();
        playlist.next();
        playlist.previous();
        assert_eq!(playlist.current(), Some(&*second));
        playlist.previous();
        playlist.previous();
        assert_eq!(playlist.current(), Some(&*first));
    }

    #[test]
    fn very_short_lists_work() {
        let mut empty = playlist(0);
        empty.next();
        empty.previous();
        assert_eq!(empty.current(), None);

        let mut one = playlist(1);
        one.next();
        assert_eq!(one.current(), Some(Path::new("0")));
    }
}
