use std::process::{Command, Output};

fn callperch() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_callperch"));
    command.env_clear();
    command
}

fn assert_error(output: Output, code: i32, reason: &str) {
    assert_eq!(output.status.code(), Some(code));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, format!("callperch: {reason}\n").as_bytes());
}

#[test]
fn help_works_without_configuration_and_invalid_commands_hide_arguments() {
    for args in [
        &["--help"][..],
        &["serve", "-h"],
        &["browser-sidecar", "--help"],
    ] {
        let output = callperch().args(args).output().unwrap();
        assert!(output.status.success());
        assert!(output.stdout.starts_with(b"Usage: callperch"));
        assert!(output.stderr.is_empty());
    }

    for (args, reason) in [
        (
            &["synthetic-unknown-command"][..],
            "invalid command; see --help",
        ),
        (
            &["serve", "--help", "synthetic-extra"],
            "invalid command arguments; see --help",
        ),
    ] {
        assert_error(callperch().args(args).output().unwrap(), 2, reason);
    }
}

#[cfg(unix)]
#[test]
fn service_requires_valid_config_socket_and_openai_key_in_both_forms() {
    for args in [&[][..], &["serve"]] {
        let mut command = callperch();
        command.args(args);
        assert_error(
            command.output().unwrap(),
            1,
            "missing required setting CALLPERCH_API_TOKEN",
        );

        command.envs([
            (
                "CALLPERCH_API_TOKEN",
                "synthetic-caller-token-for-fixtures-only",
            ),
            ("CALLPERCH_JOURNAL_KEY", "01".repeat(32).as_str()),
            ("CALLPERCH_DB_PATH", "synthetic-journal.sqlite"),
        ]);
        assert_error(
            command.output().unwrap(),
            1,
            "missing required setting CALLPERCH_BROWSER_SOCKET",
        );
        for bad in [
            "synthetic-relative-path",
            "/synthetic/../socket",
            "/synthetic/socket/",
        ] {
            command.env("CALLPERCH_BROWSER_SOCKET", bad);
            assert_error(
                command.output().unwrap(),
                1,
                "invalid setting CALLPERCH_BROWSER_SOCKET",
            );
        }

        command.env("CALLPERCH_BROWSER_SOCKET", "/synthetic/control/socket");
        assert_error(
            command.output().unwrap(),
            1,
            "missing required setting OPENAI_API_KEY",
        );
        command.env("OPENAI_API_KEY", "synthetic invalid key");
        assert_error(
            command.output().unwrap(),
            1,
            "invalid setting OPENAI_API_KEY",
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn sidecar_reports_browser_validation_errors_without_service_settings() {
    let mut command = callperch();
    command.arg("browser-sidecar");
    assert_error(
        command.output().unwrap(),
        1,
        "missing required setting CALLPERCH_BROWSER_SOCKET",
    );
    command.env("CALLPERCH_BROWSER_SOCKET", "/synthetic/control/socket");
    assert_error(
        command.output().unwrap(),
        1,
        "missing required setting CALLPERCH_CHROMIUM_EXECUTABLE",
    );
    command.envs([
        ("CALLPERCH_CHROMIUM_EXECUTABLE", "/synthetic/chromium"),
        ("CALLPERCH_BROWSER_PROFILE_ROOT", "/synthetic/profiles"),
        ("CALLPERCH_BROWSER_CLEANUP_MS", "60001"),
    ]);
    assert_error(
        command.output().unwrap(),
        1,
        "invalid setting CALLPERCH_BROWSER_CLEANUP_MS",
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn sidecar_role_reports_platform_requirement() {
    assert_error(
        callperch().arg("browser-sidecar").output().unwrap(),
        1,
        "browser-sidecar requires Linux",
    );
}
