//! TLS termination for `ferrobase serve`.
//!
//! PocketBase serves TLS in two very different ways and Ferrobase mirrors the
//! split:
//!
//! * **Real DNS domains** (`serve example.com`, or `--https` with a DNS-name
//!   host) use ACME (Let's Encrypt) with an HTTP-01 challenge on the plain HTTP
//!   listener. `rustls-acme` stores the account key and issued certificate in
//!   `<dataDir>/.autocert_cache`, the same directory Go's `autocert.DirCache`
//!   uses.
//! * **IP addresses and local names** (`serve --https 127.0.0.1:8443`) cannot
//!   be issued a public certificate. Go v0.42.3 hands them to `autocert` anyway,
//!   whose handshake then fails because no certificate exists. Ferrobase
//!   deliberately improves on that dead end: it generates a cached self-signed
//!   certificate under the same `<dataDir>/.autocert_cache` directory so local
//!   TLS is actually usable. The certificate is reused across restarts and the
//!   private key is written with mode `0600`.
//!
//! Both modes start the same two listeners as Go: the HTTPS listener, plus a
//! plain HTTP listener that 302-redirects everything to
//! `https://<host>:443<path>` except the ACME HTTP-01 challenge path (Go's
//! `autocert.Manager.HTTPHandler` semantics, including its habit of forcing
//! port 443 in the `Location` header).

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Write as _};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::ServerConfig;
use rustls_acme::{AcmeConfig, ResolvesServerCertAcme, UseChallenge, caches::DirCache};

/// Directory (inside `--dir`) where TLS state is cached, exactly like
/// PocketBase's `core.LocalAutocertCacheDirName`.
pub const AUTOCERT_CACHE_DIR_NAME: &str = ".autocert_cache";

/// Environment override for the ACME directory URL.
///
/// Production defaults to Let's Encrypt's v2 directory, matching Go's
/// `autocert.Manager` (which does not use the staging directory). An explicit
/// override is useful for a private CA and is how the local mock-CA tests drive
/// the real ACME code path without touching the public internet.
pub const ACME_DIRECTORY_ENV: &str = "FERROBASE_ACME_DIRECTORY";

/// Let's Encrypt production directory, the URL Go's `autocert` uses.
pub const LETS_ENCRYPT_PRODUCTION_DIRECTORY: &str =
    "https://acme-v02.api.letsencrypt.org/directory";

/// Self-signed leaf certificates are regenerated after this long.
const LOCAL_CERT_LIFETIME: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// How many of the requested host names the certificate plan covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertificatePlan {
    /// A generated, cached self-signed certificate (IPs/localhost).
    Local {
        /// Host names/IPs included in the certificate.
        hosts: Vec<String>,
    },
    /// ACME-issued certificate (real DNS names).
    Acme {
        /// Domains requested from the CA (including the implicit `www.` forms).
        domains: Vec<String>,
    },
}

impl CertificatePlan {
    /// Short label used in startup logs.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Local { .. } => "self-signed",
            Self::Acme { .. } => "acme",
        }
    }
}

/// Everything the server needs to start the TLS + redirect listeners.
#[derive(Debug, Clone)]
pub struct TlsPlan {
    /// HTTPS listen address.
    pub https_addr: SocketAddr,
    /// Plain HTTP listen address (ACME HTTP-01 + redirect to HTTPS).
    pub http_addr: SocketAddr,
    /// Certificate strategy.
    pub certificate: CertificatePlan,
    /// `www.*` hosts that must 307-redirect to the bare domain.
    pub www_redirects: Vec<String>,
    /// Host names allowed to answer ACME HTTP-01 challenges.
    pub allowed_hosts: Vec<String>,
    /// URL printed in the startup log (Go's `baseURL`).
    pub base_url: String,
}

