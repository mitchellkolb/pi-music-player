//! Text from the music site: HTML codes, and comparing titles that are written differently.

/// Names from strangers can be anything.
const LONGEST: usize = 300;

/// The names of the characters 160 to 255, in order.
const LATIN: &str = "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg \
    macr deg plusmn sup2 sup3 acute micro para middot cedil sup1 ordm raquo frac14 frac12 frac34 \
    iquest Agrave Aacute Acirc Atilde Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml Igrave \
    Iacute Icirc Iuml ETH Ntilde Ograve Oacute Ocirc Otilde Ouml times Oslash Ugrave Uacute \
    Ucirc Uuml Yacute THORN szlig agrave aacute acirc atilde auml aring aelig ccedil egrave \
    eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute ocirc otilde ouml divide \
    oslash ugrave uacute ucirc uuml yacute thorn yuml";
const OTHERS: [(&str, char); 18] = [
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("ndash", '–'),
    ("mdash", '—'),
    ("lsquo", '‘'),
    ("rsquo", '’'),
    ("ldquo", '“'),
    ("rdquo", '”'),
    ("hellip", '…'),
    ("bull", '•'),
    ("trade", '™'),
    ("oelig", 'œ'),
    ("OElig", 'Œ'),
    ("scaron", 'š'),
    ("Scaron", 'Š'),
];

