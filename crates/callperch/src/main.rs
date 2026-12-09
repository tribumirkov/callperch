use std::{env, ffi::OsString, process::ExitCode};

#[cfg(unix)]
mod executable;

const HELP: &str = "Usage: callperch [serve | browser-sidecar | --help]

  serve            Run the private capture API (default, Unix)
  browser-sidecar  Run the Chromium supervisor (Linux, non-root namespace PID 1)

Use --help after either role to show this usage. See README.md for configuration.";

#[derive(Debug, PartialEq, Eq)]
enum Role {
    Serve,
    BrowserSidecar,
    AccountBrowserSidecar,
    Help,
}

fn role(mut args: impl Iterator<Item = OsString>) -> Result<Role, &'static str> {
    let first = args.next();
    let selected = match first.as_deref().and_then(|arg| arg.to_str()) {
        _ if first.is_none() => return Ok(Role::Serve),
        Some("serve") => Role::Serve,
        Some("browser-sidecar") => Role::BrowserSidecar,
        Some("account-browser-sidecar") => Role::AccountBrowserSidecar,
        Some("-h" | "--help") => Role::Help,
        _ => return Err("invalid command; see --help"),
    };
    match args.next() {
        None => Ok(selected),
        Some(arg) if selected != Role::Help && (arg == "--help" || arg == "-h") => {
            if args.next().is_none() {
                Ok(Role::Help)
            } else {
                Err("invalid command arguments; see --help")
            }
        }
        Some(_) => Err("invalid command arguments; see --help"),
    }
}

fn main() -> ExitCode {
    let selected = match role(env::args_os().skip(1)) {
        Ok(Role::Help) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(selected) => selected,
        Err(reason) => {
            eprintln!("callperch: {reason}");
            return ExitCode::from(2);
        }
    };
    match run(selected) {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("callperch: {reason}");
            ExitCode::FAILURE
        }
    }
}

fn run(selected: Role) -> Result<(), String> {
    match selected {
        #[cfg(unix)]
        Role::Serve => executable::serve(),
        #[cfg(not(unix))]
        Role::Serve => Err("serve requires Unix".into()),
        #[cfg(target_os = "linux")]
        Role::BrowserSidecar => executable::sidecar::run(false),
        #[cfg(target_os = "linux")]
        Role::AccountBrowserSidecar => executable::sidecar::run(true),
        #[cfg(not(target_os = "linux"))]
        Role::BrowserSidecar | Role::AccountBrowserSidecar => {
            Err("browser-sidecar requires Linux".into())
        }
        Role::Help => unreachable!("help is handled before running a role"),
    }
}
