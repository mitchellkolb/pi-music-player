mod account;
mod audio;
mod bluetooth;
mod check;
mod chooser;
mod clock;
mod desktop;
#[cfg(test)]
mod fake_site;
mod favorites;
mod joiner;
mod keeper;
mod keyboard;
mod library;
mod line;
mod marks;
mod missing;
mod network;
mod online;
mod player;
mod playlist;
mod program;
#[cfg(target_os = "linux")]
mod pulse;
mod relay;
mod rescue;
mod shelf;
mod site;
mod song;
mod speaker;
mod storage;
mod stream;
mod systemd;
#[cfg(test)]
mod testing;
mod text;
mod update;
mod volume;
mod wifi;

use std::{
    cell::RefCell,
    env,
    error::Error,
    fs, mem,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use account::{Login, Private};
use desktop::Desktop;
use joiner::End;
use keeper::News;
use keyboard::{Keyboard, Layer, Purpose, Shift, Special};
use player::{Controls, Event, Notice, Origin};
use playlist::{Entry, List, Tap};
use relay::State;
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
/// In bytes. Anything larger takes the Pi a while to decode.
const LARGE_PICTURE: usize = 300 * 1024;

fn main() -> Result<(), Box<dyn Error>> {
    let version: Version = env!("CARGO_PKG_VERSION").parse()?;
    println!("pi-music-player {version} starting");
    systemd::allow_many_files();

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

    let keyboard = start_keyboard(&app);
    start_music(&app, &keyboard);
    start_wifi(&app, keyboard);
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
fn start_music(app: &App, keyboard: &Rc<RefCell<Keyboard>>) {
    let (save, changes) = mpsc::channel();
    let (site, inbox) = online::prepare();

    let weak = app.as_weak();
    let show_level = move |level| {
        let _ = weak.upgrade_in_event_loop(move |app| app.set_volume(level));
    };
    let volume = volume::start(show_level, save.clone());

    let data = env::var_os("PI_MUSIC_DATA").map_or_else(|| DATA.into(), PathBuf::from);
    let songs = env::var_os("PI_MUSIC_SONGS").map_or_else(|| data.join("songs"), PathBuf::from);
    let (flushed, saved) = mpsc::channel();
    let desktop = Desktop::new(save.clone(), saved);
    let unsaved = Arc::new(AtomicBool::new(false));
    let rescue = start_rescue(app, &data, desktop.clone(), unsaved.clone());

    let mut show_event = start_screen(app);
    let show_event = move |event| match event {
        Event::Sound(sound) => rescue.sound(sound),
        event => show_event(event),
    };
    let controls = player::start(audio::open, show_event, save.clone(), {
        let site = site.clone();
        move |say| site.say(say)
    });
    let speaker = start_speaker(app, save.clone());
    start_lists(app, controls.clone());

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

    // Whatever is tapped on the screen is newer than what was saved.
    let chosen = Arc::new(AtomicBool::new(false));
    let (buttons, switch, changed, keep) =
        (controls.clone(), site.clone(), chosen.clone(), save.clone());
    app.on_choose_offline_only(move |on| {
        changed.store(true, Ordering::Relaxed);
        buttons.offline_only(on);
        switch.press(online::Press::OfflineOnly(on));
        let _ = keep.send(library::Change::OfflineOnly(on));
    });
    start_account(app, &site, keyboard);
    let setup = online::Setup {
        private: Private::find(),
        songs: songs.clone(),
        keep_free: env::var("PI_MUSIC_KEEP_FREE")
            .ok()
            .and_then(|bytes| bytes.parse().ok())
            .unwrap_or(storage::NEARLY_FULL),
        controls: controls.clone(),
        save: save.clone(),
    };
    let weak = app.as_weak();
    let mut reminder = start_reminder(app, &site);
    online::start(&site, inbox, setup, move |news| match news {
        online::Show::Account(view) => {
            let _ = weak.upgrade_in_event_loop(move |app| show_account(&app, view));
        }
        online::Show::Full(full) => reminder(full),
    });
    start_desktop(app, desktop, desktop::start);
    let weak = app.as_weak();
    let storage = storage::start(songs.clone(), move |space| {
        let _ = weak.upgrade_in_event_loop(move |app| show_space(&app, space));
    });
    let space = storage.clone();
    let keep = save.clone();
    app.on_remove_dislikes(move |on| {
        let _ = keep.send(library::Change::RemoveDisliked(on));
    });
    app.on_look_at_storage(move || storage.look());
    let listener = check::start(save.clone());
    let weak = app.as_weak();
    thread::spawn(move || {
        let report = |news| match news {
            News::Settings(settings) => {
                controls.start_with(settings.list, settings.shuffle);
                volume.start_with(settings.volume);
                speaker.start_with(settings.sound);
                if !chosen.load(Ordering::Relaxed) {
                    let on = settings.offline_only;
                    controls.offline_only(on);
                    site.press(online::Press::OfflineOnly(on));
                    let _ = weak.upgrade_in_event_loop(move |app| app.set_offline_only(on));
                }
            }
            News::Found(number, songs) => site.found(number, songs),
            News::Restorable(number, song) => site.restorable(number, song),
            News::Missing(number, song) => site.missing(number, song),
            News::Check(path) => {
                let _ = listener.send(path);
            }
            News::Songs(songs, taps) => {
                let count = songs.iter().filter(|song| !song.gone).count();
                let count = storage::songs(count);
                controls.songs(songs, taps);
                let _ = weak.upgrade_in_event_loop(move |app| app.set_songs_count(count.into()));
            }
            News::Size(size) => {
                let size = storage::size(size);
                let _ = weak.upgrade_in_event_loop(move |app| app.set_songs_size(size.into()));
            }
            News::Dislikes(dislikes) => {
                space.look();
                let _ = weak.upgrade_in_event_loop(move |app| show_dislikes(&app, dislikes));
            }
            News::Flushed => {
                let _ = flushed.send(());
            }
            News::Saved(saved) => {
                unsaved.store(!saved, Ordering::Relaxed);
                let _ = weak.upgrade_in_event_loop(move |app| app.set_unsaved(!saved));
            }
        };
        if let Err(error) = keeper::run(songs, data.join("library.db"), &changes, report) {
            eprintln!("library: {error}");
        }
    });
}

/// Watches whether the sound system still answers. If it hangs, the device restarts.
fn start_rescue(
    app: &App,
    data: &Path,
    desktop: Desktop,
    unsaved: Arc<AtomicBool>,
) -> rescue::Rescue {
    let weak = app.as_weak();
    let tools = rescue::Tools {
        probe: rescue::probe,
        save: move || desktop.save_all(),
        unsaved: move || unsaved.load(Ordering::Relaxed),
        announce: move |on| {
            let _ = weak.upgrade_in_event_loop(move |app| app.set_restarting(on));
        },
        restart: rescue::restart_device,
    };
    let rescue = rescue::start(data, tools);
    let touched = rescue.clone();
    app.on_touched(move || touched.touched());
    let updating = rescue.clone();
    app.on_update_changed(move |on| updating.updating(on));
    rescue
}

/// Connects the pages for the account of the music site. What is typed is held here only until
/// it is confirmed or given up.
fn start_account(app: &App, site: &online::Online, keyboard: &Rc<RefCell<Keyboard>>) {
    let typed = Rc::new(RefCell::new(None::<Login>));
    let (weak, keys, login) = (app.as_weak(), keyboard.clone(), typed.clone());
    app.on_email_typed(move || {
        if let Some(app) = weak.upgrade() {
            let email = keys.borrow().text(true);
            app.set_new_email(email.as_str().into());
            let password = String::new();
            *login.borrow_mut() = Some(Login { email, password });
        }
    });
    let (keys, login) = (keyboard.clone(), typed.clone());
    app.on_password_typed(move || {
        if let Some(login) = login.borrow_mut().as_mut() {
            login.password = keys.borrow().text(true);
        }
    });
    let (buttons, login) = (site.clone(), typed.clone());
    app.on_enter_account(move || {
        if let Some(login) = login.take().filter(|login| !login.password.is_empty()) {
            buttons.press(online::Press::Enter(login));
        }
    });
    let buttons = site.clone();
    app.on_try_account(move || buttons.press(online::Press::TryOnce));
    let buttons = site.clone();
    app.on_use_original_account(move || buttons.press(online::Press::UseOriginal));
}

/// Shows the message about a full card again and again, but not too often. Returns what has to
/// be called with every look at the card.
fn start_reminder(app: &App, site: &online::Online) -> impl FnMut(bool) + use<> {
    let reminder = Arc::new(Mutex::new(storage::Reminder::default()));
    // It is only held for a moment, and never while something can go wrong.
    let with = |reminder: &Mutex<storage::Reminder>,
                act: &mut dyn FnMut(&mut storage::Reminder)| {
        if let Ok(mut reminder) = reminder.lock() {
            act(&mut reminder);
        }
    };
    let known = reminder.clone();
    app.on_no_room_read(move || with(&known, &mut |reminder| reminder.read(Instant::now())));
    let (known, buttons) = (reminder.clone(), site.clone());
    app.on_look_for_room(move || {
        with(&known, &mut |reminder| {
            if reminder.is_due(Instant::now()) {
                buttons.press(online::Press::LookForRoom);
            }
        });
    });
    let weak = app.as_weak();
    move |full| {
        let mut show = false;
        with(&reminder, &mut |reminder| {
            show = reminder.heard(full, Instant::now());
        });
        if show || !full {
            let _ = weak.upgrade_in_event_loop(move |app| app.set_no_room(show));
        }
    }
}

fn show_account(app: &App, view: online::View) {
    let state = match view.state {
        _ if view.unsaved => "This can't be saved on the device, so nothing has changed.",
        State::NoLogin if view.unreadable => {
            "The account that was entered can't be read any more. Please enter it again."
        }
        State::NoLogin => "Without an account, the player plays the songs on this device.",
        State::OfflineOnly => "It isn't used now, because Offline only is switched on.",
        State::Trying => "Signing in…",
        State::Online => "This account works.",
        State::Away => {
            "The online music can't be reached at the moment. The player tries again by itself."
        }
        State::Refused => {
            "The email or the password isn't right. So that the account doesn't get locked, the \
             player doesn't try again by itself. Please enter both again."
        }
        State::Lost => {
            "The player can't tell any more whether this account was refused before. So that it \
             doesn't get locked, the player only tries it once you allow it."
        }
        State::Unclear => {
            "Signing in doesn't work at the moment. The player tries again later by itself."
        }
    };
    app.set_account_available(view.available);
    app.set_account_email(view.email.into());
    app.set_account_has_original(view.has_original);
    app.set_account_needs_try(view.state == State::Lost);
    app.set_account_state(state.into());
}

/// Connects the pages with the liked and the disliked songs.
fn start_lists(app: &App, controls: Controls) {
    let (weak, buttons) = (app.as_weak(), controls.clone());
    app.on_list_songs(move |disliked| {
        if let Some(app) = weak.upgrade() {
            app.set_songs_listed(false);
            buttons.show(if disliked { Tap::Disliked } else { Tap::Liked });
        }
    });
    let weak = app.as_weak();
    app.on_close_songs(move || {
        if let Some(app) = weak.upgrade() {
            app.set_songs_listed(false);
            app.set_listed_songs(ModelRc::default());
        }
    });
    let weak = app.as_weak();
    app.on_tap_listed_song(move |n| {
        let Some(app) = weak.upgrade() else { return };
        let songs = app.get_listed_songs();
        let Some(mut song) = songs.row_data(n as usize) else {
            return;
        };
        song.off = !song.off;
        let tap = match app.get_screen() {
            _ if song.off => Tap::Neither,
            Screen::Disliked => Tap::Disliked,
            _ => Tap::Liked,
        };
        controls.put(song.key.as_str().into(), tap);
        // Only this row changes, and it stays where it is.
        songs.set_row_data(n as usize, song);
    });
}

fn listed(song: Entry) -> ListedSong {
    ListedSong {
        key: song.path.to_string_lossy().as_ref().into(),
        title: song.title.into(),
        artist: song.artist.into(),
        off: false,
    }
}

fn show_space(app: &App, space: Option<storage::Space>) {
    let text = |bytes: fn(storage::Space) -> u64| {
        space.map_or_else(String::new, |space| storage::size(bytes(space)))
    };
    app.set_free_space(text(|space| space.free).into());
    app.set_used_space(text(|space| space.used).into());
    app.set_used_share(space.map_or(0.0, storage::Space::used_share));
    app.set_nearly_full(space.is_some_and(storage::Space::is_nearly_full));
}

fn show_dislikes(app: &App, dislikes: library::Dislikes) {
    let some = |count: usize, text: String| if count > 0 { text } else { String::new() };
    let count = |count| some(count, storage::songs(count));
    let size = storage::size(dislikes.size);
    let removable = format!("{}, {size}", storage::songs(dislikes.removable));
    app.set_dislikes_removed(dislikes.on);
    app.set_dislikes_leaving(count(dislikes.leaving).into());
    app.set_dislikes_removable(some(dislikes.removable, removable).into());
}

/// Connects the button that opens the desktop.
fn start_desktop(
    app: &App,
    desktop: Desktop,
    start: impl Fn() -> std::io::Result<()> + Clone + Send + 'static,
) {
    let weak = app.as_weak();
    app.on_open_desktop(move || {
        println!("desktop: wanted");
        let weak = weak.clone();
        desktop.open(start.clone(), move || {
            let _ = weak.upgrade_in_event_loop(|app| {
                app.set_leaving(false);
                app.set_leaving_message("The desktop can't be opened.".into());
            });
        });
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
fn start_wifi(app: &App, keyboard: Rc<RefCell<Keyboard>>) {
    app.set_networks(ModelRc::new(VecModel::<WifiNetwork>::default()));
    let weak = app.as_weak();
    let wifi = wifi::start(move |view, end| {
        let view = view.clone();
        let _ = weak.upgrade_in_event_loop(move |app| show_wifi(&app, view, end));
    });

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
            joiner::Tap::Nothing => NetworkTap::Nothing,
            joiner::Tap::Connect => NetworkTap::Connect,
            joiner::Tap::Password => NetworkTap::Password,
            joiner::Tap::Confirm => NetworkTap::Confirm,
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
    let keys = change.clone();
    app.on_clear_password(move || {
        keys(&|app, keyboard| {
            *keyboard = Keyboard::default();
            app.set_password_readable(false);
        });
    });
    app.on_begin_typing(move |what| {
        change(&|app, keyboard| {
            *keyboard = Keyboard::new(match what {
                Typing::Wifi => Purpose::WiFi,
                Typing::Email => Purpose::Email,
                Typing::Password => Purpose::Password,
            });
            app.set_password_readable(what == Typing::Email);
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

/// Shows what the player reports. Large pictures and late ones are decoded on a thread of
/// their own, because they could take longer than the speaker has sound for.
fn start_screen(app: &App) -> impl FnMut(Event) + Send + 'static {
    let (sender, pictures) = mpsc::channel::<(PathBuf, Box<[u8]>)>();
    let weak = app.as_weak();
    thread::spawn(move || {
        while let Ok(mut latest) = pictures.recv() {
            while let Ok(later) = pictures.try_recv() {
                latest = later;
            }
            let (path, data) = latest;
            let picture = decode_artwork(&data);
            let _ = weak.upgrade_in_event_loop(move |app| {
                // The next song may have started in the meantime.
                if app.get_song().as_str() == path.to_string_lossy() {
                    show_artwork(&app, picture);
                }
            });
        }
    });
    let weak = app.as_weak();
    move |mut event| {
        let late = match &mut event {
            Event::Artwork(path, data) => Some((mem::take(path), mem::take(data))),
            Event::Song { path, artwork, .. } => artwork
                .take_if(|data| data.len() > LARGE_PICTURE)
                .map(|data| (path.clone(), data)),
            _ => None,
        };
        if !matches!(event, Event::Artwork(..)) {
            let _ = weak.upgrade_in_event_loop(show(event));
        }
        if let Some(late) = late {
            // The other end only stops when the whole app does.
            let _ = sender.send(late);
        }
    }
}

fn show_artwork(app: &App, picture: Option<SharedPixelBuffer<Rgb8Pixel>>) {
    app.set_has_artwork(picture.is_some());
    app.set_artwork(picture.map(slint::Image::from_rgb8).unwrap_or_default());
}

/// Prepares what the screen should show. Small pictures are decoded here, on the player's
/// thread, so that they show together with their song.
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
                show_artwork(&app, picture);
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

        Event::Origin(origin) => Box::new(move |app| {
            let (online, text) = match origin {
                Origin::Device => (false, "Playing from this device"),
                Origin::Site => (true, "Playing online"),
                Origin::SiteNew => (true, "Downloading a new song"),
                Origin::SiteSaved => (true, "New song saved on this device"),
                Origin::SiteEnds => (false, "Playing the rest of this song"),
            };
            app.set_online(online);
            app.set_origin(text.into());
        }),
        // `start_screen` has these pictures decoded, and only `rescue` listens to the other.
        Event::Artwork(..) | Event::Sound(_) => Box::new(|_| {}),
        Event::Disliked => Box::new(|app| app.invoke_offer_undo()),
        Event::List(list) => Box::new(move |app| app.set_liked_list(list == List::Liked)),
        Event::Shuffle(shuffle) => Box::new(move |app| app.set_shuffle(shuffle)),
        Event::NoLikedSongs => Box::new(|app| {
            app.invoke_show_message("You have no liked songs, so all songs are playing.".into());
        }),
        Event::Counts(counts) => Box::new(move |app| {
            let text = |count| match count {
                0 => "None".into(),
                count => storage::songs(count).into(),
            };
            app.set_has_music(counts.is_some());
            app.set_liked_count(counts.map(|now| text(now.liked)).unwrap_or_default());
            app.set_disliked_count(counts.map(|now| text(now.disliked)).unwrap_or_default());
        }),
        Event::Listed(tap, songs) => {
            let songs: Vec<ListedSong> = songs.into_iter().map(listed).collect();
            Box::new(move |app| {
                let wanted = match app.get_screen() {
                    Screen::Liked => Some(Tap::Liked),
                    Screen::Disliked => Some(Tap::Disliked),
                    _ => None,
                };
                // Somebody may have moved on already, or tapped a song of an earlier answer.
                let open = !app.get_songs_listed() || app.get_listed_songs().row_count() == 0;
                if wanted == Some(tap) && open {
                    app.set_listed_songs(ModelRc::new(VecModel::from(songs)));
                    app.set_songs_listed(true);
                }
            })
        }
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
    use std::{cell::Cell, io, sync::Mutex};

    use i_slint_core::{
        input::TouchPhase::{self, Ended, Moved, Started},
        lengths::LogicalPoint,
        platform::InternalEvent,
    };
    use slint::{
        EventLoopError, ModelTracker,
        platform::{
            EventLoopProxy, Platform, PointerEventButton, WindowAdapter, WindowEvent,
            software_renderer::MinimalSoftwareWindow,
        },
    };

    use super::*;
    use crate::testing::{Folder, Mp3};

    #[test]
    fn artwork_is_decoded_or_left_out() {
        let picture = decode_artwork(testing::JPEG).unwrap();
        assert_eq!((picture.width(), picture.height()), (32, 24));
        assert!(decode_artwork(b"").is_none());
        assert!(decode_artwork(&testing::JPEG[..100]).is_none());
    }

    /// A screen that nobody sees, with a clock that only moves when the test says so.
    struct Screenless(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>, Queue);

    /// What other threads want to do on the screen.
    #[derive(Clone, Default)]
    struct Queue(Arc<Mutex<Vec<Job>>>);

    type Job = Box<dyn FnOnce() + Send>;

    impl EventLoopProxy for Queue {
        fn quit_event_loop(&self) -> Result<(), EventLoopError> {
            Ok(())
        }

        fn invoke_from_event_loop(
            &self,
            event: Box<dyn FnOnce() + Send>,
        ) -> Result<(), EventLoopError> {
            self.0.lock().unwrap().push(event);
            Ok(())
        }
    }

    impl Platform for Screenless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }

        fn duration_since_start(&self) -> Duration {
            self.1.get()
        }

        fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
            Some(Box::new(self.2.clone()))
        }
    }

    struct Finger {
        app: App,
        time: Rc<Cell<Duration>>,
        queue: Queue,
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

        /// One of several fingers, as the touchscreen reports them.
        fn touch(&self, id: i32, (x, y): (f32, f32), phase: TouchPhase) {
            let event = InternalEvent::Touch {
                id,
                position: LogicalPoint::new(x, y),
                phase,
                event_time: None,
                history: Default::default(),
            };
            let window = self.app.window();
            window.dispatch_event(WindowEvent::internal(event));
        }

        /// Drags upwards in small steps and lets go, after which the list may go on moving.
        fn swipe(&self, (x, y): (f32, f32), distance: f32, time: u64) {
            self.touch(0, (x, y), Started);
            let steps = time / 10;
            for step in 1..=steps {
                self.wait(Duration::from_millis(10));
                let place = y - distance * step as f32 / steps as f32;
                self.touch(0, (x, place), Moved);
            }
            self.touch(0, (x, y - distance), Ended);
        }

        /// Lets the other threads work until this is the case.
        fn wait_until(&self, what: &str, done: impl Fn(&App) -> bool) {
            let start = Instant::now();
            while !done(&self.app) {
                assert!(start.elapsed() < Duration::from_secs(30), "no {what}");
                thread::sleep(Duration::from_millis(2));
                let events = std::mem::take(&mut *self.queue.0.lock().unwrap());
                events.into_iter().for_each(|event| event());
                self.wait(Duration::from_millis(10));
            }
        }
    }

    /// Everything here shares one screen, because there can only be one.
    #[test]
    fn the_pages_do_what_the_finger_wants() {
        let window = MinimalSoftwareWindow::new(Default::default());
        let time = Rc::new(Cell::new(Duration::ZERO));
        let queue = Queue::default();
        let platform = Screenless(window.clone(), time.clone(), queue.clone());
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
        let finger = Finger { app, time, queue };

        every_key_types_what_it_shows(&finger);
        delete_repeats_while_it_is_held(&finger);
        connect_starts_one_attempt(&finger, &joined, &cancelled);
        nobody_is_sent_away_while_typing(&finger);
        a_tap_never_opens_another_network(&finger);
        a_second_finger_never_costs_a_letter(&finger);
        an_open_network_is_joined_from_its_question(&finger);

        an_account_is_entered_and_confirmed(&finger, &keyboard);
        the_messages_cover_the_player(&finger);
        disliked_songs_are_only_removed_after_a_question(&finger);

        scrolling_the_settings_opens_nothing(&finger);
        the_desktop_takes_a_finger_that_stays_for_three_seconds(&finger);
        a_long_list_reads_only_what_it_shows(&finger);
        a_song_stays_in_its_place_when_it_is_taken_off(&finger);
        scrolling_counts_as_using_a_page(&finger);
        large_and_late_pictures_do_not_hold_up_the_player(&finger);
        the_lists_and_the_player_agree(&finger);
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
        let app = &finger.app;
        let touch = |id, position, phase| {
            finger.touch(id, position, phase);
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

    fn an_account_is_entered_and_confirmed(finger: &Finger, keyboard: &Rc<RefCell<Keyboard>>) {
        let app = &finger.app;
        let (site, inbox) = online::prepare();
        start_account(app, &site, keyboard);
        app.set_account_available(true);
        let next = |screen| {
            finger.tap(CONNECT.0, CONNECT.1);
            finger.wait(Duration::from_millis(20));
            assert_eq!(app.get_screen(), screen);
        };
        let accept = || {
            finger.tap(708.0, 380.0);
            finger.wait(Duration::from_millis(20));
            assert_eq!(app.get_screen(), Screen::Account);
        };
        finger.open(Screen::Account);
        finger.tap(512.0, 368.0);
        finger.wait(Duration::from_millis(20));
        assert_eq!(app.get_screen(), Screen::Email);
        app.invoke_type_key("ann".into());
        // Not an address yet.
        next(Screen::Email);
        finger.tap(296.0, SPACE.1);
        app.invoke_type_key("example".into());
        finger.tap(573.0, SPACE.1);
        app.invoke_type_key("com".into());
        // An address is no secret, so it can be read while it is typed.
        assert_eq!(app.get_password(), "ann@example.com");
        next(Screen::AccountPassword);
        assert_eq!(app.get_password(), "");
        next(Screen::AccountPassword);
        app.invoke_type_key("s e".into());
        assert_eq!(app.get_password(), "•••");
        // Nobody is sent away while typing.
        finger.wait(Duration::from_secs(5 * 60));
        next(Screen::NewAccount);
        assert_eq!(app.get_new_email(), "ann@example.com");
        assert_eq!(app.get_password(), "");
        assert_eq!(inbox.pressed(), [""; 0]);
        accept();
        assert_eq!(inbox.pressed(), ["enter ann@example.com s e"]);

        app.set_account_has_original(true);
        app.set_account_needs_try(true);
        finger.wait(Duration::from_millis(20));
        finger.tap(512.0, 368.0);
        assert_eq!(app.get_screen(), Screen::Account);
        assert_eq!(inbox.pressed(), ["try"]);
        app.set_account_needs_try(false);
        finger.wait(Duration::from_millis(20));
        finger.tap(512.0, 492.0);
        finger.wait(Duration::from_millis(20));
        assert_eq!(app.get_screen(), Screen::OriginalAccount);
        assert_eq!(inbox.pressed(), [""; 0]);
        accept();
        assert_eq!(inbox.pressed(), ["original"]);
    }

    fn the_messages_cover_the_player(finger: &Finger) {
        let app = &finger.app;
        let did = Rc::new(RefCell::new(Vec::new()));
        let log = did.clone();
        app.on_no_room_read(move || log.borrow_mut().push("read"));
        let log = did.clone();
        app.on_touched(move || log.borrow_mut().push("touched"));
        let log = did.clone();
        app.on_next(move || log.borrow_mut().push("next"));
        // Somebody in the settings isn't interrupted.
        finger.open(Screen::Settings);
        app.set_no_room(true);
        finger.tap(512.0, 460.0);
        assert!(!did.borrow().contains(&"read"));
        finger.open(Screen::Player);
        did.borrow_mut().clear();
        for x in [100.0, 512.0, 900.0] {
            finger.tap(x, 300.0);
        }
        assert!(app.get_no_room());
        finger.tap(512.0, 460.0);
        assert!(!app.get_no_room());
        assert_eq!(
            did.borrow().iter().filter(|what| **what == "read").count(),
            1
        );
        assert!(!did.borrow().contains(&"next"));

        // A touch is all it takes to put the restart off.
        app.set_restarting(true);
        finger.wait(Duration::from_millis(20));
        did.borrow_mut().clear();
        finger.tap(300.0, 500.0);
        finger.wait(Duration::from_millis(20));
        assert_eq!(*did.borrow(), ["touched"]);
        app.set_restarting(false);
        finger.wait(Duration::from_millis(20));
    }

    fn disliked_songs_are_only_removed_after_a_question(finger: &Finger) {
        let app = &finger.app;
        let did = Rc::new(RefCell::new(Vec::new()));
        let log = did.clone();
        app.on_remove_dislikes(move |on| log.borrow_mut().push(on));
        let show = |on, leaving, removable| {
            let size = 4_468_149_294;
            show_dislikes(
                app,
                library::Dislikes {
                    on,
                    leaving,
                    removable,
                    size,
                },
            );
        };
        let button = || finger.tap(850.0, 420.0);
        show(false, 0, 531);
        assert_eq!(app.get_dislikes_removable(), "531 songs, 4.5 GB");
        finger.open(Screen::Storage);
        button();
        finger.wait(Duration::from_millis(20));
        assert!(app.get_screen() == Screen::RemoveDisliked);
        // Back changes nothing.
        finger.tap(316.0, 380.0);
        finger.wait(Duration::from_millis(20));
        assert!(app.get_screen() == Screen::Storage);
        assert_eq!(*did.borrow(), [false; 0]);
        button();
        finger.wait(Duration::from_millis(20));
        finger.tap(708.0, 380.0);
        finger.wait(Duration::from_millis(20));
        assert!(app.get_screen() == Screen::Storage);
        assert_eq!(*did.borrow(), [true]);
        // Stopping needs no question.
        show(true, 480, 0);
        button();
        assert_eq!(*did.borrow(), [true, false]);
        // Many new ones have to be agreed to again.
        show(true, 0, 30);
        button();
        finger.wait(Duration::from_millis(20));
        assert!(app.get_screen() == Screen::RemoveDisliked);
        assert_eq!(did.borrow().len(), 2);
        finger.open(Screen::Player);
    }

    const MOMENT: Duration = Duration::from_millis(300);

    fn scrolling_the_settings_opens_nothing(finger: &Finger) {
        let app = &finger.app;
        let toggled = Rc::new(Cell::new(0));
        let count = toggled.clone();
        app.on_choose_shuffle(move |_| count.set(count.get() + 1));
        let begin = || {
            finger.open(Screen::Player);
            finger.tap(964.0, 36.0);
            finger.wait(MOMENT);
            assert_eq!(app.get_screen(), Screen::Settings);
        };
        let untouched = |what: &str| {
            assert_eq!(app.get_screen(), Screen::Settings, "{what}");
            assert_eq!(toggled.get(), 0, "{what}");
        };
        // Every row, slowly and fast, a little and a lot, up and down.
        for y in [144.0, 256.0, 368.0, 480.0, 580.0] {
            for (distance, time) in [
                (30.0, 100),
                (30.0, 400),
                (300.0, 60),
                (300.0, 600),
                (-90.0, 90),
            ] {
                begin();
                finger.swipe((500.0, y), distance, time);
                finger.wait(2 * MOMENT);
                untouched(&format!("{y} {distance} {time}"));
            }
        }

        // A tap that stops a moving list, short or long.
        for time in [30, 300] {
            begin();
            finger.swipe((500.0, 560.0), 120.0, 40);
            finger.wait(Duration::from_millis(50));
            let there = (500.0, 300.0);
            finger.touch(0, there, Started);
            finger.wait(Duration::from_millis(time));
            finger.touch(0, there, Ended);
            untouched("stopping");
        }

        // A finger that has rested for a while before it moves.
        begin();
        finger.touch(0, (500.0, 340.0), Started);
        finger.wait(Duration::from_millis(800));
        for step in 1..=5 {
            finger.touch(0, (500.0, 340.0 + 10.0 * step as f32), Moved);
            finger.wait(Duration::from_millis(20));
        }
        finger.touch(0, (500.0, 390.0), Ended);
        untouched("resting");

        // Taps still work, before and after scrolling, and the way back leads to the same place.
        begin();
        finger.tap(500.0, 368.0);
        assert_eq!(toggled.replace(0), 1);
        for _ in 0..3 {
            finger.swipe((500.0, 560.0), 400.0, 100);
            finger.wait(Duration::from_secs(3));
        }
        for _ in 0..2 {
            finger.tap(500.0, 392.0);
            finger.wait(MOMENT);
            assert_eq!(app.get_screen(), Screen::Update);
            finger.tap(90.0, 36.0);
            finger.wait(MOMENT);
            assert_eq!(app.get_screen(), Screen::Settings);
        }
    }

    /// The middle of the button at the end of the settings.
    const LEAVE: (f32, f32) = (822.0, 516.0);

    fn the_desktop_takes_a_finger_that_stays_for_three_seconds(finger: &Finger) {
        let app = &finger.app;
        let wanted = Rc::new(Cell::new(0));
        let count = wanted.clone();
        app.on_open_desktop(move || count.set(count.get() + 1));
        let seconds = |seconds: f32| finger.wait(Duration::from_secs_f32(seconds));
        finger.open(Screen::Player);
        finger.tap(964.0, 36.0);
        for _ in 0..3 {
            finger.swipe((500.0, 560.0), 400.0, 100);
            seconds(3.0);
        }

        finger.touch(0, LEAVE, Started);
        seconds(2.8);
        finger.touch(0, LEAVE, Ended);
        seconds(4.0);
        assert_eq!(wanted.get(), 0, "too short");

        // Off the button and back, with the finger down all the time.
        for (x, y) in [(600.0, LEAVE.1), (LEAVE.0, 590.0), (LEAVE.0, 440.0)] {
            finger.touch(0, LEAVE, Started);
            seconds(1.0);
            finger.touch(0, (x, y), Moved);
            seconds(0.1);
            finger.touch(0, LEAVE, Moved);
            seconds(4.0);
            finger.touch(0, LEAVE, Ended);
            seconds(4.0);
            assert_eq!(wanted.get(), 0, "slid off to {x} {y}");
        }

        // Another finger anywhere makes it start again.
        for second in [(300.0, 200.0), (800.0, 520.0)] {
            finger.touch(0, LEAVE, Started);
            seconds(2.0);
            finger.touch(1, second, Started);
            seconds(4.0);
            assert_eq!(wanted.get(), 0, "two fingers");
            finger.touch(1, second, Ended);
            seconds(2.0);
            finger.touch(0, LEAVE, Ended);
            seconds(4.0);
            assert_eq!(wanted.get(), 0, "two fingers, one after the other");
        }

        finger.touch(0, LEAVE, Started);
        seconds(3.3);
        assert_eq!(wanted.get(), 1);
        assert!(app.get_leaving());
        // It doesn't happen twice, however long the finger stays.
        seconds(7.0);
        finger.touch(0, LEAVE, Ended);
        finger.touch(0, LEAVE, Started);
        seconds(4.0);
        finger.touch(0, LEAVE, Ended);
        assert_eq!(wanted.get(), 1);
        app.set_leaving(false);
    }

    /// Counts how often a song is read.
    struct Counted {
        songs: VecModel<ListedSong>,
        reads: Cell<usize>,
    }

    impl Model for Counted {
        type Data = ListedSong;

        fn row_count(&self) -> usize {
            self.songs.row_count()
        }

        fn row_data(&self, row: usize) -> Option<ListedSong> {
            self.reads.set(self.reads.get() + 1);
            self.songs.row_data(row)
        }

        fn set_row_data(&self, row: usize, song: ListedSong) {
            self.songs.set_row_data(row, song);
        }

        fn model_tracker(&self) -> &dyn ModelTracker {
            self.songs.model_tracker()
        }
    }

    fn a_long_list_reads_only_what_it_shows(finger: &Finger) {
        let app = &finger.app;
        let song = |n: usize| ListedSong {
            key: n.to_string().into(),
            title: format!("Song {n}").into(),
            ..ListedSong::default()
        };
        let songs = Rc::new(Counted {
            songs: (0..5000).map(song).collect::<Vec<_>>().into(),
            reads: Cell::new(0),
        });
        let tapped = Rc::new(Cell::new(None));
        let row = tapped.clone();
        app.on_tap_listed_song(move |n| row.set(Some(n)));
        finger.open(Screen::Liked);
        app.set_listed_songs(songs.clone().into());
        app.set_songs_listed(true);
        finger.wait(MOMENT);
        finger.tap(882.0, 196.0);
        assert_eq!(tapped.take(), Some(0));
        finger.wait(Duration::from_millis(1500));
        assert!(songs.reads.get() < 200, "{} at first", songs.reads.get());

        // Slowly and exactly, so that it is known which row is where.
        let mut expected = 0;
        for _ in 0..20 {
            finger.touch(0, (300.0, 500.0), Started);
            // The first 8 pixels only show that this isn't a tap.
            for step in 1..=37 {
                finger.wait(Duration::from_millis(10));
                let up = (8.0 + 8.0 * (step - 1) as f32).min(8.0 + 288.0);
                finger.touch(0, (300.0, 500.0 - up), Moved);
            }
            finger.wait(MOMENT);
            finger.touch(0, (300.0, 204.0), Ended);
            finger.wait(MOMENT);
            expected += 3;
            finger.tap(882.0, 196.0);
            assert_eq!(tapped.take(), Some(expected));
            finger.tap(882.0, 196.0 + 3.0 * 96.0);
            assert_eq!(tapped.take(), Some(expected + 3));
            finger.wait(Duration::from_millis(1500));
        }
        let before = songs.reads.get();
        assert!(before < 2000, "{before} after 60 rows");
        songs.set_row_data(expected as usize, song(1));
        finger.wait(MOMENT);
        let reads = songs.reads.get() - before;
        assert!(reads <= 10, "{reads} for one change");
    }

    /// The button of the first song.
    const FIRST: (f32, f32) = (882.0, 196.0);

    fn a_song_stays_in_its_place_when_it_is_taken_off(finger: &Finger) {
        let app = &finger.app;
        let (controls, commands) = Controls::recorded();
        start_lists(app, controls);
        for (screen, tap) in [
            (Screen::Liked, Tap::Liked),
            (Screen::Disliked, Tap::Disliked),
        ] {
            finger.open(Screen::Settings);
            finger.open(screen);
            let songs = ["a", "b"].map(|name| Entry {
                path: name.into(),
                ..Entry::default()
            });
            // An answer for the other page comes too late.
            let other = if tap == Tap::Liked {
                Tap::Disliked
            } else {
                Tap::Liked
            };
            show(Event::Listed(other, Vec::new()))(app.clone_strong());
            assert!(!app.get_songs_listed());
            show(Event::Listed(tap, songs.to_vec()))(app.clone_strong());
            finger.wait(MOMENT);
            let first = || app.get_listed_songs().row_data(0).unwrap();
            for off in [true, false, true] {
                // However often it is tapped in a hurry, the next song isn't touched.
                for _ in 0..4 {
                    finger.tap(FIRST.0, FIRST.1);
                    finger.wait(Duration::from_millis(200));
                }
                assert_eq!((first().key.as_str(), first().off), ("a", off));
                finger.wait(Duration::from_secs(1));
            }
            assert!(!app.get_listed_songs().row_data(1).unwrap().off);
            let put = |tap| format!("Put(\"a\", {tap:?})");
            let expected = [
                format!("Show({tap:?})"),
                put(Tap::Neither),
                put(tap),
                put(Tap::Neither),
            ];
            let done: Vec<_> = commands.try_iter().map(|did| format!("{did:?}")).collect();
            assert_eq!(done, expected);
        }
    }

    fn scrolling_counts_as_using_a_page(finger: &Finger) {
        let app = &finger.app;
        let songs = vec![Entry::default(); 500];
        finger.open(Screen::Settings);
        finger.open(Screen::Liked);
        show(Event::Listed(Tap::Liked, songs))(app.clone_strong());
        for _ in 0..4 {
            finger.wait(Duration::from_secs(80));
            assert_eq!(app.get_screen(), Screen::Liked);
            finger.swipe((300.0, 500.0), 200.0, 50);
        }
        finger.wait(Duration::from_secs(130));
        assert_eq!(app.get_screen(), Screen::Player);
        assert_eq!(app.get_listed_songs().row_count(), 0);
    }

    /// A large picture must not take the time that the player needs for the sound.
    fn large_and_late_pictures_do_not_hold_up_the_player(finger: &Finger) {
        let app = &finger.app;
        let pixels = image::RgbImage::from_fn(3000, 3000, |x, y| {
            image::Rgb([(x * y) as u8, (x ^ y) as u8, (x + y) as u8])
        });
        let mut data = std::io::Cursor::new(Vec::new());
        pixels
            .write_to(&mut data, image::ImageFormat::Jpeg)
            .unwrap();
        let large: Box<[u8]> = data.into_inner().into();
        assert!(large.len() > LARGE_PICTURE);
        let start = Instant::now();
        assert!(decode_artwork(&large).is_some());
        let decoding = start.elapsed();

        let mut show_event = start_screen(app);
        let song = |path: &str, artwork| Event::Song {
            path: path.into(),
            details: song::Details::default(),
            artwork,
            liked: false,
        };
        let start = Instant::now();
        show_event(song("a", Some(large.clone())));
        show_event(Event::Artwork("a".into(), large.clone()));
        assert!(start.elapsed() < decoding / 2);
        finger.wait_until("picture", |app| app.get_has_artwork());
        // One that comes when another song plays is left out.
        show_event(song("b", None));
        show_event(Event::Playing(false));
        finger.wait_until("next song", |app| app.get_song() == "b");
        assert!(!app.get_playing());
        show_event(Event::Artwork("a".into(), large));
        thread::sleep(decoding * 3);
        show_event(Event::Playing(true));
        finger.wait_until("everything before", |app| app.get_playing());
        assert!(!app.get_has_artwork());
        show_event(Event::Artwork("b".into(), testing::JPEG.into()));
        finger.wait_until("small picture", |app| app.get_has_artwork());
    }

    /// The whole way from the screen to the player and back.
    fn the_lists_and_the_player_agree(finger: &Finger) {
        let app = &finger.app;
        let folder = Folder::new("main-lists");
        let songs = ["a", "b", "c"].map(|name| {
            folder.write(name, &Mp3::new().tags(name, "Ann", "").build());
            Entry {
                path: folder.path().join(name),
                title: name.into(),
                ..Entry::default()
            }
        });
        let (save, changes) = mpsc::channel();
        let show_event = start_screen(app);
        let silent = |_| Err(io::Error::other("no speaker"));
        let controls = player::start(silent, show_event, save.clone(), |_| {});
        start_lists(app, controls.clone());
        let buttons = controls.clone();
        app.on_like(move |song| buttons.like(song.as_str().into()));
        let buttons = controls.clone();
        app.on_dislike(move |song| buttons.dislike(song.as_str().into()));
        let buttons = controls.clone();
        app.on_next(move || buttons.next());
        finger.open(Screen::Player);
        controls.songs(songs.to_vec(), 0);
        finger.wait_until("song", |app| app.get_song_title() != "");
        assert_eq!(app.get_liked_count(), "None");

        let titles = |finger: &Finger, screen| {
            finger.open(screen);
            finger.wait_until("list", |app| app.get_songs_listed());
            let songs = app.get_listed_songs();
            songs.iter().map(|song| song.title).collect::<Vec<_>>()
        };
        // Like two songs, one after the other.
        let first = app.get_song_title();
        finger.tap(108.0, 532.0);
        finger.wait_until("like", |app| app.get_liked_count() == "1 song");
        finger.tap(892.0, 396.0);
        finger.wait_until("next song", |app| app.get_song_title() != first);
        let second = app.get_song_title();
        finger.tap(108.0, 532.0);
        finger.wait_until("like", |app| app.get_liked_count() == "2 songs");
        let both = [second.clone(), first.clone()];
        assert_eq!(titles(finger, Screen::Liked), both);

        // Take off the one that is playing.
        finger.wait(MOMENT);
        finger.tap(FIRST.0, FIRST.1);
        finger.wait_until("change", |app| app.get_liked_count() == "1 song");
        assert!(!app.get_liked());
        finger.open(Screen::Settings);
        assert_eq!(titles(finger, Screen::Liked), std::slice::from_ref(&first));

        // Dislike it on the player, and allow it again on the page.
        finger.open(Screen::Player);
        finger.tap(276.0, 532.0);
        finger.wait_until("dislike", |app| app.get_disliked_count() == "1 song");
        assert_eq!(titles(finger, Screen::Disliked), [second]);
        finger.wait(MOMENT);
        finger.tap(FIRST.0, FIRST.1);
        finger.wait_until("change", |app| app.get_disliked_count() == "None");

        // The desktop doesn't open, and the music isn't told anything.
        while changes.try_recv().is_ok() {}
        let (flushed, saved) = mpsc::channel();
        let keeper = thread::spawn(move || {
            let change = changes.recv().unwrap();
            flushed.send(()).unwrap();
            (change, changes.recv_timeout(Duration::from_millis(500)))
        });
        start_desktop(app, Desktop::new(save, saved), || {
            Err(io::Error::other("refused"))
        });
        finger.open(Screen::Settings);
        for _ in 0..3 {
            finger.swipe((500.0, 560.0), 400.0, 100);
            finger.wait(Duration::from_secs(3));
        }
        let song = app.get_song_title();
        finger.touch(0, LEAVE, Started);
        finger.wait(Duration::from_millis(3300));
        assert!(app.get_leaving());
        finger.touch(0, LEAVE, Ended);
        finger.wait_until("refusal", |app| !app.get_leaving());
        assert_eq!(app.get_leaving_message(), "The desktop can't be opened.");
        assert!(app.get_playing());
        assert_eq!(app.get_song_title(), song);
        let (change, more) = keeper.join().unwrap();
        assert_eq!(change, library::Change::Flush);
        assert!(more.is_err());
    }
}
