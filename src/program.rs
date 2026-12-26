//! The songs that the music site wants to play, in its order.
//!
//! As on its page, Skip goes to the next song of the list, Back to the one before, and more
//! songs are asked for before the list runs out.

use std::{collections::VecDeque, path::Path, path::PathBuf, sync::Arc};

use crate::{
    marks::Found,
    playlist::Tap,
    site::Offer,
    stream::{End, Stream},
};

/// How many songs Back can go through.
const BEHIND: usize = 20;
/// The list never grows beyond this, whatever the site sends.
const MOST: usize = 150;
/// More songs are asked for when only this many are left.
const FEW: usize = 3;
/// In memory at the same time, in bytes. Songs are 5 to 10 MB.
const ROOM: usize = 48 * 1024 * 1024;

/// Whether a song is being saved on this device.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Keeping {
    /// It is on the device already, or can't be saved.
    No,
    /// It is new, and will be saved if somebody listens to it.
    New,
    /// The part that saves has it.
    Asked,
    Saved,
}

pub struct Item {
    pub offer: Arc<Offer>,
    /// Its file on this device, or the one it will get.
    pub path: PathBuf,
    pub tap: Option<Tap>,
    /// Whether the site hasn't heard of this tap yet.
    pub own: bool,
    pub keeping: Keeping,
    pub stream: Option<Arc<Stream>>,
    pub picture: Option<Box<[u8]>>,
    /// The library couldn't look it up.
    unknown: bool,
    /// It plays from its file on this device.
    pub has_file: bool,
    /// It is only saved if somebody likes it.
    can_wait: bool,
    /// It can't be played, or the site has just been told that somebody dislikes it.
    gone: bool,
}

impl Item {
    pub fn is_liked(&self) -> bool {
        self.tap == Some(Tap::Liked)
    }

    fn is_playable(&self) -> bool {
        !self.gone && self.tap != Some(Tap::Disliked)
    }

    /// Whether it is to be saved once somebody has listened to it.
    pub fn is_wanted(&self) -> bool {
        self.keeping == Keeping::New && (self.is_liked() || !self.can_wait)
    }

    pub fn is_ready(&self) -> bool {
        self.has_file || self.has_sound()
    }

    /// Whether enough of it has arrived from the site.
    pub fn has_sound(&self) -> bool {
        let stream = self.stream.as_ref();
        stream.is_some_and(|stream| stream.is_ready(self.offer.seconds))
    }

    fn needs_sound(&self) -> bool {
        let stream = self.stream.as_ref();
        stream.is_none_or(|stream| stream.end() == Some(End::Broken))
    }

    fn size(&self) -> usize {
        self.stream.as_ref().map_or(0, |stream| stream.len())
    }
}

/// What the player needs from the site now.
#[derive(Clone, Debug, Default)]
pub struct Need {
    /// The songs to download, the most urgent first.
    pub songs: Vec<Arc<Offer>>,
    /// Whether the list is about to run out.
    pub more: bool,
}

impl PartialEq for Need {
    fn eq(&self, other: &Self) -> bool {
        let mut pairs = self.songs.iter().zip(&other.songs);
        self.more == other.more
            && self.songs.len() == other.songs.len()
            && pairs.all(|(a, b)| Arc::ptr_eq(a, b))
    }
}

#[derive(Default)]
pub struct Program {
    items: VecDeque<Item>,
    /// The song that plays now, or the last one that did.
    at: Option<usize>,
}

impl Program {
    /// Adds songs to the end. A `fresh` list belongs to a new session, so it replaces what the
    /// old one had planned, apart from songs that are already here.
    pub fn add(&mut self, songs: Vec<(Arc<Offer>, Found)>, fresh: bool) {
        if fresh {
            let ahead = self.at.map_or(0, |at| at + 1);
            let mut n = 0;
            self.items.retain(|item| {
                n += 1;
                n <= ahead || item.is_ready()
            });
        }
        for (offer, found) in songs.into_iter().take(MOST - self.items.len().min(MOST)) {
            // What is known here comes first, also if the site agreed to it. Its lists can be
            // behind, or like a song that its page with the favorites doesn't mention.
            let site = offer.is_liked().then_some(Tap::Liked);
            self.items.push_back(Item {
                tap: match found.own {
                    true => found.tap,
                    false => found.tap.or(site),
                },
                own: found.own,
                path: found.path,
                keeping: match found.on_device {
                    true => Keeping::No,
                    false => Keeping::New,
                },
                stream: None,
                picture: None,
                unknown: found.unknown,
                has_file: found.has_file,
                can_wait: found.can_wait,
                gone: false,
                offer,
            });
        }
    }

