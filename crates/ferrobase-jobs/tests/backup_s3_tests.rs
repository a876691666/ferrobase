//! S3-backed backup storage tests against an in-process mock S3 HTTP server.
//!
//! No real AWS (or MinIO) instance is involved: the mock speaks enough of the
//! S3 REST protocol (`PUT`/`GET`/`HEAD`/`DELETE` objects plus a paginated
//! `ListObjectsV2` page) for `ferrobase_files::S3Client`. It records every
//! request so the tests can assert PocketBase's key layout (keys at the bucket
//! root) and content type (`application/zip`).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat, Utc};
use ferrobase_jobs::JobsError;
use ferrobase_jobs::backup::{
    AUTO_BACKUP_NAME_PREFIX, BackupActivity, BackupManager, RestoreOptions, S3BackupConfig,
};
use tempfile::TempDir;

const BUCKET: &str = "test-bucket";

// ---------------------------------------------------------------------------
// Mock S3 server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Object {
    data: Vec<u8>,
    content_type: String,
    metadata: BTreeMap<String, String>,
    modified: SystemTime,
}

#[derive(Debug, Clone)]
struct Request {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    fn query(&self) -> &str {
        self.target
            .split_once('?')
            .map(|(_, query)| query)
            .unwrap_or("")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

struct MockS3 {
    endpoint: String,
    objects: Arc<Mutex<BTreeMap<String, Object>>>,
    requests: Arc<Mutex<Vec<Request>>>,
    fail: Arc<AtomicBool>,
    fail_gets: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for MockS3 {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl MockS3 {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock s3");
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();

        let objects = Arc::new(Mutex::new(BTreeMap::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let fail_gets = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_objects = Arc::clone(&objects);
        let thread_requests = Arc::clone(&requests);
        let thread_fail = Arc::clone(&fail);
        let thread_fail_gets = Arc::clone(&fail_gets);
        let thread_stop = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).ok();
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                        if let Some(request) = read_request(&mut socket) {
                            let failed = thread_fail.load(Ordering::Relaxed);
                            let fail_get = thread_fail_gets.load(Ordering::Relaxed);
                            thread_requests.lock().unwrap().push(request.clone());
                            let response = if failed {
                                error_response(500, "InternalError", "boom")
                            } else {
                                route(&request, &thread_objects, fail_get)
                            };
                            write_response(&mut socket, response);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            endpoint,
            objects,
            requests,
            fail,
            fail_gets,
            stop,
            handle: Some(handle),
        }
    }

    fn config(&self) -> S3BackupConfig {
        S3BackupConfig {
            bucket: BUCKET.to_owned(),
            region: "us-east-1".to_owned(),
            endpoint: self.endpoint.clone(),
            access_key: "key".to_owned(),
            secret: "secret".to_owned(),
            force_path_style: true,
        }
    }

    fn fail_requests(&self) {
        self.fail.store(true, Ordering::Relaxed);
    }

    /// Fails only `GET Object` (downloads); `HEAD`/listing keep working so the
    /// existence check succeeds and the failure happens in the background
    /// download, like a real S3 outage mid-restore.
    fn fail_gets(&self) {
        self.fail_gets.store(true, Ordering::Relaxed);
    }

    fn put(&self, key: &str, data: &[u8], modified: SystemTime) {
        self.objects.lock().unwrap().insert(
            key.to_owned(),
            Object {
                data: data.to_vec(),
                content_type: "application/zip".to_owned(),
                metadata: BTreeMap::new(),
                modified,
            },
        );
    }

    fn object(&self, key: &str) -> Option<Object> {
        self.objects.lock().unwrap().get(key).cloned()
    }

    fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn read_request(socket: &mut TcpStream) -> Option<Request> {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    let header_end = loop {
        let read = socket.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
    };

    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default().to_owned();
    let target = request_line.next().unwrap_or_default().to_owned();

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = socket.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(content_length);

    Some(Request {
        method,
        target,
        headers,
        body,
    })
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Explicit `Content-Length` (needed by `HEAD`, whose body is empty).
    content_length: Option<usize>,
}

impl Response {
    fn new(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
            content_length: None,
        }
    }

    fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    fn with_content_length(mut self, length: usize) -> Self {
        self.content_length = Some(length);
        self
    }
}

fn write_response(socket: &mut TcpStream, response: Response) {
    let reason = match response.status {
        200 => "OK",
        204 => "No Content",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let content_length = response.content_length.unwrap_or(response.body.len());
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Length: {content_length}\r\nConnection: close\r\n",
        response.status
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = socket.write_all(head.as_bytes());
    let _ = socket.write_all(&response.body);
    let _ = socket.flush();
}

fn error_response(status: u16, code: &str, message: &str) -> Response {
    let body = format!("<Error><Code>{code}</Code><Message>{message}</Message></Error>");
    Response::new(status, body.into_bytes()).with_headers(vec![(
        "content-type".to_owned(),
        "application/xml".to_owned(),
    )])
}

fn route(
    request: &Request,
    objects: &Arc<Mutex<BTreeMap<String, Object>>>,
    fail_get_objects: bool,
) -> Response {
    let path = request.path();
    let bucket_path = format!("/{BUCKET}");

    if path != bucket_path && !path.starts_with(&format!("{bucket_path}/")) {
        return error_response(404, "NoSuchBucket", "unknown bucket");
    }

    let key = path
        .strip_prefix(&format!("{bucket_path}/"))
        .map(ferrobase_files::s3::percent_decode)
        .unwrap_or_default();

    match request.method.as_str() {
        "PUT" if !key.is_empty() => {
            let content_type = request
                .header("content-type")
                .unwrap_or("application/octet-stream")
                .to_owned();
            let mut metadata = BTreeMap::new();
            for (name, value) in &request.headers {
                if let Some(name) = name.strip_prefix("x-amz-meta-") {
                    metadata.insert(
                        ferrobase_files::s3::percent_decode(name),
                        ferrobase_files::s3::percent_decode(value),
                    );
                }
            }
            objects.lock().unwrap().insert(
                key,
                Object {
                    data: request.body.clone(),
                    content_type,
                    metadata,
                    modified: SystemTime::now(),
                },
            );
            Response::new(200, Vec::new())
        }
        "GET" if key.is_empty() => {
            let prefix = query_value(request.query(), "prefix").unwrap_or_default();
            let mut contents = String::new();
            let mut lock = objects.lock().unwrap();
            let mut entries: Vec<_> = lock
                .iter_mut()
                .filter(|(key, _)| key.starts_with(prefix.as_str()))
                .collect();
            entries.sort_by_key(|(a, _)| *a);
            for (key, object) in entries {
                let modified: DateTime<Utc> = object.modified.into();
                contents.push_str(&format!(
                    "<Contents><Key>{}</Key><LastModified>{}</LastModified><Size>{}</Size><ETag>\"etag\"</ETag></Contents>",
                    xml_escape(key),
                    modified.to_rfc3339_opts(SecondsFormat::Millis, true),
                    object.data.len()
                ));
            }
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>{BUCKET}</Name><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
            );
            Response::new(200, body.into_bytes()).with_headers(vec![(
                "content-type".to_owned(),
                "application/xml".to_owned(),
            )])
        }
        "GET" | "HEAD" => {
            if fail_get_objects && request.method == "GET" {
                return error_response(500, "InternalError", "download failed");
            }
            let Some(object) = objects.lock().unwrap().get(&key).cloned() else {
                return error_response(404, "NoSuchKey", "missing key");
            };
            let modified: DateTime<Utc> = object.modified.into();
            let mut headers = vec![
                ("content-type".to_owned(), object.content_type.clone()),
                (
                    "last-modified".to_owned(),
                    modified.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
                ),
                ("etag".to_owned(), "\"etag\"".to_owned()),
            ];
            for (name, value) in &object.metadata {
                headers.push((
                    format!("x-amz-meta-{name}"),
                    ferrobase_files::s3::percent_decode(value),
                ));
            }
            let size = object.data.len();
            let body = if request.method == "HEAD" {
                Vec::new()
            } else {
                object.data
            };
            Response::new(200, body)
                .with_headers(headers)
                .with_content_length(size)
        }
        "DELETE" if !key.is_empty() => {
            objects.lock().unwrap().remove(&key);
            Response::new(204, Vec::new())
        }
        _ => error_response(400, "InvalidRequest", "unsupported request"),
    }
}

fn query_value(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| ferrobase_files::s3::percent_decode(value))
    })
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn sample_data_dir() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("storage/abc123")).unwrap();
    std::fs::write(temp.path().join("data.db"), b"sqlite-ish").unwrap();
    std::fs::write(temp.path().join("storage/abc123/photo.png"), b"png-bytes").unwrap();
    temp
}

