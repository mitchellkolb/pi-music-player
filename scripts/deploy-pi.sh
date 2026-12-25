#!/bin/sh
# Installs this Mac's working copy on the Pi over SSH and restarts the player.
# It also sets up a new Pi: folders, launcher and service. Released updates don't need this.
# Usage: scripts/deploy-pi.sh [user@host]
set -eu
cd "$(dirname "$0")/.."
pi="${1:-music@pi.local}"
opts="-i $HOME/.ssh/pi_music -o IdentitiesOnly=yes -o BatchMode=yes"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
scripts/build-pi.sh
stage=$(ssh $opts "$pi" mktemp -d)
scp -q $opts target/aarch64-unknown-linux-gnu/release/pi-music-player \
  deploy/pi-music.service deploy/select-release "$pi:$stage/"
ssh $opts "$pi" "set -e
  store=/var/lib/pi-music/app
  sudo install -d /opt/pi-music
  sudo install -m 755 $stage/select-release /opt/pi-music/select-release
  sudo install -m 644 $stage/pi-music.service /etc/systemd/system/pi-music.service
  sudo install -d -o music -g music /var/lib/pi-music \$store \$store/releases \$store/releases/$version
  install -m 755 $stage/pi-music-player \$store/releases/$version/.new
  mv \$store/releases/$version/.new \$store/releases/$version/pi-music-player
  rm -r $stage
  rm -f \$store/pending \$store/rejected
  ln -sfn releases/$version \$store/.current.tmp
  mv -fT \$store/.current.tmp \$store/current
  sudo systemctl daemon-reload
  sync
  sudo systemctl enable -q pi-music
  sudo systemctl restart pi-music
  echo \"version $version: \$(systemctl is-active pi-music)\""
