//! Sends decoded music to the speaker.
//!
//! Samples are always stereo, interleaved, 32-bit floating point.

use std::{io, time::Duration};

/// A place that plays samples at one sample rate.
pub trait Output {
    fn rate(&self) -> u32;
    /// Adds samples to the end of the queue.
    fn push(&mut self, samples: &[f32]);
    /// How much sound is still waiting to be handed over. Fails if the output has stopped working.
    fn queued(&mut self) -> io::Result<Duration>;
    fn set_paused(&mut self, paused: bool) -> io::Result<()>;
    /// Drops everything that hasn't been heard yet.
    fn clear(&mut self) -> io::Result<()>;
    /// Lets everything that was handed over be heard.
    fn drain(&mut self) -> io::Result<()>;
}

#[cfg(target_os = "linux")]
pub use pulse::open;
#[cfg(not(target_os = "linux"))]
pub use silent::open;

fn duration(samples: usize, rate: u32) -> Duration {
    Duration::from_secs_f64(samples as f64 / 2.0 / f64::from(rate))
}

/// Talks to PipeWire through its PulseAudio service. That reaches Bluetooth and wired
/// speakers alike, and needs no system libraries.
#[cfg(target_os = "linux")]
mod pulse {
    use std::{
        collections::VecDeque,
        error::Error,
        future::Future,
        io,
        os::unix::net::UnixStream,
        pin::{Pin, pin},
        sync::{Arc, Mutex, MutexGuard},
        task::{Context, Poll, Wake, Waker},
        thread::{self, Thread},
        time::{Duration, Instant},
    };

    use pulseaudio::{Client, ClientError, PlaybackSource, PlaybackStream, protocol};

    use super::{Output, duration};

    /// Sound held by the audio system. It covers the moment between two songs.
    const SERVER_BUFFER_MS: u32 = 400;
    /// How long the audio system may take to answer.
    const PATIENCE: Duration = Duration::from_secs(4);

    #[derive(Default)]
    struct Queue {
        samples: VecDeque<f32>,
        waiting: Option<Waker>,
    }

    /// The end of the queue that the audio system reads from.
    struct Source(Arc<Mutex<Queue>>);

    impl PlaybackSource for Source {
        fn poll_read(
            self: Pin<&mut Self>,
            context: &mut Context<'_>,
            buffer: &mut [u8],
        ) -> Poll<usize> {
            let mut queue = lock(&self.0);
            // Whole stereo frames only.
            let count = (buffer.len() / 8 * 2).min(queue.samples.len());
            if count == 0 {
                queue.waiting = Some(context.waker().clone());
                return Poll::Pending;
            }
            for (bytes, sample) in buffer
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(queue.samples.drain(..count))
            {
                *bytes = sample.to_le_bytes();
            }
            Poll::Ready(count * 4)
        }
    }

    struct Pulse {
        queue: Arc<Mutex<Queue>>,
        stream: PlaybackStream,
        rate: u32,
        paused: bool,
        /// The queue length when it last changed, to notice an output that stopped listening.
        progress: (usize, Instant),
    }

    /// Plays on the system's default output and moves along whenever that changes.
    ///
    /// Naming an output here would not be reliable. PipeWire lets a stream follow the default
    /// from then on if its named output was the default when it started.
    pub fn open(rate: u32) -> io::Result<Box<dyn Output>> {
        let path = pulseaudio::socket_path_from_env()
            .ok_or_else(|| io::Error::other("the audio system is not running"))?;
        let socket = UnixStream::connect(path)?;
        socket.set_read_timeout(Some(PATIENCE))?;
        // PipeWire wants a cookie of the right length but doesn't check what is in it.
        let client =
            Client::new_unix(c"Pi Music Player", socket, Some([0; 256])).map_err(failed)?;

        let mut props = protocol::Props::new();
        props.set(protocol::Prop::MediaName, c"Music");
        props.set(protocol::Prop::MediaRole, c"music");
        let params = protocol::PlaybackStreamParams {
            sample_spec: protocol::SampleSpec {
                format: protocol::SampleFormat::Float32Le,
                channels: 2,
                sample_rate: rate,
            },
            channel_map: protocol::ChannelMap::stereo(),
            buffer_attr: protocol::stream::BufferAttr {
                target_length: rate * 8 / 1000 * SERVER_BUFFER_MS,
                ..Default::default()
            },
            props,
            ..Default::default()
        };
        let queue = Arc::new(Mutex::new(Queue::default()));
        let stream = wait(client.create_playback_stream(params, Source(queue.clone())))?;
        Ok(Box::new(Pulse {
            queue,
            stream,
            rate,
            paused: false,
            progress: (0, Instant::now()),
        }))
    }

