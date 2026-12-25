mod audio;
mod bluetooth;
mod chooser;
mod clock;
mod joiner;
mod keeper;
mod keyboard;
mod library;
mod line;
mod network;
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
mod wifi;

use std::{
    cell::RefCell,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use joiner::{End, Tap};
use keeper::News;
use keyboard::{Keyboard, Layer, Shift, Special};
use player::{Event, Notice};
use playlist::List;
use semver::Version;
use slint::{
    Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel,
};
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
    start_wifi(&app);
    let weak = app.as_weak();
    clock::start(move |time| {
        let _ = weak.upgrade_in_event_loop(move |app| app.set_clock(time.into()));
    });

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
    let speakers = view.speakers.into_iter().map(|row| BluetoothSpeaker {
        path: row.path.into(),
        name: row.name.into(),
        state: row.state.into(),
        connected: row.connected,
        busy: row.busy,
    });
    show_rows(&app.get_speakers(), speakers);
}

/// Changes only what is different, because a row that is replaced loses the finger on it.
fn show_rows<T: Clone + PartialEq + 'static>(
    shown: &ModelRc<T>,
    rows: impl ExactSizeIterator<Item = T>,
) {
    let Some(shown) = shown.as_any().downcast_ref::<VecModel<T>>() else {
        return;
    };
    while shown.row_count() > rows.len() {
        shown.remove(shown.row_count() - 1);
    }
    for (n, row) in rows.enumerate() {
        match shown.row_data(n) {
            None => shown.push(row),
            Some(old) if old != row => shown.set_row_data(n, row),
            Some(_) => {}
        }
    }
}

/// Connects the Wi-Fi pages to the part that joins networks.
fn start_wifi(app: &App) {
    app.set_networks(ModelRc::new(VecModel::<WifiNetwork>::default()));
    let weak = app.as_weak();
    let wifi = wifi::start(move |view, end| {
        let view = view.clone();
        let _ = weak.upgrade_in_event_loop(move |app| show_wifi(&app, view, end));
    });

    let keyboard = start_keyboard(app);
    let buttons = wifi.clone();
    app.on_join_network(move |key| {
        let password = keyboard.borrow().password();
        buttons.press(wifi::Press::Join(key.into(), password));
    });
    let buttons = wifi.clone();
    app.on_show_networks(move |open| buttons.press(wifi::Press::Page(open)));
    let buttons = wifi.clone();
    app.on_clear_wifi_message(move || buttons.press(wifi::Press::ClearMessage));
    let buttons = wifi.clone();
    app.on_search_networks(move || buttons.press(wifi::Press::Search));
    let buttons = wifi.clone();
    app.on_switch_on_wifi(move || buttons.press(wifi::Press::SwitchOn));
    let buttons = wifi.clone();
    app.on_connect_network(move |key| buttons.press(wifi::Press::Connect(key.into())));
    let buttons = wifi.clone();
    app.on_join_open_network(move |key| buttons.press(wifi::Press::JoinOpen(key.into())));
    let buttons = wifi.clone();
    app.on_cancel_network(move || buttons.press(wifi::Press::Cancel));
    app.on_forget_network(move |key| wifi.press(wifi::Press::Forget(key.into())));
}

