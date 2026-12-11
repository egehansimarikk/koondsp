// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the background engine as a child process where no service manager does.
//!
//! That is the case in Flatpak and AppImage packages, and on systems without systemd. An engine
//! that is running already, for example since login, is used instead of starting another one.

use std::{
    io,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// An engine that ends sooner than this is restarted less and less often.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);
const MAX_DELAY: Duration = Duration::from_secs(30);
/// How long the engine may take to save its settings.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Keeps an engine running until it is dropped.
pub struct Engine {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    is_running: Arc<AtomicBool>,
}

impl Engine {
    /// Starts `program` whenever nothing listens at `socket`. Does nothing if `is_needed`, which
    /// may take its time, says that somebody else takes care of it.
    pub fn start(
        program: PathBuf,
        socket: PathBuf,
        is_needed: impl FnOnce() -> bool + Send + 'static,
    ) -> Self {
        let (stop, stopped) = mpsc::channel();
        let is_running = Arc::new(AtomicBool::new(false));
        let running = Arc::clone(&is_running);
        let thread = thread::spawn(move || {
            if is_needed() {
                supervise(&program, &socket, &stopped, &running);
            }
        });
        Self {
            stop: Some(stop),
            thread: Some(thread),
            is_running,
        }
    }

    /// Tells whether an engine runs that will end together with the interface.
    pub fn status(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.is_running)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            // It has only panicked if there is nothing left to stop.
            let _ = thread.join();
        }
    }
}

fn supervise(program: &Path, socket: &Path, stopped: &mpsc::Receiver<()>, is_running: &AtomicBool) {
    let mut running: Option<(Process, Instant)> = None;
    let mut delay = CHECK_INTERVAL;
    loop {
        let mut wait = CHECK_INTERVAL;
        if let Some((process, since)) = &mut running {
            if process.has_ended() {
                delay = if since.elapsed() < HEALTHY_AFTER {
                    (delay * 2).min(MAX_DELAY)
                } else {
                    CHECK_INTERVAL
                };
                wait = delay;
                running = None;
            }
        } else if UnixStream::connect(socket).is_err() {
            match Process::start(program) {
                Ok(process) => running = Some((process, Instant::now())),
                Err(e) => {
                    eprintln!("koondsp-ui: cannot start {}: {e}", program.display());
                    return;
                }
            }
        }
        is_running.store(running.is_some(), Relaxed);
        if stopped.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

/// An engine that ends together with this process, whichever way that ends.
struct Process(Child);

impl Process {
    fn start(program: &Path) -> io::Result<Self> {
        Command::new(program)
            // Ends when its standard input is closed.
            .arg("--attached")
            .stdin(Stdio::piped())
            .spawn()
            .map(Self)
    }

    fn has_ended(&mut self) -> bool {
        !matches!(self.0.try_wait(), Ok(None))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.0.stdin.take();
        let start = Instant::now();
        while !self.has_ended() {
            if start.elapsed() > STOP_TIMEOUT {
                let _ = self.0.kill();
                let _ = self.0.wait();
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, os::unix::net::UnixListener};

    /// Program that writes down when it starts and when its input is closed.
    fn program(dir: &Path, rest: &str) -> PathBuf {
        let path = dir.join("engine");
        let log = dir.join("log");
        let script = format!(
            "#!/bin/sh\necho \"start $1\" >> '{0}'\n{rest}\necho end >> '{0}'\n",
            log.display()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn wait_for_log(dir: &Path, expected: &str) {
        let start = Instant::now();
        loop {
            let log = fs::read_to_string(dir.join("log")).unwrap_or_default();
            if log == expected {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "{log}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn the_engine_is_started_and_ends_in_peace() {
        let dir = tempfile::tempdir().unwrap();
        let program = program(dir.path(), "cat > /dev/null");
        let engine = Engine::start(program, dir.path().join("socket"), || true);
        wait_for_log(dir.path(), "start --attached\n");
        assert!(engine.status().load(Relaxed));
        drop(engine);
        // Dropping has waited for it.
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        assert_eq!(log, "start --attached\nend\n");
    }

    #[test]
    fn an_engine_that_crashes_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let program = program(dir.path(), "");
        let _engine = Engine::start(program, dir.path().join("socket"), || true);
        wait_for_log(dir.path(), "start --attached\nend\nstart --attached\nend\n");
    }

    #[test]
    fn a_running_engine_and_a_service_manager_are_respected() {
        let dir = tempfile::tempdir().unwrap();
        let program = program(dir.path(), "");
        let socket = dir.path().join("socket");
        let managed = Engine::start(program.clone(), socket.clone(), || false);
        let _listener = UnixListener::bind(&socket).unwrap();
        let other = Engine::start(program, socket, || true);
        thread::sleep(CHECK_INTERVAL * 2);
        assert!(!managed.status().load(Relaxed) && !other.status().load(Relaxed));
        drop((managed, other));
        assert!(!dir.path().join("log").exists());
    }
}