fn manager(data_dir: &Path, server: &MockS3) -> BackupManager {
    BackupManager::new(data_dir)
        .with_app_name("Acme")
        .with_s3(server.config())
        .expect("s3 backup manager")
}

fn zip_entry_names(data: &[u8]) -> Vec<String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(data.to_vec())).unwrap();
    (0..archive.len())
        .map(|index| archive.by_index(index).unwrap().name().to_string())
        .collect()
}

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn temp_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect()
}

fn has_prefix(names: &[String], prefix: &str) -> bool {
    names.iter().any(|name| name.starts_with(prefix))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn create_uploads_archive_to_the_bucket_root_with_zip_content_type() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);

    let info = manager
        .create(Some("pb_backup_acme_20260102030405.zip"))
        .unwrap();
    assert_eq!(info.key, "pb_backup_acme_20260102030405.zip");

    // The archive is at the bucket root (S3 key == backup name, no prefix).
    assert_eq!(server.keys(), vec!["pb_backup_acme_20260102030405.zip"]);
    let object = server.object("pb_backup_acme_20260102030405.zip").unwrap();
    assert_eq!(object.content_type, "application/zip");
    assert_eq!(
        object.metadata.get("original-filename").map(String::as_str),
        Some("pb_backup_acme_20260102030405.zip")
    );

    // The uploaded bytes are the same zip layout as the local manager.
    let names = zip_entry_names(&object.data);
    assert!(names.contains(&"data.db".to_string()), "{names:?}");
    assert!(
        names.contains(&"storage/abc123/photo.png".to_string()),
        "{names:?}"
    );

    // No local backups directory was created for the S3 destination.
    assert!(!temp.path().join("backups").exists());

    // The PUT went to /<bucket>/<key> (path style) with the zip content type.
    let puts: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|request| request.method == "PUT")
        .collect();
    assert_eq!(puts.len(), 1);
    assert_eq!(
        puts[0].path(),
        format!("/{BUCKET}/pb_backup_acme_20260102030405.zip")
    );
    assert_eq!(puts[0].header("content-type"), Some("application/zip"));

    // Auto-generated names keep PocketBase's prefix and land at the root too.
    let info = manager.create(None).unwrap();
    assert!(info.key.starts_with("pb_backup_acme_"), "{}", info.key);
    assert!(server.object(&info.key).is_some());
}

