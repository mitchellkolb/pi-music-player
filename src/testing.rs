//! Small music files and folders for the tests.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// One second of a quiet tone, without any tags.
pub const TONE: &[u8] = include_bytes!("../tests/samples/tone.mp3");
pub const JPEG: &[u8] = include_bytes!("../tests/samples/cover.jpg");

/// A temporary folder that is removed when the test ends.
pub struct Folder(PathBuf);

impl Folder {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("pi-music-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn write(&self, name: &str, data: &[u8]) {
        fs::write(self.0.join(name), data).unwrap();
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Builds an MP3 file with the tags a test asks for.
#[derive(Default)]
pub struct Mp3 {
    frames: Vec<u8>,
    old_tags: Vec<u8>,
}

impl Mp3 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tags(mut self, title: &str, artist: &str, album: &str) -> Self {
        for (name, text) in [(b"TIT2", title), (b"TPE1", artist), (b"TALB", album)] {
            // 3 means UTF-8.
            self.frame(name, &[&[3], text.as_bytes()].concat());
        }
        self
    }

    pub fn artwork(mut self, image: &[u8]) -> Self {
        // Text encoding, picture type "front cover", then an empty description.
        self.frame(b"APIC", &[b"\0image/jpeg\0\x03\0", image].concat());
        self
    }

    /// Adds ID3v1 tags, which are cut off after 30 characters.
    pub fn old_tags(mut self, title: &str, artist: &str, album: &str) -> Self {
        self.old_tags = b"TAG".to_vec();
        for text in [title, artist, album] {
            let mut field = text.as_bytes().to_vec();
            field.resize(30, 0);
            self.old_tags.extend(field);
        }
        self.old_tags.resize(127, 0);
        self.old_tags.push(255);
        self
    }

    pub fn build(self) -> Vec<u8> {
        let mut file = Vec::new();
        if !self.frames.is_empty() {
            file.extend(b"ID3\x04\0\0");
            file.extend(size(self.frames.len()));
            file.extend(self.frames);
        }
        file.extend(TONE);
        file.extend(self.old_tags);
        file
    }

    fn frame(&mut self, name: &[u8; 4], data: &[u8]) {
        self.frames.extend(name);
        self.frames.extend(size(data.len()));
        self.frames.extend([0, 0]);
        self.frames.extend(data);
    }
}

/// ID3 stores sizes with seven bits in each byte.
fn size(length: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| (length >> shift & 0x7f) as u8)
}