/// Builds the TLS plan for a `serve` invocation.
///
/// `domains` are the positional `serve [domain(s)]` arguments. When they are
/// empty Go derives the certificate host from the bound HTTPS address, which is
/// what happens here as well.
pub fn plan(https_addr: SocketAddr, http_addr: SocketAddr, domains: &[String]) -> Result<TlsPlan> {
    let mut cert_hosts = if domains.is_empty() {
        vec![host_of(https_addr)]
    } else {
        domains.to_vec()
    };

    // Go automatically adds a "www" entry for every non-www domain and then
    // redirects www -> bare domain (apis/serve.go).
    let mut www_redirects = Vec::new();
    for host in cert_hosts.clone() {
        if host.starts_with("www.") {
            continue;
        }
        let www = format!("www.{host}");
        if !cert_hosts
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&www))
        {
            cert_hosts.push(www.clone());
            www_redirects.push(www);
        }
    }

    let mut local = Vec::new();
    let mut acme = Vec::new();
    for host in &cert_hosts {
        if is_local_host(host) {
            local.push(host.clone());
        } else {
            acme.push(host.clone());
        }
    }

    let certificate = if acme.is_empty() {
        CertificatePlan::Local {
            hosts: local_san_hosts(&local),
        }
    } else {
        if !local.is_empty() {
            tracing::warn!(
                hosts = %local.join(","),
                "local/IP certificate domains are not ACME-issuable; \
                 only DNS names get a Let's Encrypt certificate"
            );
        }
        CertificatePlan::Acme { domains: acme }
    };

    let base_url = match domains.first() {
        Some(domain) => format!("https://{domain}"),
        None => format!("https://{https_addr}"),
    };

    Ok(TlsPlan {
        https_addr,
        http_addr,
        certificate,
        www_redirects,
        allowed_hosts: cert_hosts,
        base_url,
    })
}

/// Host part of an address, without brackets/port.
fn host_of(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => ip.to_string(),
    }
}

/// Whether `host` is an IP literal or a local name that cannot be ACME-issued.
#[must_use]
pub fn is_local_host(host: &str) -> bool {
    let host = host.trim();
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.strip_suffix(']').unwrap_or(host);
    // Go implicitly adds `www.<host>`; it is still a local name.
    let host = host.strip_prefix("www.").unwrap_or(host);
    host.parse::<IpAddr>().is_ok()
        || host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
}

/// Adds the usual loopback names to local certificates so `curl -k`,
/// `https://localhost` and `https://127.0.0.1` all work.
fn local_san_hosts(hosts: &[String]) -> Vec<String> {
    let mut sans = hosts.to_vec();
    for alias in ["localhost", "127.0.0.1", "::1"] {
        if !sans.iter().any(|host| host.eq_ignore_ascii_case(alias)) {
            sans.push(alias.to_owned());
        }
    }
    sans
}

/// Installs the process-wide rustls crypto provider (ring).
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A self-signed certificate together with its on-disk cache location.
#[derive(Debug, Clone)]
pub struct LocalCertificate {
    /// PEM-encoded leaf certificate.
    pub cert_path: PathBuf,
    /// PEM-encoded private key (mode `0600`).
    pub key_path: PathBuf,
    /// Sidecar metadata used to decide whether the cache can be reused.
    #[allow(dead_code)]
    pub metadata_path: PathBuf,
    /// `true` when this call generated a new certificate; `false` on reuse.
    pub generated: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LocalCertificateMetadata {
    version: u32,
    hosts: Vec<String>,
    created_unix_secs: u64,
}

/// Returns a cached self-signed certificate for `hosts`, generating one when
/// the cache is missing, stale or for a different host set.
pub fn ensure_local_certificate(data_dir: &Path, hosts: &[String]) -> Result<LocalCertificate> {
    install_crypto_provider();
    let cache_dir = data_dir.join(AUTOCERT_CACHE_DIR_NAME);
    create_private_dir(&cache_dir)?;

    let mut desired = hosts.to_vec();
    desired.sort();
    desired.dedup();

    let stem = cache_stem(&desired);
    let cert_path = cache_dir.join(format!("{stem}.crt"));
    let key_path = cache_dir.join(format!("{stem}.key"));
    let metadata_path = cache_dir.join(format!("{stem}.json"));

    if let Some(metadata) = read_metadata(&metadata_path)
        && metadata.version == 1
        && metadata.hosts == desired
        && age_secs(metadata.created_unix_secs) < LOCAL_CERT_LIFETIME.as_secs()
        && cert_path.is_file()
        && key_path.is_file()
        && server_config_from_pem(&cert_path, &key_path).is_ok()
    {
        return Ok(LocalCertificate {
            cert_path,
            key_path,
            metadata_path,
            generated: false,
        });
    }

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate a self-signed TLS key pair")?;

    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    let common_name = desired
        .first()
        .cloned()
        .unwrap_or_else(|| "localhost".to_owned());
    params
        .distinguished_name
        .push(DnType::CommonName, common_name.clone());
    params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(365);
    params.subject_alt_names = desired
        .iter()
        .map(|host| san_for(host))
        .collect::<Result<Vec<_>>>()?;

    let certificate = params
        .self_signed(&key_pair)
        .context("failed to generate a self-signed TLS certificate")?;

    write_private_file(&cert_path, certificate.pem().as_bytes(), 0o600)?;
    write_private_file(&key_path, key_pair.serialize_pem().as_bytes(), 0o600)?;

    let metadata = LocalCertificateMetadata {
        version: 1,
        hosts: desired,
        created_unix_secs: now_unix_secs(),
    };
    let json =
        serde_json::to_vec_pretty(&metadata).context("failed to encode certificate metadata")?;
    write_private_file(&metadata_path, &json, 0o600)?;

    Ok(LocalCertificate {
        cert_path,
        key_path,
        metadata_path,
        generated: true,
    })
}

fn san_for(host: &str) -> Result<SanType> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SanType::IpAddress(ip));
    }
    let dns = host
        .to_owned()
        .try_into()
        .map_err(|err| anyhow::anyhow!("invalid DNS name for a certificate SAN {host:?}: {err}"))?;
    Ok(SanType::DnsName(dns))
}

