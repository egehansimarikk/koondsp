// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the daemon against a private PipeWire session with two simulated sound cards. The
//! session of the user is never touched.
//!
//! Needs `pipewire`, `wireplumber` 0.5 or later and the PipeWire command line tools:
//! `cargo test -p koondsp-daemon --test pipewire -- --ignored`

#![cfg(unix)]

use std::{
    f64::consts::TAU,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use koondsp_core::{Filter, FilterKind, Preset};
use koondsp_ipc::{AudioStatus, Client, Health, Meters, Request, Response, State};
use tempfile::TempDir;

const TONE_HZ: f64 = 1000.0;
const TONE_LEVEL: f64 = 0.5;

/// Ends the process together with the test, however that ends.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Session {
    // Dropped in this order: clients before servers, files last.
    daemon: Option<Process>,
    _servers: Vec<Process>,
    dir: TempDir,
}

impl Session {
    fn start() -> Self {
        let mut session = Self {
            daemon: None,
            _servers: Vec::new(),
            dir: tempfile::tempdir().unwrap(),
        };
        let pipewire = session.spawn("pipewire", &[]);
        session._servers.push(pipewire);
        session.wait_for("pipewire", |s| s.run("pw-cli", &["info", "0"]).is_some());
        let wireplumber = session.spawn("wireplumber", &["--profile=policy"]);
        session._servers.push(wireplumber);
        for name in ["hw1", "hw2"] {
            let properties = format!(
                "{{ factory.name=support.null-audio-sink node.name={name} \
                 node.description=\"Card {name}\" media.class=Audio/Sink object.linger=true \
                 audio.position=[FL FR] }}"
            );
            session
                .run("pw-cli", &["create-node", "adapter", &properties])
                .expect("pw-cli must create a sink");
        }
        session.set_default("hw1");
        session.start_daemon();
        session.wait_for("output hw1", |s| {
            s.active_device().as_deref() == Some("hw1")
        });
        session
    }

    fn start_daemon(&mut self) {
        self.daemon = Some(self.spawn(env!("CARGO_BIN_EXE_koondsp-daemon"), &[]));
        self.wait_for("daemon", |s| {
            s.try_request(&Request::GetState).is_some_and(
                |r| matches!(r, Response::State { state } if state.audio == AudioStatus::Running),
            )
        });
    }

