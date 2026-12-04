// id: spec-platform-backups-001
// source: pocketbase/pocketbase
//   https://github.com/pocketbase/pocketbase/blob/022d53ecd67887b13b08cee17692e79cda558620/apis/backup.go#L33-L33
//   (MIT, 022d53ecd67887b13b08cee17692e79cda558620)
// pb_ref: apis/backup.go:33
// go: `GET /api/backups` lists the backups filesystem (local `pb_data/backups`
//     or the configured S3 bucket) as `[{key, size, modified}]` sorted by key.
//     A missing local directory is an empty array, not an error; an S3 failure
//     is a `400` with the raw error; the endpoint is superuser-only.
//
// Design intent: the dashboard list is the only way an operator sees which
// backups exist before downloading or deleting one. The scenario seeds the
// local folder (including the internal `.attrs` sidecar) and pins the array
// shape, ordering and the empty-folder case.

use serde_json::json;

use super::Corpus;
use super::spec_settings_support::{ZIP_BYTES, write_backup};

#[tokio::test]
async fn spec_platform_backups_001() {
    let corpus = Corpus::boot(|_| {}).await;

    // A fresh instance has no backups folder: an empty list, not a 404.
    let reply = corpus.get("/api/backups").await;
    assert_eq!(reply.status, 200, "empty backups list: {}", reply.text());
    assert_eq!(reply.json(), json!([]));

    // Guest: the endpoint is superuser-only.
    let reply = crate::get(&corpus.app, "/api/backups").await;
    assert_eq!(reply.status, 401, "guest backups list: {}", reply.text());

    // Seed two archives (with different sizes) plus the internal attrs sidecar.
    write_backup(&corpus.app, "snap_b.zip", ZIP_BYTES);
    write_backup(&corpus.app, "snap_a.zip", &ZIP_BYTES[..64]);
    write_backup(&corpus.app, "snap_a.zip.attrs", b"{\"md5\":\"x\"}");

    let reply = corpus.get("/api/backups").await;
    assert_eq!(reply.status, 200, "backups list: {}", reply.text());
    let items = reply.json();
    let items = items.as_array().expect("the list is an array");
    assert_eq!(items.len(), 2, "the attrs sidecar is hidden: {items:?}");

    // Sorted by key; metadata carries the byte size and PocketBase's date.
    assert_eq!(items[0]["key"], "snap_a.zip");
    assert_eq!(items[1]["key"], "snap_b.zip");
    assert_eq!(items[0]["size"], 64, "{items:?}");
    assert_eq!(items[1]["size"], ZIP_BYTES.len() as i64, "{items:?}");
    for item in items {
        let modified = item["modified"]
            .as_str()
            .expect("modified is a PocketBase date string");
        assert!(
            modified.len() >= "...Z".len()
                && modified.ends_with('Z')
                && modified.contains(' ')
                && modified.contains(':'),
            "modified keeps `YYYY-MM-DD HH:MM:SS.sssZ`: {modified:?}"
        );
    }
}
