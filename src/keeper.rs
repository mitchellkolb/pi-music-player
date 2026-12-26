//! Looks after the library on a thread of its own, so that neither the screen nor the music
//! ever waits for the SD card.

use std::{
    mem,
    path::PathBuf,
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

use crate::{
    library::{Change, Dislikes, Library, Settings},
    marks::{Found, Synced, Wanted},
    missing::Missing,
    playlist::Entry,
};

const RETRY: Duration = Duration::from_secs(15);
/// A disk that keeps failing is tried less and less often.
const LONGEST_RETRY: Duration = Duration::from_secs(4 * 60);
/// When somebody begins to look for damaged songs, and how long the pause after each one is.
/// Three thousand songs take about ten days, and then there is nothing to do for months.
const FIRST_CHECK: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 * 60 });
const NEXT_CHECK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 5 * 60_000 });
/// How long to wait if there is nothing to look at.
const LATER_CHECK: Duration = Duration::from_secs(60 * 60);

pub enum News {
    Settings(Settings),
    /// With the number of taps that are taken into account.
    Songs(Vec<Entry>, u64),
    /// With the number of the question, and in its order. Empty if nobody can tell.
    Found(u64, Vec<Found>),
    /// The answer to `Change::Restorable`, with its number.
    Restorable(u64, Option<Wanted>),
    /// The answer to `Change::Missing`, with its number.
    Missing(u64, Option<Missing>),
    /// How much room they take, in bytes.
    Size(u64),
    /// The disliked songs that are still here.
    Dislikes(Dislikes),
    /// Somebody should listen to this song and answer with `Change::Checked`.
    Check(PathBuf),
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
    let mut found = find_songs(&mut library, 0, &mut report);
    // The music is already playing. Reading every file takes a while the first time.
    let mut reading = found.then(|| (Instant::now(), 0));
    // Disliked songs are removed one by one, because everything else comes first.
    let mut removing = true;
    let mut removed = 0;
    // When to look at the next song. `None` while somebody does.
    let mut check_at = Some(Instant::now() + FIRST_CHECK);
    let mut unsaved = Vec::new();
    let mut retry = RETRY;
    let mut retry_at = None;
    // Somebody waits for the next attempt.
    let mut flush = false;
    // Questions wait until all songs have their names and every earlier change is saved.
    let mut questions = Vec::new();
    // How many taps are saved.
    let mut taps = 0;
    loop {
        let trouble = !library.on_disk() || !unsaved.is_empty();
        if trouble || !found {
            retry_at.get_or_insert_with(|| Instant::now() + retry);
        } else {
            retry = RETRY;
            retry_at = None;
        }
        // A device without any songs can answer as well.
        if reading.is_none() {
            let mut waiting = Vec::new();
            for question in mem::take(&mut questions) {
                // A disk that doesn't work may never save the changes. For a list of songs, only
                // the account matters, because the player itself knows the latest taps.
                let owner = |change: &Change| matches!(change, Change::Account(_));
                let ready = match question {
                    Change::Find(..) => !unsaved.iter().any(owner),
                    _ => unsaved.is_empty(),
                };
                if ready {
                    removing |= matches!(question, Change::Sync(_));
                    answer(&mut library, question, taps, &mut report);
                } else {
                    waiting.push(question);
                }
            }
            questions = waiting;
        }
        let wait = match (&reading, retry_at) {
            (Some(_), _) => Duration::ZERO,
            (None, _) if removing && !trouble => Duration::ZERO,
            (None, Some(at)) => at.saturating_duration_since(Instant::now()),
            (None, None) => match check_at {
                Some(at) => at.saturating_duration_since(Instant::now()),
                None => Duration::MAX,
            },
        };
        match changes.recv_timeout(wait) {
            Ok(Change::Flush) if trouble => {
                retry_at = Some(Instant::now());
                flush = true;
            }
            Ok(Change::Flush) => report(News::Flushed),
            Ok(
                question @ (Change::Find(..)
                | Change::Sync(_)
                | Change::Restorable(..)
                | Change::Missing(_)),
            ) => {
                // Only the latest one of a kind matters.
                let kind = mem::discriminant(&question);
                questions.retain(|other| mem::discriminant(other) != kind);
                questions.push(question);
            }
            Ok(Change::Checked(path, look)) => {
                check_at = Some(Instant::now() + NEXT_CHECK);
                match library.checked(&path, &look) {
                    Ok(true) => {
                        report_songs(&library, taps, &mut report);
                    }
                    Ok(false) => {}
                    Err(error) => eprintln!("library: a damaged song can't be removed: {error}"),
                }
            }
            Ok(change) => {
                if matches!(change, Change::Account(_)) {
                    // They were about the account before.
                    questions.clear();
                }
                removing |= matches!(change, Change::RemoveDisliked(_));
                // Earlier ones that failed come first, so that the newest always wins.
                unsaved.push(change);
                save(&mut library, &mut unsaved, &mut taps, &mut report);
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
                        save(&mut library, &mut unsaved, &mut taps, &mut report);
                    }
                    if mem::take(&mut flush) {
                        report(News::Flushed);
                    }
                    if look {
                        found = find_songs(&mut library, taps, &mut report) || found;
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
                                report_songs(&library, taps, &mut report);
                            }
                            None
                        }
                        Ok(count) => Some((started, total + count)),
                        Err(error) => {
                            eprintln!("library: {error}");
                            None
                        }
                    };
                } else if removing && !trouble {
                    removing = library.remove_disliked().unwrap_or_else(|error| {
                        // The next list from the site is reason to try again.
                        eprintln!("library: a disliked song can't be removed: {error}");
                        false
                    });
                    removed += usize::from(removing);
                    if removing && removed % 50 == 0 {
                        report_dislikes(&library, &mut report);
                    } else if !removing && removed > 0 {
                        println!("library: {removed} disliked songs removed");
                        removed = 0;
                        report_songs(&library, taps, &mut report);
                    }
                } else if !trouble && check_at.is_some_and(|at| at <= Instant::now()) {
                    check_at = match library.next_to_check() {
                        Ok(Some(path)) => {
                            report(News::Check(path));
                            None
                        }
                        Ok(None) => Some(Instant::now() + LATER_CHECK),
                        Err(error) => {
                            eprintln!("library: {error}");
                            Some(Instant::now() + LATER_CHECK)
                        }
                    };
                }
            }
        }
    }
}

