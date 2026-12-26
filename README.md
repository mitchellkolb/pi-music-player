# Pi Music Player

A touchscreen music player for a Raspberry Pi 3B+, written in Rust with Slint.

It plays the MP3 files in one folder and starts by itself after a boot. Songs can be liked or
disliked, and it plays either all songs or only the liked ones. A disliked song never comes up
again, and its file stays unless removing is switched on (see [Songs](#songs)). The order is random,
and liked songs play twice as often as others. With Shuffle switched off in Settings, it goes by
artist and title, and every song plays once.

## Songs

Put the songs in `/var/lib/pi-music/songs` on the Pi, or make that a link to the folder that
holds them. The player reads them into `/var/lib/pi-music/library.db` and never changes a song. It
only adds new ones, and only with [online music](#online-music). New songs are found the next time
the player starts.

Settings → Storage can remove disliked songs from the card, after a question. This is off at first
and is switched off again by another account. From then on, songs that are disliked later are
deleted too, once the site's own list has them as disliked, which takes about a day. A song stays
if anything about it is unclear, such as a liked song with the same name or a file whose name
doesn't fit. More than 25 new ones at once wait until somebody agrees again.

Likes, dislikes and settings are only in that database, so back it up if they matter. A
damaged one is set aside as `library.db.damaged` and replaced, with every choice that can still
be read.

Settings lists the liked and the disliked songs, the latest first, and takes songs off either
list. A liked song whose file is gone isn't listed, but its like is kept in case it comes back. A
disliked one stays on the list, so that the dislike can be taken back. Storage shows how full the
card is, in GB of 1,000 MB.

## Sound

Sound goes to the system's default output through PipeWire's PulseAudio service
(`pipewire-pulse`). Settings → Speaker chooses between the headphone jack and Bluetooth by
changing that default, so everything on the Pi follows. HDMI is never chosen. The choice is
remembered: with Wired, a speaker that connects doesn't take the music away; with Bluetooth, the
player keeps looking for the speaker, and the headphone jack plays until it is back.

Speakers are paired and connected through BlueZ. The Pi's user must be allowed to talk to it over
D-Bus, which is the default. Nothing can pair with the player unless somebody has just asked for
it on the screen. A pairing is only removed when the speaker itself has lost it and somebody has
just pressed Connect; the player then searches for the speaker to pair it again.

The volume slider sets the system's volume of the output in use, up to 100% for Bluetooth and 85%
for anything else, because more can distort. Wired and Bluetooth outputs each keep their own
level.

If the sound system itself gives no answer for 5 minutes while music should play, only a restart
helps: the sound chip of the Pi can hang like that. The player says so on the screen, saves
everything and restarts the Pi. It does that once, and not again before the music has been heard
and 6 hours have been played. A speaker that is missing or switched off never leads to a restart.

## Online music

The player can also play the songs of a music site that somebody has an account for. It needs two
private files on the Pi, in `~/.config/pi-music-player/` (folder mode 700, files mode 600). Without
them it plays the songs on the device, as always.

- `online.env` has the login: `SITE_USER=…` and `SITE_PASSWORD=…`, one per line. Settings → Account
  can replace it with another one, which is kept beside it in `account.json`.
- `site.json` is the site description below. The player reads it when it starts.

While the connection works, the next song comes from the site, in the order of the site. It is
loaded ahead, so short dropouts aren't heard. A song that is on the device already plays from there
and isn't downloaded. New songs are saved, but as long as liked ones are missing on the device, only
those are, apart from the ones that nobody can find. When the connection fails, the songs on the device go
on, and the site is used again once it has worked for a while. Like and Dislike also reach the site,
and so does taking a song off the disliked ones. Its own lists of likes and dislikes are brought
down about once a day. If one of them is suddenly much shorter, it only counts once it has come on
three days. **Liked songs** always plays from the device, and **Offline only** in Settings leaves
the site alone.

A new song that somebody listens to for 30 seconds is saved in the songs folder with its details
and artwork, unless less than 5 GB would stay free. Existing files are never changed.

A login that the site refuses is never tried again by itself, because that could lock the account.
`signin.json` remembers this. If it is damaged, Settings → Account asks before the login is tried.

### Damaged songs

The player listens to every song on the device once, one every five minutes and only with time that
nothing else needs, and again after 120 days. New songs are checked before they are saved. A song
counts as damaged if it can't be played, or if more than a tenth of it is missing. It is looked
at again a day later, and only removed if it was read exactly the same way and is still damaged.
Songs that the card can't read are never removed. If more than 10 songs seem to be damaged at once,
none is, because then it is probably the card. A liked song that was removed is brought again like
any other that is missing. The journal says which ones were removed.

### The site description

Nothing about a site is in this app. This example shows every field; all but `fresh` and `restore`
are needed, and others aren't allowed.

```json
{
  "version": 1,
  "site": "https://player.example.com/",
  "fresh": "now",
  "signed_out": "door.php",
  "sign_in": {
    "page": "door.php",
    "send_to": "door.php",
    "form": { "who": "{email}", "secret": "{password}", "enter": "1" },
    "welcome": "stage.php",
    "refused": "id=\"enter-button\""
  },
  "requests": {
    "songs": "do/songs.php?count=20",
    "audio": "do/sound.php?name={file}",
    "started": "do/started.php?number={id}",
    "like": "do/like.php?number={id}&title={title}&artist={artist}&album={album}&on=1",
    "unlike": "do/like.php?number={id}&title={title}&artist={artist}&album={album}&on=0",
    "dislike": "do/dislike.php?number={id}",
    "alive": "do/alive.php"
  },
  "worked": "good",
  "song": {
    "id": "number",
    "file": "name",
    "title": "title",
    "artist": "artist",
    "album": "album",
    "milliseconds": "length",
    "liked": "heart",
    "artwork": "picture"
  },
  "favorites": {
    "page": "stage.php",
    "field": "ticket",
    "send_to": "https://www.example.com/lists.php",
    "form": { "ticket": "{field}" },
    "restore": { "ticket": "{field}", "number": "{id}", "what": "back" },
    "parts": {
      "liked": "Your best songs",
      "disliked": "Your worst songs",
      "others": ["Your best artists"],
      "nothing": "Nothing here",
      "id_after": ["takeoff(", "takeback("],
      "between": " by ",
      "end": "</html>"
    }
  }
}
```

- `site` has to use HTTPS and end with `/`. Everything else is relative to it, except that
  `favorites.send_to` may be a complete address on another host. The login only goes to
  `sign_in.send_to`, and the session only to `site` and, if the site allows it, that other host.
- `sign_in`: `page` is fetched for its cookie, then `form` is sent. The site redirects to `welcome`
  if it accepts the login. If a page with the text `refused` comes instead, it doesn't. Requests
  that are redirected to `signed_out`, or answered with 401, mean that the session has ended.
- `requests` are plain GET requests. `{id}`, `{title}`, `{artist}` and `{album}` are filled in and
  encoded; `{file}` is filled in as the site sent it. `fresh` names a parameter that gets the time,
  against caches.
- `songs` answers with a JSON list, and `song` says what its fields are called. The others answer
  with a JSON object whose field `worked` is true, except `audio`, which leads to an MP3 file.
- `favorites`: `page` has a hidden field called `field`, which is sent on in `form`. The answer is an
  HTML page with one song per line, "Title`between`Artist". The texts in `parts` are its headings,
  what stands in a part without songs, what comes right before a song's id in a link (one text or
  several), and what is at the end of a complete page. If any of it is missing, nothing is changed.
  Curly quotes count as straight ones.
- `favorites.restore` is the form that takes back a dislike, sent to the same place. Without it, a
  song that is taken off the disliked ones here stays disliked on the site.

### Liked songs that are missing

A site may only hand out the songs that it wants to play next. If the names of its files are made
from artist, album and title, the player can bring the other liked songs too. How they are named is
in a third private file beside the others. Without it, liked songs only come when the site plays
them. This is an example of `missing.json`:

```json
{
  "version": 1,
  "album_in_link": "album",
  "file": "all/{folder}/{artist}-{album}-{title}.mp3",
  "folders": ["Main", "Winter"],
  "single": "Single",
  "endings": [" - Single", " - EP"]
}
```

- `album_in_link` is the parameter that has the album, in a link on the same line as the song on the
  page with the favorites. `single` stands for the album of a song that came out alone, and
  `endings` are what the name of an album can end with there.
- The player tries up to 15 names for a song: with and without punctuation, brackets and endings, in
  every one of the `folders`. Then it gives up on that song until the site plays it.
- Every song that comes from the site and is played for 40 seconds brings one liked song that is
  missing. Wrong names cost at most three small requests each time.
- If the site has any trouble within an hour of that, nothing is brought for a day. After that only
  every second song brings one, until 20 have arrived.

## Wi-Fi and clock

Settings → Wi-Fi lists the networks in reach and joins them through NetworkManager. The Pi's user
must be allowed to control it, which membership in the `netdev` group usually gives. A network is
only saved once it has worked; when an attempt fails, the player removes what it tried and returns
to the network from before. It can forget the networks that it saved itself, but never changes or
removes others, such as the one from Raspberry Pi Imager. Networks that need a user name (WPA
Enterprise) and outdated ones (WEP) are shown, but can't be joined.

The clock stays hidden until the Pi has got the time from the internet since it was started,
because it has no battery for its own clock. It uses the Pi's time zone.

## Exit to desktop

The last button in Settings has to be held for 3 seconds. It asks systemd to start the desktop
(`lightdm.service`), which stops the player. The Pi starts without the desktop, so any restart
leads back to the player. The Pi's user needs permission for this. The Update button can't deliver
it, so install it by hand once (change the user name in it if yours isn't `music`):

    sudo install -m 644 deploy/50-pi-music-desktop.rules /etc/polkit-1/rules.d/

Without it, the player says that the desktop can't be opened and plays on.

## Develop on the Mac

- `PI_MUSIC_SONGS=/path/to/songs cargo run` opens the player in a window. There is no sound on
  the Mac, only on the Pi, and the Bluetooth speakers and Wi-Fi networks there are imaginary.
  Those networks have the password `password`.
- `PI_MUSIC_WIFI=wlan1` on the Pi chooses another Wi-Fi adapter, for tests with virtual ones.
- `PI_MUSIC_DESKTOP=other.service` on the Pi makes Exit to desktop ask for another service, to see
  what happens when the system refuses.
- `PI_MUSIC_PRIVATE=/path` points to another folder for the private files of online music, and
  `PI_MUSIC_KEEP_FREE` says how many bytes stay free.
- `PI_MUSIC_SOUND_PATIENCE=60` makes a silent sound system count as hung after that many seconds, and
  `PI_MUSIC_PRETEND_RESTART=1` only pretends to restart the Pi.
- `cargo test` runs the tests.
- `scripts/deploy-pi.sh` builds the working copy and installs it on a Pi you can reach over SSH.
  Run `scripts/sync-pi-libs.sh` once first, and `rustup component add llvm-tools`.

## Release an update

1. Change `version` in `Cargo.toml`, run `cargo build`, and commit.
2. Tag that commit with the same version, for example `git tag v0.8.2`.
3. Push `main`, wait until GitHub Actions has tested it, then push the tag:
   `git push origin v0.8.2`.

GitHub Actions tests it again, builds it and publishes it. Players then get it from their Update button.

## How updates stay safe

The Pi keeps two versions in `/var/lib/pi-music/app`. A new version is checked against its
published checksum and then gets three starts to prove itself. If it crashes, freezes or never
shows its screen, `deploy/select-release` returns to the previous version.

Updates replace the app only. Changes to the service and `select-release` in `deploy/` need
`scripts/deploy-pi.sh`.

## License

GPL-3.0-only, see [LICENSE](LICENSE). The interface is built with [Slint](https://slint.dev).
