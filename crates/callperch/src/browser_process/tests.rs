use std::{os::unix::fs::symlink, process, thread::sleep};

use capture_core::RunId;
use rustix::process::{kill_process, set_child_subreaper};

use super::*;
use crate::journal::CaptureId;

const CDP: &str = "45678\n/devtools/browser/01234567-89ab-cdef-0123-456789abcdef";
const HELPER: &str = "CALLPERCH_PROCESS_FIXTURE";

fn key(run: u64) -> RunKey {
    RunKey {
        capture: CaptureId([4; 16]),
        run: RunId(run),
    }
}

fn config(root: &Path) -> ProcessConfig {
    ProcessConfig {
        executable: root.join("fixture"),
        profile_root: root.to_owned(),
        startup_timeout: Duration::from_secs(3),
        term_grace: Duration::from_millis(50),
        kill_timeout: Duration::from_millis(100),
    }
}

#[test]
fn discovery_uses_only_a_bounded_private_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let handle = File::open(dir.path()).unwrap();
    let port_file = dir.path().join("DevToolsActivePort");
    assert_eq!(read_endpoint(&handle).unwrap(), None);

    let outside = dir.path().join("other");
    fs::write(&outside, CDP).unwrap();
    symlink(&outside, &port_file).unwrap();
    assert!(read_endpoint(&handle).is_err());
    fs::remove_file(&port_file).unwrap();
    fs::hard_link(&outside, &port_file).unwrap();
    assert!(read_endpoint(&handle).is_err());
    fs::remove_file(&port_file).unwrap();

    rustix::fs::mkfifoat(&handle, "DevToolsActivePort", Mode::RUSR).unwrap();
    assert!(read_endpoint(&handle).is_err());
    fs::remove_file(&port_file).unwrap();

    fs::write(&port_file, vec![b'1'; DISCOVERY_LIMIT as usize + 1]).unwrap();
    assert!(read_endpoint(&handle).is_err());
    fs::write(&port_file, "45678\n/devtools/browser/").unwrap();
    assert_eq!(read_endpoint(&handle).unwrap(), None);
    fs::write(&port_file, CDP).unwrap();
    assert_eq!(
        read_endpoint(&handle).unwrap().unwrap().address,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 45678)
    );
    for malformed in [
        "0\n/devtools/browser/01234567-89ab-cdef-0123-456789abcdef",
        "45678\nws://example.invalid/devtools/browser/01234567-89ab-cdef-0123-456789abcdef",
        "45678\n/devtools/browser/01234567-89ab-cdef-0123-456789abcdef\nextra",
    ] {
        assert_eq!(parse_endpoint(malformed.as_bytes()), None);
    }
}

#[test]
fn production_requires_non_root_namespace_init() {
    let result = ChromiumProcess::new(key(1), config(Path::new("/tmp")));
    if getuid().is_root() || geteuid().is_root() {
        assert!(matches!(result, Err(ProcessError::Root)));
    } else if getpid() == Pid::INIT {
        assert!(result.is_ok());
    } else {
        assert!(matches!(result, Err(ProcessError::RequiresNamespaceInit)));
    }
}

