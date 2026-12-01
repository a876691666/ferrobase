//! Superuser operations endpoints: cron list and backups.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use ferrobase_core::{App, RestoreOutcome};
use ferrobase_jobs::JobsError;
use ferrobase_jobs::backup::{BackupManager, RestoreOptions, is_valid_api_backup_name};

use serde_json::{Value, json};

use crate::error::ApiError;

/// `GET /api/crons`
///
/// Returns the scheduler's live job registry in PocketBase's `/api/crons`
/// order (user jobs sorted by id first, internal `__pb*` jobs last).
pub(crate) async fn crons(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::GET {
        return ApiError::not_found().into_response();
    }
    Json(app.cron().job_summaries()).into_response()
}

/// `POST /api/crons/{id}` — fires a registered job and returns `204`.
///
/// Matches `apis/cron.go`'s `cronRun`: the job runs fire-and-forget and an
/// unknown id produces PocketBase's 404 with
/// `"Missing or invalid cron job."`.
pub(crate) async fn cron_run(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    if request.method() == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    if request.method() != Method::POST {
        // Go registers only POST for this path; GET/HEAD reach the static file
        // catch-all (`File not found.`) and other methods get the generic 404.
        return ApiError::unsupported_method(request.method()).into_response();
    }
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }

    match app.cron().spawn_now(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(JobsError::JobNotFound(_)) => {
            ApiError::not_found_with("Missing or invalid cron job.").into_response()
        }
        Err(error) => {
            tracing::warn!(%error, job = %id, "failed to run cron job");
            ApiError::internal("Failed to run the cron job.").into_response()
        }
    }
}

/// `GET/POST /api/backups`
pub(crate) async fn backups(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }

    match *request.method() {
        Method::GET => {
            let manager = match manager_or_error(&app, StatusCode::BAD_REQUEST) {
                Ok(manager) => manager,
                Err(error) => return error.into_response(),
            };

            let result = tokio::task::spawn_blocking(move || manager.list()).await;
            match result {
                Ok(Ok(items)) => Json(items).into_response(),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "list backups failed");
                    ApiError::bad_request(format!(
                        "Failed to retrieve backup items. Raw error: \n{error}"
                    ))
                    .into_response()
                }
                Err(error) => {
                    tracing::warn!(%error, "list backups task failed");
                    ApiError::internal("Failed to retrieve backup items.").into_response()
                }
            }
        }
        Method::POST => create_backup(app, request).await,
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// `POST /api/backups` (`apis/backup_create.go`).
async fn create_backup(app: Arc<App>, request: Request) -> Response {
    let manager = match manager_or_error(&app, StatusCode::BAD_REQUEST) {
        Ok(manager) => manager,
        Err(error) => return error.into_response(),
    };

    let body = match axum::body::to_bytes(request.into_body(), MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => return ApiError::bad_request(LOAD_ERROR).into_response(),
    };
    let name = match parse_backup_name(&body) {
        Ok(name) => name,
        Err(error) => return error.into_response(),
    };

    if let Some(name) = name.as_deref() {
        if !(1..=150).contains(&name.len()) {
            return validation_error(
                "name",
                json!({
                    "code": "validation_length_out_of_range",
                    "message": "The length must be between 1 and 150.",
                    "params": {"min": 1, "max": 150},
                }),
            )
            .into_response();
        }
        if !is_valid_api_backup_name(name) {
            return validation_error(
                "name",
                json!({
                    "code": "validation_match_invalid",
                    "message": "Must be in a valid format.",
                }),
            )
            .into_response();
        }
        // PocketBase's backupCreateForm.checkUniqueName uses the same
        // filesystem that the archive is about to be stored in.
        if manager.exists(name) {
            return validation_error(
                "name",
                json!({
                    "code": "validation_backup_name_exists",
                    "message": "The backup file name is invalid or already exists.",
                }),
            )
            .into_response();
        }
    }

    // PocketBase archives the live databases through `VACUUM INTO` on the
    // *concurrent* (pooled) builders — `ConcurrentDB()` for data.db and
    // `AuxConcurrentDB()` for auxiliary.db in `core/backup_create.go` — and
    // then uploads the resulting zip. Both snapshots therefore borrow from the
    // app's pooled handles; the auxiliary snapshot in particular must not open
    // a private connection, because PocketBase takes it from the same
    // 20-connection auxiliary pool the log writer uses (`App::aux_db`).
    let aux = match app.aux_db().acquire_conn().await {
        Ok(connection) => connection,
        Err(error) => {
            tracing::warn!(%error, "create backup failed: auxiliary database unavailable");
            return ApiError::bad_request("Failed to create backup.").into_response();
        }
    };
    let result = app
        .db()
        // Go's backup runs `VACUUM INTO` on `ConcurrentDB()` without a
        // per-query context, so a large backup must not be cut off by
        // `--queryTimeout`; the pooled auxiliary connection has no deadline for
        // the same reason.
        .with_conn_unbounded(move |conn| {
            manager
                .create_with_snapshot(name.as_deref(), conn, Some(&aux))
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
        })
        .await;

    match result {
        Ok(info) => {
            // `on_backup_create` fires after the archive is stored; the
            // manager's active-operation slot is already released.
            app.trigger_backup_create(&info.key).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::warn!(%error, "create backup failed");
            ApiError::bad_request("Failed to create backup.").into_response()
        }
    }
}

/// Parses the optional `{"name":"..."}` body of `POST /api/backups`.
fn parse_backup_name(body: &[u8]) -> Result<Option<String>, ApiError> {
    if body.is_empty() {
        return Ok(None);
    }

    let value: Value =
        serde_json::from_slice(body).map_err(|_| ApiError::bad_request(LOAD_ERROR))?;

    match value {
        Value::Null => Ok(None),
        Value::Object(mut object) => match object.remove("name") {
            None | Some(Value::Null) => Ok(None),
            // The dashboard always submits `{"name":""}`; Go treats a blank
            // name like an omitted one and generates the archive name.
            Some(Value::String(name)) if name.trim().is_empty() => Ok(None),
            Some(Value::String(name)) => Ok(Some(name)),
            Some(_) => Err(ApiError::bad_request(LOAD_ERROR)),
        },
        _ => Err(ApiError::bad_request(LOAD_ERROR)),
    }
}

/// `POST /api/backups/upload` — stores an uploaded zip backup.
pub(crate) async fn backup_upload(State(app): State<Arc<App>>, request: Request) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }

    let mut multipart = match Multipart::from_request(request, &()).await {
        Ok(multipart) => multipart,
        // Go's `e.FindUploadedFiles("file")` ignores multipart errors and the
        // required validator reports the missing file instead.
        Err(_) => return missing_uploaded_file().into_response(),
    };

    let mut uploaded: Option<(Option<String>, Vec<u8>)> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() != Some("file") && field.name() != Some("backup") {
            continue;
        }
        let filename = field.file_name().map(str::to_owned);
        let data = match field.bytes().await {
            Ok(data) => data.to_vec(),
            Err(_) => {
                return ApiError::bad_request("Failed to load the backup file.").into_response();
            }
        };
        uploaded = Some((filename, data));
        break;
    }

    let Some((Some(filename), data)) = uploaded else {
        return missing_uploaded_file().into_response();
    };

    // Go's multipart parser already hands back the base file name; keep only
    // the final component so a crafted form value cannot escape the bucket.
    let key = std::path::Path::new(&filename)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "backup.zip".to_owned());

    // Go validates the *content* type (`UploadedFileMimeType`), not the
    // extension: an empty or non-zip body is rejected. The message uses
    // `f.Name` (the randomized stored name), not the original upload name.
    let detected = ferrobase_files::mime::detect_content_type(&data);
    if !ferrobase_files::mime::mime_type_matches(&detected, "application/zip") {
        let normalized = ferrobase_files::name::normalize_filename(&key);
        return validation_error(
            "file",
            json!({
                "code": "validation_invalid_mime_type",
                "message": format!(
                    "{normalized:?} mime type must be one of: application/zip.",
                ),
            }),
        )
        .into_response();
    }

    let manager = match manager_or_error(&app, StatusCode::BAD_REQUEST) {
        Ok(manager) => manager,
        Err(error) => return error.into_response(),
    };

    // `checkUniqueName`: uploads use the original name, never overwrite.
    if manager.exists(&key) {
        return validation_error(
            "file",
            json!({
                "code": "validation_backup_name_exists",
                "message": "Backup file with the specified name already exists.",
            }),
        )
        .into_response();
    }

    match manager.upload(&key, &data) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            tracing::warn!(%error, "upload backup failed");
            ApiError::bad_request("Failed to upload backup.").into_response()
        }
    }
}

