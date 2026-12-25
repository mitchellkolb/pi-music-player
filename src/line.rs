//! Keeps a connection to one of the system's services.

use std::{
    io,
    time::{Duration, Instant},
};

pub const RETRY: Duration = Duration::from_secs(2);

/// A connection that is made again when it breaks.
pub struct Line<T: ?Sized> {
    name: &'static str,
    pub open: Option<Box<T>>,
    /// When to look what there is.
    pub look_at: Option<Instant>,
    trouble: String,
}

impl<T: ?Sized> Line<T> {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            open: None,
            look_at: Some(Instant::now()),
            trouble: String::new(),
        }
    }

    pub fn changed(&mut self, gather: Duration) {
        // Without a connection there is nothing to look at before the next attempt.
        if self.open.is_some() {
            self.look_at.get_or_insert(Instant::now() + gather);
        }
    }

    /// Does something with the connection. `None` means that it doesn't work now.
    pub fn with<R>(
        &mut self,
        connect: impl FnOnce() -> io::Result<Box<T>>,
        action: impl FnOnce(&mut T) -> io::Result<R>,
    ) -> Option<R> {
        let result = match &mut self.open {
            Some(open) => action(open),
            None => connect().and_then(|open| action(self.open.insert(open))),
        };
        result
            .inspect(|_| self.trouble.clear())
            .map_err(|error| {
                let error = error.to_string();
                if self.trouble != error {
                    println!("{}: {error}", self.name);
                    self.trouble = error;
                }
                self.open = None;
                self.look_at = Some(Instant::now() + RETRY);
            })
            .ok()
    }

    pub fn is_due(&mut self, now: Instant) -> bool {
        self.look_at.take_if(|at| *at <= now).is_some()
    }
}