#[test]
fn list_stat_download_and_exists_use_the_s3_bucket() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    server.put(
        "pb_backup_acme_20260101000000.zip",
        b"first",
        at(1_767_225_600),
    );
    server.put(
        "pb_backup_acme_20260102000000.zip",
        b"second!",
        at(1_767_312_000),
    );
    let manager = manager(temp.path(), &server);

    let files = manager.list().unwrap();
    let keys: Vec<_> = files.iter().map(|info| info.key.as_str()).collect();
    assert_eq!(
        keys,
        vec![
            "pb_backup_acme_20260101000000.zip",
            "pb_backup_acme_20260102000000.zip"
        ]
    );
    assert_eq!(files[0].size, 5);
    assert_eq!(files[1].size, 7);
    // LastModified is parsed from the ListObjectsV2 response.
    assert_eq!(
        files[0].modified.timestamp(),
        DateTime::<Utc>::from(at(1_767_225_600)).timestamp()
    );

    let stat = manager.stat("pb_backup_acme_20260101000000.zip").unwrap();
    assert_eq!(stat.size, 5);
    assert_eq!(stat.key, "pb_backup_acme_20260101000000.zip");
    assert!(manager.exists("pb_backup_acme_20260101000000.zip"));
    assert!(!manager.exists("missing.zip"));

    assert_eq!(
        manager
            .download("pb_backup_acme_20260101000000.zip")
            .unwrap(),
        b"first"
    );
    assert!(matches!(
        manager.download("missing.zip"),
        Err(JobsError::BackupNotFound(_))
    ));
    assert!(matches!(
        manager.stat("missing.zip"),
        Err(JobsError::BackupNotFound(_))
    ));

    // Prefix listing (used by the auto-backup retention).
    let auto = manager.list_with_prefix("@auto_pb_backup_").unwrap();
    assert!(auto.is_empty());
}

