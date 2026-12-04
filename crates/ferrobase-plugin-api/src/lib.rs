//! Stable, compile-time plugin boundary for Ferrobase.
//!
//! Ferrobase intentionally does **not** embed a JavaScript runtime and does not
//! load `pb_hooks/*.js`. Extension code is ordinary Rust, compiled into the
//! binary through the `ferrobase_core::Plugin` trait.
//!
//! This crate exists so that event payloads (and, later, the hook ABI) can be
//! versioned independently from the core. Keeping this boundary separate means a
//! future out-of-process or WASM host can be added without touching the core
//! hook semantics.

pub use ferrobase_filter::Expr;

/// Version of the compile-time plugin contract.
///
/// Bump only on breaking changes to [`Expr`] or the hook event payloads.
///
/// Version 2 removed the never-triggered record hook variants; a plugin built
/// against version 1 and matching those variants must be updated.
///
/// Version 3 adds the settings/backup/collection/record event kinds that the
/// core now actually triggers, plus the mailer/file/realtime kinds
/// (`MailerSend`, `FileDownload`, `FileToken`, `RealtimeConnect`,
/// `RealtimeSubscribe`, `RealtimeMessageSend`), the API request kinds
/// (`RecordCreateRequest`, `RecordUpdateRequest`, `RecordDeleteRequest`,
/// `RecordsListRequest`, `RecordViewRequest`) and the model lifecycle kinds
/// (`ModelValidate`, `ModelCreate`, ... `ModelAfterDeleteError`). The variants
/// are additive, so the contract version stays 3; a plugin may still assert the
/// new events exist.
///
/// Growing [`HookKind`] is additive by design: the 88 kinds now cover every
/// PocketBase v0.42.3 runtime hook (record, collection, auth, mailer, settings,
/// batch, file, realtime and the host-only `Serve`). Adding a variant does
/// **not** bump this constant, because an existing plugin's `match` keeps
/// compiling through `#[non_exhaustive]`. Version 4 is reserved for a change to
/// a hook event payload field or to the [`Expr`] shape.
pub const ABI_VERSION: u32 = 3;

