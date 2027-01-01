// SPDX-License-Identifier: GPL-3.0-or-later
//! The files that make the engine start on login, and their place in the packages.

const UNIT: &str = include_str!("../../../packaging/systemd/koondsp-daemon.service");
const PRESET: &str = include_str!("../../../packaging/systemd/90-koondsp.preset");
const STAGE: &str = include_str!("../../../scripts/stage.sh");
const MANIFEST: &str = include_str!("../Cargo.toml");

/// Lines that are neither empty nor comments.
fn settings(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// The lines of one section of a unit file.
fn section<'a>(unit: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> {
    settings(unit)
        .skip_while(move |line| *line != name)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
}

#[test]
fn the_service_starts_on_login_after_pipewire() {
    let has = |name, line| section(UNIT, name).any(|l| l == line);
    assert!(has("[Unit]", "After=pipewire.service wireplumber.service"));
    assert!(has("[Service]", "ExecStart=/usr/bin/koondsp-daemon"));
    assert!(has("[Install]", "WantedBy=default.target"));
}

#[test]
fn the_preset_enables_the_service() {
    assert_eq!(
        settings(PRESET).collect::<Vec<_>>(),
        ["enable koondsp-daemon.service"]
    );
}

#[test]
fn the_packages_contain_the_service_and_the_preset() {
    let manifest: toml::Table = toml::from_str(MANIFEST).unwrap();
    let rpm = &manifest["package"]["metadata"]["generate-rpm"];
    let assets = rpm["assets"].as_array().unwrap();
    for (name, directory) in [
        ("koondsp-daemon.service", "/usr/lib/systemd/user"),
        ("90-koondsp.preset", "/usr/lib/systemd/user-preset"),
    ] {
        let source = format!("../../packaging/systemd/{name}");
        let dest = format!("{directory}/{name}");
        assert!(
            assets.iter().any(|asset| {
                asset["source"].as_str() == Some(&source) && asset["dest"].as_str() == Some(&dest)
            }),
            "the RPM lacks {name}"
        );
        // The archive and the AppImage
        let line = format!("install -Dm644 -t \"$dest{directory}\" packaging/systemd/{name}\n");
        assert!(STAGE.contains(&line), "stage.sh lacks {name}");
    }
    // As the macro %systemd_user_post does, which applies the preset.
    let script = rpm["post_install_script"].as_str().unwrap();
    assert!(script.contains("install-user-units koondsp-daemon.service"));
}

#[test]
fn releases_contain_a_debian_package_that_the_updater_can_find() {
    const WORKFLOW: &str = include_str!("../../../.github/workflows/release.yml");
    // The updater looks for the suffix and the architecture in the name.
    assert!(WORKFLOW.contains("name=\"koondsp-${GITHUB_REF_NAME#v}-$(uname -m)\""));
    assert!(WORKFLOW.contains("scripts/build-deb.sh \"dist/$name.deb\""));
    // Its checksum is listed with those of the other files.
    let deb = WORKFLOW.find("scripts/build-deb.sh").unwrap();
    assert!(deb < WORKFLOW.find("sha256sum -- * > SHA256SUMS").unwrap());
}

#[test]
fn releases_contain_the_installer_for_windows() {
    const RELEASE: &str = include_str!("../../../.github/workflows/release.yml");
    const INSTALLER: &str = include_str!("../../../.github/workflows/windows-installer.yml");
    const SCRIPT: &str = include_str!("../../../packaging/windows/koondsp.iss");
    assert!(RELEASE.contains("uses: ./.github/workflows/windows-installer.yml"));
    assert!(settings(RELEASE).any(|l| l == "needs: windows"));
    assert!(settings(INSTALLER).any(|l| l == "workflow_call:"));
    // The updater looks for this name.
    assert!(SCRIPT.contains("OutputBaseFilename=KoonDSP-Setup"));
    assert!(settings(INSTALLER).any(|l| l == "path: dist/KoonDSP-Setup.exe"));
    for workflow in [RELEASE, INSTALLER] {
        assert!(settings(workflow).any(|l| l == "name: KoonDSP-Setup"));
    }
    // Its checksum is listed with those of the other files.
    let fetched = RELEASE.find("actions/download-artifact").unwrap();
    assert!(fetched < RELEASE.find("sha256sum -- * > SHA256SUMS").unwrap());
}

#[test]
fn the_debian_package_is_laid_out_like_the_others_and_enables_the_service() {
    const BUILD: &str = include_str!("../../../scripts/build-deb.sh");
    const POSTINST: &str = include_str!("../../../packaging/debian/postinst");
    assert!(BUILD.contains("scripts/stage.sh \"$root\""));
    assert!(POSTINST.contains("unit=koondsp-daemon.service\n"));
    assert!(POSTINST.contains("deb-systemd-helper --user enable \"$unit\""));
    // deb-systemd-invoke knows no "try-restart" for user services.
    assert!(POSTINST.contains("deb-systemd-invoke --user restart \"$unit\""));
}

#[test]
fn docks_group_the_window_with_the_desktop_entry() {
    const ENTRY: &str = include_str!("../../../packaging/io.github.egehansimarikk.koondsp.desktop");
    const MAIN: &str = include_str!("../src/main.rs");
    let id = "io.github.egehansimarikk.koondsp";
    assert!(settings(ENTRY).any(|l| l == format!("StartupWMClass={id}")));
    assert!(MAIN.contains(&format!("set_xdg_app_id(\"{id}\")")));
}
