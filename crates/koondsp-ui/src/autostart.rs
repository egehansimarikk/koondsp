// SPDX-License-Identifier: GPL-3.0-or-later
//! Starts the background engine on login, in the way that fits the installation.
//!
//! * Packages of the distribution contain a systemd user unit, which is enabled or disabled.
//! * In a Flatpak sandbox, the desktop portal creates the autostart entry.
//! * Everything else writes an XDG autostart entry itself.
//!
//! All functions block, and the portal may even ask the user. Do not call them from the event
//! loop.

use std::{
    collections::HashMap,
    env, fs, io,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedValue, Value},
};

const UNIT: &str = "koondsp-daemon.service";
const ENTRY: &str = "autostart/io.github.egehansimarikk.koondsp-daemon.desktop";
const DAEMON: &str = "koondsp-daemon";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Whether an engine listens at this socket.
pub fn is_running(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

pub fn is_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

/// The AppImage this process was started from.
fn appimage() -> Option<PathBuf> {
    // Programs started by some other AppImage inherit its variables.
    let is_inside = env::current_exe().ok()?.starts_with(env::var_os("APPDIR")?);
    let file = PathBuf::from(env::var_os("APPIMAGE")?);
    (is_inside && file.is_absolute()).then_some(file)
}

/// The engine that belongs to this interface.
pub fn daemon_path() -> io::Result<PathBuf> {
    Ok(env::current_exe()?.with_file_name(DAEMON))
}

#[derive(Debug, Default)]
pub struct Autostart(OnceLock<Method>);

#[derive(Debug)]
enum Method {
    Systemd(Systemd),
    Portal,
    Entry(Entry),
    /// There is no directory for configuration.
    Impossible,
}

impl Autostart {
    fn method(&self) -> &Method {
        self.0.get_or_init(|| {
            let systemd = Systemd("systemctl".into());
            if is_flatpak() {
                Method::Portal
            } else if systemd.state().is_some() {
                Method::Systemd(systemd)
            } else {
                Entry::new().map_or(Method::Impossible, Method::Entry)
            }
        })
    }

    /// Uses an autostart entry in this directory.
    #[cfg(test)]
    pub fn in_directory(config: &Path) -> Self {
        Self(OnceLock::from(Method::Entry(Entry {
            file: config.join(ENTRY),
            program: "/bin/true".into(),
            arguments: "",
        })))
    }

    /// Whether the engine is nobody's responsibility while the interface runs.
    pub fn needs_child(&self) -> bool {
        appimage().is_some()
            || match self.method() {
                Method::Systemd(systemd) => !systemd.is_enabled(),
                _ => true,
            }
    }

    pub fn uses_portal(&self) -> bool {
        matches!(self.method(), Method::Portal)
    }

    /// Brings the system in line with the preferences when the interface starts. `configured` is
    /// [`Settings::autostart_configured`](crate::settings::Settings::autostart_configured).
    ///
    /// On a fresh installation, the start on login is switched on, and the engine is started. In
    /// preferences of an earlier version, what the system does already is taken over. Once done,
    /// nothing is ever switched on again, but an enabled service that is not running is started.
    ///
    /// Returns whether the engine now starts on login, if that has to be remembered.
    ///
    /// # Errors
    /// Fails if the start on login cannot be switched on. It is tried again next time.
    pub fn set_up(
        &self,
        configured: Option<bool>,
        portal_autostart: bool,
        is_running: bool,
    ) -> Result<Option<bool>> {
        let result = match configured {
            // Switched off with the means of the system, which only the user may undo.
            Some(false) if self.is_blocked() => Some(false),
            Some(false) => Some(self.set(true, !is_running)?),
            None => Some(self.is_enabled().unwrap_or(portal_autostart)),
            Some(true) => None,
        };
        // An installed package enables the service, but does not start it. On a fresh
        // installation, it has been started above.
        if configured != Some(false)
            && !is_running
            && let Method::Systemd(systemd) = self.method()
            && systemd.is_enabled()
        {
            systemd.run(&["start"])?;
        }
        Ok(result)
    }

    fn is_blocked(&self) -> bool {
        match self.method() {
            Method::Systemd(systemd) => systemd.is_masked(),
            Method::Entry(entry) => entry.file.exists() && !entry.is_enabled(),
            Method::Portal | Method::Impossible => false,
        }
    }

    /// `None` if the system does not tell. The portal does not.
    pub fn is_enabled(&self) -> Option<bool> {
        match self.method() {
            Method::Systemd(systemd) => Some(systemd.is_enabled()),
            Method::Portal => None,
            Method::Entry(entry) => Some(entry.is_enabled()),
            Method::Impossible => Some(false),
        }
    }

    /// Changes the setting and returns what it is now. The user may refuse it in a dialog.
    /// With `start_now`, a service is also started right away.
    ///
    /// # Errors
    /// Fails if the service manager, the portal or the file system does.
    pub fn set(&self, enabled: bool, start_now: bool) -> Result<bool> {
        match self.method() {
            Method::Systemd(systemd) => systemd.set(enabled, start_now),
            Method::Portal => request_background(enabled),
            Method::Entry(entry) => entry.set(enabled),
            Method::Impossible => Err("no configuration directory".into()),
        }
    }
}

/// The user's service manager, controlled through this program.
#[derive(Debug)]
struct Systemd(PathBuf);

impl Systemd {
    /// Such as "enabled" or "masked". `None` if there is no systemd or no such unit.
    fn state(&self) -> Option<String> {
        let output = Command::new(&self.0)
            .args(["--user", "is-enabled", UNIT])
            .output()
            .ok()?;
        // The exit code only tells enabled units from all others.
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!state.is_empty() && state != "not-found").then_some(state)
    }

    fn is_enabled(&self) -> bool {
        self.state().is_some_and(|s| s.starts_with("enabled"))
    }

    fn is_masked(&self) -> bool {
        self.state().is_some_and(|s| s.starts_with("masked"))
    }

    fn run(&self, arguments: &[&str]) -> Result<()> {
        let output = Command::new(&self.0)
            .arg("--user")
            .args(arguments)
            .arg(UNIT)
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        Err(String::from_utf8_lossy(&output.stderr).trim().into())
    }

    fn set(&self, enabled: bool, start_now: bool) -> Result<bool> {
        if enabled {
            if self.is_masked() {
                self.run(&["unmask"])?;
            }
            self.run(if start_now {
                &["enable", "--now"]
            } else {
                &["enable"]
            })?;
        } else {
            // Goes on until logout, because nobody expects silence or a jump in volume here.
            self.run(&["disable"])?;
            // Enabled for all users, as in system images. Only masking overrides that.
            if self.is_enabled() {
                self.run(&["mask"])?;
            }
        }
        Ok(self.is_enabled())
    }
}

