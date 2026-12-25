//! The on-screen keyboard for passwords and email addresses.

use std::time::{Duration, Instant};

use crate::network::Password;

/// Three rows of characters for each layer. The rest of the keys is always the same.
const LETTERS: [&str; 3] = ["qwertyuiop", "asdfghjkl", "zxcvbnm"];
const NUMBERS: [&str; 3] = ["1234567890", "-/:;()$&@\"", ".,?!'_#"];
const SYMBOLS: [&str; 3] = ["[]{}%^*+=~", "\\|<>`", ".,?!'_#"];
/// Longer than any real email address or password for an account.
const LONGEST_LOGIN: usize = 100;
/// Two taps on Shift within this time keep it on.
const DOUBLE: Duration = Duration::from_millis(400);
/// A Wi-Fi password has 8 to 63 characters. 64 are the key itself, written as a number.
const SHORTEST: usize = 8;
const LONGEST: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Layer {
    #[default]
    Letters,
    Numbers,
    Symbols,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Shift {
    #[default]
    Off,
    /// For the next letter.
    Once,
    Locked,
}

/// A key that doesn't type a character.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Special {
    Shift,
    Delete,
    Letters,
    Numbers,
    Symbols,
}

/// What is being typed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Purpose {
    #[default]
    WiFi,
    Email,
    Password,
}

#[derive(Default)]
pub struct Keyboard {
    purpose: Purpose,
    typed: String,
    pub layer: Layer,
    pub shift: Shift,
    shifted_at: Option<Instant>,
}

impl Keyboard {
    pub fn new(purpose: Purpose) -> Self {
        Self {
            purpose,
            ..Self::default()
        }
    }

    /// What is on the keys of each row.
    pub fn rows(&self) -> [Vec<char>; 3] {
        let rows = match self.layer {
            Layer::Letters => LETTERS,
            Layer::Numbers => NUMBERS,
            Layer::Symbols => SYMBOLS,
        };
        rows.map(|row| row.chars().map(|key| self.shifted(key)).collect())
    }

    /// Types the character that is on a key.
    pub fn type_text(&mut self, key: &str) {
        for key in key.chars().filter(|key| matches!(key, ' '..='~')) {
            let longest = match self.purpose {
                Purpose::WiFi => LONGEST,
                _ => LONGEST_LOGIN,
            };
            if self.typed.len() < longest {
                self.typed.push(key);
            }
            if self.shift == Shift::Once && key.is_ascii_alphabetic() {
                self.shift = Shift::Off;
            }
        }
        self.shifted_at = None;
    }

    pub fn press(&mut self, key: Special, now: Instant) {
        match key {
            Special::Shift => {
                let double = self.shifted_at.is_some_and(|at| now < at + DOUBLE);
                self.shift = match self.shift {
                    Shift::Off => Shift::Once,
                    Shift::Once if double => Shift::Locked,
                    _ => Shift::Off,
                };
                self.shifted_at = Some(now);
                return;
            }
            Special::Delete => {
                self.typed.pop();
            }
            Special::Letters => self.layer = Layer::Letters,
            Special::Numbers => self.layer = Layer::Numbers,
            Special::Symbols => self.layer = Layer::Symbols,
        }
        self.shifted_at = None;
    }

    /// For the screen, either readable or as dots.
    pub fn text(&self, readable: bool) -> String {
        match readable {
            true => self.typed.clone(),
            false => "•".repeat(self.typed.len()),
        }
    }

    pub fn password(&self) -> Password {
        Password(self.typed.clone())
    }

    /// Whether this can be right at all.
    pub fn is_possible(&self) -> bool {
        match (self.purpose, self.typed.len()) {
            (Purpose::Email, _) => is_email(&self.typed),
            (Purpose::Password, length) => length > 0,
            (_, LONGEST) => self.typed.bytes().all(|key| key.is_ascii_hexdigit()),
            (_, length) => (SHORTEST..LONGEST).contains(&length),
        }
    }

    pub fn hint(&self) -> &'static str {
        if self.purpose != Purpose::WiFi {
            return "";
        }
        match self.typed.len() {
            1..SHORTEST => "A password has at least 8 characters.",
            LONGEST if !self.is_possible() => "A password has at most 63 characters.",
            _ => "",
        }
    }

    fn shifted(&self, key: char) -> char {
        match self.shift {
            Shift::Off => key,
            _ => key.to_ascii_uppercase(),
        }
    }
}

