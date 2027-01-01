# Kōon DSP on Windows: design and phased plan

Status: **proposal, awaiting approval.** No code has been changed.

## Intent

Run the whole Kōon DSP chain system-wide on Windows through Equalizer APO (EAPO), controlled by the
same Slint interface, with the same features as on Linux. The Linux/PipeWire build stays as it is.

Goals: every effect, profiles, per-device assignment, comparison, meters and Liveprog work; an EAPO
setup that the user already has survives installation and removal.

Non-goals: our own APO or driver, VST3, a UI rewrite, a plugin GUI, 32-bit Windows, use in DAWs.
ARM64 comes later (EAPO on ARM64 needs native ARM64 plugins).

It counts as failed if, even with every feature there, it can crash `audiodg.exe`, leave the system
silent, or damage somebody's EAPO configuration.

## What the inspection found

### The DSP is already separate

`koondsp-core`, `koondsp-liveprog` and `koondsp-autoeq` have no Linux dependency and **type-check
for `x86_64-pc-windows-msvc` unmodified**. There is no `AGENTS.md`; `CLAUDE.md` is the only guide.
Phase 1 therefore does not extract a DSP crate. It extracts the layer above.

### Coupling to Linux

| Place | Coupling | On Windows |
|---|---|---|
| `koondsp-daemon/src/audio.rs`, `audio/devices.rs` | PipeWire streams, WirePlumber smart filter, device list, `alsa.components` | New backend: plugin bridge and MMDevice endpoints |
| `koondsp-daemon/src/session.rs` | No OS calls, but owns one in-process `Controls` and mixes *which sound applies* with *preparing kernels and scripts* | Split (Phase 1) |
| `koondsp-daemon/src/server.rs`, `koondsp-ipc/src/lib.rs` | Unix socket, `XDG_RUNTIME_DIR`, mode 0700. The only compile error in `koondsp-ipc` | Named pipe behind a small transport module |
| `koondsp-daemon/src/main.rs` | SIGTERM/SIGINT, `XDG_CONFIG_HOME` | Console/session-end events, `%APPDATA%\koondsp` |
| `koondsp-daemon/src/store.rs` | `is_valid_name` rejects `/` but not `\`, `:`, reserved names (`CON`) or trailing dots | Must be fixed first: `..\x` would leave the directory on Windows |
| `koondsp-ui/src/autostart.rs` | systemd, Flatpak portal (zbus), XDG autostart | `HKCU\...\Run` |
| `koondsp-ui/src/engine.rs`, `instance.rs`, `main.rs` | Unix sockets, `exec()`, XDG app id | Pipe, mutex, spawn and exit |
| `koondsp-ui/src/tray.rs` | `ksni` (D-Bus) | Windows tray implementation |
| `koondsp-ui/src/update.rs` | dpkg, apt, pkexec, `xdg-open` | Installer asset, `ShellExecute` |
| UI strings | "PipeWire is not available" | Text per backend, plus Turkish |
| `koondsp-core/src/calibration.rs` | Logic portable; `HARDWARE_ID` in ALSA notation | Same codec/subsystem ids occur in the HDAUDIO hardware id |

### Real-time audit of `Engine::process`

Already in place: a triple buffer for parameters, atomics for meters, deferred freeing on the
control side, a work budget for scripts, and a counting-allocator test. Left to close:

1. `script.rs` uses `Mutex::try_lock` on the audio thread to take and return a script. It never
   waits, but it is a mutex. Your rule is strict, so it is replaced by a lock-free cell.
2. No `unwrap` or `expect` is on the path, but slice indexing can still panic in theory. Inside
   `audiodg.exe` a panic that leaves an `extern` function aborts the process and **all** sound.
   EAPO's `__try` does not help against an abort. Every plugin entry point needs `catch_unwind`,
   then a permanent bypass for that instance.
3. Reverb buffers are `vec![0.0; n]`, whose pages the system may only provide on first write, which
   would be on the audio thread. `Machine::new` already touches its pages for this reason.

Baseline: `cargo test --workspace --locked` passes. The ignored PipeWire end-to-end tests were not
run for this document and will be before and after Phase 1.

## Facts about Equalizer APO

From the source (GitHub mirror, version 1.4.0; the current release is 1.4.2, so to be confirmed
there):

| Fact | Consequence |
|---|---|
| Hosts **VST2 only**: `VSTPluginMain`, `AEffect`, `processReplacing` with `float` | VST3 is ruled out, see below |
| If the first plugin instance fails to initialise, it appears to divide by zero channels | `VSTPluginMain` always returns a valid effect, at worst a bypass |
| One instance per group of *n* channels | See "Channels" |
| Any change below the config directory reloads the configuration, creates **new** instances and fades over 10 ms | Never use config files for live parameters: that resets reverb tails and scripts |
| Two instances exist during a reload | Identity belongs to a connection, not to a device |
| The Configuration Editor runs the full filter engine for its graph | Our DLL also loads in `Editor.exe`; it must not report meters there |
| `Include:` restores `Stage`, `Channel` and `Device` afterwards | Our file cannot leak into the user's rules |
| An `Include:` after a non-matching `Device:` or `Stage:` line is skipped | Our line goes at the **top** of `config.txt` |
| Setup gives Users full access to `config`, not to `VSTPlugins` | Only our installer needs administrator rights, the app does not |
| Setup sets `DisableProtectedAudioDG=1` | Unsigned DLLs can load; verify it in diagnostics |
| Licence GPL-2.0-or-later | Compatible with our GPL-3.0-or-later |

## Blockers and risks in the requested design

1. **VST3 does not work with official EAPO.** Only a third-party fork hosts it. Decision: VST2.
   Steinberg no longer licenses the VST2 SDK, so we do not use it. We write the roughly 100 lines
   of ABI that EAPO needs ourselves, from the interface EAPO itself relies on (the GPL VeSTige
   header). Residual risk: this is the usual practice of open-source projects, not legal advice.
2. **Shared memory across sessions is awkward.** `audiodg.exe` runs in session 0 under a service
   account. Creating `Global\` objects needs a privilege that ordinary users lack. Named pipes are
   visible across sessions and need only an access list. **Not verified: whether the token of
   `audiodg.exe` may open our pipe and read `%ProgramData%`.** That is the first thing Phase 2
   tests, on a real machine. Fallback: a file-backed mapping in `%ProgramData%`, polled by the
   plugin's worker thread.
3. **Liveprog hot-reload is not a blocker.** Scripts run in our own VM, without generated code. The
   plugin's worker compiles them; the engine fades over as on Linux.
4. **The interface may not be running** when sound starts (boot, login screen, crash). The plugin
   starts from a saved snapshot, so sound does not depend on our processes.
5. **Windows paths that bypass EAPO:** exclusive-mode WASAPI, ASIO, devices for which EAPO was not
   enabled, and "disable enhancements". We cannot fix these, only show what can be detected.
6. **A loaded DLL is locked.** Updates install under a versioned file name and switch the config.
7. **Linux cannot prove this works.** Wine has no `audiodg.exe`. CI can test the DLL in a host of
   our own; a real Windows machine with EAPO is required at the end of Phases 2 and 3.

## Approaches

**A. Full engine in the plugin, daemon as controller (recommended).** Each plugin instance has its
own `Engine` and a worker thread with its own `Controls`. The daemon still owns state and profiles,
and sends *descriptions* (preset, script, impulse), never pointers. No added latency; sound goes on
without the daemon. Cost: kernels are prepared inside `audiodg.exe`, off the audio thread.

**B. Thin plugin, DSP in our process.** Audio crosses to the daemon and back in shared memory. Easy
to debug, but every buffer depends on scheduling an ordinary process. That breaks "zero dropouts".

**C. Parameters through EAPO config files.** No IPC, but each slider movement rebuilds the plugin,
and there are no meters. Ruled out.

## Architecture

```
koondsp-ui  --named pipe, existing JSON protocol-->  koondsp-daemon (user session)
                                                      Session, Store, endpoints
                                                        |  named pipe: sound, meters, health
                                                        |  %ProgramData%\KoonDSP\bridge: snapshot
                                                        v