/// `GET/DELETE /api/backups/{key}`
pub(crate) async fn backup_item(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    // `GET /api/backups/{key}` is intentionally exempt from the superuser auth
    // middleware: the dashboard downloads backups through a short-lived file
    // token (`?token=...`) instead of the Authorization header, exactly like
    // PocketBase's `backupDownload` (`apis/backup.go`).
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        && let Err(error) = crate::auth::require_superuser(&request)
    {
        return error.into_response();
    }
    let download_token = crate::auth_api::query_param(&request, "token").unwrap_or_default();
    let download_ip_allowed = crate::auth::superuser_ip_allowed(&app, &request);

    match *request.method() {
        Method::DELETE => {
            let manager = match manager_or_error(&app, StatusCode::INTERNAL_SERVER_ERROR) {
                Ok(manager) => manager,
                Err(error) => return error.into_response(),
            };

            if !key.is_empty() && manager.active_operation().as_deref() == Some(key.as_str()) {
                return ApiError::bad_request(
                    "The backup is currently being used and cannot be deleted.",
                )
                .into_response();
            }

            let request_key = key.clone();
            let result = tokio::task::spawn_blocking(move || manager.delete(&request_key)).await;
            match result {
                Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
                Ok(Err(JobsError::BackupNotFound(missing))) => {
                    // Go's local blob driver reports `os.Remove`'s error joined
                    // with `blob.ErrNotFound`: `[key: <key>] remove <path>: no
                    // such file or directory\nresource not found.`
                    let path = app.config().data_dir.join("backups").join(&missing);
                    ApiError::bad_request(format!(
                        "Invalid or already deleted backup file. Raw error: \n\
                         [key: {missing}] remove {}: no such file or directory\nresource not found.",
                        path.display()
                    ))
                    .into_response()
                }
                Ok(Err(error)) => {
                    tracing::warn!(%error, "delete backup failed");
                    ApiError::bad_request(format!(
                        "Invalid or already deleted backup file. Raw error: \n{error}"
                    ))
                    .into_response()
                }
                Err(error) => {
                    tracing::warn!(%error, "delete backup task failed");
                    ApiError::internal("Failed to delete backup.").into_response()
                }
            }
        }
        Method::GET | Method::HEAD => {
            if !backup_download_authorized(&app, &download_token, download_ip_allowed).await {
                return ApiError::forbidden("Insufficient permissions to access the resource.")
                    .into_response();
            }

            let manager = match manager_or_error(&app, StatusCode::INTERNAL_SERVER_ERROR) {
                Ok(manager) => Arc::new(manager),
                Err(error) => return error.into_response(),
            };

            // Go's `backupDownload` calls `fsys.Serve`, which delegates to
            // `http.ServeContent` with the blob's mtime: the response carries
            // `Cache-Control`, `Last-Modified`, `Accept-Ranges: bytes` and a
            // CSP, answers `Range` with a 206 (or a multipart body) and
            // `If-Modified-Since` with a 304.
            //
            // A remote (S3) `GET` whose byte offset is known up front is
            // opened first: the ranged `GET Object` response carries both the
            // bytes and the metadata (size/mtime), which is Go's single-`GET`
            // shape. `HEAD`, conditional and suffix-range requests resolve
            // metadata with a `stat` (no body read) and open the archive only
            // when bytes are going to be sent; both backends then stream it.
            let remote = manager.is_s3();
            let stream_offset = if remote {
                crate::files::remote_stream_offset(&request)
            } else {
                None
            };
            let mut preopened = None;
            let info = if let Some(offset) = stream_offset {
                let request_key = key.clone();
                let open_manager = Arc::clone(&manager);
                match tokio::task::spawn_blocking(move || {
                    open_manager.open_range(&request_key, offset)
                })
                .await
                {
                    Ok(Ok(opened)) => {
                        let info = opened.info.clone();
                        preopened = Some(opened);
                        info
                    }
                    Ok(Err(JobsError::BackupNotFound(_))) => {
                        return ApiError::not_found().into_response();
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "download backup failed");
                        return ApiError::bad_request(
                            "Something went wrong while processing your request.",
                        )
                        .into_response();
                    }
                    Err(error) => {
                        tracing::warn!(%error, "download backup task failed");
                        return ApiError::internal("Failed to download backup.").into_response();
                    }
                }
            } else {
                let request_key = key.clone();
                let stat_manager = Arc::clone(&manager);
                match tokio::task::spawn_blocking(move || stat_manager.stat(&request_key)).await {
                    Ok(Ok(info)) => info,
                    Ok(Err(JobsError::BackupNotFound(_))) => {
                        // Go's `fsys.Serve` surfaces `fs.ErrNotExist`, which the
                        // router converts into its default "requested resource
                        // wasn't found" 404 envelope.
                        return ApiError::not_found().into_response();
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "download backup failed");
                        // Go's Serve returns the raw backend error, which the router
                        // wraps into PocketBase's generic 400 envelope.
                        return ApiError::bad_request(
                            "Something went wrong while processing your request.",
                        )
                        .into_response();
                    }
                    Err(error) => {
                        tracing::warn!(%error, "download backup task failed");
                        return ApiError::internal("Failed to download backup.").into_response();
                    }
                }
            };

            let name = key.rsplit('/').next().unwrap_or(key.as_str());
            let plan = crate::files::plan_content(
                &request,
                crate::files::ServedContent {
                    size: u64::try_from(info.size).unwrap_or(0),
                    content_type: "application/zip".to_owned(),
                    content_disposition: format!("attachment; filename={name:?}"),
                    // `BackupFileInfo::modified` is always populated (Go's
                    // local/S3 blob readers expose the object's mtime).
                    modified: Some(info.modified),
                },
            );

            let body = if plan.needs_body() {
                Some(if let Some(opened) = preopened.take() {
                    served_backup_body(opened.body)
                } else {
                    // Open exactly at the negotiated range start so a remote
                    // range download is one `Range: bytes=<start>-` GET.
                    let offset = plan.stream_start().unwrap_or(0);
                    let request_key = key.clone();
                    let open_manager = Arc::clone(&manager);
                    match tokio::task::spawn_blocking(move || {
                        if remote {
                            open_manager.open_range(&request_key, offset)
                        } else {
                            open_manager.open(&request_key)
                        }
                    })
                    .await
                    {
                        Ok(Ok(opened)) => served_backup_body(opened.body),
                        Ok(Err(JobsError::BackupNotFound(_))) => {
                            return ApiError::not_found().into_response();
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "download backup failed");
                            return ApiError::bad_request(
                                "Something went wrong while processing your request.",
                            )
                            .into_response();
                        }
                        Err(error) => {
                            tracing::warn!(%error, "download backup task failed");
                            return ApiError::internal("Failed to download backup.")
                                .into_response();
                        }
                    }
                })
            } else {
                None
            };

            plan.finish(body)
        }
        Method::OPTIONS => StatusCode::NO_CONTENT.into_response(),
        _ => ApiError::not_found().into_response(),
    }
}

/// Maps an opened backup body to the HTTP response body type.
fn served_backup_body(body: ferrobase_jobs::backup::BackupBody) -> crate::files::ServedBody {
    match body {
        ferrobase_jobs::backup::BackupBody::File(file) => crate::files::ServedBody::File(file),
        ferrobase_jobs::backup::BackupBody::Remote(body) => crate::files::ServedBody::Remote(body),
        ferrobase_jobs::backup::BackupBody::Bytes(bytes) => {
            crate::files::ServedBody::Bytes(axum::body::Bytes::from(bytes))
        }
    }
}

/// Authorizes a backup download.
///
/// Mirrors PocketBase's `backupDownload` (`apis/backup.go`): the request must
/// carry a `token` query parameter holding a valid **file** token whose record
/// is a `_superusers` record (and passes the `settings.superuserIPs` check).
async fn backup_download_authorized(app: &App, token: &str, ip_allowed: bool) -> bool {
    if token.is_empty() {
        return false;
    }
    let now = ferrobase_auth::now_unix();
    let Ok(claims) = ferrobase_auth::jwt::verify_unverified(token, now) else {
        return false;
    };
    if claims.token_type() != Ok(ferrobase_auth::jwt::TokenType::File) {
        return false;
    }
    let Some(collection_id) = claims.collection_id.as_deref() else {
        return false;
    };
    let Some(collection) = app.collection(collection_id) else {
        return false;
    };
    if collection.name != "_superusers" {
        return false;
    }
    let Ok(options) = collection.options.as_auth() else {
        return false;
    };
    let Ok(token_key) = crate::auth::load_token_key(app, &collection, &claims.id).await else {
        return false;
    };
    let Ok(verified) = ferrobase_auth::file_token::verify_file_token(
        token,
        &token_key,
        &options.file_token.secret,
        now,
    ) else {
        return false;
    };
    if !ferrobase_auth::file_token::file_token_authorizes(&verified, &claims.id, &collection.id) {
        return false;
    }
    ip_allowed
}

const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
const LOAD_ERROR: &str = "An error occurred while loading the submitted data.";
const BACKUPS_FS_ERROR: &str = "Failed to load backups filesystem.";
const VALIDATION_ERROR: &str = "An error occurred while validating the submitted data.";

/// Builds the backups filesystem for the current settings
/// (`settings.backups.s3` or `pb_data/backups`).
///
/// The manager shares the app's process-wide backup/restore slot, so list,
/// create, upload, delete, restore and `__pbAutoBackup__` cannot overlap
/// (PocketBase's `StoreKeyActiveBackup`).
fn backups_manager(app: &App) -> Result<BackupManager, JobsError> {
    let settings = app.settings();
    let restore_options = RestoreOptions {
        max_download_bytes: app.config().backup_max_download_bytes,
        ..RestoreOptions::default()
    };
    ferrobase_core::backups_manager(&app.config().data_dir, settings.as_ref()).map(|manager| {
        manager
            .with_activity(app.backups().activity().clone())
            .with_restore_options(restore_options)
    })
}

fn manager_or_error(app: &App, status: StatusCode) -> Result<BackupManager, ApiError> {
    backups_manager(app).map_err(|error| {
        tracing::warn!(%error, "failed to initialize the backups filesystem");
        ApiError::new(status, BACKUPS_FS_ERROR, json!({}))
    })
}

