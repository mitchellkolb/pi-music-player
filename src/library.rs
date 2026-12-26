//! Keeps track of the songs in the music folder, and of what people have chosen.
//!
//! The database only describes the files. It never changes or deletes them. What it knows
//! about them can be read again, but likes, dislikes and settings exist nowhere else.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

use crate::{
    check::Look,
    chooser::Saved,
    favorites::Favorite,
    marks::{self, Synced, Wanted},
    missing::{Missing, Outcome},
    playlist::{Entry, List, Tap},
    song::{self, Details},
    volume::{Kind, Levels},
};

/// Songs whose details are saved together, to spare the SD card. Few enough that a tap
/// doesn't have to wait long for its turn.
const BATCH: usize = 20;

/// Never more disliked songs than this are removed without asking, because so many new ones
/// at once can also be a mistake of the site.
const MOST_DISLIKED: usize = 25;
const REMOVE: &str = "remove disliked";

/// When the site was last found to be slow or unwilling. Then nobody looks for liked songs that
/// aren't here for so many seconds. After that only half as many are brought, until so many
/// have arrived without trouble.
const SLOW_SITE: &str = "slow site";
const REST: i64 = 24 * 60 * 60;
const CAREFUL: &str = "careful";
const CAREFUL_SONGS: usize = 20;

/// A song that seems to be damaged is looked at again after a day, before anything happens.
const SECOND_LOOK: i64 = 24 * 60 * 60;
/// Every song is looked at again after 120 days, because cards grow old.
const NEXT_LOOK: i64 = 120 * 24 * 60 * 60;
/// If more songs than this seem to be damaged, it is the card and not the songs. Then none is
/// removed.
const MOST_DAMAGED: i64 = 10;
const CHECKS: &str = "
    CREATE TABLE IF NOT EXISTS checks (
        file TEXT PRIMARY KEY,             -- as in songs, and the next two as well
        size INTEGER NOT NULL,
        modified INTEGER NOT NULL,
        checked INTEGER NOT NULL,          -- when somebody listened to it
        damaged TEXT                       -- NULL if it is fine, otherwise the hash of what was
                                           -- read, or empty if it couldn't be read
    );";

/// Changes to these must keep older versions of the player working, because an update can be
/// rolled back after it has already opened the database. Add to them, don't rename or remove.
const SONGS: &str = " songs (
        id INTEGER PRIMARY KEY,
        file TEXT NOT NULL UNIQUE,         -- name inside the music folder
        size INTEGER NOT NULL,
        modified INTEGER NOT NULL,
        title TEXT,                        -- NULL until the file has been read
        artist TEXT,
        album TEXT,
        missing INTEGER NOT NULL DEFAULT 0 -- 1 while the file isn't in the folder
    );";
/// What people chose on this device, apart from the songs, so that nothing learned about the
/// files can ever change it.
const CHOICES: &str = "
    CREATE TABLE IF NOT EXISTS taps (
        file TEXT PRIMARY KEY,             -- as in songs
        choice TEXT NOT NULL               -- 'liked', 'disliked', or 'neither' if taken back
    );
    CREATE TABLE IF NOT EXISTS settings (
        name TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );";

pub struct Library {
    folder: PathBuf,
    file: PathBuf,
    database: Connection,
    /// False while the database only exists in memory, because the disk doesn't work.
    on_disk: bool,
    /// False while nobody knows what the settings on the disk are.
    settings_known: bool,
}

/// Something to remember.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// `None` forgets that the song was ever tapped.
    Tap(PathBuf, Option<Tap>),
    List(List),
    Shuffle(bool),
    /// Where the volume slider is for one kind of output, from 0 to 1.
    Volume(Kind, f32),
    Output(Kind),
    /// The address of the Bluetooth speaker to use.
    Speaker(String),
    /// Whether Bluetooth is switched on.
    Bluetooth(bool),
    /// Whether the music site isn't to be used.
    OfflineOnly(bool),
    /// Whether disliked songs are removed from this device, now and in the future.
    RemoveDisliked(bool),
    /// Which file a song of the music site is.
    SiteSong(String, PathBuf),
    /// The site has accepted this tap.
    Told(Wanted, Tap),
    /// A song that this app has just put into the folder.
    NewSong(Wanted, String, PathBuf),
    /// Whose likes and dislikes these are from now on. Those of somebody else are forgotten.
    Account(String),
    /// Not to remember, but asked in the same order: which songs of the music site are here.
    /// The answer has the same number.
    Find(u64, Vec<Wanted>),
    /// The likes and dislikes that the site has.
    Sync(Vec<Favorite>),
    /// A question as well: is there a dislike that the site should take back? Not one of these.
    Restorable(u64, Vec<String>),
    /// Another question: which liked song that isn't here should be looked for?
    Missing(u64),
    /// What became of looking for the liked song with this id.
    LookedFor(String, Outcome),
    /// The site is slow or unwilling, so nobody looks for songs there for a day.
    SlowSite,
    /// What somebody who listened to this song has found.
    Checked(PathBuf, Look),
    /// Nothing new, only a request to try again now what couldn't be saved so far.
    Flush,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub list: List,
    pub shuffle: bool,
    pub volume: Levels,
    pub sound: Saved,
    pub offline_only: bool,
}

/// The disliked songs that are still on this device.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Dislikes {
    /// Whether they are removed.
    pub on: bool,
    /// How many are being removed now.
    pub leaving: usize,
    /// How many others could be removed, and how much room they take, in bytes.
    pub removable: usize,
    pub size: u64,
}

/// What a look at the music folder found.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    pub songs: usize,
    pub new_or_changed: usize,
}

impl Library {
    /// Opens the database. Music must play even when that fails, so without a usable disk the
    /// library is kept in memory, with whatever can still be read from the disk.
    pub fn open(folder: PathBuf, file: PathBuf) -> rusqlite::Result<Self> {
        let mut settings_known = true;
        let (database, on_disk) = match open_file(&file) {
            Ok(database) => (database, true),
            Err(error) => {
                eprintln!("library: keeping it in memory, {error}");
                let database = match read_only(&file) {
                    Ok(file) => {
                        settings_known = can_read_settings(&file);
                        in_memory(&file)?
                    }
                    Err(_) => {
                        settings_known = false;
                        connect(Path::new(":memory:"))?
                    }
                };
                (database, false)
            }
        };
        Ok(Self {
            folder,
            file,
            database,
            on_disk,
            settings_known,
        })
    }

    pub fn on_disk(&self) -> bool {
        self.on_disk
    }

    /// Tries the disk again when it couldn't be used at all.
    pub fn reopen(&mut self) -> Result<(), Box<dyn Error>> {
        self.database = open_file(&self.file)?;
        self.on_disk = true;
        self.settings_known = true;
        Ok(())
    }

    /// Brings the database up to date with the files in the music folder.
    pub fn refresh(&mut self) -> io::Result<Found> {
        // Read the whole folder first, so a failing disk can't make songs look deleted.
        let files = list_songs(&self.folder)?;
        self.store(&files)
            .or_else(|error| {
                // The card may be full, for example. The list of songs can be made again, so
                // it moves to memory, and only the choices still need the disk.
                eprintln!("library: keeping the songs in memory, {error}");
                self.database.execute_batch(&format!(
                    "PRAGMA temp_store = MEMORY;
                     CREATE TEMP TABLE IF NOT EXISTS {SONGS}
                     INSERT OR IGNORE INTO temp.songs SELECT * FROM main.songs;"
                ))?;
                self.store(&files)
            })
            .or_else(|error| {
                eprintln!("library: keeping everything in memory, {error}");
                self.database = in_memory(&self.database)?;
                self.on_disk = false;
                self.store(&files)
            })
            .map_err(io::Error::other)
    }

