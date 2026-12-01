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
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls_acme::{
    AccountCache, AcmeConfig, CertCache, ResolvesServerCertAcme, UseChallenge, caches::DirCache,
};
use rustls_pemfile::Item;
use x509_parser::extensions::GeneralName;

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
    // Keep the whole file name intact: Go cache entries have no extension
    // (`example.com`), so `with_extension` would rewrite it to `example.tmpN`.
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cache".to_owned());
    let tmp = path.with_file_name(format!(".{file_name}.tmp{}", std::process::id()));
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

// ---------------------------------------------------------------------------
// Go autocert.DirCache interoperability
// ---------------------------------------------------------------------------

/// Go `autocert.DirCache` file holding the ACME account private key.
const GO_ACCOUNT_KEY_FILE: &str = "acme_account+key";

/// Older Go releases used this account-key file name; `autocert` still reads it.
const GO_LEGACY_ACCOUNT_KEY_FILE: &str = "acme_account.key";

/// DER prefix for a PKCS#8-wrapped ECDSA P-256 private key: version 0, the
/// `id-ecPublicKey`/`prime256v1` algorithm identifier. Go's `autocert` stores
/// account and certificate keys as SEC1 (`EC PRIVATE KEY`), which rustls-acme
/// cannot read, so imports re-wrap the SEC1 bytes below this prefix.
const PKCS8_ECDSA_P256_PREFIX: &[u8] = b"\x02\x01\x00\
      \x30\x13\
      \x06\x07\x2a\x86\x48\xce\x3d\x02\x01\
      \x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";

/// What an existing Go-format certificate entry in the cache directory looks
/// like. Computed once at startup so the operator sees the decision before the
/// first ACME order runs.
#[derive(Debug)]
enum GoCertScan {
    /// No Go-format certificate file for the configured hosts.
    Absent,
    /// One Go-format file holds a valid certificate/key covering every host;
    /// it can be imported without contacting the CA.
    Importable {
        /// File the certificate was read from.
        path: PathBuf,
        /// Native rustls-acme PEM (PKCS#8 key followed by the chain).
        pem: Vec<u8>,
    },
    /// Go-format files exist but cannot be represented as Ferrobase's single
    /// multi-host certificate. A new certificate is required; the reason is
    /// logged at startup instead of being silently ignored.
    Unusable {
        /// Files that were considered.
        files: Vec<PathBuf>,
        /// Human-readable reasons, one per rejected file.
        reason: String,
    },
}

/// Same classification for Go's account-key file.
#[derive(Debug)]
enum GoAccountScan {
    /// No Go-format account key.
    Absent,
    /// A Go-format account key that can be imported (native PKCS#8 DER).
    Importable {
        /// File the account key was read from.
        path: PathBuf,
        /// PKCS#8 DER, the format rustls-acme's account cache expects.
        key_pkcs8: Vec<u8>,
    },
    /// Account key files exist but are not usable by rustls-acme.
    Unusable {
        /// Files that were considered.
        files: Vec<PathBuf>,
        /// Human-readable reasons, one per rejected file.
        reason: String,
    },
}

/// Documented reason appended when a Go `autocert.DirCache` cannot be reused.
///
/// Go's `autocert` caches one certificate per SNI host (`<domain>` plus
/// `www.<domain>`); Ferrobase/`rustls-acme` orders and caches one certificate
/// covering every configured host. Two single-host entries with different
/// private keys cannot be merged into one rustls `CertifiedKey`, so the only
/// correct migration is one explicit re-issuance.
pub const GO_PER_HOST_REISSUE_REASON: &str = "Go autocert stores one certificate per host and Ferrobase stores one for all configured hosts; per-host entries with separate keys cannot be merged, so one certificate will be re-issued";

/// What startup does with an existing Go `autocert.DirCache` certificate.
///
/// The report is deliberately explicit (and testable): operators can see
/// whether the startup imports PocketBase's material or orders a new
/// certificate, instead of inferring it from log lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoCertAction {
    /// No Go-format certificate exists for the configured hosts.
    None,
    /// One Go-format file covers every host and is imported without ACME.
    Reuse(PathBuf),
    /// A new certificate is ordered from the CA; `files` and `reason` explain
    /// why the existing entries could not be reused.
    Reissue {
        /// Go-format files that were considered.
        files: Vec<PathBuf>,
        /// Human-readable reason, including [`GO_PER_HOST_REISSUE_REASON`].
        reason: String,
    },
}

