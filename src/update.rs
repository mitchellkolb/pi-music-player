//! Downloads a new version and installs it beside the current one.
//!
//! Layout inside the store:
//!   releases/<version>/pi-music-player   every installed version
//!   current, previous                    links to two of those releases
//!   pending                              "<version> <starts>", a new version on trial
//!   rejected                             the last version that failed its trial
//!
//! `deploy/select-release` runs before every start and performs the rollback, so a
//! broken release cannot prevent it.

use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const BINARY: &str = "pi-music-player";
const DEFAULT_STORE: &str = "/var/lib/pi-music/app";
const MANIFEST_URL: &str =
    "https://github.com/mitchellkolb/pi-music-player/releases/latest/download/manifest.json";
const MAX_DOWNLOAD: u64 = 200 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub version: Version,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug)]
pub enum Failure {
    /// The release server could not be reached, or the connection dropped.
    Unreachable(String),
    /// The server answered, but without a usable release.
    NoRelease(String),
    /// The file that arrived is not the file that was published.
    Damaged(String),
    /// The new version could not be saved.
    Storage(io::Error),
}

impl Failure {
    /// What the person at the screen should read.
    pub fn message(&self) -> &'static str {
        match self {
            Failure::Unreachable(_) => {
                "Couldn't get the update. Check the internet connection and try again."
            }
            Failure::NoRelease(_) => {
                "Connected, but no update is available right now. Try again later."
            }
            Failure::Damaged(_) => "The download was damaged, so nothing was changed. Try again.",
            Failure::Storage(_) => "Couldn't save the update. Nothing was changed.",
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Unreachable(detail) => write!(f, "unreachable: {detail}"),
            Failure::NoRelease(detail) => write!(f, "no usable release: {detail}"),
            Failure::Damaged(detail) => write!(f, "damaged download: {detail}"),
            Failure::Storage(error) => write!(f, "storage: {error}"),
        }
    }
}

impl From<ureq::Error> for Failure {
    fn from(error: ureq::Error) -> Self {
        match error {
            ureq::Error::StatusCode(code) => Failure::NoRelease(format!("http status {code}")),
            other => Failure::Unreachable(other.to_string()),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Failure::Storage(error)
    }
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    UpToDate,
    Installed(Version),
}

/// Checks for a newer version and, if there is one, installs it for the next start.
pub fn run(
    store: &Store,
    running: &Version,
    mut progress: impl FnMut(f32),
) -> Result<Outcome, Failure> {
    let manifest_url =
        std::env::var("PI_MUSIC_UPDATE_URL").unwrap_or_else(|_| MANIFEST_URL.to_owned());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(manifest_url.starts_with("https://"))
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(15 * 60)))
        .build()
        .into();

    let text = agent
        .get(&manifest_url)
        .call()?
        .body_mut()
        .read_to_string()?;
    let manifest: Manifest = serde_json::from_str(&text)
        .map_err(|error| Failure::NoRelease(format!("manifest: {error}")))?;
    if manifest.version <= *running {
        return Ok(Outcome::UpToDate);
    }

    let mut response = agent.get(&manifest.url).call()?;
    store.install(&manifest, response.body_mut().as_reader(), &mut progress)?;
    Ok(Outcome::Installed(manifest.version))
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Opens the store, or returns `None` where versions are not managed, such as on the Mac.
    pub fn open() -> Option<Self> {
        let root = std::env::var_os("PI_MUSIC_STORE")
            .map_or_else(|| PathBuf::from(DEFAULT_STORE), PathBuf::from);
        let store = Self { root };
        store.linked("current").is_some().then_some(store)
    }

    /// The version that failed its trial, if the last update was rolled back.
    pub fn rejected(&self) -> Option<String> {
        let text = fs::read_to_string(self.root.join("rejected")).ok()?;
        Some(text.trim().to_owned()).filter(|version| !version.is_empty())
    }

    /// Ends the trial of the running version and removes versions no longer needed.
    pub fn confirm(&self) -> io::Result<()> {
        remove_if_present(&self.root.join("pending"))?;
        sync_dir(&self.root)?;
        let keep = [self.linked("current"), self.linked("previous")];
        for entry in fs::read_dir(self.root.join("releases"))? {
            let entry = entry?;
            if !keep
                .iter()
                .flatten()
                .any(|name| entry.file_name() == **name)
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    fn install(
        &self,
        manifest: &Manifest,
        download: impl Read,
        progress: &mut impl FnMut(f32),
    ) -> Result<(), Failure> {
        let version = manifest.version.to_string();
        let current = self
            .linked("current")
            .ok_or_else(|| io::Error::other("no current release"))?;
        if manifest.size == 0 || manifest.size > MAX_DOWNLOAD {
            return Err(Failure::Damaged(format!("size {}", manifest.size)));
        }
        if version == current {
            return Err(io::Error::other("that version is already in use").into());
        }

        let releases = self.root.join("releases");
        let staging = releases.join(".incoming");
        remove_dir_if_present(&staging)?;
        fs::create_dir_all(&staging)?;
        if let Err(failure) = save_verified(&staging.join(BINARY), manifest, download, progress) {
            let _ = fs::remove_dir_all(&staging);
            return Err(failure);
        }
        sync_dir(&staging)?;

        let target = releases.join(&version);
        remove_dir_if_present(&target)?;
        fs::rename(&staging, &target)?;
        sync_dir(&releases)?;

        // Power can fail between any two of these steps. `current` moves last, and the
        // launcher ignores a `pending` that does not match it.
        self.link("previous", &current)?;
        remove_if_present(&self.root.join("rejected"))?;
        self.write("pending", &format!("{version} 0\n"))?;
        self.link("current", &version)?;
        Ok(())
    }

    fn linked(&self, name: &str) -> Option<String> {
        let target = fs::read_link(self.root.join(name)).ok()?;
        Some(target.file_name()?.to_str()?.to_owned())
    }

    fn link(&self, name: &str, version: &str) -> io::Result<()> {
        let temporary = self.root.join(format!(".{name}.new"));
        remove_if_present(&temporary)?;
        symlink(Path::new("releases").join(version), &temporary)?;
        fs::rename(&temporary, self.root.join(name))?;
        sync_dir(&self.root)
    }

    fn write(&self, name: &str, text: &str) -> io::Result<()> {
        let temporary = self.root.join(format!(".{name}.new"));
        let mut file = File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, self.root.join(name))?;
        sync_dir(&self.root)
    }
}