    fn store(&mut self, files: &HashMap<String, (i64, i64)>) -> rusqlite::Result<Found> {
        let change = self.database.transaction()?;
        let mut new_or_changed = 0;
        {
            let mut known = change.prepare("SELECT file FROM songs WHERE NOT missing")?;
            let gone: Vec<String> = known
                .query_map([], |row| row.get(0))?
                .filter(|name| {
                    name.as_ref()
                        .map_or(true, |name: &String| !files.contains_key(name))
                })
                .collect::<Result<_, _>>()?;
            for name in gone {
                change.execute("UPDATE songs SET missing = 1 WHERE file = ?", [name])?;
            }
            let mut add = change.prepare(
                "INSERT INTO songs (file, size, modified) VALUES (?1, ?2, ?3)
                 ON CONFLICT (file) DO UPDATE SET size = ?2, modified = ?3, title = NULL,
                     artist = NULL, album = NULL
                 WHERE size != ?2 OR modified != ?3",
            )?;
            let mut returned =
                change.prepare("UPDATE songs SET missing = 0 WHERE file = ? AND missing")?;
            for (name, (size, modified)) in files {
                new_or_changed += add.execute(params![name, size, modified])?;
                returned.execute([name])?;
            }
        }
        change.commit()?;
        Ok(Found {
            songs: files.len(),
            new_or_changed,
        })
    }

    /// Every song that can be played now, by artist and title. Disliked ones are also there
    /// without a file, so that the dislike can be taken back.
    pub fn songs(&self) -> rusqlite::Result<Vec<Entry>> {
        self.database
            .prepare(
                // Every tap is a new row in its table, so the numbers of the rows show in which
                // order they were made.
                "SELECT file, title, artist, choice, taps.rowid, missing
                 FROM songs LEFT JOIN taps USING (file)
                 WHERE NOT missing OR choice = 'disliked'
                 ORDER BY artist COLLATE NOCASE, title COLLATE NOCASE, file",
            )?
            .query_map([], |row| {
                let path = self.folder.join(row.get::<_, String>(0)?);
                let details = match (row.get(1)?, row.get(2)?) {
                    (Some(title), Some(artist)) => Details {
                        title,
                        artist,
                        ..Details::default()
                    },
                    // The file hasn't been read yet.
                    _ => song::details_from_name(&path),
                };
                let choice: Option<String> = row.get(3)?;
                Ok(Entry {
                    path,
                    title: details.title,
                    artist: details.artist,
                    turn: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    tap: choice.as_deref().and_then(Tap::from_name),
                    gone: row.get(5)?,
                })
            })?
            .collect()
    }

    /// How much room the songs take, in bytes.
    pub fn size(&self) -> rusqlite::Result<u64> {
        let sql = "SELECT total(size) FROM songs WHERE NOT missing";
        self.database
            .query_row(sql, [], |row| row.get::<_, f64>(0))
            .map(|size| size as u64)
    }

    pub fn settings(&self) -> Settings {
        let unreadable = Cell::new(!self.settings_known);
        let get = |name| -> Option<String> {
            self.database
                .query_row("SELECT value FROM settings WHERE name = ?", [name], |row| {
                    row.get(0)
                })
                .optional()
                .unwrap_or_else(|error| {
                    eprintln!("library: the setting {name} can't be read: {error}");
                    unreadable.set(true);
                    None
                })
        };
        let volume = |name| {
            get(name)
                .and_then(|value| value.parse().ok())
                .filter(|volume| (0.0..=1.0).contains(volume))
        };
        Settings {
            list: match get("list").as_deref() {
                Some("liked") => List::Liked,
                _ => List::All,
            },
            shuffle: get("shuffle").as_deref() != Some("off"),
            volume: Levels {
                wired: volume("volume wired"),
                bluetooth: volume("volume bluetooth"),
            },
            sound: Saved {
                output: match get("output").as_deref() {
                    Some("wired") => Some(Kind::Wired),
                    Some("bluetooth") => Some(Kind::Bluetooth),
                    _ => None,
                },
                speaker: get("speaker"),
                bluetooth: get("bluetooth").map(|value| value != "off"),
                unreadable: unreadable.get(),
            },
            offline_only: get("offline only").as_deref() == Some("on"),
        }
    }

    /// Saves all of these or none. When it returns, a power cut can't undo them.
    pub fn save(&mut self, changes: &[Change]) -> rusqlite::Result<()> {
        let result = self.save_all(changes);
        if result.as_ref().is_err_and(is_damaged) {
            // `reopen` repairs it.
            self.on_disk = false;
        }
        result
    }

    fn save_all(&mut self, changes: &[Change]) -> rusqlite::Result<()> {
        let all = self.database.transaction()?;
        for change in changes {
            let (name, value) = match change {
                Change::Tap(path, tap) => {
                    save_tap(&all, path, *tap)?;
                    continue;
                }
                Change::SiteSong(id, path) => {
                    marks::know(&all, id, &name_of(path))?;
                    continue;
                }
                Change::Told(song, tap) => {
                    marks::told(&all, song, *tap, now())?;
                    continue;
                }
                Change::NewSong(song, album, path) => {
                    add_song(&all, song, album, path)?;
                    continue;
                }
                Change::Account(owner) => {
                    let sql = "SELECT value FROM settings WHERE name = 'account'";
                    let old: Option<String> =
                        all.query_row(sql, [], |row| row.get(0)).optional()?;
                    if old.is_some_and(|old| old != *owner) {
                        println!("library: another account, so its likes start afresh");
                        marks::forget(&all)?;
                        // Whoever this is hasn't agreed to it.
                        all.execute("DELETE FROM settings WHERE name = ?", [REMOVE])?;
                    }
                    ("account", owner.clone())
                }
                Change::Flush
                | Change::Find(..)
                | Change::Sync(_)
                | Change::Restorable(..)
                | Change::Missing(_)
                | Change::Checked(..) => continue,
                Change::LookedFor(id, outcome) => {
                    marks::looked_for(&all, id, *outcome)?;
                    if *outcome == Outcome::Saved {
                        all.execute(
                            "UPDATE settings SET value = max(value - 1, 0) WHERE name = ?",
                            [CAREFUL],
                        )?;
                    }
                    continue;
                }
                Change::SlowSite => {
                    let sql = "INSERT OR REPLACE INTO settings (name, value) VALUES (?, ?)";
                    all.execute(sql, [CAREFUL, &CAREFUL_SONGS.to_string()])?;
                    (SLOW_SITE, now().to_string())
                }
                Change::RemoveDisliked(on) => {
                    if *on {
                        marks::send_away(&all, &marks::removable(&all)?)?;
                    } else {
                        all.execute("DELETE FROM leaving", [])?;
                    }
                    (REMOVE, if *on { "on" } else { "off" }.into())
                }
                Change::OfflineOnly(on) => ("offline only", if *on { "on" } else { "off" }.into()),
                Change::List(List::All) => ("list", "all".into()),
                Change::List(List::Liked) => ("list", "liked".into()),
                Change::Shuffle(on) => ("shuffle", if *on { "on" } else { "off" }.into()),
                Change::Volume(Kind::Wired, level) => ("volume wired", level.to_string()),
                Change::Volume(Kind::Bluetooth, level) => ("volume bluetooth", level.to_string()),
                Change::Output(Kind::Wired) => ("output", "wired".into()),
                Change::Output(Kind::Bluetooth) => ("output", "bluetooth".into()),
                Change::Speaker(address) => ("speaker", address.clone()),
                Change::Bluetooth(on) => ("bluetooth", if *on { "on" } else { "off" }.into()),
            };
            all.execute(
                "INSERT OR REPLACE INTO settings (name, value) VALUES (?, ?)",
                [name, &value],
            )?;
        }
        all.commit()
    }

