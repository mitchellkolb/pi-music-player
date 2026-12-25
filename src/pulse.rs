//! Talks to PipeWire through its PulseAudio service, like `audio` does. The library's own client
//! can't set volumes, so this uses the messages underneath it.

use std::{
    ffi::CStr,
    io::{self, BufReader, ErrorKind},
    net::Shutdown,
    os::unix::net::UnixStream,
    thread::{self, JoinHandle},
    time::Duration,
};

use pulseaudio::protocol::{
    self, Command as Message, CommandReply, Prop, ProtocolError, SubscriptionMask,
};

use crate::rescue::Answer;

const PATIENCE: Duration = Duration::from_secs(4);

/// Greets the sound system, as every program does before it can play anything.
pub fn probe() -> Answer {
    // Even a refusal is an answer, and so is a service that isn't running.
    match Connection::open(c"Pi Music Player check").map_err(|error| error.kind()) {
        Err(ErrorKind::WouldBlock | ErrorKind::TimedOut) => Answer::None,
        _ => Answer::Some,
    }
}

/// A connection for requests, and one that reports changes.
pub struct Pulse {
    requests: Connection,
    events: UnixStream,
    listener: JoinHandle<()>,
}

impl Pulse {
    /// `changed` is called after every change of the wanted kind, on a thread of its own, until
    /// it returns false. It is also called once when the connection ends.
    pub fn open(
        name: &CStr,
        wanted: SubscriptionMask,
        changed: impl Fn() -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let requests = Connection::open(name)?;
        let mut events = Connection::open(name)?;
        events.tell(&Message::Subscribe(wanted))?;
        let stream = events.socket.get_ref().try_clone()?;
        stream.set_read_timeout(None)?;
        // Ends when `Pulse` is dropped. Nothing after this can fail.
        let listener = thread::spawn(move || {
            while protocol::read_command_message(&mut events.socket, events.version).is_ok()
                && changed()
            {}
            changed();
        });
        Ok(Self {
            requests,
            events: stream,
            listener,
        })
    }

    pub fn ask<R: CommandReply>(&mut self, message: &Message) -> io::Result<R> {
        self.check()?;
        self.requests.ask(message)
    }

    pub fn tell(&mut self, message: &Message) -> io::Result<()> {
        self.check()?;
        self.requests.tell(message)
    }

    /// Without the listener, changes would go unnoticed.
    fn check(&self) -> io::Result<()> {
        if self.listener.is_finished() {
            return Err(io::Error::other("the audio system closed the connection"));
        }
        Ok(())
    }
}

impl Drop for Pulse {
    fn drop(&mut self) {
        // Ends the listener.
        let _ = self.events.shutdown(Shutdown::Both);
    }
}

struct Connection {
    socket: BufReader<UnixStream>,
    version: u16,
    sent: u32,
}

impl Connection {
    fn open(name: &CStr) -> io::Result<Self> {
        let path = pulseaudio::socket_path_from_env()
            .ok_or_else(|| io::Error::other("the audio system is not running"))?;
        let socket = UnixStream::connect(path)?;
        socket.set_read_timeout(Some(PATIENCE))?;
        socket.set_write_timeout(Some(PATIENCE))?;
        let mut connection = Self {
            socket: BufReader::new(socket),
            version: protocol::MAX_VERSION,
            sent: 0,
        };
        let hello: protocol::AuthReply = connection.ask(&Message::Auth(protocol::AuthParams {
            version: protocol::MAX_VERSION,
            supports_shm: false,
            supports_memfd: false,
            // PipeWire checks the length, but not what is in it.
            cookie: vec![0; 256],
        }))?;
        connection.version = hello.version.min(protocol::MAX_VERSION);
        let mut props = protocol::Props::new();
        props.set(Prop::ApplicationName, name);
        let _: protocol::SetClientNameReply = connection.ask(&Message::SetClientName(props))?;
        Ok(connection)
    }

    fn send(&mut self, message: &Message) -> io::Result<()> {
        self.sent += 1;
        protocol::write_command_message(self.socket.get_mut(), self.sent, message, self.version)
            .map_err(failed)
    }

    fn ask<R: CommandReply>(&mut self, message: &Message) -> io::Result<R> {
        self.send(message)?;
        let (_, reply) =
            protocol::read_reply_message(&mut self.socket, self.version).map_err(failed)?;
        Ok(reply)
    }

    fn tell(&mut self, message: &Message) -> io::Result<()> {
        self.send(message)?;
        protocol::read_ack_message(&mut self.socket).map_err(failed)?;
        Ok(())
    }
}

fn failed(error: ProtocolError) -> io::Error {
    let kind = match &error {
        ProtocolError::Io(error) => error.kind(),
        _ => ErrorKind::Other,
    };
    io::Error::new(kind, error.to_string())
}