fn cache_stem(hosts: &[String]) -> String {
    let mut stem = String::from("ferrobase-local");
    for host in hosts {
        stem.push('-');
        for ch in host.chars() {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' {
                stem.push(ch);
            } else {
                stem.push('_');
            }
        }
    }
    stem
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn age_secs(created_unix_secs: u64) -> u64 {
    now_unix_secs().saturating_sub(created_unix_secs)
}

fn read_metadata(path: &Path) -> Option<LocalCertificateMetadata> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn create_private_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(path)
        .with_context(|| format!("failed to create TLS cache directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to secure TLS cache directory {}", path.display()))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(mode);
    }
    let mut file = options
        .open(&tmp)
        .with_context(|| format!("failed to create {}", tmp.display()))?;
    file.write_all(contents)
        .with_context(|| format!("failed to write {}", tmp.display()))?;
    file.sync_all().ok();
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
            .with_context(|| format!("failed to set permissions on {}", tmp.display()))?;
    }
    fs::rename(&tmp, path).with_context(|| format!("failed to publish {}", path.display()))?;
    Ok(())
}

/// Builds a rustls server config from the cached self-signed PEM files.
pub fn server_config_from_pem(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(
        File::open(cert_path).with_context(|| format!("failed to open {}", cert_path.display()))?,
    ))
    .collect::<std::result::Result<Vec<_>, _>>()
    .with_context(|| format!("failed to parse {}", cert_path.display()))?;
    if certs.is_empty() {
        bail!("no certificate found in {}", cert_path.display());
    }
    let key = rustls_pemfile::private_key(&mut BufReader::new(
        File::open(key_path).with_context(|| format!("failed to open {}", key_path.display()))?,
    ))
    .with_context(|| format!("failed to parse {}", key_path.display()))?
    .ok_or_else(|| anyhow::anyhow!("no private key found in {}", key_path.display()))?;

    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("invalid self-signed certificate/key pair")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Builds a rustls server config from a generated certificate.
pub fn local_server_config(certificate: &LocalCertificate) -> Result<Arc<ServerConfig>> {
    install_crypto_provider();
    server_config_from_pem(&certificate.cert_path, &certificate.key_path)
}

/// ACME directory URL (production unless explicitly overridden).
#[must_use]
pub fn acme_directory() -> String {
    std::env::var(ACME_DIRECTORY_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| LETS_ENCRYPT_PRODUCTION_DIRECTORY.to_owned())
}

