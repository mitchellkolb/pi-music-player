//! What the app and the system have to agree on: that it is up, and how many files it may open.

use std::{env, io, mem::MaybeUninit, os::unix::net::UnixDatagram};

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

/// Slint doesn't close the file of an input device that goes away, such as the buttons of a
/// Bluetooth speaker. The usual limit of 1,024 open files could be reached after months, so this
/// raises it as far as the system allows.
pub fn allow_many_files() {
    let mut limit = MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: the pointer is valid during both calls, and the limit is only read if the first
    // call has filled it in.
    let result = unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) == 0 {
            let limit = limit.assume_init_mut();
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, limit)
        } else {
            -1
        }
    };
    if result != 0 {
        eprintln!("open files: {}", io::Error::last_os_error());
    }
}
