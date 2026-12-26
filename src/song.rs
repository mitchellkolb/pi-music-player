//! Reads one MP3 file: its details, its artwork and its sound.

use std::{fs::File, io, path::Path, sync::Arc};

use symphonia::core::{
    codecs::audio::{AudioDecoder, AudioDecoderOptions},
    errors::Error,
    formats::{FormatReader, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream},
    meta::{MetadataRevision, RawValue, StandardTag, StandardVisualKey},
};

use crate::stream::{self, Progress, Stream};

/// Names the frame in which this app keeps the id that a song has on the music site.
pub const ID_OWNER: &str = "pi-music-player";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Details {
    pub title: String,
    pub artist: String,
    pub album: String,
}

pub struct Song {
    pub details: Details,
    /// The cover as stored in the file, usually a JPEG.
    pub artwork: Option<Box<[u8]>>,
    /// Its id on the music site, if this app has saved it.
    pub id: Option<String>,
    pub rate: u32,
    /// Pieces that couldn't be decoded so far.
    pub damaged: usize,
    /// How long it says it is, in seconds. 0 if it doesn't.
    promised: f64,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track: u32,
    samples: Vec<f32>,
}

/// What there was to hear in a song.
pub struct Heard {
    pub seconds: f64,
    promised: f64,
    pub damaged: usize,
}

impl Heard {
    /// Whether nearly all of the song is there. Damaged pieces count as missing.
    pub fn is_whole(&self) -> bool {
        self.seconds > 0.0 && self.seconds >= 0.9 * self.promised
    }
}

impl Song {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut song = Self::read_from(Box::new(File::open(path)?))?;
        fill_from_name(&mut song.details, path);
        Ok(song)
    }

    /// Opens a song that may still be arriving.
    pub fn from_stream(stream: &Arc<Stream>) -> io::Result<(Self, Progress)> {
        let (reader, progress) = stream::read(stream);
        Ok((Self::read_from(Box::new(reader))?, progress))
    }

    pub fn from_data(data: Vec<u8>) -> io::Result<Self> {
        Self::read_from(Box::new(io::Cursor::new(data)))
    }

    fn read_from(source: Box<dyn MediaSource>) -> io::Result<Self> {
        let source = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        hint.with_extension("mp3");
        let mut format = symphonia::default::get_probe()
            .probe(&hint, source, Default::default(), Default::default())
            .map_err(unreadable)?;

        let mut log = format.metadata();
        let mut revisions = Vec::new();
        while let Some(revision) = log.pop() {
            revisions.push(revision);
        }
        revisions.extend(log.current().cloned());
        // ID3v1 cuts text off after 30 characters, so it only fills gaps.
        revisions.sort_by_key(|revision| revision.info.short_name == "id3v1");
        let mut details = Details::default();
        let mut artwork = None;
        let mut id = None;
        for revision in revisions {
            id = id.or_else(|| read_id(&revision));
            read_tags(revision, &mut details, &mut artwork);
        }

        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| io::Error::other("no sound in the file"))?;
        let parameters = track
            .codec_params
            .as_ref()
            .and_then(|parameters| parameters.audio())
            .ok_or_else(|| io::Error::other("unknown sound format"))?;
        let rate = parameters
            .sample_rate
            .filter(|rate| *rate > 0)
            .ok_or_else(|| io::Error::other("unknown sample rate"))?;
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(parameters, &AudioDecoderOptions::default())
            .map_err(unreadable)?;
        let promised = track.num_frames.unwrap_or(0) as f64 / f64::from(rate);
        let track = track.id;
        Ok(Self {
            promised,
            details,
            artwork,
            id,
            rate,
            damaged: 0,
            format,
            decoder,
            track,
            samples: Vec::new(),
        })
    }

    /// Decodes all of it, from here to the end.
    pub fn listen(mut self) -> Heard {
        let mut samples = 0;
        while let Some(piece) = self.read() {
            samples += piece.len();
        }
        Heard {
            // Always two channels.
            seconds: samples as f64 / 2.0 / f64::from(self.rate),
            promised: self.promised,
            damaged: self.damaged,
        }
    }

    /// Decodes the next piece of sound as interleaved stereo. `None` means the song is over.
    pub fn read(&mut self) -> Option<&[f32]> {
        loop {
            // Files that were cut short end with an error instead of a clean end.
            let packet = self.format.next_packet().ok()??;
            if packet.track_id != self.track {
                continue;
            }
            let decoded = match self.decoder.decode(&packet) {
                Ok(decoded) => decoded,
                // Damaged pieces are left out. The rest of the song still plays.
                Err(Error::DecodeError(_)) => {
                    self.damaged += 1;
                    continue;
                }
                Err(_) => return None,
            };
            let channels = decoded.num_planes();
            if decoded.frames() == 0 || channels == 0 {
                continue;
            }
            decoded.copy_to_vec_interleaved(&mut self.samples);
            if channels != 2 {
                self.samples = self
                    .samples
                    .chunks_exact(channels)
                    .flat_map(|frame| [frame[0], *frame.get(1).unwrap_or(&frame[0])])
                    .collect();
            }
            return Some(&self.samples);
        }
    }
}

