//! End-to-end TLS tests for `ferrobase serve`.
//!
//! These drive the real binary over a real TCP/TLS socket:
//!
//! * the self-signed path for `--https 127.0.0.1:PORT` (handshake, API request,
//!   certificate reuse across restarts, private key permissions, HTTP->HTTPS
//!   redirect with Go's `autocert` `:443` Location quirk);
//! * the ACME path for a DNS domain (`serve acme.test`) against a local mock
//!   CA that speaks just enough of RFC 8555 for `rustls-acme` to complete an
//!   HTTP-01 order and serve the issued certificate. No public Let's Encrypt
//!   endpoint is contacted.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const BIN: &str = env!("CARGO_BIN_EXE_ferrobase");
const AUTOCERT_CACHE_DIR: &str = ".autocert_cache";

fn temp_dir(name: &str) -> PathBuf {
    // Nest under a per-run base directory: several tests pass the returned
    // directory itself as `--dir`, so PocketBase's default migrations
    // directory is its parent. Keeping that parent private prevents an
    // unrelated `/tmp/pb_migrations` from affecting these tests.
    let base = std::env::temp_dir().join(format!("ferrobase-cli-tls-{}", std::process::id()));
    let dir = base.join(format!(
        "{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

fn spawn_server(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Child {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("server.log"))
        .expect("open server log");
    let mut command = Command::new(BIN);
    command
        .args(args)
        .current_dir(dir)
        .env_remove("FERROBASE_ACME_DIRECTORY")
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    for (key, value) in envs {
        command.env(key, value);
    }
    command.spawn().expect("spawn ferrobase")
}

fn fetch(url: &str) -> String {
    let (host, port, path) = split_url(url);
    let mut stream = TcpStream::connect((host, port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn split_url(url: &str) -> (&str, u16, &str) {
    let rest = url.strip_prefix("http://").expect("http url");
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = authority.split_once(':').expect("host:port");
    (host, port.parse().unwrap(), path)
}

/// Sends one GET over TLS and returns the full response (status line + body).
fn tls_get(
    port: u16,
    server_name: ServerName<'static>,
    roots: &RootCertStore,
    host_header: &str,
    path: &str,
) -> std::io::Result<String> {
    let config = ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let connection = ClientConnection::new(Arc::new(config), server_name)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    let tcp = TcpStream::connect(("127.0.0.1", port))?;
    tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut stream = StreamOwned::new(connection, tcp);
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

fn certs_from_pem(path: &Path) -> Vec<rustls::pki_types::CertificateDer<'static>> {
    rustls_pemfile::certs(&mut BufReader::new(File::open(path).unwrap()))
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn root_store_from_pem(path: &Path) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    for cert in certs_from_pem(path) {
        roots.add(cert).unwrap();
    }
    roots
}

fn wait_until<F, T>(timeout: Duration, mut predicate: F) -> T
where
    F: FnMut() -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(value) = predicate() {
            return value;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("condition not met within {timeout:?}");
}

fn wait_for_file(dir: &Path, extension: &str) -> PathBuf {
    wait_until(Duration::from_secs(20), || {
        std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let path = entry.path();
            (path.extension().and_then(|ext| ext.to_str()) == Some(extension)).then_some(path)
        })
    })
}

fn assert_running(child: &mut Child) {
    if let Some(status) = child.try_wait().expect("try_wait") {
        panic!("server exited early: {status}");
    }
}

fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn stop_gracefully(mut child: Child) -> std::process::ExitStatus {
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(status.success());
    child.wait().expect("wait for shutdown")
}

#[test]
fn self_signed_https_serves_reuses_cert_and_redirects_http() {
    let dir = temp_dir("self-signed");
    let data = dir.join("pb_data");
    std::fs::create_dir_all(&dir).unwrap();
    let https_port = free_port();
    let mut http_port = free_port();
    while http_port == https_port {
        http_port = free_port();
    }
    let dir_arg = data.to_str().unwrap().to_owned();
    let https_arg = format!("127.0.0.1:{https_port}");
    let http_arg = format!("127.0.0.1:{http_port}");

    let mut child = spawn_server(
        &dir,
        &[
            "serve", "--https", &https_arg, "--http", &http_arg, "--dir", &dir_arg,
        ],
        &[],
    );

    // The certificate appears in PocketBase's `.autocert_cache` directory.
    let cache_dir = data.join(".autocert_cache");
    wait_until(Duration::from_secs(20), || cache_dir.is_dir().then_some(()));
    let cert_path = wait_for_file(&cache_dir, "crt");
    let key_path = wait_for_file(&cache_dir, "key");

    // TLS handshake + API request, verified against the generated certificate.
    let roots = root_store_from_pem(&cert_path);
    let response = wait_until(Duration::from_secs(20), || {
        assert_running(&mut child);
        tls_get(
            https_port,
            ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into()),
            &roots,
            &format!("127.0.0.1:{https_port}"),
            "/api/health",
        )
        .ok()
        .filter(|response| response.contains("200"))
    });
    assert!(
        response.contains("\"API is healthy.\""),
        "unexpected health response: {response}"
    );

    // `localhost` is part of the local certificate SAN set.
    let response = tls_get(
        https_port,
        ServerName::try_from("localhost").unwrap(),
        &roots,
        "localhost",
        "/api/health",
    )
    .expect("localhost handshake");
    assert!(response.contains("\"API is healthy.\""));

    // Plain HTTP redirects to HTTPS with Go autocert's forced :443 port.
    let redirect = fetch(&format!("http://127.0.0.1:{http_port}/api/health?x=1"));
    assert!(
        redirect.starts_with("HTTP/1.1 302"),
        "expected redirect, got: {redirect}"
    );
    assert!(
        redirect.contains("location: https://127.0.0.1:443/api/health?x=1"),
        "unexpected Location: {redirect}"
    );

    // ... while a Host header without a port keeps it port-less, like Go.
    let mut stream = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    write!(
        stream,
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut redirect = String::new();
    stream.read_to_string(&mut redirect).unwrap();
    assert!(
        redirect.contains("location: https://127.0.0.1/api/health"),
        "unexpected port-less Location: {redirect}"
    );

    // ACME challenge lookups never get redirected (unknown token -> 404).
    // An ACME validator on :80 sends the bare host, like Go's autocert.
    let mut stream = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    write!(
        stream,
        "GET /.well-known/acme-challenge/unknown-token HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut challenge = String::new();
    stream.read_to_string(&mut challenge).unwrap();
    assert!(
        challenge.starts_with("HTTP/1.1 404"),
        "unexpected challenge response: {challenge}"
    );
    // Non-GET/HEAD requests are rejected with "Use HTTPS" like autocert.
    let mut stream = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    write!(
        stream,
        "POST /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 400") && response.contains("Use HTTPS"),
        "unexpected non-GET response: {response}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777,
            0o600,
            "self-signed private key must not be world readable"
        );
        assert_eq!(
            std::fs::metadata(&cache_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    let cert_before = std::fs::read(&cert_path).unwrap();
    let key_before = std::fs::read(&key_path).unwrap();

    #[cfg(unix)]
    let status = stop_gracefully(child);
    #[cfg(not(unix))]
    let status = {
        stop(child);
        std::process::Command::new("true").status().unwrap()
    };
    assert!(status.success(), "SIGTERM must exit 0, got {status}");

    // Restart on the same data dir: the same certificate/key must be reused.
    let mut child = spawn_server(
        &dir,
        &[
            "serve", "--https", &https_arg, "--http", &http_arg, "--dir", &dir_arg,
        ],
        &[],
    );
    let reused = wait_until(Duration::from_secs(20), || {
        assert_running(&mut child);
        tls_get(
            https_port,
            ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into()),
            &root_store_from_pem(&cert_path),
            &format!("127.0.0.1:{https_port}"),
            "/api/health",
        )
        .ok()
    });
    assert!(reused.contains("\"API is healthy.\""));
    assert_eq!(std::fs::read(&cert_path).unwrap(), cert_before);
    assert_eq!(std::fs::read(&key_path).unwrap(), key_before);

    stop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn https_with_empty_flag_keeps_plain_http() {
    let dir = temp_dir("plain");
    std::fs::create_dir_all(&dir).unwrap();
    let port = free_port();
    let dir_arg = dir.to_str().unwrap().to_owned();
    let http_arg = format!("127.0.0.1:{port}");

    let mut child = spawn_server(
        &dir,
        &[
            "serve", "--https", "", "--http", &http_arg, "--dir", &dir_arg,
        ],
        &[],
    );

    let response = wait_until(Duration::from_secs(20), || {
        assert_running(&mut child);
        TcpStream::connect(("127.0.0.1", port))
            .ok()
            .and_then(|mut stream| {
                stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
                write!(
                    stream,
                    "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                )
                .ok()?;
                let mut response = String::new();
                stream.read_to_string(&mut response).ok()?;
                Some(response)
            })
    });
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "--https \"\" must stay plain HTTP: {response}"
    );
    assert!(!dir.join("pb_data/.autocert_cache").exists());

    stop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn busy_https_port_exits_nonzero_like_go() {
    let dir = temp_dir("https-busy");
    std::fs::create_dir_all(&dir).unwrap();
    let https_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let https_port = https_listener.local_addr().unwrap().port();
    let http_port = free_port();
    let dir_arg = dir.to_str().unwrap().to_owned();
    let https_arg = format!("127.0.0.1:{https_port}");
    let http_arg = format!("127.0.0.1:{http_port}");

    let mut child = spawn_server(
        &dir,
        &[
            "serve", "--https", &https_arg, "--http", &http_arg, "--dir", &dir_arg,
        ],
        &[],
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "server did not fail on a busy HTTPS port"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        !status.success(),
        "PocketBase exits non-zero when the HTTPS listener cannot bind"
    );
    drop(https_listener);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn busy_http_redirect_port_does_not_stop_https() {
    let dir = temp_dir("http-busy");
    std::fs::create_dir_all(&dir).unwrap();
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let https_port = free_port();
    let dir_arg = dir.to_str().unwrap().to_owned();
    let https_arg = format!("127.0.0.1:{https_port}");
    let http_arg = format!("127.0.0.1:{http_port}");

    let mut child = spawn_server(
        &dir,
        &[
            "serve", "--https", &https_arg, "--http", &http_arg, "--dir", &dir_arg,
        ],
        &[],
    );

    let cache_dir = dir.join(AUTOCERT_CACHE_DIR);
    wait_until(Duration::from_secs(20), || cache_dir.is_dir().then_some(()));
    let cert_path = wait_for_file(&cache_dir, "crt");
    let roots = root_store_from_pem(&cert_path);
    let response = wait_until(Duration::from_secs(20), || {
        assert_running(&mut child);
        tls_get(
            https_port,
            ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into()),
            &roots,
            &format!("127.0.0.1:{https_port}"),
            "/api/health",
        )
        .ok()
    });
    assert!(
        response.contains("\"API is healthy.\""),
        "HTTPS must keep serving when the redirect port is busy: {response}"
    );

    drop(http_listener);
    stop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Minimal local ACME CA (RFC 8555 subset used by rustls-acme HTTP-01 orders)
// ---------------------------------------------------------------------------

struct MockAcme {
    directory_url: String,
    /// PEM of the mock root CA; the test trusts this certificate.
    ca_pem: String,
}

struct MockState {
    domains: Vec<String>,
    base: String,
    ca_pem: String,
    ca_key_pem: String,
    validated: Mutex<HashSet<String>>,
    finalized: AtomicBool,
    issued_cert: Mutex<Option<String>>,
}

fn make_mock_ca() -> (String, String) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose};

    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Ferrobase Mock ACME CA");
    params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(90);
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = params.self_signed(&key).unwrap();
    (cert.pem(), key.serialize_pem())
}

fn start_mock_acme(domains: Vec<String>) -> MockAcme {
    let (ca_pem, ca_key_pem) = make_mock_ca();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let state = Arc::new(MockState {
        domains,
        base: base.clone(),
        ca_pem: ca_pem.clone(),
        ca_key_pem,
        validated: Mutex::new(HashSet::new()),
        finalized: AtomicBool::new(false),
        issued_cert: Mutex::new(None),
    });

    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = Arc::clone(&state);
            std::thread::spawn(move || {
                let _ = handle_mock_acme(stream, &state);
            });
        }
    });

    MockAcme {
        directory_url: format!("{base}/directory"),
        ca_pem,
    }
}

fn handle_mock_acme(mut stream: TcpStream, state: &MockState) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    let body_start;
    let content_length;
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        request.extend_from_slice(&buffer[..read]);
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&request[..end + 4]).into_owned();
            content_length = header
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            body_start = end + 4;
            break;
        }
    }
    while request.len() < body_start + content_length {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
    }

    let request_text = String::from_utf8_lossy(&request);
    let mut lines = request_text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or("/");
    let body = &request[body_start..];

    let (status, headers, response_body) = route_mock_acme(method, path, body, state);
    write_response(&mut stream, status, &headers, response_body.as_bytes())
}