/// What startup does with an existing Go `autocert.DirCache` account key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoAccountAction {
    /// No Go-format account key exists.
    None,
    /// The Go account key is imported, so no second ACME account is created.
    Reuse(PathBuf),
    /// The files exist but are unusable; a new ACME account is registered.
    RegisterNew {
        /// Go-format files that were considered.
        files: Vec<PathBuf>,
        /// Human-readable reasons, one per rejected file.
        reason: String,
    },
}

/// Explicit migration decision for a PocketBase `autocert.DirCache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoCacheMigrationReport {
    /// Certificate decision (reuse/import vs. re-issue).
    pub cert: GoCertAction,
    /// Account-key decision (reuse vs. register a new account).
    pub account: GoAccountAction,
}

impl GoCacheMigrationReport {
    /// `true` when startup will order a new certificate from the CA.
    #[must_use]
    pub fn reissues_certificate(&self) -> bool {
        matches!(self.cert, GoCertAction::Reissue { .. })
    }

    /// `true` when the existing PocketBase cache can be reused as-is.
    #[must_use]
    pub fn reuses_existing_material(&self) -> bool {
        matches!(self.cert, GoCertAction::Reuse(_))
            && !matches!(self.account, GoAccountAction::RegisterNew { .. })
    }
}

impl GoCertScan {
    fn action(&self) -> GoCertAction {
        match self {
            Self::Absent => GoCertAction::None,
            Self::Importable { path, .. } => GoCertAction::Reuse(path.clone()),
            Self::Unusable { files, reason } => GoCertAction::Reissue {
                files: files.clone(),
                reason: reason.clone(),
            },
        }
    }
}

impl GoAccountScan {
    fn action(&self) -> GoAccountAction {
        match self {
            Self::Absent => GoAccountAction::None,
            Self::Importable { path, .. } => GoAccountAction::Reuse(path.clone()),
            Self::Unusable { files, reason } => GoAccountAction::RegisterNew {
                files: files.clone(),
                reason: reason.clone(),
            },
        }
    }
}

/// ACME cache that reads and writes both the native rustls-acme entries and
/// Go `autocert.DirCache` entries in the shared `<dataDir>/.autocert_cache`.
///
/// Mapping (Go `autocert.DirCache` uses the cache key as the file name):
///
/// | Purpose | Go file | Go content | Native file | Native content |
/// |---|---|---|---|---|
/// | Account key | `acme_account+key` (legacy `acme_account.key`) | PEM `EC PRIVATE KEY` | `cached_account_<sha256>` | raw PKCS#8 DER |
/// | Certificate | `<domain>` | PEM key then chain (one cert per host) | `cached_cert_<sha256>` | PEM PKCS#8 key then chain (one cert for all hosts) |
///
/// Writes always mirror the native entry into Go's format, so a Ferrobase
/// deployment can be switched back to PocketBase without re-issuance. Reads
/// prefer the native entry; when it is missing, a Go-format certificate that
/// covers *all* configured hosts is converted and imported. Go's per-host
/// certificates cannot be merged into one multi-host certificate, so that case
/// is reported explicitly and the server asks the CA for a new certificate.
pub struct GoCompatibleDirCache {
    dir: PathBuf,
    native: DirCache<PathBuf>,
    cert: GoCertScan,
    account: GoAccountScan,
}

impl GoCompatibleDirCache {
    /// Scans `dir` for Go-format entries and reports what will happen to them.
    #[must_use]
    pub fn new(dir: PathBuf, domains: &[String]) -> Self {
        let cert = scan_go_cert(&dir, domains);
        let account = scan_go_account(&dir);
        let report = GoCacheMigrationReport {
            cert: cert.action(),
            account: account.action(),
        };
        match &report.cert {
            GoCertAction::Reuse(path) => tracing::info!(
                path = %path.display(),
                "found a Go autocert.DirCache certificate covering every host; importing it instead of re-issuing"
            ),
            GoCertAction::Reissue { files, reason } => tracing::warn!(
                files = %display_paths(files),
                domains = %domains.join(","),
                reason = %reason,
                reissue = true,
                "existing Go autocert.DirCache certificate is not reusable; a new certificate will be requested from the CA"
            ),
            GoCertAction::None => {}
        }
        match &report.account {
            GoAccountAction::Reuse(path) => tracing::info!(
                path = %path.display(),
                "found a Go autocert.DirCache account key; importing it"
            ),
            GoAccountAction::RegisterNew { files, reason } => tracing::warn!(
                files = %display_paths(files),
                reason = %reason,
                "existing Go autocert.DirCache account key is not usable; a new ACME account will be registered"
            ),
            GoAccountAction::None => {}
        }
        Self {
            native: DirCache::new(dir.clone()),
            dir,
            cert,
            account,
        }
    }

