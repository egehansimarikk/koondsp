#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds a Debian package from the release build. Needs dpkg-dev. The dependencies are those of the
# system it runs on, so build on the oldest release that the package shall run on.
set -eu
out=$(realpath "${1:?usage: build-deb.sh OUTPUT.deb}")
cd "$(dirname "$0")/.."
repository=$PWD
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/root

# 1.0.0-rc.1 becomes 1.0.0~rc.1, which Debian sorts before 1.0.0.
version=$(sed -n '/^\[workspace\.package\]/,/^\[workspace\./s/^version = "\(.*\)"$/\1/p' Cargo.toml |
    sed 's/-/~/')
[ -n "$version" ] || { echo "cannot read the version from Cargo.toml" >&2; exit 1; }
arch=$(dpkg --print-architecture)

# Independent of the umask of whoever builds.
umask 022
scripts/stage.sh "$root"
# Debian keeps license information here, and the text of the GPL in common-licenses.
rm -r "$root/usr/share/licenses"
install -Dm644 packaging/debian/copyright "$root/usr/share/doc/koondsp/copyright"

# Libraries that the programs are linked with
mkdir -p "$work/debian"
printf 'Source: koondsp\n\nPackage: koondsp\nArchitecture: any\n' >"$work/debian/control"
linked=$(cd "$work" &&
    dpkg-shlibdeps -O root/usr/bin/koondsp-daemon root/usr/bin/koondsp-ui |
    sed -n 's/^shlibs:Depends=//p')
[ -n "$linked" ] || { echo "cannot determine the dependencies" >&2; exit 1; }
# Loaded at runtime, so that no tool can see them: windows on Wayland and X11, OpenGL, keyboard
# and D-Bus
loaded="libdbus-1-3, libegl1, libgl1, libwayland-client0, libwayland-egl1, libx11-6, libx11-xcb1,\
 libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, libxrender1"
# The engine is useless without a sound server and something that routes through it.
services="pipewire, wireplumber, hicolor-icon-theme"

mkdir -p "$root/DEBIAN"
install -m755 packaging/debian/postinst packaging/debian/prerm packaging/debian/postrm \
    "$root/DEBIAN/"
size=$(du -sk --exclude=DEBIAN "$root" | cut -f1)
sed -e "s/@VERSION@/$version/" -e "s/@ARCH@/$arch/" -e "s/@SIZE@/$size/" \
    -e "s/@DEPENDS@/$linked, $loaded, $services/" \
    packaging/debian/control.in >"$root/DEBIAN/control"
(cd "$root" && find usr -type f -print0 | LC_ALL=C sort -z | xargs -0 md5sum >DEBIAN/md5sums)

# The same sources give the same package.
SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$repository" log -1 --format=%ct 2>/dev/null || echo 0)}
export SOURCE_DATE_EPOCH
find "$root" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +
dpkg-deb --root-owner-group --build "$root" "$out"