fn route_mock_acme(
    method: &str,
    path: &str,
    body: &[u8],
    state: &MockState,
) -> (u16, Vec<(String, String)>, String) {
    let base = &state.base;
    let location = |path: &str| vec![("Location".to_owned(), format!("{base}{path}"))];
    let authorizations = || {
        state
            .domains
            .iter()
            .map(|domain| format!("{base}/authz/{domain}"))
            .collect::<Vec<_>>()
    };
    match (method, path) {
        ("GET", "/directory") => (
            200,
            vec![],
            serde_json::json!({
                "newNonce": format!("{base}/nonce"),
                "newAccount": format!("{base}/account"),
                "newOrder": format!("{base}/order"),
            })
            .to_string(),
        ),
        ("HEAD", "/nonce") => (
            200,
            vec![("Replay-Nonce".to_owned(), "mock-nonce".to_owned())],
            String::new(),
        ),
        ("POST", "/account") => (201, location("/account/1"), "{}".to_owned()),
        ("POST", "/order") => (
            201,
            location("/order/1"),
            serde_json::json!({
                "status": "pending",
                "authorizations": authorizations(),
                "finalize": format!("{base}/finalize/1"),
            })
            .to_string(),
        ),
        ("POST", path) if path.starts_with("/authz/") => {
            let domain = path.trim_start_matches("/authz/");
            let done = state.validated.lock().unwrap().contains(domain);
            (
                200,
                vec![],
                serde_json::json!({
                    "status": if done { "valid" } else { "pending" },
                    "identifier": {"type": "dns", "value": domain},
                    "challenges": [{
                        "type": "http-01",
                        "url": format!("{base}/challenge/{domain}"),
                        "token": format!("token-{domain}"),
                    }],
                })
                .to_string(),
            )
        }
        ("POST", path) if path.starts_with("/challenge/") => {
            let domain = path.trim_start_matches("/challenge/");
            state.validated.lock().unwrap().insert(domain.to_owned());
            (200, vec![], "{}".to_owned())
        }
        ("POST", "/order/1") => {
            let all_valid = state
                .domains
                .iter()
                .all(|domain| state.validated.lock().unwrap().contains(domain));
            let is_final = state.finalized.load(Ordering::SeqCst);
            let status = if is_final {
                "valid"
            } else if all_valid {
                "ready"
            } else {
                "pending"
            };
            let mut body = serde_json::json!({
                "status": status,
                "authorizations": authorizations(),
                "finalize": format!("{base}/finalize/1"),
            });
            if status == "valid" {
                body["certificate"] = serde_json::Value::String(format!("{base}/cert/1"));
            }
            (200, vec![], body.to_string())
        }
        ("POST", "/finalize/1") => {
            let pem = sign_csr_from_finalize(body, state).unwrap_or_else(|err| {
                panic!("mock CA failed to sign the CSR: {err}");
            });
            *state.issued_cert.lock().unwrap() = Some(pem);
            state.finalized.store(true, Ordering::SeqCst);
            (
                200,
                vec![],
                serde_json::json!({
                    "status": "valid",
                    "authorizations": authorizations(),
                    "finalize": format!("{base}/finalize/1"),
                    "certificate": format!("{base}/cert/1"),
                })
                .to_string(),
            )
        }
        ("POST", "/cert/1") => (
            200,
            vec![],
            state
                .issued_cert
                .lock()
                .unwrap()
                .clone()
                .expect("certificate issued before download"),
        ),
        _ => (404, vec![], "not found".to_owned()),
    }
}

