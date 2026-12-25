//! The sound of a song that is still on its way.
//!
//! It is kept in memory from the first byte, so that a short dropout isn't heard, and so that
//! the song can be saved afterwards without a second download.

use std::{
    fmt,
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use symphonia::core::io::MediaSource;

/// A song starts once this much of its sound is here, at least 12 seconds.
const HEAD_START: usize = 512 * 1024;
/// The decoder reads ahead by up to 64 KB. It must never run into the end of what is here.
const MARGIN: usize = 128 * 1024;
/// After the sound has stopped once, so many seconds of it have to be here to go on.
const REFILL: usize = 10;
/// In bytes per second. No MP3 file needs more.
const FASTEST: usize = 40_000;
/// More than any real song. Two of these fit into the memory of the Pi.
pub const LARGEST: usize = 40 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
    /// Every byte has arrived.
    Whole,
    /// No more will come, although something is missing.
    Broken,
}

#[derive(Default)]
struct State {
    data: Vec<u8>,
    /// How long all of it will be, if the site says so.
    length: Option<usize>,
    end: Option<End>,
}

pub struct Stream {
    state: Mutex<State>,
    unwanted: AtomicBool,
    started: Instant,
}

impl Default for Stream {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            unwanted: AtomicBool::new(false),
            started: Instant::now(),
        }
    }
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Stream")
    }
}

impl Stream {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Makes room for all of it at once, because growing would need twice the memory.
    pub fn expect(&self, length: usize) {
        let mut state = self.state();
        state.length = Some(length);
        let more = length.min(LARGEST).saturating_sub(state.data.len());
        state.data.reserve_exact(more);
    }

    pub fn push(&self, data: &[u8]) {
        self.state().data.extend_from_slice(data);
    }

    pub fn finish(&self, end: End) {
        self.state().end.get_or_insert(end);
    }

    pub fn len(&self) -> usize {
        self.state().data.len()
    }

    /// Whether the site has said how long all of it is.
    pub fn has_length(&self) -> bool {
        self.state().length.is_some()
    }

    pub fn end(&self) -> Option<End> {
        self.state().end
    }

    pub fn is_whole(&self) -> bool {
        self.end() == Some(End::Whole)
    }

    /// Whether there is enough to start playing a song that lasts so many seconds, or 0 if
    /// nobody knows.
    pub fn is_ready(&self, seconds: f64) -> bool {
        let state = self.state();
        match state.end {
            Some(end) => end == End::Whole,
            // Tags come first and can hold a large picture.
            None => {
                let head = tag_length(&state.data) + HEAD_START;
                state.data.len() >= head && state.keeps_up(seconds, self.started.elapsed())
            }
        }
    }

    /// Nobody needs it any more, so the download can stop.
    pub fn drop_it(&self) {
        self.unwanted.store(true, Ordering::Relaxed);
    }

    pub fn is_unwanted(&self) -> bool {
        self.unwanted.load(Ordering::Relaxed)
    }

    /// Whether these are the bytes that are already here at that place.
    pub fn matches(&self, at: usize, data: &[u8]) -> bool {
        self.state().data.get(at..at + data.len()) == Some(data)
    }

    /// Shows all that is here, without copying it.
    pub fn with<R>(&self, look: impl FnOnce(&[u8]) -> R) -> R {
        look(&self.state().data)
    }
}

impl State {
    /// Whether the rest will arrive before it is needed, if it goes on as in the `time` so far.
    fn keeps_up(&self, seconds: f64, time: Duration) -> bool {
        let here = self.data.len();
        // Some of it is kept back for worse times.
        let speed = 0.9 * here as f64 / time.as_secs_f64().max(0.001);
        let Some(length) = self.length else {
            return speed >= FASTEST as f64;
        };
        let seconds = match seconds > 0.0 {
            true => seconds,
            // The shortest that it can be.
            false => length as f64 / FASTEST as f64,
        };
        length.saturating_sub(here) as f64 <= speed * seconds
    }
}

/// How long the ID3v2 tags at the beginning are, or 0.
pub fn tag_length(data: &[u8]) -> usize {
    let mut length = 0;
    // Some files have more than one, but not many.
    for _ in 0..4 {
        match data.get(length..length + 10) {
            Some([b'I', b'D', b'3', _, _, flags, size @ ..]) if size.iter().all(|n| *n < 128) => {
                let size = size.iter().fold(0, |size, n| size << 7 | usize::from(*n));
                let footer = if flags & 0x10 != 0 { 10 } else { 0 };
                length += 10 + size + footer;
            }
            _ => break,
        }
    }
    length
}

/// Reads a stream from the beginning. Never waits: past the end of what is here, it fails.
pub struct Reader {
    stream: Arc<Stream>,
    at: Arc<AtomicUsize>,
}

/// Tells how far a reader has got.
pub struct Progress {
    stream: Arc<Stream>,
    at: Arc<AtomicUsize>,
}

pub fn read(stream: &Arc<Stream>) -> (Reader, Progress) {
    let at = Arc::new(AtomicUsize::new(0));
    let reader = Reader {
        stream: stream.clone(),
        at: at.clone(),
    };
    let stream = stream.clone();
    (reader, Progress { stream, at })
}

