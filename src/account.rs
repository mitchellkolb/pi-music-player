//! The account on the music site: where the login comes from, and what became of it.
//!
//! All of it is in a private folder that only the player's own user can read, apart from the
//! music database, so that updates and rollbacks don't touch it.

use std::{
    env, fmt,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{missing::Rules, site::About};

/// Put there by hand.
const SITE: &str = "site.json";
/// How to find the files of liked songs. It is needed for nothing else.
const MISSING: &str = "missing.json";
const ORIGINAL: &str = "online.env";
/// Typed on the screen. It wins over the file.
const ENTERED: &str = "account.json";
const RESULT: &str = "signin.json";
/// Enough for everything that anybody types until the right one is found.
const MOST_RECORDS: usize = 50;
/// No login has this mark.
const OTHERS: &str = "others";

/// Nothing here may ever be printed.
#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub struct Login {
    pub email: String,
    pub password: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Login")
    }
}

impl Login {
    /// Enough of the email to recognize it.
    pub fn hint(&self) -> String {
        let (name, host) = self.email.rsplit_once('@').unwrap_or((&self.email, ""));
        let first: String = name.chars().take(1).collect();
        let at = if host.is_empty() { "" } else { "@" };
        format!("{first}•••••{at}{host}")
    }

    /// Tells accounts apart without saying which one it is.
    pub fn owner(&self) -> String {
        short_hash(&self.email.trim().to_lowercase())
    }

    /// Changes with every letter of the email and the password.
    fn mark(&self) -> String {
        hex(&Sha256::digest(format!(
            "{}\n{}",
            self.email, self.password
        )))
    }

    #[cfg(test)]
    pub fn test(email: &str, password: &str) -> Self {
        Self {
            email: email.into(),
            password: password.into(),
        }
    }
}

/// Only 32 bits, so that nobody can find out what it was made of.
fn short_hash(text: &str) -> String {
    hex(&Sha256::digest(text)[..4])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What is known about a login.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Never tried, or never with a clear answer.
    #[default]
    Unknown,
    Works,
    /// The site said no. It is never tried again, because that could lock the account.
    Refused,
    /// Nobody can say any more whether it was refused, so only a person may allow one try.
    Lost,
}

/// What became of the last attempts to sign in.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Attempts {
    pub verdict: Verdict,
    /// How many there were in a row without a clear answer, also because the power failed.
    pub open: u32,
}

#[derive(Deserialize, PartialEq, Serialize)]
struct Record {
    /// For which login this is. `OTHERS` stands for all that aren't in the list.
    login: String,
    verdict: Verdict,
    open: u32,
}

/// The folder with everything private.
#[derive(Clone)]
pub struct Private(PathBuf);

impl Private {
    /// `None` if nobody can tell where it is.
    pub fn find() -> Option<Self> {
        let folder = env::var_os("PI_MUSIC_PRIVATE").map(PathBuf::from);
        let home = || Some(PathBuf::from(env::var_os("HOME")?).join(".config/pi-music-player"));
        folder.or_else(home).map(Self)
    }

    #[cfg(test)]
    pub fn test(folder: &std::path::Path) -> Self {
        Self(folder.to_owned())
    }

    /// How the site is used. `None` without a description, or with one that is no good.
    pub fn site(&self) -> Option<About> {
        let text = fs::read_to_string(self.0.join(SITE)).ok()?;
        let mut about = About::read(&text)
            .inspect_err(|error| println!("online: the site description is no good: {error}"))
            .ok()?;
        if let Ok(text) = fs::read_to_string(self.0.join(MISSING)) {
            about.missing = Rules::read(&text)
                .inspect_err(|error| println!("online: {MISSING} is no good: {error}"))
                .ok();
        }
        Some(about)
    }

    pub fn has_original(&self) -> bool {
        self.original().is_some()
    }

