mod systemd;
mod update;

use std::{error::Error, fs, path::Path, sync::Arc, thread, time::Duration};

use semver::Version;
use slint::{Timer, TimerMode};
use update::{Outcome, Store};

slint::include_modules!();

/// How long a new version must keep running before it replaces the old one for good.
const TRIAL: Duration = Duration::from_secs(20);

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

    app.run()?;
    println!("stopping");
    Ok(())
}

fn on_ready(app: &App) {
    systemd::notify("READY=1");
    let size = app.window().size();
    println!("ready, window {}x{}", size.width, size.height);
    if let Some(path) = std::env::var_os("PI_MUSIC_SNAPSHOT") {
        match save_snapshot(app.window(), Path::new(&path)) {
            Ok(()) => println!("snapshot saved"),
            Err(error) => eprintln!("snapshot failed: {error}"),
        }
    }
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
    fs::write(path, data)?;
    Ok(())
}