/// Replaces HTML codes such as `&amp;`. Unknown ones stay as they are.
pub fn decode(text: &str) -> String {
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        decoded.push_str(&rest[..at]);
        rest = &rest[at..];
        // The longest name has 6 letters, and numbers aren't much longer.
        let end = rest.bytes().take(12).position(|byte| byte == b';');
        match end.and_then(|end| Some((character(&rest[1..end])?, end))) {
            Some((character, end)) => {
                decoded.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded + rest
}

fn character(code: &str) -> Option<char> {
    if let Some(number) = code.strip_prefix('#') {
        let number = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => number.parse(),
        };
        return number.ok().and_then(char::from_u32);
    }
    let other = OTHERS.iter().find(|(name, _)| *name == code);
    other.map(|(_, character)| *character).or_else(|| {
        let place = LATIN.split_whitespace().position(|name| name == code)?;
        char::from_u32(160 + place as u32)
    })
}

/// With plain quotes instead of curly ones, for comparing texts that somebody typed.
pub fn straight(text: &str) -> String {
    let plain = |c| match c {
        '‘' | '’' | '‚' | '‛' | '′' | '´' | '`' => '\'',
        '“' | '”' | '„' | '‟' | '″' => '"',
        c => c,
    };
    text.chars().map(plain).collect()
}

/// Text that is fit for the screen and for a tag: one line, and not endless.
pub fn tidy(text: &str) -> String {
    let words = text.split(|c: char| c.is_whitespace() || c.is_control());
    let mut tidy = String::new();
    for word in words.filter(|word| !word.is_empty()) {
        if !tidy.is_empty() {
            tidy.push(' ');
        }
        tidy.push_str(word);
        if tidy.len() > LONGEST {
            return tidy.chars().take(LONGEST).collect();
        }
    }
    tidy
}

/// The same for two songs whose title and artist differ only in capitals, accents, spacing,
/// punctuation, HTML codes, "and" against "&", or in how a sharp or a flat is written. `None`
/// if nothing is left to compare.
pub fn key(title: &str, artist: &str) -> Option<String> {
    let title = simplify(&spell_notes(&decode(title).to_lowercase()));
    let artist = simplify(&decode(artist).to_lowercase());
    (!title.is_empty() && !artist.is_empty()).then(|| format!("{title}/{artist}"))
}

/// Whether a file with this name says that it is this song.
pub fn is_named(file: &str, title: &str, artist: &str) -> bool {
    let plain = |text: &str| simplify(&spell_notes(&decode(text).to_lowercase()));
    let (file, title, artist) = (plain(file), plain(title), plain(artist));
    let is_in = |part: &str| !part.is_empty() && file.contains(part);
    is_in(&title) && is_in(&artist)
}

fn simplify(text: &str) -> String {
    let words = text.split(|c: char| c.is_whitespace() || c == '&');
    let words = words.filter(|word| *word != "and");
    let mut simple = String::new();
    // Whether something was left out since the last letter.
    let mut gap = false;
    for word in words {
        for c in word.chars() {
            if !c.is_alphanumeric() {
                gap = true;
                continue;
            }
            // Number 1, 1 isn't number 11.
            if gap && c.is_numeric() && simple.ends_with(char::is_numeric) {
                simple.push(' ');
            }
            gap = false;
            match plain(c) {
                "" => simple.push(c),
                letter => simple.push_str(letter),
            }
        }
        gap = true;
    }
    simple
}

/// Writes "C#", "C♯", "E♭" and "Eb" as "c sharp" and "e flat". Otherwise pieces of music in
/// different keys would have the same name. The text has only small letters.
fn spell_notes(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut spelled = String::new();
    for (n, c) in characters.iter().enumerate() {
        let mut before = characters[..n].iter().rev();
        let next = characters.get(n + 1);
        // A single letter from A to G, which a space may follow.
        let mut is_note = |space: bool| {
            let mut last = before.next();
            while space && last == Some(&' ') {
                last = before.next();
            }
            let single = before.next().is_none_or(|c| !c.is_alphanumeric());
            last.is_some_and(|c| ('a'..='g').contains(c)) && single
        };
        let is_end = next.is_none_or(|c| !c.is_alphanumeric());
        match c {
            '♯' => spelled.push_str(" sharp "),
            '♭' => spelled.push_str(" flat "),
            '♮' => spelled.push_str(" natural "),
            // "In C #2" is only a number.
            '#' if is_note(is_end) => spelled.push_str(" sharp "),
            'b' if is_end && is_note(false) => spelled.push_str(" flat "),
            c => spelled.push(*c),
        }
    }
    spelled
}

/// A letter without its accent, or nothing if it has none.
fn plain(letter: char) -> &'static str {
    match letter {
        'à'..='å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è'..='ë' | 'ē' | 'ė' | 'ę' | 'ě' => "e",
        'ğ' => "g",
        'ì'..='ï' | 'ī' | 'į' | 'ı' => "i",
        'ł' => "l",
        'ñ' | 'ń' | 'ň' => "n",
        'ò'..='ö' | 'ø' | 'ō' | 'ő' => "o",
        'œ' => "oe",
        'ř' => "r",
        'ß' => "ss",
        'ś' | 'ş' | 'š' => "s",
        'ť' => "t",
        'ù'..='ü' | 'ū' | 'ů' | 'ű' => "u",
        'ý' | 'ÿ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_codes_are_replaced() {
        for (code, text) in [
            ("Rock &amp; Roll", "Rock & Roll"),
            ("&#39;Tis &#x2019;til", "'Tis ’til"),
            ("Caf&eacute; &Uuml;ber&nbsp;&yuml;", "Café Über\u{a0}ÿ"),
            // Only once, and nothing else is touched.
            (
                "&amp;amp; A&B & C; &nothing; &#99999999; &",
                "&amp; A&B & C; &nothing; &#99999999; &",
            ),
            ("é&é;&", "é&é;&"),
        ] {
            assert_eq!(decode(code), text);
        }
    }

    #[test]
    fn the_same_song_is_recognized_however_it_is_written() {
        let same = |a: (&str, &str), b: (&str, &str)| key(a.0, a.1) == key(b.0, b.1);
        assert!(same(
            ("The Rain &amp; the Sea", "Zoë  Hall"),
            ("the rain and the sea!", "ZOE HALL")
        ));
        assert!(same(
            ("Longing/Love", "D.E. Fox"),
            ("Longing / Love", "DE Fox")
        ));
        assert!(!same(("Rain", "Ann"), ("Rain 2", "Ann")));
        // The border between title and artist counts, and so do words that contain "and".
        assert!(!same(("Rain A", "nn"), ("Rain", "Ann")));
        assert!(!same(("Sand", "Ann"), ("S", "Ann")));
        assert_eq!(key("?!", "Ann"), None);
        assert!(key("雨", "雪").is_some());
    }

    #[test]
    fn pieces_in_different_keys_are_different_songs() {
        let name = |title| key(title, "Ann").unwrap();
        for same in [
            &[
                "Nocturne in C# Minor",
                "Nocturne in C♯ minor",
                "Nocturne in C&#35; Minor",
                "Nocturne in C # Minor",
                "Nocturne in C-Sharp Minor",
                "Nocturne in c sharp minor",
            ][..],
            &[
                "Waltz in E♭ Major",
                "Waltz in Eb Major",
                "Waltz in E-flat Major",
                "WALTZ IN E FLAT MAJOR",
            ],
            &["Prelude (Bb)", "Prelude B♭"],
            // These are no notes.
            &["Song #1", "Song 1"],
            &["Abba's Web", "Abbas web"],
            &["Etude in C #2", "Etude in C, 2"],
        ] {
            for title in same {
                assert_eq!(name(title), name(same[0]), "{title}");
            }
        }
        for (one, other) in [
            ("Nocturne in C# Minor", "Nocturne in C Minor"),
            ("Waltz in E♭ Major", "Waltz in E Major"),
            ("Waltz in Eb Major", "Waltz in E Major"),
            ("Waltz in Eb", "Waltz in E#"),
            ("Prelude in B♮", "Prelude in B♭"),
            ("Etude 1 1", "Etude 11"),
            ("Etude 1-1", "Etude 11"),
        ] {
            assert_ne!(name(one), name(other), "{one}, {other}");
        }
    }

    #[test]
    fn hostile_text_becomes_one_short_line() {
        assert_eq!(tidy(" a\r\n\0b\u{1b}[31m\tc "), "a b [31m c");
        assert_eq!(tidy(&"é".repeat(5000)).chars().count(), LONGEST);
    }
}
