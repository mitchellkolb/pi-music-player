//! Tells systemd that the app is up and still responding.

use std::{env, os::unix::net::UnixDatagram};

/// Sends a status message. Does nothing when systemd is not listening, such as on the Mac.
pub fn notify(message: &str) {
    let Some(path) = env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let result =
        UnixDatagram::unbound().and_then(|socket| socket.send_to(message.as_bytes(), path));
    if let Err(error) = result {
        eprintln!("systemd was not notified: {error}");
    }
}