fn show_wifi(app: &App, view: joiner::View, end: Option<End>) {
    app.set_wifi_available(view.available);
    app.set_wifi_on(view.on);
    app.set_wifi_name(view.network.into());
    app.set_wifi_bars(view.bars as i32);
    app.set_cable(view.cable);
    app.set_wifi_searching(view.searching);
    app.set_wifi_busy(view.busy);
    app.set_wifi_message(view.message.into());
    let networks = view.rows.into_iter().map(|row| WifiNetwork {
        key: row.key.into(),
        name: row.name.into(),
        state: row.state.into(),
        bars: row.bars as i32,
        locked: row.locked,
        connected: row.connected,
        ours: row.ours,
        tap: match row.tap {
            Tap::Nothing => NetworkTap::Nothing,
            Tap::Connect => NetworkTap::Connect,
            Tap::Password => NetworkTap::Password,
            Tap::Confirm => NetworkTap::Confirm,
        },
    });
    show_rows(&app.get_networks(), networks);

    match (end, app.get_screen()) {
        (Some(End::Joined), Screen::Password) => app.set_screen(Screen::Wifi),
        // The password of a saved network has changed.
        (Some(End::AskPassword(key)), Screen::Wifi) => {
            let network = app.get_networks().iter().find(|row| row.key == key);
            if let Some(network) = network {
                app.set_network(network);
                app.set_screen(Screen::Password);
            }
        }
        _ => {}
    }
}

/// Connects the keys on the screen. What is typed stays here until it is needed.
fn start_keyboard(app: &App) -> Rc<RefCell<Keyboard>> {
    app.set_top_keys(ModelRc::new(VecModel::<SharedString>::default()));
    app.set_middle_keys(ModelRc::new(VecModel::<SharedString>::default()));
    app.set_bottom_keys(ModelRc::new(VecModel::<SharedString>::default()));
    let keyboard = Rc::new(RefCell::new(Keyboard::default()));
    show_keyboard(app, &keyboard.borrow());

    let (weak, keys) = (app.as_weak(), keyboard.clone());
    let change = move |change: &dyn Fn(&App, &mut Keyboard)| {
        if let Some(app) = weak.upgrade() {
            let mut keyboard = keys.borrow_mut();
            change(&app, &mut keyboard);
            show_keyboard(&app, &keyboard);
        }
    };
    let keys = change.clone();
    app.on_type_key(move |key| keys(&|_, keyboard| keyboard.type_text(&key)));
    let keys = change.clone();
    app.on_press_key(move |key| {
        let key = match key {
            SpecialKey::Shift => Special::Shift,
            SpecialKey::Delete => Special::Delete,
            SpecialKey::Letters => Special::Letters,
            SpecialKey::Numbers => Special::Numbers,
            SpecialKey::Symbols => Special::Symbols,
        };
        keys(&|_, keyboard| keyboard.press(key, Instant::now()));
    });
    let keys = change.clone();
    app.on_show_password(move |readable| keys(&|app, _| app.set_password_readable(readable)));
    app.on_clear_password(move || {
        change(&|app, keyboard| {
            *keyboard = Keyboard::default();
            app.set_password_readable(false);
        });
    });
    keyboard
}

