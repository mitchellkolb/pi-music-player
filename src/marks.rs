//! Keeps the likes and dislikes on this device in step with those on the music site.
//!
//! What somebody taps here and what the site says are kept apart. `taps` holds what every song
//! shows, so that a version of the player without this part still knows all likes.
//! `site_marks` is a copy of what the site is known to have. Where the two differ, the tap is
//! somebody's own that the site hasn't heard of yet.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::{
    favorites::Favorite,
    missing::{self, Missing, Outcome},
    playlist::Tap,
    shelf, text,
};

/// Only ever added to the older tables, see `library`.
pub const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS site_songs (
        id TEXT PRIMARY KEY,               -- of a song on the site
        file TEXT NOT NULL                 -- as in songs, or the name it will get
    );
    CREATE TABLE IF NOT EXISTS site_marks (
        id TEXT,                           -- NULL if the site doesn't tell
        title TEXT NOT NULL,
        artist TEXT NOT NULL,
        choice TEXT NOT NULL,              -- as in taps
        told INTEGER                       -- when this app told the site, or NULL
    );
    -- The copy before this one, in case the site sends nonsense that looks right.
    CREATE TABLE IF NOT EXISTS site_marks_before (
        id TEXT, title TEXT NOT NULL, artist TEXT NOT NULL, choice TEXT NOT NULL, told INTEGER
    );
    -- The last copy before one with far fewer songs.
    CREATE TABLE IF NOT EXISTS site_marks_long (
        id TEXT, title TEXT NOT NULL, artist TEXT NOT NULL, choice TEXT NOT NULL, told INTEGER
    );
    -- A list with far fewer songs that isn't believed yet, and the days when it came.
    CREATE TABLE IF NOT EXISTS site_doubt (song TEXT PRIMARY KEY);
    CREATE TABLE IF NOT EXISTS site_doubt_days (day INTEGER PRIMARY KEY);
    -- Files of disliked songs that are to be removed, so that a power cut doesn't stop it.
    CREATE TABLE IF NOT EXISTS leaving (file TEXT PRIMARY KEY, id TEXT NOT NULL);
    -- Liked songs that aren't here, and what became of looking for their files.
    CREATE TABLE IF NOT EXISTS looked_for (
        id TEXT PRIMARY KEY,               -- as in site_marks
        album TEXT NOT NULL,               -- empty if the site doesn't tell
        tries INTEGER NOT NULL DEFAULT 0,  -- names that were wrong
        bad INTEGER NOT NULL DEFAULT 0,    -- how often it wasn't any good
        given_up INTEGER NOT NULL DEFAULT 0,
        turn INTEGER NOT NULL DEFAULT 0    -- the order in which they were tried
    );";

/// Songs that are gone from this device, but can come back under the same name.
pub fn is_lost(database: &Connection, file: &str) -> rusqlite::Result<()> {
    let sql = "UPDATE songs SET missing = 1 WHERE file = ?";
    database.execute(sql, [file]).map(|_| ())
}

/// The site says that a change can take an hour to show, in seconds.
const TOLD_LASTS: i64 = 2 * 60 * 60;
/// A list with far fewer songs than before has to come on this many days.
const DOUBTED: i64 = 3;
const DAY: i64 = 24 * 60 * 60;
/// The start of 2026. Before that, the clock can't be right.
const EARLIEST: i64 = 1_767_225_600;

/// A song on the site, to be found on this device.
#[derive(Clone, Debug, PartialEq)]
pub struct Wanted {
    pub id: String,
    pub title: String,
    pub artist: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// Its file, or the one it will get.
    pub path: PathBuf,
    pub on_device: bool,
    pub tap: Option<Tap>,
    /// Whether it is somebody's own tap that the site hasn't heard of yet.
    pub own: bool,
    /// The library couldn't look it up, so the path is only a guess.
    pub unknown: bool,
    /// It can be played from its file, so it needn't be downloaded.
    pub has_file: bool,
    /// Unless somebody likes it, it isn't saved for now, because there are liked songs that
    /// aren't on this device yet. They come first.
    pub can_wait: bool,
}

impl Found {
    /// For a song that can't be looked up. It plays, but it isn't saved, because it may be on
    /// this device already.
    pub fn unknown(song: &Wanted) -> Self {
        Self {
            path: shelf::file_name(&song.id, &song.title, &song.artist).into(),
            on_device: true,
            tap: None,
            own: false,
            unknown: true,
            has_file: false,
            can_wait: false,
        }
    }
}

/// What bringing down the favorites did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Synced {
    Done {
        changed: usize,
        /// Songs that could be more than one on this device.
        unclear: usize,
        /// Favorites that aren't on this device.
        elsewhere: usize,
    },
    /// So many are gone that it can't be right.
    Unlikely,
}

struct Mark {
    id: Option<String>,
    title: String,
    artist: String,
    tap: Tap,
    told: Option<i64>,
}

enum Place {
    File(String),
    Nowhere,
    Unclear,
}

/// The songs on this device, and those that the site has an id for.
struct Index {
    files: HashSet<String>,
    file_of: HashMap<String, String>,
    id_of: HashMap<String, String>,
    names: HashMap<String, Vec<String>>,
}

impl Index {
    fn read(database: &Connection) -> rusqlite::Result<Self> {
        let mut index = Self {
            files: HashSet::new(),
            file_of: HashMap::new(),
            id_of: HashMap::new(),
            names: HashMap::new(),
        };
        let sql = "SELECT file, coalesce(title, ''), coalesce(artist, '') FROM songs
                   WHERE NOT missing";
        let mut songs = database.prepare(sql)?;
        let mut rows = songs.query([])?;
        while let Some(row) = rows.next()? {
            let file: String = row.get(0)?;
            if let Some(key) = text::key(&row.get::<_, String>(1)?, &row.get::<_, String>(2)?) {
                index.names.entry(key).or_default().push(file.clone());
            }
            index.files.insert(file);
        }
        let mut known = database.prepare("SELECT id, file FROM site_songs")?;
        let mut rows = known.query([])?;
        while let Some(row) = rows.next()? {
            let (id, file): (String, String) = (row.get(0)?, row.get(1)?);
            index.id_of.insert(file.clone(), id.clone());
            index.file_of.insert(id, file);
        }
        Ok(index)
    }