    /// The explicit certificate/account migration decision for this cache.
    ///
    /// Tests and diagnostics use this instead of parsing log output; the
    /// startup logs above are derived from the same decision.
    #[must_use]
    pub fn migration_report(&self) -> GoCacheMigrationReport {
        GoCacheMigrationReport {
            cert: self.cert.action(),
            account: self.account.action(),
        }
    }

    /// Whether a Go-format certificate can be imported (test/diagnostic hook).
    #[cfg(test)]
    #[must_use]
    pub fn has_importable_certificate(&self) -> bool {
        matches!(&self.cert, GoCertScan::Importable { .. })
    }

    /// Whether a Go-format account key can be imported (test/diagnostic hook).
    #[cfg(test)]
    #[must_use]
    pub fn has_importable_account(&self) -> bool {
        matches!(&self.account, GoAccountScan::Importable { .. })
    }

    fn mirror_certificate(&self, domains: &[String], pem: &[u8]) {
        for domain in domains {
            let Some(name) = go_cache_file_name(domain) else {
                tracing::warn!(
                    domain = %domain,
                    "not mirroring the ACME certificate into Go autocert.DirCache: invalid host name"
                );
                continue;
            };
            let path = self.dir.join(name);
            if let Err(err) = write_private_file(&path, pem, 0o600) {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to mirror the ACME certificate into the Go autocert.DirCache format"
                );
            }
        }
    }

    fn mirror_account(&self, key_pkcs8: &[u8]) {
        let path = self.dir.join(GO_ACCOUNT_KEY_FILE);
        let pem = encode_pem("PRIVATE KEY", key_pkcs8);
        if let Err(err) = write_private_file(&path, pem.as_bytes(), 0o600) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to mirror the ACME account key into the Go autocert.DirCache format"
            );
        }
    }
}

#[async_trait]
impl CertCache for GoCompatibleDirCache {
    type EC = std::io::Error;

    async fn load_cert(
        &self,
        domains: &[String],
        directory_url: &str,
    ) -> Result<Option<Vec<u8>>, Self::EC> {
        if let Some(pem) = self.native.load_cert(domains, directory_url).await? {
            return Ok(Some(pem));
        }
        if let GoCertScan::Importable { path, pem } = &self.cert {
            self.native.store_cert(domains, directory_url, pem).await?;
            tracing::info!(
                path = %path.display(),
                "imported the Go autocert.DirCache certificate; no re-issuance needed"
            );
            return Ok(Some(pem.clone()));
        }
        Ok(None)
    }

    async fn store_cert(
        &self,
        domains: &[String],
        directory_url: &str,
        cert: &[u8],
    ) -> Result<(), Self::EC> {
        self.native.store_cert(domains, directory_url, cert).await?;
        self.mirror_certificate(domains, cert);
        Ok(())
    }
}

#[async_trait]
impl AccountCache for GoCompatibleDirCache {
    type EA = std::io::Error;

    async fn load_account(
        &self,
        contact: &[String],
        directory_url: &str,
    ) -> Result<Option<Vec<u8>>, Self::EA> {
        if let Some(key) = self.native.load_account(contact, directory_url).await? {
            return Ok(Some(key));
        }
        if let GoAccountScan::Importable { path, key_pkcs8 } = &self.account {
            self.native
                .store_account(contact, directory_url, key_pkcs8)
                .await?;
            tracing::info!(
                path = %path.display(),
                "imported the Go autocert.DirCache account key"
            );
            return Ok(Some(key_pkcs8.clone()));
        }
        Ok(None)
    }

    async fn store_account(
        &self,
        contact: &[String],
        directory_url: &str,
        account: &[u8],
    ) -> Result<(), Self::EA> {
        self.native
            .store_account(contact, directory_url, account)
            .await?;
        self.mirror_account(account);
        Ok(())
    }
}

/// A host name may be used as a Go cache file name only when it cannot escape
/// the cache directory (Go joins the raw cache key, so it has no traversal
/// protection beyond `filepath.Clean("/"+name)`).
fn go_cache_file_name(domain: &str) -> Option<String> {
    let domain = domain.trim();
    if domain.is_empty() || domain == "." || domain == ".." || domain.len() > 255 {
        return None;
    }
    if !domain
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(domain.to_owned())
}

