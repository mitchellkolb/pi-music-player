//! Listens to every song on this device, one by one, to find the damaged ones.
//!
//! It only looks. `library` decides what becomes of a song. All of this happens on a thread that
//! only gets the time that nobody else needs.

use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
    thread,
};

use sha2::{Digest, Sha256};

use crate::{library::Change, song::Song, stream};

#[derive(Clone, Debug, PartialEq)]
pub enum Look {
    Fine,
    /// The card didn't hand it over. That says nothing about the song.
    Unreadable,
    /// It can't be played, or most of it is missing. With a hash of what was read.
    Damaged(String),
}

/// Looks at every song that is sent there, and reports what it has seen.
pub fn start(save: Sender<Change>) -> Sender<PathBuf> {
    let (sender, songs) = mpsc::channel::<PathBuf>();
    thread::spawn(move || {
        be_modest();
        for path in songs {
            let look = look(&path);
            if save.send(Change::Checked(path, look)).is_err() {
                return;
            }
        }
    });
    sender
}

/// Everything else comes first, above all the sound.
fn be_modest() {
    // On Linux, 0 means only this thread. Elsewhere it would be the whole app.
    #[cfg(target_os = "linux")]
    // SAFETY: this only takes numbers.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) } != 0 {
        eprintln!("check: {}", io::Error::last_os_error());
    }
}

pub fn look(path: &Path) -> Look {
    let data = match read(path) {
        // No song is so large, so nobody knows what it is.
        Ok(data) if data.len() > stream::LARGEST => return Look::Fine,
        Ok(data) => data,
        Err(error) => {
            println!("check: a song can't be read: {}", error.kind());
            return Look::Unreadable;
        }
    };
    let hash = Sha256::digest(&data);
    // Everything is in memory now, so from here on the card can't be the reason.
    match Song::from_data(data).map(Song::listen) {
        Ok(heard) if heard.is_whole() => Look::Fine,
        _ => Look::Damaged(hash.iter().map(|byte| format!("{byte:02x}")).collect()),
    }
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // What is still in memory from the last time says nothing about the card.
        // SAFETY: the file is open, and nothing else is passed.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    }
    let mut data = Vec::with_capacity(length.min(stream::LARGEST as u64) as usize);
    let most = stream::LARGEST as u64 + 1;
    file.by_ref().take(most).read_to_end(&mut data)?;
    // It would look as if it were cut off.
    if (data.len() as u64) < length.min(most) {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Folder, TONE};

    /// Says how many pieces it has, as most songs do.
    pub fn promising(pieces: u32) -> Vec<u8> {
        // The first piece of the tone gives the kind of sound. Its content is a header.
        let mut head = TONE[..4].to_vec();
        head.resize(frame_length(TONE), 0);
        let side = if head[3] >> 6 == 3 { 17 } else { 32 };
        head[4 + side..][..4].copy_from_slice(b"Xing");
        head[8 + side..][..4].copy_from_slice(&1u32.to_be_bytes());
        head[12 + side..][..4].copy_from_slice(&pieces.to_be_bytes());
        head
    }

    fn frame_length(data: &[u8]) -> usize {
        let next = data[4..].windows(2).position(|pair| pair == &data[..2]);
        4 + next.unwrap()
    }

    #[test]
    fn only_songs_that_cannot_be_played_are_damaged() {
        let folder = Folder::new("check");
        let pieces = |sound: &[u8]| (sound.len() / frame_length(TONE)) as u32;
        let whole = TONE.repeat(20);
        let song = |sound: &[u8]| [promising(pieces(&whole)), sound.to_vec()].concat();
        let look = |data: &[u8]| {
            folder.write("song.mp3", data);
            look(&folder.path().join("song.mp3"))
        };
        assert_eq!(look(&song(&whole)), Look::Fine);
        // Without a promise nobody can say that something is missing.
        assert_eq!(look(TONE), Look::Fine);
        // A scratch is no reason to lose a song.
        let mut scratched = song(&whole);
        let middle = scratched.len() / 2;
        scratched[middle..middle + 3000].fill(0);
        assert_eq!(look(&scratched), Look::Fine);
        assert_eq!(look(&song(&whole[..whole.len() * 95 / 100])), Look::Fine);

        let mut holes = song(&whole);
        holes[middle..middle + whole.len() / 4].fill(0);
        let cut = song(&whole[..whole.len() / 2]);
        for bad in [&cut[..], &holes, b"", b"<html>Not found</html>", &[0; 9000]] {
            assert!(matches!(look(bad), Look::Damaged(_)), "{} bytes", bad.len());
        }
        // The same content has the same hash, and anything else another one.
        assert_eq!(look(&cut), look(&cut));
        assert_ne!(look(&cut), look(&holes));
        assert_eq!(
            super::look(&folder.path().join("none.mp3")),
            Look::Unreadable
        );
        assert_eq!(super::look(folder.path()), Look::Unreadable);
    }
}