#[test]
fn synthetic_process_lifecycle() {
    let namespace_init = getpid() == Pid::INIT && !getuid().is_root() && !geteuid().is_root();
    if !namespace_init && std::env::var_os(HELPER).is_none() {
        // Use an exclusive subprocess for wait(-1) so the test cannot steal
        // children from the harness. Only the PID 1 path uses broadcast signals.
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "browser_process::tests::synthetic_process_lifecycle",
                "--nocapture",
            ])
            .env(HELPER, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    if !namespace_init {
        set_child_subreaper(Some(Pid::INIT)).unwrap();
    }

    let root = tempfile::tempdir().unwrap();
    let open_slot = |run| {
        if namespace_init {
            ChromiumProcess::new(key(run), config(root.path())).unwrap()
        } else {
            ChromiumProcess::configured(key(run), config(root.path())).unwrap()
        }
    };
    let mut slot = open_slot(1);
    assert_eq!(slot.reap(key(2)), Err(ProcessError::WrongRun));
    assert_eq!(
        slot.start(RunKey {
            capture: CaptureId([5; 16]),
            ..key(1)
        }),
        Err(ProcessError::WrongRun),
    );
    assert_eq!(slot.reap(key(1)), Ok(Cleanup::Reaped));
    assert_eq!(slot.start(key(1)), Err(ProcessError::InvalidState));

    let mut slot = open_slot(2);
    assert_eq!(slot.start(key(2)), Err(ProcessError::Spawn));
    assert_eq!(slot.reap(key(2)), Ok(Cleanup::Reaped));
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);

    let executable = config(root.path()).executable;
    fs::write(
        &executable,
        format!(
            r#"#!/bin/sh
set -eu
[ "$#" -eq 7 ]
[ "$1" = "--user-data-dir=$HOME" ]
[ "$2 $3 $4 $5 $6 $7" = "--headless --no-first-run --no-default-browser-check --remote-debugging-address=127.0.0.1 --remote-debugging-port=0 about:blank" ]
[ "$PWD" = "$HOME" ]
[ "$TMPDIR" = "$HOME" ]
[ "$XDG_RUNTIME_DIR" = "$HOME" ]
[ -z "${{CALLPERCH_PROCESS_FIXTURE+x}}" ]
# Escape the launch group and ignore TERM. The parent exits independently.
/usr/bin/setsid /bin/sh -c 'trap "" TERM; echo $$ > descendant; exec /bin/sleep 20' &
while [ ! -s descendant ]; do /bin/sleep 0.01; done
printf '%s\n' '{CDP}' > DevToolsActivePort
while [ ! -f exit ]; do /bin/sleep 0.01; done
"#,
        ),
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();

    let mut slot = open_slot(3);
    slot.start(key(3)).unwrap();
    assert_eq!(slot.start(key(3)), Err(ProcessError::InvalidState));
    assert_eq!(slot.poll_startup(key(2)), Err(ProcessError::WrongRun));
    eventually(|| slot.poll_startup(key(3)).unwrap() != Startup::Starting);
    let Slot::Occupied(run) = &slot.state else {
        panic!("run missing");
    };
    let profile = run.profile.clone().unwrap();
    assert_eq!(
        fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let pid = fs::read_to_string(profile.join("descendant")).unwrap();
    let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
    fs::write(profile.join("exit"), []).unwrap();
    eventually(|| slot.poll_startup(key(3)) == Err(ProcessError::LeaderExited));

    if !namespace_init {
        // Simulate denied signaling and prove that leader exit and expiration
        // neither release the slot nor discard the profile.
        let Slot::Occupied(run) = &mut slot.state else {
            panic!("run missing");
        };
        let mut observed = Vec::new();
        eventually(|| {
            run.cleanup(&slot.config, |signal| observed.push(signal)) == Cleanup::Unverified
        });
        assert_eq!(observed.first(), Some(&Signal::TERM));
        assert!(observed.contains(&Signal::KILL));
        assert!(profile.exists());
        assert_eq!(slot.start(key(3)), Err(ProcessError::InvalidState));

        kill_process(pid, Signal::KILL).unwrap();
    }
    eventually(|| slot.reap(key(3)).unwrap() == Cleanup::Reaped);
    assert!(!profile.exists());
    assert_eq!(slot.reap(key(3)), Ok(Cleanup::Reaped));
    assert_eq!(slot.start(key(3)), Err(ProcessError::InvalidState));

    fs::write(root.path().join("DevToolsActivePort"), CDP).unwrap();
    fs::write(&executable, "#!/bin/sh\nexec /bin/sleep 20\n").unwrap();
    let mut slot = open_slot(4);
    slot.config.startup_timeout = Duration::from_millis(20);
    slot.start(key(4)).unwrap();
    eventually(|| slot.poll_startup(key(4)) == Err(ProcessError::StartupTimeout));
    eventually(|| slot.reap(key(4)).unwrap() == Cleanup::Reaped);
}

fn eventually(mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "fixture timed out in {}",
            process::id()
        );
        sleep(Duration::from_millis(5));
    }
}