/// Creates the ACME state and its rustls acceptor/HTTP-01 lookup table.
///
/// The returned state must be polled (see [`spawn_acme_state`]) for
/// certificate issuance and renewal to make progress.
pub fn acme_state(
    data_dir: &Path,
    domains: &[String],
) -> Result<(
    rustls_acme::AcmeState<std::io::Error, std::io::Error>,
    Arc<ResolvesServerCertAcme>,
    rustls_acme::axum::AxumAcceptor,
)> {
    let cache_dir = data_dir.join(AUTOCERT_CACHE_DIR_NAME);
    create_private_dir(&cache_dir)?;
    let directory = acme_directory();
    tracing::info!(
        domains = %domains.join(","),
        cache = %cache_dir.display(),
        directory = %directory,
        "ACME certificate management enabled"
    );

    let state = AcmeConfig::new(domains)
        .directory(&directory)
        .cache(DirCache::new(cache_dir))
        .challenge_type(UseChallenge::Http01)
        .state();
    let resolver = state.resolver();
    // `AcmeState::default_rustls_config()` leaves ALPN empty; Go's TLS server
    // offers h2/http/1.1 (http.Server adds them when serving TLS), and so do
    // we. TLS-ALPN-01 is not used because this implementation uses HTTP-01.
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(Arc::clone(&resolver) as Arc<dyn rustls::server::ResolvesServerCert>);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = state.axum_acceptor(Arc::new(config));
    Ok((state, resolver, acceptor))
}

/// Drives certificate issuance/renewal in the background.
pub fn spawn_acme_state(
    mut state: rustls_acme::AcmeState<std::io::Error, std::io::Error>,
    cache_dir: PathBuf,
) -> tokio::task::JoinHandle<()> {
    use futures_util::StreamExt as _;
    secure_cache_files(&cache_dir);
    tokio::spawn(async move {
        loop {
            match state.next().await {
                Some(Ok(event)) => {
                    tracing::info!(event = ?event, "ACME event");
                    // rustls-acme's DirCache writes with the process umask
                    // (0644); PocketBase's autocert.DirCache uses 0600 for
                    // every cached file, which is the safer parity choice.
                    secure_cache_files(&cache_dir);
                }
                Some(Err(err)) => tracing::warn!(error = %err, "ACME error"),
                None => break,
            }
        }
    })
}

/// Restricts cached ACME private material to the current user (0600).
fn secure_cache_files(cache_dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let Ok(entries) = fs::read_dir(cache_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && let Err(err) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            {
                tracing::warn!(path = %path.display(), error = %err, "failed to secure ACME cache file");
            }
        }
    }
}

/// Host allow-list + ACME challenge resolver used by the plain HTTP listener.
#[derive(Clone)]
pub struct ChallengeState {
    resolver: Option<Arc<ResolvesServerCertAcme>>,
    allowed_hosts: Arc<Vec<String>>,
}

/// Builds the plain HTTP listener used in HTTPS mode.
///
/// This mirrors Go's `certManager.HTTPHandler(nil)`: the ACME challenge path is
/// answered (404 for unknown tokens, 403 for unknown hosts) and every other
/// request is redirected to the HTTPS version.
pub fn redirect_router(
    allowed_hosts: Vec<String>,
    resolver: Option<Arc<ResolvesServerCertAcme>>,
) -> Router {
    Router::new()
        .route("/.well-known/acme-challenge/{*token}", get(acme_challenge))
        .fallback(redirect_to_https)
        .with_state(ChallengeState {
            resolver,
            allowed_hosts: Arc::new(allowed_hosts),
        })
}

async fn acme_challenge(
    State(state): State<ChallengeState>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    // Go compares the raw Host header (including a non-default port) against
    // `autocert.HostWhitelist`; an ACME validator on :80 sends the bare host.
    let host = request_host(&headers);
    if !state
        .allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host))
    {
        return plain_error(
            StatusCode::FORBIDDEN,
            &format!("acme/autocert: host {host:?} not configured in HostWhitelist"),
        );
    }
    match state
        .resolver
        .as_ref()
        .and_then(|resolver| resolver.get_http_01_key_auth(&token))
    {
        Some(body) => (StatusCode::OK, body).into_response(),
        // Go's autocert.httpToken returns this exact error, which the
        // HTTPHandler passes to http.Error with status 404.
        None => plain_error(
            StatusCode::NOT_FOUND,
            "acme/autocert: certificate cache miss",
        ),
    }
}

