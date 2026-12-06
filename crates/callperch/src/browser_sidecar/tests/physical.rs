use std::{fs, os::unix::fs::PermissionsExt, process::Command};

use rustix::process::{Pid, geteuid, getpid};

use crate::browser_process::{ChromiumProcess, Cleanup, ProcessConfig};

use super::*;

struct Physical {
    key: RunKey,
    process: ChromiumProcess,
}

impl Driver for Physical {
    type Guest = FixtureGuest;

    fn start(&mut self) -> Result<(), capture::Terminal> {
        self.process.start(self.key).unwrap();
        Ok(())
    }

    async fn connect(&mut self, _: MeetingLink) -> Result<Self::Guest, capture::Terminal> {
        Ok(FixtureGuest {
            admit: false,
            first_audio: false,
        })
    }

    fn reap(&mut self) -> bool {
        self.process.reap(self.key) == Ok(Cleanup::Reaped)
    }
}

#[test]
fn physical_sidecar_reap_reply_requires_removing_the_profile_and_process() {
    const HELPER: &str = "CALLPERCH_SIDECAR_FIXTURE";
    let namespace_init = getpid() == Pid::INIT && !geteuid().is_root();
    if !namespace_init && std::env::var_os(HELPER).is_none() {
        // ChromiumProcess is the only waiter in this subprocess.
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "browser_sidecar::tests::physical::physical_sidecar_reap_reply_requires_removing_the_profile_and_process"])
            .env(HELPER, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let config = ProcessConfig {
        executable: root.path().join("fixture"),
        profile_root: root.path().to_owned(),
        startup_timeout: Duration::from_secs(2),
        term_grace: Duration::from_millis(50),
        kill_timeout: Duration::from_millis(300),
    };
    fs::write(
        &config.executable,
        "#!/bin/sh\necho $$ > pid\nexec /bin/sleep 20\n",
    )
    .unwrap();
    fs::set_permissions(&config.executable, fs::Permissions::from_mode(0o700)).unwrap();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let path = root.path().join("control");
            let listener = UnixListener::bind(&path).unwrap();
            let (stop, closed) = oneshot::channel();
            let server = tokio::spawn(serve(
                listener,
                limits(),
                async {
                    let _ = closed.await;
                },
                move |key| {
                    let process = if namespace_init {
                        ChromiumProcess::new(key, config.clone())
                    } else {
                        ChromiumProcess::configured(key, config.clone())
                    }
                    .unwrap();
                    Physical { key, process }
                },
            ));
            let run = key(1);
            let mut client = send(&path, launch(run, 1500, 2000)).await;
            for _ in 0..3 {
                read(&mut client).await;
            }
            let profile = fs::read_dir(root.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.is_dir())
                .unwrap();
            let pid = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Ok(value) = fs::read_to_string(profile.join("pid"))
                        && let Ok(pid) = value.trim().parse::<u32>()
                    {
                        break pid;
                    }
                    sleep(POLL).await;
                }
            })
            .await
            .unwrap();
            assert!(Path::new("/proc").join(pid.to_string()).exists());
            assert_eq!(reap(&path, key(2)).await, ReapStatus::Pending);
            assert!(profile.exists());
            drop(client);
            // Wait for disconnect cleanup before asking for the status.
            tokio::time::timeout(Duration::from_secs(1), async {
                while profile.exists() {
                    sleep(POLL).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(reap(&path, run).await, ReapStatus::Reaped);
            assert!(!Path::new("/proc").join(pid.to_string()).exists());
            stop.send(()).unwrap();
            server.await.unwrap().unwrap();
        });
}
