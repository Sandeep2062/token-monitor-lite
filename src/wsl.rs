//! WSL discovery: find usage inside **running** distros, on Windows only.
//!
//! The rules, each of which prevents a specific failure:
//!
//! 1. **Windows only.** `wsl.exe` and `\\wsl$` do not exist elsewhere; on any other
//!    platform this is `Unsupported` and scans nothing.
//! 2. **Never start or install a distro.** Reading the `Lxss` registry key is a
//!    query, and `wsl --list --running` lists what is already up. Both are
//!    read-only. Nothing here runs `wsl <distro>` (which would boot it) or touches
//!    a package manager — a monitor must not change the machine it measures.
//! 3. **Running distros only.** A stopped distro's files are not scanned even
//!    though `\\wsl$\<distro>` would still resolve, because reaching into it can
//!    spin it up as a side effect. `--running` is the only list consulted.
//! 4. **No double counting.** A path that is the *same file* as a host source — the
//!    same inode, or the same canonical path — is dropped from the WSL set. This is
//!    what stops the Windows host's own copies and the WSL copies being reported as
//!    two sources for one body of work.
//!
//! Every subprocess here is bounded and gets stdin from a null device. That last
//! part is not incidental: on a machine with the Microsoft Store `wsl.exe` stub and
//! no WSL installed, the stub prints an install prompt and **waits for a key**,
//! which would hang a monitor forever.

use std::path::{Path, PathBuf};

/// The largest number of distro homes one scan will consider.
///
/// A user normally has one or two distros. The cap makes the worst case bounded
/// when a machine has many, and matches the source cap's order of magnitude.
pub const MAX_WSL_HOMES: usize = 64;

/// The longest a single `wsl.exe` / `reg.exe` call may take.
///
/// `wsl --list --running` answers in milliseconds when WSL is present. A stub that
/// prompts, or a hung init, is cut off rather than allowed to stall reconciliation.
pub const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    /// `wsl.exe` runs here and its output is understood.
    Available,
    /// Not a Windows host; `\\wsl$` does not exist.
    Unsupported(&'static str),
    /// Windows, but WSL is not installed — the `Lxss` key is absent.
    NotInstalled,
    /// Installed, but no distro is running, so there is nothing to scan without
    /// starting one.
    NoRunningDistro,
    /// The probe itself failed; `reason` is a short description, never a path.
    ProbeFailed(&'static str),
}

impl Availability {
    pub fn code(self) -> &'static str {
        match self {
            Self::Available => "wsl-available",
            Self::Unsupported(_) => "wsl-unsupported",
            Self::NotInstalled => "wsl-not-installed",
            Self::NoRunningDistro => "wsl-not-running",
            Self::ProbeFailed(_) => "wsl-probe-failed",
        }
    }

    /// Whether a scan should run at all.
    pub fn should_scan(self) -> bool {
        matches!(self, Self::Available)
    }

    /// Whether the Settings surface should offer the WSL toggle.
    pub fn offer_settings(self) -> bool {
        !matches!(self, Self::Unsupported(_))
    }

    pub fn description(self) -> String {
        match self {
            Self::Available => "WSL is available; running distros can be scanned".to_owned(),
            Self::Unsupported(reason) => reason.to_owned(),
            Self::NotInstalled => {
                "WSL is not installed on this machine; nothing to scan".to_owned()
            }
            Self::NoRunningDistro => {
                "WSL is installed but no distro is running; a stopped distro is not started"
                    .to_owned()
            }
            Self::ProbeFailed(reason) => reason.to_owned(),
        }
    }
}

/// A distro that is running right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningDistro {
    pub name: String,
}

/// The result of a probe: what is available and, when it is, which distros.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub availability: Availability,
    pub distros: Vec<RunningDistro>,
}

impl Probe {
    fn of(availability: Availability) -> Self {
        Self {
            availability,
            distros: Vec::new(),
        }
    }
}

/// Injecting the commands makes the decision testable on a machine with no WSL.
pub trait WslCommand: Send + Sync {
    /// Run a program with args, stdin from a null device, and a timeout.
    /// Returns its standard output as **bytes** — `wsl.exe` writes UTF-16LE.
    fn run(&self, program: &str, args: &[&str]) -> Option<Vec<u8>>;
    fn is_windows(&self) -> bool;
}

/// A command runner that actually spawns the program.
pub struct SystemCommand;

impl WslCommand for SystemCommand {
    fn run(&self, program: &str, args: &[&str]) -> Option<Vec<u8>> {
        use std::process::{Command, Stdio};
        let mut child = Command::new(program)
            .args(args)
            // A null stdin is what keeps the Store stub from waiting for a key.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // Bounded wait: poll for exit instead of `wait()`ing forever, because a
        // hung `wsl.exe` would otherwise hold reconciliation permanently.
        let started = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return None;
                    }
                    break;
                }
                Ok(None) => {
                    if started.elapsed() >= COMMAND_TIMEOUT {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        }
        let mut out = Vec::new();
        use std::io::Read;
        child.stdout.take()?.read_to_end(&mut out).ok()?;
        Some(out)
    }

    fn is_windows(&self) -> bool {
        cfg!(target_os = "windows")
    }
}

