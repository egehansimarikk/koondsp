// SPDX-License-Identifier: GPL-3.0-or-later
//! Looks for newer releases on GitHub, only when asked, and installs them where that is safe.
//!
//! Only a Debian package is installed from here, and by the package manager: files below `/usr`
//! belong to it. Every other kind of installation is pointed to the file it needs.
//!
//! All functions block. Do not call them from the event loop.

use std::{
    env,
    error::Error,
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use serde::Deserialize;
use sha2::{Digest, Sha256};

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const PACKAGE: &str = "koondsp";
const CHECKSUMS: &str = "SHA256SUMS";
/// Larger answers and files are not ours.
const MAX_ANSWER_SIZE: u64 = 1024 * 1024;
const MAX_PACKAGE_SIZE: u64 = 256 * 1024 * 1024;

/// How this program has been installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    Deb,
    Rpm,
    AppImage,
    /// Unpacked into the system from the `.tar.gz`.
    Archive,
    /// Updates come from the software center, and the sandbox has no network.
    Flatpak,
    /// By the installer for Windows.
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsSetup,
    /// Such as a build from source.
    Unknown,
}

/// What [`InstallMethod::detect`] needs to know about the system.
pub struct Surroundings<'a> {
    /// This program.
    pub program: PathBuf,
    pub is_flatpak: bool,
    /// `$APPDIR` and `$APPIMAGE`
    pub app_dir: Option<PathBuf>,
    pub app_image: Option<PathBuf>,
    /// Runs a program and returns what it prints, if it succeeds.
    pub output: &'a dyn Fn(&str, &[&str]) -> Option<String>,
}

impl InstallMethod {
    pub fn detect(system: &Surroundings<'_>) -> Self {
        if system.is_flatpak {
            return Self::Flatpak;
        }
        // Programs started by some other AppImage inherit its variables.
        let in_app_dir = |dir| system.program.starts_with(dir);
        if system.app_image.is_some() && system.app_dir.as_ref().is_some_and(in_app_dir) {
            return Self::AppImage;
        }
        if system.program.parent() != Some(Path::new("/usr/bin")) {
            return Self::Unknown;
        }
        let Some(program) = system.program.to_str() else {
            return Self::Unknown;
        };
        // Prints "koondsp: /usr/bin/koondsp-ui", with an architecture after the name at times.
        let dpkg = (system.output)("dpkg-query", &["--search", program]);
        if dpkg.is_some_and(|line| line.split(':').next() == Some(PACKAGE)) {
            return Self::Deb;
        }
        let rpm = (system.output)("rpm", &["-qf", "--queryformat", "%{NAME}", program]);
        if rpm.is_some_and(|name| name.trim() == PACKAGE) {
            return Self::Rpm;
        }
        Self::Archive
    }

    /// Detects how the running program was installed. `program` is its path as it was at the
    /// start, because an update replaces the file.
    pub fn of(program: &Path) -> Self {
        #[cfg(windows)]
        if uninstaller(program).is_some() {
            return Self::WindowsSetup;
        }
        Self::detect(&Surroundings {
            program: program.to_owned(),
            is_flatpak: crate::autostart::is_flatpak(),
            app_dir: env::var_os("APPDIR").map(PathBuf::from),
            app_image: env::var_os("APPIMAGE").map(PathBuf::from),
            output: &|name, arguments| {
                let output = Command::new(name).args(arguments).output().ok()?;
                let text = String::from_utf8_lossy(&output.stdout).into_owned();
                output.status.success().then_some(text)
            },
        })
    }

    /// End of the name of the release file for this kind of installation.
    fn suffix(self) -> Option<&'static str> {
        match self {
            Self::Deb => Some(".deb"),
            Self::Rpm => Some(".rpm"),
            Self::AppImage => Some(".AppImage"),
            Self::Archive => Some(".tar.gz"),
            Self::WindowsSetup => Some("Setup.exe"),
            Self::Flatpak | Self::Unknown => None,
        }
    }

    /// What the user can type to install the file, if anything.
    pub fn command(self, file: &str, is_atomic: bool) -> Option<String> {
        match self {
            Self::Deb => Some(format!("sudo apt install {}", quoted(file))),
            Self::Rpm if is_atomic => {
                Some(format!("rpm-ostree uninstall {PACKAGE} --install ./{file}"))
            }
            Self::Rpm => Some(format!("sudo dnf install ./{file}")),
            Self::Archive => Some(format!("sudo tar -C / -xzf {file}")),
            Self::AppImage => Some(format!("chmod +x {file}")),
            Self::WindowsSetup | Self::Flatpak | Self::Unknown => None,
        }
    }
}

