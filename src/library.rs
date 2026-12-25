//! Keeps track of the songs in the music folder.
//!
//! The database only describes the files. It never changes or deletes them, and if it is
//! lost it is built again.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use rusqlite::{Connection, ErrorCode, params};

use crate::song::{self, Details};

/// Songs whose details are saved together, to spare the SD card.
const BATCH: usize = 50;

/// Changes must keep older versions of the player working, because an update can be rolled
/// back after it has already opened the database. Add to it, don't rename or remove.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS songs (
        id INTEGER PRIMARY KEY,
        file TEXT NOT NULL UNIQUE,         -- name inside the music folder
        size INTEGER NOT NULL,
        modified INTEGER NOT NULL,
        title TEXT,                        -- NULL until the file has been read
        artist TEXT,
        album TEXT,
        missing INTEGER NOT NULL DEFAULT 0 -- 1 while the file isn't in the folder
    );";

pub struct Library {
    folder: PathBuf,
    database: Connection,
}

/// What a look at the music folder found.
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    pub songs: usize,
    pub new_or_changed: usize,
}

impl Library {
    /// Opens the database. Music must play even when that fails, so a damaged database is set
    /// aside and replaced, and without a usable disk the library is kept in memory.
    pub fn open(folder: PathBuf, database: &Path) -> rusqlite::Result<Self> {
        let connection = connect(database)
            .or_else(|error| {
                eprintln!("library: {error}");
                if matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
                ) {
                    set_aside(database);
                }
                connect(database)
            })
            .or_else(|error| {
                eprintln!("library: keeping it in memory, {error}");
                connect(Path::new(":memory:"))
            })?;
        Ok(Self {
            folder,
            database: connection,
        })
    }

    /// Brings the database up to date with the files in the music folder.
    pub fn refresh(&mut self) -> io::Result<Found> {
        // Read the whole folder first, so a failing disk can't make songs look deleted.
        let files = list_songs(&self.folder)?;
        self.store(&files)
            .or_else(|error| {
                // The card may be full, for example. The music doesn't need the database.
                eprintln!("library: keeping it in memory, {error}");
                self.database = connect(Path::new(":memory:"))?;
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

    /// Every song that can be played now.
    pub fn songs(&self) -> rusqlite::Result<Vec<PathBuf>> {
        self.database
            .prepare("SELECT file FROM songs WHERE NOT missing ORDER BY file")?
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|name| Ok(self.folder.join(name?)))
            .collect()
    }

    /// Reads the title, artist and album of a few songs that don't have them yet.
    /// Returns how many it did, so zero means the library is complete.
    pub fn read_details(&mut self) -> rusqlite::Result<usize> {
        let names: Vec<String> = self
            .database
            .prepare("SELECT file FROM songs WHERE title IS NULL AND NOT missing LIMIT ?")?
            .query_map([BATCH as i64], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let details: Vec<Details> = names
            .iter()
            .map(|name| {
                let path = self.folder.join(name);
                song::details(&path).unwrap_or_else(|error| {
                    println!("library: {name} can't be read: {error}");
                    song::details_from_name(&path)
                })
            })
            .collect();
        let change = self.database.transaction()?;
        for (name, details) in names.iter().zip(details) {
            change.execute(
                "UPDATE songs SET title = ?, artist = ?, album = ? WHERE file = ?",
                params![details.title, details.artist, details.album, name],
            )?;
        }
        change.commit()?;
        Ok(names.len())
    }
}

fn connect(path: &Path) -> rusqlite::Result<Connection> {
    let database = Connection::open(path)?;
    // With these two, a power cut can't damage the database or lose anything already saved.
    database.pragma_update(None, "journal_mode", "WAL")?;
    database.pragma_update(None, "synchronous", "FULL")?;
    database.execute_batch(SCHEMA)?;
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
    Ok(database)
}

/// Keeps a damaged database for later inspection and makes room for a new one.
fn set_aside(database: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut from = database.as_os_str().to_owned();
        from.push(suffix);
        let mut to = database.as_os_str().to_owned();
        to.push(format!(".damaged{suffix}"));
        if let Err(error) = fs::rename(&from, &to)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("library: could not set aside the damaged database: {error}");
        }
    }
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
            let modified = about
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map_or(0, |time| time.as_secs() as i64);
            files.insert(name, (about.len() as i64, modified));
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Folder, Mp3};

    fn open(folder: &Folder) -> Library {
        Library::open(folder.path().to_owned(), &folder.path().join("library.db")).unwrap()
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

    #[test]
    fn a_damaged_database_is_replaced() {
        let folder = Folder::new("library-damaged");
        folder.write("a.mp3", &Mp3::new().build());
        folder.write("library.db", &[b'x'; 9000]);
        let mut library = open(&folder);
        assert_eq!(library.refresh().unwrap().new_or_changed, 1);
        drop(library);
        assert_eq!(open(&folder).songs().unwrap().len(), 1);
        assert!(folder.path().join("library.db.damaged").exists());
    }

    #[test]
    fn music_does_not_depend_on_the_database_file() {
        let folder = Folder::new("library-memory");
        folder.write("a.mp3", &Mp3::new().build());
        let nowhere = folder.path().join("no/such/folder/library.db");
        let mut library = Library::open(folder.path().to_owned(), &nowhere).unwrap();
        library.refresh().unwrap();
        assert_eq!(library.songs().unwrap().len(), 1);

        // Nor on being able to write to it.
        let mut library = open(&folder);
        library
            .database
            .pragma_update(None, "query_only", true)
            .unwrap();
        library.refresh().unwrap();
        assert_eq!(library.songs().unwrap().len(), 1);
    }
}