fn answer(library: &mut Library, question: Change, taps: u64, report: &mut impl FnMut(News)) {
    match question {
        Change::Find(number, songs) => {
            let found = library.find(&songs).unwrap_or_else(|error| {
                eprintln!("library: {error}");
                Vec::new()
            });
            report(News::Found(number, found));
        }
        Change::Restorable(number, except) => {
            let song = library.restorable(&except).unwrap_or_else(|error| {
                eprintln!("library: {error}");
                None
            });
            report(News::Restorable(number, song));
        }
        Change::Missing(number) => {
            let song = library.missing().unwrap_or_else(|error| {
                eprintln!("library: {error}");
                None
            });
            report(News::Missing(number, song));
        }
        Change::Sync(favorites) => match library.sync(favorites) {
            Ok(Synced::Done {
                changed,
                unclear,
                elsewhere,
            }) => {
                println!(
                    "library: {changed} likes and dislikes taken over, {unclear} unclear, \
                     {elsewhere} not on this device"
                );
                if changed > 0 {
                    report_songs(library, taps, report);
                } else {
                    report_dislikes(library, report);
                }
            }
            Ok(Synced::Unlikely) => {
                println!("library: far fewer likes or dislikes than before, so nothing is changed");
            }
            Err(error) => eprintln!("library: {error}"),
        },
        _ => {}
    }
}