#[test]
fn upload_stores_the_original_name_and_content_type() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);

    let info = manager
        .upload("uploaded_backup.zip", b"PK\x05\x06")
        .unwrap();
    assert_eq!(info.key, "uploaded_backup.zip");
    assert_eq!(info.size, 4);

    let object = server.object("uploaded_backup.zip").unwrap();
    assert_eq!(object.content_type, "application/zip");
    assert_eq!(object.data, b"PK\x05\x06");
    assert_eq!(
        object.metadata.get("original-filename").map(String::as_str),
        Some("uploaded_backup.zip")
    );
}

#[test]
fn delete_removes_the_s3_object_and_is_idempotent() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);

    manager.upload("one.zip", b"one").unwrap();
    manager.delete("one.zip").unwrap();
    assert!(server.object("one.zip").is_none());

    // S3 DELETE is idempotent; a missing key is not an error (unlike local).
    manager.delete("one.zip").unwrap();

    let local = BackupManager::new(temp.path());
    assert!(matches!(
        local.delete("one.zip"),
        Err(JobsError::BackupNotFound(_))
    ));
}

#[test]
fn auto_backup_retention_prunes_the_oldest_s3_objects() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);

    // Four automatic backups with increasing LastModified + a manual one.
    let seeded: Vec<String> = (1u64..=4u64)
        .map(|index| {
            let key = format!("{AUTO_BACKUP_NAME_PREFIX}acme_2026010100000{index}.zip");
            server.put(&key, b"data", at(1_767_225_600 + index * 60));
            key
        })
        .collect();
    server.put("manual.zip", b"keep", at(1_767_225_600));

    let mut deleted = manager.prune_auto_backups(2).unwrap();
    deleted.sort();
    assert_eq!(deleted, vec![seeded[0].clone(), seeded[1].clone()]);

    let remaining: Vec<_> = manager
        .list_with_prefix(AUTO_BACKUP_NAME_PREFIX)
        .unwrap()
        .into_iter()
        .map(|info| info.key)
        .collect();
    assert_eq!(remaining, vec![seeded[2].clone(), seeded[3].clone()]);

    // Manual backups are not part of the retention.
    assert!(server.object("manual.zip").is_some());

    // CronMaxKeep = 0 means "no limit" in PocketBase.
    assert!(manager.prune_auto_backups(0).unwrap().is_empty());
    assert_eq!(
        remaining.len(),
        manager
            .list_with_prefix(AUTO_BACKUP_NAME_PREFIX)
            .unwrap()
            .len()
    );
}

