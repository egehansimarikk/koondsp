// SPDX-License-Identifier: GPL-3.0-or-later
//! The engine's side: follows what the application publishes, and reports how the engine is doing.
//!
//! All of this belongs on a thread of its own. The audio thread only has the [`Engine`] and
//! [`Live::record`].

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use koondsp_core::{engine::Engine, player::Player};

use crate::{
    failure,
    live::Live,
    sound::{Library, Snapshot},
};

/// How often the worker looks for changes.
const POLL_INTERVAL: Duration = Duration::from_millis(30);
/// The engine is a large value that is built on the stack, and the threads of the audio service only
/// have half a megabyte.
const STACK_SIZE: usize = 8 * 1024 * 1024;
/// Without a sign of life for this long, the application is gone.
const APPLICATION_TIMEOUT: Duration = Duration::from_secs(2);

/// Control side of one engine inside another process.
#[derive(Debug)]
pub struct Processor {
    dir: PathBuf,
    live: Arc<Live>,
    player: Player,
    snapshot: Option<Snapshot>,
    /// The last one that was looked at.
    revision: u32,
    /// Last count of the application, and when it changed.
    beats: u32,
    beaten_at: Option<Instant>,
    is_comparing: bool,
}

impl Processor {
    /// Creates an engine that plays what was published last. Without that, it passes the sound
    /// through until there is something.
    #[must_use]
    pub fn new(dir: &Path, live: Arc<Live>, sample_rate: u32) -> (Self, Engine) {
        let mut player = Player::default();
        player.set_sample_rate(sample_rate);
        let engine = player.connect();
        let mut processor = Self {
            dir: dir.to_owned(),
            // Before the file is read, so that no change is missed.
            revision: live.revision(),
            beats: live.application_beats(),
            live,
            player,
            snapshot: None,
            beaten_at: None,
            is_comparing: false,
        };
        // Without a file there is nothing to play yet.
        let _ = processor.reload();
        (processor, engine)
    }

    /// Takes over changes and passes on what the engine has measured.
    pub fn poll(&mut self, now: Instant) {
        self.live.beat_engine();
        let peaks = self.player.take_peaks();
        // Otherwise an engine without sound would hide what another one has measured.
        if peaks.input != [0.0; 2] {
            self.live.add_peaks(&peaks);
            self.live.set_match_gain_db(self.player.match_gain_db());
        }

        let beats = self.live.application_beats();
        if beats != self.beats {
            self.beats = beats;
            self.beaten_at = Some(now);
        }
        let revision = self.live.revision();
        if revision != self.revision {
            match self.reload() {
                // Somebody else has the file open. Try again.
                Err(e) if !is_final(&e) => {}
                _ => self.revision = revision,
            }
        } else if self.is_comparing != self.should_compare(now) {
            self.is_comparing = !self.is_comparing;
            self.update();
        }
        if self.player.notice_script_failure() {
            self.report_script();
        }
    }

    /// Nobody would know why the sound stays unprocessed once the application is gone.
    fn should_compare(&self, now: Instant) -> bool {
        let is_recent = |at| now.saturating_duration_since(at) < APPLICATION_TIMEOUT;
        self.snapshot.as_ref().is_some_and(|s| s.compare) && self.beaten_at.is_some_and(is_recent)
    }

    fn reload(&mut self) -> io::Result<()> {
        let snapshot = Snapshot::read(&self.dir)?;
        self.is_comparing = snapshot.compare && self.beaten_at.is_some();
        self.snapshot = Some(snapshot);
        self.update();
        Ok(())
    }

    fn update(&mut self) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let mut sound = snapshot.sound();
        sound.compare = self.is_comparing;
        let library = Library {
            dir: &self.dir,
            snapshot,
        };
        self.player.update(&sound, &library);
        self.report_script();
    }

    fn report_script(&self) {
        let error = self.player.script().and_then(|script| script.error);
        if let (Some(error), Some(snapshot)) = (error, &self.snapshot) {
            self.live
                .set_script_failure(snapshot.revision, failure::to_number(error.kind));
        }
    }
}

/// Whether trying again would change nothing.
fn is_final(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    )
}