    fn find(&self, id: Option<&str>, title: &str, artist: &str) -> Place {
        let known = id.and_then(|id| self.file_of.get(id));
        if let Some(file) = known.filter(|file| self.files.contains(*file)) {
            return Place::File(file.clone());
        }
        let key = text::key(title, artist);
        match key.and_then(|key| self.names.get(&key)).map(Vec::as_slice) {
            None => known.map_or(Place::Nowhere, |file| Place::File(file.clone())),
            // Another recording with the same name isn't this song.
            Some([file]) if id.is_none() || !self.id_of.contains_key(file) => {
                Place::File(file.clone())
            }
            Some(_) => Place::Unclear,
        }
    }
}

fn read_marks(database: &Connection) -> rusqlite::Result<Vec<Mark>> {
    let sql = "SELECT id, title, artist, choice, told FROM site_marks";
    let mut marks = database.prepare(sql)?;
    let marks = marks.query_map([], |row| {
        Ok(Mark {
            id: row.get(0)?,
            title: row.get(1)?,
            artist: row.get(2)?,
            tap: Tap::from_name(&row.get::<_, String>(3)?).unwrap_or(Tap::Neither),
            told: row.get(4)?,
        })
    })?;
    marks.collect()
}

fn read_tap(database: &Connection, file: &str) -> rusqlite::Result<Option<Tap>> {
    let sql = "SELECT choice FROM taps WHERE file = ?";
    let choice = database.query_row(sql, [file], |row| row.get::<_, String>(0));
    Ok(choice
        .optional()?
        .and_then(|choice| Tap::from_name(&choice)))
}

/// What the site says about each file, and how many of its songs are unclear or not here.
fn by_file(index: &Index, marks: &[Mark]) -> (HashMap<String, Tap>, usize, usize) {
    let mut files: HashMap<String, Tap> = HashMap::new();
    let mut unclear_files = HashSet::new();
    let (mut unclear, mut elsewhere) = (0, 0);
    for mark in marks {
        match index.find(mark.id.as_deref(), &mark.title, &mark.artist) {
            Place::File(file) => {
                elsewhere += usize::from(!index.files.contains(&file));
                if files
                    .insert(file.clone(), mark.tap)
                    .is_some_and(|other| other != mark.tap)
                {
                    unclear_files.insert(file);
                }
            }
            Place::Nowhere => elsewhere += 1,
            Place::Unclear => unclear += 1,
        }
    }
    files.retain(|file, _| !unclear_files.contains(file));
    (files, unclear + unclear_files.len(), elsewhere)
}

/// Finds songs of the site on this device, in the same order.
pub fn find(database: &Connection, wanted: &[Wanted]) -> rusqlite::Result<Vec<Found>> {
    let index = Index::read(database)?;
    let marks = read_marks(database)?;
    let given_up = given_up(database)?;
    let can_wait = marks.iter().any(|mark| {
        // Nobody could look for one without an id.
        let id = mark.id.as_ref().filter(|id| !given_up.contains(*id));
        id.is_some() && is_missing_like(&index, mark)
    });
    let mut found = Vec::new();
    for song in wanted {
        let place = index.find(Some(&song.id), &song.title, &song.artist);
        let name = || shelf::file_name(&song.id, &song.title, &song.artist);
        let (file, on_device, has_file) = match place {
            Place::File(file) => {
                let on_device = index.files.contains(&file);
                (file, on_device, on_device)
            }
            Place::Nowhere => (name(), false, false),
            // There is one already, so it isn't saved. But nobody can say which one it is.
            Place::Unclear => (name(), true, false),
        };
        let tap = read_tap(database, &file)?;
        let site = mark_of(&marks, song);
        found.push(Found {
            path: file.into(),
            on_device,
            tap: tap.or(site),
            own: is_own(tap, site),
            unknown: false,
            has_file,
            can_wait,
        });
    }
    Ok(found)
}

/// Whether the site has it as liked, but it isn't on this device.
fn is_missing_like(index: &Index, mark: &Mark) -> bool {
    mark.tap == Tap::Liked
        && match index.find(mark.id.as_deref(), &mark.title, &mark.artist) {
            Place::File(file) => !index.files.contains(&file),
            Place::Nowhere => true,
            Place::Unclear => false,
        }
}

/// Liked songs whose files can't be found on the site. They still come if the site plays them.
fn given_up(database: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut ids = database.prepare("SELECT id FROM looked_for WHERE given_up")?;
    let ids = ids.query_map([], |row| row.get(0))?;
    ids.collect()
}

/// The liked song to look for next. Those with the fewest tries come first, so that a few
/// difficult ones don't hold up the rest.
pub fn missing(database: &Connection) -> rusqlite::Result<Option<Missing>> {
    let marks = read_marks(database)?;
    let index = Index::read(database)?;
    let of_id: HashMap<&str, &Mark> = marks
        .iter()
        .filter(|mark| is_missing_like(&index, mark))
        .filter_map(|mark| Some((mark.id.as_deref()?, mark)))
        .collect();
    let sql = "SELECT id, album, tries FROM looked_for WHERE NOT given_up
               ORDER BY tries + bad, turn, rowid";
    let mut songs = database.prepare(sql)?;
    let mut rows = songs.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let Some(mark) = of_id.get(id.as_str()) else {
            continue;
        };
        let file = match index.find(Some(&id), &mark.title, &mark.artist) {
            Place::File(file) => file,
            _ => shelf::file_name(&id, &mark.title, &mark.artist),
        };
        // Somebody here may have changed their mind, and the site doesn't know yet.
        if read_tap(database, &file)?.is_some_and(|tap| tap != Tap::Liked) {
            continue;
        }
        return Ok(Some(Missing {
            song: Wanted {
                id,
                title: mark.title.clone(),
                artist: mark.artist.clone(),
            },
            album: row.get(1)?,
            path: file.into(),
            tries: row.get::<_, i64>(2)? as usize,
            careful: false,
        }));
    }
    Ok(None)
}

