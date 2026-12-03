//! The app's command line: `onelastdua`, `onelastdua stop`, and
//! `onelastdua autostart on|off`.

/// What the person running the app asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// No arguments: run the bot.
    Run,
    /// Stop the bot and turn autostart off.
    Stop,
    /// Start the bot automatically when the user logs in (`true`), or stop doing so.
    Autostart(bool),
    /// Show how to use the app.
    Help,
    /// Windows only: start the bot without a console window, then exit. Used by
    /// autostart, because Windows opens a window for every console app it starts.
    #[cfg(windows)]
    Background,
}

/// How to type the app's name in a terminal opened in its folder. Linux and
/// macOS only run programs from the current folder with `./`; PowerShell needs
/// `.\\`, which also works in the Command Prompt.
#[cfg(not(windows))]
pub const COMMAND: &str = "./onelastdua";
/// How to type the app's name in a terminal opened in its folder. Linux and
/// macOS only run programs from the current folder with `./`; PowerShell needs
/// `.\\`, which also works in the Command Prompt.
#[cfg(windows)]
pub const COMMAND: &str = ".\\onelastdua";

/// How to use the app, shown for `help` and after a mistyped command.
#[cfg(not(windows))]
pub const USAGE: &str = "\
Usage (in a terminal opened in the app's folder):
  ./onelastdua                   Run the bot (the first time, it asks for your bot token)
  ./onelastdua stop              Stop the bot and turn autostart off
  ./onelastdua autostart on      Run the bot in the background and start it when you log in
  ./onelastdua autostart off     Stop starting it automatically
  ./onelastdua help              Show this help";

/// How to use the app, shown for `help` and after a mistyped command.
#[cfg(windows)]
pub const USAGE: &str = "\
Usage (in PowerShell or the Command Prompt opened in the app's folder):
  .\\onelastdua                   Run the bot (the first time, it asks for your bot token)
  .\\onelastdua stop              Stop the bot and turn autostart off
  .\\onelastdua autostart on      Run the bot in the background and start it when you log in
  .\\onelastdua autostart off     Stop starting it automatically
  .\\onelastdua background        Run the bot in the background without a window
  .\\onelastdua help              Show this help";

/// Reads the command from the arguments after the program name.
/// Returns `None` for anything not listed in [`USAGE`].
pub fn parse<'a>(arguments: impl IntoIterator<Item = &'a str>) -> Option<Command> {
    let arguments: Vec<&str> = arguments.into_iter().collect();
    match arguments.as_slice() {
        [] => Some(Command::Run),
        ["stop"] => Some(Command::Stop),
        ["autostart", "on"] => Some(Command::Autostart(true)),
        ["autostart", "off"] => Some(Command::Autostart(false)),
        ["help" | "--help" | "-h"] => Some(Command::Help),
        #[cfg(windows)]
        ["background"] => Some(Command::Background),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_commands_are_recognized() {
        assert_eq!(parse([]), Some(Command::Run));
        assert_eq!(parse(["stop"]), Some(Command::Stop));
        assert_eq!(parse(["autostart", "on"]), Some(Command::Autostart(true)));
        assert_eq!(parse(["autostart", "off"]), Some(Command::Autostart(false)));
        assert_eq!(parse(["--help"]), Some(Command::Help));
    }

    #[test]
    fn anything_else_is_rejected() {
        assert_eq!(parse(["start"]), None);
        assert_eq!(parse(["autostart"]), None);
        assert_eq!(parse(["autostart", "maybe"]), None);
        assert_eq!(parse(["stop", "now"]), None);
    }
}