fn save_verified(
    path: &Path,
    manifest: &Manifest,
    download: impl Read,
    progress: &mut impl FnMut(f32),
) -> Result<(), Failure> {
    // One byte over the expected size is enough to notice a file that is too long.
    let mut download = download.take(manifest.size + 1);
    let mut file = File::create(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut received = 0;
    loop {
        let count = download
            .read(&mut buffer)
            .map_err(|error| Failure::Unreachable(format!("download stopped: {error}")))?;
        if count == 0 {
            break;
        }
        file.write_all(&buffer[..count])?;
        hash.update(&buffer[..count]);
        received += count as u64;
        progress((received as f32 / manifest.size as f32).min(1.0));
    }
    if received != manifest.size {
        return Err(Failure::Damaged(format!(
            "got {received} bytes, expected {}",
            manifest.size
        )));
    }
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !actual.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(Failure::Damaged(format!("checksum {actual}")));
    }
    file.set_permissions(fs::Permissions::from_mode(0o755))?;
    file.sync_all()?;
    Ok(())
}

fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    ignore_missing(fs::remove_file(path))
}

fn remove_dir_if_present(path: &Path) -> io::Result<()> {
    ignore_missing(fs::remove_dir_all(path))
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store with version 1.0.0 installed, removed when the test ends.
    struct Fixture(Store);

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("pi-music-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("releases/1.0.0")).unwrap();
            fs::write(root.join("releases/1.0.0").join(BINARY), "old").unwrap();
            let store = Store { root };
            store.link("current", "1.0.0").unwrap();
            Self(store)
        }

        fn read(&self, name: &str) -> Option<String> {
            fs::read_to_string(self.0.root.join(name)).ok()
        }

        fn releases(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.0.root.join("releases"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.root);
        }
    }

    fn manifest(version: &str, body: &[u8]) -> Manifest {
        let hash = Sha256::digest(body);
        Manifest {
            version: version.parse().unwrap(),
            url: String::new(),
            size: body.len() as u64,
            sha256: hash.iter().map(|b| format!("{b:02x}")).collect(),
        }
    }

    #[test]
    fn install_puts_the_new_version_on_trial_and_keeps_the_old_one() {
        let fixture = Fixture::new("install");
        fs::write(fixture.0.root.join("rejected"), "1.0.5\n").unwrap();
        let mut last = 0.0;
        fixture
            .0
            .install(&manifest("1.1.0", b"new"), &b"new"[..], &mut |p| last = p)
            .unwrap();

        assert_eq!(last, 1.0);
        assert_eq!(fixture.0.linked("current").as_deref(), Some("1.1.0"));
        assert_eq!(fixture.0.linked("previous").as_deref(), Some("1.0.0"));
        assert_eq!(fixture.read("pending").as_deref(), Some("1.1.0 0\n"));
        assert_eq!(fixture.0.rejected(), None);
        let path = fixture.0.root.join("current").join(BINARY);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn bad_downloads_change_nothing() {
        let good = manifest("1.1.0", b"new");
        for body in [&b"nex"[..], b"ne", b"newer", b""] {
            let fixture = Fixture::new("damaged");
            let result = fixture.0.install(&good, body, &mut |_| {});
            assert!(matches!(result, Err(Failure::Damaged(_))), "{body:?}");
            assert_eq!(fixture.0.linked("current").as_deref(), Some("1.0.0"));
            assert_eq!(fixture.read("pending"), None);
            assert_eq!(fixture.releases(), ["1.0.0"]);
        }
    }

    #[test]
    fn the_running_version_is_never_overwritten() {
        let fixture = Fixture::new("same");
        let result = fixture
            .0
            .install(&manifest("1.0.0", b"new"), &b"new"[..], &mut |_| {});
        assert!(matches!(result, Err(Failure::Storage(_))));
        assert_eq!(
            fs::read(fixture.0.root.join("current").join(BINARY)).unwrap(),
            b"old"
        );
    }

    #[test]
    fn confirm_ends_the_trial_and_keeps_two_versions() {
        let fixture = Fixture::new("confirm");
        for version in ["1.1.0", "1.2.0"] {
            fixture
                .0
                .install(&manifest(version, b"new"), &b"new"[..], &mut |_| {})
                .unwrap();
        }
        fixture.0.confirm().unwrap();
        assert_eq!(fixture.read("pending"), None);
        assert_eq!(fixture.releases(), ["1.1.0", "1.2.0"]);
    }

    #[test]
    fn only_connection_problems_blame_the_internet() {
        let missing = Failure::from(ureq::Error::StatusCode(404));
        assert!(!missing.message().contains("internet"));
        let offline = Failure::from(ureq::Error::HostNotFound);
        assert!(offline.message().contains("internet"));
    }

    #[test]
    fn manifest_versions_cannot_be_paths() {
        let text = r#"{"version":"../../etc","url":"","size":1,"sha256":""}"#;
        assert!(serde_json::from_str::<Manifest>(text).is_err());
    }
}