async fn redirect_to_https(request: axum::http::Request<Body>) -> Response {
    use axum::http::Method;
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return plain_error(StatusCode::BAD_REQUEST, "Use HTTPS");
    }
    let host = request_host(request.headers());
    let target = https_redirect_target(&host, request.uri());
    let headers = [
        (header::LOCATION, target.clone()),
        (header::CONTENT_TYPE, "text/html; charset=utf-8".to_owned()),
    ];
    if request.method() == Method::HEAD {
        // Go's http.Redirect only writes the link body for GET.
        return (StatusCode::FOUND, headers).into_response();
    }
    (
        StatusCode::FOUND,
        headers,
        format!("<a href=\"{target}\">Found</a>.\n\n"),
    )
        .into_response()
}

/// Go's `autocert.handleHTTPRedirect` target: keeps the request URI and forces
/// port 443 when the Host header carried a port.
#[must_use]
pub fn https_redirect_target(host: &str, uri: &Uri) -> String {
    let path = uri
        .path_and_query()
        .map(std::string::ToString::to_string)
        .unwrap_or_else(|| "/".to_owned());
    format!("https://{}{path}", strip_port(host))
}

/// Removes an explicit port and replaces it with 443, like Go's
/// `autocert.stripPort` (`net.SplitHostPort` semantics).
#[must_use]
pub fn strip_port(host: &str) -> String {
    if host.starts_with('[') {
        if let Some((addr, port)) = host.rsplit_once("]:")
            && port.chars().all(|ch| ch.is_ascii_digit())
        {
            return format!("{addr}]:443");
        }
        return host.to_owned();
    }
    if let Some((addr, port)) = host.rsplit_once(':')
        && !addr.is_empty()
        && port.chars().all(|ch| ch.is_ascii_digit())
    {
        return format!("{addr}:443");
    }
    host.to_owned()
}

fn request_host(headers: &HeaderMap) -> String {
    headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

fn plain_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        format!("{message}\n"),
    )
        .into_response()
}

