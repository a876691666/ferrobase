//! CLI flag, help-surface and exit-code parity with the Go PocketBase oracle.
//!
//! These cover the non-JS command-line contract only: version flags, unknown
//! command exit codes/wording, discovery of unimplemented migration actions,
//! and the rule that successful commands stay silent on stderr unless `--dev`
//! is set. Server/data behavior lives in the other CLI integration tests.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-parity-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("RUST_LOG")
        .output()
        .expect("spawn ferrobase")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn dir_string(dir: &Path) -> String {
    dir.to_str().expect("utf-8 temp path").to_owned()
}

#[test]
fn version_flags_match_pocketbase() {
    let dir = temp_dir("version");
    std::fs::create_dir_all(&dir).unwrap();
    let expected = format!("ferrobase version {}\n", env!("CARGO_PKG_VERSION"));

    // Go accepts both `-v` and `--version` and prints version information to
    // stdout, exit 0.
    for flag in ["-v", "--version"] {
        let output = run(&dir, &[flag]);
        assert_eq!(output.status.code(), Some(0), "{flag}: {output:?}");
        assert_eq!(stdout(&output), expected, "{flag}");
        assert_eq!(stderr(&output), "", "{flag}");
    }

    // Go treats `-V` as an unknown (ignored) flag and prints the root help,
    // still exit 0.
    let output = run(&dir, &["-V"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stdout(&output).contains("Usage:"), "{output:?}");
    assert_eq!(stderr(&output), "", "{output:?}");

    // `version` as a positional is an unknown command, not a version alias.
    let output = run(&dir, &["version"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        stderr(&output),
        "unknown command \"version\" for \"ferrobase\"\n"
    );
    assert!(stdout(&output).is_empty());

    // Version handling never boots the app / creates a data directory.
    assert!(!dir.join("pb_data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unknown_command_and_bad_migrate_action_use_go_exit_code_and_wording() {
    let dir = temp_dir("unknown");
    std::fs::create_dir_all(&dir).unwrap();

    let output = run(&dir, &["nope", "extra"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        stderr(&output),
        "unknown command \"nope\" for \"ferrobase\"\n"
    );
    assert!(stdout(&output).is_empty());

    let output = run(&dir, &["migrate", "bogus"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(stderr(&output), "unsupported command: \"bogus\"\n");
    assert!(stdout(&output).is_empty());

    // `collections`/`history-sync` need PocketBase's JS migration generator or
    // its full migration list; Ferrobase reports them as unsupported instead of
    // advertising them in help (see `help_does_not_advertise_unimplemented_...`).
    for action in ["collections", "history-sync"] {
        let output = run(&dir, &["migrate", action]);
        assert_eq!(output.status.code(), Some(1), "{action}: {output:?}");
        assert_eq!(
            stderr(&output),
            format!("unsupported command: \"{action}\"\n")
        );
    }

    assert!(!dir.join("pb_data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_lists_implemented_surface_and_short_version_flag() {
    let dir = temp_dir("help");
    std::fs::create_dir_all(&dir).unwrap();

    let output = run(&dir, &["--help"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let help = stdout(&output);

    // PocketBase's `-v` shorthand must be discoverable.
    assert!(
        help.contains("-v, --version") || help.contains("\n  -v"),
        "missing -v in help:\n{help}"
    );
    assert!(help.contains("--migrationsDir"), "{help}");
    assert!(help.contains("update"), "{help}");
    // Never advertise migration actions Ferrobase does not implement.
    assert!(!help.contains("collections"), "{help}");
    assert!(!help.contains("history-sync"), "{help}");

    let output = run(&dir, &["migrate", "--help"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let migrate_help = stdout(&output);
    for action in ["up", "down", "history", "create"] {
        assert!(
            migrate_help.contains(action),
            "missing {action}:\n{migrate_help}"
        );
    }
    assert!(!migrate_help.contains("collections"), "{migrate_help}");
    assert!(!migrate_help.contains("history-sync"), "{migrate_help}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn successful_commands_are_silent_on_stderr_unless_dev() {
    let dir = temp_dir("quiet");
    std::fs::create_dir_all(&dir).unwrap();
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    let output = run(
        &dir,
        &[
            "superuser",
            "create",
            "quiet@example.com",
            "pass12345",
            "--dir",
            &data_arg,
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("Successfully created new superuser"));
    assert_eq!(
        stderr(&output),
        "",
        "successful non-dev commands must not log to stderr"
    );

    let output = run(&dir, &["migrate", "up", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stderr(&output), "");

    // `--dev` turns verbose logging back on (PocketBase's dev mode).
    let output = run(
        &dir,
        &[
            "superuser",
            "upsert",
            "quiet@example.com",
            "pass12345",
            "--dir",
            &data_arg,
            "--dev",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("INFO") && stderr(&output).contains("bootstrapped"),
        "dev mode should log startup info: {}",
        stderr(&output)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_fails_with_a_clear_message_instead_of_faking_success() {
    let dir = temp_dir("update");
    std::fs::create_dir_all(&dir).unwrap();

    let output = run(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("`update` command is not supported"),
        "stderr: {}",
        stderr(&output)
    );

    // `update --help` is still available (the command is not hidden).
    let output = run(&dir, &["update", "--help"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(stdout(&output).contains("never updates itself"));

    let _ = std::fs::remove_dir_all(&dir);
}
