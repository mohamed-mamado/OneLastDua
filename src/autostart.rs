//! `onelastdua autostart on|off`: start the app automatically when the user logs in.
//! `onelastdua stop` also turns autostart off, so a stopped bot stays stopped.
//!
//! Each system's own, user-level startup mechanism is used, so no administrator
//! rights are needed and the user can see and remove the entry with normal tools:
//!
//! - Linux: a systemd user service. <https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html>
//! - macOS: a launchd agent. <https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html>
//! - Windows: the current user's `Run` registry key, listed in Task Manager → Startup apps.
//!   <https://learn.microsoft.com/en-us/windows/win32/setupapi/run-and-runonce-registry-keys>
//!
//! Turning autostart on also starts the bot in the background right away. If a
//! copy is already running, the single-copy lock keeps the new one from starting.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::cli::COMMAND;

/// Why autostart could not be changed.
#[derive(Debug)]
pub enum AutostartError {
    /// The app's location cannot be written safely into the startup entry.
    UnsupportedPath(PathBuf),
    /// The user's home or settings folder is unknown.
    NoHomeFolder,
    /// A file could not be written or removed.
    Io(std::io::Error),
    /// A system tool could not be run, or reported a failure.
    Tool { tool: &'static str, detail: String },
}

impl fmt::Display for AutostartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPath(path) => write!(
                formatter,
                "the app's folder ({}) contains characters autostart can't handle. \
                 Move the app to a simpler folder and try again.",
                path.display()
            ),
            Self::NoHomeFolder => formatter.write_str("could not find your home folder"),
            Self::Io(error) => write!(formatter, "{error}"),
            Self::Tool { tool, detail } => write!(formatter, "`{tool}` failed: {detail}"),
        }
    }
}

impl std::error::Error for AutostartError {}

impl From<std::io::Error> for AutostartError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Shown once autostart is on.
fn running_in_background() -> String {
    format!(
        "OneLastDua is running in the background and will start when you log in.\n\
         You can close this window. To stop it: {COMMAND} stop"
    )
}

/// Paths written into startup entries must be absolute, and free of quotes,
/// backslash escapes (outside Windows), and control characters.
fn checked_path(executable: &Path) -> Result<&str, AutostartError> {
    let unsupported = || AutostartError::UnsupportedPath(executable.to_path_buf());
    let text = executable.to_str().ok_or_else(unsupported)?;
    let has_bad_character = text.chars().any(|character| {
        character.is_control() || character == '"' || (character == '\\' && !cfg!(windows))
    });
    if !executable.is_absolute() || has_bad_character {
        return Err(unsupported());
    }
    Ok(text)
}

fn run_tool(tool: &'static str, arguments: &[&str]) -> Result<(), AutostartError> {
    let output = Command::new(tool)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| AutostartError::Tool {
            tool,
            detail: error.to_string(),
        })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(AutostartError::Tool {
            tool,
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

#[cfg(unix)]
fn home_folder() -> Result<PathBuf, AutostartError> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or(AutostartError::NoHomeFolder)
}

// ---------------------------------------------------------------- Linux

#[cfg(target_os = "linux")]
const SERVICE_NAME: &str = "onelastdua.service";

#[cfg(target_os = "linux")]
fn service_file() -> Result<PathBuf, AutostartError> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
        .map_or_else(|| home_folder().map(|home| home.join(".config")), Ok)?;
    Ok(config.join("systemd").join("user").join(SERVICE_NAME))
}

/// Turns autostart on and starts the bot in the background now. Returns a message for the user.
#[cfg(target_os = "linux")]
pub fn enable(executable: &Path) -> Result<String, AutostartError> {
    let unit = systemd_unit(checked_path(executable)?);
    let path = service_file()?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(&path, unit)?;
    run_tool("systemctl", &["--user", "daemon-reload"])?;
    run_tool("systemctl", &["--user", "enable", "--now", SERVICE_NAME])?;
    Ok(format!(
        "Autostart is on. {}\n\
         - Its messages: journalctl --user -u {SERVICE_NAME}\n\
         - On a server, to keep it running without logging in: loginctl enable-linger",
        running_in_background()
    ))
}

/// Turns autostart off. Returns whether it was on. A running copy keeps running.
#[cfg(target_os = "linux")]
pub fn disable() -> Result<bool, AutostartError> {
    let path = service_file()?;
    if !path.exists() {
        return Ok(false);
    }
    run_tool("systemctl", &["--user", "disable", SERVICE_NAME])?;
    std::fs::remove_file(&path)?;
    run_tool("systemctl", &["--user", "daemon-reload"])?;
    Ok(true)
}

