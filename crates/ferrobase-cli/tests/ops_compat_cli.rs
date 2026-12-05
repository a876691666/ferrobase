//! End-to-end ops/CLI compatibility tests.
//!
//! These cover the path anchors and failure modes that matter for a binary
//! swap: where `pb_data`/`pb_public` come from when the flags are omitted, what
//! happens on a read-only executable directory, and the deliberately loud
//! rejection of PocketBase JavaScript migrations.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-ops-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "ferrobase.exe"
    } else {
        "ferrobase"
    }
}

/// Copies the built CLI into `dir` and returns the copied path.
fn copy_binary(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).expect("create exe dir");
    let target = dir.join(binary_name());
    std::fs::copy(BIN, &target).expect("copy ferrobase binary");
    target
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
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
fn default_data_dir_is_next_to_the_executable() {
    let dir = temp_dir("default-dir");
    let exe_dir = dir.join("exe");
    let cwd = dir.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let exe = copy_binary(&exe_dir);

    let output = Command::new(&exe)
        .args(["superuser", "create", "a@x.com", "pass12345"])
        .current_dir(&cwd)
        .output()
        .expect("spawn copied ferrobase");
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    assert!(
        exe_dir.join("pb_data/data.db").exists(),
        "default data dir must be next to the executable"
    );
    assert!(
        !cwd.join("pb_data").exists(),
        "default data dir must not follow the working directory"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn default_data_dir_follows_the_symlink_directory_like_go() {
    let dir = temp_dir("symlink-dir");
    let real_dir = dir.join("real");
    let link_dir = dir.join("link");
    let cwd = dir.join("cwd");
    std::fs::create_dir_all(&link_dir).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    let real_exe = copy_binary(&real_dir);
    let link = link_dir.join(binary_name());
    std::os::unix::fs::symlink(&real_exe, &link).unwrap();

    let output = Command::new(&link)
        .args(["superuser", "create", "a@x.com", "pass12345"])
        .current_dir(&cwd)
        .output()
        .expect("spawn symlinked ferrobase");
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    // Go uses `filepath.Dir(os.Args[0])` without resolving symlinks.
    assert!(
        link_dir.join("pb_data/data.db").exists(),
        "the symlink's directory is the PocketBase anchor"
    );
    assert!(!real_dir.join("pb_data").exists());
    assert!(!cwd.join("pb_data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explicit_dir_wins_over_the_executable_default() {
    let dir = temp_dir("explicit-dir");
    let exe_dir = dir.join("exe");
    let cwd = dir.join("cwd");
    let data = dir.join("custom-data");
    std::fs::create_dir_all(&cwd).unwrap();
    let exe = copy_binary(&exe_dir);

    let output = Command::new(&exe)
        .args([
            "superuser",
            "create",
            "a@x.com",
            "pass12345",
            "--dir",
            &dir_string(&data),
        ])
        .current_dir(&cwd)
        .output()
        .expect("spawn copied ferrobase");
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    assert!(data.join("data.db").exists());
    assert!(!exe_dir.join("pb_data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_public_dir_is_the_executable_sibling() {
    let dir = temp_dir("public-dir");
    let exe_dir = dir.join("exe");
    let cwd = dir.join("cwd");
    let data = dir.join("data");
    std::fs::create_dir_all(&cwd).unwrap();
    let exe = copy_binary(&exe_dir);
    std::fs::create_dir_all(exe_dir.join("pb_public")).unwrap();
    std::fs::write(
        exe_dir.join("pb_public/index.html"),
        "<h1>exe-adjacent</h1>",
    )
    .unwrap();

    // Keep the data directory away from the executable so the only way to
    // serve this file is PocketBase's argv[0]-sibling default. Port allocation
    // is racy across parallel test binaries, so retry on a fresh port.
    let mut response = String::new();
    for attempt in 0..5 {
        let port = free_port();
        let mut child = Command::new(&exe)
            .args([
                "serve",
                "--http",
                &format!("127.0.0.1:{port}"),
                "--dir",
                &dir_string(&data),
            ])
            .current_dir(&cwd)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn server");

        response = wait_for_http(port, "/", &mut child).unwrap_or_default();
        stop(child);
        if response.contains("exe-adjacent") {
            break;
        }
        assert!(
            attempt < 4,
            "expected exe-adjacent pb_public, got: {response}"
        );
    }
    assert!(
        response.contains("exe-adjacent"),
        "expected exe-adjacent pb_public, got: {response}"
    );
    assert!(!cwd.join("pb_data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrations_dir_without_js_files_is_accepted() {
    let dir = temp_dir("migrations-accepted");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);

    let empty = dir.join("empty-migrations");
    std::fs::create_dir_all(&empty).unwrap();
    let rust_only = dir.join("rust-migrations");
    std::fs::create_dir_all(&rust_only).unwrap();
    std::fs::write(
        rust_only.join("1700000000_add_widgets.rs"),
        "// inert stub\n",
    )
    .unwrap();
    let missing = dir.join("does-not-exist");

    for (index, migrations) in [&empty, &rust_only, &missing].into_iter().enumerate() {
        let migrations_arg = dir_string(migrations);
        let email = format!("user{index}@example.com");
        let output = run(
            &dir,
            &[
                "superuser",
                "create",
                &email,
                "pass12345",
                "--dir",
                &data_arg,
                "--migrationsDir",
                &migrations_arg,
            ],
        );
        assert!(output.status.success(), "stderr: {}", stderr(&output));
        // Non-dev successful commands are silent on stderr, like PocketBase.
        assert_eq!(stderr(&output), "", "stderr: {}", stderr(&output));

        let output = run(
            &dir,
            &[
                "migrate",
                "up",
                "--dir",
                &data_arg,
                "--migrationsDir",
                &migrations_arg,
            ],
        );
        assert!(output.status.success(), "stderr: {}", stderr(&output));
    }

    // `serve` must boot too: the explicit directory is empty, so there is no
    // JavaScript schema change to skip.
    let empty_arg = dir_string(&empty);
    for attempt in 0..5 {
        let port = free_port();
        let mut child = Command::new(BIN)
            .args([
                "serve",
                "--http",
                &format!("127.0.0.1:{port}"),
                "--dir",
                &data_arg,
                "--migrationsDir",
                &empty_arg,
            ])
            .current_dir(&dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn server");
        let response = wait_for_http(port, "/api/health", &mut child).unwrap_or_default();
        stop(child);
        if response.contains("200 OK") {
            break;
        }
        assert!(attempt < 4, "serve did not start, got: {response}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrations_dir_with_js_files_fails_clearly() {
    let dir = temp_dir("migrations-flag");
    let data = dir.join("pb_data");
    let data_arg = dir_string(&data);
    let js_dir = dir.join("js-migrations");
    std::fs::create_dir_all(&js_dir).unwrap();
    std::fs::write(js_dir.join("1700000000_create_widgets.js"), "// js\n").unwrap();
    std::fs::write(js_dir.join("1700000001_types.ts"), "// types\n").unwrap();
    let js_dir_arg = dir_string(&js_dir);

    for args in [
        vec!["serve", "--dir", &data_arg],
        vec![
            "superuser",
            "create",
            "a@x.com",
            "pass12345",
            "--dir",
            &data_arg,
        ],
        vec!["superuser", "ips", "127.0.0.1", "--dir", &data_arg],
        vec!["migrate", "up", "--dir", &data_arg],
        vec!["migrate", "history", "--dir", &data_arg],
        vec!["migrate", "down", "--dir", &data_arg],
    ] {
        let mut command = vec![args[0]];
        command.extend_from_slice(&args[1..]);
        command.extend_from_slice(&["--migrationsDir", &js_dir_arg]);
        let output = run(&dir, &command);
        assert_eq!(
            output.status.code(),
            Some(1),
            "`{command:?}` must fail instead of silently skipping JS migrations"
        );
        let message = stderr(&output);
        assert!(
            message.contains("--migrationsDir=")
                && message.contains("no JavaScript migration loader"),
            "`{command:?}` stderr: {message}"
        );
        assert!(
            message.contains("1700000000_create_widgets.js")
                && message.contains("1700000001_types.ts"),
            "`{command:?}` should list the offending files: {message}"
        );
    }

    // `migrate create` is the one command where the flag is meaningful: it
    // writes a Rust stub, never JS, and does not need a JS loader.
    let output = run(
        &dir,
        &[
            "migrate",
            "create",
            "add_widgets",
            "--migrationsDir",
            &js_dir_arg,
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert!(
        std::fs::read_dir(&js_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .ends_with("_add_widgets.rs")),
        "migrate create writes a Rust stub next to the JS files"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_js_migrations_are_rejected_not_silently_skipped() {
    let dir = temp_dir("default-js-migrations");
    let data = dir.join("pb_data");
    let migrations = dir.join("pb_migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    std::fs::write(
        migrations.join("1700000000_create_widgets.js"),
        "migrate((app) => {}, (app) => {})",
    )
    .unwrap();
    std::fs::write(migrations.join("1700000001_types.ts"), "// types\n").unwrap();
    let data_arg = dir_string(&data);

    // serve, superuser and migrate up would all apply these in Go.
    for args in [
        vec!["serve", "--dir", &data_arg],
        vec![
            "superuser",
            "create",
            "a@x.com",
            "pass12345",
            "--dir",
            &data_arg,
        ],
        vec!["superuser", "otp", "a@x.com", "--dir", &data_arg],
        vec!["migrate", "up", "--dir", &data_arg],
        vec!["migrate", "history", "--dir", &data_arg],
    ] {
        let output = run(&dir, &args);
        assert!(!output.status.success(), "`{args:?}` must fail");
        let message = stderr(&output);
        assert!(
            message.contains("user JavaScript migrations found"),
            "`{args:?}` stderr: {message}"
        );
        assert!(
            message.contains("1700000000_create_widgets.js")
                && message.contains("1700000001_types.ts"),
            "`{args:?}` should list the offending files: {message}"
        );
    }

    // Non-JS files, directories and explicit opt-ins are not false positives.
    std::fs::remove_file(migrations.join("1700000000_create_widgets.js")).unwrap();
    std::fs::remove_file(migrations.join("1700000001_types.ts")).unwrap();
    std::fs::write(migrations.join("README.md"), "notes\n").unwrap();
    std::fs::write(migrations.join("1700000002_add_widgets.rs"), "// inert\n").unwrap();
    std::fs::create_dir_all(migrations.join("nested")).unwrap();
    std::fs::write(migrations.join("nested/skip.js"), "// never loaded by Go\n").unwrap();

    let output = run(&dir, &["migrate", "up", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    assert_eq!(stdout(&output), "No new migrations to apply.\n");

    let output = run(
        &dir,
        &[
            "superuser",
            "create",
            "a@x.com",
            "pass12345",
            "--dir",
            &data_arg,
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrate_create_defaults_to_the_data_dir_parent_like_go() {
    let dir = temp_dir("create-default-dir");
    let cwd = dir.join("cwd");
    let data = dir.join("pb_data");
    std::fs::create_dir_all(&cwd).unwrap();

    let output = run(
        &cwd,
        &[
            "migrate",
            "create",
            "add_widgets",
            "--dir",
            &dir_string(&data),
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let migrations = dir.join("pb_migrations");
    assert!(
        migrations.exists(),
        "default migrations dir must be <dataDir>/../pb_migrations"
    );
    assert!(!cwd.join("pb_migrations").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bare_invocation_prints_help_and_does_not_start_a_server() {
    let dir = temp_dir("bare-help");
    std::fs::create_dir_all(&dir).unwrap();

    let output = run(&dir, &[]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Usage:"), "stdout: {text}");
    assert!(text.contains("serve"), "stdout: {text}");
    assert!(text.contains("superuser"), "stdout: {text}");
    assert!(!dir.join("pb_data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn superuser_without_action_prints_help_with_exit_zero() {
    let dir = temp_dir("superuser-help");
    std::fs::create_dir_all(&dir).unwrap();

    let output = run(&dir, &["superuser"]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Manage superusers"), "stdout: {text}");
    assert!(text.contains("create"), "stdout: {text}");
    assert!(!dir.join("pb_data").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn update_command_fails_clearly_instead_of_faking_success() {
    let dir = temp_dir("update");
    std::fs::create_dir_all(&dir).unwrap();

    let output = run(&dir, &["update"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("`update` command is not supported"),
        "stderr: {}",
        stderr(&output)
    );
    assert!(stdout(&output).is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

/// Returns an ephemeral loopback port (best effort; tests bind immediately).
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

/// Waits for the server and performs one raw HTTP/1.1 GET.
fn wait_for_http(port: u16, path: &str, child: &mut Child) -> Option<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().ok().flatten() {
            panic!("server exited early: {status}");
        }
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            // Same reason as `bootstrap_cli`: a freshly bound server may reset
            // the first connection while it finishes starting, and a probe must
            // retry rather than panic.
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
            let mut response = String::new();
            let served = stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .and_then(|()| stream.write_all(request.as_bytes()))
                .and_then(|()| stream.read_to_string(&mut response))
                .is_ok();
            if served && !response.is_empty() {
                return Some(response);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}