/// Extracts the CSR from the JWS-wrapped finalize request and signs it with the
/// mock CA, exactly like a real ACME CA would.
fn sign_csr_from_finalize(body: &[u8], state: &MockState) -> Result<String, String> {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use rcgen::{CertificateSigningRequestParams, Issuer, KeyPair};

    let jws: serde_json::Value =
        serde_json::from_slice(body).map_err(|err| format!("invalid JWS: {err}"))?;
    let payload = jws
        .get("payload")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "JWS payload missing".to_owned())?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|err| format!("invalid JWS payload: {err}"))?;
    let payload: serde_json::Value =
        serde_json::from_slice(&payload).map_err(|err| format!("invalid payload JSON: {err}"))?;
    let csr = payload
        .get("csr")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "csr missing".to_owned())?;
    let csr_der = URL_SAFE_NO_PAD
        .decode(csr)
        .map_err(|err| format!("invalid csr encoding: {err}"))?;

    let csr = CertificateSigningRequestParams::from_der(&csr_der.into())
        .map_err(|err| format!("invalid CSR: {err}"))?;
    let ca_key = KeyPair::from_pem(&state.ca_key_pem)
        .map_err(|err| format!("invalid mock CA key: {err}"))?;
    let issuer = Issuer::from_ca_cert_pem(&state.ca_pem, ca_key)
        .map_err(|err| format!("invalid mock CA certificate: {err}"))?;
    let certificate = csr
        .signed_by(&issuer)
        .map_err(|err| format!("signing failed: {err}"))?;
    Ok(certificate.pem())
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        404 => "Not Found",
        _ => "OK",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        response.push_str("Content-Type: application/json\r\n");
    }
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    stream.write_all(response.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

#[test]
fn acme_domain_issues_cert_via_local_mock_ca_and_http01() {
    let dir = temp_dir("acme");
    std::fs::create_dir_all(&dir).unwrap();
    let https_port = free_port();
    let mut http_port = free_port();
    while http_port == https_port {
        http_port = free_port();
    }
    let domain = "acme.test".to_owned();
    let mock = start_mock_acme(vec![domain.clone(), format!("www.{domain}")]);

    let dir_arg = dir.to_str().unwrap().to_owned();
    let https_arg = format!("127.0.0.1:{https_port}");
    let http_arg = format!("127.0.0.1:{http_port}");
    let mut child = spawn_server(
        &dir,
        &[
            "serve", &domain, "--https", &https_arg, "--http", &http_arg, "--dir", &dir_arg,
        ],
        &[("FERROBASE_ACME_DIRECTORY", &mock.directory_url)],
    );

    let ca_path = dir.join("mock-ca.pem");
    std::fs::write(&ca_path, &mock.ca_pem).unwrap();
    let roots = root_store_from_pem(&ca_path);

    // The ACME order runs in the background; poll the real handshake until the
    // issued certificate is installed.
    let response = wait_until(Duration::from_secs(40), || {
        assert_running(&mut child);
        tls_get(
            https_port,
            ServerName::try_from(domain.clone()).unwrap(),
            &roots,
            &domain,
            "/api/health",
        )
        .ok()
        .filter(|response| response.contains("200"))
    });
    assert!(
        response.contains("\"API is healthy.\""),
        "unexpected ACME-served response: {response}"
    );

    // The certificate was cached under PocketBase's `.autocert_cache`.
    let cache_dir = dir.join(AUTOCERT_CACHE_DIR);
    wait_until(Duration::from_secs(10), || {
        std::fs::read_dir(&cache_dir)
            .ok()?
            .flatten()
            .next()
            .map(|_| ())
    });

    // HTTP is redirected to the certificate domain. The Host header carries no
    // port in production (:80), so autocert keeps it port-less.
    let mut stream = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    write!(
        stream,
        "GET /api/health?x=1 HTTP/1.1\r\nHost: acme.test\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut redirect = String::new();
    stream.read_to_string(&mut redirect).unwrap();
    assert!(
        redirect.contains("location: https://acme.test/api/health?x=1"),
        "unexpected ACME redirect: {redirect}"
    );

    // Implicit www -> bare-domain 307 redirect on the HTTPS listener.
    let www_response = tls_get(
        https_port,
        ServerName::try_from(format!("www.{domain}")).unwrap(),
        &roots,
        &format!("www.{domain}"),
        "/api/health",
    )
    .expect("www handshake");
    assert!(
        www_response.starts_with("HTTP/1.1 307") || www_response.starts_with("HTTP/2 307"),
        "unexpected www redirect: {www_response}"
    );
    assert!(
        www_response.contains("location: https://acme.test/api/health"),
        "unexpected www Location: {www_response}"
    );

    stop(child);
    let _ = std::fs::remove_dir_all(&dir);
}
