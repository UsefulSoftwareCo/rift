#[test]
fn shell_cwd_reserves_stdout_for_paths_even_for_help() {
    for command in ["init", "create", "land", "remove"] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_rift"))
            .args(["--shell-cwd", command, "--help"])
            .output()
            .unwrap();
        assert!(result.status.success());
        assert!(result.stdout.is_empty(), "{command}");
        assert!(String::from_utf8_lossy(&result.stderr).contains("Usage:"));
    }
}

#[cfg(unix)]
#[test]
fn failed_create_stops_a_cd_chain() {
    let temp = tempfile::tempdir().unwrap();
    // An unregistered directory, then a usage error.
    for args in ["create task", "create --no-such-flag"] {
        let script = format!(
            r#"cd "$("$RIFT" {args})" && echo moved; W=$("$RIFT" {args}) && echo created; pwd"#
        );
        let result = std::process::Command::new("bash")
            .args(["-c", &script])
            .current_dir(temp.path())
            .env("RIFT", env!("CARGO_BIN_EXE_rift"))
            .env("XDG_DATA_HOME", temp.path())
            .env("HOME", temp.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert!(!stdout.contains("moved"), "{args}: {stdout}");
        assert!(!stdout.contains("created"), "{args}: {stdout}");
    }
}
