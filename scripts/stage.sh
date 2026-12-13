#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copies the release build and its data files into a directory laid out like the root file system.
set -eu
dest=${1:?usage: stage.sh DESTINATION}
cd "$(dirname "$0")/.."
id=io.github.egehansimarikk.koondsp
share="$dest/usr/share"

install -Dm755 -t "$dest/usr/bin" target/release/koondsp-daemon target/release/koondsp-ui
install -Dm644 -t "$dest/usr/lib/systemd/user" packaging/systemd/koondsp-daemon.service
install -Dm644 -t "$dest/usr/lib/systemd/user-preset" packaging/systemd/90-koondsp.preset
install -Dm644 -t "$share/applications" "packaging/$id.desktop"
install -Dm644 -t "$share/metainfo" "packaging/$id.metainfo.xml"
install -Dm644 -t "$share/icons/hicolor/scalable/apps" "assets/icons/$id.svg"
for size in 64 128 256 512; do
    install -Dm644 -t "$share/icons/hicolor/${size}x${size}/apps" "assets/icons/${size}x${size}/$id.png"
done
install -Dm644 -t "$share/licenses/koondsp" LICENSE
