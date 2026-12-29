use std::{fs, process::Command};

fn command(dir: &tempfile::TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitten"));
    cmd.current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path());
    cmd
}

#[test]
fn help_and_errors_do_not_echo_credentials() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("kitten.yaml"), "api_key: [private-value]").unwrap();
    for args in [vec!["--help"], vec!["login", "--help"], vec![]] {
        let result = command(&dir)
            .env("KITTENGRID_API_KEY", "private-value")
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(result.status.success(), !args.is_empty());
        for stream in [&result.stdout, &result.stderr] {
            assert!(!String::from_utf8_lossy(stream).contains("private-value"));
        }
    }
}

#[test]
fn discovered_yaml_cannot_silently_redirect_credentials() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("kitten.yml"),
        "api_url: https://untrusted.example",
    )
    .unwrap();
    let output = command(&dir)
        .env("KITTENGRID_API_KEY", "private-value")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("select it explicitly"));
}

#[test]
fn missing_credentials_and_invalid_limits_fail_before_registration() {
    let dir = tempfile::tempdir().unwrap();
    for (args, reason) in [
        (vec!["--no-auth-file"], "kitten login"),
        (vec!["--api-key", "private", "--cpu", "0"], "CPU must be"),
        (
            vec!["--api-key", "private", "--memory", "0"],
            "Memory must be",
        ),
        (vec!["--config", "not-there.yaml"], "Missing configuration"),
        (
            vec!["--api-url", "https://private@example.com"],
            "Invalid api_url",
        ),
    ] {
        let result = command(&dir).args(args).output().unwrap();
        assert!(!result.status.success());
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains(reason), "{error}");
        assert!(!error.contains("private"));
    }
}