fn read_tags(revision: MetadataRevision, details: &mut Details, artwork: &mut Option<Box<[u8]>>) {
    for tag in &revision.media.tags {
        let (field, value) = match &tag.std {
            Some(StandardTag::TrackTitle(value)) => (&mut details.title, value),
            Some(StandardTag::Artist(value)) => (&mut details.artist, value),
            Some(StandardTag::Album(value)) => (&mut details.album, value),
            _ => continue,
        };
        if field.is_empty() {
            *field = clean(value);
        }
    }
    if artwork.is_none() {
        let mut visuals = revision.media.visuals;
        // The front cover if there is one, otherwise whatever picture comes first.
        visuals.sort_by_key(|visual| visual.usage != Some(StandardVisualKey::FrontCover));
        *artwork = visuals.into_iter().next().map(|visual| visual.data);
    }
}

fn read_id(revision: &MetadataRevision) -> Option<String> {
    let mut frames = revision.media.tags.iter().map(|tag| &tag.raw);
    let ours = frames.find(|frame| {
        let owner = frame.sub_fields.iter().flatten().next();
        frame.key == "UFID"
            && owner.is_some_and(
                |owner| matches!(&owner.value, RawValue::String(name) if ***name == *ID_OWNER),
            )
    })?;
    match &ours.value {
        RawValue::Binary(id) => String::from_utf8(id.to_vec()).ok(),
        _ => None,
    }
}

/// Some programs pad tags with spaces, zeros or line breaks.
fn clean(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fills what the tags left out from a file name such as "Title by Artist.mp3".
fn fill_from_name(details: &mut Details, path: &Path) {
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    let (title, artist) = name.rsplit_once(" by ").unwrap_or((&name, ""));
    if details.title.is_empty() {
        details.title = clean(title);
    }
    if details.artist.is_empty() {
        details.artist = clean(artist);
    }
}

fn unreadable(error: Error) -> io::Error {
    match error {
        Error::IoError(error) => error,
        other => io::Error::other(other.to_string()),
    }
}

/// The title, artist and album of a song, and its id on the music site if it has one.
pub fn details(path: &Path) -> io::Result<(Details, Option<String>)> {
    let song = Song::open(path)?;
    Ok((song.details, song.id))
}

/// The details of a song that can't be opened, taken from its file name.
pub fn details_from_name(path: &Path) -> Details {
    let mut details = Details::default();
    fill_from_name(&mut details, path);
    details
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Folder, JPEG, Mp3};

    fn seconds(song: &mut Song) -> f64 {
        let mut samples = 0;
        while let Some(piece) = song.read() {
            samples += piece.len();
        }
        samples as f64 / 2.0 / f64::from(song.rate)
    }

    #[test]
    fn tags_artwork_and_sound_are_read() {
        let folder = Folder::new("song-tags");
        let long = "A title that is longer than the thirty characters of old tags";
        let file = Mp3::new()
            .tags(long, "Ann \u{e9}", "First")
            .artwork(JPEG)
            .old_tags("A title that is longer than th", "Ann", "First")
            .build();
        folder.write("a.mp3", &file);
        let mut song = Song::open(&folder.path().join("a.mp3")).unwrap();
        assert_eq!(song.details.title, long);
        assert_eq!(song.details.artist, "Ann \u{e9}");
        assert_eq!(song.details.album, "First");
        assert_eq!(song.artwork.as_deref(), Some(JPEG));
        assert_eq!(song.rate, 44100);
        assert!((seconds(&mut song) - 1.0).abs() < 0.1);
    }

    #[test]
    fn missing_tags_come_from_the_file_name() {
        let folder = Folder::new("song-name");
        folder.write("Down by the Sea by Bob.mp3", &Mp3::new().build());
        let song = Song::open(&folder.path().join("Down by the Sea by Bob.mp3")).unwrap();
        assert_eq!(song.details.title, "Down by the Sea");
        assert_eq!(song.details.artist, "Bob");
        assert_eq!(song.details.album, "");
        assert_eq!(song.artwork, None);
    }

    #[test]
    fn old_tags_are_used_when_there_is_nothing_better() {
        let folder = Folder::new("song-old");
        folder.write("a.mp3", &Mp3::new().old_tags("One", "Ann", "First").build());
        let song = Song::open(&folder.path().join("a.mp3")).unwrap();
        assert_eq!(
            (&*song.details.title, &*song.details.artist),
            ("One", "Ann")
        );
    }

    #[test]
    fn damaged_files_never_hang_or_crash() {
        let folder = Folder::new("song-damaged");
        folder.write("noise.mp3", &[7; 50_000]);
        folder.write("empty.mp3", b"");
        assert!(Song::open(&folder.path().join("noise.mp3")).is_err());
        assert!(Song::open(&folder.path().join("empty.mp3")).is_err());

        // Damage in the middle costs a moment, not the song.
        let mut file = Mp3::new().tags("One", "Ann", "First").build();
        let middle = file.len() / 2;
        file[middle..middle + 900].fill(0x55);
        folder.write("middle.mp3", &file);
        let mut song = Song::open(&folder.path().join("middle.mp3")).unwrap();
        assert!(seconds(&mut song) > 0.7);

        file.truncate(middle);
        folder.write("cut.mp3", &file);
        let mut song = Song::open(&folder.path().join("cut.mp3")).unwrap();
        assert!(seconds(&mut song) > 0.3);
    }
}
