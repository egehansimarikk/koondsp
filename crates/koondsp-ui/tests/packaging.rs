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