    /// Forgets the whole list.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn current(&self) -> Option<&Item> {
        self.items.get(self.at?)
    }

    pub fn current_mut(&mut self) -> Option<&mut Item> {
        self.items.get_mut(self.at?)
    }

    pub fn next(&self) -> Option<usize> {
        let ahead = self.at.map_or(0, |at| at + 1)..self.items.len();
        ahead.into_iter().find(|n| self.items[*n].is_playable())
    }

    pub fn previous(&self) -> Option<usize> {
        (0..self.at?).rfind(|n| self.items[*n].is_playable())
    }

    /// The current song, or the last one that played.
    pub fn last(&self) -> Option<usize> {
        self.at.filter(|at| self.items[*at].is_playable())
    }

    /// `None` if nobody could say which file it is.
    pub fn id(&self, n: usize) -> Option<String> {
        let item = &self.items[n];
        (!item.unknown).then(|| item.offer.id.clone())
    }

    pub fn tap(&self, n: usize) -> Option<Tap> {
        self.items[n].tap
    }

    /// The song with this file, if it is the current one or not far behind it.
    pub fn find(&self, path: &Path) -> Option<usize> {
        (0..=self.at?).rfind(|n| self.items[*n].path == path)
    }

    pub fn is_ready(&self, n: usize) -> bool {
        self.items.get(n).is_some_and(Item::is_ready)
    }

    /// Goes to a song. Returns the ones that were passed over only because somebody here
    /// dislikes them, which the site should hear about. The song with the id `open` isn't one
    /// of them, because its dislike can still be undone.
    pub fn go_to(&mut self, n: usize, open: Option<&str>) -> Vec<Arc<Offer>> {
        let from = self.at.map_or(0, |at| at + 1);
        self.at = Some(n);
        let mut passed: Vec<Arc<Offer>> = Vec::new();
        for item in self.items.iter().take(n).skip(from) {
            let known = open == Some(&item.offer.id)
                || passed.iter().any(|offer| offer.id == item.offer.id);
            if item.tap == Some(Tap::Disliked) && item.own && !item.gone && !known {
                passed.push(item.offer.clone());
            }
        }
        passed.iter().for_each(|offer| self.leave_out(offer));
        let extra = n.saturating_sub(BEHIND);
        self.items.drain(..extra);
        self.at = Some(n - extra);
        self.make_room();
        passed
    }

    /// Lets go of the sound that isn't needed soon.
    fn make_room(&mut self) {
        let at = self.at.unwrap_or(0);
        let next = self.upcoming();
        for (n, item) in self.items.iter_mut().enumerate() {
            // The one before stays for Back, and for Undo.
            if n != at && n + 1 != at && !next.contains(&n) {
                item.picture = None;
                if let Some(stream) = item.stream.take() {
                    stream.drop_it();
                }
            }
        }
    }

    /// The next two songs.
    fn upcoming(&self) -> Vec<usize> {
        let ahead = self.at.map_or(0, |at| at + 1)..self.items.len();
        let playable = ahead.filter(|n| self.items[*n].is_playable());
        playable.take(2).collect()
    }

    /// What to ask the site for. `playing` says whether the current song has started.
    pub fn need(&self, playing: bool) -> Need {
        let mut wanted = Vec::new();
        if let Some(current) = self.at.filter(|_| !playing) {
            wanted.push(current);
        }
        let upcoming = self.upcoming();
        wanted.extend(upcoming.first());
        let held: usize = self.items.iter().map(Item::size).sum();
        if held < ROOM {
            wanted.extend(upcoming.get(1));
        }
        // One that is on its way stays in the list, because nobody may give it up.
        let wanted = wanted.into_iter().map(|n| &self.items[n]);
        let wanted = wanted.filter(|item| !item.gone && !item.has_file && !item.is_whole());
        let mut songs: Vec<_> = wanted.map(|item| item.offer.clone()).collect();
        if playing {
            songs.splice(0..0, self.need_to_finish().songs);
        }
        let ahead = self.at.map_or(0, |at| at + 1);
        let left = self.items.iter().skip(ahead);
        Need {
            songs,
            more: left.filter(|item| item.is_playable()).count() < FEW,
        }
    }

    /// Only the rest of the current song.
    pub fn need_to_finish(&self) -> Need {
        let unfinished = self.current().filter(|item| {
            let stream = item.stream.as_ref();
            stream.is_some_and(|stream| stream.end().is_none())
        });
        Need {
            songs: unfinished.iter().map(|item| item.offer.clone()).collect(),
            more: false,
        }
    }

    pub fn set_stream(&mut self, offer: &Arc<Offer>, stream: Arc<Stream>) {
        let mut items = self.items.iter_mut();
        match items.find(|item| Arc::ptr_eq(&item.offer, offer) && item.needs_sound()) {
            Some(item) => item.stream = Some(stream),
            None => stream.drop_it(),
        }
    }

    /// Returns whether it belongs to the current song.
    pub fn set_picture(&mut self, offer: &Arc<Offer>, picture: Box<[u8]>) -> bool {
        let same = |item: &Item| Arc::ptr_eq(&item.offer, offer);
        let current = self.current().is_some_and(same);
        if let Some(item) = self.items.iter_mut().find(|item| same(item)) {
            item.picture = Some(picture);
        }
        current
    }

    pub fn set_keeping(&mut self, offer: &Arc<Offer>, keeping: Keeping) {
        // The same song can come twice.
        for item in &mut self.items {
            if item.offer.id == offer.id {
                item.keeping = keeping;
            }
        }
    }

    pub fn set_tap(&mut self, path: &Path, tap: Option<Tap>) {
        for item in self.items.iter_mut().filter(|item| item.path == path) {
            item.tap = tap;
            item.own = true;
        }
    }

    /// It is disliked for good. The same song can come twice.
    pub fn leave_out(&mut self, offer: &Offer) {
        for item in &mut self.items {
            item.gone |= item.offer.id == offer.id;
        }
    }

    /// It can't be played.
    pub fn give_up(&mut self, offer: &Arc<Offer>) {
        for item in &mut self.items {
            if Arc::ptr_eq(&item.offer, offer) {
                item.gone = true;
            }
        }
    }
}