/// The program that removes this one, if the installer has left one next to it.
#[cfg(windows)]
pub fn uninstaller(program: &Path) -> Option<PathBuf> {
    let file = program.with_file_name("unins000.exe");
    file.is_file().then_some(file)
}

/// For a shell, if necessary.
fn quoted(text: &str) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-+~".contains(c);
    if text.chars().all(is_plain) {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Fedora Atomic and its relatives, whose system cannot be changed in place.
pub fn is_atomic() -> bool {
    Path::new("/run/ostree-booted").exists()
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub html_url: String,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    /// Such as "sha256:…", which GitHub computes by itself.
    #[serde(default)]
    pub digest: Option<String>,
}

impl Release {
    pub fn version(&self) -> &str {
        self.tag_name.strip_prefix('v').unwrap_or(&self.tag_name)
    }

    pub fn is_newer_than(&self, current: &str) -> bool {
        match (Version::parse(self.version()), Version::parse(current)) {
            (Some(latest), Some(current)) => latest > current,
            _ => false,
        }
    }

    /// The file that updates an installation of this kind on a computer of this architecture.
    pub fn asset(&self, method: InstallMethod, architecture: &str) -> Option<&Asset> {
        let suffix = method.suffix()?;
        // Debian and Fedora call the same processors differently.
        let names: &[&str] = match architecture {
            "x86_64" => &["x86_64", "amd64"],
            "aarch64" => &["aarch64", "arm64"],
            _ => &[],
        };
        let fits = |file: &str| match method {
            // There is only one for Windows.
            InstallMethod::WindowsSetup => architecture == "x86_64",
            _ => names.iter().any(|name| file.contains(name)),
        };
        self.assets.iter().find(|asset| {
            asset.name.ends_with(suffix)
                && fits(&asset.name)
                && is_plain_name(&asset.name)
                && is_from_the_repository(&asset.browser_download_url)
        })
    }

    /// Where the release can be read about.
    pub fn page(&self) -> String {
        let prefix = format!("{REPOSITORY}/releases/");
        if self.html_url.starts_with(&prefix) {
            self.html_url.clone()
        } else {
            format!("{prefix}latest")
        }
    }
}

fn is_plain_name(name: &str) -> bool {
    !name.starts_with(['.', '-']) && !name.contains(|c: char| c == '/' || c.is_control())
}

fn is_from_the_repository(url: &str) -> bool {
    url.strip_prefix(REPOSITORY)
        .is_some_and(|rest| rest.starts_with("/releases/download/") && !rest.contains(".."))
}

/// A version such as "1.2.3" or "1.2.3-rc.1". Ordered as Semantic Versioning says, as far as
/// our releases need it.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    numbers: [u64; 3],
    /// A final release comes after all its candidates.
    is_final: bool,
    candidate: Vec<(u64, String)>,
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let (numbers, candidate) = match text.split_once('-') {
            Some((numbers, candidate)) => (numbers, Some(candidate)),
            None => (text, None),
        };
        let mut parts = numbers.split('.').map(|p| p.parse().ok());
        let numbers = [parts.next()??, parts.next()??, parts.next()??];
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            numbers,
            is_final: candidate.is_none(),
            candidate: candidate
                .into_iter()
                .flat_map(|c| c.split('.'))
                .map(|part| match part.parse() {
                    Ok(number) => (number, String::new()),
                    Err(_) => (u64::MAX, part.to_owned()),
                })
                .collect(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// GitHub cannot be reached or does not answer as expected.
    Network(String),
    /// The download is not the file that was released.
    Checksum,
    /// Writing the download failed.
    File(String),
    /// There is no `pkexec`, which asks for the password.
    NoPkexec,
    /// The user closed the dialog that asks for the password.
    Cancelled,
    /// The password dialog could not be shown, or the user may not install software.
    NotAuthorized,
    /// The package manager failed; this is what it said last.
    Install(String),
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(e) => write!(f, "cannot reach GitHub: {e}"),
            Self::Checksum => write!(f, "the checksum of the download does not match"),
            Self::File(e) => write!(f, "cannot save the download: {e}"),
            Self::NoPkexec => write!(f, "pkexec is not available"),
            Self::Cancelled => write!(f, "the installation was cancelled"),
            Self::NotAuthorized => write!(f, "not authorized to install"),
            Self::Install(e) => write!(f, "the installation failed: {e}"),
        }
    }
}

