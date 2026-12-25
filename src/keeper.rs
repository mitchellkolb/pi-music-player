//! Looks after the library on a thread of its own, so that neither the screen nor the music
//! ever waits for the SD card.

use std::{
    mem,
    path::PathBuf,
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use crate::{
    library::{Change, Library, Settings},
    playlist::Entry,
};

const RETRY: Duration = Duration::from_secs(15);
/// A disk that keeps failing is tried less and less often.
const LONGEST_RETRY: Duration = Duration::from_secs(4 * 60);

pub enum News {
    Settings(Settings),
    Songs(Vec<Entry>),
    /// How much room they take, in bytes.
    Size(u64),
    /// Whether everything that was chosen is on the disk.
    Saved(bool),
    /// `Change::Flush` has been dealt with, as well as everything before it.
    Flushed,
}

/// Finds the songs, reports them, and then saves every change that comes in.
pub fn run(
    folder: PathBuf,
    file: PathBuf,
    changes: &Receiver<Change>,
    mut report: impl FnMut(News),
) -> rusqlite::Result<()> {
    let mut library = Library::open(folder, file)?;
    report(News::Settings(library.settings()));
    let mut found = find_songs(&mut library, &mut report);
    // The music is already playing. Reading every file takes a while the first time.
    let mut reading = found.then(|| (Instant::now(), 0));
    let mut unsaved = Vec::new();
    let mut retry = RETRY;
    let mut retry_at = None;
    // Somebody waits for the next attempt.
    let mut flush = false;
    loop {
        let trouble = !library.on_disk() || !unsaved.is_empty();
        if trouble || !found {
            retry_at.get_or_insert_with(|| Instant::now() + retry);
        } else {
            retry = RETRY;
            retry_at = None;
        }
        let wait = match (&reading, retry_at) {
            (Some(_), _) => Duration::ZERO,
            (None, Some(at)) => at.saturating_duration_since(Instant::now()),
            (None, None) => Duration::MAX,
        };
        match changes.recv_timeout(wait) {
            Ok(Change::Flush) if trouble => {
                retry_at = Some(Instant::now());
                flush = true;
            }
            Ok(Change::Flush) => report(News::Flushed),
            Ok(change) => {
                // Earlier ones that failed come first, so that the newest always wins.
                unsaved.push(change);
                save(&mut library, &mut unsaved, &mut report);
                // There may be no other attempt that could answer.
                if unsaved.is_empty() && mem::take(&mut flush) {
                    report(News::Flushed);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {
                if retry_at.is_some_and(|at| at <= Instant::now()) {
                    retry_at = None;
                    if trouble {
                        retry = (retry * 2).min(LONGEST_RETRY);
                    }
                    let mut look = !found;
                    let was_on_disk = library.on_disk();
                    if !was_on_disk {
                        if let Err(error) = library.reopen() {
                            eprintln!("library: still not on the disk: {error}");
                            if mem::take(&mut flush) {
                                report(News::Flushed);
                            }
                            continue;
                        }
                        println!("library: on the disk again");
                        look = true;
                    }
                    if !unsaved.is_empty() {
                        save(&mut library, &mut unsaved, &mut report);
                    }
                    if mem::take(&mut flush) {
                        report(News::Flushed);
                    }
                    if look {
                        found = find_songs(&mut library, &mut report) || found;
                        reading = found.then(|| (Instant::now(), 0));
                    }
                    if !was_on_disk {
                        // After the songs, because the chosen list needs their likes.
                        report(News::Settings(library.settings()));
                    }
                } else if let Some((started, total)) = reading {
                    reading = match library.read_details() {
                        Ok(0) => {
                            if total > 0 {
                                let seconds = started.elapsed().as_secs();
                                println!("library: details of {total} songs read in {seconds} s");
                                // Now they can be put in order.
                                report_songs(&library, &mut report);
                            }
                            None
                        }
                        Ok(count) => Some((started, total + count)),
                        Err(error) => {
                            eprintln!("library: {error}");
                            None
                        }
                    };
                }
            }
        }
    }
}

fn save(library: &mut Library, unsaved: &mut Vec<Change>, report: &mut impl FnMut(News)) {
    let saved = match library.save(unsaved) {
        // What is in memory still counts as not saved.
        Ok(()) => library.on_disk(),
        Err(error) => {
            eprintln!("library: a choice can't be saved: {error}");
            false
        }
    };
    if saved {
        unsaved.clear();
    }
    report(News::Saved(unsaved.is_empty()));
}

/// Looks into the music folder. Returns whether there is anything to play.
fn find_songs(library: &mut Library, report: &mut impl FnMut(News)) -> bool {
    match library.refresh() {
        Ok(found) => {
            println!(
                "library: {} songs, {} new or changed",
                found.songs, found.new_or_changed
            );
            report_songs(library, report)
        }
        Err(error) => {
            eprintln!("library: the music folder can't be read: {error}");
            report(News::Songs(Vec::new()));
            false
        }
    }
}

fn report_songs(library: &Library, report: &mut impl FnMut(News)) -> bool {
    let songs = library.songs().unwrap_or_else(|error| {
        eprintln!("library: {error}");
        Vec::new()
    });
    let found = !songs.is_empty();
    report(News::Songs(songs));
    match library.size() {
        Ok(size) => report(News::Size(size)),
        Err(error) => eprintln!("library: {error}"),
    }
    found
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        io::{BufRead, BufReader},
        path::Path,
        process::{Command, Stdio},
        sync::mpsc::{self, Sender},
        thread,
    };

    use rusqlite::Connection;

    use super::*;
    use crate::{
        chooser::Saved,
        playlist::{List, Tap},
        testing::{Folder, Mp3},
        volume::{Kind, Levels},
    };

    const CHILD: &str = "PI_MUSIC_TEST_CHILD";

    fn start(folder: &Path) -> (Sender<Change>, Receiver<News>) {
        let (save, changes) = mpsc::channel();
        let (report, news) = mpsc::channel();
        let (folder, file) = (folder.to_owned(), folder.join("library.db"));
        thread::spawn(move || {
            run(folder, file, &changes, |news| {
                let _ = report.send(news);
            })
        });
        (save, news)
    }

    fn wait_for<T>(news: &Receiver<News>, wanted: impl Fn(News) -> Option<T>) -> T {
        loop {
            let news = news.recv_timeout(Duration::from_secs(30)).unwrap();
            if let Some(found) = wanted(news) {
                return found;
            }
        }
    }

    fn songs(news: News) -> Option<Vec<Entry>> {
        match news {
            News::Songs(songs) if !songs.is_empty() => Some(songs),
            _ => None,
        }
    }

    /// Not a test: the program that the next test kills. It never stops by itself.
    #[test]
    fn child_that_gets_killed() {
        let Some(folder) = env::var_os(CHILD) else {
            return;
        };
        let (save, news) = start(folder.as_ref());
        for song in wait_for(&news, songs) {
            save.send(Change::Tap(song.path.clone(), Some(Tap::Liked)))
                .unwrap();
            save.send(Change::Tap(song.path, Some(Tap::Disliked)))
                .unwrap();
        }
        save.send(Change::List(List::Liked)).unwrap();
        save.send(Change::Shuffle(false)).unwrap();
        save.send(Change::Volume(Kind::Bluetooth, 0.35)).unwrap();
        save.send(Change::Output(Kind::Wired)).unwrap();
        save.send(Change::Speaker("AA:BB".into())).unwrap();
        save.send(Change::Bluetooth(false)).unwrap();
        let mut saved = 0;
        loop {
            wait_for(&news, |news| {
                matches!(news, News::Saved(true)).then_some(())
            });
            saved += 1;
            println!("\nsaved {saved}");
        }
    }

    #[test]
    fn choices_are_still_there_after_the_app_is_killed() {
        let folder = Folder::new("keeper-killed");
        for name in ["a.mp3", "b.mp3", "c.mp3"] {
            folder.write(name, &Mp3::new().build());
        }
        let mut child = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "keeper::tests::child_that_gets_killed",
                "--nocapture",
            ])
            .env(CHILD, folder.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        // Killed as soon as it says that everything is saved, as in a power cut.
        let saved = output.any(|line| line.unwrap() == "saved 12");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(saved);

        let (_save, news) = start(folder.path());
        let settings = wait_for(&news, |news| match news {
            News::Settings(settings) => Some(settings),
            _ => None,
        });
        let expected = Settings {
            list: List::Liked,
            shuffle: false,
            volume: Levels {
                wired: None,
                bluetooth: Some(0.35),
            },
            sound: Saved {
                output: Some(Kind::Wired),
                speaker: Some("AA:BB".into()),
                bluetooth: Some(false),
                unreadable: false,
            },
        };
        assert_eq!(settings, expected);
        let songs = wait_for(&news, songs);
        assert_eq!(songs.len(), 3);
        assert!(songs.iter().all(|song| song.tap == Some(Tap::Disliked)));
    }

    #[test]
    fn what_cannot_be_saved_is_reported_and_saved_later() {
        let folder = Folder::new("keeper-later");
        folder.write("a.mp3", &Mp3::new().build());
        let file = folder.path().join("library.db");
        let (save, news) = start(folder.path());
        let song = wait_for(&news, songs).remove(0);
        // Until the details are in, and reported once more.
        wait_for(&news, songs);

        let other = Connection::open(&file).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let saved = |news| match news {
            News::Saved(saved) => Some(saved),
            _ => None,
        };
        save.send(Change::Tap(song.path.clone(), Some(Tap::Liked)))
            .unwrap();
        assert!(!wait_for(&news, saved));
        // Asking for another attempt gets an answer even if it fails.
        let flushed = |news| matches!(news, News::Flushed).then_some(());
        save.send(Change::Flush).unwrap();
        wait_for(&news, flushed);
        other.execute_batch("ROLLBACK").unwrap();
        // Another change right behind it saves everything, and it still gets its answer.
        save.send(Change::Flush).unwrap();
        save.send(Change::Volume(Kind::Wired, 0.5)).unwrap();
        assert!(wait_for(&news, saved));
        wait_for(&news, flushed);

        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        save.send(Change::Tap(song.path.clone(), Some(Tap::Disliked)))
            .unwrap();
        assert!(!wait_for(&news, saved));
        drop(other);
        // Nobody has to wait for the next one, which would be much later.
        let start = Instant::now();
        save.send(Change::Flush).unwrap();
        assert!(wait_for(&news, saved));
        wait_for(&news, flushed);
        assert!(start.elapsed() < Duration::from_secs(5));
        let count =
            Connection::open(&file)
                .unwrap()
                .query_row("SELECT count(*) FROM taps", [], |row| row.get::<_, i64>(0));
        assert_eq!(count, Ok(1));
        // Without anything to save it is quick, too.
        save.send(Change::Flush).unwrap();
        wait_for(&news, flushed);
    }
}
