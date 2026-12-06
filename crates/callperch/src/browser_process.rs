//! Single-use Chromium slot for the isolated Linux browser supervisor.
//!
//! The supervisor must be PID 1 of a dedicated PID namespace, the sole child
//! launcher and waiter, with default SIGCHLD handling. No init wrapper, exec
//! probes, peer workloads, or external process injection may share that namespace.
//! Its private network namespace must have no CDP forwarding. The executable,
//! procfs and profile root are deployment-owned. The profile root must be private
//! local disposable storage. The supervisor must own a single slot and keep
//! unrelated file descriptors close-on-exec. This module checks PID and UID.
//! Deployment must establish isolation, signal permissions, sandboxing,
//! executable provenance and a launch environment that prevents privilege gain.
//!
//! Keep the slot alive and poll cleanup after every launch attempt, including
//! startup failure, leader exit and control disconnect. After unverified cleanup,
//! keep the slot fenced and recycle the entire namespace if it cannot be drained.
//! Dropping the slot does not terminate processes or remove a live profile.

use std::{
    fs::{self, File},
    io::{self, Read},
    net::{Ipv4Addr, SocketAddrV4},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use rustix::{
    fs::{FileType, Mode, OFlags, fstat, open, openat},
    io::Errno,
    process::{Pid, Signal, WaitOptions, geteuid, getpid, getuid, kill_process_group, wait},
};
use uuid::Uuid;

use crate::runner::RunKey;

const DISCOVERY_LIMIT: u64 = 256;
const REAP_BATCH: usize = 32;

#[derive(Clone)]
pub struct ProcessConfig {
    pub executable: PathBuf,
    pub profile_root: PathBuf,
    /// Discovery budget measured from the start attempt.
    pub startup_timeout: Duration,
    /// Time after the first TERM attempt before the next poll escalates.
    pub term_grace: Duration,
    /// Verification budget measured from the first KILL attempt.
    pub kill_timeout: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CdpEndpoint {
    pub address: SocketAddrV4,
    pub browser_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Startup {
    Starting,
    Ready(CdpEndpoint),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cleanup {
    Pending,
    Unverified,
    Reaped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessError {
    Root,
    RequiresNamespaceInit,
    InvalidConfig,
    WrongRun,
    InvalidState,
    Profile,
    Spawn,
    LeaderExited,
    Liveness,
    Discovery,
    StartupTimeout,
}

#[must_use]
pub struct ChromiumProcess {
    key: RunKey,
    config: ProcessConfig,
    state: Slot,
}

enum Slot {
    Fresh,
    Occupied(Run),
    Reaped,
}

#[derive(Default)]
struct Run {
    profile: Option<PathBuf>,
    discovery_dir: Option<File>,
    leader: Option<Child>,
    started: Option<Instant>,
    startup: Option<Result<Startup, ProcessError>>,
    term_at: Option<Instant>,
    kill_at: Option<Instant>,
    tree_gone: bool,
}

impl ChromiumProcess {
    pub fn new(key: RunKey, config: ProcessConfig) -> Result<Self, ProcessError> {
        Self::validate_config(&config)?;
        Ok(Self {
            key,
            config,
            state: Slot::Fresh,
        })
    }

    pub(crate) fn validate_config(config: &ProcessConfig) -> Result<(), ProcessError> {
        if getuid().is_root() || geteuid().is_root() {
            return Err(ProcessError::Root);
        }
        if getpid() != Pid::INIT {
            return Err(ProcessError::RequiresNamespaceInit);
        }
        Self::validate_paths(config)
    }

    fn validate_paths(config: &ProcessConfig) -> Result<(), ProcessError> {
        if !config.executable.is_absolute()
            || !config.profile_root.is_absolute()
            || config.startup_timeout.is_zero()
            || config.term_grace.is_zero()
            || config.kill_timeout.is_zero()
        {
            return Err(ProcessError::InvalidConfig);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn configured(key: RunKey, config: ProcessConfig) -> Result<Self, ProcessError> {
        Self::validate_paths(&config)?;
        Ok(Self {
            key,
            config,
            state: Slot::Fresh,
        })
    }

    /// Synchronously spawns one executable. A failed attempt still requires reap.
    pub fn start(&mut self, key: RunKey) -> Result<(), ProcessError> {
        self.check_key(key)?;
        if !matches!(self.state, Slot::Fresh) {
            return Err(ProcessError::InvalidState);
        }
        self.state = Slot::Occupied(Run::default());
        let Slot::Occupied(run) = &mut self.state else {
            unreachable!();
        };
        run.started = Some(Instant::now());
        let profile = tempfile::Builder::new()
            .prefix("chromium-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.config.profile_root)
            .map_err(|_| ProcessError::Profile)?
            .keep();
        run.profile = Some(profile);
        let profile = run.profile.as_deref().expect("profile just set");
        let dir = open(
            profile,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| ProcessError::Profile)?;
        run.discovery_dir = Some(dir.into());
        run.leader = Some(
            command(&self.config.executable, profile)
                .spawn()
                .map_err(|_| ProcessError::Spawn)?,
        );
        Ok(())
    }

    /// Polls discovery and the leader. Readiness means discovery metadata was
    /// validated. The caller still needs to connect to CDP. Errors require reap.
    pub fn poll_startup(&mut self, key: RunKey) -> Result<Startup, ProcessError> {
        self.check_key(key)?;
        let Slot::Occupied(run) = &mut self.state else {
            return Err(ProcessError::InvalidState);
        };
        if run.term_at.is_some() {
            return Err(ProcessError::InvalidState);
        }
        if let Some(Err(error)) = run.startup {
            return Err(error);
        }
        let result = run.discover(self.config.startup_timeout);
        if result != Ok(Startup::Starting) {
            run.startup = Some(result);
        }
        result
    }

    /// Call repeatedly until Reaped or until the supervisor retires the namespace.
    /// The caller sets the polling cadence. Unverified keeps the slot fenced and
    /// permits later verification attempts.
    pub fn reap(&mut self, key: RunKey) -> Result<Cleanup, ProcessError> {
        self.check_key(key)?;
        if let Slot::Occupied(run) = &mut self.state {
            let status = run.cleanup(&self.config, signal_namespace);
            if status != Cleanup::Reaped {
                return Ok(status);
            }
        }
        // Reaping before start also permanently fences this exact run.
        self.state = Slot::Reaped;
        Ok(Cleanup::Reaped)
    }

    fn check_key(&self, key: RunKey) -> Result<(), ProcessError> {
        if key != self.key {
            return Err(ProcessError::WrongRun);
        }
        Ok(())
    }
}

impl Run {
    fn discover(&mut self, timeout: Duration) -> Result<Startup, ProcessError> {
        let started = self.started.ok_or(ProcessError::InvalidState)?;
        self.poll_leader().map_err(|_| ProcessError::Liveness)?;
        if self.leader.is_none() {
            return Err(ProcessError::LeaderExited);
        }
        if let Some(Ok(ready)) = self.startup {
            return Ok(ready);
        }
        if started.elapsed() >= timeout {
            return Err(ProcessError::StartupTimeout);
        }
        let dir = self
            .discovery_dir
            .as_ref()
            .ok_or(ProcessError::InvalidState)?;
        let endpoint = read_endpoint(dir).map_err(|_| ProcessError::Discovery)?;
        if started.elapsed() >= timeout {
            return Err(ProcessError::StartupTimeout);
        }
        Ok(endpoint.map_or(Startup::Starting, Startup::Ready))
    }

    fn poll_leader(&mut self) -> io::Result<()> {
        if let Some(leader) = &mut self.leader
            && leader.try_wait()?.is_some()
        {
            self.leader = None;
        }
        Ok(())
    }

    fn verify_tree(&mut self) -> io::Result<bool> {
        self.poll_leader()?;
        if self.leader.is_some() {
            return Ok(false);
        }
        // PID 1 adopts orphans, including children that left the launch group.
        // Linux reparents them with SIGCHLD. Only ECHILD proves the tree is gone.
        for _ in 0..REAP_BATCH {
            match wait(WaitOptions::NOHANG) {
                Err(Errno::CHILD) => return Ok(true),
                Ok(None) => return Ok(false),
                Ok(Some(_)) | Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    fn cleanup(&mut self, config: &ProcessConfig, mut signal_all: impl FnMut(Signal)) -> Cleanup {
        let mut leader_pid_reserved = false;
        if !self.tree_gone
            && let Ok(tree_gone) = self.verify_tree()
        {
            self.tree_gone = tree_gone;
            leader_pid_reserved = self.leader.is_some();
        }
        if self.tree_gone {
            self.discovery_dir = None;
            if let Some(profile) = &self.profile
                && let Err(error) = fs::remove_dir_all(profile)
                && error.kind() != io::ErrorKind::NotFound
            {
                return Cleanup::Unverified;
            }
            return Cleanup::Reaped;
        }

        let now = Instant::now();
        match self.term_at {
            None => {
                self.term_at = Some(now);
                // Only use the numeric group ID while the leader's PID has not
                // been reaped. After that it can be recycled.
                let group_signaled = leader_pid_reserved
                    && self.leader.as_ref().is_some_and(|leader| {
                        kill_process_group(Pid::from_child(leader), Signal::TERM).is_ok()
                    });
                if !group_signaled {
                    signal_all(Signal::TERM);
                }
            }
            Some(term_at) if now.duration_since(term_at) >= config.term_grace => {
                let kill_at = *self.kill_at.get_or_insert(now);
                if now.duration_since(kill_at) >= config.kill_timeout {
                    return Cleanup::Unverified;
                }
                // Repeat within the budget to cover forks during a signal sweep.
                signal_all(Signal::KILL);
            }
            Some(_) => {}
        }
        Cleanup::Pending
    }
}

fn signal_namespace(signal: Signal) {
    // On Linux kill(-1, signal) targets permitted processes in our PID namespace
    // and its descendants, excluding PID 1 and the caller. Signal delivery alone
    // never establishes cleanup. Permission failures leave the slot occupied.
    if getpid() == Pid::INIT && !getuid().is_root() && !geteuid().is_root() {
        let _ = kill_process_group(Pid::INIT, signal);
    }
}

fn command(executable: &Path, profile: &Path) -> Command {
    let mut profile_arg = std::ffi::OsString::from("--user-data-dir=");
    profile_arg.push(profile);
    let mut command = Command::new(executable);
    command
        .env_clear()
        .env("HOME", profile)
        .env("TMPDIR", profile)
        .env("XDG_RUNTIME_DIR", profile)
        .current_dir(profile)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg(profile_arg)
        .args([
            "--headless",
            "--no-first-run",
            "--no-default-browser-check",
            "--remote-debugging-address=127.0.0.1",
            "--remote-debugging-port=0",
            "about:blank",
        ]);
    command
}

fn read_endpoint(dir: &File) -> io::Result<Option<CdpEndpoint>> {
    // Open a pinned inode without opening device nodes, following symlinks, or
    // blocking on FIFOs. Reopen only the verified regular inode for reading.
    let fd = match openat(
        dir,
        "DevToolsActivePort",
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != geteuid().as_raw()
        || stat.st_nlink != 1
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    let mut contents = Vec::new();
    file.take(DISCOVERY_LIMIT + 1).read_to_end(&mut contents)?;
    if contents.len() as u64 > DISCOVERY_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    // Chromium can create the file before writing both lines. Keep polling
    // bounded by the startup deadline while a regular file is incomplete.
    Ok(parse_endpoint(&contents))
}

fn parse_endpoint(contents: &[u8]) -> Option<CdpEndpoint> {
    let text = std::str::from_utf8(contents).ok()?;
    let (port, path) = text.strip_suffix('\n').unwrap_or(text).split_once('\n')?;
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = port.parse().ok().filter(|port| *port != 0)?;
    let id = path.strip_prefix("/devtools/browser/")?;
    let browser_id = Uuid::try_parse(id).ok()?;
    if browser_id.hyphenated().to_string() != id {
        return None;
    }
    Some(CdpEndpoint {
        address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        browser_id,
    })
}

#[cfg(test)]
mod tests;
