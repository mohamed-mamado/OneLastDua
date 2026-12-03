//! Starts OneLastDua, or runs one of its commands (`stop`, `autostart on|off`).

use std::error::Error;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use onelastdua::cli::{self, COMMAND, Command, USAGE};
use onelastdua::config::{CONFIG_FILE_NAME, Config, ConfigError};
use onelastdua::database::Database;
use onelastdua::first_run::{self, RunChoice};
use onelastdua::instance::{self, InstanceLock, LOCK_FILE_NAME, LockError, StopOutcome};
use onelastdua::{autostart, bot, log};

/// The database file's name. It lives next to the app, like the config.
const DATABASE_FILE_NAME: &str = "onelastdua.db";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = cli::parse(arguments.iter().map(String::as_str)) else {
        eprintln!("Unknown command.\n\n{USAGE}");
        return ExitCode::FAILURE;
    };

    // Running the bot keeps the window open at the end unless the user stopped it,
    // so a message is never lost when a double-clicked window closes.
    let (result, keep_window_open) = match command {
        Command::Run => match run_bot() {
            Ok(RunEnd::Stopped) => (Ok(()), false),
            Ok(RunEnd::LeftRunning) => (Ok(()), true),
            Err(error) => (Err(error), true),
        },
        Command::Stop => (stop(), false),
        Command::Autostart(enabled) => (set_autostart(enabled), false),
        Command::Help => {
            println!("{USAGE}");
            (Ok(()), false)
        }
        #[cfg(windows)]
        Command::Background => (start_in_background(), false),
    };
    let code = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error(&error.to_string());
            ExitCode::FAILURE
        }
    };
    if keep_window_open {
        wait_before_closing_window();
    }
    code
}

/// How running the bot ended.
enum RunEnd {
    /// The bot ran here and was stopped.
    Stopped,
    /// The bot keeps running elsewhere: in the background, or as another copy.
    LeftRunning,
}

fn run_bot() -> Result<RunEnd, Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let app_folder = app_folder(&executable)?;
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| "Could not set up encryption.")?;
    // Single-threaded: the bot does little work at a time, so one thread is the lightest choice.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    // A person at a terminal is asked; a service (no terminal) never is.
    let interactive = std::io::stdin().is_terminal();
    let config_path = app_folder.join(CONFIG_FILE_NAME);
    let config = match Config::load(&config_path) {
        Ok(config) => config,
        // First start: ask for the tokens instead of failing.
        Err(ConfigError::Missing(_) | ConfigError::TokenNotSet(_)) if interactive => {
            runtime.block_on(first_run::run(&config_path))?;
            Config::load(&config_path)?
        }
        Err(error) => return Err(error.into()),
    };

    // Held until the app exits, so a second copy cannot start meanwhile.
    let lock_path = app_folder.join(LOCK_FILE_NAME);
    let Ok(mut lock) = take_lock(&lock_path) else {
        // Not an error: the bot is already doing its job. Exiting successfully also
        // keeps autostart services from retrying.
        println!("{}", LockError::AlreadyRunning);
        return Ok(RunEnd::LeftRunning);
    };

    if interactive && first_run::ask_where_to_run()? == RunChoice::Background {
        // The background copy takes the lock over.
        drop(lock.take());
        match autostart::enable(&executable) {
            Ok(message) => {
                println!("\n✅ {message}");
                return Ok(RunEnd::LeftRunning);
            }
            Err(error) => {
                log::warn(&format!(
                    "Could not start in the background ({error}). Running in this window instead."
                ));
                let Ok(again) = take_lock(&lock_path) else {
                    println!("{}", LockError::AlreadyRunning);
                    return Ok(RunEnd::LeftRunning);
                };
                lock = again;
            }
        }
    }

    let database = Database::open(&app_folder.join(DATABASE_FILE_NAME))?;
    if interactive {
        println!(
            "\nOneLastDua is running in this window. Keep it open (you can minimize it); \
             closing it stops the bot.\n"
        );
    }
    log::info("Connecting to Discord...");
    runtime.block_on(bot::run(&config, database))?;
    drop(lock);
    Ok(RunEnd::Stopped)
}

/// Takes the single-copy lock. Fails only if another copy holds it; if the lock
/// cannot be checked at all, warns and returns `None` so the app still runs.
fn take_lock(path: &Path) -> Result<Option<InstanceLock>, LockError> {
    match instance::acquire(path) {
        Ok(lock) => Ok(Some(lock)),
        Err(LockError::AlreadyRunning) => Err(LockError::AlreadyRunning),
        Err(error) => {
            log::warn(&format!(
                "Could not check for another running copy ({error}). Continuing."
            ));
            Ok(None)
        }
    }
}

/// On Windows, a double-clicked app's window closes the moment it exits. Waiting
/// for Enter lets the person read the last message first.
fn wait_before_closing_window() {
    if cfg!(windows) && std::io::stdin().is_terminal() {
        println!("\nPress Enter to close this window.");
        // Any answer, or none if input fails, means the window may close.
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}

/// Stops the bot and turns autostart off: a bot the user stopped should stay
/// stopped, also after the next login. `autostart on` starts it again.
fn stop() -> Result<(), Box<dyn Error>> {
    let autostart_was_on = match autostart::disable() {
        Ok(was_on) => was_on,
        Err(error) => {
            log::warn(&format!("Could not turn autostart off: {error}"));
            false
        }
    };
    let outcome = instance::stop_running_app()?;
    match (outcome, autostart_was_on) {
        (StopOutcome::Stopped, false) => println!("OneLastDua stopped."),
        (StopOutcome::NotRunning, false) => println!("OneLastDua is not running."),
        (StopOutcome::Stopped, true) => println!("OneLastDua stopped. Autostart is now off."),
        (StopOutcome::NotRunning, true) => {
            println!("OneLastDua was not running. Autostart is now off.");
        }
    }
    if autostart_was_on {
        println!("To start it again in the background: {COMMAND} autostart on");
    }
    Ok(())
}

fn set_autostart(enabled: bool) -> Result<(), Box<dyn Error>> {
    if enabled {
        println!("{}", autostart::enable(&std::env::current_exe()?)?);
    } else if autostart::disable()? {
        println!(
            "Autostart is off. If OneLastDua is running now, it keeps running. \
             To stop it: {COMMAND} stop"
        );
    } else {
        println!("Autostart was already off.");
    }
    Ok(())
}

#[cfg(windows)]
fn start_in_background() -> Result<(), Box<dyn Error>> {
    autostart::start_without_window(&std::env::current_exe()?)?;
    Ok(())
}

/// The folder containing the app, where `config.toml` and the database live.
fn app_folder(executable: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let folder = executable
        .parent()
        .map(Path::to_path_buf)
        .ok_or("Could not find the app's folder.")?;
    Ok(folder)
}
