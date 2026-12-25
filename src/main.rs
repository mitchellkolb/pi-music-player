mod audio;
mod library;
mod player;
mod playlist;
mod song;
mod systemd;
#[cfg(test)]
mod testing;
mod update;

use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use library::Library;
use player::{Controls, Event, Notice};
use semver::Version;
use slint::{Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode};
use update::{Outcome, Store};

slint::include_modules!();

/// How long a new version must keep running before it replaces the old one for good.
const TRIAL: Duration = Duration::from_secs(20);
/// Holds the database. Songs are in `songs` inside it, a folder or a link to one.
const DATA: &str = "/var/lib/pi-music";
const RETRY_LIBRARY: Duration = Duration::from_secs(15);

fn main() -> Result<(), Box<dyn Error>> {
    let version: Version = env!("CARGO_PKG_VERSION").parse()?;
    println!("pi-music-player {version} starting");

    let app = App::new()?;
    app.set_version(version.to_string().into());

    let store = Store::open().map(Arc::new);
    app.set_can_update(store.is_some());
    if let Some(failed) = store.as_ref().and_then(|store| store.rejected()) {
        println!("version {failed} was rolled back");
        app.set_update_message(
            format!(
                "Version {failed} didn't start properly, so the player went back to {version}."
            )
            .into(),
        );
    }

    let weak = app.as_weak();
    let update_store = store.clone();
    app.on_update(move || {
        if let (Some(app), Some(store)) = (weak.upgrade(), update_store.clone()) {
            start_update(&app, store, version.clone());
        }
    });

    let controls = start_music(&app);
    let previous = controls.clone();
    app.on_previous(move || previous.previous());
    let play_pause = controls.clone();
    app.on_play_pause(move || play_pause.play_pause());
    app.on_next(move || controls.next());

    // These run on the interface's own event loop, so they stop if the screen freezes.
    let weak = app.as_weak();
    Timer::single_shot(Duration::from_secs(1), move || {
        if let Some(app) = weak.upgrade() {
            on_ready(&app);
        }
    });
    let watchdog = Timer::default();
    watchdog.start(TimerMode::Repeated, Duration::from_secs(10), || {
        systemd::notify("WATCHDOG=1");
    });
    if let Some(store) = store {
        Timer::single_shot(TRIAL, move || match store.confirm() {
            Ok(()) => println!("running well, version kept"),
            Err(error) => eprintln!("could not finish the update: {error}"),
        });
    }

    let _snapshots = start_snapshots(&app);

    app.run()?;
    println!("stopping");
    Ok(())
}

fn on_ready(app: &App) {
    systemd::notify("READY=1");
    let size = app.window().size();
    println!("ready, window {}x{}", size.width, size.height);
}

/// Saves the screen every second, for checking it remotely.
fn start_snapshots(app: &App) -> Option<Timer> {
    let path = PathBuf::from(env::var_os("PI_MUSIC_SNAPSHOT")?);
    let weak = app.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        if let Some(app) = weak.upgrade()
            && let Err(error) = save_snapshot(app.window(), &path)
        {
            eprintln!("snapshot failed: {error}");
        }
    });
    Some(timer)
}

/// Starts the player and, in the background, finds the songs for it.
fn start_music(app: &App) -> Controls {
    let weak = app.as_weak();
    let controls = player::start(audio::open, move |event| {
        // Pictures are decoded here, so that the screen never waits for them.
        let show: Box<dyn FnOnce(App) + Send> = match event {
            Event::Song { details, artwork } => {
                let picture = artwork.and_then(|data| decode_artwork(&data));
                Box::new(move |app| {
                    app.set_song_title(details.title.into());
                    app.set_song_artist(details.artist.into());
                    app.set_song_album(details.album.into());
                    app.set_has_artwork(picture.is_some());
                    app.set_artwork(picture.map(slint::Image::from_rgb8).unwrap_or_default());
                })
            }
            Event::Playing(playing) => Box::new(move |app| app.set_playing(playing)),
            Event::Notice(notice) => Box::new(move |app| {
                let text = match notice {
                    None => "",
                    Some(Notice::NoSongs) => "There is no music on this device.",
                    Some(Notice::CannotPlay) => "The music on this device can't be played.",
                    Some(Notice::NoSpeaker) => "Speaker not connected",
                };
                app.set_notice(text.into());
            }),
        };
        let _ = weak.upgrade_in_event_loop(show);
    });

    let data = env::var_os("PI_MUSIC_DATA").map_or_else(|| DATA.into(), PathBuf::from);
    let songs = env::var_os("PI_MUSIC_SONGS").map_or_else(|| data.join("songs"), PathBuf::from);
    let found = controls.clone();
    thread::spawn(move || {
        if let Err(error) = read_library(songs, &data.join("library.db"), &found) {
            eprintln!("library: {error}");
        }
    });
    controls
}

