# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Kōon DSP is a system-wide equalizer and headphone correction for Linux: a PipeWire daemon plus a Slint interface, written in Rust (1.97+, edition 2024). [README.md](README.md) describes the features, the signal chain order, the Liveprog language and installation.

## Commands

Building needs a C compiler, libclang, `pkg-config` and the headers of fontconfig and PipeWire (`libpipewire-0.3-dev`, `libfontconfig-dev`).

```sh
cargo build --release          # ./target/release/koondsp-ui starts the daemon next to it if none runs

# What CI runs (CI adds --locked, so commit Cargo.lock changes)
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings   # includes the Skia feature, which downloads or builds Skia
cargo test --workspace
desktop-file-validate packaging/*.desktop && appstreamcli validate --no-net packaging/*.metainfo.xml

# End-to-end audio test in a private PipeWire session; needs WirePlumber 0.5+, ignored by default
cargo test -p koondsp-daemon --test pipewire -- --ignored
```

Single tests (`koondsp-daemon` and `koondsp-ui` are binary crates, so their tests live inside the modules):

```sh
cargo test -p koondsp-core engine::tests::parameter_changes_do_not_click
cargo test -p koondsp-core --test realtime
cargo test -p koondsp-daemon session::tests::comparing_reaches_the_engine_and_the_clients
cargo test -p koondsp-ui every_ui_string_has_a_turkish_translation
```

Development tools:

```sh
# Every page in every theme and language as PNG, without a display: the way to check UI changes visually
SLINT_BACKEND=headless-software cargo run -p koondsp-ui --features snapshot -- --snapshots shots
cargo run --release -p koondsp-liveprog --example check -- script.eel    # compile a script and measure its load
cargo run --release -p koondsp-autoeq --example autoeq -- measurement.csv 10
scripts/build-deb.sh koondsp.deb     # from the release build; needs dpkg-dev
```

## Architecture

Crate dependencies point one way: `koondsp-liveprog` (EEL compiler and VM) ← `koondsp-core` (DSP, engine, presets) ← `koondsp-autoeq` (curve fitting) and `koondsp-ipc` (protocol) ← `koondsp-daemon` and `koondsp-ui`. `koondsp-core` opens no files or devices. The whole workspace must also build on Windows (CI checks it); socket code belongs in `koondsp-ipc/src/transport.rs`.

**Windows** has no daemon ([design](docs/superpowers/specs/2027-01-01-windows-native-apo-design.md)). `koondsp-apo` is a DLL that the audio service loads and that runs the engine; `Session` runs inside the interface (`koondsp-ui/src/windows/local.rs`). Both talk through files in `%ProgramData%\KoonDSP` (`koondsp-bridge`), so the last sound plays on while the interface is closed. `koondsp-windows` attaches the DLL to an output and undoes that, as administrator. `packaging/windows/koondsp.iss` makes the installer.

**The daemon owns the sound.** `Session` (`koondsp-daemon/src/session.rs`), behind one mutex, holds the current state: which preset applies (one general sound plus one per output device with an assigned profile), the loaded impulse response and script, and persistence through `Store` (TOML/WAV/EEL under `~/.config/koondsp`). It decides *which* sound applies; `Player` (`koondsp-core/src/player.rs`) prepares kernels and scripts for it and drives the engine, so that other hosts can reuse that. The interface is only a client: newline-delimited JSON over `$XDG_RUNTIME_DIR/koondsp/daemon.sock`, one response per request. It polls, and fetches the full `State` when `revision` changes, so every change to `State` must bump the revision. The autoeq solver runs in the UI process.

**Audio path** (`koondsp-daemon/src/audio.rs`): a virtual sink marked as a WirePlumber smart filter, plus a playback stream triggered in the same cycle.

**Real-time rules** (`koondsp-core/src/engine.rs`): `engine::create()` returns `Controls` (control threads) and `Engine` (audio thread), which share only a triple buffer and atomics. `Engine::process` must never allocate, free, lock or make a system call; `tests/realtime.rs` enforces the allocation part with a counting allocator. Consequences:

- `Parameters` is a fixed-size value that clones without allocating.
- Kernels and script instances are passed as `Arc`s, and `Controls` keeps a reference so that they are freed on the control side. They are prepared for one sample rate; after a rate change the session builds new ones.
- Every change crossfades from the old `Chain` to the new one without clicks. Reverb and script exist only once and run between the two faded halves of the chain.

**Interface** (`koondsp-ui`): `ui/backend.slint` is the boundary between the Slint pages and the controller in `src/app.rs`. `src/daemon.rs` talks to the daemon from a background thread and ignores states older than what the user has already changed. `src/engine.rs` supervises a child daemon where no systemd service does (AppImage, Flatpak). `src/workspace.rs` keeps the inputs of AutoEQ (measurement, target, options) in `autoeq.toml`, because profiles only contain the resulting filters. UI tests in `app.rs` drive widgets by accessible label through `i-slint-backend-testing`.

## Conventions

- Every source file starts with `// SPDX-License-Identifier: GPL-3.0-or-later`. `unsafe_code` is denied for the workspace; only the Windows parts that cannot do without allow it.
- A new user-visible string needs `@tr("…")` in Slint and an entry in `koondsp-ui/lang/tr/LC_MESSAGES/koondsp-ui.po`; a test fails on missing and on unused entries. That test lists the `.slint` files by name, so add new ones to it.
- Profile files must work on every computer (`koondsp-core/src/profile.rs`, `name.rs`): names instead of paths, and a `schema_version` that only rises with changes that older programs would misread.
- Old files and old daemons must keep working: add fields to `Persistent`, `Preset`/`Effects` and IPC `State` with serde defaults (an updated UI can meet a daemon that has not restarted yet).
- The dev profile builds the numeric crates with `opt-level = 2`; they are too slow to test otherwise.

## Packaging and releasing

`scripts/stage.sh` defines the installed file layout for the `.tar.gz`, AppImage and `.deb`. The RPM asset list in `crates/koondsp-ui/Cargo.toml` and the Flatpak manifest repeat it separately, so a new installed file has to be added in each. `crates/koondsp-ui/tests/packaging.rs` checks parts of this.

The in-app updater (`koondsp-ui/src/update.rs`) finds release assets by their file names and verifies them against `SHA256SUMS`, so changing names in `.github/workflows/release.yml` affects installed copies.

To release, set the version in the root `Cargo.toml` (`[workspace.package]` and the internal crates under `[workspace.dependencies]`), add the release to `packaging/io.github.egehansimarikk.koondsp.metainfo.xml` including the screenshot URLs, and update the tag in `packaging/flatpak/README.md`. Then push a matching `v*` tag.
