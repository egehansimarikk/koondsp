<p align="center">
  <img src="assets/icons/io.github.egehansimarikk.koondsp.svg" width="160" alt="Kōon DSP logo">
</p>

<h1 align="center">Kōon DSP</h1>

<p align="center">
  Parametric equalizer and automatic headphone correction for Linux, made for Kōon OS.
</p>

<p align="center">
  <a href="https://github.com/egehansimarikk/koondsp/actions/workflows/ci.yml"><img src="https://github.com/egehansimarikk/koondsp/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/Rust-1.97%2B-orange?logo=rust" alt="Rust 1.97 or newer">
  <img src="https://img.shields.io/badge/PipeWire-planned-lightgrey" alt="PipeWire: planned">
</p>

![AutoEQ page with a measured, target and predicted frequency response](assets/screenshots/autoeq.png)

> [!IMPORTANT]
> **Kōon DSP does not change your system's sound yet.** This version designs, imports and exports
> equalizers. The PipeWire backend that applies them is the next milestone. Until then, export your
> preset and load it in any program that reads Equalizer APO files.

## Features

**Available now**

- **AutoEQ generator.** Fits 5 to 12 filters that bring a measured frequency response to a target,
  within your limits for boost and Q. It takes about a tenth of a second.
- **Targets included:** Harman IE 2019, Harman OE 2018, IEF Neutral 2023 and diffuse field
  (ISO 11904-1). You can load your own as well.
- **Interactive graph.** Drag filters to move them, scroll to change their Q, and watch the predicted
  response follow.
- **Equalizer APO import and export**, including corner-frequency shelves, bandwidth in octaves and
  decimal commas. Lines that cannot be imported are counted and reported.
- **Automatic preamp** that offsets the highest boost exactly.
- **Seven filter types:** peaking, low and high shelf, low, high and band pass, and notch.
- **Material 3 interface** in English and Turkish, with five themes and custom accent colors that
  change without a restart.

**Planned**

- System-wide processing through PipeWire, and a profile for each output device
- Limiter, crossfeed, stereo width, bass boost, convolver and graphic equalizer
- Saved profiles in the interface (the background service supports them already)
- AutoEQ JSON and CSV presets, tray icon, Flatpak

## Installation

Download a package from the [releases page](https://github.com/egehansimarikk/koondsp/releases).
Replace `VERSION` with the version you downloaded.

| System | Command |
| --- | --- |
| Fedora | `sudo dnf install ./koondsp-VERSION-x86_64.rpm` |
| Fedora Atomic | `rpm-ostree install ./koondsp-VERSION-x86_64.rpm` |
| Any, without installing | `chmod +x koondsp-VERSION-x86_64.AppImage && ./koondsp-VERSION-x86_64.AppImage` |
| Any, from the archive | `sudo tar -C / -xzf koondsp-VERSION-x86_64.tar.gz` |

The packages need glibc 2.39 or newer (Fedora 40, Ubuntu 24.04, Debian 13).

Then start the background service, which stores your settings. The AppImage does this by itself.

```sh
systemctl --user enable --now koondsp-daemon
```

To include Kōon DSP in a `bootc` image:

```dockerfile
COPY koondsp-VERSION-x86_64.rpm /tmp/koondsp.rpm
RUN dnf install -y /tmp/koondsp.rpm && rm /tmp/koondsp.rpm \
    && systemctl --global enable koondsp-daemon.service
```

## Correcting a headphone

1. Get a frequency response measurement of your model as a text or CSV file with frequency and level
   columns. Squiglink sites and the AutoEq project offer many.
2. On the **AutoEQ** page, load it and choose a target. In-ear targets only suit in-ear measurements,
   and a target must match the type of measurement rig (see
   [the notes on the bundled targets](crates/koondsp-autoeq/targets/README.md)).
3. Select **Generate equalizer**, then adjust the result on the **Equalizer** page if you like.
4. Select **Export…** to save it as an Equalizer APO file.

Measurements above 10 kHz depend heavily on how the headphone sat on the rig. The correction therefore
fades out there unless you turn that off.

## Building

You need Rust 1.97 or newer, a C compiler, `pkg-config` and the fontconfig headers:

```sh
sudo dnf install gcc pkgconf-pkg-config fontconfig-devel      # Fedora
sudo apt install gcc pkg-config libfontconfig-dev             # Debian, Ubuntu

cargo build --release
./target/release/koondsp-daemon &
./target/release/koondsp-ui
```

Checks that also run in CI:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
```

Useful while developing:

```sh
# Fit a measurement on the command line
cargo run --release -p koondsp-autoeq --example autoeq -- measurement.csv 10

# Render every page in every theme and language to PNG, without a display
SLINT_BACKEND=headless-software cargo run -p koondsp-ui --features snapshot -- --snapshots shots

# Regenerate the PNG icons after changing the logo
scripts/render-icons.sh
```

## Architecture

```mermaid
flowchart LR
    ui["koondsp-ui<br>Slint interface"] -- "JSON over Unix socket" --> daemon["koondsp-daemon<br>systemd user service"]
    daemon --> files[("~/.config/koondsp<br>TOML files")]
    daemon -. planned .-> pw["PipeWire"]
    ui --> autoeq["koondsp-autoeq<br>curve fitting"]
    autoeq --> core["koondsp-core<br>filter math, presets"]
    ui --> core
    daemon --> core
```

| Crate | Contents |
| --- | --- |
| `koondsp-core` | Biquad filters, response calculation, automatic preamp, Equalizer APO files |
| `koondsp-autoeq` | Curve parsing, alignment and smoothing, bundled targets, Levenberg–Marquardt solver |
| `koondsp-ipc` | Messages between interface and service, with a blocking client |
| `koondsp-daemon` | Stores the current settings and profiles |
| `koondsp-ui` | Interface, themes, plot geometry and translations |

## Releasing

Set `version` in the root `Cargo.toml`, add the release to
`packaging/io.github.egehansimarikk.koondsp.metainfo.xml`, commit, and push a matching tag such as
`v0.1.0`. GitHub Actions then builds the packages and publishes them with generated release notes.

## License

Kōon DSP is free software under the [GNU General Public License](LICENSE), version 3 or later.

The interface uses [Slint](https://slint.dev) under its GPL-3.0 option. The bundled target curves come
from [AutoEq](https://github.com/jaakkopasanen/AutoEq) and
[modernGraphTool](https://github.com/potatosalad775/modernGraphTool), both under the MIT license.
