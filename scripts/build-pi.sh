#!/bin/sh
# Builds the app for the Pi on this Mac. Output: target/aarch64-unknown-linux-gnu/release/
set -eu
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"
export PI_SYSROOT="${PI_SYSROOT:-$HOME/.cache/pi-music/sysroot}"
[ -d "$PI_SYSROOT/usr/lib" ] || { echo "Pi libraries not found at $PI_SYSROOT" >&2; exit 1; }
host=$(rustc -vV | sed -n 's/^host: //p')
tools="$(rustc --print sysroot)/lib/rustlib/$host/bin"
[ -x "$tools/llvm-ar" ] || { echo "Run: rustup component add llvm-tools" >&2; exit 1; }
export PI_LLD="$tools/gcc-ld/ld.lld"
cross="$PWD/scripts/cross"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$cross/cc"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-Clink-arg=-Wl,--allow-shlib-undefined"
export CC_aarch64_unknown_linux_gnu="$cross/cc"
# Apple's ar cannot index Linux object files.
export AR_aarch64_unknown_linux_gnu="$tools/llvm-ar"
export PKG_CONFIG="$cross/pkg-config" PKG_CONFIG_ALLOW_CROSS=1
exec cargo build --release --target aarch64-unknown-linux-gnu "$@"
