//! Start-at-login, per platform.
//!
//! Three different mechanisms, one shape:
//!
//! - **Windows** — a value under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//!   Per-user, so no elevation, and `REG_SZ` holding the quoted executable path.
//! - **macOS** — a LaunchAgent property list in
//!   `~/Library/LaunchAgents/<bundle-id>.plist`, loaded by launchd at login.
//! - **Linux** — an XDG autostart entry in `<config>/autostart/<name>.desktop`,
//!   which is what desktops read; `~/.config/autostart` is the spec location.
//!
//! The point of separating *intent* from *applied state* is that each of these can
//! fail without the application crashing — a locked-down registry key, a missing
//! `LaunchAgents` directory, an unwritable config home. The caller asks "did it
//! take" and the UI can say so rather than pretending.
//!
//! Everything here is filesystem or registry work on the *current* machine. Only
//! the Linux path can be exercised in the test suite on non-Linux CI, so the
//! Windows and macOS paths are marked **UNVERIFIED** in `docs/migration/window-spec.md`
//! until run on those operating systems.

use std::io;
use std::path::{Path, PathBuf};

/// The bundle identifier used for the macOS LaunchAgent label and plist name.
///
/// Matches the packaged identifier so the agent and the app are recognisably the
/// same product; `packaging/macos/Info.plist` carries the same value.
pub const BUNDLE_ID: &str = "io.github.sandeep2062.TokenMonitorLite";

/// The Windows `Run` value name.
pub const WINDOWS_RUN_VALUE: &str = "TokenMonitorLite";

/// The Linux desktop-entry file name.
pub const LINUX_DESKTOP_FILE: &str = "token-monitor-lite.desktop";

/// Where an autostart entry lives for the current platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    /// Linux: `<config>/autostart/<name>.desktop`.
    XdgDesktop(PathBuf),
    /// macOS: `~/Library/LaunchAgents/<bundle-id>.plist`.
    LaunchAgent(PathBuf),
    /// Windows: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
    WindowsRun,
}

/// Autostart operations for one platform.
///
/// `exe` is the executable to launch. It is passed in rather than read from
/// `current_exe()` so a test, or a packaged launcher, can name the real target
/// (an AppImage path on Linux, a `.app/Contents/MacOS/<bin>` on macOS).
pub trait Autostart {
    /// Where the entry would live, so the caller can show or diagnose it.
    fn location(&self, exe: &Path) -> Location;

    /// Whether an entry exists and points at `exe`.
    fn is_enabled(&self, exe: &Path) -> bool;

    /// Create or remove the entry, then report the state that actually resulted.
    ///
    /// Returns the *observed* state, not the requested one: a failed write must
    /// not be reported as success.
    fn set_enabled(&self, exe: &Path, enabled: bool) -> io::Result<bool>;
}

/// The autostart implementation for the current target.
pub fn for_current_platform(config_home: &Path) -> Box<dyn Autostart> {
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsAutostart)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacAutostart)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxAutostart::at(config_home.to_path_buf()))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = config_home;
        Box::new(UnsupportedAutostart)
    }
}

/// The Linux implementation, always compiled so it can be tested anywhere.
pub fn linux_autostart(config_home: PathBuf) -> linux::LinuxAutostart {
    linux::LinuxAutostart::at(config_home)
}

/// An implementation for a target with no autostart concept.
pub struct UnsupportedAutostart;

impl Autostart for UnsupportedAutostart {
    fn location(&self, _exe: &Path) -> Location {
        Location::WindowsRun
    }

    fn is_enabled(&self, _exe: &Path) -> bool {
        false
    }

    fn set_enabled(&self, _exe: &Path, _enabled: bool) -> io::Result<bool> {
        Ok(false)
    }
}

pub mod linux {
    //! XDG autostart.
    //!
    //! Follows the Desktop Entry spec's `Exec` quoting, which is not shell
    //! quoting: a literal `%` is doubled (field codes expand `%`), and `"`, `` ` ``,
    //! `$` and `\` are backslash-escaped inside the double-quoted argument. Getting
    //! this wrong on a path containing `%` or a quote produces an entry that either
    //! will not launch or launches the wrong thing.

    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use super::{Autostart, LINUX_DESKTOP_FILE, Location};

    pub struct LinuxAutostart {
        config_home: PathBuf,
    }