    /// Reads the title, artist and album of a few songs that don't have them yet.
    /// Returns how many it did, so zero means the library is complete.
    pub fn read_details(&mut self) -> rusqlite::Result<usize> {
        let names: Vec<String> = self
            .database
            .prepare("SELECT file FROM songs WHERE title IS NULL AND NOT missing LIMIT ?")?
            .query_map([BATCH as i64], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let details: Vec<(Details, Option<String>)> = names
            .iter()
            .map(|name| {
                let path = self.folder.join(name);
                song::details(&path).unwrap_or_else(|error| {
                    println!("library: {name} can't be read: {error}");
                    (song::details_from_name(&path), None)
                })
            })
            .collect();
        let change = self.database.transaction()?;
        for (name, (details, id)) in names.iter().zip(details) {
            change.execute(
                "UPDATE songs SET title = ?, artist = ?, album = ? WHERE file = ?",
                params![details.title, details.artist, details.album, name],
            )?;
            if let Some(id) = id {
                marks::know_from_file(&change, &id, name)?;
            }
        }
        change.commit()?;
        Ok(names.len())
    }

    /// Finds songs of the music site on this device.
    pub fn find(&self, songs: &[Wanted]) -> rusqlite::Result<Vec<marks::Found>> {
        let mut found = marks::find(&self.database, songs)?;
        for song in &mut found {
            song.path = self.folder.join(&song.path);
        }
        Ok(found)
    }

    /// A song that the music site should no longer have as disliked.
    pub fn restorable(&self, except: &[String]) -> rusqlite::Result<Option<Wanted>> {
        marks::restorable(&self.database, except)
    }

    /// The liked song to look for on the site, if it is time for one.
    pub fn missing(&self) -> rusqlite::Result<Option<Missing>> {
        let number = |name| {
            let sql = "SELECT CAST(value AS INTEGER) FROM settings WHERE name = ?";
            let number = self.database.query_row(sql, [name], |row| row.get(0));
            number.optional().map(Option::<i64>::unwrap_or_default)
        };
        // Without the disk nobody would remember what was tried.
        if !self.on_disk || now() - number(SLOW_SITE)? < REST {
            return Ok(None);
        }
        let mut song = marks::missing(&self.database)?;
        if let Some(song) = &mut song {
            song.path = self.folder.join(&song.path);
            song.careful = number(CAREFUL)? > 0;
        }
        Ok(song)
    }

    /// Takes over the likes and dislikes of the music site.
    pub fn sync(&mut self, favorites: Vec<Favorite>) -> rusqlite::Result<Synced> {
        let all = self.database.transaction()?;
        let result = marks::sync(&all, favorites, now())?;
        if result != Synced::Unlikely && removes_disliked(&all)? {
            let songs = not_leaving(&all)?;
            if songs.len() <= MOST_DISLIKED {
                marks::send_away(&all, &songs)?;
            } else {
                let count = songs.len();
                println!("library: {count} new dislikes at once, so somebody has to agree first");
            }
        }
        all.commit()?;
        Ok(result)
    }

    pub fn dislikes(&self) -> rusqlite::Result<Dislikes> {
        let songs = not_leaving(&self.database)?;
        let mut size = 0;
        let mut look = self
            .database
            .prepare("SELECT size FROM songs WHERE file = ?")?;
        for (file, _) in &songs {
            size += look.query_row([file], |row| row.get::<_, i64>(0))?;
        }
        let sql = "SELECT count(*) FROM leaving";
        let leaving: i64 = self.database.query_row(sql, [], |row| row.get(0))?;
        Ok(Dislikes {
            on: removes_disliked(&self.database)?,
            leaving: leaving as usize,
            removable: songs.len(),
            size: size as u64,
        })
    }

    /// Removes the next disliked song from the disk. Returns whether there was one. The power
    /// can fail at any time: a file that is gone already counts as removed.
    pub fn remove_disliked(&mut self) -> Result<bool, Box<dyn Error>> {
        // What is only in memory isn't reason enough.
        if !self.on_disk || !removes_disliked(&self.database)? {
            return Ok(false);
        }
        let Some((file, id)) = marks::next_to_leave(&self.database)? else {
            return Ok(false);
        };
        self.remove(&file)?;
        let change = self.database.transaction()?;
        marks::has_left(&change, &file, &id)?;
        change.commit()?;
        Ok(true)
    }
}

impl Library {
    /// Takes one song off the disk. One that is gone already is fine as well.
    fn remove(&self, file: &str) -> Result<(), Box<dyn Error>> {
        let path = self.folder.join(file);
        if path.parent() != Some(&self.folder) || name_of(&path) != file {
            return Err("a name that leads out of the music folder".into());
        }
        // Only a file, whatever has this name.
        match fs::symlink_metadata(&path) {
            Ok(about) if !about.is_file() => Err(format!("{file} isn't a file").into()),
            Ok(_) => Ok(fs::remove_file(&path)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// The song to listen to next. New ones come first, then those that seemed to be damaged a
    /// day ago, and then those that nobody has listened to for long.
    pub fn next_to_check(&self) -> rusqlite::Result<Option<PathBuf>> {
        self.next_to_check_at(now())
    }

    fn next_to_check_at(&self, now: i64) -> rusqlite::Result<Option<PathBuf>> {
        // In memory, everything would begin again every time.
        if !self.on_disk {
            return Ok(None);
        }
        let sql = "SELECT songs.file FROM songs LEFT JOIN checks
                   ON checks.file = songs.file AND checks.size = songs.size
                       AND checks.modified = songs.modified
                   WHERE NOT missing AND songs.file NOT IN (SELECT file FROM leaving)
                       AND (checked IS NULL OR checked <= ?1 OR checked > ?3
                           OR damaged IS NOT NULL AND checked <= ?2)
                   ORDER BY checked IS NOT NULL, damaged IS NULL, checked, songs.file LIMIT 1";
        let times = [now - NEXT_LOOK, now - SECOND_LOOK, now];
        let file = self
            .database
            .query_row(sql, times, |row| row.get::<_, String>(0));
        Ok(file.optional()?.map(|file| self.folder.join(file)))
    }

    /// Takes in what somebody has found who listened to a song. Returns whether it was removed.
    /// Only a song that is damaged in exactly the same way after a day is.
    pub fn checked(&mut self, path: &Path, look: &Look) -> Result<bool, Box<dyn Error>> {
        self.checked_at(path, look, now())
    }

    fn checked_at(&mut self, path: &Path, look: &Look, now: i64) -> Result<bool, Box<dyn Error>> {
        if !self.on_disk {
            return Ok(false);
        }
        let file = name_of(path);
        let sql = "SELECT size, modified FROM songs WHERE file = ? AND NOT missing";
        let known: Option<(i64, i64)> = self
            .database
            .query_row(sql, [&file], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let there =
            fs::symlink_metadata(self.folder.join(&file)).and_then(|about| about_file(&about));
        // Nothing is known about a file that was changed or removed in the meantime.
        let Some((size, modified)) = known.filter(|known| there.is_ok_and(|now| now == *known))
        else {
            return Ok(false);
        };
        let damaged = match look {
            Look::Fine => None,
            Look::Unreadable => Some(""),
            Look::Damaged(hash) => Some(hash.as_str()),
        };
        let sql = "SELECT count(*) FROM checks WHERE file = ? AND size = ? AND modified = ?
                   AND damaged = ? AND damaged <> '' AND checked <= ?";
        let before = params![file, size, modified, damaged, now - SECOND_LOOK];
        let is_certain = self
            .database
            .query_row(sql, before, |row| row.get::<_, i64>(0))?
            > 0;
        self.database.execute(
            "INSERT OR REPLACE INTO checks (file, size, modified, checked, damaged)
             VALUES (?, ?, ?, ?, ?)",
            params![file, size, modified, now, damaged],
        )?;
        if !is_certain {
            if damaged.is_some() {
                println!("library: a song seems to be damaged, so it is looked at again tomorrow");
            }
            return Ok(false);
        }
        let sql = "SELECT count(*) FROM checks JOIN songs USING (file)
                   WHERE damaged IS NOT NULL AND NOT missing";
        let all: i64 = self.database.query_row(sql, [], |row| row.get(0))?;
        if all > MOST_DAMAGED {
            println!("library: {all} songs seem to be damaged, so it may be the card. All stay");
            return Ok(false);
        }
        self.remove(&file)?;
        marks::is_lost(&self.database, &file)?;
        self.database
            .execute("DELETE FROM checks WHERE file = ?", [&file])?;
        println!("library: a damaged song is removed: {file}");
        Ok(true)
    }
}

fn removes_disliked(database: &Connection) -> rusqlite::Result<bool> {
    let sql = "SELECT value = 'on' FROM settings WHERE name = ?";
    let on = database.query_row(sql, [REMOVE], |row| row.get(0));
    Ok(on.optional()?.unwrap_or(false))
}

/// The disliked songs that could be removed, but aren't about to be.
fn not_leaving(database: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let mut leaving = database.prepare("SELECT file FROM leaving")?;
    let leaving = leaving.query_map([], |row| row.get(0))?;
    let leaving: HashSet<String> = leaving.collect::<Result<_, _>>()?;
    let mut songs = marks::removable(database)?;
    songs.retain(|(file, _)| !leaving.contains(file));
    Ok(songs)
}

/// In seconds, for comparing with other times from here.
fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs() as i64)
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// Adds a new file with all that is known about it, so that it doesn't have to be read again.
fn add_song(
    database: &Connection,
    song: &Wanted,
    album: &str,
    path: &Path,
) -> rusqlite::Result<()> {
    let name = name_of(path);
    // Gone again already. The next look into the folder would only say the same.
    let Ok((size, modified)) = fs::metadata(path).and_then(|about| about_file(&about)) else {
        return Ok(());
    };
    database.execute(
        "INSERT OR REPLACE INTO songs (file, size, modified, title, artist, album)
         VALUES (?, ?, ?, ?, ?, ?)",
        params![name, size, modified, song.title, song.artist, album],
    )?;
    // Somebody listened to all of it before it was saved.
    database.execute(
        "INSERT OR REPLACE INTO checks (file, size, modified, checked) VALUES (?, ?, ?, ?)",
        params![name, size, modified, now()],
    )?;
    marks::welcome(database, song, &name)
}

fn save_tap(database: &Connection, path: &Path, tap: Option<Tap>) -> rusqlite::Result<()> {
    let file = name_of(path);
    match tap {
        None => database.execute("DELETE FROM taps WHERE file = ?", [file])?,
        Some(tap) => database.execute(
            "INSERT OR REPLACE INTO taps (file, choice) VALUES (?, ?)",
            [&file, tap.name()],
        )?,
    };
    Ok(())
}

/// Opens the database on the disk. Only one that is damaged for certain is replaced. Anything
/// else, such as a full or busy disk, can pass, and must not cost anybody their likes.
fn open_file(file: &Path) -> Result<Connection, Box<dyn Error>> {
    finish_replacing(file)?;
    let error = match connect(file) {
        Ok(database) => return Ok(database),
        Err(error) => error,
    };
    eprintln!("library: {error}, trying again");
    thread::sleep(Duration::from_millis(500));
    match connect(file) {
        Err(error) if is_damaged(&error) => {
            eprintln!("library: {error}, building a new one");
            rebuild(file)
        }
        result => Ok(result?),
    }
}

fn is_damaged(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn connect(path: &Path) -> rusqlite::Result<Connection> {
    let mut database = Connection::open(path)?;
    // Nothing else should be using it, so don't keep the music waiting.
    database.busy_timeout(Duration::from_secs(1))?;
    // With these two, a power cut can't damage the database or lose anything already saved.
    database.pragma_update(None, "journal_mode", "WAL")?;
    database.pragma_update(None, "synchronous", "FULL")?;
    database.query_row("PRAGMA quick_check", [], |row| {
        let result: String = row.get(0)?;
        if result == "ok" {
            Ok(())
        } else {
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some(result),
            ))
        }
    })?;
    let upgrade = database.transaction()?;
    let had_choices = upgrade.table_exists(None, "taps")?;
    upgrade.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {SONGS} {CHOICES} {CHECKS} {}",
        marks::TABLES
    ))?;
    let damaged = beside(path, ".damaged");
    if !had_choices && damaged.exists() {
        // After a rollback, an old version that knew nothing of choices may have replaced the
        // database. This happens once, because now there is a table for them.
        copy_choices(&read_only(&damaged)?, &upgrade)?;
    }
    upgrade.commit()?;
    Ok(database)
}

fn read_only(file: &Path) -> rusqlite::Result<Connection> {
    let database = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // `connect` has already waited.
    database.busy_timeout(Duration::from_millis(100))?;
    Ok(database)
}

/// A library that is gone when the app stops, with the choices from another one.
fn in_memory(from: &Connection) -> rusqlite::Result<Connection> {
    let database = connect(Path::new(":memory:"))?;
    copy_choices(from, &database)?;
    Ok(database)
}

/// Whether every setting can be read, so that one that isn't there was never made.
fn can_read_settings(file: &Connection) -> bool {
    let sql = "SELECT count(value) FROM settings NOT INDEXED WHERE length(name || value) > 0";
    file.query_row(sql, [], |_| Ok(())).is_ok()
}

/// Copies likes, dislikes, settings and the ids of songs, as far as they can be read. An error means that they
/// can't be written.
fn copy_choices(from: &Connection, to: &Connection) -> rusqlite::Result<()> {
    for (table, name, value) in [
        ("settings", "name", "value"),
        ("taps", "file", "choice"),
        ("site_songs", "id", "file"),
    ] {
        // Reading in order stops at the first damaged page.
        let sql = format!("SELECT {name}, rowid, {value} FROM {table} NOT INDEXED");
        let mut rows: HashMap<String, (i64, String)> = readable(from, &sql, |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
        })
        .into_iter()
        .collect();
        // The names are also in an index, on other pages, and it leads to the rest one by one.
        let sql = format!("SELECT {name}, rowid FROM {table}");
        let names: Vec<(String, i64)> = readable(from, &sql, |row| Ok((row.get(0)?, row.get(1)?)));
        let sql = format!("SELECT {value} FROM {table} WHERE {name} = ?");
        for (name, number) in names {
            if !rows.contains_key(&name)
                && let Ok(value) = from.query_row(&sql, [&name], |row| row.get(0))
            {
                rows.insert(name, (number, value));
            }
        }
        // The order says which taps are the latest.
        let mut rows: Vec<_> = rows.into_iter().collect();
        rows.sort_by_key(|(_, (number, _))| *number);
        let sql = format!("INSERT OR REPLACE INTO {table} ({name}, {value}) VALUES (?, ?)");
        for (name, (_, value)) in &rows {
            to.execute(&sql, [name, value])?;
        }
        if table == "taps" {
            println!("library: {} likes and dislikes copied", rows.len());
        }
    }
    Ok(())
}