/// Adds Go's implicit `www -> bare domain` 307 redirect to the HTTPS router.
pub fn with_www_redirects(router: Router, redirects: Vec<String>) -> Router {
    if redirects.is_empty() {
        return router;
    }
    use axum::extract::State as AxumState;
    use axum::http::Method;
    use axum::middleware::{Next, from_fn_with_state};

    async fn www_redirect(
        AxumState(hosts): AxumState<Arc<Vec<String>>>,
        request: axum::http::Request<Body>,
        next: Next,
    ) -> Response {
        let host = request_host(request.headers());
        if host.starts_with("www.")
            && hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&host))
        {
            let path = request
                .uri()
                .path_and_query()
                .map(std::string::ToString::to_string)
                .unwrap_or_else(|| "/".to_owned());
            let target = format!("https://{}{path}", &host[4..]);
            // Go's `e.Redirect(http.StatusTemporaryRedirect, ...)` goes through
            // http.Redirect, which writes this link body for GET requests.
            let headers = [
                (header::LOCATION, target.clone()),
                (header::CONTENT_TYPE, "text/html; charset=utf-8".to_owned()),
            ];
            if request.method() == Method::HEAD {
                return (StatusCode::TEMPORARY_REDIRECT, headers).into_response();
            }
            return (
                StatusCode::TEMPORARY_REDIRECT,
                headers,
                format!("<a href=\"{target}\">Temporary Redirect</a>.\n\n"),
            )
                .into_response();
        }
        next.run(request).await
    }

    router.layer(from_fn_with_state(Arc::new(redirects), www_redirect))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-tls-{name}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ))
    }

    #[test]
    fn classifies_ip_and_localhost_as_self_signed() {
        let tls_plan = plan(
            "127.0.0.1:8443".parse().unwrap(),
            "127.0.0.1:8090".parse().unwrap(),
            &[],
        )
        .unwrap();
        assert!(matches!(
            tls_plan.certificate,
            CertificatePlan::Local { ref hosts } if hosts.iter().any(|h| h == "127.0.0.1")
        ));
        assert_eq!(tls_plan.base_url, "https://127.0.0.1:8443");

        let tls_plan = plan(
            "0.0.0.0:443".parse().unwrap(),
            "0.0.0.0:80".parse().unwrap(),
            &["localhost".to_owned()],
        )
        .unwrap();
        assert!(matches!(
            tls_plan.certificate,
            CertificatePlan::Local { .. }
        ));
    }

    #[test]
    fn classifies_dns_domain_as_acme_and_adds_www() {
        let plan = plan(
            "0.0.0.0:443".parse().unwrap(),
            "0.0.0.0:80".parse().unwrap(),
            &["example.com".to_owned()],
        )
        .unwrap();
        assert_eq!(
            plan.certificate,
            CertificatePlan::Acme {
                domains: vec!["example.com".to_owned(), "www.example.com".to_owned()]
            }
        );
        assert_eq!(plan.www_redirects, vec!["www.example.com"]);
        assert_eq!(plan.base_url, "https://example.com");
    }

    #[test]
    fn explicit_www_domain_does_not_add_a_redirect() {
        let plan = plan(
            "0.0.0.0:443".parse().unwrap(),
            "0.0.0.0:80".parse().unwrap(),
            &["www.example.com".to_owned()],
        )
        .unwrap();
        assert!(plan.www_redirects.is_empty());
        assert_eq!(
            plan.certificate,
            CertificatePlan::Acme {
                domains: vec!["www.example.com".to_owned()]
            }
        );
    }

    #[test]
    fn redirect_target_matches_autocert_strip_port() {
        let uri: Uri = "/api/health?x=1".parse().unwrap();
        assert_eq!(
            https_redirect_target("127.0.0.1:8090", &uri),
            "https://127.0.0.1:443/api/health?x=1"
        );
        assert_eq!(
            https_redirect_target("example.com", &uri),
            "https://example.com/api/health?x=1"
        );
        assert_eq!(
            https_redirect_target("[::1]:8090", &uri),
            "https://[::1]:443/api/health?x=1"
        );
        assert_eq!(
            https_redirect_target("example.com:80", &"/".parse::<Uri>().unwrap()),
            "https://example.com:443/"
        );
    }

    #[test]
    fn self_signed_certificate_is_cached_and_reused() {
        let dir = tmpdir("cache");
        let hosts = vec!["127.0.0.1".to_owned(), "localhost".to_owned()];

        let first = ensure_local_certificate(&dir, &hosts).unwrap();
        assert!(first.generated);
        assert!(
            first
                .cert_path
                .starts_with(dir.join(AUTOCERT_CACHE_DIR_NAME))
        );
        let cert_bytes = fs::read(&first.cert_path).unwrap();
        let key_bytes = fs::read(&first.key_path).unwrap();
        assert!(cert_bytes.starts_with(b"-----BEGIN CERTIFICATE-----"));
        assert!(key_bytes.starts_with(b"-----BEGIN PRIVATE KEY-----"));

        let second = ensure_local_certificate(&dir, &hosts).unwrap();
        assert!(!second.generated, "the cached certificate must be reused");
        assert_eq!(fs::read(&second.cert_path).unwrap(), cert_bytes);
        assert_eq!(fs::read(&second.key_path).unwrap(), key_bytes);

        // A different host set must not reuse the old certificate.
        let other = ensure_local_certificate(&dir, &["localhost".to_owned()]).unwrap();
        assert!(other.generated);
        assert_ne!(other.cert_path, first.cert_path);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn self_signed_key_permissions_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tmpdir("perms");
        let certificate = ensure_local_certificate(&dir, &["127.0.0.1".to_owned()]).unwrap();
        assert_eq!(
            fs::metadata(&certificate.key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir.join(AUTOCERT_CACHE_DIR_NAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&certificate.cert_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn generated_certificate_loads_into_rustls() {
        let dir = tmpdir("config");
        let certificate = ensure_local_certificate(&dir, &["127.0.0.1".to_owned()]).unwrap();
        let config = local_server_config(&certificate).unwrap();
        assert_eq!(
            config.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