impl Item {
    fn is_whole(&self) -> bool {
        self.stream.as_ref().is_some_and(|stream| stream.is_whole())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(taps: &[Option<Tap>]) -> Program {
        let mut program = Program::default();
        program.add(songs(taps), false);
        program
    }

    fn songs(taps: &[Option<Tap>]) -> Vec<(Arc<Offer>, Found)> {
        let songs = taps.iter().enumerate().map(|(n, tap)| {
            let found = Found {
                path: format!("{n}.mp3").into(),
                on_device: false,
                tap: *tap,
                own: tap.is_some(),
                unknown: false,
                has_file: false,
                can_wait: false,
            };
            (Offer::test(&n.to_string(), "Rain", "Ann", false), found)
        });
        songs.collect()
    }

    fn needed(program: &Program, playing: bool) -> Vec<String> {
        let songs = program.need(playing).songs;
        songs.iter().map(|song| song.id.clone()).collect()
    }

    fn whole() -> Arc<Stream> {
        let stream = Stream::default();
        stream.push(b"sound");
        stream.finish(End::Whole);
        Arc::new(stream)
    }

    #[test]
    fn songs_come_in_the_order_of_the_site_and_back_goes_the_same_way() {
        let mut program = program(&[None; 5]);
        assert_eq!(program.previous(), None);
        for n in 0..5 {
            assert_eq!(program.next(), Some(n));
            program.go_to(n, None);
        }
        assert_eq!(program.next(), None);
        assert_eq!(program.previous(), Some(3));
        program.go_to(3, None);
        assert_eq!(program.next(), Some(4));
        assert!(program.need(true).more);
    }

    #[test]
    fn disliked_songs_are_passed_over_and_reported_once() {
        let disliked = Some(Tap::Disliked);
        let mut program = program(&[None, disliked, disliked, None]);
        program.items[2].own = false;
        program.go_to(0, None);
        assert_eq!(program.next(), Some(3));
        // The site knows about the other one already.
        let passed = program.go_to(3, None);
        assert_eq!(
            passed.iter().map(|song| &song.id).collect::<Vec<_>>(),
            ["1"]
        );
        assert_eq!(program.previous(), Some(0));
        program.go_to(0, None);
        assert!(program.go_to(3, None).is_empty());
    }

    #[test]
    fn a_dislike_that_can_be_undone_is_not_reported_and_the_same_song_only_once() {
        let mut program = program(&[None, Some(Tap::Disliked), None, None]);
        let mut again = songs(&[None, Some(Tap::Disliked), None]);
        again.remove(0);
        program.add(again, false);
        program.go_to(0, None);
        assert!(program.go_to(2, Some("1")).is_empty());
        // Undo finds it as it was.
        program.set_tap(Path::new("1.mp3"), None);
        assert_eq!(program.previous(), Some(1));
        program.set_tap(Path::new("1.mp3"), Some(Tap::Disliked));
        program.go_to(0, None);
        // Now it comes twice.
        assert_eq!(program.go_to(5, None).len(), 1);
    }

    #[test]
    fn only_the_songs_around_this_one_are_kept_in_memory() {
        let mut program = program(&[None; 40]);
        for n in 0..30 {
            let at = program.next().unwrap();
            program.go_to(at, None);
            assert_eq!(program.current().unwrap().offer.id, n.to_string());
            assert!(program.items.len() <= 40);
            for item in 0..program.items.len() {
                let offer = program.items[item].offer.clone();
                if needed(&program, false).contains(&offer.id) {
                    program.set_stream(&offer, whole());
                }
            }
            let held = program.items.iter().filter(|item| item.stream.is_some());
            assert!(held.count() <= 4);
            assert!(needed(&program, true).is_empty());
        }
        assert_eq!(program.at, Some(BEHIND));
    }

    #[test]
    fn the_song_that_is_waited_for_comes_first() {
        let mut program = program(&[None; 5]);
        assert_eq!(needed(&program, false), ["0", "1"]);
        program.go_to(0, None);
        assert_eq!(needed(&program, false), ["0", "1", "2"]);
        let first = program.items[0].offer.clone();
        let broken = Arc::new(Stream::default());
        program.set_stream(&first, broken.clone());
        assert_eq!(needed(&program, true), ["0", "1", "2"]);
        broken.finish(End::Broken);
        // Another attempt replaces it.
        program.set_stream(&first, whole());
        assert_eq!(needed(&program, true), ["1", "2"]);
        // One that nobody waits for any more is stopped.
        let late = Arc::new(Stream::default());
        program.set_stream(&first, late.clone());
        assert!(late.is_unwanted());
    }

    #[test]
    fn a_new_session_replaces_the_plan_but_keeps_what_is_here() {
        let mut program = program(&[None; 5]);
        program.go_to(0, None);
        let second = program.items[1].offer.clone();
        program.set_stream(&second, whole());
        let mut list = songs(&[None; 3]);
        list.iter_mut()
            .for_each(|(_, found)| found.path = "new".into());
        program.add(list, true);
        let paths: Vec<_> = program.items.iter().map(|item| item.path.clone()).collect();
        assert_eq!(
            paths,
            ["0.mp3", "1.mp3", "new", "new", "new"].map(PathBuf::from)
        );
        // An endless list doesn't fill the memory.
        for _ in 0..100 {
            program.add(songs(&[None; 16]), false);
        }
        assert_eq!(program.items.len(), MOST);
    }

    #[test]
    fn an_own_tap_counts_more_than_what_the_site_says() {
        let mut program = Program::default();
        for (n, (site, tap, own)) in [
            (true, None, false),
            (true, Some(Tap::Neither), true),
            (false, Some(Tap::Liked), true),
            // The site has heard of it, but its list is slow.
            (false, Some(Tap::Liked), false),
            // It still lists a like that was taken back, or a song that is disliked.
            (true, Some(Tap::Neither), false),
            (true, Some(Tap::Disliked), false),
        ]
        .into_iter()
        .enumerate()
        {
            let found = Found {
                path: "x".into(),
                on_device: true,
                tap,
                own,
                unknown: false,
                has_file: false,
                can_wait: false,
            };
            let offer = Offer::test(&n.to_string(), "Rain", "Ann", site);
            program.add(vec![(offer, found)], false);
        }
        let liked: Vec<_> = program.items.iter().map(Item::is_liked).collect();
        assert_eq!(liked, [true, false, true, true, false, false]);
        assert!(!program.items[5].is_playable());
    }
}