fn save(
    library: &mut Library,
    unsaved: &mut Vec<Change>,
    taps: &mut u64,
    report: &mut impl FnMut(News),
) {
    let saved = match library.save(unsaved) {
        // What is in memory still counts as not saved.
        Ok(()) => library.on_disk(),
        Err(error) => {
            eprintln!("library: a choice can't be saved: {error}");
            false
        }
    };
    let mut more_to_show = false;
    let mut dislikes = false;
    if saved {
        for change in unsaved.drain(..) {
            *taps += u64::from(matches!(change, Change::Tap(..)));
            more_to_show |= matches!(change, Change::Account(_) | Change::NewSong(..));
            dislikes |= matches!(change, Change::RemoveDisliked(_));
        }
    }
    report(News::Saved(unsaved.is_empty()));
    if more_to_show {
        report_songs(library, *taps, report);
    } else if dislikes {
        report_dislikes(library, report);
    }
}

/// Looks into the music folder. Returns whether there is anything to play.
fn find_songs(library: &mut Library, taps: u64, report: &mut impl FnMut(News)) -> bool {
    match library.refresh() {
        Ok(found) => {
            println!(
                "library: {} songs, {} new or changed",
                found.songs, found.new_or_changed
            );
            report_songs(library, taps, report)
        }
        Err(error) => {
            eprintln!("library: the music folder can't be read: {error}");
            report(News::Songs(Vec::new(), taps));
            false
        }
    }
}

fn report_songs(library: &Library, taps: u64, report: &mut impl FnMut(News)) -> bool {
    let songs = library.songs().unwrap_or_else(|error| {
        eprintln!("library: {error}");
        Vec::new()
    });
    let found = songs.iter().any(|song| !song.gone);
    report(News::Songs(songs, taps));
    match library.size() {
        Ok(size) => report(News::Size(size)),
        Err(error) => eprintln!("library: {error}"),
    }
    report_dislikes(library, report);
    found
}

