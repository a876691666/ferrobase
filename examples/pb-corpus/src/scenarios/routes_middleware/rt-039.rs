//! rt-039 — signed archive download redirects (pockethost).
//!
//! source: pockethost/pockethost
//!         https://github.com/pockethost/pockethost/blob/f23384696449805a966f1d8c9761d131934c296a/packages/pockethost-go/cmd/pockethost/mothership_downloads.go#L21-L40
//!         (MIT, f23384696449805a966f1d8c9761d131934c296a)
//! go: `GET /_ph/archive/{id}` and `GET /_ph/backup/{id}/{zip}` verify the
//!     `exp`/`sig` query pair with `verifyArchiveLink`/`verifyBackupLink` and, on
//!     success, `redirectToObject(...)` sends the client to a one-hour signed
//!     object-storage URL (the file never streams through PocketHost). A failed
//!     verification answers `downloadFailure(re, status)`.
//!
//! Mapping: `re.Request.PathValue` → `RouteContext::param`, query values →
//! `query_param`, the redirect → `Response::redirect` (302). The link signature
//! is a real HMAC-SHA256 (`hmac` + `sha2` + `hex`) over the signed parts
//! (`id + "." + exp`, and `id + "." + zip + "." + exp` for backups), verified in
//! constant time: a valid link redirects and a tampered one is rejected.

use super::*;

async fn archive_download(context: RouteContext) -> Result<Response, ApiError> {
    let id = context.param("id")?.to_owned();
    let exp = query_param(&context, "exp").unwrap_or_default();
    let sig = query_param(&context, "sig").unwrap_or_default();

    if !verify_link_signature(DOWNLOAD_LINK_SECRET, &format!("{id}.{exp}"), &sig) {
        return Err(ApiError::forbidden("invalid download link"));
    }

    // `redirectToObject(re, id, bucket, joinPrefix(prefix, id+".tar.zst"))`
    Ok(Response::redirect(format!(
        "https://objects.corpus.example/archive/{id}.tar.zst"
    )))
}

async fn backup_download(context: RouteContext) -> Result<Response, ApiError> {
    let id = context.param("id")?.to_owned();
    let zip = context.param("zip")?.to_owned();
    let exp = query_param(&context, "exp").unwrap_or_default();
    let sig = query_param(&context, "sig").unwrap_or_default();

    if !verify_link_signature(DOWNLOAD_LINK_SECRET, &format!("{id}.{zip}.{exp}"), &sig) {
        return Err(ApiError::forbidden("invalid download link"));
    }

    Ok(Response::redirect(format!(
        "https://objects.corpus.example/backup/{id}/{zip}"
    )))
}

// id: rt-039
#[tokio::test]
async fn rt_039_signed_archive_download_redirects() {
    let mut test = RouteTest::boot().await;
    test.start(|table| {
        table.get("/_ph/archive/{id}", archive_download);
        table.get("/_ph/backup/{id}/{zip}", backup_download);
    })
    .await;

    let exp = "1800000000";
    let archive_sig = archive_link_signature(DOWNLOAD_LINK_SECRET, "inst-1", exp);
    // The real HMAC-SHA256 of `"inst-1.1800000000"`.
    assert_eq!(
        archive_sig,
        "d3bc9c3f3b5bdc8ab2c8fdb756e1776e5ef55b05ceb24b309bded26ae241b00c"
    );
    let reply = test
        .get(&format!("/_ph/archive/inst-1?exp={exp}&sig={archive_sig}"))
        .await;
    assert_eq!(reply.status, StatusCode::FOUND, "body: {}", reply.text());
    let location = reply.header("location").expect("redirect location");
    assert_eq!(
        location,
        "https://objects.corpus.example/archive/inst-1.tar.zst"
    );

    // A tampered signature never reaches object storage.
    let reply = test
        .get("/_ph/archive/inst-1?exp=1800000000&sig=0000000000000000000000000000000000000000000000000000000000000000")
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(reply.json()["message"], "Invalid download link.");

    // The backup route carries the extra `{zip}` path value in its signature.
    let backup_sig = backup_link_signature(DOWNLOAD_LINK_SECRET, "inst-1", "backup-1.zip", exp);
    // The real HMAC-SHA256 of `"inst-1.backup-1.zip.1800000000"`.
    assert_eq!(
        backup_sig,
        "0cf1d788a6466c32e6550528fcc29402cbcf787eaa1eae5e683a026a03390a36"
    );
    let reply = test
        .get(&format!(
            "/_ph/backup/inst-1/backup-1.zip?exp={exp}&sig={backup_sig}"
        ))
        .await;
    assert_eq!(reply.status, StatusCode::FOUND, "body: {}", reply.text());
    assert_eq!(
        reply.header("location"),
        Some("https://objects.corpus.example/backup/inst-1/backup-1.zip")
    );

    let reply = test
        .get("/_ph/backup/inst-1/backup-1.zip?exp=1800000000&sig=0000000000000000000000000000000000000000000000000000000000000000")
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    test.shutdown().await;
}