    /// The login to use, and whether it was typed on the screen. If the typed one can't be read,
    /// that is an error, because the one from the file may be somebody else's.
    pub fn login(&self) -> io::Result<Option<(Login, bool)>> {
        let text = match fs::read_to_string(self.0.join(ENTERED)) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(self.original().map(|login| (login, false)));
            }
            Err(error) => return Err(error),
        };
        let login = serde_json::from_str::<Login>(&text).ok();
        let login = login.filter(|login| !login.email.is_empty() && !login.password.is_empty());
        // What is wrong with it can't be said, because that would show some of it.
        let login = login.ok_or(io::ErrorKind::InvalidData)?;
        Ok(Some((login, true)))
    }

    fn original(&self) -> Option<Login> {
        let text = fs::read_to_string(self.0.join(ORIGINAL)).ok()?;
        let value = |wanted: &str| {
            text.lines()
                .filter_map(|line| line.trim().split_once('='))
                .filter(|(name, _)| name.trim_start_matches("export ").trim() == wanted)
                .map(|(_, value)| unquoted(value.trim()).to_owned())
                .next_back()
                .filter(|value| !value.is_empty())
        };
        Some(Login {
            email: value("SITE_USER")?,
            password: value("SITE_PASSWORD")?,
        })
    }

    pub fn enter(&self, login: &Login) -> io::Result<()> {
        self.write(ENTERED, &serde_json::to_string(login)?)
    }

    /// Goes back to the login from the file.
    pub fn use_original(&self) -> io::Result<()> {
        match fs::remove_file(self.0.join(ENTERED)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => File::open(&self.0)?.sync_all(),
        }
    }

    pub fn attempts(&self, login: &Login) -> Attempts {
        let records = self.records();
        let mark = login.mark();
        let of = |login: &str| records.iter().find(|record| record.login == login);
        let record = of(&mark).or_else(|| of(OTHERS));
        record.map_or_else(Attempts::default, |record| Attempts {
            verdict: record.verdict,
            open: record.open,
        })
    }

    /// Every login that was tried, the latest first. If that can't be read any more, any of
    /// them may have been refused. This is remembered as well, when the file is written again.
    fn records(&self) -> Vec<Record> {
        let records = match fs::read_to_string(self.0.join(RESULT)) {
            Ok(text) => serde_json::from_str(&text).ok(),
            Err(error) => (error.kind() == io::ErrorKind::NotFound).then(Vec::new),
        };
        records.unwrap_or_else(|| {
            vec![Record {
                login: OTHERS.into(),
                verdict: Verdict::Lost,
                open: 0,
            }]
        })
    }

    pub fn remember(&self, login: &Login, attempts: Attempts) -> io::Result<()> {
        let mut records = self.records();
        let record = Record {
            login: login.mark(),
            verdict: attempts.verdict,
            open: attempts.open,
        };
        if records.contains(&record) {
            return Ok(());
        }
        records.retain(|other| other.login != record.login);
        records.insert(0, record);
        while records.len() > MOST_RECORDS {
            // Those that were refused matter most.
            let matters =
                |record: &Record| matches!(record.verdict, Verdict::Refused | Verdict::Lost);
            let old = records[1..].iter().rposition(|record| !matters(record));
            records.remove(old.map_or(records.len() - 1, |at| at + 1));
        }
        self.write(RESULT, &serde_json::to_string(&records)?)
    }

    /// Either the old file or the new one is there, whenever the power fails.
    fn write(&self, name: &str, text: &str) -> io::Result<()> {
        let mut folder = DirBuilder::new();
        folder.recursive(true).mode(0o700).create(&self.0)?;
        let new = self.0.join(format!(".{name}.new"));
        // One from an earlier time may have other permissions.
        let _ = fs::remove_file(&new);
        let mut options = OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&new, self.0.join(name))?;
        File::open(&self.0)?.sync_all()
    }
}