EqualizerAPO.dll -> koondsp_vst-<version>.dll    (audiodg.exe, session 0)
                     worker thread: Player + Controls   --triple buffer-->   Engine::process
```

**Player.** New in `koondsp-core`: takes a complete description of a sound plus a sample rate,
prepares kernels, scripts and calibration, and drives `Controls`. Extracted from
`Session::update_engine` and `prepare_*`. Linux uses it in the daemon, Windows in the plugin, so
both platforms run the same code.

**Bridge protocol.** Newline-delimited JSON as today, versioned. The plugin sends `Hello` (protocol,
device, rate, host); the daemon answers with `Sound`. Meters, health and script failures flow back.
Large files (impulses, scripts) are stored once under their content hash in the bridge directory
and referred to by hash. Sizes are limited and everything is validated again in the plugin.

**Snapshot.** The daemon writes the current sound per device, replacing the file in one step. The
plugin reads it before its first buffer, which also makes the EAPO Editor's graph correct.

**Per device.** Windows plays on several outputs at once, Linux routes to one. Each instance gets
the sound of *its* device (assigned profile, or else the general sound). The interface edits that of
the default output. The config file passes the endpoint id to the plugin through `ChunkData`.

**Channels.** The plugin declares 8 inputs and outputs. EAPO then creates one instance per device
with up to 8 channels. Front left/right are processed; the others are delayed by the same 1.5 ms as
the limiter, so that surround stays aligned. Mono is processed as identical left and right. Beyond 8
channels the config restricts us to the first 8.

**Lifecycle.** `effSetSampleRate`/`effSetBlockSize` set up a fresh engine before processing starts.
Any number of frames per call is accepted. `effClose` ends and joins the worker, because EAPO may
unload the DLL right after. No global mutable state.

**Security.** The pipe accepts the current user, SYSTEM and LOCAL SERVICE. The DLL lives in
`Program Files`, never in a user-writable directory. EAPO's config is already writable by all users
and can name any DLL, so our data channel opens no boundary that EAPO keeps closed.

**EAPO files.** `config.txt` gets one marked line at the top: `Include: koondsp.txt`. All else is in
our own `koondsp.txt`, with `If: stage != "capture"` so that microphones are left alone. Editing
preserves encoding and line endings, makes one backup, and refuses if the file is not understood.
Our limiter then runs *before* the user's own rules, so a boost there can still clip; the
diagnostic page says so if it finds other active rules.

## Phases

Each phase ends with format, clippy and all tests on Linux, plus the PipeWire end-to-end tests.

### Phase 1: portable control layer (Linux behaviour unchanged)

1. Run the ignored PipeWire tests once as a reference.
2. Extract `Player` from `Session` into `koondsp-core`; the daemon uses it.
3. Close the three real-time gaps. Extend `tests/realtime.rs` with buffer sizes 0, 1, odd and large,
   changing rates, NaN and infinity, and random valid presets.
4. Put transport and paths behind small modules. The Unix implementation keeps its behaviour.
   Make name validation safe on Windows without invalidating profiles that exist on Linux.
5. Add a Windows CI job that builds and tests core, liveprog, autoeq and ipc.

Done when: Linux tests pass with no user-visible change, and the Windows job is green.

### Phase 2: `koondsp-vst` and bridge

1. **Spike, thrown away afterwards:** a pass-through DLL in real EAPO that opens the pipe, reads
   `%ProgramData%` and logs its token. Decides pipe or fallback. Also confirms the EAPO facts on
   1.4.2 and the config syntax planned above.
2. ABI module, the only place with `unsafe`; `catch_unwind` everywhere; static C runtime.
3. Worker, snapshot and protocol. They also build on Linux, so most tests run there.
4. Windows backend of the daemon: default endpoint, endpoint changes, several instances.
5. Test host that loads the DLL and follows EAPO's exact call order: reload with two instances,
   rate changes, 1/2/6/8 channels, daemon killed mid-stream, corrupt snapshot, slow script.

Done when: the host tests pass in Windows CI, and on a real machine an hour of playback with
constant slider and script changes shows no dropout and no restart of `audiodg.exe`.

### Phase 3: EAPO integration and interface

1. Port tray, autostart, single instance, restart, file dialogs and update check; platform
   dependencies per target.
2. EAPO module: detection (`HKLM\SOFTWARE\EqualizerAPO`), config editing, removal. Config editing is
   plain text handling, tested on Linux against many existing configurations.
3. Diagnostic page, each finding with its remedy: EAPO missing; not enabled for this output;
   enhancements off; protected audio on; DLL missing or wrong architecture; include missing;
   audio service stopped; plugin not connected; version mismatch. English and Turkish.
4. "Remove from Equalizer APO": deletes our line, file and snapshot, and leaves the rest untouched.
   The uninstaller does the same.
5. Installer for the app, daemon and DLL, and a Windows job in the release workflow. Existing asset
   names stay, because installed copies look for them. Version: at most 0.1.3.

Done when: install, use, update and removal work on a clean machine and on one with its own EAPO
rules, and `config.txt` is byte-identical after removal.

## Open points

- A Windows 10/11 x64 machine with EAPO is needed from Phase 2, step 1.
- EAPO is installed by the user from its official site; we link to it and do not bundle it.
- Without a code-signing certificate, SmartScreen will warn about the installer.
- `aws-lc-sys` (TLS, through `ureq`) did not build in a cross-check from Linux. The cause was not
  investigated. To be settled by the Windows CI job before the interface is ported.

## Sources

- [Equalizer APO source, mirror](https://github.com/mirror/equalizerapo): `FilterEngine.cpp`,
  `filters/` (VSTPlugin, Include, Device, Stage), `helpers/`, `Setup/Setup.nsi`,
  `Editor/AnalysisThread.cpp`
- [Equalizer APO 1.4.2](https://sourceforge.net/projects/equalizerapo/files/1.4.2/)
- [Configuration reference](https://sourceforge.net/p/equalizerapo/wiki/Configuration%20reference/)
- [VST3 request, ticket 275](https://sourceforge.net/p/equalizerapo/tickets/275) and the
  [fork with VST3](https://sourceforge.net/projects/eqapo64-with-vst3-support/)