impl Error for UpdateError {}

fn network(error: ureq::Error) -> UpdateError {
    UpdateError::Network(error.to_string())
}

fn file(error: io::Error) -> UpdateError {
    UpdateError::File(error.to_string())
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder();
    // Uses what Windows has and keeps up to date.
    #[cfg(windows)]
    let config = config.tls_config(
        ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build(),
    );
    config
        .https_only(true)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(600)))
        // Says nothing about the user or the computer.
        .user_agent(PACKAGE)
        .build()
        .into()
}

fn read_text(url: &str) -> Result<String, UpdateError> {
    let mut response = agent().get(url).call().map_err(network)?;
    response
        .body_mut()
        .with_config()
        .limit(MAX_ANSWER_SIZE)
        .read_to_string()
        .map_err(network)
}

/// Asks GitHub for the latest release. Pre-releases are not among them.
///
/// # Errors
/// Fails if GitHub cannot be reached or there is no release.
pub fn latest_release() -> Result<Release, UpdateError> {
    let path = REPOSITORY
        .strip_prefix("https://github.com/")
        .expect("the repository is on GitHub");
    let text = read_text(&format!(
        "https://api.github.com/repos/{path}/releases/latest"
    ))?;
    serde_json::from_str(&text).map_err(|e| UpdateError::Network(e.to_string()))
}

/// Downloads a file of the release into a new temporary directory and compares it with the
/// checksum of the release, if there is one.
///
/// # Errors
/// Fails if the download does, or if the content is not what was released.
pub fn download(release: &Release, asset: &Asset) -> Result<PathBuf, UpdateError> {
    if !is_plain_name(&asset.name) || !is_from_the_repository(&asset.browser_download_url) {
        return Err(UpdateError::Network("unexpected address".into()));
    }
    let checksums = release
        .assets
        .iter()
        .find(|a| a.name == CHECKSUMS && is_from_the_repository(&a.browser_download_url))
        .map(|a| read_text(&a.browser_download_url))
        .transpose()?;
    let expected = expected_checksum(checksums.as_deref(), asset)?;

    let mut response = agent()
        .get(&asset.browser_download_url)
        .call()
        .map_err(network)?;
    let dir = private_directory(&env::temp_dir()).map_err(file)?;
    let path = dir.join(&asset.name);
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_PACKAGE_SIZE)
        .reader();
    let result = save(body, &path, expected.as_deref());
    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result.map(|()| path)
}

/// The list of the release decides; GitHub's own digest only counts without one.
fn expected_checksum(
    checksums: Option<&str>,
    asset: &Asset,
) -> Result<Option<String>, UpdateError> {
    let Some(checksums) = checksums else {
        let digest = asset.digest.as_deref();
        return Ok(digest
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(str::to_ascii_lowercase));
    };
    checksums
        .lines()
        .find_map(|line| {
            let (checksum, name) = line.split_once(char::is_whitespace)?;
            // A star marks files that were read as binary.
            let name = name.trim_start().trim_start_matches('*');
            (name == asset.name).then(|| checksum.to_ascii_lowercase())
        })
        // A list that lacks the file means that something is wrong.
        .ok_or(UpdateError::Checksum)
        .map(Some)
}

/// A directory that only this user can write to, under a name that nobody has taken.
fn private_directory(parent: &Path) -> io::Result<PathBuf> {
    let mut error = io::Error::from(io::ErrorKind::AlreadyExists);
    #[cfg_attr(windows, allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    // Readable for all, or apt cannot drop its privileges to read the package.
    #[cfg(unix)]
    builder.mode(0o755);
    for number in 0..100 {
        let name = format!("{PACKAGE}-update-{}-{number}", std::process::id());
        let dir = parent.join(name);
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) => error = e,
        }
    }
    Err(error)
}

