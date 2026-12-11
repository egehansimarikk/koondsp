# Flatpak

## Building

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo

# From the root of the repository. The first command is needed again whenever Cargo.lock changes.
python3 packaging/flatpak/generate-sources.py
flatpak-builder --user --install --install-deps-from=flathub --force-clean \
    packaging/flatpak/build packaging/flatpak/io.github.egehansimarikk.koondsp.yml

flatpak run io.github.egehansimarikk.koondsp
```

`generate-sources.py` writes every crate in `Cargo.lock` with its checksum to `cargo-sources.json`.
flatpak-builder downloads them before the build, which then runs without network access, as Flathub
requires.

To get a single file for another computer, add `--repo=repo` to `flatpak-builder` and then run:

```sh
flatpak build-bundle repo koondsp.flatpak io.github.egehansimarikk.koondsp
```

## How it differs from the other packages

- No service manager can see into the sandbox. The interface starts the engine itself, restarts it if
  it crashes, and ends it on exit after it has saved its settings.
- **Start background engine on login** asks the desktop portal for an autostart entry that runs only
  the engine. The interface finds that engine later and does not start another one.
- `xdg-run/koondsp` contains the socket of the engine. Sharing it with the host is what makes this
  work, and it also prevents two engines if the RPM is installed as well.
- `xdg-config/koondsp` shares profiles and settings with the other packages.
- Access to `pipewire-0` lets the engine add its filter. WirePlumber then routes the sound through it.

## Submitting to Flathub

1. Push the tag of the release. The screenshots in the metainfo file are loaded from that tag.
2. Copy the manifest and `cargo-sources.json` to the Flathub repository. There, replace the source of
   type `dir` with the release:

   ```yaml
   - type: git
     url: https://github.com/egehansimarikk/koondsp.git
     tag: v0.1.0
     commit: FULL_COMMIT_HASH
   ```

3. Check the result:

   ```sh
   flatpak run --command=flatpak-builder-lint org.flatpak.Builder manifest io.github.egehansimarikk.koondsp.yml
   ```
