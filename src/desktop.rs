//! Leaves the player for the system's desktop, until the next restart.
//!
//! The player and the desktop can't both own the screen, so starting the desktop's service makes
//! systemd stop the player. Nothing is remembered: the device starts without the desktop.

use std::{
    io,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender},
    },
    thread,
    time::Duration,
};

use crate::library::Change;

/// How long saving may take. After that the desktop is worth more, because this may be the only
/// way to find out what is wrong.
const SAVING: Duration = Duration::from_secs(3);
/// systemd gives the player 10 s to stop. If it still runs then, nothing is going to happen.
const STOPPING: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Desktop {
    save: Sender<Change>,
    /// Says when everything is saved.
    saved: Arc<Mutex<Receiver<()>>>,
}

impl Desktop {
    pub fn new(save: Sender<Change>, saved: Receiver<()>) -> Self {
        Self {
            save,
            saved: Arc::new(Mutex::new(saved)),
        }
    }

    /// Saves what is left to save and then opens the desktop with `start`. When that works, the
    /// app is stopped meanwhile, so `failed` is only called if the player stays.
    pub fn open(
        &self,
        start: impl FnOnce() -> io::Result<()> + Send + 'static,
        failed: impl FnOnce() + Send + 'static,
    ) {
        let desktop = self.clone();
        thread::spawn(move || {
            if !desktop.save_all() {
                eprintln!("desktop: not everything may be saved");
            }
            match start() {
                Ok(()) => {
                    println!("desktop: starting");
                    thread::sleep(STOPPING);
                    eprintln!("desktop: the player was not stopped");
                }
                Err(error) => eprintln!("desktop: {error}"),
            }
            failed();
        });
    }

    /// Saves what is left to save. Returns whether there was an answer in time.
    pub fn save_all(&self) -> bool {
        let Ok(saved) = self.saved.lock() else {
            return false;
        };
        // An answer that came too late last time.
        while saved.try_recv().is_ok() {}
        self.save.send(Change::Flush).is_ok() && saved.recv_timeout(SAVING).is_ok()
    }
}

/// Asks systemd to start the desktop. The system has to allow that, see
/// `deploy/50-pi-music-desktop.rules`.
#[cfg(target_os = "linux")]
pub fn start() -> io::Result<()> {
    use zbus::blocking::connection::Builder;

    // Another service is refused, which a test may want to see.
    let service = std::env::var("PI_MUSIC_DESKTOP").unwrap_or("lightdm.service".into());
    Builder::system()
        .and_then(|builder| builder.method_timeout(Duration::from_secs(5)).build())
        .and_then(|connection| {
            connection.call_method(
                Some("org.freedesktop.systemd1"),
                "/org/freedesktop/systemd1",
                Some("org.freedesktop.systemd1.Manager"),
                "StartUnit",
                &(service.as_str(), "replace"),
            )
        })
        .map(|_| ())
        .map_err(|error| io::Error::other(error.to_string()))
}

/// There is nothing to leave for. Pretends to try.
#[cfg(not(target_os = "linux"))]
pub fn start() -> io::Result<()> {
    thread::sleep(Duration::from_secs(1));
    Err(io::Error::other("only the player itself has one"))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn choices_are_saved_before_the_desktop_opens() {
        let (save, changes) = mpsc::channel();
        let (done, saved) = mpsc::channel();
        let desktop = Desktop::new(save, saved);
        // From an earlier attempt.
        done.send(()).unwrap();
        let (tell, steps) = mpsc::channel();
        let (started, failed) = (tell.clone(), tell.clone());
        desktop.open(
            move || {
                started.send("started").unwrap();
                Err(io::Error::other("refused"))
            },
            move || failed.send("failed").unwrap(),
        );
        let wait = Duration::from_secs(10);
        assert_eq!(changes.recv_timeout(wait), Ok(Change::Flush));
        thread::sleep(Duration::from_millis(100));
        tell.send("saved").unwrap();
        done.send(()).unwrap();
        for step in ["saved", "started", "failed"] {
            assert_eq!(steps.recv_timeout(wait), Ok(step));
        }
    }
}