/// The lifecycle points a plugin can observe.
///
/// Every kind here has a matching host slot: an `AppHooks` field, or
/// `ServerBuilder::on_serve` for [`HookKind::Serve`]. `AppHooks::is_bound` and
/// `AppHooks::bound_kinds` (in `ferrobase-core`) report which slots currently
/// have a handler, and each field documents its exact trigger point. The model
/// hooks (`ModelValidate`, `ModelCreate`, ...) and the record hooks (`RecordCreate`,
/// ...) are distinct layers: the model slots fire inside the shared record
/// pipeline below the record slots, and the API request hooks
/// (`RecordCreateRequest`, `RecordsListRequest`, ...) fire at the start of the
/// HTTP record handlers. Model hooks fire for records (create, update, delete),
/// collection writes, and `_logs` request-activity rows written outside both
/// pipelines; other arbitrary tables are not wired yet. The enum is deliberately
/// non-exhaustive so new, implemented events can be added without breaking
/// downstream matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum HookKind {
    /// Fired once after the app finished bootstrapping.
    Bootstrap,
    /// Fired when the current bootstrap state is released: explicitly through
    /// `App::clear_bootstrap`, after `OnTerminate` during a graceful stop, or
    /// before a re-bootstrap. It does not fire when the process exits without a
    /// terminate sequence.
    ///
    /// PocketBase has no dedicated clear hook; `OnBootstrapClear` is the Ferrobase
    /// side name for the same lifecycle point.
    BootstrapClear,
    /// Fired when the process is shutting down.
    Terminate,
    /// Fired once after the host HTTP server starts listening
    /// (PocketBase's `OnServe`).
    ///
    /// This kind is not an `AppHooks` slot: it is bound through
    /// `ServerBuilder::on_serve` in the host crate, so
    /// `AppHooks::is_bound(HookKind::Serve)` is always `false`.
    Serve,
    /// Fired before a new record-filesystem is created
    /// (`on_filesystem_create`, PocketBase's `OnFilesystemCreate`).
    ///
    /// The event starts with an empty filesystem; a handler may set its own and
    /// the terminal default only builds the local/S3 one when it is still empty.
    /// This is a real `AppHooks` slot, unlike [`HookKind::Serve`].
    FilesystemCreate,
    /// Fired after a settings snapshot was published (`on_settings_reload`).
    ///
    /// PocketBase's `OnSettingsReload`; also fires during the initial bootstrap
    /// because PocketBase's bootstrap calls `ReloadSettings`.
    SettingsReload,
    /// Fired at the start of `GET /api/settings` (`on_settings_list_request`,
    /// PocketBase's `OnSettingsListRequest`).
    SettingsListRequest,
    /// Fired before `PATCH /api/settings` applies the patch
    /// (`on_settings_update_request`, PocketBase's
    /// `OnSettingsUpdateRequest`).
    SettingsUpdateRequest,
    /// Fired after a backup archive was created (`on_backup_create`).
    BackupCreate,
    /// Fired after a live restore committed the archive and before the process
    /// restarts (`on_backup_restore`).
    BackupRestore,
    /// Fired at the collection create model stage, before the row is written
    /// (`on_collection_create`, PocketBase's `OnCollectionCreate`).
    CollectionCreate,
    /// Fired at the collection update model stage, before the row is written
    /// (`on_collection_update`, PocketBase's `OnCollectionUpdate`).
    CollectionUpdate,
    /// Fired at the collection delete model stage, before the reference check
    /// (`on_collection_delete`, PocketBase's `OnCollectionDelete`).
    CollectionDelete,
    /// Fired before a collection create/update is schema-validated
    /// (`on_collection_validate`, PocketBase's `OnCollectionValidate`).
    CollectionValidate,
    /// Fired after collection validation and before the create SQL
    /// (`on_collection_create_execute`, PocketBase's
    /// `OnCollectionCreateExecute`).
    CollectionCreateExecute,
    /// Fired after collection validation and before the update SQL
    /// (`on_collection_update_execute`, PocketBase's
    /// `OnCollectionUpdateExecute`).
    CollectionUpdateExecute,
    /// Fired after the collection row load and before the delete transaction
    /// (`on_collection_delete_execute`, PocketBase's
    /// `OnCollectionDeleteExecute`).
    CollectionDeleteExecute,
    /// Fired at the start of a collection create request
    /// (`on_collection_create_request`, PocketBase's
    /// `OnCollectionCreateRequest`). Untagged, like PocketBase's collection
    /// request hooks.
    CollectionCreateRequest,
    /// Fired at the start of a collection update request
    /// (`on_collection_update_request`, PocketBase's
    /// `OnCollectionUpdateRequest`). Untagged.
    CollectionUpdateRequest,
    /// Fired at the start of a collection delete request
    /// (`on_collection_delete_request`, PocketBase's
    /// `OnCollectionDeleteRequest`). Untagged.
    CollectionDeleteRequest,
    /// Fired at the start of a collection view request
    /// (`on_collection_view_request`, PocketBase's
    /// `OnCollectionViewRequest`). Untagged.
    CollectionViewRequest,
    /// Fired at the start of `GET /api/collections`
    /// (`on_collections_list_request`, PocketBase's
    /// `OnCollectionsListRequest`). Untagged.
    CollectionsListRequest,
    /// Fired at the start of `PUT /api/collections/import`
    /// (`on_collections_import_request`, PocketBase's
    /// `OnCollectionsImportRequest`). Untagged.
    CollectionsImportRequest,
    /// Fired after a collection create committed
    /// (`on_collection_after_create_success`, PocketBase's
    /// `OnCollectionAfterCreateSuccess`).
    CollectionAfterCreateSuccess,
    /// Fired when a collection create failed
    /// (`on_collection_after_create_error`, PocketBase's
    /// `OnCollectionAfterCreateError`).
    CollectionAfterCreateError,
    /// Fired after a collection update committed
    /// (`on_collection_after_update_success`, PocketBase's
    /// `OnCollectionAfterUpdateSuccess`).
    CollectionAfterUpdateSuccess,
    /// Fired when a collection update failed
    /// (`on_collection_after_update_error`, PocketBase's
    /// `OnCollectionAfterUpdateError`).
    CollectionAfterUpdateError,
    /// Fired after a collection delete committed
    /// (`on_collection_after_delete_success`, PocketBase's
    /// `OnCollectionAfterDeleteSuccess`).
    CollectionAfterDeleteSuccess,
    /// Fired when a collection delete failed
    /// (`on_collection_after_delete_error`, PocketBase's
    /// `OnCollectionAfterDeleteError`).
    CollectionAfterDeleteError,
    /// Fired immediately before a model save validates its values
    /// (`on_model_validate`, PocketBase's `OnModelValidate`).
    ModelValidate,
    /// Fired at the start of a model create (`on_model_create`, PocketBase's
    /// `OnModelCreate`).
    ModelCreate,
    /// Fired after model-create validation and before the INSERT
    /// (`on_model_create_execute`, PocketBase's `OnModelCreateExecute`).
    ModelCreateExecute,
    /// Fired after a model create committed
    /// (`on_model_after_create_success`, PocketBase's
    /// `OnModelAfterCreateSuccess`).
    ModelAfterCreateSuccess,
    /// Fired when a model create failed (`on_model_after_create_error`,
    /// PocketBase's `OnModelAfterCreateError`).
    ModelAfterCreateError,
    /// Fired at the start of a model update (`on_model_update`, PocketBase's
    /// `OnModelUpdate`).
    ModelUpdate,
    /// Fired after model-update validation and before the UPDATE
    /// (`on_model_update_execute`, PocketBase's `OnModelUpdateExecute`).
    ModelUpdateExecute,
    /// Fired after a model update committed
    /// (`on_model_after_update_success`, PocketBase's
    /// `OnModelAfterUpdateSuccess`).
    ModelAfterUpdateSuccess,
    /// Fired when a model update failed (`on_model_after_update_error`,
    /// PocketBase's `OnModelAfterUpdateError`).
    ModelAfterUpdateError,
    /// Fired at the start of a model delete (`on_model_delete`, PocketBase's
    /// `OnModelDelete`).
    ModelDelete,
    /// Fired after the row was loaded and before the delete transaction
    /// (`on_model_delete_execute`, PocketBase's `OnModelDeleteExecute`).
    ModelDeleteExecute,
    /// Fired after a model delete committed
    /// (`on_model_after_delete_success`, PocketBase's
    /// `OnModelAfterDeleteSuccess`).
    ModelAfterDeleteSuccess,
    /// Fired when a model delete failed (`on_model_after_delete_error`,
    /// PocketBase's `OnModelAfterDeleteError`).
    ModelAfterDeleteError,
    /// Fired around a record create through the Rust `RecordService`:
    /// `on_record_create` before the pipeline, `on_record_create_success` after
    /// the write and `on_record_create_error` on failure.
    RecordCreate,
    /// Fired after a record create succeeded (`on_record_create_success`).
    ///
    /// PocketBase's counterpart is `OnRecordAfterCreateSuccess`; the kind is
    /// named after the host slot it maps to.
    RecordCreateSuccess,
    /// Fired after a record create failed (`on_record_create_error`).
    ///
    /// PocketBase's counterpart is `OnRecordAfterCreateError`.
    RecordCreateError,
    /// Fired around a record update through the Rust `RecordService`
    /// (`on_record_update*`).
    RecordUpdate,
    /// Fired after a record update succeeded (`on_record_update_success`).
    ///
    /// PocketBase's counterpart is `OnRecordAfterUpdateSuccess`.
    RecordUpdateSuccess,
    /// Fired after a record update failed (`on_record_update_error`).
    ///
    /// PocketBase's counterpart is `OnRecordAfterUpdateError`.
    RecordUpdateError,
    /// Fired around a record delete through the Rust `RecordService`
    /// (`on_record_delete*`).
    RecordDelete,
    /// Fired after a record delete succeeded (`on_record_delete_success`).
    ///
    /// PocketBase's counterpart is `OnRecordAfterDeleteSuccess`.
    RecordDeleteSuccess,
    /// Fired after a record delete failed (`on_record_delete_error`).
    ///
    /// PocketBase's counterpart is `OnRecordAfterDeleteError`.
    RecordDeleteError,
    /// Fired before record schema validation on create/update
    /// (`on_record_validate`, PocketBase's `OnRecordValidate`).
    RecordValidate,
    /// Fired after validation and immediately before the INSERT
    /// (`on_record_create_execute`, PocketBase's
    /// `OnRecordCreateExecute`).
    RecordCreateExecute,
    /// Fired after validation and immediately before the UPDATE
    /// (`on_record_update_execute`, PocketBase's
    /// `OnRecordUpdateExecute`).
    RecordUpdateExecute,
    /// Fired after the row load and immediately before the DELETE
    /// (`on_record_delete_execute`, PocketBase's
    /// `OnRecordDeleteExecute`).
    RecordDeleteExecute,
    /// Fired before a record is serialized into an API response
    /// (`on_record_enrich`, PocketBase's `OnRecordEnrich`).
    RecordEnrich,
    /// Fired after the records-list query is built and before it runs
    /// (`on_records_list_query`, PocketBase's `OnRecordsListQuery`).
    RecordsListQuery,
    /// Fired after the single-record view query is built and before it runs
    /// (`on_record_view_query`, PocketBase's `OnRecordViewQuery`).
    RecordViewQuery,
    /// Fired after the single-record update query is built and before it runs
    /// (`on_record_update_query`, PocketBase's `OnRecordUpdateQuery`).
    RecordUpdateQuery,
    /// Fired after the single-record delete query is built and before it runs
    /// (`on_record_delete_query`, PocketBase's `OnRecordDeleteQuery`).
    RecordDeleteQuery,
    /// Fired at the start of an HTTP record create request, before the body is
    /// parsed (`on_record_create_request`, PocketBase's
    /// `OnRecordCreateRequest`).
    RecordCreateRequest,
    /// Fired at the start of an HTTP record update request, before the body is
    /// parsed (`on_record_update_request`, PocketBase's
    /// `OnRecordUpdateRequest`).
    RecordUpdateRequest,
    /// Fired at the start of an HTTP record delete request
    /// (`on_record_delete_request`, PocketBase's `OnRecordDeleteRequest`).
    RecordDeleteRequest,
    /// Fired at the start of an HTTP records list request
    /// (`on_records_list_request`, PocketBase's `OnRecordsListRequest`).
    RecordsListRequest,
    /// Fired at the start of an HTTP record view request
    /// (`on_record_view_request`, PocketBase's `OnRecordViewRequest`).
    RecordViewRequest,
    /// Fired after a successful record auth and before the token response
    /// (`on_record_auth_request`, PocketBase's `OnRecordAuthRequest`).
    RecordAuthRequest,
    /// Fired before the identity/password credential check
    /// (`on_record_auth_with_password_request`, PocketBase's
    /// `OnRecordAuthWithPasswordRequest`).
    RecordAuthWithPasswordRequest,
    /// Fired before the one-time-password code is verified
    /// (`on_record_auth_with_otp_request`, PocketBase's
    /// `OnRecordAuthWithOTPRequest`).
    RecordAuthWithOtpRequest,
    /// Fired before an auth token is refreshed
    /// (`on_record_auth_refresh_request`, PocketBase's
    /// `OnRecordAuthRefreshRequest`).
    RecordAuthRefreshRequest,
    /// Fired after the OAuth2 provider user info was fetched and before the
    /// external-auth record is created or updated
    /// (`on_record_auth_with_oauth2_request`, PocketBase's
    /// `OnRecordAuthWithOAuth2Request`).
    RecordAuthWithOauth2Request,
    /// Fired before a new one-time password is generated and mailed
    /// (`on_record_request_otp_request`, PocketBase's
    /// `OnRecordRequestOTPRequest`).
    RecordRequestOtpRequest,
    /// Fired before a password-reset token and mail are created
    /// (`on_record_request_password_reset_request`, PocketBase's
    /// `OnRecordRequestPasswordResetRequest`).
    RecordRequestPasswordResetRequest,
    /// Fired before a verification token and mail are created
    /// (`on_record_request_verification_request`, PocketBase's
    /// `OnRecordRequestVerificationRequest`).
    RecordRequestVerificationRequest,
    /// Fired before an email-change token and mail are created
    /// (`on_record_request_email_change_request`, PocketBase's
    /// `OnRecordRequestEmailChangeRequest`).
    RecordRequestEmailChangeRequest,
    /// Fired before a password reset is confirmed and applied
    /// (`on_record_confirm_password_reset_request`, PocketBase's
    /// `OnRecordConfirmPasswordResetRequest`).
    RecordConfirmPasswordResetRequest,
    /// Fired before a verification is confirmed
    /// (`on_record_confirm_verification_request`, PocketBase's
    /// `OnRecordConfirmVerificationRequest`).
    RecordConfirmVerificationRequest,
    /// Fired before an email change is confirmed and applied
    /// (`on_record_confirm_email_change_request`, PocketBase's
    /// `OnRecordConfirmEmailChangeRequest`).
    RecordConfirmEmailChangeRequest,
    /// Fired before an outgoing mail message reaches the transport
    /// (`on_mailer_send`, PocketBase's `OnMailerSend`).
    MailerSend,
    /// Fired after a password-reset mail is rendered and before the send
    /// (`on_mailer_record_password_reset_send`, PocketBase's
    /// `OnMailerRecordPasswordResetSend`).
    MailerRecordPasswordResetSend,
    /// Fired after a verification mail is rendered and before the send
    /// (`on_mailer_record_verification_send`, PocketBase's
    /// `OnMailerRecordVerificationSend`).
    MailerRecordVerificationSend,
    /// Fired after an email-change mail is rendered and before the send
    /// (`on_mailer_record_email_change_send`, PocketBase's
    /// `OnMailerRecordEmailChangeSend`).
    MailerRecordEmailChangeSend,
    /// Fired after a one-time-password mail is rendered and before the send
    /// (`on_mailer_record_otp_send`, PocketBase's `OnMailerRecordOTPSend`).
    MailerRecordOtpSend,
    /// Fired after an auth-alert mail is rendered and before the send
    /// (`on_mailer_record_auth_alert_send`, PocketBase's
    /// `OnMailerRecordAuthAlertSend`).
    MailerRecordAuthAlertSend,
    /// Fired at the start of `POST /api/batch` (`on_batch_request`, PocketBase's
    /// `OnBatchRequest`).
    BatchRequest,
    /// Fired after a file download authorized its record/file and before any
    /// bytes are streamed (`on_file_download`, PocketBase's
    /// `OnFileDownloadRequest`).
    FileDownload,
    /// Fired after a file token was signed and before the response
    /// (`on_file_token`, PocketBase's `OnFileTokenRequest`).
    FileToken,
    /// Fired before a realtime SSE client is registered
    /// (`on_realtime_connect`, PocketBase's `OnRealtimeConnectRequest`).
    RealtimeConnect,
    /// Fired before a realtime client replaces its subscriptions
    /// (`on_realtime_subscribe`, PocketBase's `OnRealtimeSubscribeRequest`).
    RealtimeSubscribe,
    /// Fired before each realtime SSE frame is written
    /// (`on_realtime_message`, PocketBase's `OnRealtimeMessageSend`).
    RealtimeMessageSend,
}

