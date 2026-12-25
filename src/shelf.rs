//! Puts songs that were played online into the music folder.
//!
//! A new song gets its final name only when it is complete, decodes and is safely on the card.
//! Nothing that already has a name is ever written to.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    song::{Details, ID_OWNER, Song},
    stream::{self, Stream},
};

/// Unfinished files. Only the ones that look exactly like this are ever removed.
const BEGINNING: &str = ".pi-music-player-";
const ENDING: &str = ".part";
/// Names can have 255 bytes on every common disk.
const LONGEST_NAME: usize = 180;
/// A few pieces at the beginning can depend on something that was cut off before.
const MOST_DAMAGED: usize = 2;

/// Everything about a song that is to be saved.
pub struct New<'a> {
    pub id: &'a str,
    pub details: &'a Details,
    /// How long it should be, or 0 if nobody knows.
    pub seconds: f64,
    pub artwork: Option<&'a [u8]>,
    pub stream: &'a Arc<Stream>,
}

/// The name for a song of the music site. It has the id in it, so that two songs with the same
/// title don't get the same name.
pub fn file_name(id: &str, title: &str, artist: &str) -> String {
    let clean = |text: &str| -> String {
        let allowed = |c: char| !c.is_control() && !r#"/\:*?"<>|"#.contains(c);
        let text = text.chars().map(|c| if allowed(c) { c } else { ' ' });
        let text: String = text.collect();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let id = id.chars().map(|c| if allowed(c) { c } else { '_' });
    let id: String = id.take(60).collect();
    let mut name = match clean(artist) {
        artist if artist.is_empty() => clean(title),
        artist => format!("{} by {artist}", clean(title)),
    };
    name.truncate(name.floor_char_boundary(LONGEST_NAME));
    // A point at the beginning would hide the file.
    let name = name.trim_start_matches(['.', ' ']).trim_end();
    format!("{name} ({id}).mp3").trim_start().to_owned()
}

/// Removes what a power cut has left behind.
pub fn clean_up(folder: &Path) {
    let Ok(files) = fs::read_dir(folder) else {
        return;
    };
    for file in files.flatten() {
        let name = file.file_name();
        let name = name.to_string_lossy();
        let ours = name.starts_with(BEGINNING) && name.ends_with(ENDING);
        if ours && file.file_type().is_ok_and(|kind| kind.is_file()) {
            match fs::remove_file(file.path()) {
                Ok(()) => println!("songs: an unfinished one is removed"),
                Err(error) => eprintln!("songs: {error}"),
            }
        }
    }
}

/// Saves a song under this path, which must not exist yet.
pub fn save(song: &New, path: &Path) -> io::Result<()> {
    check(song)?;
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // Only one is saved at a time.
    let unfinished = folder.join(format!("{BEGINNING}{}{ENDING}", std::process::id()));
    let result = write(song, &unfinished).and_then(|()| name(&unfinished, path));
    // It is still there after a failure, and beside the new name after a success.
    let removed = fs::remove_file(&unfinished);
    result?;
    removed.or_else(|error| match error.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    })?;
    File::open(folder)?.sync_all()
}

/// Whether all of it is there and can be played.
fn check(song: &New) -> io::Result<()> {
    let bad = |what| Err(io::Error::new(io::ErrorKind::InvalidData, what));
    if !song.stream.is_whole() {
        return bad("it isn't complete");
    }
    let (mut decoded, _) = Song::from_stream(song.stream)?;
    let mut samples = 0;
    while let Some(piece) = decoded.read() {
        samples += piece.len();
    }
    // Always two channels, see `song`.
    let seconds = samples as f64 / 2.0 / f64::from(decoded.rate);
    if decoded.damaged > MOST_DAMAGED {
        return bad("it is damaged");
    }
    if samples == 0 || seconds < 0.95 * song.seconds - 2.0 {
        return bad("it is too short");
    }
    if song.seconds > 0.0 && seconds > 1.05 * song.seconds + 5.0 {
        return bad("it is too long, so it is something else");
    }
    if song.seconds <= 0.0 && !song.stream.has_length() {
        return bad("nobody knows how long it should be");
    }
    Ok(())
}

