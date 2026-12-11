#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Rasterizes the logo to the standard icon sizes. Needs resvg (cargo install resvg) or rsvg-convert.
set -eu
cd "$(dirname "$0")/../assets/icons"
id=io.github.egehansimarikk.koondsp
for size in 64 128 256 512; do
    mkdir -p "${size}x${size}"
    out="${size}x${size}/$id.png"
    if command -v resvg >/dev/null; then
        resvg --width "$size" --height "$size" "$id.svg" "$out"
    else
        rsvg-convert --width "$size" --height "$size" --output "$out" "$id.svg"
    fi
done