fn show_keyboard(app: &App, keyboard: &Keyboard) {
    app.set_password(keyboard.text(app.get_password_readable()).into());
    app.set_password_possible(keyboard.is_possible());
    app.set_password_hint(keyboard.hint().into());
    app.set_keyboard_layer(match keyboard.layer {
        Layer::Letters => KeyboardLayer::Letters,
        Layer::Numbers => KeyboardLayer::Numbers,
        Layer::Symbols => KeyboardLayer::Symbols,
    });
    app.set_keyboard_shift(match keyboard.shift {
        Shift::Off => KeyboardShift::Off,
        Shift::Once => KeyboardShift::Once,
        Shift::Locked => KeyboardShift::Locked,
    });
    let shown = [
        app.get_top_keys(),
        app.get_middle_keys(),
        app.get_bottom_keys(),
    ];
    for (shown, keys) in shown.iter().zip(keyboard.rows()) {
        show_rows(shown, keys.into_iter().map(SharedString::from));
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
    use std::cell::Cell;

    use slint::platform::{
        Platform, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::MinimalSoftwareWindow,
    };

    use super::*;

    #[test]
    fn artwork_is_decoded_or_left_out() {
        let picture = decode_artwork(testing::JPEG).unwrap();
        assert_eq!((picture.width(), picture.height()), (32, 24));
        assert!(decode_artwork(b"").is_none());
        assert!(decode_artwork(&testing::JPEG[..100]).is_none());
    }

    /// A screen that nobody sees, with a clock that only moves when the test says so.
    struct Screenless(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>);

    impl Platform for Screenless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }

        fn duration_since_start(&self) -> Duration {
            self.1.get()
        }
    }

    struct Finger {
        app: App,
        time: Rc<Cell<Duration>>,
    }

    impl Finger {
        fn down(&self, x: f32, y: f32) {
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            let window = self.app.window();
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
        }

        fn up(&self, x: f32, y: f32) {
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            let window = self.app.window();
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
            window.dispatch_event(WindowEvent::PointerExited);
        }

        fn tap(&self, x: f32, y: f32) {
            self.down(x, y);
            self.up(x, y);
        }

        fn wait(&self, time: Duration) {
            let end = self.time.get() + time;
            while self.time.get() < end {
                self.time.set(self.time.get() + Duration::from_millis(10));
                slint::platform::update_timers_and_animations();
            }
        }

        fn open(&self, screen: Screen) {
            self.app.set_screen(screen);
            self.wait(Duration::from_millis(20));
        }
    }

    /// Everything here shares one screen, because there can only be one.
    #[test]
    fn the_wifi_pages_do_what_the_finger_wants() {
        let window = MinimalSoftwareWindow::new(Default::default());
        let time = Rc::new(Cell::new(Duration::ZERO));
        let platform = Screenless(window.clone(), time.clone());
        slint::platform::set_platform(Box::new(platform)).unwrap();
        let app = App::new().unwrap();
        window.set_size(slint::PhysicalSize::new(1024, 600));
        app.show().unwrap();
        let joined = Rc::new(RefCell::new(Vec::new()));
        let keyboard = start_keyboard(&app);
        let (log, keys) = (joined.clone(), keyboard.clone());
        app.on_join_network(move |_| log.borrow_mut().push(keys.borrow().password().0));
        let cancelled = Rc::new(Cell::new(0));
        let count = cancelled.clone();
        app.on_cancel_network(move || count.set(count.get() + 1));
        let finger = Finger { app, time };

        every_key_types_what_it_shows(&finger);
        delete_repeats_while_it_is_held(&finger);
        connect_starts_one_attempt(&finger, &joined, &cancelled);
        nobody_is_sent_away_while_typing(&finger);
        a_tap_never_opens_another_network(&finger);
        a_second_finger_never_costs_a_letter(&finger);
        an_open_network_is_joined_from_its_question(&finger);
    }

    const SHIFT: (f32, f32) = (80.0, 446.0);
    const DELETE: (f32, f32) = (940.0, 446.0);
    const NUMBERS: (f32, f32) = (80.0, 546.0);
    const SPACE: (f32, f32) = (435.0, 546.0);
    const CONNECT: (f32, f32) = (865.0, 546.0);

    fn every_key_types_what_it_shows(finger: &Finger) {
        finger.open(Screen::Password);
        let app = &finger.app;
        let mut all = String::new();
        for way in [&[][..], &[SHIFT, SHIFT], &[NUMBERS], &[NUMBERS, SHIFT]] {
            app.invoke_clear_password();
            app.invoke_show_password(true);
            for (x, y) in way {
                finger.tap(*x, *y);
            }
            let mut expected = String::new();
            // Without any pause, as fast as fingers never are.
            for (row, y) in [
                (app.get_top_keys(), 246.0),
                (app.get_middle_keys(), 346.0),
                (app.get_bottom_keys(), 446.0),
            ] {
                let first = 512.0 - (row.row_count() as f32 - 1.0) * 101.0 / 2.0;
                for (n, key) in row.iter().enumerate() {
                    finger.tap(first + n as f32 * 101.0, y);
                    expected.push_str(&key);
                }
            }
            finger.tap(SPACE.0, SPACE.1);
            expected.push(' ');
            assert_eq!(app.get_password(), expected);
            all.push_str(&expected);
        }
        for wanted in ' '..='~' {
            assert!(all.contains(wanted), "{wanted}");
        }
        app.invoke_show_password(false);
        assert!(app.get_password().chars().all(|c| c == '•'));
    }

    fn delete_repeats_while_it_is_held(finger: &Finger) {
        finger.open(Screen::Password);
        finger.app.invoke_clear_password();
        finger.app.invoke_type_key("0123456789".into());
        let length = || finger.app.get_password().chars().count();
        finger.tap(DELETE.0, DELETE.1);
        assert_eq!(length(), 9);
        finger.down(DELETE.0, DELETE.1);
        assert_eq!(length(), 8);
        finger.wait(Duration::from_millis(400));
        assert_eq!(length(), 8);
        finger.wait(Duration::from_millis(400));
        assert!((4..=7).contains(&length()), "{}", length());
        finger.up(DELETE.0, DELETE.1);
        let left = length();
        finger.wait(Duration::from_secs(2));
        assert_eq!(length(), left);
    }

    fn connect_starts_one_attempt(
        finger: &Finger,
        joined: &RefCell<Vec<String>>,
        cancelled: &Cell<u32>,
    ) {
        finger.open(Screen::Password);
        finger.app.invoke_clear_password();
        finger.app.invoke_type_key("1234567".into());
        finger.tap(CONNECT.0, CONNECT.1);
        assert!(joined.borrow().is_empty());
        finger.app.invoke_type_key("8".into());
        for _ in 0..3 {
            finger.tap(CONNECT.0, CONNECT.1);
        }
        assert_eq!(*joined.borrow(), ["12345678"]);
        assert_eq!(cancelled.get(), 0);
        // It failed, and what was typed is still there.
        finger.app.set_wifi_busy(false);
        assert_eq!(finger.app.get_password().chars().count(), 8);
        // Leaving takes it away.
        finger.tap(90.0, 36.0);
        finger.wait(Duration::from_millis(20));
        assert_eq!(finger.app.get_screen(), Screen::Wifi);
        assert_eq!(finger.app.get_password(), "");
        assert_eq!(cancelled.get(), 1);
    }

    fn nobody_is_sent_away_while_typing(finger: &Finger) {
        let minutes = |minutes: u64| finger.wait(Duration::from_secs(60 * minutes));
        finger.open(Screen::Wifi);
        minutes(1);
        assert_eq!(finger.app.get_screen(), Screen::Wifi);
        finger.app.set_wifi_busy(true);
        minutes(5);
        assert_eq!(finger.app.get_screen(), Screen::Wifi);
        finger.app.set_wifi_busy(false);
        minutes(3);
        assert_eq!(finger.app.get_screen(), Screen::Player);

        finger.open(Screen::Password);
        finger.tap(SPACE.0, SPACE.1);
        minutes(9);
        assert_eq!(finger.app.get_screen(), Screen::Password);
        minutes(2);
        assert_eq!(finger.app.get_screen(), Screen::Player);
        assert_eq!(finger.app.get_password(), "");
    }

    fn a_tap_never_opens_another_network(finger: &Finger) {
        let app = &finger.app;
        let network = |key: &str| WifiNetwork {
            key: key.into(),
            tap: NetworkTap::Password,
            ..WifiNetwork::default()
        };
        let rows = Rc::new(VecModel::from(vec![network("a"), network("b")]));
        app.set_networks(rows.clone().into());
        app.set_wifi_available(true);
        app.set_wifi_on(true);
        finger.open(Screen::Wifi);
        finger.down(400.0, 228.0);
        finger.wait(Duration::from_millis(200));
        rows.set_row_data(0, network("c"));
        finger.up(400.0, 228.0);
        assert_eq!(app.get_screen(), Screen::Wifi);
        finger.down(400.0, 228.0);
        finger.wait(Duration::from_millis(200));
        finger.up(400.0, 228.0);
        assert_eq!(app.get_screen(), Screen::Password);
        assert_eq!(app.get_network().key, "c");
    }

    fn a_second_finger_never_costs_a_letter(finger: &Finger) {
        use i_slint_core::{
            input::TouchPhase::{self, Ended, Started},
            lengths::LogicalPoint,
            platform::InternalEvent,
        };
        let app = &finger.app;
        let touch = |id: i32, (x, y): (f32, f32), phase: TouchPhase| {
            let event = InternalEvent::Touch {
                id,
                position: LogicalPoint::new(x, y),
                phase,
                event_time: None,
                history: Default::default(),
            };
            app.window().dispatch_event(WindowEvent::internal(event));
            finger.wait(Duration::from_millis(30));
        };
        let [q, w, e, r] = [0.0, 1.0, 2.0, 3.0].map(|n| (57.5 + 101.0 * n, 246.0));
        let begin = |possible| {
            finger.open(Screen::Password);
            app.invoke_clear_password();
            app.invoke_show_password(true);
            app.set_password_possible(possible);
            finger.wait(Duration::from_millis(20));
        };
        let typed = |second, first_goes_first: bool| {
            touch(0, q, Started);
            touch(1, second, Started);
            if first_goes_first {
                touch(0, q, Ended);
                touch(1, second, Ended);
            } else {
                touch(1, second, Ended);
                touch(0, q, Ended);
            }
            for key in [e, r] {
                touch(0, key, Started);
                touch(0, key, Ended);
            }
            // Show and Hide have done their work too.
            app.invoke_show_password(true);
            app.get_password()
        };
        begin(false);
        assert_eq!(typed(w, true), "qwer");
        begin(false);
        // Slint never tells about a second finger that goes first.
        assert_eq!(typed(w, false), "qer");
        for (place, second) in [
            ("a gap", (108.0, 246.0)),
            ("the text", (400.0, 112.0)),
            ("the message", (400.0, 172.0)),
            ("Show", (934.0, 112.0)),
            ("Connect", CONNECT),
        ] {
            for possible in [false, true] {
                begin(possible);
                // The screen would show "Connecting…" now.
                app.on_join_network(|_| {});
                touch(0, q, Started);
                app.set_password_possible(possible);
                touch(1, second, Started);
                touch(0, q, Ended);
                app.set_password_possible(possible);
                touch(1, (300.0, 172.0), Ended);
                touch(0, e, Started);
                touch(0, e, Ended);
                app.invoke_show_password(true);
                assert_eq!(app.get_password(), "qe", "{place} {possible}");
            }
        }

        // Back leaves the page, and the next one begins from scratch.
        begin(false);
        touch(0, q, Started);
        touch(1, (90.0, 36.0), Started);
        touch(0, q, Ended);
        touch(1, (90.0, 36.0), Ended);
        assert_eq!(app.get_screen(), Screen::Wifi);
        begin(false);
        touch(0, w, Started);
        touch(0, w, Ended);
        assert_eq!(app.get_password(), "w");
    }

    fn an_open_network_is_joined_from_its_question(finger: &Finger) {
        let app = &finger.app;
        let pressed = Rc::new(RefCell::new(Vec::new()));
        let log = pressed.clone();
        app.on_connect_network(move |_| log.borrow_mut().push("connect"));
        let log = pressed.clone();
        app.on_join_open_network(move |_| log.borrow_mut().push("join open"));
        let network = WifiNetwork {
            key: "a".into(),
            tap: NetworkTap::Confirm,
            ..WifiNetwork::default()
        };
        app.set_networks(Rc::new(VecModel::from(vec![network])).into());
        finger.open(Screen::Wifi);
        finger.tap(400.0, 228.0);
        assert_eq!(app.get_screen(), Screen::JoinOpen);
        assert!(pressed.borrow().is_empty());
        finger.wait(Duration::from_millis(20));
        finger.tap(708.0, 380.0);
        assert_eq!(*pressed.borrow(), ["join open"]);
    }
}