impl Progress {
    /// Whether the decoder can go on without running into the end of what is here.
    pub fn can_go_on(&self) -> bool {
        let state = self.stream.state();
        state.end.is_some() || state.data.len() >= self.at.load(Ordering::Relaxed) + MARGIN
    }

    /// The same after the sound has stopped. `seconds` of the song were heard until then.
    pub fn is_refilled(&self, seconds: usize) -> bool {
        let state = self.stream.state();
        let at = self.at.load(Ordering::Relaxed);
        let speed = (at / seconds.max(1)).min(FASTEST);
        state.end.is_some() || state.data.len() >= at + MARGIN + REFILL * speed
    }
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let state = self.stream.state();
        let at = self.at.load(Ordering::Relaxed);
        let left = &state.data[at.min(state.data.len())..];
        let count = left.len().min(buffer.len());
        if count == 0 && !buffer.is_empty() && state.end.is_none() {
            return Err(io::Error::other("the rest isn't here yet"));
        }
        buffer[..count].copy_from_slice(&left[..count]);
        self.at.store(at + count, Ordering::Relaxed);
        Ok(count)
    }
}

impl Seek for Reader {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl MediaSource for Reader {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_starts_when_enough_is_here_even_after_a_large_picture() {
        let stream = Stream::default();
        stream.push(&vec![0; HEAD_START]);
        assert!(stream.is_ready(0.0));

        let stream = Stream::default();
        // A tag of 1 MB.
        stream.push(b"ID3\x04\0\0\0\x40\0\0");
        stream.push(&vec![0; HEAD_START]);
        assert!(!stream.is_ready(0.0));
        stream.push(&vec![0; 1 << 20]);
        assert!(stream.is_ready(0.0));

        // A short song is ready when it is whole, and never if something is missing.
        for (end, ready) in [(End::Whole, true), (End::Broken, false)] {
            let stream = Stream::default();
            stream.push(b"short");
            assert!(!stream.is_ready(0.0));
            stream.finish(end);
            assert_eq!(stream.is_ready(0.0), ready);
        }
    }

    #[test]
    fn a_song_only_starts_if_the_rest_can_keep_up() {
        // 90 seconds with 256 kbit/s.
        let length = 90 * 32_000;
        let ready = |here: usize, length: Option<usize>, seconds: f64, time: u64| {
            let state = State {
                data: vec![0; here],
                length,
                end: None,
            };
            state.keeps_up(seconds, Duration::from_secs(time))
        };
        // 20 KB arrive in a second, but it needs 32.
        assert!(!ready(30 * 20_000, Some(length), 90.0, 30));
        assert!(ready(80 * 20_000, Some(length), 90.0, 80));
        assert!(ready(30 * 40_000, Some(length), 90.0, 30));
        // Without knowing how long it lasts, it has to be fast enough for any song.
        assert!(!ready(10 * 33_000, Some(length), 0.0, 10));
        assert!(ready(10 * 60_000, Some(length), 0.0, 10));
        assert!(!ready(30 * 40_000, None, 90.0, 30));
        assert!(ready(10 * 60_000, None, 0.0, 10));
        // Nothing comes any more.
        assert!(!ready(30 * 40_000, Some(length), 90.0, 300));
    }

    #[test]
    fn after_a_stop_there_has_to_be_more_than_a_moment() {
        let stream = Arc::new(Stream::default());
        let (mut reader, progress) = read(&stream);
        stream.push(&vec![0; 320_000 + MARGIN]);
        reader.read_exact(&mut vec![0; 320_000]).unwrap();
        // 320 KB were 10 seconds, so another 10 are the same again.
        assert!(progress.can_go_on());
        stream.push(&vec![0; 319_999]);
        assert!(!progress.is_refilled(10));
        stream.push(&[0]);
        assert!(progress.is_refilled(10));
        // A picture at the beginning doesn't count as sound.
        assert!(!progress.is_refilled(1));
        stream.push(&vec![0; REFILL * FASTEST - 320_000]);
        assert!(progress.is_refilled(1));
    }

    #[test]
    fn the_decoder_stops_before_the_end_of_what_is_here() {
        let stream = Arc::new(Stream::default());
        let (mut reader, progress) = read(&stream);
        stream.push(&vec![1; MARGIN + 10]);
        assert!(progress.can_go_on());
        let mut buffer = [0; 11];
        assert_eq!(reader.read(&mut buffer).unwrap(), 11);
        assert!(!progress.can_go_on());
        stream.finish(End::Broken);
        assert!(progress.can_go_on());
        let mut rest = Vec::new();
        assert_eq!(reader.read_to_end(&mut rest).unwrap(), MARGIN - 1);
    }

    #[test]
    fn nonsense_is_not_taken_for_a_tag() {
        for data in [
            &b""[..],
            b"ID3",
            b"ID3\x04\0\0\xff\xff\xff\xff",
            b"\xff\xfb\x50\x64",
        ] {
            assert_eq!(tag_length(data), 0, "{data:?}");
        }
        let two = [
            b"ID3\x04\0\0\0\0\0\x02ab".as_slice(),
            b"ID3\x04\0\0\0\0\0\x01a",
        ]
        .concat();
        assert_eq!(tag_length(&two), two.len());
    }
}
