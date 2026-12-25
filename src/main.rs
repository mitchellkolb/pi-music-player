mod audio;
mod bluetooth;
mod chooser;
mod keeper;
mod library;
mod player;
mod playlist;
#[cfg(target_os = "linux")]
mod pulse;
mod song;
mod speaker;
mod systemd;
#[cfg(test)]
mod testing;
mod update;
mod volume;

use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use keeper::News;
use player::{Event, Notice};
use playlist::List;
use semver::Version;
use slint::{Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, TimerMode, VecModel};
use speaker::Press;
use update::{Outcome, Store};
use volume::Kind;

slint::include_modules!();

/// How long a new version must keep running before it replaces the old one for good.
const TRIAL: Duration = Duration::from_secs(20);
/// Holds the database. Songs are in `songs` inside it, a folder or a link to one.
const DATA: &str = "/var/lib/pi-music";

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

    start_music(&app);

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

/// Starts everything that has to do with the music and connects it to the screen. Each part
/// has a thread of its own, so that the screen never waits and the music goes on whatever
/// happens to the rest.
fn start_music(app: &App) {
    let (save, changes) = mpsc::channel();

    let weak = app.as_weak();
    let show_level = move |level| {
        let _ = weak.upgrade_in_event_loop(move |app| app.set_volume(level));
    };
    let volume = volume::start(show_level, save.clone());

    let weak = app.as_weak();
    let show_event = move |event| {
        let _ = weak.upgrade_in_event_loop(show(event));
    };
    let controls = player::start(audio::open, show_event, save.clone());
    let speaker = start_speaker(app, save);

    let buttons = controls.clone();
    app.on_previous(move || buttons.previous());
    let buttons = controls.clone();
    app.on_play_pause(move || buttons.play_pause());
    let buttons = controls.clone();
    app.on_next(move || buttons.next());
    let buttons = controls.clone();
    app.on_like(move |song| buttons.like(song.as_str().into()));
    let buttons = controls.clone();
    app.on_dislike(move |song| buttons.dislike(song.as_str().into()));
    let buttons = controls.clone();
    app.on_undo(move || buttons.undo());
    let buttons = controls.clone();
    app.on_choose_list(move |liked| buttons.list(if liked { List::Liked } else { List::All }));
    let buttons = controls.clone();
    app.on_choose_shuffle(move |shuffle| buttons.shuffle(shuffle));
    let slider = volume.clone();
    app.on_choose_volume(move |level| slider.set(level));

    let data = env::var_os("PI_MUSIC_DATA").map_or_else(|| DATA.into(), PathBuf::from);
    let songs = env::var_os("PI_MUSIC_SONGS").map_or_else(|| data.join("songs"), PathBuf::from);
    let weak = app.as_weak();
    thread::spawn(move || {
        let report = |news| match news {
            News::Settings(settings) => {
                controls.start_with(settings.list, settings.shuffle);
                volume.start_with(settings.volume);
                speaker.start_with(settings.sound);
            }
            News::Songs(songs) => controls.songs(songs),
            News::Saved(saved) => {
                let _ = weak.upgrade_in_event_loop(move |app| app.set_unsaved(!saved));
            }
        };
        if let Err(error) = keeper::run(songs, data.join("library.db"), &changes, report) {
            eprintln!("library: {error}");
        }
    });
}