/// Remembers what became of looking for a liked song.
pub fn looked_for(database: &Connection, id: &str, outcome: Outcome) -> rusqlite::Result<()> {
    let change = match outcome {
        // The number of tries leads straight to the right name if the file is ever lost.
        Outcome::Saved => "bad = 0",
        Outcome::WrongName => "tries = tries + 1",
        Outcome::NoNames => "given_up = 1",
        Outcome::Bad => "bad = bad + 1, given_up = bad + 1 >= ?2",
    };
    let sql = format!(
        "UPDATE looked_for SET {change}, turn = (SELECT max(turn) + 1 FROM looked_for)
         WHERE id = ?1 AND ?2 > 0"
    );
    let most = missing::MOST_BAD as i64;
    database.execute(&sql, params![id, most]).map(|_| ())
}

/// Never tapped is as good as taken back, but only a tap can be somebody's own.
fn is_own(tap: Option<Tap>, site: Option<Tap>) -> bool {
    tap.is_some_and(|tap| tap != site.unwrap_or(Tap::Neither))
}

fn mark_of(marks: &[Mark], song: &Wanted) -> Option<Tap> {
    let same_id = marks.iter().find(|mark| mark.id.as_ref() == Some(&song.id));
    let key = text::key(&song.title, &song.artist);
    let same_name = || {
        let mut unnamed = marks.iter().filter(|mark| mark.id.is_none());
        unnamed.find(|mark| key.is_some() && text::key(&mark.title, &mark.artist) == key)
    };
    let mark = same_id.or_else(same_name)?;
    Some(mark.tap).filter(|tap| *tap != Tap::Neither)
}

/// Remembers which file a song of the site is.
pub fn know(database: &Connection, id: &str, file: &str) -> rusqlite::Result<()> {
    let sql = "INSERT OR REPLACE INTO site_songs (id, file) VALUES (?, ?)";
    database.execute(sql, [id, file]).map(|_| ())
}

/// The same for an id that was in a file. If two files have it, the first one counts.
pub fn know_from_file(database: &Connection, id: &str, file: &str) -> rusqlite::Result<()> {
    let sql = "INSERT INTO site_songs (id, file) VALUES (?, ?)
               ON CONFLICT (id) DO UPDATE SET file = excluded.file
               WHERE file NOT IN (SELECT file FROM songs WHERE NOT missing)";
    database.execute(sql, [id, file]).map(|_| ())
}

/// The site has accepted a tap.
pub fn told(database: &Connection, song: &Wanted, tap: Tap, now: i64) -> rusqlite::Result<()> {
    database.execute("DELETE FROM site_marks WHERE id = ?", [&song.id])?;
    database.execute(
        "INSERT INTO site_marks (id, title, artist, choice, told) VALUES (?, ?, ?, ?, ?)",
        params![song.id, song.title, song.artist, tap.name(), now],
    )?;
    Ok(())
}

/// A song that the site still has as disliked, although somebody here has taken that back.
/// Only one for which that is certain, and none with these ids.
pub fn restorable(database: &Connection, except: &[String]) -> rusqlite::Result<Option<Wanted>> {
    let marks = read_marks(database)?;
    let is_wanted = |mark: &&Mark| {
        let id = mark.id.as_ref().filter(|id| !except.contains(id));
        mark.tap == Tap::Disliked && id.is_some()
    };
    if !marks.iter().any(|mark| is_wanted(&mark)) {
        return Ok(None);
    }
    let index = Index::read(database)?;
    let (files, ..) = by_file(&index, &marks);
    for mark in marks.iter().filter(is_wanted) {
        let id = mark.id.as_deref();
        if let Place::File(file) = index.find(id, &mark.title, &mark.artist)
            && files.get(&file) == Some(&Tap::Disliked)
            && is_own(read_tap(database, &file)?, Some(Tap::Disliked))
        {
            return Ok(Some(Wanted {
                id: id.unwrap_or_default().into(),
                title: mark.title.clone(),
                artist: mark.artist.clone(),
            }));
        }
    }
    Ok(None)
}

/// The files of disliked songs that can be removed, with the ids of the songs. Only those for
/// which nothing is in doubt: the site itself lists the song as disliked, nobody likes one with
/// the same name, and the file says in every way that it is this song.
pub fn removable(database: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let index = Index::read(database)?;
    let marks = read_marks(database)?;
    let (files, ..) = by_file(&index, &marks);
    let key = |mark: &Mark| text::key(&mark.title, &mark.artist);
    let liked = marks.iter().filter(|mark| mark.tap == Tap::Liked);
    let liked: HashSet<String> = liked.filter_map(key).collect();
    let mut removable: Vec<(String, String)> = Vec::new();
    // The list can have the same song twice.
    let mut seen = HashSet::new();
    for mark in &marks {
        // What was only told here comes with the site's next list.
        let (Tap::Disliked, None, Some(id)) = (mark.tap, mark.told, &mark.id) else {
            continue;
        };
        let Place::File(file) = index.find(Some(id), &mark.title, &mark.artist) else {
            continue;
        };
        let is_certain = index.file_of.get(id) == Some(&file)
            || text::is_named(&file, &mark.title, &mark.artist);
        if is_certain
            && index.files.contains(&file)
            && files.get(&file) == Some(&Tap::Disliked)
            && key(mark).is_some_and(|key| !liked.contains(&key))
            && read_tap(database, &file)? == Some(Tap::Disliked)
            && seen.insert(file.clone())
        {
            removable.push((file, id.clone()));
        }
    }
    Ok(removable)
}

/// From now on these are to be removed.
pub fn send_away(database: &Connection, songs: &[(String, String)]) -> rusqlite::Result<()> {
    let sql = "INSERT OR REPLACE INTO leaving (file, id) VALUES (?, ?)";
    let mut add = database.prepare(sql)?;
    for (file, id) in songs {
        add.execute([file, id])?;
    }
    Ok(())
}