    impl LinuxAutostart {
        /// `XDG_CONFIG_HOME`, or the platform default when it is not set.
        pub fn detect() -> Self {
            let config_home = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| {
                    std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .unwrap_or_default()
                        .join(".config")
                });
            Self { config_home }
        }

        pub fn at(config_home: PathBuf) -> Self {
            Self { config_home }
        }

        pub fn entry_path(&self) -> PathBuf {
            self.config_home.join("autostart").join(LINUX_DESKTOP_FILE)
        }
    }

    impl Autostart for LinuxAutostart {
        fn location(&self, _exe: &Path) -> Location {
            Location::XdgDesktop(self.entry_path())
        }

        fn is_enabled(&self, exe: &Path) -> bool {
            match fs::read_to_string(self.entry_path()) {
                Ok(contents) => exec_line(&contents) == Some(desktop_exec(exe)),
                Err(_) => false,
            }
        }

        fn set_enabled(&self, exe: &Path, enabled: bool) -> io::Result<bool> {
            let path = self.entry_path();
            if enabled {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, desktop_entry(exe))?;
            } else {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            // Report what is actually on disk, not what was requested.
            Ok(self.is_enabled(exe))
        }
    }

    /// The `Exec=` line of a desktop entry, if any.
    fn exec_line(contents: &str) -> Option<String> {
        contents
            .lines()
            .find(|line| line.starts_with("Exec="))
            .map(str::to_owned)
    }

    /// Quote an executable path the way a desktop entry's `Exec` requires.
    pub fn desktop_exec(exe: &Path) -> String {
        let value = exe.to_string_lossy();
        let mut escaped = String::with_capacity(value.len() + 2);
        for ch in value.chars() {
            match ch {
                '%' => escaped.push_str("%%"),
                '"' | '`' | '$' | '\\' => {
                    escaped.push('\\');
                    escaped.push(ch);
                }
                other => escaped.push(other),
            }
        }
        // The string-value layer doubles every backslash inside a quoted argument.
        format!("Exec=\"{}\"", escaped.replace('\\', "\\\\"))
    }

    /// The whole desktop entry.
    pub fn desktop_entry(exe: &Path) -> String {
        [
            "[Desktop Entry]".to_owned(),
            "Type=Application".to_owned(),
            "Name=Token Monitor".to_owned(),
            desktop_exec(exe),
            "X-GNOME-Autostart-enabled=true".to_owned(),
            String::new(),
        ]
        .join("\n")
    }
}

#[cfg(target_os = "macos")]
pub mod macos {
    //! A launchd LaunchAgent.
    //!
    //! A property list is written directly rather than shelling out to
    //! `launchctl`: `RunAtLoad` makes launchd start the agent at the next login,
    //! and an agent that is only *installed* and not yet loaded needs no
    //! `bootstrap` call. Writing the file is the durable half; loading it in the
    //! current session is a convenience the next login supplies anyway.

    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    use super::{Autostart, BUNDLE_ID, Location};

    pub struct MacAutostart;

    impl MacAutostart {
        fn plist_path() -> PathBuf {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default();
            home.join("Library")
                .join("LaunchAgents")
                .join(format!("{BUNDLE_ID}.plist"))
        }
    }

    impl Autostart for MacAutostart {
        fn location(&self, _exe: &Path) -> Location {
            Location::LaunchAgent(Self::plist_path())
        }

        fn is_enabled(&self, exe: &Path) -> bool {
            match fs::read_to_string(Self::plist_path()) {
                Ok(contents) => {
                    contents.contains(&plist(contents_program(&contents), exe))
                        || contents_program(&contents)
                            .is_some_and(|program| Path::new(program) == exe)
                }
                Err(_) => false,
            }
        }

        fn set_enabled(&self, exe: &Path, enabled: bool) -> io::Result<bool> {
            let path = Self::plist_path();
            if enabled {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, plist(exe))?;
            } else {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(self.is_enabled(exe))
        }
    }

    /// The `ProgramArguments[0]` a stored plist points at, unescaped.
    ///
    /// Deliberately tiny: the plist this module writes is the only one it reads
    /// back, so a full XML parser would be more surface than the job needs.
    fn contents_program(contents: &str) -> Option<&str> {
        let key = contents.find("<key>ProgramArguments</key>")?;
        let after = &contents[key..];
        let start = after.find("<string>")? + "<string>".len();
        let end = after[start..].find("</string>")? + start;
        Some(&after[start..end])
    }

