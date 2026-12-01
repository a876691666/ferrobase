//! Cross-process `.notify/` reload through the real binary.
//!
//! A running `serve` process must pick up settings saved by a second
//! `ferrobase` process without a restart. The second process here is
//! `ferrobase superuser ips`, which goes through the normal bootstrap and
//! `App::save_settings` path (and therefore writes the same `.notify` marker
//! PocketBase does), while the first process serves `/api/settings` from its
//! in-memory snapshot.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");
const EMAIL: &str = "notify@example.com";
const PASSWORD: &str = "secret123";

fn temp_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ferrobase-cli-notify-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn dir_string(dir: &Path) -> String {
    dir.to_str().expect("utf-8 temp path").to_owned()
}

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn ferrobase")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

fn http_request(port: u16, raw: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(raw.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn response_json(response: &str) -> Value {
    let (_, body) = response
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("no HTTP body in {response}"));
    serde_json::from_str(body).unwrap_or_else(|error| panic!("invalid JSON body {body:?}: {error}"))
}

fn wait_for_health(port: u16, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().ok().flatten() {
            panic!("server exited early: {status}");
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            let response = http_request(
                port,
                "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            );
            if response.starts_with("HTTP/1.1 200") {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("server did not become healthy");
}

fn login(port: u16) -> String {
    let body = json!({"identity": EMAIL, "password": PASSWORD}).to_string();
    let response = http_request(
        port,
        &format!(
            "POST /api/collections/_superusers/auth-with-password HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{}",
            body.len(),
            body
        ),
    );
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "login failed: {response}"
    );
    response_json(&response)["token"]
        .as_str()
        .expect("auth token")
        .to_owned()
}

fn get_settings(port: u16, token: &str) -> (String, Value) {
    let response = http_request(
        port,
        &format!(
            "GET /api/settings HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {token}\r\n\
             Connection: close\r\n\r\n"
        ),
    );
    let status = response.split("\r\n").next().unwrap_or_default().to_owned();
    let body = if response.contains("\r\n\r\n") {
        response_json(&response)
    } else {
        Value::Null
    };
    (status, body)
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn running_server_reloads_settings_saved_by_another_process() {
    let root = temp_dir("settings");
    let data = root.join("pb_data");
    let data_arg = dir_string(&data);

    // A real superuser (instead of the installer placeholder) so the test can
    // log in and call the authenticated settings endpoint.
    let created = run(&["superuser", "create", EMAIL, PASSWORD, "--dir", &data_arg]);
    assert!(created.status.success(), "stderr: {}", stderr(&created));

    let port = free_port();
    let mut server = Command::new(BIN)
        .args([
            "serve",
            "--http",
            &format!("127.0.0.1:{port}"),
            "--dir",
            &data_arg,
        ])
        .current_dir(std::env::temp_dir())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    wait_for_health(port, &mut server);

    let token = login(port);
    let (status, initial) = get_settings(port, &token);
    assert!(
        status.starts_with("HTTP/1.1 200"),
        "settings response: {initial}"
    );
    assert_ne!(
        initial["superuserIPs"],
        json!(["127.0.0.1"]),
        "the setting must change during the test"
    );

    // Second process: bootstraps the same data dir, saves settings and writes
    // the `.notify` marker that the running server watches for.
    let output = run(&["superuser", "ips", "127.0.0.1", "--dir", &data_arg]);
    assert!(output.status.success(), "stderr: {}", stderr(&output));

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        let (status, settings) = get_settings(port, &token);
        assert!(
            status.starts_with("HTTP/1.1 200"),
            "settings response: {settings}"
        );
        if settings["superuserIPs"] == json!(["127.0.0.1"]) {
            last = settings;
            break;
        }
        last = settings;
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        last["superuserIPs"],
        json!(["127.0.0.1"]),
        "the running server did not reload settings within the bounded interval"
    );

    stop(server);
    let _ = std::fs::remove_dir_all(&root);
}