fn write(song: &New, path: &Path) -> io::Result<()> {
    let _ = fs::remove_file(path);
    // The picture that came with it, unless the site has one.
    let own = match song.artwork {
        Some(_) => None,
        None => Song::from_stream(song.stream)?.0.artwork.take(),
    };
    let tag = tag(song.id, song.details, song.artwork.or(own.as_deref()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(&tag)?;
    song.stream
        .with(|data| file.write_all(&data[stream::tag_length(data).min(data.len())..]))?;
    file.sync_all()
}

/// Gives a finished file its name, without ever replacing another one.
fn name(unfinished: &Path, path: &Path) -> io::Result<()> {
    match fs::hard_link(unfinished, path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error),
        // Some cards can't do this. Nobody else writes here, so looking first is enough.
        Err(_) if fs::symlink_metadata(path).is_err() => fs::rename(unfinished, path),
        result => result,
    }
}

/// An ID3v2.4 tag.
fn tag(id: &str, details: &Details, artwork: Option<&[u8]>) -> Vec<u8> {
    let mut frames = Vec::new();
    let mut frame = |name: &[u8; 4], parts: &[&[u8]]| {
        let length = parts.iter().map(|part| part.len()).sum();
        frames.extend(name);
        frames.extend(size(length));
        frames.extend([0, 0]);
        parts.iter().for_each(|part| frames.extend(*part));
    };
    for (name, text) in [
        (b"TIT2", &details.title),
        (b"TPE1", &details.artist),
        (b"TALB", &details.album),
    ] {
        if !text.is_empty() {
            // 3 means UTF-8.
            frame(name, &[&[3], text.as_bytes()]);
        }
    }
    frame(b"UFID", &[ID_OWNER.as_bytes(), &[0], id.as_bytes()]);
    if let Some(picture) = artwork {
        let kind: &[u8] = match picture.starts_with(b"\x89PNG") {
            true => b"image/png",
            false => b"image/jpeg",
        };
        // Text encoding, picture type "front cover", then an empty description.
        frame(b"APIC", &[&[0], kind, &[0, 3, 0], picture]);
    }
    [b"ID3\x04\0\0".as_slice(), &size(frames.len()), &frames].concat()
}

/// ID3 stores sizes with seven bits in each byte.
fn size(length: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| (length >> shift & 0x7f) as u8)
}

