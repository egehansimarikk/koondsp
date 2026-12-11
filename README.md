<p align="center">
  <img src="assets/icons/io.github.egehansimarikk.koondsp.svg" width="160" alt="Kōon DSP logo">
</p>

<h1 align="center">Kōon DSP</h1>

<p align="center">
  System-wide parametric equalizer and automatic headphone correction for Linux, made for Kōon OS.
</p>

<p align="center">
  <a href="https://github.com/egehansimarikk/koondsp/actions/workflows/ci.yml"><img src="https://github.com/egehansimarikk/koondsp/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/Rust-1.97%2B-orange?logo=rust" alt="Rust 1.97 or newer">
  <img src="https://img.shields.io/badge/PipeWire-native-brightgreen" alt="Native PipeWire support">
</p>

![AutoEQ page with a measured, target and predicted frequency response](assets/screenshots/autoeq.png)

## Features

- **Processes all sound** through a native PipeWire filter. It stays out of the way of your volume
  keys and output selection, runs at the sample rate of the hardware, and if its engine stops, sound
  simply goes straight to the output.
- **A profile for each output.** Plug in your headphones and their equalizer is active; switch back to
  the speakers and theirs returns. Headphone jack and built-in speakers count as separate outputs.
- **Twelve factory presets** to start from, such as bass boost, vocal clarity, FPS gaming, natural
  speaker stage and a night mode. One click switches to them, and you can save changes as a profile
  of your own.
- **Changes without clicks**, also while you drag a filter during playback.
- **Limiter** that catches peaks above -0.1 dBFS. It looks 1.5 ms ahead, which is the only delay added.
- **Input and output meters**, and a bypass switch for comparing.
- **AutoEQ generator.** Fits 5 to 12 filters that bring a measured frequency response to a target,
  within your limits for boost and Q. It takes about a tenth of a second.
- **Targets included:** Harman IE 2019, Harman OE 2018, IEF Neutral 2023 and diffuse field
  (ISO 11904-1). You can load your own as well.
- **Interactive graph.** Drag filters to move them, scroll to change their Q, and watch the predicted
  response follow.
- **Graphic equalizer** with 10 or 31 ISO bands. Move one band, pull its neighbors along, or draw the
  whole curve.
- **Convolver** for mono, stereo and true stereo WAV impulse responses. It adds no delay and converts
  them to the sample rate in use.
- **Crossfeed** in the manner of bs2b, with its Default, Chu Moy and Jan Meier settings or your own.
- **Stereo width** from mono to 200 %. The mono sum always stays the same.
- **Bass boost** that holds back by itself when the bass is already loud.
- **Tray icon** for switching profiles and presets and for bypassing. Closing the window hides it
  there, which you can turn off in the settings. Sound is processed whether the interface runs or not.
- **Equalizer APO import and export**, including corner-frequency shelves, bandwidth in octaves and
  decimal commas. Lines that cannot be imported are counted and reported.
- **JSON and CSV import** of filter lists with the usual names for type, frequency, gain and Q.
- **Automatic preamp** that offsets the highest boost exactly.
- **Seven filter types:** peaking, low and high shelf, low, high and band pass, and notch.
- **Material 3 interface** in English and Turkish, with five themes and custom accent colors that
  change without a restart.

![Effects page with bass boost, convolver, crossfeed and stereo width](assets/screenshots/effects.png)

## Installation