/// The rows up to the first one that can't be read.
fn readable<T>(
    from: &Connection,
    sql: &str,
    read: impl FnMut(&rusqlite::Row) -> rusqlite::Result<T>,
) -> Vec<T> {
    let Ok(mut rows) = from.prepare(sql) else {
        return Vec::new();
    };
    rows.query_map([], read)
        .map(|rows| rows.map_while(Result::ok).collect())
        .unwrap_or_default()
}

/// Replaces a damaged database with a new one that has the same choices, as far as they can
/// still be read. The damaged one is kept for later inspection.
fn rebuild(file: &Path) -> Result<Connection, Box<dyn Error>> {
    let unfinished = beside(file, ".new");
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(beside(&unfinished, suffix));
        // From an earlier time. A log must never end up beside a database it doesn't belong to.
        let _ = fs::remove_file(beside(file, &format!(".damaged{suffix}")));
    }
    let new = connect(&unfinished)?;
    copy_choices(&read_only(file)?, &new)?;
    // Closing it leaves everything in one file, which can be moved.
    new.close().map_err(|(_, error)| error)?;
    // On a nearly full card closing succeeds, but some of the choices stay in the log.
    if beside(&unfinished, "-wal").exists() {
        return Err("no room to finish the new database".into());
    }
    fs::rename(&unfinished, beside(file, ".ready"))?;
    sync_folder(file)?;
    finish_replacing(file)?;
    Ok(connect(file)?)
}

/// Puts a rebuilt database in place, if there is one. The power can fail after every step, so
/// the next start does whatever is left.
fn finish_replacing(file: &Path) -> io::Result<()> {
    let ready = beside(file, ".ready");
    if !ready.exists() {
        return Ok(());
    }
    for suffix in ["", "-wal", "-shm"] {
        let from = beside(file, suffix);
        if from.exists() {
            fs::rename(from, beside(file, &format!(".damaged{suffix}")))?;
        }
    }
    // The old log has to be gone for certain before another database gets this name.
    sync_folder(file)?;
    fs::rename(ready, file)?;
    sync_folder(file)
}

fn sync_folder(file: &Path) -> io::Result<()> {
    fs::File::open(file.parent().unwrap_or(Path::new(".")))?.sync_all()
}

fn beside(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// The name, size and modification time of every MP3 file in the folder.
fn list_songs(folder: &Path) -> io::Result<HashMap<String, (i64, i64)>> {
    let mut files = HashMap::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            println!("library: skipping a file with an unreadable name");
            continue;
        };
        let is_song = Path::new(&name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mp3"));
        if !is_song || name.starts_with('.') {
            continue;
        }
        let about = fs::metadata(entry.path())?;
        if about.is_file() {
            files.insert(name, about_file(&about)?);
        }
    }
    Ok(files)
}