/// A systemd user service. In `ExecStart`, `%` and `$` have special meanings
/// and are doubled to be taken literally.
#[cfg(any(target_os = "linux", test))]
fn systemd_unit(executable: &str) -> String {
    let escaped = executable.replace('%', "%%").replace('$', "$$");
    format!(
        "# Created by `onelastdua autostart on`. Remove with `onelastdua autostart off`.\n\
         [Unit]\n\
         Description=OneLastDua dua reminder bot\n\
         \n\
         [Service]\n\
         ExecStart=\"{escaped}\"\n\
         Restart=on-failure\n\
         RestartSec=60\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

// ---------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
const AGENT_LABEL: &str = "onelastdua";

#[cfg(target_os = "macos")]
fn agent_file() -> Result<PathBuf, AutostartError> {
    Ok(home_folder()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{AGENT_LABEL}.plist")))
}

/// Turns autostart on and starts the bot in the background now. Returns a message for the user.
#[cfg(target_os = "macos")]
pub fn enable(executable: &Path) -> Result<String, AutostartError> {
    let agent = launchd_agent(AGENT_LABEL, checked_path(executable)?);
    let path = agent_file()?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(&path, agent)?;
    let path_text = path
        .to_str()
        .ok_or(AutostartError::UnsupportedPath(path.clone()))?;
    let user_id = crate::instance::current_user_id().map_err(|error| AutostartError::Tool {
        tool: "id",
        detail: error.to_string(),
    })?;
    let domain = format!("gui/{user_id}");
    // Unload an earlier copy of the agent first; this fails harmlessly if none is loaded.
    let _ = run_tool(
        "launchctl",
        &["bootout", &format!("{domain}/{AGENT_LABEL}")],
    );
    run_tool("launchctl", &["bootstrap", &domain, path_text])?;
    Ok(format!("Autostart is on. {}", running_in_background()))
}

/// Turns autostart off. Returns whether it was on. A running copy keeps running.
#[cfg(target_os = "macos")]
pub fn disable() -> Result<bool, AutostartError> {
    let path = agent_file()?;
    if !path.exists() {
        return Ok(false);
    }
    std::fs::remove_file(&path)?;
    Ok(true)
}

/// A launchd agent that runs the app once at login.
#[cfg(any(target_os = "macos", test))]
fn launchd_agent(label: &str, executable: &str) -> String {
    let escaped = executable
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Created by `onelastdua autostart on`. Remove with `onelastdua autostart off`. -->
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{escaped}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#
    )
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "OneLastDua";

/// Turns autostart on and starts the bot in the background now. Returns a message for the user.
#[cfg(windows)]
pub fn enable(executable: &Path) -> Result<String, AutostartError> {
    // Quoted, so a folder with spaces works. `background` starts the bot without a window.
    let command = format!("\"{}\" background", checked_path(executable)?);
    run_tool(
        "reg",
        &[
            "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &command, "/f",
        ],
    )?;
    start_without_window(executable)?;
    Ok(format!(
        "Autostart is on. {}\n\
         You can also turn autostart off in Task Manager → Startup apps.",
        running_in_background()
    ))
}

/// Starts the bot as a separate process without a console window. It still
/// shows as `onelastdua.exe` in Task Manager, and `onelastdua stop` ends it.
/// Flags: <https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags>
#[cfg(windows)]
pub fn start_without_window(executable: &Path) -> Result<(), AutostartError> {
    use std::os::windows::process::CommandExt;

    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new(executable)
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Turns autostart off. Returns whether it was on. A running copy keeps running.
#[cfg(windows)]
pub fn disable() -> Result<bool, AutostartError> {
    if run_tool("reg", &["query", RUN_KEY, "/v", RUN_VALUE]).is_err() {
        return Ok(false);
    }
    run_tool("reg", &["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_systemd_unit_runs_the_app_with_special_characters_escaped() {
        let unit = systemd_unit("/home/me/100% $bot/onelastdua");

        assert!(unit.contains("ExecStart=\"/home/me/100%% $$bot/onelastdua\"\n"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn the_launchd_agent_runs_the_app_at_login() {
        let agent = launchd_agent("onelastdua", "/Users/me/A&B/onelastdua");

        assert!(agent.contains("<string>/Users/me/A&amp;B/onelastdua</string>"));
        assert!(agent.contains("<key>RunAtLoad</key>\n    <true/>"));
    }

    #[test]
    #[cfg(unix)]
    fn unsafe_paths_are_refused() {
        assert!(checked_path(Path::new("relative/onelastdua")).is_err());
        assert!(checked_path(Path::new("/tmp/a\"b/onelastdua")).is_err());
        assert!(checked_path(Path::new("/tmp/a\nb/onelastdua")).is_err());
        assert!(checked_path(Path::new("/opt/onelastdua/onelastdua")).is_ok());
    }
}
