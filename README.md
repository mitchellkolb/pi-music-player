# Pi Music Player

A touchscreen music player for a Raspberry Pi 3B+, written in Rust with Slint.

## Develop on the Mac

- `cargo run` opens the player in a window.
- `cargo test` runs the tests.
- `scripts/deploy-pi.sh` builds the working copy and installs it on a Pi you can reach over SSH.
  Run `scripts/sync-pi-libs.sh` once first, and `rustup component add llvm-tools`.

## Release an update

1. Change `version` in `Cargo.toml`, run `cargo build`, and commit.
2. Tag that commit with the same version, for example `git tag v0.2.0`.
3. Push both: `git push origin main v0.2.0`.

GitHub Actions tests, builds and publishes it. Players then get it from their Update button.

## How updates stay safe

The Pi keeps two versions in `/var/lib/pi-music/app`. A new version is checked against its
published checksum and then gets three starts to prove itself. If it crashes, freezes or never
shows its screen, `deploy/select-release` returns to the previous version.

Updates replace the app only. Changes to files in `deploy/` need `scripts/deploy-pi.sh`.

## License

GPL-3.0-only, see [LICENSE](LICENSE). The interface is built with [Slint](https://slint.dev).