#[test]
fn s3_failures_are_reported_as_storage_errors() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);
    server.fail_requests();

    let error = manager.list().unwrap_err();
    assert!(
        matches!(error, JobsError::BackupStorage(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(error.kind(), "backup_storage");
}

#[test]
fn s3_restore_downloads_then_swaps_the_data_directory() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);

    manager.create(Some("t1.zip")).unwrap();
    assert!(server.object("t1.zip").is_some());

    // Mutate the live data directory after the backup was taken.
    std::fs::write(temp.path().join("data.db"), b"mutated").unwrap();
    std::fs::write(temp.path().join("storage/new.txt"), b"new").unwrap();
    std::fs::remove_file(temp.path().join("storage/abc123/photo.png")).unwrap();

    let report = manager.restore("t1.zip").unwrap();
    assert_eq!(report.backup, "t1.zip");
    assert!(
        report.files_restored >= 2,
        "files: {}",
        report.files_restored
    );

    // The archive content replaced the live files.
    assert_eq!(
        std::fs::read(temp.path().join("data.db")).unwrap(),
        b"sqlite-ish"
    );
    assert_eq!(
        std::fs::read(temp.path().join("storage/abc123/photo.png")).unwrap(),
        b"png-bytes"
    );
    assert!(!temp.path().join("storage/new.txt").exists());

    // The previous state is kept for rollback and the S3 archive is untouched.
    let old_data_dir = report.old_data_dir.expect("old data dir");
    assert_eq!(
        std::fs::read(old_data_dir.join("data.db")).unwrap(),
        b"mutated"
    );
    assert!(server.object("t1.zip").is_some());

    // The streamed temporary archive was removed on success.
    let leftovers = temp_names(&manager.temp_dir());
    assert!(
        has_prefix(&leftovers, "old_pb_data_"),
        "missing rollback dir: {leftovers:?}"
    );
    assert!(
        !has_prefix(&leftovers, "pb_restore_zip_"),
        "temporary archive not removed: {leftovers:?}"
    );

    // The archive was fetched with `GET Object` from the bucket root.
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.method == "GET"
                && request.path() == format!("/{BUCKET}/t1.zip")),
        "no GET Object request recorded"
    );

    // Local managers keep the local restore path.
    let local = BackupManager::new(temp.path());
    assert!(matches!(
        local.restore("missing.zip"),
        Err(JobsError::BackupNotFound(_))
    ));
}

#[test]
fn s3_restore_missing_key_uses_s3_stat_and_validates_like_list_delete() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);

    // A missing S3 object is BackupNotFound (the API turns it into Go's 400).
    assert!(matches!(
        manager.restore("missing.zip"),
        Err(JobsError::BackupNotFound(key)) if key == "missing.zip"
    ));

    // Traversal keys are rejected by the same validator list/delete use,
    // before any S3 request or local path is touched.
    for invalid in ["../evil.zip", "sub/a.zip", "a\\b.zip", ".."] {
        assert!(matches!(
            manager.restore(invalid),
            Err(JobsError::InvalidBackupName(_, _))
        ));
        assert!(!manager.exists(invalid));
    }

    // No temp download directory/file was created for any failure above.
    assert!(!manager.temp_dir().exists());
    assert_eq!(server.keys(), Vec::<String>::new());
}