fn save(mut from: impl Read, path: &Path, expected: Option<&str>) -> Result<(), UpdateError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o644);
    let mut to = options.open(path).map_err(file)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let length = from
            .read(&mut buffer)
            .map_err(|e| UpdateError::Network(e.to_string()))?;
        if length == 0 {
            break;
        }
        hash.update(&buffer[..length]);
        to.write_all(&buffer[..length]).map_err(file)?;
    }
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    match expected {
        Some(expected) if expected != actual => Err(UpdateError::Checksum),
        _ => Ok(()),
    }
}

/// The programs that install a package.
pub struct Installer {
    pub pkexec: PathBuf,
    pub apt: PathBuf,
    pub dpkg: PathBuf,
}

impl Default for Installer {
    fn default() -> Self {
        // Absolute, so that nothing else can take their place.
        Self {
            pkexec: "/usr/bin/pkexec".into(),
            apt: "/usr/bin/apt-get".into(),
            dpkg: "/usr/bin/dpkg".into(),
        }
    }
}

impl Installer {
    /// Installs a Debian package after the user has typed their password.
    ///
    /// # Errors
    /// Fails if the user does not authorize it or the package manager does.
    pub fn install(&self, package: &Path) -> Result<(), UpdateError> {
        if !self.pkexec.exists() {
            return Err(UpdateError::NoPkexec);
        }
        let mut command = Command::new(&self.pkexec);
        if self.apt.exists() {
            // Never at the expense of other packages, as nobody is asked.
            command
                .arg(&self.apt)
                .args(["install", "-y", "--no-remove"]);
        } else {
            command.arg(&self.dpkg).arg("-i");
        }
        let output = command
            .arg(package)
            .stdin(Stdio::null())
            .output()
            .map_err(|_| UpdateError::NoPkexec)?;
        match output.status.code() {
            Some(0) => Ok(()),
            // What pkexec returns itself
            Some(126) => Err(UpdateError::Cancelled),
            Some(127) => Err(UpdateError::NotAuthorized),
            _ => Err(UpdateError::Install(last_lines(&output.stderr))),
        }
    }
}

fn last_lines(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(3)..].join("\n")
}

/// Lets a running engine service start over with the new program. It saves its settings first.
/// An engine that the interface has started is replaced when the interface restarts.
///
/// # Errors
/// Fails if the service manager does.
pub fn restart_service() -> io::Result<()> {
    for arguments in [
        &["daemon-reload"][..],
        &["try-restart", "koondsp-daemon.service"][..],
    ] {
        let status = Command::new("systemctl")
            .arg("--user")
            .args(arguments)
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!("systemctl failed: {status}")));
        }
    }
    Ok(())
}

/// Shows a page in the browser of the user.
///
/// # Errors
/// Fails if the desktop cannot be asked to.
#[cfg(windows)]
pub fn open_page(url: &str) -> io::Result<()> {
    koondsp_windows::open(url).map_err(io::Error::other)
}