/// XDG autostart entry that runs the engine.
#[derive(Debug)]
struct Entry {
    file: PathBuf,
    program: PathBuf,
    arguments: &'static str,
}

impl Entry {
    fn new() -> Option<Self> {
        let (program, arguments) = match appimage() {
            Some(file) => (file, " --daemon"),
            None => (daemon_path().ok()?, ""),
        };
        let entry = Self {
            file: crate::settings::config_dir()?.join(ENTRY),
            program,
            arguments,
        };
        entry.repair();
        Some(entry)
    }

    fn is_enabled(&self) -> bool {
        // Desktops switch entries off with one of these.
        fs::read_to_string(&self.file).is_ok_and(|text| {
            !text.lines().any(|line| {
                matches!(
                    line.trim(),
                    "Hidden=true" | "X-GNOME-Autostart-enabled=false"
                )
            })
        })
    }

    /// Follows the program if it was moved or replaced, as AppImages are by newer ones.
    fn repair(&self) {
        let is_broken = self.is_enabled()
            && fs::read_to_string(&self.file).is_ok_and(|text| {
                let program = text.lines().find_map(|l| l.strip_prefix("TryExec="));
                program.is_some_and(|p| !Path::new(&p.replace("\\\\", "\\")).exists())
            });
        if is_broken && let Err(e) = self.set(true) {
            eprintln!("koondsp-ui: cannot update {}: {e}", self.file.display());
        }
    }

    fn set(&self, enabled: bool) -> Result<bool> {
        if enabled {
            let text = self.text()?;
            if let Some(dir) = self.file.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&self.file, text)?;
        } else if let Err(e) = fs::remove_file(&self.file)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
        Ok(self.is_enabled())
    }

    fn text(&self) -> Result<String> {
        let program = self.program.to_str().ok_or("the path is not valid text")?;
        if program.contains(char::is_control) {
            return Err("the path contains control characters".into());
        }
        Ok(format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Kōon DSP\n\
             Comment=Background engine\n\
             Comment[tr]=Arka plan motoru\n\
             TryExec={}\n\
             Exec={}{}\n\
             NoDisplay=true\n",
            program.replace('\\', "\\\\"),
            quoted(program),
            self.arguments
        ))
    }
}