    impl Output for Pulse {
        fn rate(&self) -> u32 {
            self.rate
        }

        fn push(&mut self, samples: &[f32]) {
            let mut queue = lock(&self.queue);
            queue.samples.extend(samples);
            if let Some(waker) = queue.waiting.take() {
                waker.wake();
            }
        }

        fn queued(&mut self) -> io::Result<Duration> {
            // The connection owns the other handle and drops it when it closes.
            if Arc::strong_count(&self.queue) == 1 {
                return Err(io::Error::other("the audio system closed the connection"));
            }
            let length = lock(&self.queue).samples.len();
            if length != self.progress.0 || length == 0 || self.paused {
                self.progress = (length, Instant::now());
            } else if self.progress.1.elapsed() > PATIENCE {
                return Err(io::Error::other("the speaker stopped taking sound"));
            }
            Ok(duration(length, self.rate))
        }

        fn set_paused(&mut self, paused: bool) -> io::Result<()> {
            self.paused = paused;
            // Nobody asked during the pause, so that time doesn't count.
            self.progress.1 = Instant::now();
            if paused {
                wait(self.stream.cork())
            } else {
                wait(self.stream.uncork())
            }
        }

        fn clear(&mut self) -> io::Result<()> {
            lock(&self.queue).samples.clear();
            wait(self.stream.flush())
        }

        fn drain(&mut self) -> io::Result<()> {
            wait(self.stream.drain())
        }
    }

    fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
        queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn failed(error: ClientError) -> io::Error {
        let cause = error.source().map(|cause| format!(": {cause}"));
        io::Error::other(format!("{error}{}", cause.unwrap_or_default()))
    }

    struct Unpark(Thread);

    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    /// Waits for an answer, but never forever.
    fn wait<T>(answer: impl Future<Output = Result<T, ClientError>>) -> io::Result<T> {
        let mut answer = pin!(answer);
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Poll::Ready(result) = answer.as_mut().poll(&mut Context::from_waker(&waker)) {
                return result.map_err(failed);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::park_timeout(left);
        }
    }
}

/// For development away from the Pi: takes as long as real playback, without sound.
#[cfg(not(target_os = "linux"))]
mod silent {
    use std::{
        io,
        time::{Duration, Instant},
    };

    use super::{Output, duration};

    struct Silent {
        rate: u32,
        left: Duration,
        paused: bool,
        updated: Instant,
    }

    pub fn open(rate: u32) -> io::Result<Box<dyn Output>> {
        Ok(Box::new(Silent {
            rate,
            left: Duration::ZERO,
            paused: false,
            updated: Instant::now(),
        }))
    }

    impl Output for Silent {
        fn rate(&self) -> u32 {
            self.rate
        }

        fn push(&mut self, samples: &[f32]) {
            self.left += duration(samples.len(), self.rate);
        }

        fn queued(&mut self) -> io::Result<Duration> {
            let passed = self.updated.elapsed();
            self.updated = Instant::now();
            if !self.paused {
                self.left = self.left.saturating_sub(passed);
            }
            Ok(self.left)
        }

        fn set_paused(&mut self, paused: bool) -> io::Result<()> {
            self.queued()?;
            self.paused = paused;
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            self.left = Duration::ZERO;
            Ok(())
        }

        fn drain(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