fn validation_error(field: &str, item: Value) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        VALIDATION_ERROR,
        json!({field: item}),
    )
}

fn missing_uploaded_file() -> ApiError {
    validation_error(
        "file",
        json!({
            "code": "validation_required",
            "message": "Cannot be blank.",
        }),
    )
}

/// Grace period between the `204` and the destructive part of a restore.
const RESTORE_RESPONSE_GRACE: Duration = Duration::from_secs(1);

/// `POST /api/backups/{key}/restore` — `400` when another operation is active.
const BUSY_MESSAGE: &str =
    "Try again later - another backup/restore process has already been started.";

/// `POST /api/backups/{key}/restore` — `400` for an unknown/invalid key.
const MISSING_BACKUP_MESSAGE: &str = "Missing or invalid backup file.";

/// `POST /api/backups/{key}/restore` — restores a backup and restarts the app.
///
/// # Semantics
///
/// Mirrors `apis/backup.go` (`backupRestore`):
///
/// - superuser only; a guest gets `401` and a non-superuser token `403`;
/// - a non-`POST` method is PocketBase's `404`: `GET`/`HEAD` use the
///   `"File not found."` static-file envelope, other methods the generic
///   `"The requested resource wasn't found."`;
/// - `400 {"message":"Try again later - another backup/restore process has
///   already been started."}` when the shared backup/restore slot is taken (the
///   busy check comes first, exactly like Go);
/// - `400 {"message":"Missing or invalid backup file."}` when the key does not
///   name a file in the backups directory (this also rejects path traversal);
/// - otherwise `204` and the restore runs in the background.
///
/// # Safety
///
/// The running process owns open SQLite pools, so the destructive part of the
/// restore only starts after the archive has been fully staged:
///
/// 1. reserve the operation slot synchronously (so concurrent restores and
///    backups answer `400` immediately instead of racing);
/// 2. wait [`RESTORE_RESPONSE_GRACE`] so the `204` reaches the client;
/// 3. **stage** the archive from `ferrobase-jobs`: for S3 it is streamed into
///    a temporary file inside `.pb_temp_to_delete`, extracted and validated
///    (`data.db` must exist). The app keeps serving during the download.
///    A download or extraction failure stops here: the old data directory is
///    untouched, the failure is logged, and the process keeps running
///    (PocketBase's `RestoreBackup` returns the error to the same
///    fire-and-forget caller and also keeps serving);
/// 4. stop the cron ticker and close the SQLite writer/read pool
///    ([`App::quiesce_for_restore`]);
/// 5. commit the staged restore: the old content is moved aside and the
///    extracted content moved in (reverting on failure);
/// 6. re-execute the server binary with the same arguments and environment
///    (`core/backup_restore.go`'s `App.Restart`). The new process bootstraps
///    from the restored directory and removes the temporary old-data folder.
///
/// Between steps 4 and 6 the app cannot serve database-backed requests; that
/// window is a few milliseconds. A request that was already inside the
/// database layer keeps using the old inode (on Unix), so it cannot corrupt the
/// restored files. Windows is refused with a documented `400` before any file
/// is moved because its filesystem cannot rename an open database.
///
/// Tests replace the restart step with [`App::set_restart_handler`] so the test
/// process survives; the default handler re-execs or exits.
pub(crate) async fn backup_restore(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    if let Err(error) = crate::auth::require_superuser(&request) {
        return error.into_response();
    }
    match *request.method() {
        Method::POST => {}
        // CORS preflight is normally answered by the middleware before the
        // handler; keep the branch for direct dispatches.
        Method::OPTIONS => return StatusCode::NO_CONTENT.into_response(),
        // PocketBase's missing-route fallback: GET/HEAD look like a static
        // file lookup and answer `File not found.`, everything else the
        // generic "requested resource wasn't found" envelope.
        Method::GET | Method::HEAD => return ApiError::file_not_found().into_response(),
        _ => return ApiError::not_found().into_response(),
    }

    // `core/backup_restore.go` refuses on Windows *inside* the restore; doing
    // it in the handler is safer: a doomed restore never touches `pb_data`.
    if cfg!(windows) {
        return ApiError::bad_request("Restore is not supported on Windows.").into_response();
    }

    // Go checks the active operation before loading the backups filesystem and
    // before the file existence check, so a busy instance answers `400` even
    // for a missing key or a broken S3 configuration.
    if app.backups().active_operation().is_some() {
        return ApiError::bad_request(BUSY_MESSAGE).into_response();
    }

    let manager = match manager_or_error(&app, StatusCode::INTERNAL_SERVER_ERROR) {
        Ok(manager) => manager,
        Err(error) => return error.into_response(),
    };

    // Reserve the slot before replying so two concurrent restores cannot both
    // receive `204` (Go has a race there: both pass the `Store().Has` check and
    // the loser only logs a background error).
    let guard = match manager.begin_operation(&key) {
        Ok(guard) => guard,
        Err(JobsError::Busy(_)) => return ApiError::bad_request(BUSY_MESSAGE).into_response(),
        Err(error) => {
            tracing::warn!(%error, backup = %key, "failed to reserve the backup restore slot");
            return ApiError::internal("Failed to start the backup restore.").into_response();
        }
    };

    // `exists` validates the key as well, so `../x` and absolute paths are a
    // missing backup rather than a filesystem access.
    if !manager.exists(&key) {
        drop(guard);
        return ApiError::bad_request(MISSING_BACKUP_MESSAGE).into_response();
    }

    let restore_app = Arc::clone(&app);
    tokio::spawn(async move {
        // Hold the reservation for the whole background operation: a second
        // restore/create request answers `400` while this task runs.
        let _guard = guard;

        tokio::time::sleep(RESTORE_RESPONSE_GRACE).await;

        // Stage first: S3 download + extraction + `data.db` validation happen
        // while the database pools are still open, so a bad archive cannot
        // force a process restart. The blocking work runs off the async
        // workers (Go does the same in a goroutine).
        tracing::info!(backup = %key, "live backup restore started; staging the archive");
        let stage_manager = manager.clone();
        let stage_key = key.clone();
        let staged = match tokio::task::spawn_blocking(move || {
            stage_manager.stage_restore_reserved(&stage_key)
        })
        .await
        {
            Ok(Ok(staged)) => staged,
            Ok(Err(error)) => {
                // Go: `Failed to restore backup` with the underlying
                // `[key: <object>] ...` driver error; it keeps serving.
                tracing::error!(backup = %key, %error, "Failed to restore backup");
                return;
            }
            Err(error) => {
                tracing::error!(backup = %key, %error, "Failed to restore backup");
                return;
            }
        };

        // Only a fully staged archive may quiesce the process.
        tracing::info!(backup = %key, "backup archive staged; quiescing the process");
        restore_app.quiesce_for_restore().await;

        let outcome = match tokio::task::spawn_blocking(move || {
            manager.commit_staged_restore(staged)
        })
        .await
        {
            Ok(Ok(report)) => {
                // Observable after-commit point: the data directory has been
                // swapped, the pools are closed. The hook runs before the
                // restart so plugins can record the completed restore.
                restore_app.trigger_backup_restore(&report.backup).await;
                RestoreOutcome::Restored(report)
            }
            Ok(Err(error)) => {
                tracing::error!(backup = %key, %error, "live backup restore failed");
                RestoreOutcome::Failed {
                    backup: key.clone(),
                    error: error.to_string(),
                }
            }
            Err(error) => {
                tracing::error!(backup = %key, %error, "live backup restore task failed");
                RestoreOutcome::Failed {
                    backup: key.clone(),
                    error: error.to_string(),
                }
            }
        };

        restore_app.restart_after_restore(&outcome);
    });

    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, header};
    use chrono::Utc;
    use ferrobase_auth::jwt;
    use ferrobase_jobs::datetime::format_datetime;
    use http_body::Body as _;
    use http_body_util::BodyExt;
    use rusqlite::params;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    /// Token key seeded for the fabricated superuser record.
    const SUPERUSER_TOKEN_KEY: &str = "cronstokenkey";

    fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "ferrobase-api-crons-{label}-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            next_id()
        ))
    }

    async fn test_app() -> (Arc<App>, Router) {
        test_app_with_backup_max_download_bytes(ferrobase_jobs::backup::MAX_BACKUP_DOWNLOAD_BYTES)
            .await
    }

    async fn test_app_with_backup_max_download_bytes(bytes: u64) -> (Arc<App>, Router) {
        let dir = temp_dir("app");
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true)
            .with_backup_max_download_bytes(bytes);
        let mut app = App::new(config);
        app.bootstrap().await.expect("bootstrap");
        let app = Arc::new(app);
        let router = crate::router::router(Arc::clone(&app));
        (app, router)
    }

    async fn superuser_token(app: &App) -> String {
        const TOKEN_KEY: &str = SUPERUSER_TOKEN_KEY;
        app.db()
            .with_write(|conn| {
                conn.execute(
                    "INSERT INTO `_superusers`
                        (id, password, tokenKey, email, emailVisibility, verified, created, updated)
                     VALUES ('su_crons', '', ?1, 'su_crons@example.com', 0, 1,
                             '2024-01-01 00:00:00.000Z', '2024-01-01 00:00:00.000Z')",
                    [TOKEN_KEY],
                )?;
                Ok(())
            })
            .await
            .expect("seed superuser");

        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .expect("auth options")
            .auth_token
            .secret
            .clone();
        let claims = jwt::auth_claims("su_crons", collection.id.clone());
        jwt::sign_for(
            claims,
            &format!("{TOKEN_KEY}{secret}"),
            Duration::from_secs(3600),
            ferrobase_auth::now_unix(),
        )
        .expect("sign superuser token")
    }

    async fn send(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        let request = builder.body(Body::empty()).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    /// Sends a request and returns the raw response (needed for downloads).
    async fn send_raw(router: &Router, method: Method, uri: &str, token: Option<&str>) -> Response {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// Sends a request with extra headers (conditional/range downloads).
    async fn send_with_headers(
        router: &Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Response {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, token);
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        router
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn read_body(response: Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec()
    }

    /// Signs a superuser `file` token, the credential the dashboard sends as
    /// `?token=` when downloading a backup.
    async fn superuser_file_token(app: &App) -> String {
        let collection = app.collection("_superusers").expect("superusers");
        let secret = collection
            .options
            .as_auth()
            .expect("auth options")
            .file_token
            .secret
            .clone();
        ferrobase_auth::file_token::sign_file_token(
            "su_crons",
            &collection.id,
            SUPERUSER_TOKEN_KEY,
            &secret,
            Duration::from_secs(180),
            ferrobase_auth::now_unix(),
        )
        .expect("sign file token")
    }

    /// Writes a backup archive into the manager's local backups directory.
    fn seed_backup(app: &App, key: &str, data: &[u8]) {
        let dir = app.config().data_dir.join("backups");
        std::fs::create_dir_all(&dir).expect("create backups dir");
        std::fs::write(dir.join(key), data).expect("write backup");
    }

    async fn seed_expired_otp(app: &App) {
        let users = app.collection("users").expect("users").id.clone();
        let created = format_datetime(&(Utc::now() - chrono::Duration::hours(1)));
        app.db()
            .with_write(move |conn| {
                conn.execute(
                    "INSERT INTO `_otps`
                        (id, collectionRef, recordRef, password, sentTo, created, updated)
                     VALUES ('expired_otp', ?1, 'r1', '', '', ?2, ?2)",
                    params![users, created],
                )?;
                Ok(())
            })
            .await
            .expect("seed otp");
    }

    async fn otp_count(app: &App) -> i64 {
        app.db()
            .with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM `_otps`", [], |row| row.get(0)))
            .await
            .expect("count otps")
    }

    #[tokio::test]
    async fn crons_list_is_dynamic_and_in_pocketbase_order() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!([
                {"id": "__pbDBOptimize__", "expression": "0 0 * * *"},
                {"id": "__pbMFACleanup__", "expression": "0 * * * *"},
                {"id": "__pbOTPCleanup__", "expression": "0 * * * *"},
                {"id": "__pbLogsCleanup__", "expression": "0 */6 * * *"},
            ])
        );

        // The endpoint reflects the live registry, not a hard-coded list.
        app.cron().remove_all();
        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!([]));
    }

    #[tokio::test]
    async fn crons_include_rate_limiters_cleanup_after_first_limited_request() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        let mut settings = app.settings().as_ref().clone();
        settings.rate_limits.enabled = true;
        app.save_settings(settings).await.expect("save settings");

        // Superuser requests skip the limiter; use a guest request so the
        // `/api/` rule initializes the store and registers the job lazily,
        // exactly like Go's `initRateLimitersStore`. A ConnectInfo address is
        // required or the limiter cannot derive the client key.
        let mut guest = HttpRequest::builder()
            .method(Method::GET)
            .uri("/api/health")
            .body(Body::empty())
            .unwrap();
        guest
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                43123,
            ))));
        let status = router.clone().oneshot(guest).await.unwrap().status();
        assert_eq!(status, StatusCode::OK);

        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        let jobs = body.as_array().expect("cron list");
        assert_eq!(jobs.len(), 5, "{jobs:?}");
        assert_eq!(
            jobs[4],
            serde_json::json!({
                "id": "__pbRateLimitersCleanup__",
                "expression": "2 * * * *",
            })
        );
    }

    #[tokio::test]
    async fn cron_run_executes_the_job_and_returns_204() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        seed_expired_otp(&app).await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/crons/__pbOTPCleanup__",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        for _ in 0..200 {
            if otp_count(&app).await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(otp_count(&app).await, 0);
    }

    #[tokio::test]
    async fn cron_run_unknown_id_matches_go_404() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        let (status, body) = send(&router, Method::POST, "/api/crons/missing", Some(&token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 404,
                "message": "Missing or invalid cron job.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn settings_patch_updates_the_autobackup_schedule() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        // `PATCH /api/settings` goes through App::save_settings, which
        // re-synchronizes the conditional `__pbAutoBackup__` job.
        let request = HttpRequest::builder()
            .method(Method::PATCH)
            .uri("/api/settings")
            .header(header::AUTHORIZATION, &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"backups":{"cron":"*/10 * * * *"}}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body.as_array().and_then(|jobs| jobs.last()).cloned(),
            Some(serde_json::json!({
                "id": "__pbAutoBackup__",
                "expression": "*/10 * * * *",
            }))
        );

        // Clearing the expression removes the job again.
        let request = HttpRequest::builder()
            .method(Method::PATCH)
            .uri("/api/settings")
            .header(header::AUTHORIZATION, &token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"backups":{"cron":""}}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let (status, body) = send(&router, Method::GET, "/api/crons", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body
                .as_array()
                .expect("cron list")
                .iter()
                .any(|job| job["id"] == "__pbAutoBackup__")
        );

        let _ = app;
    }

    #[tokio::test]
    async fn crons_require_superuser_auth() {
        let (_app, router) = test_app().await;

        let (status, body) = send(&router, Method::GET, "/api/crons", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 401,
                "message": "The request requires valid record authorization token.",
                "data": {},
            })
        );

        let (status, _) = send(&router, Method::POST, "/api/crons/__pbOTPCleanup__", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // -----------------------------------------------------------------
    // S3-backed backups (local mock S3 server, no AWS)
    // -----------------------------------------------------------------

    #[derive(Debug, Clone)]
    struct S3Request {
        method: String,
        target: String,
        headers: std::collections::BTreeMap<String, String>,
        body: Vec<u8>,
    }

    impl S3Request {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).map(String::as_str)
        }

        fn path(&self) -> &str {
            self.target.split('?').next().unwrap_or("")
        }
    }

    #[derive(Debug, Clone)]
    struct S3Object {
        data: Vec<u8>,
        content_type: String,
        modified: std::time::SystemTime,
    }

    struct S3Mock {
        endpoint: String,
        objects: std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, S3Object>>>,
        requests: std::sync::Arc<std::sync::Mutex<Vec<S3Request>>>,
        fail: std::sync::Arc<std::sync::atomic::AtomicBool>,
        fail_downloads: std::sync::Arc<std::sync::atomic::AtomicBool>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for S3Mock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl S3Mock {
        fn start() -> Self {
            use std::io::Read;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock s3");
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();

            let objects =
                std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let fail_downloads = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

            let thread_objects = std::sync::Arc::clone(&objects);
            let thread_requests = std::sync::Arc::clone(&requests);
            let thread_fail = std::sync::Arc::clone(&fail);
            let thread_fail_downloads = std::sync::Arc::clone(&fail_downloads);
            let thread_stop = std::sync::Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                use std::io::Write;

                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut socket, _)) => {
                            socket.set_nonblocking(false).ok();
                            socket.set_read_timeout(Some(Duration::from_secs(5))).ok();
                            let mut raw = Vec::new();
                            let mut buffer = [0u8; 4096];
                            let header_end = loop {
                                let Ok(read) = socket.read(&mut buffer) else {
                                    break None;
                                };
                                if read == 0 {
                                    break None;
                                }
                                raw.extend_from_slice(&buffer[..read]);
                                if let Some(position) =
                                    raw.windows(4).position(|window| window == b"\r\n\r\n")
                                {
                                    break Some(position);
                                }
                            };
                            let Some(header_end) = header_end else {
                                continue;
                            };

                            let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                            let mut lines = head.split("\r\n");
                            let mut request_line =
                                lines.next().unwrap_or_default().split_whitespace();
                            let method = request_line.next().unwrap_or_default().to_owned();
                            let target = request_line.next().unwrap_or_default().to_owned();
                            let mut headers = std::collections::BTreeMap::new();
                            for line in lines {
                                if let Some((name, value)) = line.split_once(':') {
                                    headers.insert(
                                        name.trim().to_ascii_lowercase(),
                                        value.trim().to_owned(),
                                    );
                                }
                            }
                            let content_length: usize = headers
                                .get("content-length")
                                .and_then(|value| value.parse().ok())
                                .unwrap_or(0);
                            let mut body = raw[header_end + 4..].to_vec();
                            while body.len() < content_length {
                                let Ok(read) = socket.read(&mut buffer) else {
                                    break;
                                };
                                if read == 0 {
                                    break;
                                }
                                body.extend_from_slice(&buffer[..read]);
                            }
                            body.truncate(content_length);

                            let request = S3Request {
                                method,
                                target,
                                headers,
                                body,
                            };
                            thread_requests.lock().unwrap().push(request.clone());

                            let failed = thread_fail.load(Ordering::Relaxed);
                            let fail_download = thread_fail_downloads.load(Ordering::Relaxed);
                            let (status, extra_headers, response_body) = if failed {
                                (
                                    500,
                                    Vec::new(),
                                    b"<Error><Code>InternalError</Code><Message>boom</Message></Error>"
                                        .to_vec(),
                                )
                            } else {
                                route_s3_request(&request, &thread_objects, fail_download)
                            };

                            // `HEAD` must advertise the object size (real S3
                            // sends Content-Length for HEAD); allow the route
                            // to override the body-derived length.
                            let declared_length = extra_headers
                                .iter()
                                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .map(|(_, value)| value.clone());
                            let mut response = format!(
                                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                                declared_length.unwrap_or_else(|| response_body.len().to_string())
                            );
                            for (name, value) in &extra_headers {
                                response.push_str(&format!("{name}: {value}\r\n"));
                            }
                            response.push_str("\r\n");
                            let _ = socket.write_all(response.as_bytes());
                            let _ = socket.write_all(&response_body);
                            let _ = socket.flush();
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
                fail_downloads,
                stop,
                handle: Some(handle),
            }
        }

        fn config(&self) -> serde_json::Value {
            serde_json::json!({
                "enabled": true,
                "bucket": "test-bucket",
                "region": "us-east-1",
                "endpoint": self.endpoint,
                "accessKey": "key",
                "secret": "secret",
                "forcePathStyle": true,
            })
        }

        fn fail_requests(&self) {
            self.fail.store(true, Ordering::Relaxed);
        }

        /// Fails only `GET Object` so the restore's existence check (`HEAD`)
        /// succeeds and the download fails in the background.
        fn fail_downloads(&self) {
            self.fail_downloads.store(true, Ordering::Relaxed);
        }

        fn put(&self, key: &str, data: &[u8], modified: std::time::SystemTime) {
            self.objects.lock().unwrap().insert(
                key.to_owned(),
                S3Object {
                    data: data.to_vec(),
                    content_type: "application/zip".to_owned(),
                    modified,
                },
            );
        }

        fn object(&self, key: &str) -> Option<S3Object> {
            self.objects.lock().unwrap().get(key).cloned()
        }

        fn keys(&self) -> Vec<String> {
            self.objects.lock().unwrap().keys().cloned().collect()
        }

        fn requests(&self) -> Vec<S3Request> {
            self.requests.lock().unwrap().clone()
        }
    }

    fn route_s3_request(
        request: &S3Request,
        objects: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, S3Object>>>,
        fail_downloads: bool,
    ) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let path = request.path();
        let bucket_path = "/test-bucket";
        if path != bucket_path && !path.starts_with(&format!("{bucket_path}/")) {
            return (
                404,
                Vec::new(),
                b"<Error><Code>NoSuchBucket</Code></Error>".to_vec(),
            );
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
                objects.lock().unwrap().insert(
                    key,
                    S3Object {
                        data: request.body.clone(),
                        content_type,
                        modified: std::time::SystemTime::now(),
                    },
                );
                (200, Vec::new(), Vec::new())
            }
            "GET" if key.is_empty() => {
                let mut contents = String::new();
                for (key, object) in objects.lock().unwrap().iter() {
                    let modified: chrono::DateTime<chrono::Utc> = object.modified.into();
                    contents.push_str(&format!(
                        "<Contents><Key>{key}</Key><LastModified>{}</LastModified><Size>{}</Size></Contents>",
                        modified.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                        object.data.len()
                    ));
                }
                let body = format!(
                    "<?xml version=\"1.0\"?><ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
                );
                (200, Vec::new(), body.into_bytes())
            }
            "GET" | "HEAD" => {
                if fail_downloads && request.method == "GET" {
                    return (
                        500,
                        Vec::new(),
                        b"<Error><Code>InternalError</Code><Message>download failed</Message></Error>"
                            .to_vec(),
                    );
                }
                let Some(object) = objects.lock().unwrap().get(&key).cloned() else {
                    return (
                        404,
                        Vec::new(),
                        b"<Error><Code>NoSuchKey</Code></Error>".to_vec(),
                    );
                };
                let modified: chrono::DateTime<chrono::Utc> = object.modified.into();
                let headers = vec![
                    ("content-type".to_owned(), object.content_type.clone()),
                    (
                        "last-modified".to_owned(),
                        modified.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
                    ),
                ];
                let body_size = object.data.len();
                let body = if request.method == "HEAD" {
                    Vec::new()
                } else {
                    object.data
                };
                let mut headers = headers;
                if request.method == "HEAD" {
                    headers.push(("content-length".to_owned(), body_size.to_string()));
                }
                (200, headers, body)
            }
            "DELETE" if !key.is_empty() => {
                objects.lock().unwrap().remove(&key);
                (204, Vec::new(), Vec::new())
            }
            _ => (400, Vec::new(), Vec::new()),
        }
    }

    async fn enable_backups_s3(app: &App, s3: serde_json::Value) {
        let mut settings = app.settings().as_ref().clone();
        settings.backups.s3 = ferrobase_core::S3Config {
            enabled: true,
            bucket: "test-bucket".to_owned(),
            region: "us-east-1".to_owned(),
            endpoint: s3["endpoint"].as_str().unwrap().to_owned(),
            access_key: "key".to_owned(),
            secret: "secret".to_owned(),
            force_path_style: true,
        };
        app.save_settings(settings)
            .await
            .expect("enable backups s3");
    }

    fn empty_zip() -> Vec<u8> {
        b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"
            .to_vec()
    }

    fn multipart_body(filename: &str, data: &[u8]) -> (Vec<u8>, String) {
        let boundary = "ferrobase-test-boundary";
        let mut body = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/zip\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        (body, format!("multipart/form-data; boundary={boundary}"))
    }

    async fn send_body(
        router: &Router,
        method: Method,
        uri: &str,
        token: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> (StatusCode, header::HeaderMap, Vec<u8>) {
        let request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token)
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes.to_vec())
    }

    async fn patch_settings(router: &Router, token: &str, body: serde_json::Value) -> Value {
        let (status, _, bytes) = send_body(
            router,
            Method::PATCH,
            "/api/settings",
            token,
            "application/json",
            serde_json::to_vec(&body).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    async fn backup_keys(router: &Router, token: &str) -> Vec<String> {
        let (status, body) = send(router, Method::GET, "/api/backups", Some(token)).await;
        assert_eq!(status, StatusCode::OK);
        body.as_array()
            .unwrap()
            .iter()
            .map(|item| item["key"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn backups_s3_upload_list_download_delete_round_trip() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;

        let (body, content_type) = multipart_body("uploaded.zip", &empty_zip());
        let (status, _, _) = send_body(
            &router,
            Method::POST,
            "/api/backups/upload",
            &token,
            &content_type,
            body,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(server.keys(), vec!["uploaded.zip"]);
        let object = server.object("uploaded.zip").unwrap();
        assert_eq!(object.content_type, "application/zip");

        // The upload is a single PUT at the bucket root.
        let put = server
            .requests()
            .into_iter()
            .find(|request| request.method == "PUT")
            .expect("put request");
        assert_eq!(put.path(), "/test-bucket/uploaded.zip");

        assert_eq!(backup_keys(&router, &token).await, vec!["uploaded.zip"]);
        let (status, body) = send(&router, Method::GET, "/api/backups", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[0]["size"], 22);
        assert!(body[0]["modified"].as_str().unwrap().ends_with('Z'));

        // Download streams the S3 object with Go's headers. Like PocketBase's
        // `backupDownload`, the endpoint ignores the Authorization header and
        // authorizes through a short-lived file token instead.
        let (status, body) = send(&router, Method::POST, "/api/files/token", Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let file_token = body["token"].as_str().expect("file token").to_owned();

        // A superuser Authorization header without the file-token query
        // parameter is not enough (Go returns InsufficientPermissionsError).
        let (status, body) = send(
            &router,
            Method::GET,
            "/api/backups/uploaded.zip",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["message"],
            "Insufficient permissions to access the resource."
        );
        assert_eq!(body["data"], serde_json::json!({}));

        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri(format!("/api/backups/uploaded.zip?token={file_token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/zip"
        );
        assert_eq!(
            response.headers().get(header::CONTENT_LENGTH).unwrap(),
            "22"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), empty_zip().as_slice());

        // Delete removes the S3 object; a missing key is a 404 on download.
        let (status, body) = send(
            &router,
            Method::DELETE,
            "/api/backups/uploaded.zip",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert!(server.keys().is_empty());
        assert!(backup_keys(&router, &token).await.is_empty());

        let request = HttpRequest::builder()
            .method(Method::GET)
            .uri(format!("/api/backups/uploaded.zip?token={file_token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(body["message"], "The requested resource wasn't found.");
        assert_eq!(body["data"], serde_json::json!({}));
    }

    #[tokio::test]
    async fn backups_settings_toggle_switches_local_and_s3() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        // Local is the default: a file in pb_data/backups is listed.
        let local_dir = app.config().data_dir.join("backups");
        tokio::fs::create_dir_all(&local_dir).await.unwrap();
        tokio::fs::write(local_dir.join("local.zip"), b"local")
            .await
            .unwrap();
        assert_eq!(backup_keys(&router, &token).await, vec!["local.zip"]);

        // Enabling settings.backups.s3 switches the whole endpoint to the bucket.
        let server = S3Mock::start();
        patch_settings(
            &router,
            &token,
            serde_json::json!({"backups": {"s3": server.config()}}),
        )
        .await;
        assert!(backup_keys(&router, &token).await.is_empty());

        server.put("remote.zip", b"remote", std::time::SystemTime::now());
        assert_eq!(backup_keys(&router, &token).await, vec!["remote.zip"]);

        // Disabling it restores the local filesystem (local.zip is untouched).
        patch_settings(
            &router,
            &token,
            serde_json::json!({"backups": {"s3": {"enabled": false}}}),
        )
        .await;
        assert_eq!(backup_keys(&router, &token).await, vec!["local.zip"]);
    }

    #[tokio::test]
    async fn backups_create_uses_s3_and_pocketbase_key_naming() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;

        // Explicit name + PocketBase's generated `pb_backup_<app>_<ts>.zip`.
        let (status, _, _) = send_body(
            &router,
            Method::POST,
            "/api/backups",
            &token,
            "application/json",
            br#"{"name":"nightly.zip"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let object = server.object("nightly.zip").expect("uploaded archive");
        assert_eq!(object.content_type, "application/zip");

        let (status, _, _) = send_body(
            &router,
            Method::POST,
            "/api/backups",
            &token,
            "application/json",
            Vec::new(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let generated = server
            .keys()
            .into_iter()
            .find(|key| key.starts_with("pb_backup_acme_"))
            .expect("generated backup name");
        assert!(generated.ends_with(".zip"), "{generated}");
        assert!(
            !app.config().data_dir.join("backups").exists(),
            "no local backups dir for S3"
        );

        // Duplicate names fail the unique-name validator.
        let (status, _, bytes) = send_body(
            &router,
            Method::POST,
            "/api/backups",
            &token,
            "application/json",
            br#"{"name":"nightly.zip"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            value["data"]["name"]["code"],
            "validation_backup_name_exists"
        );

        // Invalid names use Go's match validator envelope.
        let (status, _, bytes) = send_body(
            &router,
            Method::POST,
            "/api/backups",
            &token,
            "application/json",
            br#"{"name":"!test.zip"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["data"]["name"]["code"], "validation_match_invalid");
        assert_eq!(
            value["message"],
            "An error occurred while validating the submitted data."
        );
    }

    /// PocketBase takes the auxiliary snapshot with `VACUUM INTO` on
    /// `AuxConcurrentDB()` (its pooled builder); `POST /api/backups` must
    /// borrow that connection from `App::aux_db` instead of opening a private
    /// one.
    #[tokio::test]
    async fn backups_create_snapshots_auxiliary_through_the_pooled_handle() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;

        // Disable request logging so a background `_logs` flush cannot add an
        // unrelated auxiliary acquisition while this test measures.
        let mut settings = (*app.settings()).clone();
        settings.logs.max_days = 0;
        app.save_settings(settings).await.expect("disable logs");
        assert_eq!(app.aux_db().read_pool_size(), 20);

        let before = app.aux_db().read_pool_acquisitions();
        let (status, _, _) = send_body(
            &router,
            Method::POST,
            "/api/backups",
            &token,
            "application/json",
            br#"{"name":"aux-pool.zip"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(
            app.aux_db().read_pool_acquisitions(),
            before + 1,
            "the auxiliary VACUUM INTO must borrow from App::aux_db"
        );
        assert_eq!(app.aux_db().read_pool_size(), 20);
        assert_eq!(backup_keys(&router, &token).await, vec!["aux-pool.zip"]);
    }

    #[tokio::test]
    async fn autobackup_cron_uses_s3_and_enforces_retention() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;

        let now = std::time::SystemTime::now();
        let old = now - Duration::from_secs(3600);
        server.put("@auto_pb_backup_acme_20260101000001.zip", b"old-1", old);
        server.put("@auto_pb_backup_acme_20260101000002.zip", b"old-2", old);

        patch_settings(
            &router,
            &token,
            serde_json::json!({"backups": {"cron": "0 * * * *", "cronMaxKeep": 2}}),
        )
        .await;

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/crons/__pbAutoBackup__",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        // The job runs fire-and-forget: wait for the archive to be created and
        // the oldest seeded backup to be pruned (maxKeep = 2).
        let mut keys = Vec::new();
        for _ in 0..400 {
            keys = backup_keys(&router, &token).await;
            if keys.len() == 2
                && !keys.contains(&"@auto_pb_backup_acme_20260101000001.zip".to_owned())
                && keys
                    .iter()
                    .any(|key| key.starts_with("@auto_pb_backup_acme_"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(keys.len(), 2, "remaining backups: {keys:?}");
        assert!(
            !keys.contains(&"@auto_pb_backup_acme_20260101000001.zip".to_owned()),
            "oldest auto backup was not pruned: {keys:?}"
        );
        assert!(
            keys.contains(&"@auto_pb_backup_acme_20260101000002.zip".to_owned()),
            "newer auto backup was pruned: {keys:?}"
        );
        assert!(
            keys.iter()
                .any(|key| key.starts_with("@auto_pb_backup_acme_")
                    && key != "@auto_pb_backup_acme_20260101000002.zip"),
            "the cron did not create a new backup: {keys:?}"
        );
    }

    #[tokio::test]
    async fn backups_s3_list_failure_uses_go_raw_error_envelope() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;
        server.fail_requests();

        let (status, body) = send(&router, Method::GET, "/api/backups", Some(&token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["data"], serde_json::json!({}));
        let message = body["message"].as_str().unwrap();
        assert!(
            message.starts_with("Failed to retrieve backup items. Raw error: \n"),
            "{message}"
        );
    }

    // -----------------------------------------------------------------
    // Backup restore (S3 download-then-restore + local swap)
    // -----------------------------------------------------------------

    fn dir_names(path: &std::path::Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(path) else {
            return Vec::new();
        };
        entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    }

    type RecordedOutcome = std::sync::Arc<std::sync::Mutex<Option<ferrobase_core::RestoreOutcome>>>;

    fn recording_restart() -> (ferrobase_core::RestartHandler, RecordedOutcome) {
        let outcome: RecordedOutcome = std::sync::Arc::new(std::sync::Mutex::new(None));
        let recorded = std::sync::Arc::clone(&outcome);
        let handler: ferrobase_core::RestartHandler =
            std::sync::Arc::new(move |value: &ferrobase_core::RestoreOutcome| {
                *recorded.lock().unwrap() = Some(value.clone());
            });
        (handler, outcome)
    }

    async fn wait_for_restore(outcome: &RecordedOutcome) -> ferrobase_core::RestoreOutcome {
        for _ in 0..800 {
            if let Some(value) = outcome.lock().unwrap().clone() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the backup restore did not finish");
    }

    /// Process-wide tracing capture used by the restore regression tests.
    ///
    /// A test binary can install one global subscriber; the first test that
    /// needs it installs the capture and every later test reuses the same
    /// buffer. Events from parallel tests are filtered by key/message.
    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl CapturedLogs {
        fn install() -> Self {
            static INSTALLED: std::sync::OnceLock<CapturedLogs> = std::sync::OnceLock::new();
            INSTALLED
                .get_or_init(|| {
                    let logs = CapturedLogs::default();
                    let subscriber = LogCaptureSubscriber {
                        logs: std::sync::Arc::clone(&logs.0),
                    };
                    let _ = tracing::subscriber::set_global_default(subscriber);
                    logs
                })
                .clone()
        }

        fn snapshot(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    struct LogCaptureSubscriber {
        logs: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl tracing::Subscriber for LogCaptureSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct Visitor(Vec<String>);
            impl tracing::field::Visit for Visitor {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push(format!("{}={:?}", field.name(), value));
                }
            }

            let mut visitor = Visitor(Vec::new());
            event.record(&mut visitor);
            self.logs.lock().unwrap().push(format!(
                "{} {}",
                event.metadata().level(),
                visitor.0.join(" ")
            ));
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// Waits for the background restore failure log for `key` and returns it.
    async fn wait_for_restore_failure_log(logs: &CapturedLogs, key: &str) -> String {
        for _ in 0..800 {
            if let Some(line) = logs
                .snapshot()
                .into_iter()
                .find(|line| line.contains("Failed to restore backup") && line.contains(key))
            {
                return line;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "no restore failure log for {key:?}; captured: {:?}",
            logs.snapshot()
        );
    }

    async fn wait_for_idle_backups(app: &App) {
        for _ in 0..800 {
            if app.backups().active_operation().is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "the backup slot was not released; active: {:?}",
            app.backups().active_operation()
        );
    }

    async fn create_s3_backup(router: &Router, token: &str, name: &str) {
        let (status, _, _) = send_body(
            router,
            Method::POST,
            "/api/backups",
            token,
            "application/json",
            format!(r#"{{"name":"{name}"}}"#).into_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn backups_restore_s3_downloads_archive_and_swaps_pb_data() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;
        create_s3_backup(&router, &token, "restore_me.zip").await;
        assert!(server.object("restore_me.zip").is_some());

        let (handler, outcome) = recording_restart();
        app.set_restart_handler(handler);

        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/restore_me.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        let outcome = wait_for_restore(&outcome).await;
        match &outcome {
            ferrobase_core::RestoreOutcome::Restored(report) => {
                assert_eq!(report.backup, "restore_me.zip");
                assert!(
                    report.files_restored >= 1,
                    "files: {}",
                    report.files_restored
                );
            }
            other => panic!("expected a restored outcome, got {other:?}"),
        }

        // The archive was streamed from the bucket root with `GET Object`.
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.method == "GET"
                    && request.path() == "/test-bucket/restore_me.zip"),
            "missing GET Object request"
        );

        let data_dir = app.config().data_dir.clone();
        assert!(
            data_dir.join("data.db").is_file(),
            "the restored data.db is missing"
        );
        let leftovers = dir_names(&data_dir.join(".pb_temp_to_delete"));
        assert!(
            !leftovers
                .iter()
                .any(|name| name.starts_with("pb_restore_zip_")),
            "temporary archive not removed: {leftovers:?}"
        );
        assert!(
            leftovers
                .iter()
                .any(|name| name.starts_with("old_pb_data_")),
            "rollback copy missing: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn backups_restore_s3_respects_the_configured_download_cap_before_streaming() {
        // A tiny runtime cap stands in for the operator-tunable 20 GiB default:
        // the `HEAD Object` pre-check must reject the archive before any `GET`
        // streams bytes into `pb_data`.
        let (app, router) = test_app_with_backup_max_download_bytes(16).await;
        assert_eq!(app.config().backup_max_download_bytes, 16);
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;
        create_s3_backup(&router, &token, "too_big.zip").await;
        assert!(server.object("too_big.zip").is_some());

        let data_dir = app.config().data_dir.clone();
        let data_before = std::fs::read(data_dir.join("data.db")).unwrap();
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/too_big.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        wait_for_idle_backups(&app).await;

        // The live database was never replaced and no archive was streamed:
        // only the two `HEAD Object` checks (handler + staging pre-check) ran.
        assert_eq!(
            std::fs::read(data_dir.join("data.db")).unwrap(),
            data_before
        );
        assert!(
            !server
                .requests()
                .iter()
                .any(|request| request.method == "GET"
                    && request.path() == "/test-bucket/too_big.zip"),
            "the download started despite the configured cap"
        );
        let leftovers = dir_names(&data_dir.join(".pb_temp_to_delete"));
        assert!(
            !leftovers
                .iter()
                .any(|name| name.starts_with("pb_restore_zip_")),
            "a temporary archive was created despite the pre-check: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn backups_restore_s3_missing_key_answers_go_400() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;

        // A same-named file in the local backups directory must not satisfy an
        // S3-backed restore: existence uses `HEAD Object`, not a local path.
        let local_dir = app.config().data_dir.join("backups");
        std::fs::create_dir_all(&local_dir).unwrap();
        std::fs::write(local_dir.join("local_only.zip"), empty_zip()).unwrap();

        for key in ["missing.zip", "local_only.zip"] {
            let (status, body) = send(
                &router,
                Method::POST,
                &format!("/api/backups/{key}/restore"),
                Some(&token),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{key}");
            assert_eq!(
                body,
                serde_json::json!({
                    "status": 400,
                    "message": "Missing or invalid backup file.",
                    "data": {},
                }),
                "{key}"
            );
        }
        assert!(app.backups().active_operation().is_none());
    }

    #[tokio::test]
    async fn backups_restore_s3_download_failure_keeps_serving_without_restart() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;
        let key = format!("restore_fail_{}.zip", next_id());
        create_s3_backup(&router, &token, &key).await;

        // A file that is not part of the backup proves the data directory was
        // never swapped by the failed restore.
        let data_dir = app.config().data_dir.clone();
        std::fs::write(data_dir.join("sentinel.txt"), b"old-data").unwrap();

        server.fail_downloads();
        let (handler, outcome) = recording_restart();
        app.set_restart_handler(handler);
        let logs = CapturedLogs::install();

        let (status, body) = send(
            &router,
            Method::POST,
            &format!("/api/backups/{key}/restore"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);

        // The background staging failure is logged with Go's
        // `[key: <object>]` driver prefix, exactly like PocketBase.
        let line = wait_for_restore_failure_log(&logs, &key).await;
        assert!(
            line.contains(&format!("[key: {key}]")),
            "missing Go-style key prefix: {line}"
        );
        assert!(
            line.contains("500") && line.contains("download failed"),
            "unexpected driver error: {line}"
        );

        // The failure happens before quiescing: no restart handler ran, the
        // database pools stay open and the server keeps answering requests.
        // (A re-exec would close the listener and drop in-flight requests.)
        assert!(
            outcome.lock().unwrap().is_none(),
            "a download failure must not restart the process"
        );
        wait_for_idle_backups(&app).await;
        assert!(
            !app.db().is_closed().await,
            "the database pools were closed before the download failed"
        );
        let captured = logs.snapshot();
        assert!(
            !captured.iter().any(|line| {
                (line.contains("backup archive staged") || line.contains("quiescing the process"))
                    && line.contains(&key)
            }),
            "a failed download must not reach the quiesce step: {captured:?}"
        );
        let (health_status, _) = send(&router, Method::GET, "/api/health", None).await;
        assert_eq!(health_status, StatusCode::OK);
        let (list_status, list_body) =
            send(&router, Method::GET, "/api/backups", Some(&token)).await;
        assert_eq!(list_status, StatusCode::OK, "{list_body}");
        assert!(
            list_body
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["key"] == key)),
            "the server must still serve database-backed requests: {list_body}"
        );

        // The failure is not destructive: old data and files stay, and no
        // leftover download/stage/rollback directory remains.
        assert_eq!(
            std::fs::read(data_dir.join("sentinel.txt")).unwrap(),
            b"old-data"
        );
        assert!(data_dir.join("data.db").is_file());
        let leftovers = dir_names(&data_dir.join(".pb_temp_to_delete"));
        assert!(
            !leftovers
                .iter()
                .any(|name| name.starts_with("pb_restore_zip_")),
            "partial archive not removed: {leftovers:?}"
        );
        assert!(
            !leftovers.iter().any(|name| name.starts_with("pb_restore_")),
            "staged restore left behind: {leftovers:?}"
        );
        assert!(
            !leftovers
                .iter()
                .any(|name| name.starts_with("old_pb_data_")),
            "the data directory was swapped despite the download failure: {leftovers:?}"
        );

        // Exactly one `GET Object`: the default has no retry loop.
        let downloads = server
            .requests()
            .iter()
            .filter(|request| {
                request.method == "GET" && request.path() == format!("/test-bucket/{key}")
            })
            .count();
        assert_eq!(downloads, 1, "unexpected S3 download count");
        assert!(server.object(&key).is_some(), "the archive must stay in S3");
    }

    #[tokio::test]
    async fn backups_restore_invalid_local_archive_keeps_serving_without_restart() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let data_dir = app.config().data_dir.clone();
        let backups_dir = data_dir.join("backups");
        std::fs::create_dir_all(&backups_dir).unwrap();
        let key = format!("broken_{}.zip", next_id());
        std::fs::write(backups_dir.join(&key), b"this is not a zip archive").unwrap();
        std::fs::write(data_dir.join("sentinel.txt"), b"old-data").unwrap();

        let (handler, outcome) = recording_restart();
        app.set_restart_handler(handler);
        let logs = CapturedLogs::install();

        let (status, _) = send(
            &router,
            Method::POST,
            &format!("/api/backups/{key}/restore"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // The extraction failure is async (like Go) and must not restart.
        let line = wait_for_restore_failure_log(&logs, &key).await;
        assert!(
            line.contains("error=") && line.contains(&key),
            "unexpected failure log: {line}"
        );
        assert!(
            outcome.lock().unwrap().is_none(),
            "an invalid archive must not restart the process"
        );
        wait_for_idle_backups(&app).await;
        assert!(
            !app.db().is_closed().await,
            "the database pools were closed before the archive was validated"
        );
        assert!(
            !logs.snapshot().iter().any(|line| {
                (line.contains("backup archive staged") || line.contains("quiescing the process"))
                    && line.contains(&key)
            }),
            "an invalid archive must not reach the quiesce step"
        );
        let (health_status, _) = send(&router, Method::GET, "/api/health", None).await;
        assert_eq!(health_status, StatusCode::OK);

        assert_eq!(
            std::fs::read(data_dir.join("sentinel.txt")).unwrap(),
            b"old-data"
        );
        assert!(data_dir.join("data.db").is_file());
        let leftovers = dir_names(&data_dir.join(".pb_temp_to_delete"));
        assert!(
            !leftovers
                .iter()
                .any(|name| name.starts_with("pb_restore_") || name.starts_with("old_pb_data_")),
            "invalid archive left scratch directories: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn backups_restore_busy_slot_answers_go_400() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        let server = S3Mock::start();
        enable_backups_s3(&app, server.config()).await;

        // The busy check runs before the existence check, like Go; the key is
        // not even present in the bucket.
        let guard = app.backups().begin_operation("in-flight.zip").unwrap();
        let (status, body) = send(
            &router,
            Method::POST,
            "/api/backups/in-flight.zip/restore",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            serde_json::json!({
                "status": 400,
                "message": "Try again later - another backup/restore process has already been started.",
                "data": {},
            })
        );
        assert_eq!(
            app.backups().active_operation().as_deref(),
            Some("in-flight.zip")
        );
        assert!(
            server.requests().is_empty(),
            "a busy restore must not query the backup storage"
        );

        drop(guard);
        assert!(app.backups().active_operation().is_none());
    }

    #[tokio::test]
    async fn backup_download_accepts_the_query_file_token_and_rejects_headers() {
        let (app, router) = test_app().await;
        let superuser = superuser_token(&app).await;
        let file_token = superuser_file_token(&app).await;
        let payload = b"PK\x03\x04backup-archive".to_vec();
        seed_backup(&app, "manual_probe.zip", &payload);

        // The dashboard's credential: `?token=<superuser file token>`, no header.
        let response = send_raw(
            &router,
            Method::GET,
            &format!("/api/backups/manual_probe.zip?token={file_token}"),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"manual_probe.zip\""
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            payload.len().to_string()
        );
        assert_eq!(read_body(response).await, payload);

        // HEAD mirrors the status/headers without a body.
        let response = send_raw(
            &router,
            Method::HEAD,
            &format!("/api/backups/manual_probe.zip?token={file_token}"),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            payload.len().to_string()
        );
        assert!(read_body(response).await.is_empty());

        // A superuser Authorization header alone is NOT a download credential
        // in PocketBase; only the file token is (`apis/backup.go`).
        let response = send_raw(
            &router,
            Method::GET,
            "/api/backups/manual_probe.zip",
            Some(&superuser),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            serde_json::from_slice::<Value>(&read_body(response).await).unwrap(),
            serde_json::json!({
                "status": 403,
                "message": "Insufficient permissions to access the resource.",
                "data": {},
            })
        );

        // Invalid or non-file tokens are rejected the same way.
        for token in ["bogus", superuser.as_str()] {
            let response = send_raw(
                &router,
                Method::GET,
                &format!("/api/backups/manual_probe.zip?token={token}"),
                None,
            )
            .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "token {token}");
        }
    }

    #[tokio::test]
    async fn backup_download_sets_go_cache_and_conditional_headers() {
        let (app, router) = test_app().await;
        let _superuser = superuser_token(&app).await;
        let file_token = superuser_file_token(&app).await;
        // Larger than the 256 KiB inline threshold, so the archive is
        // streamed from disk instead of being buffered by the handler.
        let payload: Vec<u8> = (0..512 * 1024).map(|index| (index % 251) as u8).collect();
        seed_backup(&app, "manual_probe.zip", &payload);
        let uri = format!("/api/backups/manual_probe.zip?token={file_token}");

        // Go's `fsys.Serve` -> `http.ServeContent` metadata.
        let response = send_raw(&router, Method::GET, &uri, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "max-age=2592000, stale-while-revalidate=86400"
        );
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            response.headers()["content-security-policy"],
            "default-src 'none'; media-src 'self'; style-src 'unsafe-inline'; sandbox"
        );
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/zip");
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"manual_probe.zip\""
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            payload.len().to_string()
        );
        assert!(
            response.body().size_hint().exact().is_none(),
            "a local backup download must stream from disk"
        );
        let last_modified = response.headers()[header::LAST_MODIFIED]
            .to_str()
            .expect("HTTP date")
            .to_owned();
        assert!(last_modified.ends_with(" GMT"), "{last_modified}");
        assert_eq!(read_body(response).await, payload);

        // HEAD keeps the full metadata but sends no body.
        let response = send_raw(&router, Method::HEAD, &uri, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            payload.len().to_string()
        );
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert!(read_body(response).await.is_empty());

        // Single byte range -> 206.
        let response =
            send_with_headers(&router, Method::GET, &uri, None, &[("Range", "bytes=0-9")]).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE],
            format!("bytes 0-9/{}", payload.len())
        );
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "10");
        assert_eq!(read_body(response).await, payload[..10].to_vec());

        // Multiple ranges -> Go's multipart/byteranges body.
        let response = send_with_headers(
            &router,
            Method::GET,
            &uri,
            None,
            &[("Range", "bytes=0-1,4-5")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert!(
            response.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("multipart/byteranges; boundary=")
        );

        // `If-Modified-Since` -> 304 without representation metadata.
        let response = send_with_headers(
            &router,
            Method::GET,
            &uri,
            None,
            &[("If-Modified-Since", last_modified.as_str())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert!(!response.headers().contains_key(header::CONTENT_TYPE));
        assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
        assert_eq!(
            response.headers()[header::LAST_MODIFIED],
            last_modified.as_str()
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "max-age=2592000, stale-while-revalidate=86400"
        );
        assert!(read_body(response).await.is_empty());

        // `If-Unmodified-Since` in the past -> Go's 412.
        let response = send_with_headers(
            &router,
            Method::GET,
            &uri,
            None,
            &[("If-Unmodified-Since", "Mon, 30 Nov 2020 00:00:00 GMT")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);

        // Unsatisfiable range -> Go's plain-text 416.
        let response = send_with_headers(
            &router,
            Method::GET,
            &uri,
            None,
            &[("Range", "bytes=999999-")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            read_body(response).await,
            b"invalid range: failed to overlap\n"
        );
    }

    #[tokio::test]
    async fn backup_download_unknown_key_uses_the_generic_404() {
        let (app, router) = test_app().await;
        let _superuser = superuser_token(&app).await;
        let file_token = superuser_file_token(&app).await;

        let response = send_raw(
            &router,
            Method::GET,
            &format!("/api/backups/nope.zip?token={file_token}"),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_slice(&read_body(response).await).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "status": 404,
                "message": "The requested resource wasn't found.",
                "data": {},
            })
        );
    }

    #[tokio::test]
    async fn backup_list_hides_attrs_sidecars() {
        let (app, router) = test_app().await;
        let token = superuser_token(&app).await;
        seed_backup(&app, "manual_probe.zip", b"zip");
        std::fs::write(
            app.config().data_dir.join("backups/manual_probe.zip.attrs"),
            b"{}",
        )
        .unwrap();

        let (status, body) = send(&router, Method::GET, "/api/backups", Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        let keys: Vec<&str> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["manual_probe.zip"]);
    }

    /// D: `GET /api/crons/{id}` is the static-file `File not found.` 404 (the
    /// path only has a POST route); other unsupported methods are the generic
    /// resource 404. Both happen before auth.
    #[tokio::test]
    async fn cron_run_unsupported_methods_match_go() {
        let (_app, router) = test_app().await;

        let (status, body) = send(&router, Method::GET, "/api/crons/foo", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "File not found.");

        let (status, _body) = send(&router, Method::HEAD, "/api/crons/foo", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        for method in [Method::PUT, Method::PATCH, Method::DELETE] {
            let (status, body) = send(&router, method, "/api/crons/foo", None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body["message"], "The requested resource wasn't found.");
        }

        let (status, _body) = send(&router, Method::POST, "/api/crons/foo", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// `on_backup_create` fires after `POST /api/backups` stored the archive and
    /// `on_backup_restore` fires after the live restore committed (before the
    /// restart handler runs).
    #[tokio::test]
    async fn backup_create_and_restore_fire_the_core_hooks() {
        let dir = temp_dir("backup-hooks");
        let config = ferrobase_core::Config::new(&dir, "127.0.0.1:0".parse().unwrap(), true);
        let mut app = App::new(config);

        type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, ferrobase_core::BackupAction)>>>;
        let seen: Seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        let created = std::sync::Arc::clone(&seen);
        app.hooks_mut().on_backup_create.bind(move |event| {
            let created = std::sync::Arc::clone(&created);
            let name = event.name.clone();
            let action = event.action;
            Box::pin(async move {
                created.lock().unwrap().push((name, action));
                Ok(())
            })
        });
        let restored = std::sync::Arc::clone(&seen);
        app.hooks_mut().on_backup_restore.bind(move |event| {
            let restored = std::sync::Arc::clone(&restored);
            let name = event.name.clone();
            let action = event.action;
            Box::pin(async move {
                restored.lock().unwrap().push((name, action));
                Ok(())
            })
        });

        app.bootstrap().await.expect("bootstrap");
        let app = std::sync::Arc::new(app);
        let router = crate::router::router(std::sync::Arc::clone(&app));
        let token = superuser_token(&app).await;

        let (status, body) = send(&router, Method::POST, "/api/backups", Some(&token)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        wait_for_idle_backups(&app).await;

        let (backup, action) = {
            let seen = seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                1,
                "create must fire exactly one event: {seen:?}"
            );
            seen[0].clone()
        };
        assert_eq!(action, ferrobase_core::BackupAction::Create);
        assert!(
            app.config()
                .data_dir
                .join("backups")
                .join(&backup)
                .is_file(),
            "the created archive {backup:?} is missing"
        );

        let (handler, outcome) = recording_restart();
        app.set_restart_handler(handler);
        let (status, _) = send(
            &router,
            Method::POST,
            &format!("/api/backups/{backup}/restore"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let outcome = wait_for_restore(&outcome).await;
        assert!(
            matches!(outcome, ferrobase_core::RestoreOutcome::Restored(_)),
            "expected a restored outcome, got {outcome:?}"
        );

        // `trigger_backup_restore` is awaited before `restart_after_restore`,
        // so the handler has run by the time the restart outcome is recorded.
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "restore must fire one event: {seen:?}");
        assert_eq!(seen[1].0, backup);
        assert_eq!(seen[1].1, ferrobase_core::BackupAction::Restore);

        drop(seen);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod parse_name_tests {
    use super::parse_backup_name;

    #[test]
    fn blank_backup_name_is_treated_as_absent() {
        // The dashboard always submits `{"name":""}` for auto-generated names.
        assert_eq!(parse_backup_name(br#"{"name":""}"#).unwrap(), None);
        assert_eq!(parse_backup_name(br#"{"name":"  "}"#).unwrap(), None);
        assert_eq!(
            parse_backup_name(br#"{"name":"nightly.zip"}"#).unwrap(),
            Some("nightly.zip".to_owned())
        );
    }
}