/// One argument of an `Exec` line. The format escapes quoted arguments first, then all strings.
fn quoted(argument: &str) -> String {
    let mut quoted = String::from("\"");
    for c in argument.chars() {
        match c {
            '%' => quoted.push('%'),
            '"' | '`' | '$' | '\\' => quoted.push('\\'),
            _ => {}
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted.replace('\\', "\\\\")
}

/// Asks the desktop to start the engine of this Flatpak on login, or not to do so any more.
fn request_background(autostart: bool) -> Result<bool> {
    const PORTAL: &str = "org.freedesktop.portal.Desktop";
    const TOKEN: &str = "koondsp_autostart";

    let connection = Connection::session()?;
    let sender = connection.unique_name().ok_or("no name on the bus")?;
    let sender = sender.trim_start_matches(':').replace('.', "_");
    // Known in advance, so that the answer cannot be missed.
    let request = Proxy::new(
        &connection,
        PORTAL,
        format!("/org/freedesktop/portal/desktop/request/{sender}/{TOKEN}"),
        "org.freedesktop.portal.Request",
    )?;
    let mut answers = request.receive_signal("Response")?;

    let options = HashMap::from([
        ("handle_token", Value::from(TOKEN)),
        ("autostart", Value::from(autostart)),
        ("commandline", Value::from(vec![DAEMON])),
        (
            "reason",
            Value::from("Process sound while the window is closed"),
        ),
    ]);
    Proxy::new(
        &connection,
        PORTAL,
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Background",
    )?
    .call_method("RequestBackground", &("", options))?;

    let answer = answers.next().ok_or("the portal has gone away")?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = answer.body().deserialize()?;
    match code {
        0 => Ok(results
            .get("autostart")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false)),
        // Refused by the user, who therefore needs no message.
        1 => Ok(false),
        _ => Err("the desktop portal refused the request".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Imitates systemctl. `global` is the state without any settings of the user.
    fn systemd(dir: &Path, global: &str) -> Systemd {
        let path = dir.join("systemctl");
        let script = format!(
            "#!/bin/sh\n\
             cd '{}'; echo \"$*\" >> log; state=$(cat state 2>/dev/null || echo {global})\n\
             case \"$2\" in\n\
             is-enabled) echo \"$state\"; [ \"$state\" = enabled ];;\n\
             disable) rm -f state;;\n\
             unmask) rm state;;\n\
             mask) echo masked > state;;\n\
             start);;\n\
             enable) [ \"$state\" = masked ] && {{ echo 'Unit is masked' >&2; exit 1; }}\n\
             echo enabled > state;;\n\
             esac\n",
            dir.display()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Systemd(path)
    }

    #[test]
    fn the_service_is_enabled_and_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let systemd = systemd(dir.path(), "disabled");
        assert!(!systemd.is_enabled());
        assert!(systemd.set(true, true).unwrap());
        assert!(!systemd.set(false, false).unwrap());
        assert!(systemd.set(true, false).unwrap());
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(log.contains("--user enable --now koondsp-daemon.service\n"));
        assert!(log.contains("--user disable koondsp-daemon.service\n"));
        assert!(log.contains("--user enable koondsp-daemon.service\n"));
        assert!(!log.contains("mask"), "{log}");
    }

    #[test]
    fn a_service_enabled_for_all_users_can_be_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let systemd = systemd(dir.path(), "enabled");
        assert!(systemd.is_enabled());
        assert!(!systemd.set(false, false).unwrap());
        assert_eq!(systemd.state().as_deref(), Some("masked"));
        assert!(systemd.set(true, true).unwrap());
    }

    fn with_service(dir: &Path, global: &str) -> Autostart {
        Autostart(OnceLock::from(Method::Systemd(systemd(dir, global))))
    }

    fn log(dir: &Path) -> String {
        let log = fs::read_to_string(dir.join("log")).unwrap_or_default();
        // Questions about the state change nothing.
        log.lines()
            .filter(|line| !line.contains("is-enabled"))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    #[test]
    fn a_fresh_installation_enables_and_starts_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = with_service(dir.path(), "disabled");
        assert!(autostart.needs_child());
        let result = autostart.set_up(Some(false), false, false).unwrap();
        assert_eq!(result, Some(true));
        assert!(!autostart.needs_child());
        let log = log(dir.path());
        assert_eq!(log, "--user enable --now koondsp-daemon.service\n");
    }

    #[test]
    fn a_running_engine_is_not_started_a_second_time() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = with_service(dir.path(), "disabled");
        autostart.set_up(Some(false), false, true).unwrap();
        assert_eq!(log(dir.path()), "--user enable koondsp-daemon.service\n");
    }

    #[test]
    fn a_service_that_was_switched_off_stays_off() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = with_service(dir.path(), "disabled");
        // By the user in the interface, on this and every later start
        assert_eq!(autostart.set_up(Some(true), false, false).unwrap(), None);
        assert_eq!(autostart.is_enabled(), Some(false));
        assert_eq!(log(dir.path()), "");

        // By masking it, which even a fresh configuration respects
        let autostart = with_service(dir.path(), "masked");
        let result = autostart.set_up(Some(false), false, false).unwrap();
        assert_eq!(result, Some(false));
        assert_eq!(log(dir.path()), "");
        assert!(autostart.needs_child());
    }

    #[test]
    fn preferences_of_an_earlier_version_keep_what_the_system_does() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = with_service(dir.path(), "disabled");
        let result = autostart.set_up(None, false, false).unwrap();
        assert_eq!(result, Some(false));
        assert_eq!(log(dir.path()), "");

        // Enabled by the package, but not started yet
        let autostart = with_service(dir.path(), "enabled");
        let result = autostart.set_up(None, false, false).unwrap();
        assert_eq!(result, Some(true));
        assert_eq!(log(dir.path()), "--user start koondsp-daemon.service\n");
    }

    #[test]
    fn a_fresh_installation_writes_an_autostart_entry_unless_one_is_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = Autostart::in_directory(dir.path());
        let result = autostart.set_up(Some(false), false, false).unwrap();
        assert_eq!(result, Some(true));
        assert!(autostart.needs_child());

        let file = dir.path().join(ENTRY);
        fs::write(&file, "[Desktop Entry]\nHidden=true\n").unwrap();
        let result = autostart.set_up(Some(false), false, false).unwrap();
        assert_eq!(result, Some(false));
        assert!(fs::read_to_string(file).unwrap().contains("Hidden=true"));
    }

    #[test]
    fn systems_without_the_service_are_recognised() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(systemd(dir.path(), "not-found").state(), None);
        assert_eq!(systemd(dir.path(), "''").state(), None);
        assert_eq!(Systemd(dir.path().join("missing")).state(), None);
    }

    #[test]
    fn errors_of_the_service_manager_are_passed_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("systemctl");
        fs::write(&path, "#!/bin/sh\necho 'No such thing' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let error = Systemd(path).set(true, true).unwrap_err();
        assert_eq!(error.to_string(), "No such thing");
    }

    fn entry(dir: &Path, program: &str) -> Entry {
        Entry {
            file: dir.join(ENTRY),
            program: program.into(),
            arguments: " --daemon",
        }
    }

    #[test]
    fn an_autostart_entry_is_written_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let entry = entry(dir.path(), "/opt/Kōon DSP/100%/a$b\\c");
        assert!(!entry.is_enabled());
        assert!(!entry.set(false).unwrap());
        assert!(entry.set(true).unwrap());
        let text = fs::read_to_string(&entry.file).unwrap();
        let exec = r#"Exec="/opt/Kōon DSP/100%%/a\\$b\\\\c" --daemon"#;
        assert!(text.lines().any(|line| line == exec), "{text}");
        assert!(text.contains("\nTryExec=/opt/Kōon DSP/100%/a$b\\\\c\n"));

        fs::write(&entry.file, format!("{text}Hidden=true\n")).unwrap();
        assert!(!entry.is_enabled());
        assert!(!entry.set(false).unwrap());
        assert!(!entry.file.exists());
    }

    #[test]
    fn an_entry_follows_a_program_that_has_moved() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("new");
        fs::write(&program, "").unwrap();
        let old = entry(dir.path(), "/nonexistent/old");
        let new = entry(dir.path(), program.to_str().unwrap());
        new.repair();
        assert!(!new.file.exists());

        old.set(true).unwrap();
        new.repair();
        let text = fs::read_to_string(&new.file).unwrap();
        assert_eq!(text, new.text().unwrap());
        // A program that still exists is left alone, even if it is another one.
        entry(dir.path(), "/bin/sh").repair();
        assert_eq!(fs::read_to_string(&new.file).unwrap(), text);
    }
}