    fn command(&self, program: &str, arguments: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env("XDG_RUNTIME_DIR", self.dir.path())
            .env("PIPEWIRE_RUNTIME_DIR", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            // Keeps WirePlumber away from the real session.
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env_remove("PIPEWIRE_REMOTE")
            .env_remove("PULSE_SERVER")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn spawn(&self, program: &str, arguments: &[&str]) -> Process {
        let child = self
            .command(program, arguments)
            .stdout(Stdio::null())
            .spawn();
        Process(child.unwrap_or_else(|e| panic!("cannot start {program}: {e}")))
    }

    fn run(&self, program: &str, arguments: &[&str]) -> Option<String> {
        let output = self.command(program, arguments).output().unwrap();
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn wait_for(&self, what: &str, condition: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !condition(self) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out waiting for {what}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn client(&self) -> Option<Client> {
        Client::connect(&self.dir.path().join("koondsp/daemon.sock")).ok()
    }

    fn try_request(&self, request: &Request) -> Option<Response> {
        self.client()?.request(request).ok()
    }

    fn request(&self, request: &Request) -> State {
        match self.try_request(request) {
            Some(Response::State { state }) => *state,
            other => panic!("unexpected answer to {request:?}: {other:?}"),
        }
    }

    fn state(&self) -> State {
        self.request(&Request::GetState)
    }

    fn active_device(&self) -> Option<String> {
        let devices = self.state().devices;
        devices.into_iter().find(|d| d.active).map(|d| d.id)
    }

    /// Levels of the last moments only.
    fn meters(&self) -> Meters {
        let mut client = self.client().unwrap();
        let mut poll = || match client.request(&Request::Poll).unwrap() {
            Response::Live { meters, .. } => meters,
            other => panic!("unexpected {other:?}"),
        };
        // Lets a change take effect and earlier readings expire, then starts afresh.
        thread::sleep(Duration::from_millis(150));
        poll();
        thread::sleep(Duration::from_millis(150));
        poll()
    }

    fn health(&self) -> Health {
        match self.try_request(&Request::Poll) {
            Some(Response::Live { health, .. }) => health,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn set_default(&self, sink: &str) {
        let value = format!("{{\"name\":\"{sink}\"}}");
        self.run(
            "pw-metadata",
            &["0", "default.configured.audio.sink", &value],
        )
        .unwrap();
    }

    /// Plays a sine that nobody but WirePlumber routes anywhere.
    fn play_tone(&self) -> Process {
        let file = self.dir.path().join("tone.wav");
        fs::write(&file, tone(30.0)).unwrap();
        self.spawn("pw-cat", &["-p", file.to_str().unwrap()])
    }

    /// Records what arrives at a sound card while `action` runs.
    fn record(&self, sink: &str, rate: u32, action: impl FnOnce()) -> Vec<f64> {
        let file = self.dir.path().join("recording.wav");
        // Left to itself, WirePlumber would attach the recorder to our sink, which carries the
        // unprocessed sound.
        let recorder = self.spawn(
            "pw-cat",
            &[
                "-r",
                "-P",
                "{ node.autoconnect=false node.name=recorder }",
                "--format",
                "s16",
                "--rate",
                &rate.to_string(),
                file.to_str().unwrap(),
            ],
        );
        for channel in ["FL", "FR"] {
            let from = format!("{sink}:monitor_{channel}");
            let to = format!("recorder:input_{channel}");
            self.wait_for("recorder", |s| s.run("pw-link", &[&from, &to]).is_some());
        }
        action();
        drop(recorder);
        left_channel(&file)
    }

    fn set_graph(&self, key: &str, value: u32) {
        let arguments = ["-n", "settings", "0", key, &value.to_string()];
        self.run("pw-metadata", &arguments).unwrap();
        thread::sleep(Duration::from_millis(500));
    }

    fn links(&self) -> String {
        self.run("pw-link", &["-l"]).unwrap_or_default()
    }
}

fn tone(seconds: f64) -> Vec<u8> {
    let frames = (48_000.0 * seconds) as u32;
    let size = frames * 4;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + size).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    wav.extend(48_000_u32.to_le_bytes());
    wav.extend((48_000_u32 * 4).to_le_bytes());
    wav.extend(b"\x04\0\x10\0data");
    wav.extend(size.to_le_bytes());
    for i in 0..frames {
        let value = TONE_LEVEL * (TAU * TONE_HZ * f64::from(i) / 48_000.0).sin();
        let sample = ((value * 32_767.0).round() as i16).to_le_bytes();
        wav.extend([sample, sample].concat());
    }
    wav
}

/// The recorder is killed, so the sizes in the header cannot be relied on.
fn left_channel(wav: &Path) -> Vec<f64> {
    let bytes = fs::read(wav).unwrap();
    let start = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
    let samples = bytes[start..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|frame| f64::from(i16::from_le_bytes([frame[0], frame[1]])) / 32_768.0);
    // The recorder is connected in the middle of the tone, first one channel, then the other.
    samples.skip_while(|v| *v == 0.0).skip(4800).collect()
}

/// Largest deviation from a continuous sine: x[n-1] + x[n+1] = 2·cos(ω)·x[n].
fn discontinuity(samples: &[f64], rate: f64) -> f64 {
    let factor = 2.0 * (TAU * TONE_HZ / rate).cos();
    samples
        .windows(3)
        .map(|w| (w[0] + w[2] - factor * w[1]).abs())
        .fold(0.0, f64::max)
}

fn preamp(preamp_db: f64) -> Preset {
    Preset {
        preamp_db,
        filters: Vec::new(),
        ..Preset::default()
    }
}

fn assert_level(actual: f32, expected: f64) {
    assert!(
        (f64::from(actual) - expected).abs() < 0.01,
        "level is {actual}, not {expected}"
    );
}

#[test]
#[ignore = "needs PipeWire and WirePlumber"]
fn sound_is_routed_processed_and_survives_the_daemon() {
    let mut session = Session::start();
    let _player = session.play_tone();
    session.wait_for("sound", |s| s.meters().output[0] > 0.1);
    let meters = session.meters();
    assert_level(meters.input[0], TONE_LEVEL);
    assert_level(meters.output[1], TONE_LEVEL);

    session.request(&Request::SetPreset {
        preset: preamp(-6.0206),
    });
    let meters = session.meters();
    assert_level(meters.input[0], TONE_LEVEL);
    assert_level(meters.output[0], TONE_LEVEL / 2.0);
    let recording = session.record("hw1", 48_000, || thread::sleep(Duration::from_secs(1)));
    let peak = recording.iter().copied().fold(0.0, f64::max);
    assert_level(peak as f32, TONE_LEVEL / 2.0);

    session.request(&Request::SetEnabled { enabled: false });
    assert_level(session.meters().output[0], TONE_LEVEL);

    // Without the daemon, the sound goes straight to the hardware.
    session.daemon = None;
    session.wait_for("fallback", |s| {
        let links = s.links();
        !links.contains("koondsp") && links.contains("hw1:playback_FL")
    });
    session.start_daemon();
    session.wait_for("return", |s| s.meters().output[0] > 0.1);
}

#[test]
#[ignore = "needs PipeWire and WirePlumber"]
fn nothing_is_lost_at_any_rate_or_block_size() {
    let session = Session::start();
    session.request(&Request::SetPreset {
        preset: preamp(-6.0206),
    });
    let _player = session.play_tone();
    session.wait_for("sound", |s| s.meters().output[0] > 0.1);
    for (rate, quantum) in [(48_000, 1024), (48_000, 64), (44_100, 256), (48_000, 2048)] {
        session.set_graph("clock.force-rate", rate);
        session.set_graph("clock.force-quantum", quantum);
        let recording = session.record("hw1", rate, || thread::sleep(Duration::from_secs(1)));
        let context = format!("{rate} Hz, {quantum} frames");
        assert!(recording.len() > 30_000, "{context}: {}", recording.len());
        let worst = discontinuity(&recording, f64::from(rate));
        assert!(worst < 2e-3, "{context}: jump of {worst}");
        let peak = recording.iter().copied().fold(0.0, f64::max);
        assert_level(peak as f32, TONE_LEVEL / 2.0);
    }
}

#[test]
#[ignore = "needs PipeWire and WirePlumber"]
fn changes_while_playing_are_inaudible() {
    let session = Session::start();
    let _player = session.play_tone();
    session.wait_for("sound", |s| s.meters().output[0] > 0.1);

    let recording = session.record("hw1", 48_000, || {
        let mut client = session.client().unwrap();
        for i in 0..200_u32 {
            let gain = f64::from(i % 40) / 4.0 - 5.0;
            let freq = 100.0 + f64::from(i * 67 % 3000);
            let preset = Preset {
                preamp_db: -6.0,
                filters: vec![Filter::new(FilterKind::Peaking, freq, gain, 1.0)],
                ..Preset::default()
            };
            client.request(&Request::SetPreset { preset }).unwrap();
            thread::sleep(Duration::from_millis(8));
        }
    });
    assert!(recording.len() > 48_000, "only {} samples", recording.len());
    let worst = discontinuity(&recording, 48_000.0);
    assert!(worst < 2e-3, "jump of {worst}");
}

/// Impulse responses recorded at another rate than that of the graph.
#[test]
#[ignore = "needs PipeWire and WirePlumber"]
fn impulse_responses_are_converted_to_the_rate_of_the_graph() {
    let session = Session::start();
    let _player = session.play_tone();
    session.wait_for("sound", |s| s.meters().output[0] > 0.1);
    let file = session.dir.path().join("half.wav");
    let mut wav = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
    wav.extend(44_100_u32.to_le_bytes());
    wav.extend(88_200_u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data\x02\0\0\0");
    wav.extend(16_384_i16.to_le_bytes());
    fs::write(&file, wav).unwrap();

    let state = session.request(&Request::ImportImpulse {
        path: file.to_str().unwrap().into(),
    });
    assert_eq!(state.impulse.unwrap().sample_rate, 44_100);
    assert_level(session.meters().output[0], TONE_LEVEL / 2.0);
    for rate in [44_100, 48_000] {
        session.set_graph("clock.force-rate", rate);
        assert_level(session.meters().output[0], TONE_LEVEL / 2.0);
        let recording = session.record("hw1", rate, || thread::sleep(Duration::from_secs(1)));
        let worst = discontinuity(&recording, f64::from(rate));
        assert!(worst < 2e-3, "{rate} Hz: jump of {worst}");
    }

    let mut preset = preamp(0.0);
    preset.effects.stereo.enabled = true;
    preset.effects.stereo.width = 2.0;
    preset.effects.crossfeed.enabled = true;
    preset.effects.bass.enabled = true;
    preset.effects.graphic.enabled = true;
    preset.effects.graphic.gains = vec![0.0, 0.0, 0.0, 0.0, 0.0, -6.0206];
    session.request(&Request::SetPreset { preset });
    let level = f64::from(session.meters().output[0]);
    // Crossfeed takes up to 2 dB at 1 kHz.
    assert!((0.19..0.26).contains(&level), "{level}");
}

#[test]
#[ignore = "needs PipeWire and WirePlumber"]
fn scripts_start_over_when_the_rate_of_the_graph_changes() {
    let session = Session::start();
    let _player = session.play_tone();
    session.wait_for("sound", |s| s.meters().output[0] > 0.1);
    let file = session.dir.path().join("half.eel");
    // Silent at any rate other than the one `@init` was run for
    let script = "gain:0.25<0,1>Gain\n@init\nstep = 1 / srate;\n@sample\n\
                  spl0 *= gain * (step * srate == 1); spl1 = spl0;";
    fs::write(&file, script).unwrap();
    let state = session.request(&Request::ImportScript {
        path: file.to_str().unwrap().into(),
    });
    assert_eq!(state.script.unwrap().error, None);
    assert_level(session.meters().output[0], TONE_LEVEL / 4.0);

    let mut preset = state.preset;
    let values = &mut preset.effects.liveprog.values;
    values.insert("gain".into(), 0.5);
    session.request(&Request::SetPreset { preset });
    for rate in [44_100, 48_000] {
        session.set_graph("clock.force-rate", rate);
        assert_level(session.meters().output[0], TONE_LEVEL / 2.0);
        let recording = session.record("hw1", rate, || thread::sleep(Duration::from_secs(1)));
        let worst = discontinuity(&recording, f64::from(rate));
        assert!(worst < 2e-3, "{rate} Hz: jump of {worst}");
    }

    let mut preset = preamp(-20.0);
    preset.effects.tube.enabled = true;
    preset.effects.reverb.enabled = true;
    preset.effects.compressor.enabled = true;
    let state = session.request(&Request::SetPreset { preset });
    assert_eq!(state.script, None);
    let level = session.meters().output[0];
    assert!((0.03..0.15).contains(&level), "{level}");
}

#[test]
#[ignore = "needs PipeWire and WirePlumber"]
fn profiles_follow_the_output() {
    let session = Session::start();
    let _player = session.play_tone();
    let save = |name: &str, gain| {
        session.request(&Request::SaveProfile {
            name: name.into(),
            preset: preamp(gain),
            replace: false,
        });
    };
    save("Second", -12.0412);
    save("General", -6.0206);
    let state = session.request(&Request::AssignProfile {
        device: "hw2".into(),
        profile: Some("Second".into()),
    });
    assert_eq!(state.profile.as_deref(), Some("General"));
    assert_level(session.meters().output[0], TONE_LEVEL / 2.0);

    session.set_default("hw2");
    session.wait_for("hw2", |s| s.active_device().as_deref() == Some("hw2"));
    let state = session.state();
    assert_eq!(state.profile.as_deref(), Some("Second"));
    let labels: Vec<_> = state.devices.iter().map(|d| d.label.as_str()).collect();
    assert!(
        labels.contains(&"Card hw1") && labels.contains(&"Card hw2"),
        "{labels:?}"
    );
    assert_level(session.meters().output[0], TONE_LEVEL / 4.0);
    assert!(session.links().contains("koondsp.playback"));

    // Without automatic switching, the general sound plays on every device.
    session.request(&Request::SetAutoSwitch { enabled: false });
    assert_level(session.meters().output[0], TONE_LEVEL / 2.0);
    session.set_default("hw1");
    session.wait_for("hw1", |s| s.active_device().as_deref() == Some("hw1"));
    session.set_default("hw2");
    session.wait_for("hw2", |s| s.active_device().as_deref() == Some("hw2"));
    assert_eq!(session.state().profile.as_deref(), Some("General"));
    assert_level(session.meters().output[0], TONE_LEVEL / 2.0);
    session.request(&Request::SetAutoSwitch { enabled: true });
    assert_eq!(session.state().profile.as_deref(), Some("Second"));
    assert_level(session.meters().output[0], TONE_LEVEL / 4.0);

    // The device disappears, like headphones that are switched off.
    session.run("pw-cli", &["destroy", "hw2"]).unwrap();
    session.wait_for("hw1", |s| s.active_device().as_deref() == Some("hw1"));
    let state = session.state();
    assert_eq!(state.profile.as_deref(), Some("General"));
    let absent = state.devices.iter().find(|d| d.id == "hw2").unwrap();
    assert!(!absent.connected && absent.label == "Card hw2");
    session.wait_for("sound", |s| s.meters().output[0] > 0.1);
    assert_level(session.meters().output[0], TONE_LEVEL / 2.0);
}

#[test]
#[ignore = "needs PipeWire and WirePlumber"]
fn health_is_reported_and_comparisons_are_matched_in_level() {
    let session = Session::start();
    session.request(&Request::SetPreset {
        preset: preamp(-6.0206),
    });
    let player = session.play_tone();
    session.wait_for("sound", |s| s.meters().output[0] > 0.1);
    session.set_graph("clock.force-quantum", 512);
    thread::sleep(Duration::from_secs(1));
    let health = session.health();
    assert_eq!((health.sample_rate, health.quantum), (48_000, 512));
    assert!(health.is_active);
    assert!(health.load > 0.0 && health.load < 1.0, "{}", health.load);
    println!("{health:?}");

    let meters = session.meters();
    assert!(
        (meters.match_gain_db + 6.02).abs() < 0.2,
        "{}",
        meters.match_gain_db
    );
    let mut client = session.client().unwrap();
    let recording = session.record("hw1", 48_000, || {
        for enabled in [true, false, true, false, true] {
            client.request(&Request::SetCompare { enabled }).unwrap();
            thread::sleep(Duration::from_millis(200));
        }
        // The level of the original, while comparing
        assert_level(session.meters().output[0], TONE_LEVEL / 2.0);
    });
    let worst = discontinuity(&recording, 48_000.0);
    assert!(worst < 2e-3, "jump of {worst}");
    drop(client);
    session.wait_for("end of comparison", |s| !s.state().compare);

    drop(player);
    session.wait_for("silence", |s| !s.health().is_active);
    assert_eq!(session.health().load, 0.0);
}

#[test]
fn the_tone_itself_is_continuous() {
    let dir = tempfile::tempdir().unwrap();
    let path: PathBuf = dir.path().join("tone.wav");
    fs::write(&path, tone(0.5)).unwrap();
    let mut samples = left_channel(&path);
    assert!(discontinuity(&samples, 48_000.0) < 2e-4);
    samples.remove(6000);
    assert!(
        discontinuity(&samples, 48_000.0) > 2e-3,
        "a lost sample must be noticed"
    );
}
