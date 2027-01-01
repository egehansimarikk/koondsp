<p align="center">
  <img src="assets/icons/io.github.egehansimarikk.koondsp.svg" width="160" alt="Kōon DSP logo">
</p>

<h1 align="center">Kōon DSP</h1>

<p align="center">
  System-wide parametric equalizer and automatic headphone correction for Linux and Windows 11, made for
  Kōon OS.
</p>

<p align="center">
  <a href="https://github.com/egehansimarikk/koondsp/actions/workflows/ci.yml"><img src="https://github.com/egehansimarikk/koondsp/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/Rust-1.97%2B-orange?logo=rust" alt="Rust 1.97 or newer">
  <img src="https://img.shields.io/badge/PipeWire-native-brightgreen" alt="Native PipeWire support">
  <img src="https://img.shields.io/badge/Windows%2011-64--bit-0078D4" alt="Windows 11, 64-bit">
</p>

![Overview with the frequency response and a switch for every part of the signal chain](assets/screenshots/overview.png)

| Platform | How sound is processed |
| --- | --- |
| Linux, x86-64 | A PipeWire filter in a background service |
| Windows 11, 64-bit (x64) | An audio processing object (APO) of our own inside the audio service of Windows |

Both run the same engine, with the same effects and profiles.

## Features

- **Processes all sound**, through a native PipeWire filter on Linux and inside the audio service on
  Windows. It stays out of the way of your volume keys and output selection and runs at the sample
  rate of the hardware. If the engine stops on Linux, sound simply goes straight to the output.
- **A profile for each output.** Plug in your headphones and their equalizer is active; switch back to
  the speakers and theirs returns. Headphone jack and built-in speakers count as separate outputs, on
  Windows only if the driver lists them separately.
- **Twelve factory presets** to start from, such as bass boost, vocal clarity, FPS gaming, natural
  speaker stage and a night mode. One click switches to them, and you can save changes as a profile
  of your own.
- **Studio Modes** for music, movies and games: a ten-band curve with surround, crystalizer, bass
  and smart volume, tuned separately for speakers and headphones. Four sliders adjust the mode you
  have chosen.
- **Laptop Speaker Tuning** (Linux only) for the Tulpar T7 V26.2 (Realtek ALC255, subsystem `1558:2566`): a
  linear-phase filter corrects the built-in speakers. It turns itself off for headphones, Bluetooth
  and every other output, and a switch overrides that for each of them. Other computers do not show
  it.
- **Changes without clicks**, also while you drag a filter during playback.
- **Limiter** that catches peaks above -0.5 dBFS. It looks 1.5 ms ahead, which is the only delay added.
- **Input and output meters**, and a bypass switch for comparing.
- **AutoEQ generator.** Fits 5 to 12 filters that bring a measured frequency response to a target,
  within your limits for boost and Q. It takes about a tenth of a second. The last measurement, target
  and options are still there after a restart.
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
- **Tube warmth** with adjustable drive and even harmonics, oversampled so that no false tones appear.
- **Compressor**, linked between the channels, that measures the mean level or peaks, with a soft
  knee.
- **Reverb** with room size, pre-delay, damping, stereo spread, low and high cut, and five presets
  from a studio booth to an ambient space.