/// The size and the modification time.
fn about_file(about: &fs::Metadata) -> io::Result<(i64, i64)> {
    let modified = about.modified()?.duration_since(UNIX_EPOCH);
    let modified = modified.map_or(0, |time| time.as_secs() as i64);
    Ok((about.len() as i64, modified))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Folder, Mp3};

    fn open(folder: &Folder) -> Library {
        Library::open(folder.path().to_owned(), folder.path().join("library.db")).unwrap()
    }

    fn rows(library: &Library) -> Vec<(String, String, String, String)> {
        library
            .database
            .prepare("SELECT file, title, artist, album FROM songs WHERE NOT missing ORDER BY file")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn row(file: &str, title: &str, artist: &str, album: &str) -> (String, String, String, String) {
        (file.into(), title.into(), artist.into(), album.into())
    }

    const DAY: i64 = 24 * 60 * 60;

    /// A folder with so many songs, and a library that knows them.
    fn songs(name: &str, count: usize) -> (Folder, Library) {
        let folder = Folder::new(name);
        for n in 0..count {
            let song = Mp3::new().tags(&format!("S{n:02}"), "Ann", "").build();
            folder.write(&format!("{n:02}.mp3"), &song);
        }
        let mut library = open(&folder);
        library.refresh().unwrap();
        while library.read_details().unwrap() > 0 {}
        (folder, library)
    }

    fn damaged(hash: &str) -> Look {
        Look::Damaged(hash.into())
    }

    #[test]
    fn only_a_song_that_is_damaged_on_two_days_is_removed() {
        let (folder, mut library) = songs("check-twice", 3);
        let path = |n: usize| folder.path().join(format!("{n:02}.mp3"));
        let start = 1_800_000_000;
        // Every song gets its turn, and then nothing happens for a day.
        for n in 0..3 {
            assert_eq!(library.next_to_check_at(start).unwrap(), Some(path(n)));
            let look = [damaged("a"), Look::Unreadable, Look::Fine][n].clone();
            assert!(!library.checked_at(&path(n), &look, start).unwrap());
        }
        assert_eq!(library.next_to_check_at(start + DAY - 1).unwrap(), None);
        // Too early, it says nothing.
        assert!(
            !library
                .checked_at(&path(0), &damaged("a"), start + 60)
                .unwrap()
        );
        // The card gives something else than before, so nobody can trust it.
        let mut now = start + 60 + DAY;
        for hash in ["b", "c"] {
            assert!(!library.checked_at(&path(0), &damaged(hash), now).unwrap());
            now += DAY;
        }
        for look in [Look::Unreadable, damaged("c"), Look::Fine, damaged("c")] {
            assert!(
                !library.checked_at(&path(0), &look, now).unwrap(),
                "{look:?}"
            );
            now += DAY;
        }
        // One that can't be read never leaves, however often that happens.
        for _ in 0..5 {
            assert!(
                !library
                    .checked_at(&path(1), &Look::Unreadable, now)
                    .unwrap()
            );
            now += DAY;
        }
        // Another file with this name starts afresh.
        folder.write("00.mp3", &Mp3::new().tags("Other", "Bob", "").build());
        assert!(!library.checked_at(&path(0), &damaged("c"), now).unwrap());
        library.refresh().unwrap();
        while library.read_details().unwrap() > 0 {}
        assert_eq!(library.next_to_check_at(now).unwrap(), Some(path(0)));
        assert!(!library.checked_at(&path(0), &damaged("c"), now).unwrap());
        assert!(path(0).exists());
        assert!(
            library
                .checked_at(&path(0), &damaged("c"), now + DAY)
                .unwrap()
        );
        assert!(!path(0).exists() && path(1).exists() && path(2).exists());
        assert_eq!(rows(&library).len(), 2);
        // It is gone, so there is nothing more to do, and nothing goes wrong.
        assert!(
            !library
                .checked_at(&path(0), &damaged("c"), now + 2 * DAY)
                .unwrap()
        );
        // A song that is fine is looked at again much later.
        library.checked_at(&path(1), &Look::Fine, now).unwrap();
        library.checked_at(&path(2), &Look::Fine, now + 1).unwrap();
        assert_eq!(library.next_to_check_at(now + NEXT_LOOK - 1).unwrap(), None);
        assert_eq!(
            library.next_to_check_at(now + NEXT_LOOK).unwrap(),
            Some(path(1))
        );
    }

    #[test]
    fn a_song_that_was_just_saved_is_not_checked_again() {
        let (folder, mut library) = songs("check-new", 1);
        let new = Wanted {
            id: "7".into(),
            title: "New".into(),
            artist: "Ann".into(),
        };
        folder.write("new.mp3", &Mp3::new().tags("New", "Ann", "").build());
        let path = folder.path().join("new.mp3");
        let change = Change::NewSong(new, String::new(), path);
        library.save(&[change]).unwrap();
        let old = folder.path().join("00.mp3");
        assert_eq!(library.next_to_check().unwrap(), Some(old.clone()));
        library.checked(&old, &Look::Fine).unwrap();
        assert_eq!(library.next_to_check().unwrap(), None);
    }

    #[test]
    fn many_damaged_songs_at_once_all_stay() {
        let count = MOST_DAMAGED as usize + 1;
        let (folder, mut library) = songs("check-many", count);
        let path = |n: usize| folder.path().join(format!("{n:02}.mp3"));
        let start = 1_800_000_000;
        for day in 0..4 {
            for n in 0..count {
                let now = start + day * DAY;
                assert!(!library.checked_at(&path(n), &damaged("a"), now).unwrap());
            }
        }
        assert!((0..count).all(|n| path(n).exists()));
        // If one of them turns out to be fine, the others are few enough.
        let now = start + 4 * DAY;
        library.checked_at(&path(0), &Look::Fine, now).unwrap();
        assert!(library.checked_at(&path(1), &damaged("a"), now).unwrap());
        assert!(path(0).exists() && !path(1).exists());
    }

    #[test]
    fn a_liked_song_that_was_damaged_is_looked_for_on_the_site() {
        let (folder, mut library) = songs("check-liked", 2);
        let path = folder.path().join("01.mp3");
        let liked = Favorite {
            id: Some("7".into()),
            title: "S01".into(),
            artist: "Ann".into(),
            album: "First".into(),
            tap: Tap::Liked,
        };
        library.sync(vec![liked]).unwrap();
        assert_eq!(library.missing().unwrap(), None);
        let start = 1_800_000_000;
        library.checked_at(&path, &damaged("a"), start).unwrap();
        assert!(
            library
                .checked_at(&path, &damaged("a"), start + DAY)
                .unwrap()
        );
        let missing = library.missing().unwrap().unwrap();
        assert_eq!((missing.song.id.as_str(), missing.tries), ("7", 0));
        assert!(!missing.careful);

        // After trouble with the site, there is a day of rest, and then half the pace.
        library.save(&[Change::SlowSite]).unwrap();
        assert_eq!(library.missing().unwrap(), None);
        let earlier = |library: &Library| {
            let sql = "UPDATE settings SET value = value - ? WHERE name = ?";
            let change = params![REST, SLOW_SITE];
            assert_eq!(library.database.execute(sql, change).unwrap(), 1);
        };
        earlier(&library);
        for _ in 0..CAREFUL_SONGS {
            assert!(library.missing().unwrap().unwrap().careful);
            let saved = Change::LookedFor("7".into(), Outcome::Saved);
            library.save(&[saved]).unwrap();
        }
        assert!(!library.missing().unwrap().unwrap().careful);
        // It outlasts a restart.
        library.save(&[Change::SlowSite]).unwrap();
        drop(library);
        let library = open(&folder);
        assert_eq!(library.missing().unwrap(), None);
        earlier(&library);
        assert!(library.missing().unwrap().unwrap().careful);
    }

    #[test]
    fn songs_are_read_into_the_database() {
        let folder = Folder::new("library-read");
        folder.write("a.mp3", &Mp3::new().tags("One", "Ann", "First").build());
        folder.write("Two by Bob.MP3", &Mp3::new().build());
        folder.write("damaged by Cid.mp3", &[7; 5000]);
        folder.write("notes.txt", b"not a song");
        folder.write("._a.mp3", b"left by a Mac");

        let mut library = open(&folder);
        let found = library.refresh().unwrap();
        assert_eq!((found.songs, found.new_or_changed), (3, 3));
        assert_eq!(library.songs().unwrap().len(), 3);
        assert_eq!(library.read_details().unwrap(), 3);
        assert_eq!(library.read_details().unwrap(), 0);
        assert_eq!(
            rows(&library),
            [
                row("Two by Bob.MP3", "Two", "Bob", ""),
                row("a.mp3", "One", "Ann", "First"),
                row("damaged by Cid.mp3", "damaged", "Cid", ""),
            ]
        );
    }

    #[test]
    fn only_changes_are_read_again() {
        let folder = Folder::new("library-changes");
        for name in ["a.mp3", "b.mp3", "c.mp3"] {
            folder.write(name, &Mp3::new().tags(name, "Ann", "").build());
        }
        let mut library = open(&folder);
        library.refresh().unwrap();
        library.read_details().unwrap();
        drop(library);

        let mut library = open(&folder);
        assert_eq!(library.refresh().unwrap().new_or_changed, 0);

        folder.write("a.mp3", &Mp3::new().tags("Longer title", "Ann", "").build());
        fs::remove_file(folder.path().join("b.mp3")).unwrap();
        let found = library.refresh().unwrap();
        assert_eq!((found.songs, found.new_or_changed), (2, 1));
        assert_eq!(library.read_details().unwrap(), 1);
        assert_eq!(rows(&library)[0].1, "Longer title");
        assert_eq!(library.songs().unwrap().len(), 2);

        // A song that comes back is the same song as before.
        let id = |library: &Library| -> i64 {
            let sql = "SELECT id FROM songs WHERE file = 'b.mp3'";
            library
                .database
                .query_row(sql, [], |row| row.get(0))
                .unwrap()
        };
        let before = id(&library);
        folder.write("b.mp3", &Mp3::new().tags("Back", "Ann", "").build());
        library.refresh().unwrap();
        assert_eq!(library.songs().unwrap().len(), 3);
        assert_eq!(id(&library), before);
    }

    #[test]
    fn an_unreachable_folder_does_not_empty_the_library() {
        let folder = Folder::new("library-unreachable");
        folder.write("a.mp3", &Mp3::new().build());
        let mut library = open(&folder);
        library.refresh().unwrap();
        library.folder = folder.path().join("nowhere");
        assert!(library.refresh().is_err());
        assert_eq!(library.songs().unwrap().len(), 1);
    }

    fn like(library: &mut Library, name: &str) -> rusqlite::Result<()> {
        library.save(&[Change::Tap(name.into(), Some(Tap::Liked))])
    }

    fn taps(library: &Library) -> Vec<Option<Tap>> {
        let songs = library.songs().unwrap();
        songs.iter().map(|song| song.tap).collect()
    }

    /// What version 0.3.0 did with its database, statement by statement.
    fn run_old_version(database: &mut Connection) {
        database
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS songs (
                    id INTEGER PRIMARY KEY, file TEXT NOT NULL UNIQUE, size INTEGER NOT NULL,
                    modified INTEGER NOT NULL, title TEXT, artist TEXT, album TEXT,
                    missing INTEGER NOT NULL DEFAULT 0);",
            )
            .unwrap();
        let change = database.transaction().unwrap();
        for sql in [
            "UPDATE songs SET missing = 1 WHERE file = 'gone.mp3'",
            "INSERT INTO songs (file, size, modified) VALUES ('a.mp3', 1, 2)
             ON CONFLICT (file) DO UPDATE SET size = 1, modified = 2, title = NULL,
                 artist = NULL, album = NULL
             WHERE size != 1 OR modified != 2",
            "UPDATE songs SET missing = 0 WHERE file = 'a.mp3' AND missing",
            "UPDATE songs SET title = 'One', artist = 'Ann', album = '' WHERE file = 'a.mp3'",
        ] {
            change.execute(sql, []).unwrap();
        }
        change.commit().unwrap();
        for sql in [
            "SELECT file FROM songs WHERE NOT missing ORDER BY file",
            "SELECT file FROM songs WHERE title IS NULL AND NOT missing LIMIT 50",
        ] {
            database.query_row(sql, [], |_| Ok(())).optional().unwrap();
        }
    }

    #[test]
    fn the_database_can_go_from_the_old_version_to_this_one_and_back() {
        let folder = Folder::new("library-old");
        folder.write("a.mp3", &Mp3::new().tags("One", "Ann", "").build());
        let file = folder.path().join("library.db");
        run_old_version(&mut Connection::open(&file).unwrap());
        Connection::open(&file)
            .unwrap()
            .execute("UPDATE songs SET id = 70", [])
            .unwrap();

        let mut library = open(&folder);
        library.refresh().unwrap();
        library.read_details().unwrap();
        like(&mut library, "a.mp3").unwrap();
        drop(library);

        run_old_version(&mut Connection::open(&file).unwrap());

        let mut library = open(&folder);
        library.refresh().unwrap();
        library.read_details().unwrap();
        assert_eq!(rows(&library), [row("a.mp3", "One", "Ann", "")]);
        assert_eq!(taps(&library), [Some(Tap::Liked)]);
        let id: i64 = library
            .database
            .query_row("SELECT id FROM songs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(id, 70);
    }

    /// What version 0.4.0 did, on top of that. Says which taps and settings it found, and then
    /// saves these.
    fn run_0_4_0(
        database: &mut Connection,
        taps: [(&str, &str); 2],
        settings: [(&str, &str); 4],
    ) -> (Vec<Option<String>>, Vec<Option<String>>) {
        run_old_version(database);
        database
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS taps (
                    file TEXT PRIMARY KEY, choice TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS settings (
                    name TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
        let sql = "SELECT file, title, artist, choice FROM songs LEFT JOIN taps USING (file)
                   WHERE NOT missing";
        let found_taps = database
            .prepare(sql)
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let found_settings = settings.map(|(name, _)| {
            let sql = "SELECT value FROM settings WHERE name = ?";
            database
                .query_row(sql, [name], |row| row.get(0))
                .optional()
                .unwrap()
        });
        let change = database.transaction().unwrap();
        for (file, choice) in taps {
            if choice.is_empty() {
                let sql = "DELETE FROM taps WHERE file = ?";
                change.execute(sql, [file]).unwrap();
            } else {
                let sql = "INSERT OR REPLACE INTO taps (file, choice) VALUES (?, ?)";
                change.execute(sql, [file, choice]).unwrap();
            }
        }
        for (name, value) in settings {
            let sql = "INSERT OR REPLACE INTO settings (name, value) VALUES (?, ?)";
            change.execute(sql, [name, value]).unwrap();
        }
        change.commit().unwrap();
        (found_taps, found_settings.into())
    }

    #[test]
    fn choices_survive_going_back_to_0_4_0_and_forward_again() {
        let folder = Folder::new("library-0-4-0");
        folder.write("a.mp3", &Mp3::new().tags("One", "Ann", "").build());
        let file = folder.path().join("library.db");
        let first = [
            ("list", "liked"),
            ("shuffle", "off"),
            ("volume wired", "0.25"),
            ("volume bluetooth", "0.4"),
        ];
        let taps_then = [("a.mp3", "liked"), ("b.mp3", "")];
        run_0_4_0(&mut Connection::open(&file).unwrap(), taps_then, first);

        let old = Settings {
            list: List::Liked,
            shuffle: false,
            volume: Levels {
                wired: Some(0.25),
                bluetooth: Some(0.4),
            },
            sound: Saved::default(),
            offline_only: false,
        };
        let song = Wanted {
            id: "7".into(),
            title: "Somewhere".into(),
            artist: "Else".into(),
        };
        let mut library = open(&folder);
        library.refresh().unwrap();
        assert_eq!(library.settings(), old);
        assert_eq!(taps(&library), [Some(Tap::Liked)]);
        library
            .save(&[
                Change::Output(Kind::Wired),
                Change::Speaker("AA:BB".into()),
                Change::Bluetooth(false),
                Change::OfflineOnly(true),
                Change::Account("ann".into()),
                Change::SiteSong("7".into(), "a.mp3".into()),
                Change::Told(song.clone(), Tap::Liked),
            ])
            .unwrap();
        drop(library);

        // Going back, everything is still there. Then somebody changes all of it.
        let second = [
            ("list", "all"),
            ("shuffle", "on"),
            ("volume wired", "0.5"),
            ("volume bluetooth", "0.75"),
        ];
        let taps_now = [("a.mp3", "disliked"), ("b.mp3", "")];
        let mut database = Connection::open(&file).unwrap();
        let (found_taps, found_settings) = run_0_4_0(&mut database, taps_now, second);
        drop(database);
        assert_eq!(found_taps, [Some("liked".into())]);
        assert_eq!(found_settings, first.map(|(_, value)| Some(value.into())));

        let mut library = open(&folder);
        library.refresh().unwrap();
        library.read_details().unwrap();
        let new = Settings {
            list: List::All,
            shuffle: true,
            volume: Levels {
                wired: Some(0.5),
                bluetooth: Some(0.75),
            },
            sound: Saved {
                output: Some(Kind::Wired),
                speaker: Some("AA:BB".into()),
                bluetooth: Some(false),
                unreadable: false,
            },
            offline_only: true,
        };
        assert_eq!(library.settings(), new);
        assert_eq!(taps(&library), [Some(Tap::Disliked)]);
        // The site still has the like, so the dislike is news for it.
        let found = library.find(&[song]).unwrap();
        let expected = marks::Found {
            path: folder.path().join("a.mp3"),
            on_device: true,
            tap: Some(Tap::Disliked),
            own: true,
            unknown: false,
            has_file: true,
            can_wait: false,
        };
        assert_eq!(found, [expected]);
        assert_eq!(rows(&library), [row("a.mp3", "One", "Ann", "")]);
    }

    #[test]
    fn settings_that_cannot_be_read_are_not_taken_for_missing_ones() {
        let folder = Folder::new("library-unreadable");
        let file = folder.path().join("library.db");
        // Not even a file.
        fs::create_dir(&file).unwrap();
        let mut library = open(&folder);
        assert!(!library.on_disk());
        assert!(library.settings().sound.unreadable);
        fs::remove_dir(&file).unwrap();
        library.reopen().unwrap();
        assert_eq!(library.settings().sound, Saved::default());
        library.save(&[Change::Output(Kind::Wired)]).unwrap();
        drop(library);

        // Something in the way of repairing it, but the settings are fine.
        damage(&folder, "songs");
        fs::create_dir(folder.path().join("library.db.new")).unwrap();
        let library = open(&folder);
        assert!(!library.on_disk());
        assert!(!library.settings().sound.unreadable);
        assert_eq!(library.settings().sound.output, Some(Kind::Wired));
        drop(library);
        // Now they aren't.
        damage(&folder, "settings");
        let library = open(&folder);
        assert!(library.settings().sound.unreadable);
    }

    #[test]
    fn a_tap_replaces_the_one_before_and_survives_changes_to_the_file() {
        let folder = Folder::new("library-taps");
        folder.write("a.mp3", &Mp3::new().build());
        let mut library = open(&folder);
        library.refresh().unwrap();
        for tap in [
            Some(Tap::Liked),
            None,
            Some(Tap::Neither),
            Some(Tap::Disliked),
        ] {
            library.save(&[Change::Tap("a.mp3".into(), tap)]).unwrap();
            assert_eq!(taps(&library), [tap]);
        }
        assert!(library.size().unwrap() > 0);
        fs::remove_file(folder.path().join("a.mp3")).unwrap();
        library.refresh().unwrap();
        // A song that isn't there takes no room, but the choice stays, and it can be changed.
        assert_eq!(taps(&library), [Some(Tap::Disliked)]);
        assert!(library.songs().unwrap()[0].gone);
        assert_eq!(library.size().unwrap(), 0);
        let data = Mp3::new().tags("Other", "Bob", "").build();
        folder.write("a.mp3", &data);
        library.refresh().unwrap();
        assert_eq!(taps(&library), [Some(Tap::Disliked)]);
        assert_eq!(library.size().unwrap(), data.len() as u64);
        assert!(!library.songs().unwrap()[0].gone);
        // Without a dislike, there is no reason to list it.
        library
            .save(&[Change::Tap("a.mp3".into(), Some(Tap::Neither))])
            .unwrap();
        fs::remove_file(folder.path().join("a.mp3")).unwrap();
        library.refresh().unwrap();
        assert_eq!(taps(&library), []);
    }

    /// The liked songs, the latest first.
    fn liked(library: &Library) -> Vec<(String, String)> {
        let mut songs = library.songs().unwrap();
        songs.retain(|song| song.tap == Some(Tap::Liked));
        songs.sort_by_key(|song| -song.turn);
        let songs = songs.into_iter();
        songs.map(|song| (song.title, song.artist)).collect()
    }

    #[test]
    fn it_is_known_which_songs_were_liked_last() {
        let folder = Folder::new("library-order");
        for name in ["a", "b", "c", "d"] {
            let data = Mp3::new().tags(name, "Ann", "").build();
            folder.write(&format!("{name} by File.mp3"), &data);
        }
        let mut library = open(&folder);
        library.refresh().unwrap();
        for name in ["c", "a", "d", "b", "a"] {
            like(&mut library, &format!("{name} by File.mp3")).unwrap();
        }
        let expected = |artist: &str| ["a", "b", "d", "c"].map(|name| (name.into(), artist.into()));
        // Before the files have been read, their names have to do.
        assert_eq!(liked(&library), expected("File"));
        library.read_details().unwrap();
        assert_eq!(liked(&library), expected("Ann"));
        drop(library);
        assert_eq!(liked(&open(&folder)), expected("Ann"));

        // Also after the database had to be replaced.
        damage(&folder, "songs");
        let mut library = open(&folder);
        library.refresh().unwrap();
        library.read_details().unwrap();
        assert_eq!(liked(&library), expected("Ann"));
    }

    #[test]
    fn version_0_6_0_and_this_one_can_take_turns() {
        let folder = Folder::new("library-0-6-0");
        for name in ["a.mp3", "b.mp3", "c.mp3"] {
            folder.write(name, &Mp3::new().tags(name, "Ann", "").build());
        }
        let mut library = open(&folder);
        library.refresh().unwrap();
        library.read_details().unwrap();
        for name in ["b.mp3", "c.mp3"] {
            like(&mut library, name).unwrap();
        }
        library.save(&[Change::Flush]).unwrap();
        drop(library);

        // What 0.6.0 reads and writes.
        let database = Connection::open(folder.path().join("library.db")).unwrap();
        let sql = "SELECT file, choice FROM songs LEFT JOIN taps USING (file) WHERE NOT missing
                   ORDER BY artist COLLATE NOCASE, title COLLATE NOCASE, file";
        let found: Vec<(String, Option<String>)> = database
            .prepare(sql)
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let liked_then = Some("liked".to_owned());
        let expected = [
            ("a.mp3".to_owned(), None),
            ("b.mp3".to_owned(), liked_then.clone()),
            ("c.mp3".to_owned(), liked_then),
        ];
        assert_eq!(found, expected);
        for file in ["a.mp3", "b.mp3"] {
            let sql = "INSERT OR REPLACE INTO taps (file, choice) VALUES (?, 'liked')";
            database.execute(sql, [file]).unwrap();
        }
        drop(database);

        let library = open(&folder);
        let titles: Vec<_> = liked(&library).into_iter().map(|song| song.0).collect();
        assert_eq!(titles, ["b.mp3", "a.mp3", "c.mp3"]);
    }

    #[test]
    fn a_damaged_database_is_replaced_and_the_choices_are_rescued() {
        let folder = Folder::new("library-damaged");
        folder.write("a.mp3", &Mp3::new().build());
        folder.write("library.db", &[b'x'; 9000]);
        let mut library = open(&folder);
        assert!(library.on_disk());
        assert_eq!(library.refresh().unwrap().new_or_changed, 1);
        like(&mut library, "a.mp3").unwrap();
        library.save(&[Change::Shuffle(false)]).unwrap();
        drop(library);
        // Something else in the file is damaged.
        let data = damage(&folder, "songs");

        let mut library = open(&folder);
        assert!(library.on_disk());
        assert_eq!(library.refresh().unwrap().new_or_changed, 1);
        assert_eq!(taps(&library), [Some(Tap::Liked)]);
        assert!(!library.settings().shuffle);
        let damaged = fs::read(folder.path().join("library.db.damaged")).unwrap();
        assert_eq!(damaged, data);
    }

    /// Fills the page where a table begins, or its first leaf if it has several pages, with
    /// nonsense. The page size is 4096.
    fn damage(folder: &Folder, table: &str) -> Vec<u8> {
        let file = folder.path().join("library.db");
        let sql = "SELECT rootpage FROM sqlite_schema WHERE name = ?";
        let root: isize = Connection::open(&file)
            .unwrap()
            .query_row(sql, [table], |row| row.get(0))
            .unwrap();
        let mut data = fs::read(&file).unwrap();
        let mut page = (root as usize - 1) * 4096;
        // Pages of these kinds only lead to others.
        if [2, 5].contains(&data[page]) {
            let cell = page + usize::from(u16::from_be_bytes([data[page + 12], data[page + 13]]));
            let leaf = u32::from_be_bytes(data[cell..cell + 4].try_into().unwrap());
            page = (leaf as usize - 1) * 4096;
        }
        data[page..page + 4096].fill(0x55);
        folder.write("library.db", &data);
        data
    }

    fn tap_count(library: &Library) -> i64 {
        library
            .database
            .query_row("SELECT count(*) FROM taps", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn one_damaged_page_does_not_cost_the_other_choices() {
        // The second is the index on the names.
        for part in ["taps", "sqlite_autoindex_taps_1"] {
            let folder = Folder::new("library-page");
            let mut library = open(&folder);
            let taps: Vec<Change> = (0..1000)
                .map(|n| {
                    Change::Tap(
                        format!("A long title {n:05} by Ann.mp3").into(),
                        Some(Tap::Liked),
                    )
                })
                .collect();
            library.save(&taps).unwrap();
            library
                .save(&[Change::Shuffle(false), Change::Volume(Kind::Wired, 0.2)])
                .unwrap();
            drop(library);
            damage(&folder, part);
            let library = open(&folder);
            assert!(library.on_disk());
            let count = tap_count(&library);
            assert!((850..=1000).contains(&count), "{count} taps");
            assert!(!library.settings().shuffle);
            assert_eq!(library.settings().volume.wired, Some(0.2));
        }
    }

    #[test]
    fn a_new_database_that_cannot_be_written_does_not_replace_the_damaged_one() {
        let folder = Folder::new("library-full");
        folder.write("a.mp3", &Mp3::new().build());
        let mut library = open(&folder);
        library.refresh().unwrap();
        like(&mut library, "a.mp3").unwrap();
        drop(library);
        let damaged = damage(&folder, "songs");
        let file = folder.path().join("library.db");
        // As on a full card: the new database can be opened, but not filled.
        let full = Connection::open_in_memory().unwrap();
        assert!(copy_choices(&read_only(&file).unwrap(), &full).is_err());
        // Nor can it be put in place.
        fs::create_dir(folder.path().join("library.db.new")).unwrap();
        let mut library = open(&folder);
        assert!(!library.on_disk());
        library.refresh().unwrap();
        assert_eq!(taps(&library), [Some(Tap::Liked)]);
        assert_eq!(fs::read(&file).unwrap(), damaged);
        fs::remove_dir(folder.path().join("library.db.new")).unwrap();
        library.reopen().unwrap();
        assert_eq!(tap_count(&library), 1);
    }

    #[test]
    fn a_power_cut_at_any_step_of_the_replacement_loses_nothing() {
        // What has already been moved when the power fails.
        for moved in 0..=3 {
            let folder = Folder::new("library-cut");
            folder.write("a.mp3", &Mp3::new().build());
            let mut library = open(&folder);
            library.refresh().unwrap();
            drop(library);
            // The tap is only in the log, and another part is damaged.
            damage(&folder, "songs");
            let file = folder.path().join("library.db");
            let other = Connection::open(&file).unwrap();
            other
                .execute("INSERT INTO taps VALUES ('a.mp3', 'liked')", [])
                .unwrap();
            let all = ["", "-wal", "-shm"].map(|suffix| fs::read(beside(&file, suffix)).unwrap());
            let new = connect(&beside(&file, ".ready")).unwrap();
            copy_choices(&other, &new).unwrap();
            new.close().unwrap();
            drop(other);
            for (n, (suffix, data)) in ["", "-wal", "-shm"].into_iter().zip(all).enumerate() {
                let _ = fs::remove_file(beside(&file, suffix));
                let place = if n < moved { ".damaged" } else { "" };
                fs::write(beside(&file, &format!("{place}{suffix}")), data).unwrap();
            }

            let mut library = open(&folder);
            library.refresh().unwrap();
            assert_eq!(taps(&library), [Some(Tap::Liked)], "{moved} moved");
            assert!(library.on_disk());
            assert!(beside(&file, ".damaged-wal").exists());
            assert!(!beside(&file, ".ready").exists());
        }
    }

    #[test]
    fn choices_come_back_after_an_old_version_replaced_the_database() {
        let folder = Folder::new("library-aside");
        folder.write("a.mp3", &Mp3::new().build());
        let mut library = open(&folder);
        library.refresh().unwrap();
        like(&mut library, "a.mp3").unwrap();
        drop(library);
        let file = folder.path().join("library.db");
        fs::rename(&file, beside(&file, ".damaged")).unwrap();
        run_old_version(&mut Connection::open(&file).unwrap());

        let mut library = open(&folder);
        library.refresh().unwrap();
        assert_eq!(taps(&library), [Some(Tap::Liked)]);
        // Only once. From now on the newer database is right.
        library.save(&[Change::Tap("a.mp3".into(), None)]).unwrap();
        drop(library);
        assert_eq!(taps(&open(&folder)), [None]);
    }

    #[test]
    fn songs_that_do_not_fit_on_the_disk_do_not_keep_choices_from_it() {
        let folder = Folder::new("library-new-songs");
        folder.write("a.mp3", &Mp3::new().build());
        let mut library = open(&folder);
        library.refresh().unwrap();
        library.read_details().unwrap();
        // As if the card were full as soon as the list of songs grows.
        let sql = "CREATE TRIGGER full BEFORE INSERT ON songs
                   BEGIN SELECT RAISE(ABORT, 'full'); END";
        library.database.execute_batch(sql).unwrap();
        folder.write("b.mp3", &Mp3::new().build());
        assert_eq!(library.refresh().unwrap().new_or_changed, 1);
        assert!(library.on_disk());
        assert_eq!(library.songs().unwrap().len(), 2);
        assert_eq!(library.read_details().unwrap(), 1);
        like(&mut library, "b.mp3").unwrap();
        assert_eq!(taps(&library), [None, Some(Tap::Liked)]);
        drop(library);
        assert_eq!(tap_count(&open(&folder)), 1);
    }

    #[test]
    fn a_passing_problem_does_not_replace_the_database() {
        let folder = Folder::new("library-busy");
        folder.write("a.mp3", &Mp3::new().build());
        let mut library = open(&folder);
        library.refresh().unwrap();
        like(&mut library, "a.mp3").unwrap();
        // The disk stops working, here because nothing may be written any more.
        library
            .database
            .pragma_update(None, "query_only", true)
            .unwrap();
        folder.write("b.mp3", &Mp3::new().build());
        library.refresh().unwrap();
        assert!(!library.on_disk());
        assert_eq!(taps(&library), [Some(Tap::Liked), None]);
        drop(library);

        // Something else is using the database for longer than anybody waits.
        let other = Connection::open(folder.path().join("library.db")).unwrap();
        other
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN IMMEDIATE;")
            .unwrap();
        let mut library = open(&folder);
        assert!(!library.on_disk());
        library.refresh().unwrap();
        assert_eq!(library.songs().unwrap().len(), 2);
        assert!(library.reopen().is_err());
        drop(other);
        library.reopen().unwrap();
        assert!(library.on_disk());
        library.refresh().unwrap();
        assert_eq!(taps(&library), [Some(Tap::Liked), None]);
        assert!(!folder.path().join("library.db.damaged").exists());
    }

    #[test]
    fn music_does_not_depend_on_the_database_file() {
        let folder = Folder::new("library-memory");
        folder.write("a.mp3", &Mp3::new().build());
        let nowhere = folder.path().join("no/such/folder/library.db");
        let mut library = Library::open(folder.path().to_owned(), nowhere).unwrap();
        library.refresh().unwrap();
        assert_eq!(library.songs().unwrap().len(), 1);
        assert!(!library.on_disk());
    }
}
