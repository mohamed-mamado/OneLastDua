//! Keeps a single copy of the app running, and stops it on request.
//!
//! Two running copies would send every reminder twice, which can easily happen
//! with autostart plus a double-click. A lock on an empty file next to the app
//! prevents that; the operating system releases the lock when the app exits,
//! even after a crash.
//!
//! `onelastdua stop` uses the operating system's own process tools, never a
//! network socket.

use std::fmt;
use std::fs::{File, TryLockError};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::cli::COMMAND;
use crate::private_file;

/// The lock file's name. It lives next to the app and is always empty.
pub const LOCK_FILE_NAME: &str = "onelastdua.lock";

/// How long `stop` waits for the app to exit before reporting a problem.
const STOP_WAIT: Duration = Duration::from_secs(15);
const STOP_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// Holds the single-copy lock until dropped (when the app exits).
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

/// Why the lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// Another copy of the app is running from this folder.
    AlreadyRunning,
    /// The lock file could not be created or locked.
    Io(std::io::Error),
}

impl fmt::Display for LockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => write!(
                formatter,
                "OneLastDua is already running. To stop it, run: {COMMAND} stop"
            ),
            Self::Io(error) => write!(formatter, "could not use the lock file: {error}"),
        }
    }
}

impl std::error::Error for LockError {}

/// Takes the single-copy lock, or reports that another copy holds it.
pub fn acquire(path: &Path) -> Result<InstanceLock, LockError> {
    let file = open_lock_file(path).map_err(LockError::Io)?;
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(LockError::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(LockError::Io(error)),
    }
}

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    private_file::open_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Why `stop` did not work.
#[derive(Debug)]
pub enum StopError {
    /// A system tool could not be run.
    Tool {
        tool: &'static str,
        error: std::io::Error,
    },
    /// The system refused to stop the app, for example because another user started it.
    Refused { process_id: u32 },
    /// The app was asked to stop but is still running.
    StillRunning,
}

impl fmt::Display for StopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tool { tool, error } => write!(formatter, "could not run `{tool}`: {error}"),
            Self::Refused { process_id } => write!(
                formatter,
                "the system refused to stop OneLastDua (process {process_id}). \
                 It may have been started by another user."
            ),
            Self::StillRunning => formatter.write_str(
                "OneLastDua was asked to stop but is still running. Try again in a moment.",
            ),
        }
    }
}

impl std::error::Error for StopError {}

/// What `stop` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped,
    NotRunning,
}

/// Stops every other running copy of the app and waits until they have exited.
pub fn stop_running_app() -> Result<StopOutcome, StopError> {
    let targets = other_running_copies()?;
    if targets.is_empty() {
        return Ok(StopOutcome::NotRunning);
    }
    // Ask every copy, even if one refuses, so one problem never leaves the others running.
    let mut first_refusal = None;
    let mut asked = Vec::new();
    for &process_id in &targets {
        match ask_to_stop(process_id) {
            Ok(()) => asked.push(process_id),
            Err(error) => {
                first_refusal.get_or_insert(error);
            }
        }
    }

    let deadline = Instant::now() + STOP_WAIT;
    loop {
        let still_running = other_running_copies()?;
        if !asked.iter().any(|target| still_running.contains(target)) {
            return match first_refusal {
                Some(error) => Err(error),
                None => Ok(StopOutcome::Stopped),
            };
        }
        if Instant::now() >= deadline {
            return Err(StopError::StillRunning);
        }
        std::thread::sleep(STOP_CHECK_INTERVAL);
    }
}

/// Process IDs of running copies of the app, excluding this one.
fn other_running_copies() -> Result<Vec<u32>, StopError> {
    let own_id = std::process::id();
    Ok(running_copies()?
        .into_iter()
        .filter(|&process_id| process_id != own_id)
        .collect())
}

/// `pgrep -x` matches the exact process name, and `-u` limits it to this user's
/// processes, so other people's copies are never touched. It exits with 1 when nothing matches.
#[cfg(unix)]
fn running_copies() -> Result<Vec<u32>, StopError> {
    let user_id = current_user_id().map_err(|error| StopError::Tool { tool: "id", error })?;
    let output = run_tool("pgrep", &["-x", "-u", &user_id, "onelastdua"])?;
    Ok(parse_pgrep(&String::from_utf8_lossy(&output.stdout)))
}

/// The numeric ID of the user running the app, from the standard `id -u` tool.
#[cfg(unix)]
pub(crate) fn current_user_id() -> std::io::Result<String> {
    let output = Command::new("id").arg("-u").stdin(Stdio::null()).output()?;
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() && !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
        Ok(id)
    } else {
        Err(std::io::Error::other("could not read the user ID"))
    }
}

/// Asks the app to shut down cleanly (SIGTERM); it closes its connections and exits.
#[cfg(unix)]
fn ask_to_stop(process_id: u32) -> Result<(), StopError> {
    let output = run_tool("kill", &["-TERM", &process_id.to_string()])?;
    if output.status.success() {
        Ok(())
    } else {
        Err(StopError::Refused { process_id })
    }
}

/// `tasklist` in CSV form: one quoted line per process, the PID in the second column.
#[cfg(windows)]
fn running_copies() -> Result<Vec<u32>, StopError> {
    let output = run_tool(
        "tasklist",
        &["/FI", "IMAGENAME eq onelastdua.exe", "/FO", "CSV", "/NH"],
    )?;
    Ok(parse_tasklist(&String::from_utf8_lossy(&output.stdout)))
}

/// Console apps on Windows can only be ended with `/F`. That is safe here: the
/// database survives it, and the next start tidies up open gatherings.
#[cfg(windows)]
fn ask_to_stop(process_id: u32) -> Result<(), StopError> {
    let output = run_tool("taskkill", &["/F", "/PID", &process_id.to_string()])?;
    if output.status.success() {
        Ok(())
    } else {
        Err(StopError::Refused { process_id })
    }
}

fn run_tool(tool: &'static str, arguments: &[&str]) -> Result<std::process::Output, StopError> {
    Command::new(tool)
        .args(arguments)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| StopError::Tool { tool, error })
}

#[cfg(any(unix, test))]
fn parse_pgrep(output: &str) -> Vec<u32> {
    output
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

#[cfg(any(windows, test))]
fn parse_tasklist(output: &str) -> Vec<u32> {
    output
        .lines()
        // Windows file names are case-insensitive, so a renamed OneLastDua.exe still matches.
        .filter(|line| line.to_ascii_lowercase().starts_with("\"onelastdua.exe\""))
        .filter_map(|line| line.split(',').nth(1))
        .filter_map(|column| column.trim_matches('"').parse().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_copy_cannot_take_the_lock() {
        let path = std::env::temp_dir().join(format!(
            "onelastdua-test-{}-{LOCK_FILE_NAME}",
            std::process::id()
        ));

        let first = acquire(&path).unwrap();
        assert!(matches!(acquire(&path), Err(LockError::AlreadyRunning)));

        drop(first);
        let again = acquire(&path);
        assert!(again.is_ok());
        drop(again);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pgrep_output_is_read() {
        assert_eq!(parse_pgrep("123\n456\n"), vec![123, 456]);
        assert_eq!(parse_pgrep(""), Vec::<u32>::new());
    }

    #[test]
    fn tasklist_output_is_read() {
        let output = "\"onelastdua.exe\",\"4242\",\"Console\",\"1\",\"9,120 K\"\r\n";
        assert_eq!(parse_tasklist(output), vec![4242]);
        assert_eq!(
            parse_tasklist("INFO: No tasks are running which match the specified criteria.\r\n"),
            Vec::<u32>::new()
        );
    }
}