fn report_dislikes(library: &Library, report: &mut impl FnMut(News)) {
    match library.dislikes() {
        Ok(dislikes) => report(News::Dislikes(dislikes)),
        Err(error) => eprintln!("library: {error}"),
    }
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
        favorites::Favorite,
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
        let start = Instant::now();
        loop {
            assert!(start.elapsed() < Duration::from_secs(60), "it never comes");
            let news = news.recv_timeout(Duration::from_secs(30)).unwrap();
            if let Some(found) = wanted(news) {
                return found;
            }
        }
    }

    fn songs(news: News) -> Option<Vec<Entry>> {
        match news {
            News::Songs(songs, _) if !songs.is_empty() => Some(songs),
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
            offline_only: false,
        };
        assert_eq!(settings, expected);
        let songs = wait_for(&news, songs);
        assert_eq!(songs.len(), 3);
        assert!(songs.iter().all(|song| song.tap == Some(Tap::Disliked)));
    }

    fn favorites(count: usize) -> Change {
        let songs = (0..count).map(|n| Favorite {
            id: Some(n.to_string()),
            title: format!("S{n}"),
            artist: "X".into(),
            album: String::new(),
            tap: Tap::Liked,
        });
        Change::Sync(songs.collect())
    }

    fn find(number: u64) -> Change {
        let song = Wanted {
            id: "0".into(),
            title: "S0".into(),
            artist: "X".into(),
        };
        Change::Find(number, vec![song])
    }

    fn found(news: News) -> Option<(u64, Vec<Found>)> {
        match news {
            News::Found(number, found) => Some((number, found)),
            _ => None,
        }
    }

    #[test]
    fn what_was_asked_before_an_account_change_is_forgotten() {
        let folder = Folder::new("keeper-account");
        for n in 0..60 {
            let song = Mp3::new().tags(&format!("S{n}"), "X", "").build();
            folder.write(&format!("S{n}.mp3"), &song);
        }
        let (save, changes) = mpsc::channel();
        // All of this waits until the details of the songs are read.
        for change in [
            Change::Account("ann".into()),
            favorites(40),
            find(1),
            Change::Account("bob".into()),
            find(2),
        ] {
            save.send(change).unwrap();
        }
        let (report, news) = mpsc::channel();
        let path = folder.path().to_owned();
        thread::spawn(move || {
            let file = path.join("library.db");
            run(path, file, &changes, |news| {
                let _ = report.send(news);
            })
        });
        let (number, found) = wait_for(&news, found);
        assert_eq!(number, 2);
        assert_eq!((found[0].on_device, found[0].tap), (true, None));
        let taps = Connection::open(folder.path().join("library.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM taps", [], |row| row.get::<_, i64>(0));
        assert_eq!(taps, Ok(0));
    }

    #[test]
    fn a_question_about_songs_always_gets_an_answer() {
        // Without any songs.
        let folder = Folder::new("keeper-questions");
        let (save, news) = start(folder.path());
        save.send(find(1)).unwrap();
        let (number, answer) = wait_for(&news, found);
        assert_eq!((number, answer.len()), (1, 1));
        assert!(!answer[0].on_device);

        // While nothing can be saved.
        let other = Connection::open(folder.path().join("library.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        save.send(Change::Shuffle(true)).unwrap();
        save.send(find(2)).unwrap();
        assert_eq!(wait_for(&news, found).0, 2);
        other.execute_batch("ROLLBACK").unwrap();

        // With a table that can't be read.
        other.execute_batch("DROP TABLE site_marks").unwrap();
        save.send(find(3)).unwrap();
        assert_eq!(wait_for(&news, found), (3, Vec::new()));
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

    fn dislikes(news: News) -> Option<Dislikes> {
        match news {
            News::Dislikes(dislikes) => Some(dislikes),
            _ => None,
        }
    }

    #[test]
    fn a_damaged_song_disappears_while_the_player_runs() {
        let folder = Folder::new("keeper-check");
        for name in ["good", "bad"] {
            let song = Mp3::new().tags(name, "Ann", "").build();
            folder.write(&format!("{name}.mp3"), &song);
        }
        let (save, news) = start(folder.path());
        let listener = crate::check::start(save.clone());
        let run = |news: &Receiver<News>, listener: &Sender<PathBuf>, enough: usize| {
            let mut looks = 0;
            let mut songs = Vec::new();
            while looks < enough {
                match news.recv_timeout(Duration::from_secs(10)).unwrap() {
                    News::Check(path) => {
                        listener.send(path).unwrap();
                        looks += 1;
                    }
                    News::Songs(list, _) => songs = list,
                    _ => {}
                }
            }
            songs
        };
        assert_eq!(run(&news, &listener, 2).len(), 2);
        // Then one of them is cut off, and nobody finds that out before the next start.
        let database = folder.path().join("library.db");
        let checks = || {
            let database = Connection::open(&database).unwrap();
            let sql = "SELECT count(*), count(damaged) FROM checks";
            let count = database.query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)));
            count.unwrap_or((0, 0))
        };
        let begin = Instant::now();
        while checks() != (2, 0) {
            assert!(begin.elapsed() < Duration::from_secs(10), "{:?}", checks());
            thread::sleep(Duration::from_millis(20));
        }
        drop((save, news, listener));

        folder.write("bad.mp3", b"nothing");
        let (save, news) = start(folder.path());
        let listener = crate::check::start(save.clone());
        run(&news, &listener, 1);
        let begin = Instant::now();
        while checks() != (2, 1) {
            assert!(begin.elapsed() < Duration::from_secs(10), "{:?}", checks());
            thread::sleep(Duration::from_millis(20));
        }
        drop((save, news, listener));
        assert!(folder.path().join("bad.mp3").exists());

        // A day passes.
        let sql = "UPDATE checks SET checked = checked - 86400";
        Connection::open(&database)
            .unwrap()
            .execute(sql, [])
            .unwrap();
        let (save, news) = start(folder.path());
        let listener = crate::check::start(save.clone());
        run(&news, &listener, 1);
        loop {
            if let News::Songs(songs, _) = news.recv_timeout(Duration::from_secs(10)).unwrap() {
                let here: Vec<_> = songs.iter().map(|song| song.title.as_str()).collect();
                assert_eq!(here, ["good"]);
                break;
            }
        }
        assert!(!folder.path().join("bad.mp3").exists());
        assert!(folder.path().join("good.mp3").exists());
        drop(save);
    }

    fn disliked(songs: std::ops::Range<usize>) -> Change {
        let songs = songs.map(|n| Favorite {
            id: Some(n.to_string()),
            title: format!("S{n:03}"),
            artist: "X".into(),
            album: String::new(),
            tap: Tap::Disliked,
        });
        Change::Sync(songs.collect())
    }

    #[test]
    fn disliked_songs_are_removed_once_somebody_agrees() {
        let folder = Folder::new("keeper-dislikes");
        let name = |n: usize| format!("S{n:03} by X.mp3");
        for n in 0..80 {
            let title = format!("S{n:03}");
            folder.write(&name(n), &Mp3::new().tags(&title, "X", "").build());
        }
        folder.write("Mine.mp3", &Mp3::new().tags("Mine", "Me", "").build());
        let is_here = |n: usize| folder.path().join(name(n)).exists();
        let here = || (0..80).filter(|n| is_here(*n)).count();
        let (save, news) = start(folder.path());
        save.send(Change::Account("ann".into())).unwrap();
        save.send(disliked(0..40)).unwrap();
        let found = |wanted: &dyn Fn(Dislikes) -> bool| {
            wait_for(&news, |news| dislikes(news).filter(|news| wanted(*news)))
        };
        let before = found(&|news| news.removable == 40);
        assert!(!before.on && before.size > 0);
        assert_eq!(here(), 80);

        save.send(Change::RemoveDisliked(true)).unwrap();
        let left = wait_for(&news, |news| {
            songs(news).filter(|songs| songs.iter().filter(|song| song.gone).count() == 40)
        });
        assert_eq!(here(), 40);
        // They stay on the list, so that a dislike can be taken back.
        assert_eq!(left.len(), 81);
        assert!(
            left.iter()
                .all(|song| song.gone == (song.tap == Some(Tap::Disliked)))
        );

        // A few new ones go by themselves.
        save.send(disliked(0..45)).unwrap();
        wait_for(&news, |news| {
            songs(news).filter(|songs| songs.iter().filter(|song| song.gone).count() == 45)
        });
        assert_eq!(here(), 35);
        // Many at once wait for somebody.
        save.send(disliked(0..75)).unwrap();
        found(&|news| news.on && news.removable == 30 && news.leaving == 0);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(here(), 35);

        // Another account hasn't agreed to anything.
        save.send(Change::Account("bob".into())).unwrap();
        found(&|news| !news.on && news.removable == 0);
        save.send(disliked(75..80)).unwrap();
        found(&|news| news.removable == 5);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(here(), 35);
        assert!(folder.path().join("Mine.mp3").exists());
    }

    #[test]
    fn a_power_cut_does_not_stop_the_removing() {
        let folder = Folder::new("keeper-dislikes-cut");
        for n in 0..3 {
            let title = format!("S{n:03}");
            let file = Mp3::new().tags(&title, "X", "").build();
            folder.write(&format!("{title} by X.mp3"), &file);
        }
        let mut library =
            Library::open(folder.path().into(), folder.path().join("library.db")).unwrap();
        library.refresh().unwrap();
        while library.read_details().unwrap() > 0 {}
        let Change::Sync(favorites) = disliked(0..3) else {
            unreachable!()
        };
        library.sync(favorites).unwrap();
        library.save(&[Change::RemoveDisliked(true)]).unwrap();
        // One file is gone, but there was no time to write that down.
        std::fs::remove_file(folder.path().join("S001 by X.mp3")).unwrap();
        drop(library);
        let (_save, news) = start(folder.path());
        wait_for(&news, |news| {
            dislikes(news).filter(|news| news.on && news.leaving == 0)
        });
        let files = std::fs::read_dir(folder.path()).unwrap().flatten();
        let songs = files.filter(|file| file.path().extension().is_some_and(|kind| kind == "mp3"));
        assert_eq!(songs.count(), 0);
    }
}