    fn plist(bytes_program: &Path) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{BUNDLE_ID}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
            program = xml_escape(&bytes_program.to_string_lossy())
        )
    }

    fn xml_escape(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }
}

#[cfg(target_os = "windows")]
pub mod windows {
    //! The per-user `Run` key.
    //!
    //! `HKCU`, so it needs no elevation and affects only the signed-in user. The
    //! value is the quoted executable path; Windows runs it at login.

    use std::io;
    use std::path::Path;

    use super::{Autostart, Location, WINDOWS_RUN_VALUE};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    pub struct WindowsAutostart;

    impl Autostart for WindowsAutostart {
        fn location(&self, _exe: &Path) -> Location {
            Location::WindowsRun
        }

        fn is_enabled(&self, exe: &Path) -> bool {
            windows_impl::read(RUN_KEY, WINDOWS_RUN_VALUE)
                .is_some_and(|value| value.eq_ignore_ascii_case(&windows_impl::quote(exe)))
        }

        fn set_enabled(&self, exe: &Path, enabled: bool) -> io::Result<bool> {
            if enabled {
                windows_impl::write(RUN_KEY, WINDOWS_RUN_VALUE, &windows_impl::quote(exe))?;
            } else {
                windows_impl::remove(RUN_KEY, WINDOWS_RUN_VALUE)?;
            }
            Ok(self.is_enabled(exe))
        }
    }

    mod windows_impl {
        use std::ffi::OsStr;
        use std::io;
        use std::os::windows::ffi::OsStrExt;
        use std::path::Path;

        use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
            REG_SZ, RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        };

        fn wide(value: &str) -> Vec<u16> {
            OsStr::new(value)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }

        /// Quote a path for a `Run` value. Windows parses the command line itself,
        /// so a path with spaces must be quoted or it runs the wrong executable.
        pub fn quote(exe: &Path) -> String {
            format!("\"{}\"", exe.display())
        }

        fn open(key: &str, access: u32) -> io::Result<HKEY> {
            let mut handle: HKEY = 0;
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    wide(key).as_ptr(),
                    0,
                    access,
                    &mut handle,
                )
            };
            if status == ERROR_SUCCESS {
                Ok(handle)
            } else {
                Err(io::Error::from_raw_os_error(status as i32))
            }
        }

        pub fn read(key: &str, name: &str) -> Option<String> {
            let handle = open(key, KEY_QUERY_VALUE).ok()?;
            let mut kind = 0u32;
            let mut length = 0u32;
            let status = unsafe {
                RegQueryValueExW(
                    handle,
                    wide(name).as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    std::ptr::null_mut(),
                    &mut length,
                )
            };
            if status != ERROR_SUCCESS {
                unsafe { RegCloseKey(handle) };
                return None;
            }
            let mut buffer = vec![0u8; length as usize];
            let status = unsafe {
                RegQueryValueExW(
                    handle,
                    wide(name).as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    buffer.as_mut_ptr(),
                    &mut length,
                )
            };
            unsafe { RegCloseKey(handle) };
            if status != ERROR_SUCCESS || kind != REG_SZ {
                return None;
            }
            let units = buffer
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect::<Vec<_>>();
            Some(String::from_utf16_lossy(&units))
        }

        pub fn write(key: &str, name: &str, value: &str) -> io::Result<()> {
            let handle = open(key, KEY_SET_VALUE)?;
            let data = wide(value);
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    data.as_ptr().cast::<u8>(),
                    data.len() * std::mem::size_of::<u16>(),
                )
            };
            let status = unsafe {
                RegSetValueExW(
                    handle,
                    wide(name).as_ptr(),
                    0,
                    REG_SZ,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                )
            };
            unsafe { RegCloseKey(handle) };
            if status == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(status as i32))
            }
        }

        pub fn remove(key: &str, name: &str) -> io::Result<()> {
            let handle = open(key, KEY_SET_VALUE)?;
            let status = unsafe { RegDeleteValueW(handle, wide(name).as_ptr()) };
            unsafe { RegCloseKey(handle) };
            if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(status as i32))
            }
        }

        // Keeps `REG_OPTION_NON_VOLATILE` referenced for readers of this block; the
        // `Run` key already exists, so the create call is not needed here.
        const _: u32 = REG_OPTION_NON_VOLATILE;
    }
}

#[cfg(test)]
mod tests;
