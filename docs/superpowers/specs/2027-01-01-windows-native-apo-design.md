# Native Windows port: our own APO

Replaces `2027-01-01-windows-port-design.md`, which relied on Equalizer APO. Target: Windows 11 x64
26H2 (build 26300). The goal is one `KoonDSP-Setup.exe`, after which moving a slider audibly changes
the sound, without a terminal.

## Status

Everything below exists and has tests. On a real computer (build 26300, Realtek) the installer, attaching,
rolling back and the engine in `audiodg.exe` work, so `DisableProtectedAudioDG` is still respected
there. A preamp of -12 dB lowers the recorded output by 12.0 dB. The engine plays on
after a restart of Windows, and "Undo everything" and uninstalling leave the output clean. Not tried
yet: other devices.

Learned there:

- The threads of `audiodg.exe` have 512 KB of stack, so the engine is created on a thread of our own.
- Services of manufacturers depend on `Audiosrv`, which cannot be stopped before them.
- An effect after ours may level the volume by itself and so undo part of a change.

## Fixed requirements

- `koondsp_apo.dll` contains the real DSP (`Player`/`Engine`), not a passthrough.
- Settings go on playing while the interface is closed (persistent snapshot).
- Uninstalling restores `FxProperties` and `DisableProtectedAudioDG`. If that fails or the device is
  gone, it warns and offers to continue anyway.
- No separate tools or PowerShell scripts. Linux audio code and existing CI stay as they are, and so
  does the version (0.1.2).
- That `DisableProtectedAudioDG` may not work on 26H2 is an accepted risk.

## Crates

- `koondsp-bridge` (portable): `sound.rs` (snapshot), `publisher.rs` (application side),
  `processor.rs` (engine side), `live.rs` (mapped status file), `loaded.rs` (proof of loading).
- `koondsp-apo` (`cdylib`, `koondsp_apo.dll`): hand-written COM object, because the `windows` crate's
  `implement` has no aggregation. CLSID `{899A9DF0-6804-4BBC-81F7-F66ABC9A670E}`.
- `koondsp-windows`: devices, registry, service restart, elevation.
- `koondsp-daemon` is library and binary. On Windows, `Session` runs inside the interface.

## Bridge

Directory `%ProgramData%\KoonDSP`, writable for everyone, created by the installer. Named pipes were
dropped, because access from `audiodg.exe` was never verified.

- `sound.json`: preset, enabled, compare, output kind. Replaced atomically. Scripts are embedded;
  impulse responses are `impulse-<hash>.bin`. Names contain the hash, so new content is reloaded.
- `live.bin`: revision, heartbeats, peaks, load, script failure.
- `loaded-<endpoint>.json`: written by the DLL at `LockForProcess`.
- The DLL reads the snapshot at `LockForProcess`; a worker thread then polls about every 30 ms.
- A comparison ends when the application's heartbeat stops.

## APO

- Float32 only, same format on both sides. Otherwise suggest one with `S_FALSE`.
- Channels beyond the front pair are delayed by the limiter's latency (1.5 ms).
- Silent buffers count as zeros. `catch_unwind` everywhere, then permanent bypass. No allocation,
  lock or I/O on the audio thread. Static CRT.

## Attaching (elevated `koondsp.exe --apo attach|restore`)

- Keys: `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\{guid}\FxProperties`.
  Values `{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},6` (MFX), `,7` (EFX), `,13/14/15` (composite
  SFX/MFX/EFX). Modes: `{d3993a3f-99c2-4402-b5ec-a92a0367664b},6/7`.
- MFX if free, then EFX (not on combined Bluetooth devices). If the endpoint uses composite values,
  append to those. Replace a vendor effect only after asking.
- Backup per value under `HKLM\SOFTWARE\KoonDSP`, which only administrators can write to. Restore
  touches a slot only while it is still ours.
- On access denied, use the backup/restore privileges with `REG_OPTION_BACKUP_RESTORE`.
- Restart `Audiosrv` with the services that depend on it, then play a silent shared stream. Roll back if the device worked before and no
  longer does; suggest a restart of Windows if the DLL was not loaded.

## Interface and installer

- Settings section (English and Turkish): device, attached, really loaded, consent, restore, uninstall.
- Windows parts: `tray-icon`, `HKCU\...\Run`, named mutex and events for the single instance, `ureq`
  with `native-tls`. Updates only open the release page.
- `packaging/windows/koondsp.iss` follows Neiro's script, with `PrivilegesRequired=admin`.
- A workflow of its own builds and uploads the installer, and the release workflow calls it. Only a
  real computer can show whether `audiodg.exe` loads the DLL.