Download a package from the [releases page](https://github.com/egehansimarikk/koondsp/releases).
Replace `VERSION` with the version you downloaded.

| System | Command |
| --- | --- |
| Fedora | `sudo dnf install ./koondsp-VERSION-x86_64.rpm` |
| Fedora Atomic | `rpm-ostree install ./koondsp-VERSION-x86_64.rpm` |
| Any, without installing | `chmod +x koondsp-VERSION-x86_64.AppImage && ./koondsp-VERSION-x86_64.AppImage` |
| Any, from the archive | `sudo tar -C / -xzf koondsp-VERSION-x86_64.tar.gz` |
| Any, as a Flatpak | [Build it from the manifest](packaging/flatpak/README.md) |

The packages need glibc 2.39 or newer (Fedora 40, Ubuntu 24.04, Debian 13) and PipeWire.

> [!NOTE]
> Automatic routing needs **WirePlumber 0.5 or newer** (`wireplumber --version`). Ubuntu 24.04 and
> Debian 12 have 0.4. There, *Kōon DSP Virtual Sink* is an ordinary output that you have to select
> in the sound settings yourself.

Then open Kōon DSP and turn on **Start background engine on login** under **Settings**. The engine
processes the sound, whether the window is open or not. How it is started depends on the package:

| Package | While the interface runs | On login |
| --- | --- | --- |
| RPM, archive | systemd user service | the same service, also with `systemctl --user enable --now koondsp-daemon` |
| AppImage | started by the interface if necessary | XDG autostart entry |
| Flatpak | started by the interface if necessary | autostart entry of the desktop portal |

An engine that the interface has started ends when you quit it from the tray. One that was started on
login stays.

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
4. Save it as a profile. Turn on **Use this profile for this device** to have it applied whenever
   this output is in use. Assignments for all outputs are under **Settings**.

Measurements above 10 kHz depend heavily on how the headphone sat on the rig. The correction therefore
fades out there unless you turn that off.

## Notes on the effects

- Sound passes the convolver first, then preamp, parametric and graphic equalizer, bass boost, stereo
  width, crossfeed and limiter.
- The automatic preamp accounts for both equalizers, but not for bass boost, which limits itself.
- An impulse response that would amplify some frequencies is turned down until it no longer does.
- Responses can have up to 262,144 samples (5.5 s at 48 kHz). Anything after that is cut off, and the
  interface says so.
- Very long responses at 352.8 kHz and above can need more time than small PipeWire buffers allow. If
  you hear dropouts there, use a shorter response or a larger buffer.
- GNOME only shows tray icons with an extension such as AppIndicator. Without a tray, closing the
  window ends the interface.

## Building

You need Rust 1.97 or newer, a C compiler, libclang, `pkg-config` and the headers of fontconfig and
PipeWire:

```sh
sudo dnf install gcc clang pkgconf-pkg-config fontconfig-devel pipewire-devel   # Fedora
sudo apt install gcc libclang-dev pkg-config libfontconfig-dev libpipewire-0.3-dev   # Debian, Ubuntu

cargo build --release
./target/release/koondsp-ui
```

The interface starts the engine next to it, unless one is running or the service is installed.

Checks that also run in CI:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
# Plays, switches and records in a private PipeWire session, never in yours
cargo test -p koondsp-daemon --test pipewire -- --ignored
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
    ui["koondsp-ui<br>Slint interface"] -- "JSON over Unix socket" --> daemon["koondsp-daemon<br>systemd service or child process"]
    daemon --> files[("~/.config/koondsp<br>TOML and WAV files")]
    apps["Applications"] --> sink["Kōon DSP<br>Virtual Sink"]
    sink --> engine["DSP engine<br>real-time thread"] --> out["Current output"]
    daemon -- "lock-free snapshots" --> engine
    engine -- "peaks" --> daemon
    ui --> autoeq["koondsp-autoeq<br>curve fitting"]
    autoeq --> core["koondsp-core<br>filter math, presets"]
    ui --> core
    daemon --> core
```

| Crate | Contents |
| --- | --- |
| `koondsp-core` | Filters, effects, convolver, limiter, real-time engine, response calculation, preset import |
| `koondsp-autoeq` | Curve parsing, alignment and smoothing, bundled targets, Levenberg–Marquardt solver |
| `koondsp-ipc` | Messages between interface and service, with a blocking client |
| `koondsp-daemon` | PipeWire streams, output detection, profiles and settings |
| `koondsp-ui` | Interface, tray icon, engine start and autostart, themes, plot geometry and translations |

## Releasing

Set `version` in the root `Cargo.toml`, add the release to
`packaging/io.github.egehansimarikk.koondsp.metainfo.xml`, where the screenshot addresses contain it
too, commit, and push a matching tag such as `v0.1.0`. GitHub Actions then builds the packages and
publishes them with generated release notes.

## License

Kōon DSP is free software under the [GNU General Public License](LICENSE), version 3 or later.

The interface uses [Slint](https://slint.dev) under its GPL-3.0 option. The bundled target curves come
from [AutoEq](https://github.com/jaakkopasanen/AutoEq) and
[modernGraphTool](https://github.com/potatosalad775/modernGraphTool), both under the MIT license.
