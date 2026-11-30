//! Memory-bound streaming download tests.
//!
//! These exercise the real router over a real data directory. The test binary
//! installs a counting global allocator and measures the *live* bytes across a
//! download, so a regression that buffers the file (the old
//! `Storage::read`-then-slice behavior) fails the ceiling instead of merely
//! being slow.
//!
//! The file is deliberately large (50 MiB) so a buffered implementation is
//! impossible to miss: 50 MiB is added to the live-byte count in one
//! allocation. Streaming from the local file handle only keeps a 64 KiB read
//! buffer plus a small bounded channel resident.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use ferrobase_api::router;
use ferrobase_core::{App, Config};
use ferrobase_files::{SaveOptions, Storage, Upload};
use ferrobase_schema::quote_identifier;
use http_body::Body as _;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// Counting allocator: tracks live bytes and their peak.
// ---------------------------------------------------------------------------

struct CountingAllocator;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn add_live(bytes: usize) {
    let current = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
    let mut peak = PEAK.load(Ordering::Relaxed);
    while current > peak {
        match PEAK.compare_exchange_weak(peak, current, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => peak = observed,
        }
    }
}

fn sub_live(bytes: usize) {
    CURRENT.fetch_sub(bytes, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            add_live(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            add_live(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        sub_live(layout.size());
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            if new_size >= layout.size() {
                add_live(new_size - layout.size());
            } else {
                sub_live(layout.size() - new_size);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Snapshots the live bytes and resets the peak to that baseline.
fn reset_peak() -> usize {
    let baseline = CURRENT.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    baseline
}

fn peak_delta(baseline: usize) -> usize {
    PEAK.load(Ordering::Relaxed).saturating_sub(baseline)
}

// ---------------------------------------------------------------------------
// Test fixture
// ---------------------------------------------------------------------------

const RECORD_ID: &str = "rec_stream_0000001";
const SMALL_RECORD_ID: &str = "rec_stream_0000002";
const BIG_SIZE: usize = 50 * 1024 * 1024;
const SMALL_SIZE: usize = 10 * 1024 * 1024;

fn unique_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "ferrobase-stream-{label}-{}-{nanos}",
        std::process::id()
    ))
}

async fn start_server() -> (Arc<App>, Router, PathBuf) {
    let data_dir = unique_dir("download");
    let config = Config::new(&data_dir, "127.0.0.1:0".parse().unwrap(), true);
    let mut app = App::new(config);
    app.bootstrap().await.expect("bootstrap");
    let app = Arc::new(app);

    let mut collection = ferrobase_schema::Collection::new_base("docs");
    let mut field = ferrobase_schema::Field::file("doc", 0);
    field = field.with_option("maxSelect", json!(1));
    collection.add_field(field);
    // `null` rules are superuser-only; an empty string is public like the
    // fixtures in the unit tests.
    collection.view_rule = Some(String::new());
    app.save_collection(&mut collection, None)
        .await
        .expect("save collection");

    let router = router(Arc::clone(&app));
    (app, router, data_dir)
}

/// Writes `size` patterned bytes into the record's file slot and inserts the
/// row that points at it.
async fn seed_file(
    app: &App,
    data_dir: &Path,
    record_id: &'static str,
    name: &str,
    size: usize,
) -> String {
    let collection = app.collection("docs").expect("collection");
    let storage = Storage::local(data_dir).expect("storage");
    let bytes: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
    let stored = storage
        .save(
            &collection.id,
            record_id,
            Upload::new(bytes, name),
            &SaveOptions::unlimited(),
        )
        .expect("save file");

    let table = quote_identifier(&collection.name);
    let sql = format!("INSERT INTO {table} (`id`, `doc`) VALUES (?1, ?2)");
    let filename = stored.name.clone();
    app.db()
        .with_write(move |conn| conn.execute(&sql, rusqlite::params![record_id, filename]))
        .await
        .expect("insert record");
    stored.name
}

async fn get(router: &Router, uri: &str, headers: &[(&str, &str)]) -> axum::response::Response {
    let mut builder = Request::builder().method(Method::GET).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .expect("request")
}

fn header_value<'a>(
    response: &'a axum::response::Response,
    name: axum::http::HeaderName,
) -> &'a str {
    response
        .headers()
        .get(&name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

/// Drains a body frame by frame (never collecting it) and returns the total
/// byte count plus the first and last bytes observed.
async fn drain(body: Body) -> (usize, Vec<u8>, Vec<u8>) {
    let mut body = body;
    let mut total = 0usize;
    let mut first = Vec::new();
    let mut last = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.expect("body frame");
        if let Some(data) = frame.data_ref() {
            if first.len() < 16 {
                let take = (16 - first.len()).min(data.len());
                first.extend_from_slice(&data[..take]);
            }
            let take = 16.min(data.len());
            last.extend_from_slice(&data[data.len() - take..]);
            if last.len() > 16 {
                let excess = last.len() - 16;
                last.drain(..excess);
            }
            total += data.len();
        }
    }
    (total, first, last)
}

fn expected_byte(offset: usize) -> u8 {
    (offset % 251) as u8
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_stream_with_bounded_memory() {
    let (app, router, data_dir) = start_server().await;

    // Sanity-check the instrumentation before trusting it: a 16 MiB probe must
    // show up in the live-byte peak.
    let baseline = reset_peak();
    let probe = vec![0u8; 16 * 1024 * 1024];
    let probe_peak = peak_delta(baseline);
    drop(probe);
    assert!(
        probe_peak >= 16 * 1024 * 1024,
        "counting allocator is not measuring live bytes (probe peak {probe_peak})"
    );

    let big = seed_file(&app, &data_dir, RECORD_ID, "big.bin", BIG_SIZE).await;
    let base_uri = format!("/api/files/docs/{RECORD_ID}/{big}");

    // Warm the router/storage lazily-created state (settings cache, request
    // logger task, ...) so the measured section only covers the download.
    let warmup = get(&router, &base_uri, &[]).await;
    assert_eq!(warmup.status(), StatusCode::OK);
    let (warm_total, _, _) = drain(warmup.into_body()).await;
    assert_eq!(warm_total, BIG_SIZE);

    // --- full GET: must stream, not buffer -------------------------------
    let baseline = reset_peak();
    let response = get(&router, &base_uri, &[]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_value(&response, header::CONTENT_LENGTH),
        BIG_SIZE.to_string()
    );
    // A buffered body (`Body::from(Vec<u8>)`) has an exact size hint; the
    // streaming reader has none. This is the direct "reader path" assertion.
    assert!(
        response.body().size_hint().exact().is_none(),
        "a 50 MiB download must be streamed from the file, not buffered"
    );
    let (total, first, last) = drain(response.into_body()).await;
    let peak = peak_delta(baseline);
    assert_eq!(total, BIG_SIZE);
    assert_eq!(first, (0..16).map(expected_byte).collect::<Vec<_>>());
    assert_eq!(
        last,
        ((BIG_SIZE - 16)..BIG_SIZE)
            .map(expected_byte)
            .collect::<Vec<_>>()
    );
    assert!(
        peak < 8 * 1024 * 1024,
        "50 MiB full GET kept {peak} live bytes; expected a streaming (<8 MiB) reader"
    );

    // --- HEAD: metadata only, no body ------------------------------------
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri(&base_uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_value(&response, header::CONTENT_LENGTH),
        BIG_SIZE.to_string()
    );
    let (head_total, _, _) = drain(response.into_body()).await;
    assert_eq!(head_total, 0);

    // --- 304: no body, no representation read ----------------------------
    let last_modified = {
        let response = get(&router, &base_uri, &[]).await;
        let value = header_value(&response, header::LAST_MODIFIED).to_owned();
        drain(response.into_body()).await;
        value
    };
    let baseline = reset_peak();
    let response = get(&router, &base_uri, &[("if-modified-since", &last_modified)]).await;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    let (not_modified_total, _, _) = drain(response.into_body()).await;
    assert_eq!(not_modified_total, 0);
    assert!(
        peak_delta(baseline) < 1024 * 1024,
        "a 304 must not read the 50 MiB representation"
    );

    // --- single range: seek and take only the range ----------------------
    let baseline = reset_peak();
    let response = get(&router, &base_uri, &[("range", "bytes=52428790-")]).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_value(&response, header::CONTENT_LENGTH), "10");
    let (range_total, range_first, _) = drain(response.into_body()).await;
    assert_eq!(range_total, 10);
    assert_eq!(
        range_first,
        ((BIG_SIZE - 10)..BIG_SIZE)
            .map(expected_byte)
            .collect::<Vec<_>>()
    );
    assert!(
        peak_delta(baseline) < 4 * 1024 * 1024,
        "a Range request on a 50 MiB file must not hold the whole file"
    );

    // --- multi-range: multipart body, still bounded ----------------------
    let response = get(&router, &base_uri, &[("range", "bytes=0-1,100-101")]).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let declared: usize = header_value(&response, header::CONTENT_LENGTH)
        .parse()
        .expect("multipart content length");
    let (multipart_total, _, _) = drain(response.into_body()).await;
    assert_eq!(multipart_total, declared);
    assert!(multipart_total < 1024);

    // --- 20 parallel 10 MiB downloads stay bounded -----------------------
    let small = seed_file(&app, &data_dir, SMALL_RECORD_ID, "small.bin", SMALL_SIZE).await;
    let small_uri = format!("/api/files/docs/{SMALL_RECORD_ID}/{small}");
    let baseline = reset_peak();
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let router = router.clone();
        let uri = small_uri.clone();
        tasks.push(tokio::spawn(async move {
            let response = get(&router, &uri, &[]).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response.body().size_hint().exact().is_none());
            drain(response.into_body()).await.0
        }));
    }
    for task in tasks {
        assert_eq!(task.await.expect("download task"), SMALL_SIZE);
    }
    let peak = peak_delta(baseline);
    assert!(
        peak < 64 * 1024 * 1024,
        "20 parallel 10 MiB downloads kept {peak} live bytes; buffering each file would need ~200 MiB"
    );

    let _ = std::fs::remove_dir_all(&data_dir);
}