/// Thread that runs a [`Processor`] until it is dropped.
#[derive(Debug)]
pub struct Worker {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Also creates the engine, see [`Processor::new`].
    ///
    /// # Errors
    /// Fails if the system cannot start a thread, or if the engine cannot be created.
    pub fn start(
        dir: PathBuf,
        live: Arc<Live>,
        sample_rate: u32,
    ) -> io::Result<(Self, Box<Engine>)> {
        let (stop, stopped) = mpsc::channel();
        let (created, engine) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("koondsp".into())
            .stack_size(STACK_SIZE)
            .spawn(move || {
                let (mut processor, engine) = Processor::new(&dir, live, sample_rate);
                if created.send(Box::new(engine)).is_err() {
                    return;
                }
                while stopped.recv_timeout(POLL_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    processor.poll(Instant::now());
                }
            })?;
        let worker = Self {
            stop: Some(stop),
            thread: Some(thread),
        };
        let engine = engine.recv().map_err(io::Error::other)?;
        Ok((worker, engine))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            // After a panic, the engine just keeps its last sound.
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publisher::Publisher;
    use koondsp_core::{
        Preset,
        impulse::Impulse,
        player::{self, Sound},
        studio::OutputKind,
    };
    use koondsp_liveprog::ErrorKind;
    use std::{cell::RefCell, fs};
    use tempfile::TempDir;

    /// What the application has in its collection, under any name.
    struct Collection {
        impulse: RefCell<f32>,
        script: RefCell<&'static str>,
    }

    impl player::Library for Collection {
        fn impulse(&self, _: &str) -> Option<Impulse> {
            Impulse::new(48_000, vec![vec![*self.impulse.borrow()]]).ok()
        }

        fn script(&self, _: &str) -> Option<String> {
            Some((*self.script.borrow()).to_owned())
        }
    }

    struct Both {
        _dir: TempDir,
        publisher: Publisher,
        processor: Processor,
        engine: Engine,
        collection: Collection,
        now: Instant,
    }

    fn preamp(preamp_db: f64) -> Preset {
        Preset {
            preamp_db,
            ..Preset::default()
        }
    }

    impl Both {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let publisher = Publisher::open(dir.path()).unwrap();
            // As if it were another process
            let live = Arc::new(Live::open(dir.path()).unwrap());
            let (processor, engine) = Processor::new(dir.path(), live, 48_000);
            Self {
                _dir: dir,
                publisher,
                processor,
                engine,
                collection: Collection {
                    impulse: RefCell::new(0.5),
                    script: RefCell::new("@sample\nspl0 *= 0.5;"),
                },
                now: Instant::now(),
            }
        }

        fn publish(&mut self, preset: &Preset, compare: bool) {
            let sound = Sound {
                preset,
                enabled: true,
                compare,
                output: OutputKind::Headphone,
                is_calibrated: false,
            };
            self.publisher.publish(&sound, &self.collection).unwrap();
        }

        /// Steady level in dB for a constant at half of full scale.
        fn level_db(&mut self) -> f64 {
            self.processor.poll(self.now);
            level_db(&mut self.engine)
        }
    }

    fn level_db(engine: &mut Engine) -> f64 {
        let mut last = 0.0;
        for _ in 0..20 {
            engine.process(48_000.0, 4800, |_| [0.5; 2], |_, [l, _]| last = l);
        }
        20.0 * (f64::from(last) / 0.5).log10()
    }