fn read_library(songs: PathBuf, database: &Path, controls: &Controls) -> rusqlite::Result<()> {
    let mut library = Library::open(songs, database)?;
    loop {
        let songs = match library.refresh() {
            Ok(found) => {
                println!(
                    "library: {} songs, {} new or changed",
                    found.songs, found.new_or_changed
                );
                library.songs()?
            }
            Err(error) => {
                eprintln!("library: the music folder can't be read: {error}");
                Vec::new()
            }
        };
        let done = !songs.is_empty();
        controls.play_songs(songs);
        if done {
            break;
        }
        thread::sleep(RETRY_LIBRARY);
    }

    // The music is already playing. Reading every file takes a while the first time.
    let started = Instant::now();
    let mut total = 0;
    loop {
        match library.read_details()? {
            0 => break,
            count => total += count,
        }
    }
    if total > 0 {
        println!(
            "library: details of {total} songs read in {} s",
            started.elapsed().as_secs()
        );
    }
    Ok(())
}

/// Turns a cover from a music file into a picture. Unusable ones count as missing.
fn decode_artwork(data: &[u8]) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()?;
    // Enough for any real cover, and small enough for the Pi's memory.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4000);
    limits.max_image_height = Some(4000);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut picture = reader.decode().ok()?;
    if picture.width() > 640 || picture.height() > 640 {
        picture = picture.thumbnail(640, 640);
    }
    let picture = picture.into_rgb8();
    let (width, height) = picture.dimensions();
    Some(SharedPixelBuffer::clone_from_slice(&picture, width, height))
}

/// Updates in the background so the screen and music carry on, then restarts if needed.
fn start_update(app: &App, store: Arc<Store>, running: Version) {
    app.set_updating(true);
    app.set_update_progress(0.0);
    app.set_update_message("Checking for a new version…".into());

    let weak = app.as_weak();
    thread::spawn(move || {
        let mut shown = 0;
        let result = update::run(&store, &running, |progress| {
            let percent = (progress * 100.0) as i32;
            if percent > shown {
                shown = percent;
                let _ = weak.upgrade_in_event_loop(move |app| {
                    app.set_update_progress(progress);
                    app.set_update_message(format!("Downloading… {percent}%").into());
                });
            }
        });
        match &result {
            Ok(Outcome::UpToDate) => println!("update: already up to date"),
            Ok(Outcome::Installed(version)) => println!("update: installed {version}"),
            Err(failure) => eprintln!("update failed, {failure}"),
        }
        let _ = weak.upgrade_in_event_loop(move |app| match result {
            Ok(Outcome::Installed(version)) => {
                app.set_update_message(format!("Restarting into version {version}…").into());
                // systemd starts the new version as soon as this one exits.
                Timer::single_shot(Duration::from_secs(2), || {
                    let _ = slint::quit_event_loop();
                });
            }
            Ok(Outcome::UpToDate) => {
                app.set_updating(false);
                app.set_update_message("You have the latest version.".into());
            }
            Err(failure) => {
                app.set_updating(false);
                app.set_update_message(failure.message().into());
            }
        });
    });
}

/// Saves what the app has drawn as a PPM image, for checking the screen remotely.
fn save_snapshot(window: &slint::Window, path: &Path) -> Result<(), Box<dyn Error>> {
    let image = window.take_snapshot()?;
    let mut data = format!("P6 {} {} 255\n", image.width(), image.height()).into_bytes();
    for pixel in image.as_slice() {
        data.extend([pixel.r, pixel.g, pixel.b]);
    }
    // Renamed when complete, so nobody copies half a picture.
    let unfinished = path.with_extension("new");
    fs::write(&unfinished, data)?;
    fs::rename(unfinished, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artwork_is_decoded_or_left_out() {
        let picture = decode_artwork(testing::JPEG).unwrap();
        assert_eq!((picture.width(), picture.height()), (32, 24));
        assert!(decode_artwork(b"").is_none());
        assert!(decode_artwork(&testing::JPEG[..100]).is_none());
    }
}