/// Shows a page in the browser of the user.
///
/// # Errors
/// Fails if the desktop cannot be asked to.
#[cfg(unix)]
pub fn open_page(url: &str) -> io::Result<()> {
    let mut child = Command::new("xdg-open").arg(url).spawn()?;
    // Waited for elsewhere, or it would stay behind as a zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Prints what an update check finds, without changing anything.
///
/// # Errors
/// Fails if GitHub cannot be reached.
pub fn print_check(program: &Path) -> Result<(), UpdateError> {
    let method = InstallMethod::of(program);
    let current = env!("CARGO_PKG_VERSION");
    println!("installed as: {method:?}");
    println!("this version: {current}");
    let release = latest_release()?;
    println!("latest release: {}", release.version());
    println!("newer: {}", release.is_newer_than(current));
    let asset = release.asset(method, env::consts::ARCH);
    println!("file: {}", asset.map_or("none", |a| &a.name));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Detects with these answers of the package managers.
    fn detect(program: &str, dpkg: Option<&str>, rpm: Option<&str>) -> InstallMethod {
        InstallMethod::detect(&Surroundings {
            program: program.into(),
            is_flatpak: false,
            app_dir: Some("/tmp/.mount_x".into()),
            app_image: Some("/home/a/koondsp.AppImage".into()),
            output: &|name, _| match name {
                "dpkg-query" => dpkg.map(Into::into),
                "rpm" => rpm.map(Into::into),
                other => panic!("{other}"),
            },
        })
    }

    #[test]
    fn the_kind_of_installation_is_detected() {
        use InstallMethod::{AppImage, Archive, Deb, Flatpak, Rpm, Unknown};
        const PROGRAM: &str = "/usr/bin/koondsp-ui";
        let owned = "koondsp: /usr/bin/koondsp-ui\n";
        assert_eq!(detect(PROGRAM, Some(owned), None), Deb);
        let multiarch = "koondsp:amd64: /usr/bin/koondsp-ui\n";
        assert_eq!(detect(PROGRAM, Some(multiarch), None), Deb);
        assert_eq!(detect(PROGRAM, None, Some("koondsp")), Rpm);
        // Unpacked from the archive: no package manager knows the file.
        assert_eq!(detect(PROGRAM, None, None), Archive);
        assert_eq!(
            detect(PROGRAM, Some("other: /usr/bin/koondsp-ui"), None),
            Archive
        );
        assert_eq!(
            detect("/tmp/.mount_x/usr/bin/koondsp-ui", None, None),
            AppImage
        );
        // Started from another AppImage, whose variables are inherited
        let built = "/home/a/koondsp/target/release/koondsp-ui";
        assert_eq!(detect(built, Some(owned), None), Unknown);

        let flatpak = InstallMethod::detect(&Surroundings {
            program: "/app/bin/koondsp-ui".into(),
            is_flatpak: true,
            app_dir: None,
            app_image: None,
            output: &|_, _| None,
        });
        assert_eq!(flatpak, Flatpak);
    }

    fn release() -> Release {
        let asset = |name: &str| {
            format!(
                "{{\"name\":\"{name}\",\"digest\":\"sha256:AB\",\"size\":1,\
                 \"browser_download_url\":\"{REPOSITORY}/releases/download/v0.2.0/{name}\"}}"
            )
        };
        let assets = [
            "koondsp-0.2.0-x86_64.AppImage",
            "koondsp-0.2.0-aarch64.deb",
            "koondsp-0.2.0-x86_64.deb",
            "koondsp-0.2.0-x86_64.rpm",
            "koondsp-0.2.0-x86_64.tar.gz",
            "KoonDSP-Setup.exe",
            "SHA256SUMS",
        ]
        .map(asset)
        .join(",");
        let json = format!(
            "{{\"tag_name\":\"v0.2.0\",\"html_url\":\"{REPOSITORY}/releases/tag/v0.2.0\",\
             \"draft\":false,\"assets\":[{assets}]}}"
        );
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn each_kind_of_installation_gets_its_own_file() {
        let release = release();
        let name = |method, architecture| {
            let asset = release.asset(method, architecture);
            asset.map(|a| a.name.as_str())
        };
        for (method, expected) in [
            (InstallMethod::Deb, Some("koondsp-0.2.0-x86_64.deb")),
            (InstallMethod::Rpm, Some("koondsp-0.2.0-x86_64.rpm")),
            (
                InstallMethod::AppImage,
                Some("koondsp-0.2.0-x86_64.AppImage"),
            ),
            (InstallMethod::Archive, Some("koondsp-0.2.0-x86_64.tar.gz")),
            (InstallMethod::WindowsSetup, Some("KoonDSP-Setup.exe")),
            (InstallMethod::Unknown, None),
            (InstallMethod::Flatpak, None),
        ] {
            assert_eq!(name(method, "x86_64"), expected, "{method:?}");
        }
        assert_eq!(
            name(InstallMethod::Deb, "aarch64"),
            Some("koondsp-0.2.0-aarch64.deb")
        );
        assert_eq!(name(InstallMethod::Deb, "riscv64"), None);
        assert_eq!(name(InstallMethod::WindowsSetup, "aarch64"), None);
    }

    #[test]
    fn files_from_elsewhere_are_ignored() {
        let mut release = release();
        for asset in &mut release.assets {
            asset.browser_download_url = format!("https://example.com/{}", asset.name);
        }
        assert_eq!(release.asset(InstallMethod::Deb, "x86_64"), None);
        release.html_url = "file:///etc/passwd".into();
        assert_eq!(release.page(), format!("{REPOSITORY}/releases/latest"));
        assert!(!is_from_the_repository(&format!(
            "{REPOSITORY}/releases/download/../../../other/x.deb"
        )));
    }

    #[test]
    fn only_later_versions_are_updates() {
        let newer = |tag: &str, current: &str| {
            let release = Release {
                tag_name: tag.into(),
                ..release()
            };
            release.is_newer_than(current)
        };
        assert!(newer("v0.1.2", "0.1.1"));
        assert!(newer("v0.2.0", "0.1.10"));
        assert!(newer("v0.1.10", "0.1.9"));
        assert!(newer("v1.0.0", "1.0.0-rc.2"));
        assert!(newer("v1.0.0-rc.10", "1.0.0-rc.9"));
        assert!(!newer("v0.1.1", "0.1.1"));
        assert!(!newer("v0.1.1", "0.1.2"));
        assert!(!newer("v1.0.0-rc.1", "1.0.0"));
        assert!(!newer("nightly", "0.1.1"));
    }

    #[test]
    fn downloads_are_checked_against_the_release() {
        let asset = release().assets[2].clone();
        let list = "11 *other.deb\nCD  koondsp-0.2.0-x86_64.deb\n";
        let expected = |list| expected_checksum(list, &asset);
        assert_eq!(expected(Some(list)), Ok(Some("cd".into())));
        assert_eq!(
            expected(Some("11  other.deb\n")),
            Err(UpdateError::Checksum)
        );
        // Without a list, GitHub's digest counts.
        assert_eq!(expected(None), Ok(Some("ab".into())));

        let dir = tempfile::tempdir().unwrap();
        let target = private_directory(dir.path()).unwrap();
        assert_ne!(private_directory(dir.path()).unwrap(), target);
        // Of "abc"
        let sum = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(save(&b"abc"[..], &target.join("good"), Some(sum)), Ok(()));
        assert_eq!(fs::read(target.join("good")).unwrap(), b"abc");
        assert_eq!(
            save(&b"abd"[..], &target.join("bad"), Some(sum)),
            Err(UpdateError::Checksum)
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_package_is_installed_through_pkexec() {
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let log = dir.path().join("log");
        let apt = script("apt-get", "exit 0");
        let package = dir.path().join("a b.deb");
        let install = |exit: &str, apt: &Path| {
            let text = format!("echo \"$@\" > '{}'\n{exit}", log.display());
            let installer = Installer {
                pkexec: script("pkexec", &text),
                apt: apt.to_owned(),
                dpkg: "/usr/bin/dpkg".into(),
            };
            installer.install(&package)
        };
        assert_eq!(install("exit 0", &apt), Ok(()));
        let called = fs::read_to_string(&log).unwrap();
        let expected = format!(
            "{} install -y --no-remove {}\n",
            apt.display(),
            package.display()
        );
        assert_eq!(called, expected);
        assert_eq!(install("exit 126", &apt), Err(UpdateError::Cancelled));
        assert_eq!(install("exit 127", &apt), Err(UpdateError::NotAuthorized));
        let failure = install("echo 'E: locked' >&2; exit 100", &apt);
        assert_eq!(failure, Err(UpdateError::Install("E: locked".into())));
        // Without apt
        assert_eq!(install("exit 0", Path::new("/nonexistent")), Ok(()));
        let called = fs::read_to_string(&log).unwrap();
        assert!(called.starts_with("/usr/bin/dpkg -i "), "{called}");

        let missing = Installer {
            pkexec: "/nonexistent".into(),
            ..Installer::default()
        };
        assert_eq!(missing.install(&package), Err(UpdateError::NoPkexec));
    }

    #[test]
    #[ignore = "needs the network"]
    fn the_published_release_can_be_downloaded_and_verified() {
        let release = latest_release().unwrap();
        let asset = release.asset(InstallMethod::Rpm, "x86_64").unwrap();
        assert!(release.assets.iter().any(|a| a.name == CHECKSUMS));
        let path = download(&release, asset).unwrap();
        assert!(fs::metadata(&path).unwrap().len() > 1_000_000);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn commands_for_the_user_are_safe_to_paste() {
        let command = |file| InstallMethod::Deb.command(file, false).unwrap();
        assert_eq!(command("/tmp/a-1.0.deb"), "sudo apt install /tmp/a-1.0.deb");
        assert_eq!(command("/tmp/a b.deb"), "sudo apt install '/tmp/a b.deb'");
        let atomic = InstallMethod::Rpm.command("k.rpm", true).unwrap();
        assert!(atomic.starts_with("rpm-ostree"), "{atomic}");
        assert_eq!(InstallMethod::Unknown.command("k", false), None);
    }
}
