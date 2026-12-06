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
    browser_sidecar::{SidecarLimits, serve_chromium},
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
    fn bind(path: &Path) -> io::Result<(UnixListener, Self)> {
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
        fs::set_permissions(&entry.path, Permissions::from_mode(0o600))?;
        Ok((listener, entry))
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

pub(crate) fn run() -> Result<(), String> {
    let settings = Settings::read(|name| env::var_os(name)).map_err(|error| error.to_string())?;
    super::run(async move {
        let shutdown = Shutdown::install()?;
        let (listener, _entry) =
            SocketEntry::bind(&settings.socket).map_err(|_| "browser socket setup failed")?;
        serve_chromium(listener, settings.limits, settings.process, shutdown.wait())
            .await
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
        assert!(SocketEntry::bind(&path).is_err());
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();

        fs::write(&path, "fixture").unwrap();
        assert!(SocketEntry::bind(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"fixture");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("missing", &path).unwrap();
        assert!(SocketEntry::bind(&path).is_err());
        fs::remove_file(&path).unwrap();

        let (listener, entry) = SocketEntry::bind(&path).unwrap();
        assert_eq!(fs::symlink_metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(SocketEntry::bind(&path).is_err());
        UnixStream::connect(&path).await.unwrap();
        fs::remove_file(&path).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        drop(entry);
        assert!(path.exists());
        drop(replacement);
        assert!(SocketEntry::bind(&path).is_err());
        fs::remove_file(&path).unwrap();

        let (_listener, entry) = SocketEntry::bind(&path).unwrap();
        drop(entry);
        assert!(!path.exists());
        drop(listener);
    }
}