- **Liveprog scripts.** Run effects written in EEL2, as JamesDSP does, with a slider for each of
  their parameters. Six scripts are included, and [you can write your own](#liveprog-scripts).
- **ViPER-DDC import.** `.vdc` files for JamesDSP and ViPER4Android work at every sample rate.
- **Tray icon** for switching profiles and presets and for bypassing. Closing the window hides it
  there, which you can turn off in the settings. Sound is processed whether the interface runs or not.
- **Equalizer APO import and export**, including corner-frequency shelves, bandwidth in octaves and
  decimal commas. Lines that cannot be imported are counted and reported.
- **JSON and CSV import** of filter lists with the usual names for type, frequency, gain and Q.
- **Automatic preamp** that offsets the highest boost exactly.
- **Seven filter types:** peaking, low and high shelf, low, high and band pass, and notch.
- **Material 3 interface** in English and Turkish, with five themes and custom accent colors that
  change without a restart.

![Studio Modes page with the modes, four effect sliders and the speaker calibration switch](assets/screenshots/studio-modes.png)

![AutoEQ with a measured, target and predicted frequency response](assets/screenshots/autoeq.png)

![Liveprog page with a list of scripts and the parameters of one of them](assets/screenshots/liveprog.png)

## Installation

### Linux

Download a package from the [releases page](https://github.com/egehansimarikk/koondsp/releases).
Replace `VERSION` with the version you downloaded.

| System | Command |
| --- | --- |
| Debian, Ubuntu, PikaOS | `sudo apt install ./koondsp-VERSION-x86_64.deb` |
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

Then open Kōon DSP. The first time, it starts the engine and sets it to start on every login. The
engine processes the sound, whether the window is open or not. To stop it from starting on login,
turn off **Start background engine on login** under **Settings**; it stays off. The RPM and the Debian
package also enable the service for all users when they are installed.

> [!IMPORTANT]
> Upgrading from 0.1.0 does not change what you have: if the engine does not start on login, turn the
> setting on once.

How the engine is started depends on the package:

| Package | While the interface runs | On login |
| --- | --- | --- |
| RPM, Debian package, archive | systemd user service; by the interface if that is not enabled | the same service, also with `systemctl --user enable --now koondsp-daemon` |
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

### Windows

You need **Windows 11, 64-bit (x64)** and administrator rights. Download `KoonDSP-Setup.exe` from the
[releases page](https://github.com/egehansimarikk/koondsp/releases).

> [!NOTE]
> The first release for Windows has not been published yet: those up to 0.1.2 contain packages for
> Linux only. The next one will include the installer. Until then, you can
> [build it yourself](#windows-1).

1. Run `KoonDSP-Setup.exe`. It is not signed, so Windows may warn about an unknown publisher. The
   installer only copies files; your sound stays as it is.
2. Open Kōon DSP and select **Set up…** next to your output under **Settings** > **Sound engine in
   Windows**. All sound is interrupted briefly.
3. Read what **Allow unsigned effects?** says, and agree if you accept it (see below).
4. Play something. The output now says that the engine is loaded, and at which rate it runs. If it does
   not, restart Windows.

Each output is set up once. If it does not play any more afterwards, Kōon DSP undoes the change by
itself.

> [!WARNING]
> **The engine is not signed by Microsoft.** Windows only loads it with the protection of its audio
> service turned off, so setting up an output sets `DisableProtectedAudioDG` to 1, after asking you.
> This holds for the whole computer:
>
> - **Security:** any program with administrator rights can then place code in the audio service.
> - **Copy protection (DRM):** some protected films and music may refuse to play.
>
> **Undo everything** and the uninstaller turn the protection on again.

> [!IMPORTANT]
> **Audio enhancements must be on.** With them off, Windows loads no effects at all: sound plays
> unprocessed, and the meters stay silent. Kōon DSP then says so under **Settings** and offers **Turn
> on…**. In Windows, it is under **Settings** > **System** > **Sound** > your output > **Audio
> enhancements**, where **Device Default Effects** is the right choice.

The engine runs in `audiodg.exe`, a part of Windows. **Your equalizer therefore goes on playing after you
quit Kōon DSP**, and after a restart of Windows. The application is only needed to change something and
to switch profiles along with the output. It starts with Windows unless you turn off **Start with
Windows** under **Settings**.

To undo it, under **Settings** > **Sound engine in Windows**:

- **Undo** takes the engine away from one output.
- **Undo everything** takes it away from all of them and restores what was there before, including
  `DisableProtectedAudioDG`. Kōon DSP stays installed.
- **Uninstall…** does the same and removes the program. You can also do that under **Installed apps** in
  the settings of Windows, after quitting Kōon DSP from the tray. If something cannot be restored, the
  uninstaller says so and asks before it goes on. Your profiles stay in `%APPDATA%\koondsp`.

Setting up, **Undo everything** and uninstalling have been verified on Windows 11 with a built-in
Realtek output, which plays as before afterwards. Bluetooth, USB and HDMI outputs have not been tried on
real hardware yet.

## Updating

**Check for updates** under **Settings** looks at the latest release on GitHub. Nothing is contacted
before you select it. What happens next depends on how Kōon DSP was installed:

- **Debian package:** **Install update** downloads the new `.deb`, compares it with the release's
  `SHA256SUMS` and installs it with `apt` through `pkexec`, which asks for your password. A running
  engine service is restarted, and a button restarts the interface. If you cancel, or there is no
  `pkexec`, the command to run in a terminal is shown.
- **RPM, AppImage, archive:** the file to download and the command for it are shown.
- **Flatpak:** your software center takes care of updates.
- **Windows:** the file to download is shown. Quit Kōon DSP from the tray and run the new installer;
  your settings and outputs stay as they are.

On Linux, `koondsp-ui --check-update` prints the same findings in a terminal without changing anything.

## Comparing and watching

- **Compare**, next to the DSP switch, plays the original at the loudness of the processed sound,
  so that louder does not pass for better. The gain it needed is shown; it follows your changes.
  Hiding or closing the window ends the comparison.
- **Settings** shows the sample rate, the buffer (PipeWire's quantum on Linux), the share of each cycle the
  engine needs, and how many buffers were dropped or late. The last number is counted by the engine
  itself; on Linux, `pw-top` shows PipeWire's own.
- **Switch automatically** under **Output devices** turns the profiles per device off without
  forgetting them.

## Correcting a headphone

1. Get a frequency response measurement of your model as a text or CSV file with frequency and level
   columns. Squiglink sites and the AutoEq project offer many.
2. Under **Parametric**, switch to **AutoEQ**, load it and choose a target. In-ear targets only suit in-ear measurements,
   and a target must match the type of measurement rig (see
   [the notes on the bundled targets](crates/koondsp-autoeq/targets/README.md)).
3. Select **Generate equalizer**, then adjust the result under **Bands** if you like.
4. Save it as a profile. Turn on **Use this profile for this device** to have it applied whenever
   this output is in use. Assignments for all outputs are under **Settings**.

Kōon DSP remembers the last measurement, target and options, so you can go on where you left off. A
profile only contains the resulting filters.

Measurements above 10 kHz depend heavily on how the headphone sat on the rig. The correction therefore
fades out there unless you turn that off.

## Notes on the effects

- Sound passes the convolver first, then preamp, ViPER-DDC, parametric and graphic equalizer, bass
  boost, tube, stereo width, crossfeed, reverb, Liveprog, compressor and limiter.
- The automatic preamp accounts for ViPER-DDC and both equalizers, but not for bass boost, which
  limits itself.
- A `.vdc` file contains filters for 44.1 and 48 kHz. At other rates, they are converted such that
  their frequencies stay the same.
- An impulse response that would amplify some frequencies is turned down until it no longer does.
- Responses can have up to 262,144 samples (5.5 s at 48 kHz). Anything after that is cut off, and the
  interface says so.
- Very long responses at 352.8 kHz and above can need more time than small PipeWire buffers allow. If
  you hear dropouts there, use a shorter response or a larger buffer.
- GNOME only shows tray icons with an extension such as AppIndicator. Without a tray, closing the
  window ends the interface.

## Liveprog scripts

A script is a text file in the language EEL2 that changes the samples `spl0` and `spl1`. Lines at the
top describe its parameters:

```
desc: Stereo balance
// @param balance 0 <-100, 100, 1> Balance (%)
//@tr balance Denge (%)

@init
smooth = 1 - exp(-1 / (0.02 * srate));
left = right = 1;

@slider
left_wanted = min(1, 1 - balance / 100);
right_wanted = min(1, 1 + balance / 100);

@sample
left += (left_wanted - left) * smooth;
right += (right_wanted - right) * smooth;
spl0 *= left;
spl1 *= right;
```

- Parameters can also be written as in JamesDSP and JSFX: `balance:0<-100,100,1>Balance (%)`. With
  `<0,2,1{Off,Low,High}>`, they become a choice.
- `@init` runs at the start and after a change of the sample rate, `@slider` after every change of a
  parameter, and `@sample` for every frame. Scripts without `@slider` start over when a parameter
  changes.
- All operators of EEL2 are supported, as well as `loop`, `while`, functions with `local` and
  `instance`, memory such as `buffer[i]`, `memset`, `memcpy`, `rand` and the usual mathematical
  functions. FFT, strings, files and the filter functions built into JamesDSP are not.
- The interface copies imported scripts to `~/.config/koondsp/liveprog`, on Windows to
  `%APPDATA%\koondsp\liveprog`. Edit the copy and select **Reload** to hear the result. Mistakes are
  shown with their line.
- A script that takes too long is stopped, and the sound passes without it. At 48 kHz, it may use
  about 6000 instructions per frame.

To check scripts and measure their load without playing them:

```sh
cargo run --release -p koondsp-liveprog --example check -- script.eel
```

## Building

### Linux

You need Rust 1.97 or newer, a C compiler, libclang, `pkg-config` and the headers of fontconfig and
PipeWire:

```sh
sudo dnf install gcc clang pkgconf-pkg-config fontconfig-devel pipewire-devel   # Fedora
sudo apt install gcc libclang-dev pkg-config libfontconfig-dev libpipewire-0.3-dev   # Debian, Ubuntu

cargo build --release
./target/release/koondsp-ui
```

A Debian package of that build, with the dependencies of the system it is built on (needs
`dpkg-dev`):

```sh
scripts/build-deb.sh koondsp.deb
```

The interface starts the engine next to it, unless one is running or the service is installed.

### Windows

You need Rust 1.97 or newer with the MSVC toolchain, the C++ build tools of Visual Studio and
[Inno Setup 6](https://jrsoftware.org/isinfo.php). With `ISCC.exe` in the `PATH`:

```powershell
cargo build --release --locked -p koondsp-ui -p koondsp-apo
ISCC.exe /DVersion=0.1.2 packaging\windows\koondsp.iss   # makes dist\KoonDSP-Setup.exe
```

### Checks and tools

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

On Linux, a daemon owns the sound, and the interface is its client:

```mermaid
flowchart LR
    ui["koondsp-ui<br>Slint interface"] -- "JSON over Unix socket" --> daemon["koondsp-daemon<br>systemd service or child process"]
    daemon --> files[("~/.config/koondsp<br>TOML, WAV and EEL files")]
    apps["Applications"] --> sink["Kōon DSP<br>Virtual Sink"]
    sink --> engine["DSP engine<br>real-time thread"] --> out["Current output"]
    daemon -- "lock-free snapshots" --> engine
    engine -- "peaks" --> daemon
    ui --> autoeq["koondsp-autoeq<br>curve fitting"]
    autoeq --> core["koondsp-core<br>filter math, presets"]
    core --> liveprog["koondsp-liveprog<br>script compiler and machine"]
    ui --> core
    daemon --> core
```

Windows needs no daemon. The interface decides about the sound and leaves it in files, from which the
engine in the audio service takes it. That is why the last sound plays on without the interface:

```mermaid
flowchart LR
    ui["koondsp.exe<br>interface and session"] --> settings[("%APPDATA%\koondsp<br>TOML, WAV and EEL files")]
    ui -- "sound.json, live.bin" --> bridge[("%ProgramData%\KoonDSP")]
    bridge --> engine
    engine -- "peaks, load" --> bridge
    bridge --> ui
    apps["Applications"] --> engine["audiodg.exe<br>koondsp_apo.dll with the DSP engine"] --> out["Output that was set up"]
    ui -- "once, as administrator" --> registry[("Registry<br>effects of the output")]
```

| Crate | Contents |
| --- | --- |
| `koondsp-core` | Filters, effects, convolver, reverb, limiter, real-time engine, response calculation, preset import |
| `koondsp-liveprog` | Compiler and real-time virtual machine for EEL scripts, and the included scripts |
| `koondsp-autoeq` | Curve parsing, alignment and smoothing, bundled targets, Levenberg–Marquardt solver |
| `koondsp-ipc` | Messages between interface and service, with a blocking client |
| `koondsp-daemon` | PipeWire streams, output detection, profiles and settings. On Windows, the interface uses the last two |
| `koondsp-bridge` | Files through which interface and engine talk on Windows |
| `koondsp-apo` | `koondsp_apo.dll`, the engine as an audio processing object for Windows |
| `koondsp-windows` | Outputs, registry, audio service and administrator rights on Windows |
| `koondsp-ui` | Interface, tray icon, engine start and autostart, themes, plot geometry and translations |

## Releasing

Set `version` in the root `Cargo.toml`, add the release to
`packaging/io.github.egehansimarikk.koondsp.metainfo.xml`, where the screenshot addresses contain it
too, commit, and push a matching tag such as `v0.1.0`. GitHub Actions then builds the packages for
Linux and the installer for Windows, and publishes them with generated release notes.

## License

Kōon DSP is free software under the [GNU General Public License](LICENSE), version 3 or later.

The interface uses [Slint](https://slint.dev) under its GPL-3.0 option. The bundled target curves come
from [AutoEq](https://github.com/jaakkopasanen/AutoEq) and
[modernGraphTool](https://github.com/potatosalad775/modernGraphTool), both under the MIT license.