fn is_email(text: &str) -> bool {
    let (name, host) = text.split_once('@').unwrap_or_default();
    let host = host.rsplit_once('.');
    let whole = host.is_some_and(|(host, end)| !host.is_empty() && !end.is_empty());
    !name.is_empty() && whole && !text.contains(' ') && text.matches('@').count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Keyboard {
        let mut keyboard = Keyboard::default();
        keyboard.type_text(text);
        keyboard
    }

    #[test]
    fn every_character_of_a_password_is_on_a_key() {
        let mut keyboard = Keyboard::default();
        let mut found = vec![' '];
        for (layer, shift) in [
            (Layer::Letters, Shift::Off),
            (Layer::Letters, Shift::Once),
            (Layer::Numbers, Shift::Off),
            (Layer::Symbols, Shift::Off),
        ] {
            (keyboard.layer, keyboard.shift) = (layer, shift);
            found.extend(keyboard.rows().concat());
        }
        for wanted in ' '..='~' {
            assert!(found.contains(&wanted), "{wanted}");
        }
    }

    #[test]
    fn shift_is_for_one_letter_unless_it_is_pressed_twice() {
        let now = Instant::now();
        let mut keyboard = Keyboard::default();
        keyboard.press(Special::Shift, now);
        // Whatever is on the key is what gets typed.
        let key = keyboard.rows()[0][0].to_string();
        keyboard.type_text(&key);
        let key = keyboard.rows()[0][0].to_string();
        keyboard.type_text(&key);
        assert_eq!(keyboard.text(true), "Qq");

        keyboard.press(Special::Shift, now);
        keyboard.press(Special::Shift, now + DOUBLE / 2);
        keyboard.type_text("A");
        assert_eq!(keyboard.shift, Shift::Locked);
        keyboard.press(Special::Shift, now + DOUBLE * 3);
        assert_eq!(keyboard.shift, Shift::Off);

        // Slowly, the second tap takes the first one back.
        keyboard.press(Special::Shift, now + DOUBLE * 5);
        keyboard.press(Special::Shift, now + DOUBLE * 7);
        assert_eq!(keyboard.shift, Shift::Off);
        // Fast typing isn't a double tap.
        keyboard.press(Special::Shift, now + DOUBLE * 9);
        keyboard.type_text("B");
        keyboard.press(Special::Shift, now + DOUBLE * 9 + DOUBLE / 2);
        assert_eq!(keyboard.shift, Shift::Once);
    }

    #[test]
    fn only_possible_passwords_can_be_tried() {
        for (password, possible) in [
            (String::new(), false),
            ("1234567".into(), false),
            ("12345678".into(), true),
            (" !~ aB9\\".into(), true),
            ("x".repeat(63), true),
            ("x".repeat(64), false),
            ("0123456789abcdefABCDEF0123456789".repeat(2), true),
            // No more fits.
            ("a".repeat(65), true),
        ] {
            assert_eq!(typed(&password).is_possible(), possible, "{password}");
        }
        assert_ne!(typed("1234567").hint(), "");
        assert_ne!(typed(&"x".repeat(64)).hint(), "");
        assert_eq!(typed("12345678").hint(), "");
    }

    #[test]
    fn an_email_and_its_password_have_rules_of_their_own() {
        let typed = |purpose, text| {
            let mut keyboard = Keyboard::new(purpose);
            keyboard.type_text(text);
            keyboard
        };
        for (email, possible) in [
            ("ann@example.com", true),
            ("a.b+c@mail.example.org", true),
            ("ann@example", false),
            ("ann@.com", false),
            ("ann@example.", false),
            ("@example.com", false),
            ("ann@b@example.com", false),
            ("ann smith@example.com", false),
            ("", false),
        ] {
            assert_eq!(
                typed(Purpose::Email, email).is_possible(),
                possible,
                "{email}"
            );
        }
        assert!(typed(Purpose::Password, "x").is_possible());
        assert!(!typed(Purpose::Password, "").is_possible());
        // Longer than a Wi-Fi password may be.
        let long = "x".repeat(80);
        assert_eq!(typed(Purpose::Password, &long).text(true), long);
    }

    #[test]
    fn delete_takes_one_away_and_dots_hide_the_rest() {
        let mut keyboard = typed("secret");
        assert_eq!(keyboard.text(false), "••••••");
        for _ in 0..4 {
            keyboard.press(Special::Delete, Instant::now());
        }
        assert_eq!(keyboard.text(true), "se");
        for _ in 0..4 {
            keyboard.press(Special::Delete, Instant::now());
        }
        assert_eq!(keyboard.text(true), "");
    }
}