/// The registry key whose presence proves WSL is installed.
///
/// Reading it is a query; a missing key makes `reg` exit non-zero, which is the
/// "not installed" answer. Nothing here can install WSL.
const LXSS_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss";

/// Probe WSL state. Never starts or installs anything.
pub fn probe(command: &dyn WslCommand) -> Probe {
    if !command.is_windows() {
        return Probe::of(Availability::Unsupported(
            "WSL is only available on Windows",
        ));
    }
    if command.run("reg", &["query", LXSS_KEY]).is_none() {
        return Probe::of(Availability::NotInstalled);
    }
    let Some(bytes) = command.run("wsl.exe", &["--list", "--quiet", "--running"]) else {
        return Probe::of(Availability::ProbeFailed(
            "wsl.exe could not list running distros",
        ));
    };
    let distros = parse_running(&bytes);
    if distros.is_empty() {
        return Probe::of(Availability::NoRunningDistro);
    }
    Probe {
        availability: Availability::Available,
        distros: distros.into_iter().take(MAX_WSL_HOMES).collect(),
    }
}

/// Parse `wsl --list --quiet --running` output.
///
/// The output is UTF-16LE with a BOM and CRLF line endings, and on some builds each
/// character is followed by a null byte even after decoding. Both are handled by
/// decoding as UTF-16 and stripping the resulting nulls, which is exactly what the
/// reference does and what a naive `lines()` on raw bytes gets wrong.
pub fn parse_running(bytes: &[u8]) -> Vec<RunningDistro> {
    let text = decode_utf16(bytes);
    let mut seen = std::collections::BTreeSet::new();
    text.split(['\r', '\n'])
        .map(|line| line.replace('\u{0}', "").trim().to_owned())
        .filter(|line| !line.is_empty())
        // A localised "no running distributions" line is not a distro name.
        .filter(|line| !line.starts_with("No running"))
        .filter(|line| seen.insert(line.clone()))
        .map(|name| RunningDistro { name })
        .collect()
}

/// Decode UTF-16LE, tolerating a BOM and an odd trailing byte.
fn decode_utf16(bytes: &[u8]) -> String {
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    if units.first() == Some(&0xFEFF) {
        units.remove(0);
    }
    String::from_utf16_lossy(&units)
}

/// Where a running distro's home directories are, as UNC paths.
///
/// `\\wsl$\<distro>\home\<user>` for each user, plus `\\wsl$\<distro>\root`. The
/// caller filters these to the ones that actually contain tracked data.
pub fn home_candidates(distro: &str, users: &[String]) -> Vec<PathBuf> {
    let mut homes = Vec::with_capacity(users.len() + 1);
    for user in users {
        homes.push(PathBuf::from(format!(r"\\wsl$\{distro}\home\{user}")));
    }
    homes.push(PathBuf::from(format!(r"\\wsl$\{distro}\root")));
    homes
}

/// The identity a path is de-duplicated on.
///
/// Two paths that resolve to the same device and inode are the same file — this is
/// the only sound way to tell "the host's copy" from "the same copy seen through a
/// link". `\\wsl$` paths report the distro's inode space through the 9P server, so
/// this also collapses a distro home reached both directly and through a host-side
/// junction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FileIdentity {
    pub device: u64,
    pub inode: u64,
}

/// The identity of an existing file, if it can be stat'ed.
pub fn file_identity(path: &Path) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        Some(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        // The Windows file index is the inode equivalent; the volume serial
        // number is the device. `file_index` is stable for the life of the file.
        Some(FileIdentity {
            device: metadata.volume_serial_number().map(u64::from).unwrap_or(0),
            inode: metadata.file_index().unwrap_or(0),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Drop WSL paths that are the same file as an already-seen host source.
///
/// `host` holds the identities of the host's discovered sources. A WSL candidate
/// whose identity is present is not a second source: it is the same file, and
/// counting it twice would double every token in it.
///
/// A candidate whose identity cannot be read is **kept**, not dropped: failing to
/// stat is not evidence of duplication, and dropping it would silently lose data.
pub fn deduplicate(
    host: &std::collections::BTreeSet<FileIdentity>,
    candidates: &[PathBuf],
) -> Vec<PathBuf> {
    let mut seen: std::collections::BTreeSet<FileIdentity> = host.clone();
    let mut kept = Vec::with_capacity(candidates.len());
    let mut kept_paths = std::collections::BTreeSet::new();
    for candidate in candidates {
        match file_identity(candidate) {
            Some(identity) => {
                if seen.insert(identity) {
                    kept.push(candidate.clone());
                }
            }
            None => {
                // Unreadable: keep it unless the exact path already appears twice.
                if kept_paths.insert(candidate.clone()) {
                    kept.push(candidate.clone());
                }
            }
        }
    }
    kept
}

#[cfg(test)]
mod tests;