fn display_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn scan_go_cert(dir: &Path, domains: &[String]) -> GoCertScan {
    let mut files = Vec::new();
    let mut reasons = Vec::new();
    for domain in domains {
        let Some(domain_name) = go_cache_file_name(domain) else {
            continue;
        };
        // `+rsa` is Go's legacy RSA variant. rustls-acme is ECDSA-only, so it
        // is reported as unusable rather than ignored.
        for suffix in ["", "+rsa"] {
            let path = dir.join(format!("{domain_name}{suffix}"));
            if !path.is_file() {
                continue;
            }
            files.push(path.clone());
            match fs::read(&path)
                .map_err(|err| err.to_string())
                .and_then(|bytes| parse_go_cert_entry(&bytes, domains))
            {
                Ok(pem) => return GoCertScan::Importable { path, pem },
                Err(reason) => reasons.push(format!("{}: {reason}", path.display())),
            }
        }
    }
    if files.is_empty() {
        GoCertScan::Absent
    } else {
        let mut reason = reasons.join("; ");
        if !reason.is_empty() {
            reason.push_str("; ");
        }
        reason.push_str(GO_PER_HOST_REISSUE_REASON);
        GoCertScan::Unusable { files, reason }
    }
}

fn scan_go_account(dir: &Path) -> GoAccountScan {
    let mut files = Vec::new();
    let mut reasons = Vec::new();
    for name in [GO_ACCOUNT_KEY_FILE, GO_LEGACY_ACCOUNT_KEY_FILE] {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        files.push(path.clone());
        match fs::read(&path)
            .map_err(|err| err.to_string())
            .and_then(|bytes| parse_go_private_key(&bytes))
        {
            Ok(key_pkcs8) => {
                return GoAccountScan::Importable { path, key_pkcs8 };
            }
            Err(reason) => reasons.push(format!("{}: {reason}", path.display())),
        }
    }
    if files.is_empty() {
        GoAccountScan::Absent
    } else {
        GoAccountScan::Unusable {
            files,
            reason: reasons.join("; "),
        }
    }
}

/// Parses a Go certificate entry: a private key PEM block followed by the
/// certificate chain, converted to the native rustls-acme PEM.
fn parse_go_cert_entry(pem: &[u8], domains: &[String]) -> Result<Vec<u8>, String> {
    let items = pem_items(pem)?;
    let mut key: Option<Vec<u8>> = None;
    let mut certs: Vec<CertificateDer<'static>> = Vec::new();
    for item in items {
        match item {
            Item::Pkcs8Key(item) => key = Some(item.secret_pkcs8_der().to_vec()),
            Item::Sec1Key(item) => key = Some(sec1_to_pkcs8(item.secret_sec1_der())),
            Item::Pkcs1Key(_) => {
                return Err("RSA private keys are not supported by rustls-acme".to_owned());
            }
            Item::X509Certificate(cert) => certs.push(cert),
            // `Item` is non-exhaustive; unknown PEM labels are ignored.
            _ => {}
        }
    }
    let key = key.ok_or_else(|| "no private key found in the cached PEM".to_owned())?;
    if certs.is_empty() {
        return Err("no certificate found in the cached PEM".to_owned());
    }
    let signing_key = ecdsa_signing_key(&key)?;
    check_leaf_covers(&certs[0], domains)?;
    let certified = rustls::sign::CertifiedKey::new(certs.clone(), signing_key);
    certified
        .keys_match()
        .map_err(|err| format!("private key does not match certificate: {err}"))?;
    Ok(native_cert_pem(&key, &certs))
}

/// Parses a Go account-key entry (SEC1 or PKCS#8 PEM) into PKCS#8 DER.
fn parse_go_private_key(pem: &[u8]) -> Result<Vec<u8>, String> {
    for item in pem_items(pem)? {
        match item {
            Item::Pkcs8Key(item) => {
                let der = item.secret_pkcs8_der().to_vec();
                ecdsa_signing_key(&der)?;
                return Ok(der);
            }
            Item::Sec1Key(item) => {
                let der = sec1_to_pkcs8(item.secret_sec1_der());
                ecdsa_signing_key(&der)?;
                return Ok(der);
            }
            Item::Pkcs1Key(_) => {
                return Err("RSA account keys are not supported by rustls-acme".to_owned());
            }
            // `Item` is non-exhaustive; unknown PEM labels are ignored.
            _ => {}
        }
    }
    Err("no private key found in the cached PEM".to_owned())
}

