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