impl HookKind {
    /// Every kind, in the declaration order of the enum.
    ///
    /// The order is the stable contract used by `AppHooks::bound_kinds`
    /// (`crates/ferrobase-core`) and by diagnostics: new kinds are inserted next
    /// to their domain, so existing relative order within a domain is preserved.
    pub const ALL: &'static [HookKind] = &[
        HookKind::Bootstrap,
        HookKind::BootstrapClear,
        HookKind::Terminate,
        HookKind::Serve,
        HookKind::FilesystemCreate,
        HookKind::SettingsReload,
        HookKind::SettingsListRequest,
        HookKind::SettingsUpdateRequest,
        HookKind::BackupCreate,
        HookKind::BackupRestore,
        HookKind::CollectionCreate,
        HookKind::CollectionUpdate,
        HookKind::CollectionDelete,
        HookKind::CollectionValidate,
        HookKind::CollectionCreateExecute,
        HookKind::CollectionUpdateExecute,
        HookKind::CollectionDeleteExecute,
        HookKind::CollectionCreateRequest,
        HookKind::CollectionUpdateRequest,
        HookKind::CollectionDeleteRequest,
        HookKind::CollectionViewRequest,
        HookKind::CollectionsListRequest,
        HookKind::CollectionsImportRequest,
        HookKind::CollectionAfterCreateSuccess,
        HookKind::CollectionAfterCreateError,
        HookKind::CollectionAfterUpdateSuccess,
        HookKind::CollectionAfterUpdateError,
        HookKind::CollectionAfterDeleteSuccess,
        HookKind::CollectionAfterDeleteError,
        HookKind::ModelValidate,
        HookKind::ModelCreate,
        HookKind::ModelCreateExecute,
        HookKind::ModelAfterCreateSuccess,
        HookKind::ModelAfterCreateError,
        HookKind::ModelUpdate,
        HookKind::ModelUpdateExecute,
        HookKind::ModelAfterUpdateSuccess,
        HookKind::ModelAfterUpdateError,
        HookKind::ModelDelete,
        HookKind::ModelDeleteExecute,
        HookKind::ModelAfterDeleteSuccess,
        HookKind::ModelAfterDeleteError,
        HookKind::RecordCreate,
        HookKind::RecordCreateSuccess,
        HookKind::RecordCreateError,
        HookKind::RecordUpdate,
        HookKind::RecordUpdateSuccess,
        HookKind::RecordUpdateError,
        HookKind::RecordDelete,
        HookKind::RecordDeleteSuccess,
        HookKind::RecordDeleteError,
        HookKind::RecordValidate,
        HookKind::RecordCreateExecute,
        HookKind::RecordUpdateExecute,
        HookKind::RecordDeleteExecute,
        HookKind::RecordEnrich,
        HookKind::RecordsListQuery,
        HookKind::RecordViewQuery,
        HookKind::RecordUpdateQuery,
        HookKind::RecordDeleteQuery,
        HookKind::RecordCreateRequest,
        HookKind::RecordUpdateRequest,
        HookKind::RecordDeleteRequest,
        HookKind::RecordsListRequest,
        HookKind::RecordViewRequest,
        HookKind::RecordAuthRequest,
        HookKind::RecordAuthWithPasswordRequest,
        HookKind::RecordAuthWithOtpRequest,
        HookKind::RecordAuthRefreshRequest,
        HookKind::RecordAuthWithOauth2Request,
        HookKind::RecordRequestOtpRequest,
        HookKind::RecordRequestPasswordResetRequest,
        HookKind::RecordRequestVerificationRequest,
        HookKind::RecordRequestEmailChangeRequest,
        HookKind::RecordConfirmPasswordResetRequest,
        HookKind::RecordConfirmVerificationRequest,
        HookKind::RecordConfirmEmailChangeRequest,
        HookKind::MailerSend,
        HookKind::MailerRecordPasswordResetSend,
        HookKind::MailerRecordVerificationSend,
        HookKind::MailerRecordEmailChangeSend,
        HookKind::MailerRecordOtpSend,
        HookKind::MailerRecordAuthAlertSend,
        HookKind::BatchRequest,
        HookKind::FileDownload,
        HookKind::FileToken,
        HookKind::RealtimeConnect,
        HookKind::RealtimeSubscribe,
        HookKind::RealtimeMessageSend,
    ];

    /// Returns the host slot name in snake_case (`"on_record_create_execute"`).
    ///
    /// This is the corresponding `AppHooks` field name, so it is the identifier
    /// a plugin author sees next to the field. Two documented naming
    /// deviations: [`HookKind::RecordCreateSuccess`] and the other five
    /// record success/error kinds are named after their host slots while
    /// PocketBase calls the hooks `OnRecordAfter*`; and
    /// [`HookKind::RealtimeMessageSend`] maps to the shorter
    /// `on_realtime_message` slot.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            HookKind::Bootstrap => "on_bootstrap",
            HookKind::BootstrapClear => "on_bootstrap_clear",
            HookKind::Terminate => "on_terminate",
            HookKind::Serve => "on_serve",
            HookKind::FilesystemCreate => "on_filesystem_create",
            HookKind::SettingsReload => "on_settings_reload",
            HookKind::SettingsListRequest => "on_settings_list_request",
            HookKind::SettingsUpdateRequest => "on_settings_update_request",
            HookKind::BackupCreate => "on_backup_create",
            HookKind::BackupRestore => "on_backup_restore",
            HookKind::CollectionCreate => "on_collection_create",
            HookKind::CollectionUpdate => "on_collection_update",
            HookKind::CollectionDelete => "on_collection_delete",
            HookKind::CollectionValidate => "on_collection_validate",
            HookKind::CollectionCreateExecute => "on_collection_create_execute",
            HookKind::CollectionUpdateExecute => "on_collection_update_execute",
            HookKind::CollectionDeleteExecute => "on_collection_delete_execute",
            HookKind::CollectionCreateRequest => "on_collection_create_request",
            HookKind::CollectionUpdateRequest => "on_collection_update_request",
            HookKind::CollectionDeleteRequest => "on_collection_delete_request",
            HookKind::CollectionViewRequest => "on_collection_view_request",
            HookKind::CollectionsListRequest => "on_collections_list_request",
            HookKind::CollectionsImportRequest => "on_collections_import_request",
            HookKind::CollectionAfterCreateSuccess => "on_collection_after_create_success",
            HookKind::CollectionAfterCreateError => "on_collection_after_create_error",
            HookKind::CollectionAfterUpdateSuccess => "on_collection_after_update_success",
            HookKind::CollectionAfterUpdateError => "on_collection_after_update_error",
            HookKind::CollectionAfterDeleteSuccess => "on_collection_after_delete_success",
            HookKind::CollectionAfterDeleteError => "on_collection_after_delete_error",
            HookKind::ModelValidate => "on_model_validate",
            HookKind::ModelCreate => "on_model_create",
            HookKind::ModelCreateExecute => "on_model_create_execute",
            HookKind::ModelAfterCreateSuccess => "on_model_after_create_success",
            HookKind::ModelAfterCreateError => "on_model_after_create_error",
            HookKind::ModelUpdate => "on_model_update",
            HookKind::ModelUpdateExecute => "on_model_update_execute",
            HookKind::ModelAfterUpdateSuccess => "on_model_after_update_success",
            HookKind::ModelAfterUpdateError => "on_model_after_update_error",
            HookKind::ModelDelete => "on_model_delete",
            HookKind::ModelDeleteExecute => "on_model_delete_execute",
            HookKind::ModelAfterDeleteSuccess => "on_model_after_delete_success",
            HookKind::ModelAfterDeleteError => "on_model_after_delete_error",
            HookKind::RecordCreate => "on_record_create",
            HookKind::RecordCreateSuccess => "on_record_create_success",
            HookKind::RecordCreateError => "on_record_create_error",
            HookKind::RecordUpdate => "on_record_update",
            HookKind::RecordUpdateSuccess => "on_record_update_success",
            HookKind::RecordUpdateError => "on_record_update_error",
            HookKind::RecordDelete => "on_record_delete",
            HookKind::RecordDeleteSuccess => "on_record_delete_success",
            HookKind::RecordDeleteError => "on_record_delete_error",
            HookKind::RecordValidate => "on_record_validate",
            HookKind::RecordCreateExecute => "on_record_create_execute",
            HookKind::RecordUpdateExecute => "on_record_update_execute",
            HookKind::RecordDeleteExecute => "on_record_delete_execute",
            HookKind::RecordEnrich => "on_record_enrich",
            HookKind::RecordsListQuery => "on_records_list_query",
            HookKind::RecordViewQuery => "on_record_view_query",
            HookKind::RecordUpdateQuery => "on_record_update_query",
            HookKind::RecordDeleteQuery => "on_record_delete_query",
            HookKind::RecordCreateRequest => "on_record_create_request",
            HookKind::RecordUpdateRequest => "on_record_update_request",
            HookKind::RecordDeleteRequest => "on_record_delete_request",
            HookKind::RecordsListRequest => "on_records_list_request",
            HookKind::RecordViewRequest => "on_record_view_request",
            HookKind::RecordAuthRequest => "on_record_auth_request",
            HookKind::RecordAuthWithPasswordRequest => "on_record_auth_with_password_request",
            HookKind::RecordAuthWithOtpRequest => "on_record_auth_with_otp_request",
            HookKind::RecordAuthRefreshRequest => "on_record_auth_refresh_request",
            HookKind::RecordAuthWithOauth2Request => "on_record_auth_with_oauth2_request",
            HookKind::RecordRequestOtpRequest => "on_record_request_otp_request",
            HookKind::RecordRequestPasswordResetRequest => {
                "on_record_request_password_reset_request"
            }
            HookKind::RecordRequestVerificationRequest => "on_record_request_verification_request",
            HookKind::RecordRequestEmailChangeRequest => "on_record_request_email_change_request",
            HookKind::RecordConfirmPasswordResetRequest => {
                "on_record_confirm_password_reset_request"
            }
            HookKind::RecordConfirmVerificationRequest => "on_record_confirm_verification_request",
            HookKind::RecordConfirmEmailChangeRequest => "on_record_confirm_email_change_request",
            HookKind::MailerSend => "on_mailer_send",
            HookKind::MailerRecordPasswordResetSend => "on_mailer_record_password_reset_send",
            HookKind::MailerRecordVerificationSend => "on_mailer_record_verification_send",
            HookKind::MailerRecordEmailChangeSend => "on_mailer_record_email_change_send",
            HookKind::MailerRecordOtpSend => "on_mailer_record_otp_send",
            HookKind::MailerRecordAuthAlertSend => "on_mailer_record_auth_alert_send",
            HookKind::BatchRequest => "on_batch_request",
            HookKind::FileDownload => "on_file_download",
            HookKind::FileToken => "on_file_token",
            HookKind::RealtimeConnect => "on_realtime_connect",
            HookKind::RealtimeSubscribe => "on_realtime_subscribe",
            HookKind::RealtimeMessageSend => "on_realtime_message",
        }
    }

    /// Returns the PocketBase hook name (`"OnRecordCreateExecute"`).
    ///
    /// The names are PocketBase's actual identifiers, keeping their
    /// capitalization (`OnRecordAuthWithOTPRequest`,
    /// `OnMailerRecordOTPSend`). [`HookKind::BootstrapClear`] has no PocketBase
    /// counterpart; `OnBootstrapClear` is the Ferrobase-side name for the same
    /// lifecycle point.
    #[must_use]
    pub fn pb_name(self) -> &'static str {
        match self {
            HookKind::Bootstrap => "OnBootstrap",
            HookKind::BootstrapClear => "OnBootstrapClear",
            HookKind::Terminate => "OnTerminate",
            HookKind::Serve => "OnServe",
            HookKind::FilesystemCreate => "OnFilesystemCreate",
            HookKind::SettingsReload => "OnSettingsReload",
            HookKind::SettingsListRequest => "OnSettingsListRequest",
            HookKind::SettingsUpdateRequest => "OnSettingsUpdateRequest",
            HookKind::BackupCreate => "OnBackupCreate",
            HookKind::BackupRestore => "OnBackupRestore",
            HookKind::CollectionCreate => "OnCollectionCreate",
            HookKind::CollectionUpdate => "OnCollectionUpdate",
            HookKind::CollectionDelete => "OnCollectionDelete",
            HookKind::CollectionValidate => "OnCollectionValidate",
            HookKind::CollectionCreateExecute => "OnCollectionCreateExecute",
            HookKind::CollectionUpdateExecute => "OnCollectionUpdateExecute",
            HookKind::CollectionDeleteExecute => "OnCollectionDeleteExecute",
            HookKind::CollectionCreateRequest => "OnCollectionCreateRequest",
            HookKind::CollectionUpdateRequest => "OnCollectionUpdateRequest",
            HookKind::CollectionDeleteRequest => "OnCollectionDeleteRequest",
            HookKind::CollectionViewRequest => "OnCollectionViewRequest",
            HookKind::CollectionsListRequest => "OnCollectionsListRequest",
            HookKind::CollectionsImportRequest => "OnCollectionsImportRequest",
            HookKind::CollectionAfterCreateSuccess => "OnCollectionAfterCreateSuccess",
            HookKind::CollectionAfterCreateError => "OnCollectionAfterCreateError",
            HookKind::CollectionAfterUpdateSuccess => "OnCollectionAfterUpdateSuccess",
            HookKind::CollectionAfterUpdateError => "OnCollectionAfterUpdateError",
            HookKind::CollectionAfterDeleteSuccess => "OnCollectionAfterDeleteSuccess",
            HookKind::CollectionAfterDeleteError => "OnCollectionAfterDeleteError",
            HookKind::ModelValidate => "OnModelValidate",
            HookKind::ModelCreate => "OnModelCreate",
            HookKind::ModelCreateExecute => "OnModelCreateExecute",
            HookKind::ModelAfterCreateSuccess => "OnModelAfterCreateSuccess",
            HookKind::ModelAfterCreateError => "OnModelAfterCreateError",
            HookKind::ModelUpdate => "OnModelUpdate",
            HookKind::ModelUpdateExecute => "OnModelUpdateExecute",
            HookKind::ModelAfterUpdateSuccess => "OnModelAfterUpdateSuccess",
            HookKind::ModelAfterUpdateError => "OnModelAfterUpdateError",
            HookKind::ModelDelete => "OnModelDelete",
            HookKind::ModelDeleteExecute => "OnModelDeleteExecute",
            HookKind::ModelAfterDeleteSuccess => "OnModelAfterDeleteSuccess",
            HookKind::ModelAfterDeleteError => "OnModelAfterDeleteError",
            HookKind::RecordCreate => "OnRecordCreate",
            HookKind::RecordCreateSuccess => "OnRecordAfterCreateSuccess",
            HookKind::RecordCreateError => "OnRecordAfterCreateError",
            HookKind::RecordUpdate => "OnRecordUpdate",
            HookKind::RecordUpdateSuccess => "OnRecordAfterUpdateSuccess",
            HookKind::RecordUpdateError => "OnRecordAfterUpdateError",
            HookKind::RecordDelete => "OnRecordDelete",
            HookKind::RecordDeleteSuccess => "OnRecordAfterDeleteSuccess",
            HookKind::RecordDeleteError => "OnRecordAfterDeleteError",
            HookKind::RecordValidate => "OnRecordValidate",
            HookKind::RecordCreateExecute => "OnRecordCreateExecute",
            HookKind::RecordUpdateExecute => "OnRecordUpdateExecute",
            HookKind::RecordDeleteExecute => "OnRecordDeleteExecute",
            HookKind::RecordEnrich => "OnRecordEnrich",
            HookKind::RecordsListQuery => "OnRecordsListQuery",
            HookKind::RecordViewQuery => "OnRecordViewQuery",
            HookKind::RecordUpdateQuery => "OnRecordUpdateQuery",
            HookKind::RecordDeleteQuery => "OnRecordDeleteQuery",
            HookKind::RecordCreateRequest => "OnRecordCreateRequest",
            HookKind::RecordUpdateRequest => "OnRecordUpdateRequest",
            HookKind::RecordDeleteRequest => "OnRecordDeleteRequest",
            HookKind::RecordsListRequest => "OnRecordsListRequest",
            HookKind::RecordViewRequest => "OnRecordViewRequest",
            HookKind::RecordAuthRequest => "OnRecordAuthRequest",
            HookKind::RecordAuthWithPasswordRequest => "OnRecordAuthWithPasswordRequest",
            HookKind::RecordAuthWithOtpRequest => "OnRecordAuthWithOTPRequest",
            HookKind::RecordAuthRefreshRequest => "OnRecordAuthRefreshRequest",
            HookKind::RecordAuthWithOauth2Request => "OnRecordAuthWithOAuth2Request",
            HookKind::RecordRequestOtpRequest => "OnRecordRequestOTPRequest",
            HookKind::RecordRequestPasswordResetRequest => "OnRecordRequestPasswordResetRequest",
            HookKind::RecordRequestVerificationRequest => "OnRecordRequestVerificationRequest",
            HookKind::RecordRequestEmailChangeRequest => "OnRecordRequestEmailChangeRequest",
            HookKind::RecordConfirmPasswordResetRequest => "OnRecordConfirmPasswordResetRequest",
            HookKind::RecordConfirmVerificationRequest => "OnRecordConfirmVerificationRequest",
            HookKind::RecordConfirmEmailChangeRequest => "OnRecordConfirmEmailChangeRequest",
            HookKind::MailerSend => "OnMailerSend",
            HookKind::MailerRecordPasswordResetSend => "OnMailerRecordPasswordResetSend",
            HookKind::MailerRecordVerificationSend => "OnMailerRecordVerificationSend",
            HookKind::MailerRecordEmailChangeSend => "OnMailerRecordEmailChangeSend",
            HookKind::MailerRecordOtpSend => "OnMailerRecordOTPSend",
            HookKind::MailerRecordAuthAlertSend => "OnMailerRecordAuthAlertSend",
            HookKind::BatchRequest => "OnBatchRequest",
            HookKind::FileDownload => "OnFileDownloadRequest",
            HookKind::FileToken => "OnFileTokenRequest",
            HookKind::RealtimeConnect => "OnRealtimeConnectRequest",
            HookKind::RealtimeSubscribe => "OnRealtimeSubscribeRequest",
            HookKind::RealtimeMessageSend => "OnRealtimeMessageSend",
        }
    }

    /// Returns whether PocketBase declares this hook as a `TaggedHook`.
    ///
    /// Tagged hooks fire through `trigger_tagged*` with the collection name as
    /// the tag: the record pipeline, record request, record auth, collection
    /// write and collection mail hooks. The untagged ones are the lifecycle,
    /// host serve, settings, backup, model, collection request/list/import,
    /// generic mailer, batch, file and realtime hooks, and they fire through the
    /// plain `trigger` path.
    #[must_use]
    pub fn is_tagged(self) -> bool {
        matches!(
            self,
            HookKind::CollectionCreate
                | HookKind::CollectionUpdate
                | HookKind::CollectionDelete
                | HookKind::CollectionValidate
                | HookKind::CollectionCreateExecute
                | HookKind::CollectionUpdateExecute
                | HookKind::CollectionDeleteExecute
                | HookKind::CollectionAfterCreateSuccess
                | HookKind::CollectionAfterCreateError
                | HookKind::CollectionAfterUpdateSuccess
                | HookKind::CollectionAfterUpdateError
                | HookKind::CollectionAfterDeleteSuccess
                | HookKind::CollectionAfterDeleteError
                | HookKind::RecordCreate
                | HookKind::RecordCreateSuccess
                | HookKind::RecordCreateError
                | HookKind::RecordUpdate
                | HookKind::RecordUpdateSuccess
                | HookKind::RecordUpdateError
                | HookKind::RecordDelete
                | HookKind::RecordDeleteSuccess
                | HookKind::RecordDeleteError
                | HookKind::RecordValidate
                | HookKind::RecordCreateExecute
                | HookKind::RecordUpdateExecute
                | HookKind::RecordDeleteExecute
                | HookKind::RecordEnrich
                | HookKind::RecordsListQuery
                | HookKind::RecordViewQuery
                | HookKind::RecordUpdateQuery
                | HookKind::RecordDeleteQuery
                | HookKind::RecordCreateRequest
                | HookKind::RecordUpdateRequest
                | HookKind::RecordDeleteRequest
                | HookKind::RecordsListRequest
                | HookKind::RecordViewRequest
                | HookKind::RecordAuthRequest
                | HookKind::RecordAuthWithPasswordRequest
                | HookKind::RecordAuthWithOtpRequest
                | HookKind::RecordAuthRefreshRequest
                | HookKind::RecordAuthWithOauth2Request
                | HookKind::RecordRequestOtpRequest
                | HookKind::RecordRequestPasswordResetRequest
                | HookKind::RecordRequestVerificationRequest
                | HookKind::RecordRequestEmailChangeRequest
                | HookKind::RecordConfirmPasswordResetRequest
                | HookKind::RecordConfirmVerificationRequest
                | HookKind::RecordConfirmEmailChangeRequest
                | HookKind::MailerRecordPasswordResetSend
                | HookKind::MailerRecordVerificationSend
                | HookKind::MailerRecordEmailChangeSend
                | HookKind::MailerRecordOtpSend
                | HookKind::MailerRecordAuthAlertSend
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{ABI_VERSION, HookKind};

    /// Snake_case of a variant name (`RecordCreate` -> `record_create`).
    fn snake(variant: &str) -> String {
        let mut out = String::with_capacity(variant.len() + 4);
        for (index, ch) in variant.chars().enumerate() {
            if ch.is_ascii_uppercase() {
                if index > 0 {
                    out.push('_');
                }
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// `AppHooks` maps every kind to a slot, so `is_tagged` must follow
    /// PocketBase's tagged-hook families: record (pipeline, request, auth and
    /// query), collection writes/validate/execute/after, and the record-mail
    /// flows. Collection request/list/import, settings, batch, lifecycle, serve,
    /// generic mailer, file and realtime hooks are plain (untagged) hooks.
    fn expected_tagged(kind: HookKind) -> bool {
        let name = kind.name();
        // `on_record_*` and `on_records_list_*` are both record-domain slots.
        let record = name.starts_with("on_record");
        let mailer_record = name.starts_with("on_mailer_record_");
        let untagged_collection = matches!(
            kind,
            HookKind::CollectionCreateRequest
                | HookKind::CollectionUpdateRequest
                | HookKind::CollectionDeleteRequest
                | HookKind::CollectionViewRequest
                | HookKind::CollectionsListRequest
                | HookKind::CollectionsImportRequest
        );
        let collection = name.starts_with("on_collection") && !untagged_collection;
        record || mailer_record || collection
    }

    #[test]
    fn all_kinds_are_listed_exactly_once() {
        // 88 `AppHooks` slots plus the host-only `Serve`.
        assert_eq!(HookKind::ALL.len(), 89);
        let unique: HashSet<_> = HookKind::ALL.iter().collect();
        assert_eq!(unique.len(), HookKind::ALL.len());
    }

    #[test]
    fn names_are_unique_and_map_to_the_host_slots() {
        let mut names = HashSet::new();
        let mut pb_names = HashSet::new();

        for kind in HookKind::ALL {
            assert!(names.insert(kind.name()), "duplicate name {}", kind.name());
            assert!(
                pb_names.insert(kind.pb_name()),
                "duplicate pb_name {}",
                kind.pb_name()
            );
            assert!(
                kind.name().starts_with("on_"),
                "{kind:?} must have a snake_case slot name"
            );
            assert!(
                kind.pb_name().starts_with("On"),
                "{kind:?} must have a PocketBase hook name"
            );

            // `on_realtime_message` is the one legacy slot whose name is shorter
            // than its variant; every other name is `on_` + snake(variant).
            if *kind == HookKind::RealtimeMessageSend {
                assert_eq!(kind.name(), "on_realtime_message");
            } else {
                // `OAuth2` is one word in the host slot name.
                let variant = format!("{kind:?}").replace("OAuth2", "Oauth2");
                assert_eq!(kind.name(), format!("on_{}", snake(&variant)));
            }
        }

        assert_eq!(names.len(), HookKind::ALL.len());
        assert_eq!(pb_names.len(), HookKind::ALL.len());
    }

    /// Spot-check the PocketBase names that are not the mechanical
    /// `On` + PascalCase of the Rust kind.
    #[test]
    fn pb_names_keep_pocketbase_spelling() {
        assert_eq!(HookKind::Serve.pb_name(), "OnServe");
        // The Rust variant is `Oauth2` (matching `Slot::RecordAuthWithOauth2Request`
        // and the `on_record_auth_with_oauth2_request` field), but PocketBase's
        // Go identifier keeps the acronym capitalised. `pb_name` must report the
        // Go spelling and `name` the Rust one.
        assert_eq!(
            HookKind::RecordAuthWithOauth2Request.pb_name(),
            "OnRecordAuthWithOAuth2Request"
        );
        assert_eq!(
            HookKind::RecordAuthWithOauth2Request.name(),
            "on_record_auth_with_oauth2_request"
        );
        assert_eq!(HookKind::FilesystemCreate.pb_name(), "OnFilesystemCreate");
        assert_eq!(HookKind::FilesystemCreate.name(), "on_filesystem_create");
        assert_eq!(
            HookKind::RecordCreateExecute.pb_name(),
            "OnRecordCreateExecute"
        );
        assert_eq!(
            HookKind::RecordCreateSuccess.pb_name(),
            "OnRecordAfterCreateSuccess"
        );
        assert_eq!(
            HookKind::RecordCreateError.pb_name(),
            "OnRecordAfterCreateError"
        );
        assert_eq!(
            HookKind::RecordUpdateSuccess.pb_name(),
            "OnRecordAfterUpdateSuccess"
        );
        assert_eq!(
            HookKind::RecordDeleteError.pb_name(),
            "OnRecordAfterDeleteError"
        );
        assert_eq!(
            HookKind::RecordAuthWithOtpRequest.pb_name(),
            "OnRecordAuthWithOTPRequest"
        );
        assert_eq!(
            HookKind::RecordRequestOtpRequest.pb_name(),
            "OnRecordRequestOTPRequest"
        );
        assert_eq!(
            HookKind::MailerRecordOtpSend.pb_name(),
            "OnMailerRecordOTPSend"
        );
        assert_eq!(
            HookKind::RecordAuthWithOauth2Request.pb_name(),
            "OnRecordAuthWithOAuth2Request"
        );
        assert_eq!(
            HookKind::RealtimeMessageSend.pb_name(),
            "OnRealtimeMessageSend"
        );
        assert_eq!(HookKind::FileToken.pb_name(), "OnFileTokenRequest");
    }

    #[test]
    fn tagged_kinds_match_pocketbases_tagged_hooks() {
        for kind in HookKind::ALL {
            assert_eq!(kind.is_tagged(), expected_tagged(*kind), "{kind:?}");
        }

        for kind in [
            HookKind::RecordValidate,
            HookKind::RecordCreateExecute,
            HookKind::RecordEnrich,
            HookKind::RecordsListQuery,
            HookKind::RecordViewQuery,
            HookKind::RecordCreateSuccess,
            HookKind::RecordCreateRequest,
            HookKind::CollectionValidate,
            HookKind::CollectionAfterCreateError,
            HookKind::RecordAuthWithOauth2Request,
            HookKind::MailerRecordOtpSend,
        ] {
            assert!(kind.is_tagged(), "{kind:?} must be tagged");
        }

        for kind in [
            HookKind::Serve,
            HookKind::SettingsListRequest,
            HookKind::BatchRequest,
            HookKind::CollectionCreateRequest,
            HookKind::CollectionsListRequest,
            HookKind::CollectionsImportRequest,
            HookKind::MailerSend,
            HookKind::FileDownload,
            HookKind::RealtimeMessageSend,
        ] {
            assert!(!kind.is_tagged(), "{kind:?} must be untagged");
        }
    }

    #[test]
    fn every_kind_round_trips_through_serde() {
        for kind in HookKind::ALL {
            let json = serde_json::to_string(kind).unwrap();
            assert_eq!(serde_json::from_str::<HookKind>(&json).unwrap(), *kind);
        }
        assert_eq!(
            serde_json::to_string(&HookKind::BootstrapClear).unwrap(),
            "\"BootstrapClear\""
        );
    }

    #[test]
    fn abi_version_stays_three_because_new_kinds_are_additive() {
        assert_eq!(ABI_VERSION, 3);
    }
}

/// Stable dbx-style query API for plugins.
///
/// This module is the **frozen** subset of [`ferrobase_dbx`] that plugins may
/// rely on. It follows Go dbx's shape while using Rust naming (`snake_case`,
/// `where_` because `where` is a keyword, `from_table` instead of `From`).
/// Internal helpers (`BuildContext`, SQL quoting/placeholder internals) are
/// intentionally not re-exported.
///
/// # Go dbx ↔ Rust
///
/// | Go dbx / PocketBase | Rust |
/// |---|---|
/// | `dbx.Builder` | `Builder` |
/// | `dbx.NewSQLiteBuilder` | `SqliteBuilder` / `SqliteBuilder::new` |
/// | `dbx.New` / dual read-write builder | `DualBuilder` |
/// | `Builder.Select` | `Builder::select` → `SelectQuery` |
/// | `Builder.Insert` | `Builder::insert` → `Query` |
/// | `Builder.Upsert` | `Builder::upsert` |
/// | `Builder.Update` | `Builder::update` |
/// | `Builder.Delete` | `Builder::delete` |
/// | `Builder.NewQuery` | `Builder::new_query` |
/// | `Select.From` | `SelectQuery::from_table` |
/// | `Select.Where` | `SelectQuery::where_` |
/// | `Select.AndWhere` / `OrWhere` | `SelectQuery::and_where` / `SelectQuery::or_where` |
/// | `Select.OrderBy` / `Limit` / `Offset` | `SelectQuery::order_by` / `SelectQuery::limit` / `SelectQuery::offset` |
/// | `dbx.Model` | `Model` |
/// | `Builder.Model` | `Builder::model` → `ModelQuery` |
/// | `dbx.Params` | `Params` |
/// | `dbx.Expression` / `HashExp` / `NewExp` | `Expression` / `HashExp` / `NewExp` |
/// | `dbx.CreateTable` / `AddColumn` / … | `Ddl` and the DDL functions |
/// | `dbx.Error` | `DbxError` |
pub mod dbx {
    pub use ferrobase_dbx::{
        And, Builder, CancellationToken, ColumnAlteration, ColumnDef, CreateTable, DbxError, Ddl,
        DualBuilder, Executable, Expression, ForeignKeyAction, ForeignKeyDef, FromRow, FromValue,
        HashExp, Json, Model, ModelQuery, NewExp, Not, Or, Params, Query, QueryBuilder, RawExpr,
        Result, Row, SelectQuery, SqlExpr, SqliteBuilder, ToValue, Value, add_column,
        add_foreign_key, add_primary_key, alter_column, between, create_index, create_table,
        create_unique_index, drop_column, drop_foreign_key, drop_index, drop_primary_key,
        drop_table, exists, is_in, like, not, not_between, not_exists, not_in, not_like, params,
        rename_column, rename_table, truncate_table,
    };
}