fn pem_items(pem: &[u8]) -> Result<Vec<Item>, String> {
    let mut items = Vec::new();
    let mut rest = pem;
    loop {
        match rustls_pemfile::read_one_from_slice(rest) {
            Ok(Some((item, remainder))) => {
                items.push(item);
                rest = remainder;
            }
            Ok(None) => return Ok(items),
            Err(err) => return Err(format!("invalid PEM: {err:?}")),
        }
    }
}

/// Native rustls-acme certificate PEM: PKCS#8 key first, then the chain.
fn native_cert_pem(key_pkcs8: &[u8], certs: &[CertificateDer<'static>]) -> Vec<u8> {
    let mut pem = encode_pem("PRIVATE KEY", key_pkcs8);
    for cert in certs {
        pem.push('\n');
        pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
    }
    pem.into_bytes()
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::with_capacity(encoded.len() + 80);
    pem.push_str("-----BEGIN ");
    pem.push_str(label);
    pem.push_str("-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        pem.push_str(&String::from_utf8_lossy(chunk));
        pem.push('\n');
    }
    pem.push_str("-----END ");
    pem.push_str(label);
    pem.push_str("-----\n");
    pem
}

fn ecdsa_signing_key(
    key_pkcs8: &[u8],
) -> Result<std::sync::Arc<dyn rustls::sign::SigningKey>, String> {
    rustls::crypto::ring::sign::any_ecdsa_type(&PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        key_pkcs8.to_vec(),
    )))
    .map_err(|err| format!("unsupported private key (ECDSA P-256 required): {err}"))
}

/// Wraps SEC1 (`EC PRIVATE KEY`) DER in PKCS#8 with the P-256 algorithm OID.
fn sec1_to_pkcs8(sec1: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(PKCS8_ECDSA_P256_PREFIX.len() + sec1.len() + 8);
    body.extend_from_slice(PKCS8_ECDSA_P256_PREFIX);
    body.push(0x04);
    write_der_length(&mut body, sec1.len());
    body.extend_from_slice(sec1);

    let mut pkcs8 = Vec::with_capacity(body.len() + 4);
    pkcs8.push(0x30);
    write_der_length(&mut pkcs8, body.len());
    pkcs8.extend_from_slice(&body);
    pkcs8
}

fn write_der_length(out: &mut Vec<u8>, length: usize) {
    if length < 0x80 {
        out.push(length as u8);
        return;
    }
    let bytes = length.to_be_bytes();
    let first = bytes.iter().take_while(|byte| **byte == 0).count();
    let significant = &bytes[first..];
    out.push(0x80 | significant.len() as u8);
    out.extend_from_slice(significant);
}

/// Verifies the cached leaf is currently valid and covers every configured
/// host, like Go's `autocert.validCert` (which calls `VerifyHostname`).
fn check_leaf_covers(leaf: &CertificateDer<'static>, domains: &[String]) -> Result<(), String> {
    let (_, cert) = x509_parser::parse_x509_certificate(leaf.as_ref())
        .map_err(|err| format!("failed to parse certificate: {err}"))?;
    let now = time::OffsetDateTime::now_utc();
    let validity = cert.validity();
    if now < validity.not_before.to_datetime() {
        return Err("cached certificate is not valid yet".to_owned());
    }
    if now > validity.not_after.to_datetime() {
        return Err("cached certificate has expired".to_owned());
    }
    let names = cert
        .subject_alternative_name()
        .map_err(|err| format!("invalid subjectAltName extension: {err}"))?
        .map(|extension| extension.value.general_names.clone())
        .unwrap_or_default();
    for domain in domains {
        if !host_matches_san(&names, domain) {
            return Err(format!("cached certificate does not cover {domain:?}"));
        }
    }
    Ok(())
}

fn host_matches_san(names: &[GeneralName<'_>], domain: &str) -> bool {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if let Ok(ip) = domain.parse::<IpAddr>() {
        let raw = match ip {
            IpAddr::V4(ip) => ip.octets().to_vec(),
            IpAddr::V6(ip) => ip.octets().to_vec(),
        };
        return names
            .iter()
            .any(|name| matches!(name, GeneralName::IPAddress(bytes) if *bytes == raw.as_slice()));
    }
    names.iter().any(|name| match name {
        GeneralName::DNSName(pattern) => dns_name_matches(pattern, &domain),
        _ => false,
    })
}

