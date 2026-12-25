# Pi Music Player

A touchscreen music player for a Raspberry Pi 3B+, written in Rust with Slint.

It plays the MP3 files in one folder, in random order, and starts by itself after a boot.

## Songs

Put the songs in `/var/lib/pi-music/songs` on the Pi, or make that a link to the folder that
holds them. The player reads them into `/var/lib/pi-music/library.db` and never changes or
deletes a song. New songs are found the next time the player starts.

Sound goes to the system's default output through PipeWire's PulseAudio service
(`pipewire-pulse`), so the player follows when that changes.

## Develop on the Mac

- `PI_MUSIC_SONGS=/path/to/songs cargo run` opens the player in a window. There is no sound on
  the Mac, only on the Pi.
- `cargo test` runs the tests.
- `scripts/deploy-pi.sh` builds the working copy and installs it on a Pi you can reach over SSH.
  Run `scripts/sync-pi-libs.sh` once first, and `rustup component add llvm-tools`.

## Release an update

1. Change `version` in `Cargo.toml`, run `cargo build`, and commit.
2. Tag that commit with the same version, for example `git tag v0.3.0`.
3. Push both: `git push origin main v0.3.0`.

GitHub Actions tests, builds and publishes it. Players then get it from their Update button.

## How updates stay safe

The Pi keeps two versions in `/var/lib/pi-music/app`. A new version is checked against its
published checksum and then gets three starts to prove itself. If it crashes, freezes or never
shows its screen, `deploy/select-release` returns to the previous version.

Updates replace the app only. Changes to files in `deploy/` need `scripts/deploy-pi.sh`.

## License

GPL-3.0-only, see [LICENSE](LICENSE). The interface is built with [Slint](https://slint.dev).
