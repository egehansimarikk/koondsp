#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Builds an AppImage from the release build. Needs appimagetool in PATH or in $APPIMAGETOOL.
set -eu
out=$(realpath "${1:?usage: build-appimage.sh OUTPUT.AppImage}")
cd "$(dirname "$0")/.."
id=io.github.egehansimarikk.koondsp
appdir=$(mktemp -d)
trap 'rm -rf "$appdir"' EXIT

# mktemp creates private directories, which would make the AppImage unreadable for others.
chmod 755 "$appdir"
scripts/stage.sh "$appdir"
install -m755 packaging/AppRun "$appdir/AppRun"
ln -s "usr/share/applications/$id.desktop" "$appdir/$id.desktop"
ln -s "usr/share/icons/hicolor/scalable/apps/$id.svg" "$appdir/$id.svg"
ARCH=$(uname -m) "${APPIMAGETOOL:-appimagetool}" --no-appstream "$appdir" "$out"