fn dns_name_matches(pattern: &str, domain: &str) -> bool {
    let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if let Some(suffix) = pattern.strip_prefix("*.") {
        return domain
            .split_once('.')
            .is_some_and(|(label, rest)| !label.is_empty() && rest == suffix);
    }
    pattern == domain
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

    // The same directory holds native rustls-acme entries and, for
    // interoperability with PocketBase, Go `autocert.DirCache` entries.
    let cache_display = cache_dir.display().to_string();
    let cache = GoCompatibleDirCache::new(cache_dir, domains);
    let migration = cache.migration_report();
    tracing::info!(
        domains = %domains.join(","),
        cache = %cache_display,
        directory = %directory,
        reuses_go_cache = migration.reuses_existing_material(),
        reissues_certificate = migration.reissues_certificate(),
        "ACME certificate management enabled"
    );
    let state = AcmeConfig::new(domains)
        .directory(&directory)
        .cache(cache)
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

    // -- Go autocert.DirCache interoperability ------------------------------

    const TEST_ACME_DIRECTORY: &str = "https://acme.example.test/directory";

    /// Synthetic certificate/key material in both native and Go formats.
    struct SyntheticMaterial {
        key_pkcs8: Vec<u8>,
        cert_der: Vec<u8>,
        cert_pem: String,
        /// PKCS#8 key + chain, the rustls-acme cache content.
        native_pem: Vec<u8>,
        /// SEC1 `EC PRIVATE KEY` PEM, what Go's autocert cachePut writes.
        sec1_pem: String,
    }

    fn synthetic_material(domains: &[&str]) -> SyntheticMaterial {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::new(
            domains
                .iter()
                .map(|domain| (*domain).to_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(90);
        let cert = params.self_signed(&key).unwrap();

        let key_pkcs8 = key.serialize_der();
        let sec1_der = pkcs8_to_sec1_der(&key_pkcs8);
        let cert_pem = cert.pem();
        let native_pem = format!("{}\n{cert_pem}", key.serialize_pem()).into_bytes();

        SyntheticMaterial {
            key_pkcs8,
            cert_der: cert.der().to_vec(),
            cert_pem,
            native_pem,
            sec1_pem: encode_pem("EC PRIVATE KEY", &sec1_der),
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn der_take(input: &[u8], tag: u8) -> (&[u8], &[u8]) {
        assert_eq!(input[0], tag, "unexpected DER tag");
        let (length, header) = der_length(&input[1..]);
        let start = 1 + header;
        (&input[start..start + length], &input[start + length..])
    }

    fn der_length(input: &[u8]) -> (usize, usize) {
        if input[0] < 0x80 {
            return (usize::from(input[0]), 1);
        }
        let count = usize::from(input[0] & 0x7f);
        let mut length = 0usize;
        for byte in &input[1..1 + count] {
            length = (length << 8) | usize::from(*byte);
        }
        (length, 1 + count)
    }

    /// Extracts the SEC1 `ECPrivateKey` wrapped inside a PKCS#8 key.
    fn pkcs8_to_sec1_der(pkcs8: &[u8]) -> Vec<u8> {
        let (sequence, _) = der_take(pkcs8, 0x30);
        let (_, rest) = der_take(sequence, 0x02);
        let (_, rest) = der_take(rest, 0x30);
        let (sec1, _) = der_take(rest, 0x04);
        sec1.to_vec()
    }

    fn pem_key_and_chain(pem: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut key = None;
        let mut chain = Vec::new();
        for item in pem_items(pem).unwrap() {
            match item {
                Item::Pkcs8Key(item) => key = Some(item.secret_pkcs8_der().to_vec()),
                Item::X509Certificate(cert) => chain.push(cert.to_vec()),
                other => panic!("unexpected PEM item in native cache: {other:?}"),
            }
        }
        (key.expect("native PEM must start with a PKCS#8 key"), chain)
    }

    fn cache_entries_with_prefix(dir: &Path, prefix: &str) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(prefix))
            .collect()
    }

    fn remove_native_cache_entries(dir: &Path) {
        for name in cache_entries_with_prefix(dir, "cached_") {
            fs::remove_file(dir.join(name)).unwrap();
        }
    }

    #[test]
    fn acme_cache_round_trip_through_go_dir_cache_does_not_reissue() {
        let dir = tmpdir("acme-interop");
        let _ = fs::remove_dir_all(&dir);
        let domains = vec!["example.test".to_owned(), "www.example.test".to_owned()];
        let material = synthetic_material(&["example.test", "www.example.test"]);
        let runtime = runtime();

        let cache = GoCompatibleDirCache::new(dir.clone(), &domains);
        assert!(!cache.has_importable_certificate());
        assert!(!cache.has_importable_account());
        let before = cache.migration_report();
        assert_eq!(before.cert, GoCertAction::None);
        assert_eq!(before.account, GoAccountAction::None);
        assert!(!before.reissues_certificate());
        runtime
            .block_on(cache.store_cert(&domains, TEST_ACME_DIRECTORY, &material.native_pem))
            .unwrap();
        runtime
            .block_on(cache.store_account(&[], TEST_ACME_DIRECTORY, &material.key_pkcs8))
            .unwrap();

        // Every configured host gets a Go-format file named after the host,
        // holding the PKCS#8 key first and the chain after it, which Go's
        // autocert cacheGet accepts.
        for domain in &domains {
            let bytes = fs::read(dir.join(domain)).unwrap();
            assert_eq!(bytes, material.native_pem);
            let first = rustls_pemfile::read_one_from_slice(&bytes)
                .unwrap()
                .unwrap()
                .0;
            assert!(matches!(first, Item::Pkcs8Key(_)));
        }
        let account = fs::read(dir.join(GO_ACCOUNT_KEY_FILE)).unwrap();
        assert!(account.starts_with(b"-----BEGIN PRIVATE KEY-----"));

        // Only the Go-format files remain: this is the observable state after
        // running PocketBase over the same data directory.
        remove_native_cache_entries(&dir);

        let imported = GoCompatibleDirCache::new(dir.clone(), &domains);
        assert!(imported.has_importable_certificate());
        assert!(imported.has_importable_account());
        let report = imported.migration_report();
        assert!(report.reuses_existing_material());
        assert_eq!(report.cert, GoCertAction::Reuse(dir.join("example.test")));
        assert_eq!(
            report.account,
            GoAccountAction::Reuse(dir.join(GO_ACCOUNT_KEY_FILE))
        );
        let loaded = runtime
            .block_on(imported.load_cert(&domains, TEST_ACME_DIRECTORY))
            .unwrap()
            .expect("the Go cache certificate must load without re-issuance");
        assert_eq!(
            pem_key_and_chain(&loaded),
            (material.key_pkcs8.clone(), vec![material.cert_der.clone()])
        );
        let loaded_account = runtime
            .block_on(imported.load_account(&[], TEST_ACME_DIRECTORY))
            .unwrap()
            .expect("the Go cache account key must load without re-registration");
        assert_eq!(loaded_account, material.key_pkcs8);

        // The import is persisted, so later restarts hit the native entry.
        assert!(!cache_entries_with_prefix(&dir, "cached_cert_").is_empty());
        assert!(!cache_entries_with_prefix(&dir, "cached_account_").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imports_go_style_sec1_certificate_and_reports_incompatible_cache() {
        let dir = tmpdir("acme-go-sec1");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let domains = vec!["example.test".to_owned(), "www.example.test".to_owned()];
        let material = synthetic_material(&["example.test", "www.example.test"]);
        // Go writes `EC PRIVATE KEY` (SEC1) followed by the chain.
        let go_pem = format!("{}\n{}", material.sec1_pem, material.cert_pem);
        fs::write(dir.join("example.test"), go_pem.as_bytes()).unwrap();

        let runtime = runtime();
        let cache = GoCompatibleDirCache::new(dir.clone(), &domains);
        assert!(cache.has_importable_certificate());
        let loaded = runtime
            .block_on(cache.load_cert(&domains, TEST_ACME_DIRECTORY))
            .unwrap()
            .expect("a SEC1 Go cache entry must be converted and imported");
        assert_eq!(
            pem_key_and_chain(&loaded),
            (material.key_pkcs8.clone(), vec![material.cert_der.clone()])
        );
        let _ = fs::remove_dir_all(&dir);

        // A Go cache with a single-host certificate cannot cover the implicit
        // `www.` host: detection must reject it and say why.
        let other = tmpdir("acme-go-single-host");
        let _ = fs::remove_dir_all(&other);
        fs::create_dir_all(&other).unwrap();
        let single = synthetic_material(&["example.test"]);
        fs::write(other.join("example.test"), single.native_pem).unwrap();
        fs::write(other.join(GO_ACCOUNT_KEY_FILE), b"not a PEM key").unwrap();

        let cache = GoCompatibleDirCache::new(other.clone(), &domains);
        assert!(!cache.has_importable_certificate());
        assert!(!cache.has_importable_account());
        match &cache.cert {
            GoCertScan::Unusable { files, reason } => {
                assert_eq!(files.len(), 1);
                assert!(
                    reason.contains("does not cover"),
                    "unexpected reason: {reason}"
                );
                assert!(
                    reason.contains(GO_PER_HOST_REISSUE_REASON),
                    "the re-issuance reason must be explicit: {reason}"
                );
            }
            other => panic!("expected an unusable Go cache, got {other:?}"),
        }
        assert!(
            runtime
                .block_on(cache.load_cert(&domains, TEST_ACME_DIRECTORY))
                .unwrap()
                .is_none(),
            "an incomplete Go cache must not be served for every host"
        );
        let _ = fs::remove_dir_all(&other);
    }

    #[test]
    fn per_host_go_cache_is_explicitly_reissued_and_becomes_compatible() {
        // The normal PocketBase cache layout: autocert writes one file per SNI
        // host, each containing that host's single-host certificate and key.
        let dir = tmpdir("acme-go-per-host");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let domains = vec!["example.test".to_owned(), "www.example.test".to_owned()];
        let bare = synthetic_material(&["example.test"]);
        let www = synthetic_material(&["www.example.test"]);
        fs::write(dir.join("example.test"), &bare.native_pem).unwrap();
        fs::write(dir.join("www.example.test"), &www.native_pem).unwrap();
        // PocketBase's account key is host-independent and still importable.
        fs::write(
            dir.join(GO_ACCOUNT_KEY_FILE),
            encode_pem("PRIVATE KEY", &bare.key_pkcs8),
        )
        .unwrap();

        let runtime = runtime();
        let cache = GoCompatibleDirCache::new(dir.clone(), &domains);
        let report = cache.migration_report();
        assert!(
            report.reissues_certificate(),
            "per-host PocketBase certificates cannot be merged into one multi-host entry"
        );
        assert!(!report.reuses_existing_material());
        match &report.cert {
            GoCertAction::Reissue { files, reason } => {
                assert_eq!(files.len(), 2, "both per-host files must be reported");
                assert!(
                    reason.contains("does not cover"),
                    "each single-host certificate must be described: {reason}"
                );
                assert!(
                    reason.contains(GO_PER_HOST_REISSUE_REASON),
                    "the explicit re-issuance reason must be reported: {reason}"
                );
            }
            other => panic!("expected an explicit re-issue decision, got {other:?}"),
        }
        assert_eq!(
            report.account,
            GoAccountAction::Reuse(dir.join(GO_ACCOUNT_KEY_FILE)),
            "the host-independent account key must still be imported"
        );
        assert!(
            runtime
                .block_on(cache.load_cert(&domains, TEST_ACME_DIRECTORY))
                .unwrap()
                .is_none(),
            "the per-host entries must not be served as the multi-host certificate"
        );

        // The explicit re-issuance closes the loop: after storing the new
        // multi-host certificate the cache is readable in both formats again,
        // and a restart decides to reuse it instead of re-issuing.
        let issued = synthetic_material(&["example.test", "www.example.test"]);
        runtime
            .block_on(cache.store_cert(&domains, TEST_ACME_DIRECTORY, &issued.native_pem))
            .unwrap();
        remove_native_cache_entries(&dir);
        let restarted = GoCompatibleDirCache::new(dir.clone(), &domains);
        let report = restarted.migration_report();
        assert!(report.reuses_existing_material());
        assert!(!report.reissues_certificate());
        assert_eq!(report.cert, GoCertAction::Reuse(dir.join("example.test")));
        for domain in &domains {
            // Every Go-format file now holds the same multi-host certificate.
            assert_eq!(fs::read(dir.join(domain)).unwrap(), issued.native_pem);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn go_cache_file_names_and_san_matching_are_safe() {
        assert!(go_cache_file_name("example.test").is_some());
        assert!(go_cache_file_name("www.example.test").is_some());
        assert!(go_cache_file_name("../../etc/passwd").is_none());
        assert!(go_cache_file_name("..").is_none());
        assert!(go_cache_file_name("example.test/other").is_none());

        assert!(dns_name_matches("*.example.test", "www.example.test"));
        assert!(!dns_name_matches("*.example.test", "example.test"));
        assert!(!dns_name_matches("*.example.test", "a.b.example.test"));
        assert!(dns_name_matches("example.test", "EXAMPLE.test."));
    }
}