/// Connects the Speaker pages to the part that chooses the output.
fn start_speaker(app: &App, save: mpsc::Sender<library::Change>) -> speaker::Speaker {
    app.set_speakers(ModelRc::new(VecModel::<BluetoothSpeaker>::default()));
    let weak = app.as_weak();
    let show = move |view: &chooser::View| {
        let view = view.clone();
        let _ = weak.upgrade_in_event_loop(move |app| show_speaker(&app, view));
    };
    let speaker = speaker::start(show, save);

    let buttons = speaker.clone();
    app.on_choose_output(move |bluetooth| {
        let kind = if bluetooth {
            Kind::Bluetooth
        } else {
            Kind::Wired
        };
        buttons.press(Press::Output(kind));
    });
    let buttons = speaker.clone();
    app.on_switch_bluetooth(move |on| buttons.press(Press::Bluetooth(on)));
    let buttons = speaker.clone();
    app.on_search_speakers(move |on| buttons.press(Press::Search(on)));
    let buttons = speaker.clone();
    app.on_be_visible(move |on| buttons.press(Press::Visible(on)));
    let buttons = speaker.clone();
    app.on_connect_speaker(move |path| buttons.press(Press::Connect(path.into())));
    let buttons = speaker.clone();
    app.on_disconnect_speaker(move |path| buttons.press(Press::Disconnect(path.into())));
    let buttons = speaker.clone();
    app.on_leave_bluetooth(move || buttons.press(Press::Leave));
    speaker
}

fn show_speaker(app: &App, view: chooser::View) {
    app.set_bluetooth_chosen(view.bluetooth_chosen);
    app.set_speaker_in_use(view.speaker_in_use);
    app.set_speaker_missing(view.missing);
    app.set_speaker_name(view.speaker.into());
    app.set_has_bluetooth(view.has_bluetooth);
    app.set_bluetooth_on(view.bluetooth_on);
    app.set_searching(view.searching);
    app.set_visible_minutes(view.visible.map_or(0, |minutes| minutes as i32));
    app.set_bluetooth_message(view.message.into());
    app.set_bluetooth_busy(view.busy);
    let rows = app.get_speakers();
    let Some(rows) = rows.as_any().downcast_ref::<VecModel<BluetoothSpeaker>>() else {
        return;
    };
    // Only what is different, because a row that is replaced loses the finger on it.
    while rows.row_count() > view.speakers.len() {
        rows.remove(rows.row_count() - 1);
    }
    for (n, row) in view.speakers.into_iter().enumerate() {
        let row = BluetoothSpeaker {
            path: row.path.into(),
            name: row.name.into(),
            state: row.state.into(),
            connected: row.connected,
            busy: row.busy,
        };
        match rows.row_data(n) {
            None => rows.push(row),
            Some(old) if old != row => rows.set_row_data(n, row),
            Some(_) => {}
        }
    }
}

/// Prepares what the screen should show. Pictures are decoded here, on the player's thread,
/// so that the screen never waits for them.
fn show(event: Event) -> Box<dyn FnOnce(App) + Send> {
    match event {
        Event::Song {
            path,
            details,
            artwork,
            liked,
        } => {
            let picture = artwork.and_then(|data| decode_artwork(&data));
            Box::new(move |app| {
                app.set_song(path.to_string_lossy().as_ref().into());
                app.set_song_title(details.title.into());
                app.set_song_artist(details.artist.into());
                app.set_song_album(details.album.into());
                app.set_liked(liked);
                app.set_has_artwork(picture.is_some());
                app.set_artwork(picture.map(slint::Image::from_rgb8).unwrap_or_default());
            })
        }
        Event::Playing(playing) => Box::new(move |app| app.set_playing(playing)),
        Event::Notice(notice) => Box::new(move |app| {
            let text = match notice {
                None => "",
                Some(Notice::NoSongs) => "There is no music on this device.",
                Some(Notice::AllDisliked) => "You have disliked every song.",
                Some(Notice::CannotPlay) => "The music on this device can't be played.",
                Some(Notice::NoSpeaker) => "Speaker not connected",
            };
            app.set_notice(text.into());
        }),
        Event::Liked(liked) => Box::new(move |app| app.set_liked(liked)),
        Event::Disliked => Box::new(|app| app.invoke_offer_undo()),
        Event::List(list) => Box::new(move |app| app.set_liked_list(list == List::Liked)),
        Event::Shuffle(shuffle) => Box::new(move |app| app.set_shuffle(shuffle)),
        Event::NoLikedSongs => Box::new(|app| {
            app.invoke_show_message("You have no liked songs, so all songs are playing.".into());
        }),
    }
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
