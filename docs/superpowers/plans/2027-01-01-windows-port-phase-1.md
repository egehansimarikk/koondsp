# Windows Port, Phase 1: Portable Control Layer. Implementation Plan

**Goal:** Everything above the audio backend is reusable on Windows, and a profile file works on
either system, without changing how the Linux version sounds or behaves.

**Spec:** [Windows port design](../specs/2027-01-01-windows-port-design.md), Phase 1, plus the
request for portable profiles (no absolute paths, `schema_version`).

**Execution:** in one session, test first. Commits only when asked for.

## Global constraints

- No change to the sound. The PipeWire end-to-end tests pass before (7 of 7) and after.
- Old files and old daemons keep working. 0.1.2 ignores `schema_version`, so going back works too.
- `unsafe_code` stays denied. No version bump. No new user-visible strings.
- `koondsp-core` opens no files or devices.

## Decisions on portable profiles

- **`schema_version`** is the first key of a profile file, currently 1. A file without it is version
  1, since that is what all releases have written. It rises only for changes that an older program
  would misread; new optional fields do not count. A higher version is refused with a clear error
  rather than played wrongly, and the file is left alone.
- It belongs to the **file**, not to `Preset`: in memory and over IPC there is only one version.
- `state.toml` gets none. It names this computer's devices and is not portable.
- **References** to impulse responses and scripts are names in the collection. Should a file contain
  a path, Unix or Windows, it is reduced to the name when the file is read or written.
- **New names** must be possible on both systems: none of `<>:"/\|?*`, no device names such as
  `CON`, no dot at the end. Files that exist under other names on Linux can still be used, replaced,
  renamed and deleted. Imported files are renamed (`Room: large` becomes `Room_ large`).

## Tasks

### 1. Names and profile files (`koondsp-core/src/name.rs`, `profile.rs`; `store.rs`)

Produces: `name::{is_safe, is_portable, to_portable}`; `profile::{SCHEMA_VERSION, Document}` with
`Document::new(Preset)` and `into_preset() -> Result<Preset, NewerSchema>`.

- [x] Tests: round trip; unversioned file; newer version refused and not overwritten by loading;
      paths of both systems reduced; `builtin/…` ids untouched; old Linux names still usable
- [x] Implement, use in `Store`

### 2. `Player` (`koondsp-core/src/player.rs`; `session.rs`)

Produces: trait `Library { impulse(&self, &str) -> Option<Impulse>; script(&self, &str) ->
Option<String> }`, `Sound`, and `Player` with `connect`, `disconnect`, `set_sample_rate`,
`update(&Sound, &impl Library)`, `forget_impulse`, `forget_script`, `notice_script_failure`.
The daemon's `Store` implements `Library`; `Session` keeps deciding *which* sound applies.

- [x] Test in core with an in-memory library: impulse and script follow the rate; missing items
      leave the rest of the sound alone
- [x] Move the code, adapt `Session`; its existing tests keep their assertions

### 3. Real-time gaps (`script.rs`, `reverb.rs`, `convolver.rs`; `tests/realtime.rs`)

- [x] Test: random valid presets, blocks of 0, 1, 7, 480 and 4096 frames, rates from 8 to 768 kHz,
      NaN and infinity in the input: no allocation, no panic, output finite and below the ceiling
- [x] `Mutex` in `Instance` becomes a lock-free `AtomicCell`, checked at compile time
- [x] Large buffers are written once when they are allocated

### 4. Transport and paths (`koondsp-ipc/src/transport.rs`, `paths.rs`)

Produces: `transport::{Stream, Listener, listen, is_listening}` (Unix only until the spike of Phase 2
has settled what Windows uses), `config_home() -> Option<PathBuf>`.

- [x] Move the socket code of daemon and interface there; `koondsp-ipc` compiles for Windows

### 5. Windows CI

- [x] `.gitattributes` (LF everywhere) and a `windows-latest` job: clippy and tests of core,
      liveprog, autoeq and ipc
- [x] Locally: clippy for the Windows target, tests included

## Review focus

- A profile from a newer version assigned to a device: the general sound plays, the file survives.
- A preset with `C:\Users\…\Room.wav`: reduced to `Room`, and everything else plays.
- `COM1.old`, `CON`, a dot at the end, `..\state`: refused for new names.
- A script or impulse that is missing: reported, the rest of the sound is unaffected.
- Zero frames per call and sudden rate changes: no panic.