fn unquoted(value: &str) -> &str {
    let inner = |quote| value.strip_prefix(quote)?.strip_suffix(quote);
    inner('"').or_else(|| inner('\'')).unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::testing::Folder;

    #[test]
    fn the_typed_login_wins_until_it_is_given_up() {
        let folder = Folder::new("account-login");
        let private = Private::test(folder.path());
        let login = || private.login().unwrap();
        assert_eq!(login(), None);
        folder.write(
            "online.env",
            b"# mine\nSITE_URL=\"https://example.com\"\nexport SITE_USER = 'ann@example.com'\nSITE_PASSWORD=\"a=b 'c'\"\n",
        );
        let original = Login::test("ann@example.com", "a=b 'c'");
        assert_eq!(login(), Some((original.clone(), false)));

        let entered = Login::test("bob@example.com", "\"x\\");
        private.enter(&entered).unwrap();
        assert_eq!(login(), Some((entered, true)));
        let mode = |name| {
            fs::metadata(folder.path().join(name))
                .unwrap()
                .permissions()
                .mode()
        };
        assert_eq!(mode(ENTERED) & 0o777, 0o600);

        private.use_original().unwrap();
        private.use_original().unwrap();
        assert_eq!(login(), Some((original, false)));
        folder.write("online.env", b"SITE_USER=ann@example.com\nSITE_PASSWORD=\n");
        assert_eq!(login(), None);
    }

    #[test]
    fn a_typed_login_that_cannot_be_read_never_gives_way_to_another_account() {
        let folder = Folder::new("account-unreadable");
        let private = Private::test(folder.path());
        folder.write(
            "online.env",
            b"SITE_USER=ann@example.com\nSITE_PASSWORD=a\n",
        );
        let entered = Login::test("bob@example.com", "b");
        private.enter(&entered).unwrap();
        let file = folder.path().join(ENTERED);
        // Permissions wouldn't stop an administrator, but nobody can read a folder as a file.
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(private.login().is_err());
        fs::remove_dir(&file).unwrap();
        for text in [
            "",
            "{",
            "{\"email\":\"bob\"}",
            "{\"email\":\"\",\"password\":\"b\"}",
        ] {
            fs::write(&file, text).unwrap();
            assert!(private.login().is_err(), "{text}");
        }
        // Both ways out still work.
        private.enter(&entered).unwrap();
        assert_eq!(private.login().unwrap(), Some((entered, true)));
        fs::write(&file, "").unwrap();
        private.use_original().unwrap();
        assert!(!private.login().unwrap().unwrap().1);
    }

    #[test]
    fn a_new_private_folder_is_closed_to_others() {
        let folder = Folder::new("account-folder");
        let inner = folder.path().join("private");
        let login = Login::test("ann@example.com", "a");
        Private::test(&inner).enter(&login).unwrap();
        let mode = fs::metadata(inner).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn every_refused_login_is_remembered() {
        let folder = Folder::new("account-refused");
        let private = Private::test(folder.path());
        let refused = Attempts {
            verdict: Verdict::Refused,
            open: 0,
        };
        let login = |n: usize| Login::test("ann@example.com", &format!("wrong {n}"));
        private.remember(&login(0), refused).unwrap();
        for n in 1..MOST_RECORDS * 2 - 4 {
            let attempts = if n % 2 == 0 {
                refused
            } else {
                Attempts::default()
            };
            private.remember(&login(n), attempts).unwrap();
        }
        assert_eq!(private.attempts(&login(0)), refused);
        assert_eq!(private.records().len(), MOST_RECORDS);
        // Whatever the last one was, it is there.
        let working = Attempts {
            verdict: Verdict::Works,
            open: 0,
        };
        private.remember(&login(1), working).unwrap();
        assert_eq!(private.attempts(&login(1)), working);
        // If it can't be read, nothing may be sent.
        let file = folder.path().join(RESULT);
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(private.remember(&login(0), working).is_err());
    }

    #[test]
    fn a_damaged_record_is_not_taken_for_never_refused() {
        let folder = Folder::new("account-damaged");
        let private = Private::test(folder.path());
        let login = Login::test("ann@example.com", "wrong");
        for damaged in [&b"[{\"login\":"[..], b"", b"\0\0\0", b"\xff\xfe"] {
            folder.write(RESULT, damaged);
            assert_eq!(private.attempts(&login).verdict, Verdict::Lost);
        }
        // Somebody allows one try. For all others it is still unknown.
        private.remember(&login, Attempts::default()).unwrap();
        assert_eq!(private.attempts(&login), Attempts::default());
        for n in 0..MOST_RECORDS + 5 {
            let other = Login::test("bob@example.com", &n.to_string());
            assert_eq!(private.attempts(&other).verdict, Verdict::Lost);
            private.remember(&other, Attempts::default()).unwrap();
        }
        assert_eq!(private.attempts(&login).verdict, Verdict::Lost);
    }

    #[test]
    fn a_verdict_is_only_for_the_login_that_was_tried() {
        let folder = Folder::new("account-verdict");
        let private = Private::test(folder.path());
        let login = Login::test("ann@example.com", "wrong");
        assert_eq!(private.attempts(&login), Attempts::default());
        let refused = Attempts {
            verdict: Verdict::Refused,
            open: 0,
        };
        private.remember(&login, refused).unwrap();
        assert_eq!(private.attempts(&login), refused);
        let other = Login::test("ann@example.com", "right");
        assert_eq!(private.attempts(&other), Attempts::default());
        let text = fs::read_to_string(folder.path().join(RESULT)).unwrap();
        assert!(!text.contains("ann") && !text.contains("wrong"));
        assert_eq!(login.mark().len(), 64);
        assert!(login.mark().bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn a_login_never_shows_itself() {
        let login = Login::test("Ann.Smith@example.com", "secret");
        assert_eq!(format!("{login:?}"), "Login");
        assert_eq!(login.hint(), "A•••••@example.com");
        assert_eq!(Login::test("ann", "x").hint(), "a•••••");
        assert_eq!(
            login.owner(),
            Login::test(" ann.smith@example.com ", "y").owner()
        );
        assert_ne!(
            login.owner(),
            Login::test("bob@example.com", "secret").owner()
        );
        assert_eq!(login.owner().len(), 8);
    }
}