#[test]
fn s3_restore_download_failure_keeps_live_data_and_cleans_up() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);
    manager.create(Some("t1.zip")).unwrap();

    // The existence check (HEAD) still succeeds, but the archive download
    // fails: exactly the case the API must turn into a background error.
    std::fs::write(temp.path().join("data.db"), b"mutated").unwrap();
    server.fail_gets();

    let error = manager.restore("t1.zip").unwrap_err();
    assert!(
        matches!(error, JobsError::BackupStorage(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(error.kind(), "backup_storage");

    // Nothing was moved: the live data directory is intact.
    assert_eq!(
        std::fs::read(temp.path().join("data.db")).unwrap(),
        b"mutated"
    );
    assert!(
        temp.path().join("storage/abc123/photo.png").is_file(),
        "live files must not be touched by a failed download"
    );

    let leftovers = temp_names(&manager.temp_dir());
    assert!(
        !has_prefix(&leftovers, "pb_restore_zip_"),
        "partial archive not removed: {leftovers:?}"
    );
    assert!(
        !has_prefix(&leftovers, "old_pb_data_"),
        "the data directory was swapped despite the download failure: {leftovers:?}"
    );
}

#[test]
fn s3_restore_rejects_an_archive_above_the_download_limit() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);
    manager.create(Some("t1.zip")).unwrap();

    let options = RestoreOptions {
        max_download_bytes: 16,
        ..RestoreOptions::default()
    };
    let error = manager.restore_with("t1.zip", &options).unwrap_err();
    assert!(
        matches!(error, JobsError::BackupStorage(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("exceeds"),
        "unexpected message: {error}"
    );

    // The live data and its files are untouched; no temp archive was created.
    assert_eq!(
        std::fs::read(temp.path().join("data.db")).unwrap(),
        b"sqlite-ish"
    );
    assert!(temp_names(&manager.temp_dir()).is_empty());
}

#[test]
fn s3_restore_zero_download_limit_means_unlimited() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);
    manager.create(Some("t1.zip")).unwrap();

    let options = RestoreOptions {
        max_download_bytes: 0,
        ..RestoreOptions::default()
    };
    let report = manager.restore_with("t1.zip", &options).expect("restore");
    assert_eq!(report.backup, "t1.zip");
    assert_eq!(
        std::fs::read(temp.path().join("data.db")).unwrap(),
        b"sqlite-ish"
    );
}

#[test]
fn s3_restore_uses_the_manager_configured_download_limit() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let manager = manager(temp.path(), &server);
    assert_eq!(
        manager.restore_options().max_download_bytes,
        ferrobase_jobs::backup::MAX_BACKUP_DOWNLOAD_BYTES,
        "the default restore cap must stay at PocketBase's 20 GiB allowance"
    );

    manager.create(Some("t1.zip")).unwrap();

    // The manager-level option is what the API wires from its runtime config;
    // the convenience `restore` entry point must honour it without any
    // per-call `RestoreOptions`.
    let error = manager
        .clone()
        .with_restore_options(RestoreOptions {
            max_download_bytes: 16,
            ..RestoreOptions::default()
        })
        .restore("t1.zip")
        .unwrap_err();
    assert!(
        matches!(error, JobsError::BackupStorage(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("exceeds"),
        "unexpected message: {error}"
    );

    // The pre-check runs before the download, so the live data is untouched
    // and no temporary archive exists.
    assert_eq!(
        std::fs::read(temp.path().join("data.db")).unwrap(),
        b"sqlite-ish"
    );
    assert!(temp_names(&manager.temp_dir()).is_empty());
}

#[test]
fn s3_restore_respects_the_shared_operation_slot() {
    let temp = sample_data_dir();
    let server = MockS3::start();
    let activity = BackupActivity::new();
    let api = BackupManager::new(temp.path())
        .with_activity(activity.clone())
        .with_s3(server.config())
        .expect("s3 backup manager");
    let cron = BackupManager::new(temp.path()).with_activity(activity);

    api.create(Some("t1.zip")).unwrap();

    let guard = api.begin_operation("t1.zip").unwrap();
    assert_eq!(cron.active_operation().as_deref(), Some("t1.zip"));
    assert!(matches!(
        cron.restore("t1.zip"),
        Err(JobsError::Busy(name)) if name == "t1.zip"
    ));

    // `restore_reserved` uses the slot the API already reserved.
    std::fs::write(temp.path().join("data.db"), b"mutated").unwrap();
    let report = api.restore_reserved("t1.zip").unwrap();
    assert_eq!(report.backup, "t1.zip");
    assert_eq!(
        std::fs::read(temp.path().join("data.db")).unwrap(),
        b"sqlite-ish"
    );

    drop(guard);
    assert!(cron.active_operation().is_none());
}

#[test]
fn invalid_s3_configuration_is_rejected_at_construction() {
    let temp = sample_data_dir();
    let error = BackupManager::new(temp.path())
        .with_s3(S3BackupConfig {
            bucket: String::new(),
            ..S3BackupConfig::default()
        })
        .unwrap_err();
    assert!(
        matches!(error, JobsError::BackupStorage(_)),
        "unexpected error: {error:?}"
    );
}