/// The next file to remove, with the id of its song. One that isn't disliked any more stays.
pub fn next_to_leave(database: &Connection) -> rusqlite::Result<Option<(String, String)>> {
    database.execute(
        "DELETE FROM leaving WHERE file NOT IN (SELECT file FROM taps WHERE choice = 'disliked')",
        [],
    )?;
    let sql = "SELECT file, id FROM leaving LIMIT 1";
    let next = database.query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)));
    next.optional()
}

/// The file is gone. Its song is still known, so that the dislike can be taken back.
pub fn has_left(database: &Connection, file: &str, id: &str) -> rusqlite::Result<()> {
    know(database, id, file)?;
    is_lost(database, file)?;
    let sql = "DELETE FROM leaving WHERE file = ?";
    database.execute(sql, [file]).map(|_| ())
}

/// Gives a song that has just been saved what the site says about it.
pub fn welcome(database: &Connection, song: &Wanted, file: &str) -> rusqlite::Result<()> {
    know(database, &song.id, file)?;
    if read_tap(database, file)?.is_none()
        && let Some(tap) = mark_of(&read_marks(database)?, song)
    {
        put(database, file, Some(tap))?;
    }
    Ok(())
}

/// Forgets everything that belongs to one account.
pub fn forget(database: &Connection) -> rusqlite::Result<()> {
    database.execute_batch(
        "DELETE FROM taps; DELETE FROM site_marks; DELETE FROM site_marks_before;
         DELETE FROM site_marks_long; DELETE FROM site_doubt; DELETE FROM site_doubt_days;
         DELETE FROM leaving; DELETE FROM looked_for;",
    )
}

/// Whether a list with far fewer songs can be believed. If it was only a mistake of the site,
/// the next days show it. A clock that is wrong makes no difference, because the days only
/// have to be different ones.
fn is_certain(database: &Connection, favorites: &[Favorite], now: i64) -> rusqlite::Result<bool> {
    let songs: HashSet<String> = favorites.iter().map(short_mark).collect();
    let known: HashSet<String> = {
        let mut known = database.prepare("SELECT song FROM site_doubt")?;
        let known = known.query_map([], |row| row.get(0))?;
        known.collect::<Result<_, _>>()?
    };
    // People go on liking songs, so a few may differ.
    let different = songs.symmetric_difference(&known).count();
    if different > 5.max(songs.len() / 10) {
        database.execute("DELETE FROM site_doubt_days", [])?;
    }
    if different > 0 {
        database.execute("DELETE FROM site_doubt", [])?;
        let mut add = database.prepare("INSERT INTO site_doubt (song) VALUES (?)")?;
        for song in &songs {
            add.execute([song])?;
        }
    }
    if now >= EARLIEST {
        let sql = "INSERT OR IGNORE INTO site_doubt_days (day) VALUES (?)";
        database.execute(sql, [now / DAY])?;
    }
    let sql = "SELECT count(*) FROM site_doubt_days";
    let days: i64 = database.query_row(sql, [], |row| row.get(0))?;
    Ok(days >= DOUBTED)
}

