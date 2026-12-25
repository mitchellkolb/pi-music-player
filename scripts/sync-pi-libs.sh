#!/bin/sh
# Copies the Pi's libraries and headers to this Mac so build-pi.sh can link against them.
# Usage: scripts/sync-pi-libs.sh [user@host]
set -eu
pi="${1:-music@pi.local}"
dest="${PI_SYSROOT:-$HOME/.cache/pi-music/sysroot}"
lib=/usr/lib/aarch64-linux-gnu
gcc=/usr/lib/gcc/aarch64-linux-gnu
copy() { rsync -a -e "ssh -i $HOME/.ssh/pi_music -o IdentitiesOnly=yes -o BatchMode=yes" "$@"; }

mkdir -p "$dest$lib" "$dest$gcc" "$dest/usr/include"
[ -e "$dest/lib" ] || ln -s usr/lib "$dest/lib"
# Small static stubs the linker asks for, then shared libraries without the very large ones.
copy --include='libc_nonshared.a' --include='libutil.a' --include='librt.a' --include='libdl.a' \
  --include='libpthread.a' --include='libm.a' --exclude='*.a' --exclude='*/' --max-size=12m \
  "$pi:$lib/" "$dest$lib/"
copy "$pi:$lib/pkgconfig" "$dest$lib/"
copy --include='libgcc.a' --include='libgcc_eh.a' --exclude='*.a' --exclude='cc1*' --exclude='lto*' \
  "$pi:$gcc/" "$dest$gcc/"
copy "$pi:/usr/include/" "$dest/usr/include/"
# Debian links some kernel headers to this folder.
mkdir -p "$dest/usr/lib/linux"
copy "$pi:/usr/lib/linux/uapi" "$dest/usr/lib/linux/"
copy "$pi:$lib/ld-linux-aarch64.so.1" "$dest/usr/lib/"
echo "Pi libraries copied to $dest"
