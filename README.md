# Pi Music Player

A touchscreen music player for a Raspberry Pi 3B+, written in Rust with Slint.

It plays the MP3 files in one folder and starts by itself after a boot. Songs can be liked or
disliked, and it plays either all songs or only the liked ones. A disliked song never comes up
again, but its file stays. The order is random unless Shuffle is switched off in Settings; then
it goes by artist and title.

## Songs

Put the songs in `/var/lib/pi-music/songs` on the Pi, or make that a link to the folder that
holds them. The player reads them into `/var/lib/pi-music/library.db` and never changes or
deletes a song. New songs are found the next time the player starts.

Likes, dislikes and settings are only in that database, so back it up if they matter. A
damaged one is set aside as `library.db.damaged` and replaced, with every choice that can still
be read.

Settings lists the liked and the disliked songs, the latest first, and takes songs off either
list. A song whose file is gone isn't listed, but its like or dislike is kept in case it comes
back. Storage shows how full the card is, in GB of 1,000 MB.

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
- `cargo test` runs the tests.
- `scripts/deploy-pi.sh` builds the working copy and installs it on a Pi you can reach over SSH.
  Run `scripts/sync-pi-libs.sh` once first, and `rustup component add llvm-tools`.

## Release an update

1. Change `version` in `Cargo.toml`, run `cargo build`, and commit.
2. Tag that commit with the same version, for example `git tag v0.7.0`.
3. Push both: `git push origin main v0.7.0`.

GitHub Actions tests, builds and publishes it. Players then get it from their Update button.

## How updates stay safe

The Pi keeps two versions in `/var/lib/pi-music/app`. A new version is checked against its
published checksum and then gets three starts to prove itself. If it crashes, freezes or never
shows its screen, `deploy/select-release` returns to the previous version.

Updates replace the app only. Changes to the service and `select-release` in `deploy/` need
`scripts/deploy-pi.sh`.

## License

GPL-3.0-only, see [LICENSE](LICENSE). The interface is built with [Slint](https://slint.dev).
