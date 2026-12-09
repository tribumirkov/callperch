use std::{
    env,
    ffi::OsString,
    fs::{self, File, Permissions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use callperch::{
    browser_process::ProcessConfig,
    browser_sidecar::{SidecarLimits, serve_account_chromium, serve_chromium},
    config::ConfigError,
};
use rustix::{
    fs::{Mode, OFlags, open},
    process::geteuid,
};
use tokio::net::UnixListener;

use super::{Shutdown, absolute_path, socket_path};

struct Settings {
    socket: PathBuf,
    process: ProcessConfig,
    limits: SidecarLimits,
}

impl Settings {
    fn read(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, ConfigError> {
        let limit = |name, default| {
            let ms = match get(name) {
                None => default,
                Some(value) => value
                    .to_str()
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|value| (1..=60_000).contains(value))
                    .ok_or(ConfigError::Invalid(name))?,
            };
            Ok(Duration::from_millis(ms))
        };
        Ok(Self {
            socket: socket_path(&get)?,
            process: ProcessConfig {
                executable: absolute_path(&get, "CALLPERCH_CHROMIUM_EXECUTABLE")?,
                profile_root: absolute_path(&get, "CALLPERCH_BROWSER_PROFILE_ROOT")?,
                startup_timeout: limit("CALLPERCH_BROWSER_STARTUP_MS", 30_000)?,
                term_grace: limit("CALLPERCH_BROWSER_TERM_GRACE_MS", 2_000)?,
                kill_timeout: limit("CALLPERCH_BROWSER_KILL_MS", 3_000)?,
            },
            limits: SidecarLimits {
                handshake: limit("CALLPERCH_BROWSER_HANDSHAKE_MS", 2_000)?,
                response: limit("CALLPERCH_BROWSER_RESPONSE_MS", 2_000)?,
                cleanup: limit("CALLPERCH_BROWSER_CLEANUP_MS", 8_000)?,
                audio_readiness: limit("CALLPERCH_BROWSER_AUDIO_READINESS_MS", 15_000)?,
            },
        })
    }
}

/// The deployment owns an owner-only directory and grants the sidecar sole
/// responsibility for its entries. Pin that directory for bind and cleanup.
struct SocketEntry {
    _directory: File,
    path: PathBuf,
    identity: (u64, u64),
}

impl SocketEntry {
    fn bind(path: &Path, mode: u32) -> io::Result<(UnixListener, Self)> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let directory = File::from(open(
            parent,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let metadata = directory.metadata()?;
        if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o777 != 0o700 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name);
        // Bind fails for every existing entry, including stale sockets.
        let listener = UnixListener::bind(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_socket() || metadata.uid() != geteuid().as_raw() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let entry = Self {
            _directory: directory,
            path,
            identity: (metadata.dev(), metadata.ino()),
        };
        entry.set_mode(mode)?;
        Ok((listener, entry))
    }

    fn set_mode(&self, mode: u32) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if !metadata.file_type().is_socket() || (metadata.dev(), metadata.ino()) != self.identity {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        fs::set_permissions(&self.path, Permissions::from_mode(mode))
    }
}

impl Drop for SocketEntry {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && (metadata.dev(), metadata.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) fn run(account: bool) -> Result<(), String> {
    let get = |name: &str| match (account, name) {
        (true, "CALLPERCH_CHROMIUM_EXECUTABLE") => Some("/usr/bin/google-chrome-stable".into()),
        (true, "CALLPERCH_BROWSER_PROFILE_ROOT") => Some("/run/callperch-profile".into()),
        _ => env::var_os(name),
    };
    let settings = Settings::read(get).map_err(|error| error.to_string())?;
    super::run(async move {
        let shutdown = Shutdown::install()?;
        let mode = if account { 0o000 } else { 0o600 };
        let (listener, entry) =
            SocketEntry::bind(&settings.socket, mode).map_err(|_| "browser socket setup failed")?;
        let result = if account {
            let mut published = Ok(());
            // The account driver only polls shutdown from the control loop,
            // after Chrome has started and passed its sandbox and setup checks.
            let wait = async {
                published = entry.set_mode(0o600);
                if published.is_ok() {
                    shutdown.wait().await;
                }
            };
            serve_account_chromium(listener, settings.limits, wait)
                .await
                .and(published)
        } else {
            serve_chromium(listener, settings.limits, settings.process, shutdown.wait()).await
        };
        result
            .map_err(|_| "browser sidecar setup or supervision failed; retire the namespace".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;

    #[test]
    fn settings_only_read_named_browser_values() {
        let settings = Settings::read(|name| match name {
            super::super::SOCKET => Some("/private/control/socket".into()),
            "CALLPERCH_CHROMIUM_EXECUTABLE" => Some("/usr/bin/chromium".into()),
            "CALLPERCH_BROWSER_PROFILE_ROOT" => Some("/private/profiles".into()),
            "CALLPERCH_BROWSER_STARTUP_MS"
            | "CALLPERCH_BROWSER_TERM_GRACE_MS"
            | "CALLPERCH_BROWSER_KILL_MS"
            | "CALLPERCH_BROWSER_HANDSHAKE_MS"
            | "CALLPERCH_BROWSER_RESPONSE_MS"
            | "CALLPERCH_BROWSER_CLEANUP_MS"
            | "CALLPERCH_BROWSER_AUDIO_READINESS_MS" => None,
            _ => panic!("unexpected setting lookup"),
        })
        .unwrap();
        assert_eq!(settings.limits.cleanup, Duration::from_secs(8));
    }

    #[tokio::test]
    async fn private_socket_refuses_collisions_and_leaves_replacement_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("control.sock");
        fs::set_permissions(directory.path(), Permissions::from_mode(0o755)).unwrap();
        assert!(SocketEntry::bind(&path, 0o600).is_err());
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();

        fs::write(&path, "fixture").unwrap();
        assert!(SocketEntry::bind(&path, 0o600).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"fixture");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("missing", &path).unwrap();
        assert!(SocketEntry::bind(&path, 0o600).is_err());
        fs::remove_file(&path).unwrap();

        let (listener, entry) = SocketEntry::bind(&path, 0o600).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(SocketEntry::bind(&path, 0o600).is_err());
        UnixStream::connect(&path).await.unwrap();
        fs::remove_file(&path).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        drop(entry);
        assert!(path.exists());
        drop(replacement);
        assert!(SocketEntry::bind(&path, 0o600).is_err());
        fs::remove_file(&path).unwrap();

        let (_listener, entry) = SocketEntry::bind(&path, 0o000).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o000);
        entry.set_mode(0o600).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o600);
        drop(entry);
        assert!(!path.exists());
        drop(listener);
    }
}