    fn assert_db(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 0.01, "{actual} {expected}");
    }

    #[test]
    fn changes_are_heard_and_the_last_sound_stays_without_the_application() {
        let mut both = Both::new();
        assert_db(both.level_db(), 0.0);
        both.publish(&preamp(-6.0), false);
        assert_db(both.level_db(), -6.0);
        both.publish(&preamp(-9.0), false);
        assert_db(both.level_db(), -9.0);
        let Both {
            _dir: dir,
            publisher,
            processor,
            ..
        } = both;
        drop((publisher, processor));

        // After a restart of the computer
        let live = Arc::new(Live::open(dir.path()).unwrap());
        let (_processor, mut engine) = Processor::new(dir.path(), live, 48_000);
        assert_db(level_db(&mut engine), -9.0);
    }

    #[test]
    fn nothing_is_written_if_nothing_has_changed() {
        let mut both = Both::new();
        both.publish(&preamp(-6.0), false);
        let revision = both.publisher.live().revision();
        both.publish(&preamp(-6.0), false);
        assert_eq!(both.publisher.live().revision(), revision);
    }

    #[test]
    fn impulse_responses_and_scripts_are_replaced_under_the_same_name() {
        let mut both = Both::new();
        let mut preset = preamp(0.0);
        preset.effects.convolver.enabled = true;
        preset.effects.convolver.impulse = Some("Room".into());
        both.publish(&preset, false);
        assert_db(both.level_db(), -6.02);

        *both.collection.impulse.borrow_mut() = 0.25;
        both.publish(&preset, false);
        assert_db(both.level_db(), -6.02);
        both.publisher.forget_impulse("Room");
        both.publish(&preset, false);
        assert_db(both.level_db(), -12.04);

        preset.effects.convolver.enabled = false;
        preset.effects.liveprog.enabled = true;
        preset.effects.liveprog.script = Some("Gain".into());
        both.publish(&preset, false);
        assert_db(both.level_db(), -6.02);
        *both.collection.script.borrow_mut() = "@sample\nspl0 *= 0.25;";
        both.publisher.forget_script("Gain");
        both.publish(&preset, false);
        assert_db(both.level_db(), -12.04);
    }

    #[test]
    fn the_application_learns_why_a_script_does_not_play() {
        let mut both = Both::new();
        let mut preset = preamp(0.0);
        preset.effects.liveprog.enabled = true;
        preset.effects.liveprog.script = Some("Slow".into());
        *both.collection.script.borrow_mut() = "@sample\nwhile(1);";
        both.publish(&preset, false);
        both.level_db();
        both.processor.poll(both.now);
        assert_eq!(both.publisher.script_failure(), Some(ErrorKind::TooSlow));
        // Still true after an unrelated change
        preset.preamp_db = -1.0;
        both.publish(&preset, false);
        assert_eq!(both.publisher.script_failure(), None);
        both.level_db();
        assert_eq!(both.publisher.script_failure(), Some(ErrorKind::TooSlow));

        // The engine tries again when the script is read again.
        *both.collection.script.borrow_mut() = "@sample\nspl0 *= 0.5;";
        both.publisher.forget_script("Slow");
        both.publish(&preset, false);
        assert_db(both.level_db(), -7.02);
        assert_eq!(both.publisher.script_failure(), None);
    }

    #[test]
    fn a_comparison_ends_with_the_application() {
        let mut both = Both::new();
        both.publish(&preamp(-6.0), true);
        // The original is as loud as the processed sound, so the level does not tell.
        let mut is_comparing = |after| {
            both.now += after;
            both.processor.poll(both.now);
            both.processor.is_comparing
        };
        let live = Arc::clone(both.publisher.live());
        live.beat_application();
        assert!(is_comparing(Duration::ZERO));
        assert!(is_comparing(APPLICATION_TIMEOUT / 2));
        assert!(!is_comparing(APPLICATION_TIMEOUT));
        live.beat_application();
        assert!(is_comparing(Duration::ZERO));
    }

    #[test]
    fn a_comparison_left_behind_by_a_crash_is_ignored() {
        let mut both = Both::new();
        both.publish(&preamp(-6.0), true);
        let live = Arc::clone(both.publisher.live());
        let (_processor, mut engine) = Processor::new(both._dir.path(), live, 48_000);
        assert_db(level_db(&mut engine), -6.0);
    }

    #[test]
    fn measurements_reach_the_application() {
        let mut both = Both::new();
        both.publish(&preamp(-6.0), false);
        both.level_db();
        both.processor.poll(both.now);
        let live = both.publisher.live();
        assert_eq!(live.take_peaks().input, [0.5; 2]);
        assert!(live.engine_beats() > 0);
    }

    #[test]
    fn a_damaged_snapshot_changes_nothing() {
        let mut both = Both::new();
        both.publish(&preamp(-6.0), false);
        assert_db(both.level_db(), -6.0);
        fs::write(both._dir.path().join("sound.json"), "nonsense").unwrap();
        both.publisher.live().announce();
        assert_db(both.level_db(), -6.0);
        both.publish(&preamp(-3.0), false);
        assert_db(both.level_db(), -3.0);
    }

    #[test]
    fn the_worker_follows_by_itself_and_ends() {
        let Both {
            _dir: dir,
            mut publisher,
            collection,
            ..
        } = Both::new();
        let live = Arc::new(Live::open(dir.path()).unwrap());
        let (worker, mut engine) = Worker::start(dir.path().to_owned(), live, 48_000).unwrap();
        let preset = preamp(-6.0);
        let sound = Sound {
            preset: &preset,
            enabled: true,
            compare: false,
            output: OutputKind::Speaker,
            is_calibrated: false,
        };
        publisher.publish(&sound, &collection).unwrap();
        let start = Instant::now();
        while (level_db(&mut engine) + 6.0).abs() > 0.01 {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(5));
        }
        drop(worker);
        drop(dir);
    }
}