/// Where a song may be saved. `None` if the path leads out of the folder.
pub fn inside(folder: &Path, path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let good = path.parent() == Some(folder) && !name.starts_with('.') && name.ends_with(".mp3");
    good.then(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        process::{Command, Stdio},
        thread,
        time::Duration,
    };

    use super::*;
    use crate::{
        stream::End,
        testing::{Folder, JPEG, Mp3},
    };

    const CHILD: &str = "PI_MUSIC_TEST_SAVING";

    fn stream(data: &[u8], end: End) -> Arc<Stream> {
        let stream = Arc::new(Stream::default());
        stream.push(data);
        stream.finish(end);
        stream
    }

    fn details() -> Details {
        Details {
            title: "Snow — 雪".into(),
            artist: "Zoë".into(),
            album: "Winter".into(),
        }
    }

    fn new<'a>(stream: &'a Arc<Stream>, details: &'a Details) -> New<'a> {
        New {
            id: "a-1",
            details,
            seconds: 1.0,
            artwork: None,
            stream,
        }
    }

    fn files(folder: &Folder) -> Vec<String> {
        let files = fs::read_dir(folder.path()).unwrap();
        files
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_saved_song_has_its_details_and_is_recognized_again() {
        let folder = Folder::new("shelf-save");
        let details = details();
        let old = Mp3::new().tags("Old", "Old", "Old").artwork(JPEG).build();
        let whole = stream(&old, End::Whole);
        for (name, artwork) in [
            ("a.mp3", None),
            ("b.mp3", Some(b"\x89PNG picture".as_slice())),
        ] {
            let path = folder.path().join(name);
            save(
                &New {
                    artwork,
                    ..new(&whole, &details)
                },
                &path,
            )
            .unwrap();
            let song = Song::open(&path).unwrap();
            assert_eq!(song.details, details);
            assert_eq!(song.id.as_deref(), Some("a-1"));
            assert_eq!(song.artwork.as_deref(), artwork.or(Some(JPEG)));
        }
        assert_eq!(files(&folder).len(), 2);
    }

    #[test]
    fn nothing_that_exists_is_replaced_and_nothing_bad_is_saved() {
        let folder = Folder::new("shelf-refuse");
        let details = details();
        let good = Mp3::new().build();
        folder.write("mine.mp3", b"mine");
        let whole = stream(&good, End::Whole);
        let path = folder.path().join("mine.mp3");
        assert!(save(&new(&whole, &details), &path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"mine");

        let long = [&good[..]; 20].concat();
        let mut damaged = long.clone();
        let middle = damaged.len() / 4..damaged.len() / 2;
        damaged[middle].fill(0x55);
        let path = folder.path().join("new.mp3");
        for (data, end, seconds) in [
            (&good[..], End::Broken, 1.0),
            (&good[..], End::Whole, 60.0),
            (&damaged[..], End::Whole, 20.0),
            // Another song than the one that was asked for.
            (&long[..], End::Whole, 10.0),
            // The connection may have been cut, and nobody would know.
            (&long[..], End::Whole, 0.0),
            (b"<html>Sorry</html>", End::Whole, 0.0),
            (b"", End::Whole, 0.0),
        ] {
            let stream = stream(data, end);
            let song = New {
                seconds,
                ..new(&stream, &details)
            };
            assert!(save(&song, &path).is_err(), "{seconds}");
        }
        assert_eq!(files(&folder), ["mine.mp3"]);
        // One of the two is enough.
        let known = Arc::new(Stream::default());
        known.expect(long.len());
        known.push(&long);
        known.finish(End::Whole);
        for (stream, seconds) in [(&known, 0.0), (&stream(&long, End::Whole), 20.0)] {
            let song = New {
                seconds,
                ..new(stream, &details)
            };
            save(&song, &path).unwrap();
            fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn names_from_the_site_stay_in_the_folder() {
        let folder = Path::new("/songs");
        for (id, title, artist) in [
            ("1", "../../etc/passwd", "/root"),
            ("../../x", "..", ".."),
            ("1", "", ""),
            ("1", "a\0b\n\u{202e}c", "|"),
            (&"9".repeat(500), &"é".repeat(500), &"雪".repeat(500)),
            ("1", ".pi-music-player-", "x.part"),
        ] {
            let name = file_name(id, title, artist);
            assert!(name.len() <= 255, "{name}");
            assert_eq!(
                inside(folder, &folder.join(&name)),
                Some(folder.join(&name))
            );
        }
        assert_eq!(
            file_name("12", "Rain / Sea", "Ann"),
            "Rain Sea by Ann (12).mp3"
        );
        for path in [
            "/songs/../x.mp3",
            "/songs/a/b.mp3",
            "/songs/.x.mp3",
            "/songs/x.db",
        ] {
            assert_eq!(inside(folder, Path::new(path)), None);
        }
    }

    /// Not a test: the program that the next test kills in the middle of its work.
    #[test]
    fn child_that_saves_without_end() {
        let Some(folder) = env::var_os(CHILD) else {
            return;
        };
        let details = details();
        let data = Mp3::new().artwork(&[7; 4_000_000]).build();
        let whole = stream(&data, End::Whole);
        for n in 0..u32::MAX {
            let path = Path::new(&folder).join(format!("{n}.mp3"));
            save(&new(&whole, &details), &path).unwrap();
        }
    }

    #[test]
    fn a_kill_in_the_middle_of_saving_leaves_no_broken_song() {
        let folder = Folder::new("shelf-killed");
        folder.write(".other.part", b"not ours");
        for wait in [150, 230, 310, 390] {
            let mut child = Command::new(env::current_exe().unwrap())
                .args(["--exact", "shelf::tests::child_that_saves_without_end"])
                .env(CHILD, folder.path())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            thread::sleep(Duration::from_millis(wait));
            child.kill().unwrap();
            child.wait().unwrap();
            clean_up(folder.path());
            for name in files(&folder) {
                if name != ".other.part" {
                    let path = folder.path().join(&name);
                    let song = Song::open(&path).unwrap();
                    assert_eq!(song.id.as_deref(), Some("a-1"));
                    assert!(name.ends_with(".mp3"));
                    fs::remove_file(path).unwrap();
                }
            }
            assert_eq!(files(&folder), [".other.part"]);
        }
    }
}