/// Enough to recognize a song of a list, and always short.
fn short_mark(song: &Favorite) -> String {
    let id = song.id.as_deref().unwrap_or_default();
    let text = [id, &song.title, &song.artist, song.tap.name()].join("\n");
    let hash = Sha256::digest(text);
    hash[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Replaces the copy of what the site has, and brings the songs up to date with it.
/// Somebody's own taps stay as they are.
pub fn sync(database: &Connection, favorites: Vec<Favorite>, now: i64) -> rusqlite::Result<Synced> {
    let before = read_marks(database)?;
    let recent = |mark: &&Mark| {
        let told = mark
            .told
            .filter(|told| (now - TOLD_LASTS..=now).contains(told));
        mark.id.is_some() && told.is_some()
    };
    let is_short = [Tap::Liked, Tap::Disliked].into_iter().any(|tap| {
        // The page needn't show what the site has only just been told.
        let old = before.iter().filter(|mark| !recent(mark));
        let old = old.filter(|mark| mark.tap == tap).count();
        let new = favorites.iter().filter(|song| song.tap == tap).count();
        new == 0 && old > 2 || old >= 20 && new < old / 2
    });
    if is_short {
        if !is_certain(database, &favorites, now)? {
            return Ok(Synced::Unlikely);
        }
        // `site_marks_before` is replaced again by the next list, which can be tomorrow.
        database.execute_batch(
            "DELETE FROM site_marks_long;
             INSERT INTO site_marks_long SELECT * FROM site_marks;",
        )?;
    }
    database.execute_batch("DELETE FROM site_doubt; DELETE FROM site_doubt_days;")?;
    {
        // With another album, the names to try are other ones.
        let sql = "INSERT INTO looked_for (id, album) VALUES (?, ?)
                   ON CONFLICT (id) DO UPDATE
                   SET album = excluded.album, tries = 0, bad = 0, given_up = 0
                   WHERE excluded.album NOT IN ('', album)";
        let mut add = database.prepare(sql)?;
        for song in favorites.iter().filter(|song| song.tap == Tap::Liked) {
            if let Some(id) = &song.id {
                add.execute([id, &song.album])?;
            }
        }
    }
    let told: HashSet<&str> = before
        .iter()
        .filter(recent)
        .filter_map(|mark| mark.id.as_deref())
        .collect();
    let mut after: Vec<Mark> = favorites
        .into_iter()
        .filter(|song| song.id.as_deref().is_none_or(|id| !told.contains(id)))
        .map(|song| Mark {
            id: song.id,
            title: song.title,
            artist: song.artist,
            tap: song.tap,
            told: None,
        })
        .collect();
    after.extend(before.iter().filter(recent).map(|mark| Mark {
        id: mark.id.clone(),
        title: mark.title.clone(),
        artist: mark.artist.clone(),
        ..*mark
    }));

    let index = Index::read(database)?;
    let (old, ..) = by_file(&index, &before);
    let (new, unclear, elsewhere) = by_file(&index, &after);
    let mut changed = 0;
    for file in old
        .keys()
        .chain(new.keys().filter(|file| !old.contains_key(*file)))
    {
        let says = |marks: &HashMap<String, Tap>| {
            marks.get(file).copied().filter(|tap| *tap != Tap::Neither)
        };
        let tap = read_tap(database, file)?;
        if !is_own(tap, says(&old)) && says(&new) != tap.filter(|tap| *tap != Tap::Neither) {
            put(database, file, says(&new))?;
            changed += 1;
        }
    }
    database.execute_batch(
        "DELETE FROM site_marks_before;
         INSERT INTO site_marks_before SELECT * FROM site_marks;
         DELETE FROM site_marks;",
    )?;
    let sql = "INSERT INTO site_marks (id, title, artist, choice, told) VALUES (?, ?, ?, ?, ?)";
    let mut add = database.prepare(sql)?;
    for mark in &after {
        add.execute(params![
            mark.id,
            mark.title,
            mark.artist,
            mark.tap.name(),
            mark.told
        ])?;
    }
    Ok(Synced::Done {
        changed,
        unclear,
        elsewhere,
    })
}

/// Writes what the site says. Its rows get numbers below all others, because the latest taps
/// of the people here come first in their lists.
fn put(database: &Connection, file: &str, tap: Option<Tap>) -> rusqlite::Result<()> {
    database.execute("DELETE FROM taps WHERE file = ?", [file])?;
    if let Some(tap) = tap {
        database.execute(
            "INSERT INTO taps (rowid, file, choice)
             SELECT min(0, coalesce(min(rowid), 0)) - 1, ?, ? FROM taps",
            [file, tap.name()],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = EARLIEST + 1_000_000;

    /// A library with these files, each called "Title by Artist.mp3".
    fn library(files: &[&str]) -> Connection {
        let database = Connection::open_in_memory().unwrap();
        database
            .execute_batch(&format!(
                "CREATE TABLE songs (file TEXT, title TEXT, artist TEXT, missing INTEGER);
                 CREATE TABLE taps (file TEXT PRIMARY KEY, choice TEXT NOT NULL); {TABLES}"
            ))
            .unwrap();
        for file in files {
            let (title, artist) = file.trim_end_matches(".mp3").split_once(" by ").unwrap();
            let sql = "INSERT INTO songs VALUES (?, ?, ?, 0)";
            database.execute(sql, [file, title, artist]).unwrap();
        }
        database
    }

    fn favorite(id: &str, title: &str, artist: &str, tap: Tap) -> Favorite {
        Favorite {
            id: (!id.is_empty()).then(|| id.into()),
            title: title.into(),
            artist: artist.into(),
            album: format!("{title} - Single"),
            tap,
        }
    }

    #[test]
    fn missing_liked_songs_are_looked_for_in_turn() {
        let database = library(&["Here by Ann.mp3"]);
        let next = || {
            missing(&database)
                .unwrap()
                .map(|song| (song.song.id, song.tries))
        };
        let ordinary_waits = || {
            let found = find(&database, &[wanted("9", "New", "Cid")]).unwrap();
            found[0].can_wait
        };
        let list = |disliked: bool| {
            let four = if disliked { Tap::Disliked } else { Tap::Liked };
            vec![
                favorite("1", "Here", "Ann", Tap::Liked),
                favorite("2", "Rain", "Ann", Tap::Liked),
                favorite("3", "Snow", "Ann", Tap::Liked),
                favorite("4", "Hail", "Ann", four),
                favorite("", "Fog", "Ann", Tap::Liked),
            ]
        };
        assert_eq!(next(), None);
        sync(&database, list(true), NOW).unwrap();
        let first = missing(&database).unwrap().unwrap();
        assert_eq!(first.album, "Rain - Single");
        assert_eq!(first.path, PathBuf::from("Rain by Ann (2).mp3"));
        assert_eq!(next(), Some(("2".into(), 0)));
        looked_for(&database, "2", Outcome::WrongName).unwrap();
        assert_eq!(next(), Some(("3".into(), 0)));
        looked_for(&database, "3", Outcome::Bad).unwrap();
        assert_eq!(next(), Some(("2".into(), 1)));
        assert!(ordinary_waits());
        // The same list again changes nothing, but a new like comes first.
        sync(&database, list(false), NOW).unwrap();
        assert_eq!(next(), Some(("4".into(), 0)));
        // Somebody here has just taken that back.
        let sql = "INSERT INTO taps (file, choice) VALUES ('Hail by Ann (4).mp3', 'neither')";
        database.execute(sql, []).unwrap();
        assert_eq!(next(), Some(("2".into(), 1)));
        sync(&database, list(true), NOW).unwrap();

        // One is here now, and nobody can find the other. Then ordinary songs are saved again.
        database
            .execute_batch(
                "INSERT INTO songs (file, title, artist, missing)
                 VALUES ('Rain by Ann (2).mp3', 'Rain', 'Ann', 0)",
            )
            .unwrap();
        for _ in 0..missing::MOST_BAD - 1 {
            assert_eq!(next(), Some(("3".into(), 0)));
            assert!(ordinary_waits());
            looked_for(&database, "3", Outcome::Bad).unwrap();
        }
        assert_eq!(next(), None);
        assert!(!ordinary_waits());
        // With another album it is worth another look.
        let mut songs = list(true);
        songs[2].album = "Winter".into();
        sync(&database, songs, NOW).unwrap();
        assert_eq!(next(), Some(("3".into(), 0)));
        looked_for(&database, "3", Outcome::NoNames).unwrap();
        assert_eq!(next(), None);
        // A liked file that is lost comes back.
        database
            .execute("UPDATE songs SET missing = 1 WHERE file LIKE 'Here%'", [])
            .unwrap();
        let lost = missing(&database).unwrap().unwrap();
        assert_eq!(
            (lost.song.id.as_str(), lost.path),
            ("1", "Here by Ann (1).mp3".into())
        );
    }

    fn wanted(id: &str, title: &str, artist: &str) -> Wanted {
        Wanted {
            id: id.into(),
            title: title.into(),
            artist: artist.into(),
        }
    }

    fn tap(database: &Connection, file: &str, tap: Tap) {
        let sql = "INSERT OR REPLACE INTO taps (file, choice) VALUES (?, ?)";
        database.execute(sql, [file, tap.name()]).unwrap();
    }

    fn changed(result: rusqlite::Result<Synced>) -> usize {
        match result.unwrap() {
            Synced::Done { changed, .. } => changed,
            Synced::Unlikely => panic!("refused"),
        }
    }

    #[test]
    fn the_sites_likes_come_down_and_own_taps_stay() {
        let database = library(&["A by X.mp3", "B by X.mp3", "C by X.mp3", "D by X.mp3"]);
        tap(&database, "B by X.mp3", Tap::Disliked);
        tap(&database, "C by X.mp3", Tap::Neither);
        let page = || {
            vec![
                favorite("1", "a", "x", Tap::Liked),
                favorite("2", "B", "X", Tap::Liked),
                favorite("3", "C", "X", Tap::Liked),
            ]
        };
        // A like that was taken back while the site had never heard of it is no wish.
        assert_eq!(changed(sync(&database, page(), NOW)), 2);
        let read = |file| read_tap(&database, file).unwrap();
        assert_eq!(read("A by X.mp3"), Some(Tap::Liked));
        assert_eq!(read("B by X.mp3"), Some(Tap::Disliked));
        assert_eq!(read("C by X.mp3"), Some(Tap::Liked));

        // Now taking it back is somebody's own, until the site agrees.
        tap(&database, "C by X.mp3", Tap::Neither);
        assert_eq!(changed(sync(&database, page(), NOW)), 0);
        assert_eq!(read("C by X.mp3"), Some(Tap::Neither));
        let agreed = vec![
            favorite("1", "A", "X", Tap::Disliked),
            favorite("2", "B", "X", Tap::Disliked),
            favorite("4", "D", "X", Tap::Liked),
        ];
        assert_eq!(changed(sync(&database, agreed, NOW)), 2);
        assert_eq!(read("A by X.mp3"), Some(Tap::Disliked));
        // After that the site decides again.
        let later = vec![favorite("9", "Z", "Z", Tap::Liked)];
        assert_eq!(changed(sync(&database, later, NOW)), 3);
        assert_eq!(read("A by X.mp3"), None);
        assert_eq!(read("B by X.mp3"), None);
        assert_eq!(read("D by X.mp3"), None);
    }

    #[test]
    fn a_like_from_before_the_first_list_wins_over_a_dislike_on_the_site() {
        let database = library(&["A by X.mp3", "B by X.mp3"]);
        tap(&database, "A by X.mp3", Tap::Liked);
        for day in 0..2 {
            let page = vec![
                favorite("1", "A", "X", Tap::Disliked),
                favorite("2", "B", "X", Tap::Disliked),
            ];
            changed(sync(&database, page, NOW + day * DAY));
            let read = |file| read_tap(&database, file).unwrap();
            assert_eq!(read("A by X.mp3"), Some(Tap::Liked));
            assert_eq!(read("B by X.mp3"), Some(Tap::Disliked));
            // The site hears of it: first the dislike is taken back, then it gets the like.
            let song = wanted("1", "A", "X");
            assert_eq!(restorable(&database, &[]), Ok(Some(song.clone())));
            let found = find(&database, &[song]).unwrap().remove(0);
            assert_eq!((found.tap, found.own), (Some(Tap::Liked), true));
        }
    }

    #[test]
    fn a_page_with_far_too_little_changes_nothing() {
        let database = library(&["S0 by X.mp3"]);
        let page = |count: usize| -> Vec<_> {
            let songs = (0..count).map(|n| (n.to_string(), format!("S{n}")));
            songs
                .map(|(id, title)| favorite(&id, &title, "X", Tap::Liked))
                .collect()
        };
        assert_eq!(changed(sync(&database, page(30), NOW)), 1);
        for count in [0, 14] {
            assert_eq!(sync(&database, page(count), NOW), Ok(Synced::Unlikely));
            assert_eq!(read_tap(&database, "S0 by X.mp3"), Ok(Some(Tap::Liked)));
            assert_eq!(read_marks(&database).unwrap().len(), 30);
        }
        // The copy before this one can take back a bad one.
        changed(sync(&database, page(20).split_off(1), NOW));
        assert_eq!(read_tap(&database, "S0 by X.mp3"), Ok(None));
        let sql = "SELECT count(*) FROM site_marks_before";
        assert_eq!(database.query_row(sql, [], |row| row.get(0)), Ok(30));
        assert_eq!(changed(sync(&database, page(30), NOW)), 1);
        assert_eq!(read_tap(&database, "S0 by X.mp3"), Ok(Some(Tap::Liked)));
    }

    #[test]
    fn a_shorter_list_counts_once_it_has_come_on_three_days() {
        let database = library(&["S0 by X.mp3", "New by X.mp3"]);
        let page = |songs: std::ops::Range<usize>| -> Vec<_> {
            let songs = songs.map(|n| (n.to_string(), format!("S{n}")));
            songs
                .map(|(id, title)| favorite(&id, &title, "X", Tap::Liked))
                .collect()
        };
        let refused = |page, now| {
            assert_eq!(sync(&database, page, now), Ok(Synced::Unlikely));
        };
        changed(sync(&database, page(0..40), NOW));
        // As often as it likes on one day, and with a clock that hasn't been set.
        for time in [0, 60, 120, 180] {
            refused(page(30..40), NOW + time);
            refused(page(30..40), time * DAY);
        }
        // Another short one starts again, and so does a normal one.
        refused(page(10..20), NOW + DAY);
        refused(page(10..20), NOW + 2 * DAY);
        changed(sync(&database, page(0..40), NOW + 2 * DAY));
        refused(page(10..20), NOW + 3 * DAY);
        // The clock may jump back. A song more is still the same list.
        let mut grown = page(10..20);
        grown.push(favorite("new", "New", "X", Tap::Disliked));
        refused(grown.clone(), NOW - 9 * DAY);
        assert_eq!(read_tap(&database, "New by X.mp3"), Ok(None));
        assert_eq!(changed(sync(&database, grown.clone(), NOW + 4 * DAY)), 2);
        assert_eq!(read_tap(&database, "S0 by X.mp3"), Ok(None));
        assert_eq!(read_tap(&database, "New by X.mp3"), Ok(Some(Tap::Disliked)));
        // The long list is still there a day later.
        changed(sync(&database, grown, NOW + 5 * DAY));
        let sql = "SELECT count(*) FROM site_marks_long";
        assert_eq!(database.query_row(sql, [], |row| row.get(0)), Ok(40));
    }

    #[test]
    fn a_dislike_that_was_taken_back_here_can_be_taken_back_on_the_site() {
        let database = library(&[
            "A by X.mp3",
            "B by X.mp3",
            "C by X.mp3",
            "D by X.mp3",
            "E by X.mp3",
        ]);
        // The page tells no id for B, there are two songs D, and E is on both lists.
        database
            .execute("INSERT INTO songs VALUES ('D2.mp3', 'D', 'X', 0)", [])
            .unwrap();
        let page = vec![
            favorite("1", "A", "X", Tap::Disliked),
            favorite("", "B", "X", Tap::Disliked),
            favorite("3", "C", "X", Tap::Disliked),
            favorite("4", "D", "X", Tap::Disliked),
            favorite("5", "E", "X", Tap::Disliked),
            favorite("6", "E", "X", Tap::Liked),
        ];
        changed(sync(&database, page, NOW));
        let next = |except: &[&str]| {
            let except: Vec<_> = except.iter().map(|id| id.to_string()).collect();
            restorable(&database, &except).unwrap().map(|song| song.id)
        };
        assert_eq!(next(&[]), None);
        for file in ["B by X.mp3", "D by X.mp3", "D2.mp3", "E by X.mp3"] {
            tap(&database, file, Tap::Neither);
        }
        assert_eq!(next(&[]), None);
        tap(&database, "A by X.mp3", Tap::Neither);
        tap(&database, "C by X.mp3", Tap::Liked);
        assert_eq!(next(&[]).as_deref(), Some("1"));
        assert_eq!(next(&["1"]).as_deref(), Some("3"));
        assert_eq!(next(&["1", "3"]), None);
        // Once the site has done it, only the like is left to tell.
        told(&database, &wanted("3", "C", "X"), Tap::Neither, NOW).unwrap();
        assert_eq!(next(&["1"]), None);
        let found = find(&database, &[wanted("3", "C", "X")]).unwrap().remove(0);
        assert_eq!((found.tap, found.own), (Some(Tap::Liked), true));
        forget(&database).unwrap();
        assert_eq!(next(&[]), None);
    }

    #[test]
    fn only_songs_that_are_disliked_for_certain_can_be_removed() {
        let files = [
            "Sure by X.mp3",
            "Known by X.mp3",
            "Liked too by X.mp3",
            "Twice by X.mp3",
            "Twice (2) by X.mp3",
            "Own by X.mp3",
            "New by X.mp3",
            "Other by Y.mp3",
            "Nothing by X.mp3",
        ];
        let database = library(&files);
        let run = |sql: &str| database.execute(sql, []).unwrap();
        run("UPDATE songs SET title = 'Twice' WHERE file LIKE 'Twice%'");
        // The name says one song, and the inside another one.
        run("UPDATE songs SET title = 'Inside', artist = 'X' WHERE file LIKE 'Other%'");
        run("UPDATE songs SET title = 'By id', artist = 'X' WHERE file LIKE 'Known%'");
        know(&database, "2", "Known by X.mp3").unwrap();
        let no = |id, title| favorite(id, title, "X", Tap::Disliked);
        let page = vec![
            no("1", "Sure"),
            no("10", "Sure"),
            no("2", "By id"),
            no("3", "Liked too"),
            favorite("4", "Liked too", "X", Tap::Liked),
            no("5", "Twice"),
            no("6", "Own"),
            no("7", "Inside"),
            no("", "Nothing"),
            no("9", "Elsewhere"),
        ];
        changed(sync(&database, page, NOW));
        tap(&database, "Own by X.mp3", Tap::Liked);
        // The site has been told, but its list doesn't have it yet.
        tap(&database, "New by X.mp3", Tap::Disliked);
        told(&database, &wanted("8", "New", "X"), Tap::Disliked, NOW).unwrap();
        let mut sure = removable(&database).unwrap();
        sure.sort();
        let pair = |file: &str, id: &str| (file.to_owned(), id.to_owned());
        assert_eq!(
            sure,
            [pair("Known by X.mp3", "2"), pair("Sure by X.mp3", "1")]
        );

        // Taking the dislike back in time saves the file.
        send_away(&database, &sure).unwrap();
        tap(&database, "Sure by X.mp3", Tap::Neither);
        let next = next_to_leave(&database).unwrap();
        assert_eq!(next, Some(pair("Known by X.mp3", "2")));
        has_left(&database, "Known by X.mp3", "2").unwrap();
        assert_eq!(next_to_leave(&database), Ok(None));
        // Afterwards it still can be taken back on the site.
        tap(&database, "Known by X.mp3", Tap::Neither);
        let song = restorable(&database, &["1".into(), "6".into(), "10".into()]).unwrap();
        assert_eq!(song.map(|song| song.id), Some("2".into()));
    }

    #[test]
    fn other_new_songs_wait_until_every_liked_one_is_here() {
        let database = library(&["A by X.mp3"]);
        let page = |title: &str| vec![favorite("1", title, "X", Tap::Liked)];
        let new = wanted("7", "New", "X");
        let waits = || find(&database, std::slice::from_ref(&new)).unwrap()[0].can_wait;
        assert!(!waits());
        changed(sync(&database, page("B"), NOW));
        assert!(waits());
        changed(sync(&database, page("A"), NOW));
        assert!(!waits());
    }

    #[test]
    fn a_like_that_only_the_list_of_songs_shows_changes_nothing_here() {
        let database = library(&["A by X.mp3", "B by X.mp3"]);
        // A was never tapped, and the like of B was taken back.
        tap(&database, "B by X.mp3", Tap::Neither);
        told(&database, &wanted("2", "B", "X"), Tap::Neither, NOW).unwrap();
        for day in 0..5 {
            let found = find(&database, &[wanted("1", "A", "X"), wanted("2", "B", "X")]).unwrap();
            // Nothing is somebody's own, so nothing is sent when they play.
            assert!(found.iter().all(|song| !song.own));
            assert_eq!(found[1].tap, Some(Tap::Neither));
            assert_eq!(changed(sync(&database, vec![], NOW + day * DAY)), 0);
        }
        assert_eq!(read_tap(&database, "A by X.mp3"), Ok(None));
    }

    #[test]
    fn a_first_few_likes_do_not_make_an_empty_page_suspicious() {
        let files = ["1", "2", "3"].map(|n| format!("S{n} by X.mp3"));
        let database = library(&files.each_ref().map(String::as_str));
        for (n, file) in files.iter().enumerate() {
            let id = n.to_string();
            tap(&database, file, Tap::Liked);
            know(&database, &id, file).unwrap();
            told(&database, &wanted(&id, "S", "X"), Tap::Liked, NOW).unwrap();
        }
        assert_eq!(changed(sync(&database, vec![], NOW + 60)), 0);
        assert_eq!(read_tap(&database, &files[0]), Ok(Some(Tap::Liked)));
        // By then the page must have caught up.
        let later = NOW + 2 * TOLD_LASTS;
        assert_eq!(sync(&database, vec![], later), Ok(Synced::Unlikely));
    }

    #[test]
    fn what_the_site_was_just_told_is_not_undone_by_its_slow_page() {
        let database = library(&["A by X.mp3"]);
        let song = wanted("1", "A", "X");
        let others = || vec![favorite("8", "Y", "Y", Tap::Liked)];
        tap(&database, "A by X.mp3", Tap::Liked);
        told(&database, &song, Tap::Liked, NOW).unwrap();
        assert_eq!(changed(sync(&database, others(), NOW + 60)), 0);
        assert_eq!(read_tap(&database, "A by X.mp3"), Ok(Some(Tap::Liked)));
        // Much later it can only mean that the like was taken back on the site.
        assert_eq!(changed(sync(&database, others(), NOW + 2 * TOLD_LASTS)), 1);
        assert_eq!(read_tap(&database, "A by X.mp3"), Ok(None));

        // The same for a like that was taken back here.
        let page = || vec![favorite("1", "A", "X", Tap::Liked)];
        changed(sync(&database, page(), NOW));
        tap(&database, "A by X.mp3", Tap::Neither);
        told(&database, &song, Tap::Neither, NOW).unwrap();
        assert_eq!(changed(sync(&database, page(), NOW + 60)), 0);
        assert_eq!(read_tap(&database, "A by X.mp3"), Ok(Some(Tap::Neither)));
    }

    #[test]
    fn unclear_songs_are_counted_and_not_guessed() {
        let database = library(&["A by X.mp3", "A by x!.mp3", "B by X.mp3", "C by X.mp3"]);
        know(&database, "7", "C by X.mp3").unwrap();
        let page = vec![
            favorite("1", "A", "X", Tap::Liked),
            // Twice, and not the same.
            favorite("2", "B", "X", Tap::Liked),
            favorite("3", "B", "X", Tap::Disliked),
            // This file is known to be another recording.
            favorite("4", "C", "X", Tap::Liked),
            favorite("5", "Not here", "X", Tap::Liked),
        ];
        let expected = Synced::Done {
            changed: 0,
            unclear: 3,
            elsewhere: 1,
        };
        assert_eq!(sync(&database, page, NOW), Ok(expected));
        // An id is always clear.
        assert_eq!(
            changed(sync(
                &database,
                vec![favorite("7", "?", "?", Tap::Liked)],
                NOW
            )),
            1
        );
        assert_eq!(read_tap(&database, "C by X.mp3"), Ok(Some(Tap::Liked)));
    }

    #[test]
    fn songs_of_the_site_are_found_on_the_device() {
        let database = library(&["A by X.mp3", "Odd by X.mp3", "T by X.mp3", "T by X..mp3"]);
        know(&database, "2", "Odd by X.mp3").unwrap();
        tap(&database, "Odd by X.mp3", Tap::Disliked);
        let page = vec![
            favorite("1", "A", "X", Tap::Liked),
            favorite("3", "New", "X", Tap::Liked),
        ];
        sync(&database, page, NOW).unwrap();
        let songs = [
            wanted("1", "A", "X"),
            wanted("2", "Even", "Y"),
            wanted("3", "New", "X"),
            wanted("4", "T", "X"),
        ];
        let found = find(&database, &songs).unwrap();
        let summary: Vec<_> = found
            .iter()
            .map(|song| (song.on_device, song.tap, song.own))
            .collect();
        let expected = [
            (true, Some(Tap::Liked), false),
            (true, Some(Tap::Disliked), true),
            (false, Some(Tap::Liked), false),
            (true, None, false),
        ];
        assert_eq!(summary, expected);
        assert_eq!(found[0].path.to_str(), Some("A by X.mp3"));
        // None of the two is chosen.
        let name = |song: &Found| song.path.to_string_lossy().into_owned();
        assert!(!name(&found[3]).starts_with("T by X."));

        // A favorite that is saved later is liked straight away.
        welcome(&database, &songs[2], &name(&found[2])).unwrap();
        assert_eq!(read_tap(&database, &name(&found[2])), Ok(Some(Tap::Liked)));
        // But not if somebody has tapped something else in the meantime.
        know(&database, "3", "x.mp3").unwrap();
        tap(&database, "x.mp3", Tap::Neither);
        welcome(&database, &songs[2], "x.mp3").unwrap();
        assert_eq!(read_tap(&database, "x.mp3"), Ok(Some(Tap::Neither)));
    }
}
